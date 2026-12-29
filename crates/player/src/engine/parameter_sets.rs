//! Puts parameter sets on every HEVC and H.264 keyframe of a film whose header has none.
//!
//! Such a film sends its sets between the pictures, and some send them only once, or in the packet before the
//! keyframe. A decoder that opens at a later keyframe (a seek, a resume, a new surface) then never gets them.
//!
//! A keyframe with its own sets stays as it is. Any other gets the sets in force there, in reading order. After a
//! seek the packets in between were not read, so it gets those of the last known change before it. A change that
//! nobody has read yet cannot be known: the film's next sets correct it.
//!
//! A film whose header has the sets passes through unchanged.

use std::collections::{BTreeMap, HashMap, VecDeque};

use oxideav_core::{
    AttachedPicture, Attachment, Chapter, CodecParameters, Demuxer, MediaType, Packet, PacketMetadata, Result,
    StreamInfo,
};

use crate::headers::codec::{extract_nals, push_nal, video_framing, Framing};

/// Packets read for the first sets when a seek comes before any.
const MAX_LOOK_AHEAD: usize = 256;

/// More sets than any film uses. Damaged data must not grow the list for ever.
const MAX_SETS: usize = 64;

type Sets = Vec<Vec<u8>>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Codec {
    Hevc,
    H264,
}

impl Codec {
    fn of(params: &CodecParameters) -> Option<Self> {
        match params.codec_id.as_str() {
            "hevc" | "h265" => Some(Self::Hevc),
            "h264" => Some(Self::H264),
            _ => None,
        }
    }

    fn kind(self, nal: &[u8]) -> u8 {
        match self {
            Self::Hevc => (nal[0] >> 1) & 0x3F,
            Self::H264 => nal[0] & 0x1F,
        }
    }

    /// The kinds of set that a decoder cannot start without.
    fn needed(self) -> &'static [u8] {
        match self {
            Self::Hevc => &[32, 33, 34],
            Self::H264 => &[7, 8],
        }
    }

    fn is_set(self, nal: &[u8]) -> bool {
        self.needed().contains(&self.kind(nal))
    }

    fn is_delimiter(self, nal: &[u8]) -> bool {
        self.kind(nal) == if self == Self::Hevc { 35 } else { 9 }
    }

    fn is_picture(self, nal: &[u8]) -> bool {
        match self {
            Self::Hevc => self.kind(nal) < 32,
            Self::H264 => (1..=5).contains(&self.kind(nal)),
        }
    }

    fn complete<'a>(self, sets: impl IntoIterator<Item = &'a [u8]>) -> bool {
        let kinds: Vec<u8> = sets.into_iter().map(|nal| self.kind(nal)).collect();
        self.needed().iter().all(|kind| kinds.contains(kind))
    }

    fn header_complete(self, params: &CodecParameters) -> bool {
        let extra = &params.extradata;
        let nals = match video_framing(params) {
            Framing::AnnexB => extract_nals(extra, Framing::AnnexB),
            Framing::LengthPrefixed(_) => self.record_nals(extra).unwrap_or_default(),
        };
        self.complete(nals)
    }

    /// The NAL units in an hvcC or avcC record. `None`: the record is cut short.
    fn record_nals(self, record: &[u8]) -> Option<Vec<&[u8]>> {
        fn unit<'a>(at: &mut &'a [u8]) -> Option<&'a [u8]> {
            let (len, rest) = at.split_first_chunk::<2>()?;
            let (nal, rest) = rest.split_at_checked(usize::from(u16::from_be_bytes(*len)))?;
            *at = rest;
            Some(nal)
        }
        let mut nals = Vec::new();
        match self {
            Self::Hevc => {
                let (arrays, mut at) = record.get(22..)?.split_first()?;
                for _ in 0..*arrays {
                    let count = u16::from_be_bytes([*at.get(1)?, *at.get(2)?]);
                    at = &at[3..];
                    for _ in 0..count {
                        nals.push(unit(&mut at)?);
                    }
                }
            }
            Self::H264 => {
                let mut at = record.get(5..)?;
                for mask in [0x1F, 0xFF] {
                    let (count, rest) = at.split_first()?;
                    at = rest;
                    for _ in 0..count & mask {
                        nals.push(unit(&mut at)?);
                    }
                }
            }
        }
        nals.retain(|nal| !nal.is_empty());
        Some(nals)
    }
}

struct Stream {
    codec: Codec,
    framing: Framing,
    /// The sets in force where the reader is. `None` after a seek, until sets or a keyframe come.
    current: Option<Sets>,
    /// The sets in force from the keyframe with this time on, where they changed.
    changes: BTreeMap<i64, Sets>,
    /// Complete sets came since the last seek, so `current` is not a guess.
    confirmed: bool,
    active: bool,
}

impl Stream {
    fn new(codec: Codec, framing: Framing) -> Self {
        Self { codec, framing, current: None, changes: BTreeMap::new(), confirmed: false, active: true }
    }

    /// The reader jumped: what is in force there is no longer known.
    fn jump(&mut self) {
        self.current = None;
        self.confirmed = false;
    }
    fn push(&mut self, packet: &mut Packet, keyframe: bool) {
        let nals = extract_nals(&packet.data, self.framing);
        let codec = self.codec;
        let own: Vec<&[u8]> = nals.iter().copied().filter(|nal| codec.is_set(nal)).collect();
        // Sets after the picture count from the next one.
        let picture = nals.iter().position(|nal| codec.is_picture(nal));
        let before = |nal: &&[u8]| {
            picture.is_none_or(|at| nals[..at].iter().any(|n| std::ptr::eq(*n, *nal)))
        };
        let (first, after): (Vec<&[u8]>, Vec<&[u8]>) = own.into_iter().partition(before);

        let time = packet.pts.or(packet.dts);
        if self.current.is_none() {
            self.current = time.and_then(|t| self.changes.range(..=t).next_back()).map(|(_, sets)| sets.clone());
        }
        let complete = codec.complete(first.iter().copied());
        let news = complete && !self.confirmed;
        self.confirmed |= complete;
        let mut data = None;
        if keyframe && picture.is_some() {
            if !complete {
                if let Some(sets) = &self.current {
                    let missing = sets.iter().map(Vec::as_slice).filter(|set| !first.contains(set));
                    let start = nals.iter().take_while(|nal| codec.is_delimiter(nal)).count();
                    let mut whole = Vec::with_capacity(packet.data.len() + sets.iter().map(|s| s.len() + 4).sum::<usize>());
                    for nal in nals[..start].iter().copied().chain(missing).chain(nals[start..].iter().copied()) {
                        push_nal(&mut whole, nal, self.framing);
                    }
                    data = Some(whole);
                }
            }
            learn(codec, &mut self.current, &first);
            if let (Some(time), Some(sets)) = (time, &self.current)
                && codec.complete(sets.iter().map(Vec::as_slice))
                && (news || self.changes.range(..=time).next_back().is_none_or(|(_, known)| known != sets))
            {
                self.changes.insert(time, sets.clone());
            }
        } else {
            learn(codec, &mut self.current, &first);
        }
        learn(codec, &mut self.current, &after);
        if let Some(data) = data {
            packet.data = data;
        }
    }
}

/// A complete group replaces the sets. A partial one is put after them, where a decoder lets it win.
fn learn(codec: Codec, current: &mut Option<Sets>, new: &[&[u8]]) {
    if new.is_empty() {
        return;
    }
    let sets = current.get_or_insert_default();
    if codec.complete(new.iter().copied()) || sets.len() + new.len() > MAX_SETS {
        sets.clear();
    }
    sets.retain(|set| !new.contains(&set.as_slice()));
    sets.extend(new.iter().map(|nal| nal.to_vec()));
}

pub(super) fn wrap(inner: Box<dyn Demuxer>) -> Box<dyn Demuxer> {
    let streams: HashMap<u32, Stream> = inner
        .streams()
        .iter()
        .filter(|s| s.params.media_type == MediaType::Video)
        .filter_map(|s| {
            let codec = Codec::of(&s.params).filter(|codec| !codec.header_complete(&s.params))?;
            let framing = video_framing(&s.params);
            Some((s.index, Stream::new(codec, framing)))
        })
        .collect();
    if streams.is_empty() {
        return inner;
    }
    Box::new(ParameterSets {
        inner,
        streams,
        ready: VecDeque::new(),
        looked_ahead: false,
        last_metadata: PacketMetadata::default(),
    })
}

struct ParameterSets {
    inner: Box<dyn Demuxer>,
    streams: HashMap<u32, Stream>,
    /// Packets that a look ahead read.
    ready: VecDeque<(Packet, PacketMetadata)>,
    looked_ahead: bool,
    last_metadata: PacketMetadata,
}

impl ParameterSets {
    fn read(&mut self) -> Result<(Packet, PacketMetadata)> {
        let mut packet = self.inner.next_packet()?;
        let metadata = self.inner.packet_metadata();
        if let Some(stream) = self.streams.get_mut(&packet.stream_index) {
            let keyframe = packet.flags.keyframe || metadata.container_keyframe;
            stream.push(&mut packet, keyframe);
        }
        Ok((packet, metadata))
    }

    /// Reads on to the first sets, when a seek would leave before any came: a resume right after the open.
    /// Only for a record without sets. A stream of start codes repeats them for those who join late.
    fn look_ahead(&mut self) {
        if std::mem::replace(&mut self.looked_ahead, true) {
            return;
        }
        let unknown = |stream: &Stream| {
            stream.active && matches!(stream.framing, Framing::LengthPrefixed(_)) && stream.changes.is_empty()
        };
        // An error here comes again after the seek, or does not matter there.
        while self.ready.len() < MAX_LOOK_AHEAD
            && self.streams.values().any(unknown)
            && let Ok(read) = self.read()
        {
            self.ready.push_back(read);
        }
    }
}

impl Demuxer for ParameterSets {
    fn format_name(&self) -> &str {
        self.inner.format_name()
    }

    fn streams(&self) -> &[StreamInfo] {
        self.inner.streams()
    }

    fn next_packet(&mut self) -> Result<Packet> {
        let (packet, metadata) = match self.ready.pop_front() {
            Some(read) => read,
            None => self.read()?,
        };
        self.last_metadata = metadata;
        Ok(packet)
    }

    fn packet_metadata(&self) -> PacketMetadata {
        self.last_metadata.clone()
    }

    fn set_active_streams(&mut self, indices: &[u32]) {
        for (index, stream) in &mut self.streams {
            stream.active = indices.contains(index);
            if !stream.active {
                stream.jump();
            }
        }
        self.inner.set_active_streams(indices);
    }

    fn seek_to(&mut self, stream_index: u32, pts: i64) -> Result<i64> {
        self.look_ahead();
        // After a failed seek the reader goes on with what the look ahead read.
        let landed = self.inner.seek_to(stream_index, pts)?;
        self.ready.clear();
        self.last_metadata = PacketMetadata::default();
        for stream in self.streams.values_mut() {
            stream.jump();
        }
        Ok(landed)
    }

    fn metadata(&self) -> &[(String, String)] {
        self.inner.metadata()
    }

    fn duration_micros(&self) -> Option<i64> {
        self.inner.duration_micros()
    }

    fn attached_pictures(&self) -> &[AttachedPicture] {
        self.inner.attached_pictures()
    }

    fn chapters(&self) -> &[Chapter] {
        self.inner.chapters()
    }

    fn attachments(&self) -> &[Attachment] {
        self.inner.attachments()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxideav_core::{CodecId, Error, TimeBase};

    /// Time, keyframe mark, and (NAL type, payload byte).
    type Fake = (i64, bool, Vec<(u8, u8)>);

    struct FakeDemuxer {
        streams: Vec<StreamInfo>,
        packets: Vec<(i64, bool, Vec<u8>)>,
        at: usize,
        seekable: bool,
    }

    impl Demuxer for FakeDemuxer {
        fn format_name(&self) -> &str {
            "fake"
        }

        fn streams(&self) -> &[StreamInfo] {
            &self.streams
        }

        fn next_packet(&mut self) -> Result<Packet> {
            let (pts, keyframe, data) = self.packets.get(self.at).ok_or(Error::Eof)?;
            self.at += 1;
            let mut packet = Packet::new(0, TimeBase::new(1, 1_000), data.clone());
            packet.pts = Some(*pts);
            packet.flags.keyframe = *keyframe;
            Ok(packet)
        }

        fn seek_to(&mut self, _: u32, pts: i64) -> Result<i64> {
            if !self.seekable {
                return Err(Error::unsupported("no seek"));
            }
            self.at = self.packets.iter().rposition(|p| p.1 && p.0 <= pts).unwrap();
            Ok(self.packets[self.at].0)
        }
    }

    fn nal(codec: Codec, (kind, payload): (u8, u8)) -> Vec<u8> {
        match codec {
            Codec::Hevc => vec![kind << 1, 1, payload, 0x80],
            Codec::H264 => vec![kind, payload, 0x80],
        }
    }

    fn open(codec: Codec, extradata: Vec<u8>, packets: &[Fake], seekable: bool) -> Box<dyn Demuxer> {
        let mut params = CodecParameters::video(CodecId::new(if codec == Codec::Hevc { "hevc" } else { "h264" }));
        params.extradata = extradata;
        let framing = video_framing(&params);
        let packets = packets
            .iter()
            .map(|(pts, keyframe, nals)| {
                let mut data = Vec::new();
                for &unit in nals {
                    push_nal(&mut data, &nal(codec, unit), framing);
                }
                (*pts, *keyframe, data)
            })
            .collect();
        let stream = StreamInfo { index: 0, time_base: TimeBase::new(1, 1_000), duration: None, start_time: None, params };
        wrap(Box::new(FakeDemuxer { streams: vec![stream], packets, at: 0, seekable }))
    }

    /// Records with 4-byte lengths and no sets.
    fn empty_record(codec: Codec) -> Vec<u8> {
        match codec {
            Codec::Hevc => {
                let mut record = vec![0; 23];
                (record[0], record[21]) = (1, 3);
                record
            }
            Codec::H264 => vec![1, 100, 0, 40, 0xFF, 0xE0, 0],
        }
    }

    fn next(demuxer: &mut dyn Demuxer, codec: Codec) -> Fake {
        let packet = demuxer.next_packet().unwrap();
        let framing = video_framing(&demuxer.streams()[0].params);
        let nals = extract_nals(&packet.data, framing);
        let payload = if codec == Codec::Hevc { 2 } else { 1 };
        let units = nals.iter().map(|n| (codec.kind(n), n[payload])).collect();
        (packet.pts.unwrap(), packet.flags.keyframe, units)
    }

    /// Sets 1 at the start. Sets 2 come after the picture at 3, so they count from the keyframe at 4.
    fn film() -> Vec<Fake> {
        vec![
            (0, true, vec![(35, 0), (32, 1), (33, 1), (34, 1), (19, 10)]),
            (1, false, vec![(1, 11)]),
            (2, true, vec![(35, 0), (19, 12)]),
            (3, false, vec![(1, 13), (32, 2), (33, 2), (34, 2)]),
            (4, true, vec![(19, 14)]),
            (5, false, vec![(1, 15)]),
            (6, true, vec![(19, 16)]),
        ]
    }

    #[test]
    fn each_keyframe_gets_the_sets_in_force_there() {
        for record in [empty_record(Codec::Hevc), Vec::new()] {
            let mut demuxer = open(Codec::Hevc, record, &film(), true);
            let mut want = film();
            want[2].2 = vec![(35, 0), (32, 1), (33, 1), (34, 1), (19, 12)];
            want[4].2 = vec![(32, 2), (33, 2), (34, 2), (19, 14)];
            want[6].2 = vec![(32, 2), (33, 2), (34, 2), (19, 16)];
            for packet in want {
                assert_eq!(next(&mut *demuxer, Codec::Hevc), packet);
            }
        }
    }

    #[test]
    fn a_seek_uses_the_last_change_before_it() {
        let mut demuxer = open(Codec::Hevc, empty_record(Codec::Hevc), &film(), true);
        for _ in film() {
            demuxer.next_packet().unwrap();
        }
        for (to, sets) in [(2, 1), (6, 2), (4, 2), (2, 1)] {
            demuxer.seek_to(0, to).unwrap();
            let (at, _, units) = next(&mut *demuxer, Codec::Hevc);
            assert_eq!(at, to);
            let given: Vec<_> = units.into_iter().filter(|u| (32..=34).contains(&u.0)).collect();
            assert_eq!(given, [(32, sets), (33, sets), (34, sets)], "keyframe at {to}");
        }
    }

    /// The film's sets at 4 were never read. The sets on hand are not known to be old, and the next change wins.
    #[test]
    fn a_change_that_was_jumped_over_is_corrected_by_the_next_sets() {
        let mut packets = film();
        packets.push((7, true, vec![(32, 3), (33, 3), (34, 3), (19, 17)]));
        packets.push((8, true, vec![(19, 18)]));
        let mut demuxer = open(Codec::Hevc, empty_record(Codec::Hevc), &packets, true);
        demuxer.next_packet().unwrap();
        demuxer.seek_to(0, 6).unwrap();
        assert_eq!(next(&mut *demuxer, Codec::Hevc).2, [(32, 1), (33, 1), (34, 1), (19, 16)]);
        assert_eq!(next(&mut *demuxer, Codec::Hevc), packets[7]);
        assert_eq!(next(&mut *demuxer, Codec::Hevc).2, [(32, 3), (33, 3), (34, 3), (19, 18)]);
    }

    /// Sets 1 come back at 7. That stays known when the jump back finds sets 2 at 4.
    #[test]
    fn sets_seen_after_a_jump_are_kept_for_their_place() {
        let mut packets = film();
        packets.push((7, true, vec![(32, 1), (33, 1), (34, 1), (19, 17)]));
        packets.push((8, true, vec![(19, 18)]));
        let mut demuxer = open(Codec::Hevc, empty_record(Codec::Hevc), &packets, true);
        demuxer.next_packet().unwrap();
        demuxer.seek_to(0, 7).unwrap();
        demuxer.next_packet().unwrap();
        demuxer.seek_to(0, 2).unwrap();
        for _ in 2..=4 {
            demuxer.next_packet().unwrap();
        }
        demuxer.seek_to(0, 8).unwrap();
        assert_eq!(next(&mut *demuxer, Codec::Hevc).2, [(32, 1), (33, 1), (34, 1), (19, 18)]);
    }

    #[test]
    fn a_resume_before_the_first_packet_has_the_sets() {
        let mut demuxer = open(Codec::Hevc, empty_record(Codec::Hevc), &film(), true);
        demuxer.seek_to(0, 2).unwrap();
        assert_eq!(next(&mut *demuxer, Codec::Hevc).2, [(35, 0), (32, 1), (33, 1), (34, 1), (19, 12)]);
    }

    #[test]
    fn a_failed_seek_loses_no_packet() {
        let mut demuxer = open(Codec::Hevc, empty_record(Codec::Hevc), &film(), false);
        assert!(demuxer.seek_to(0, 2).is_err());
        assert_eq!(next(&mut *demuxer, Codec::Hevc), film()[0]);
        assert_eq!(next(&mut *demuxer, Codec::Hevc), film()[1]);
    }

    /// A new PPS alone goes after the sets on hand, so that a decoder takes it.
    #[test]
    fn a_partial_change_is_added_to_the_sets() {
        let packets = [
            (0, true, vec![(32, 1), (33, 1), (34, 1), (19, 10)]),
            (1, true, vec![(34, 2), (19, 11)]),
            (2, true, vec![(19, 12)]),
        ];
        let mut demuxer = open(Codec::Hevc, empty_record(Codec::Hevc), &packets, true);
        demuxer.next_packet().unwrap();
        assert_eq!(next(&mut *demuxer, Codec::Hevc).2, [(32, 1), (33, 1), (34, 1), (34, 2), (19, 11)]);
        assert_eq!(next(&mut *demuxer, Codec::Hevc).2, [(32, 1), (33, 1), (34, 1), (34, 2), (19, 12)]);
    }

    #[test]
    fn h264_keyframes_get_their_sets_too() {
        let packets = [
            (0, true, vec![(9, 0), (7, 1), (8, 1), (5, 10)]),
            (1, false, vec![(1, 11)]),
            (2, true, vec![(9, 0), (5, 12)]),
        ];
        for record in [empty_record(Codec::H264), Vec::new()] {
            let mut demuxer = open(Codec::H264, record, &packets, true);
            assert_eq!(next(&mut *demuxer, Codec::H264), packets[0]);
            assert_eq!(next(&mut *demuxer, Codec::H264), packets[1]);
            assert_eq!(next(&mut *demuxer, Codec::H264).2, [(9, 0), (7, 1), (8, 1), (5, 12)]);
        }
    }

    #[test]
    fn a_header_with_sets_leaves_every_byte_alone() {
        let mut hvcc = empty_record(Codec::Hevc);
        hvcc[22] = 3;
        for kind in [32, 33, 34] {
            hvcc.extend([0x80 | kind, 0, 1, 0, 4]);
            hvcc.extend(nal(Codec::Hevc, (kind, 1)));
        }
        let mut avcc = vec![1, 100, 0, 40, 0xFF, 0xE1, 0, 3];
        avcc.extend(nal(Codec::H264, (7, 1)));
        avcc.extend([1, 0, 3]);
        avcc.extend(nal(Codec::H264, (8, 1)));
        for (codec, record, idr) in [(Codec::Hevc, hvcc, 19), (Codec::H264, avcc, 5)] {
            let mut demuxer = open(codec, record, &[(0, true, vec![(idr, 1)]), (1, true, vec![(idr, 2)])], true);
            for payload in [1, 2] {
                let mut want = Vec::new();
                push_nal(&mut want, &nal(codec, (idr, payload)), Framing::LengthPrefixed(4));
                assert_eq!(demuxer.next_packet().unwrap().data, want);
            }
        }
    }
}
