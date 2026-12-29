//! Puts parameter sets on every HEVC and H.264 keyframe of a film whose header has none.
//!
//! Such a film sends its sets between the pictures, and some send them only once, or in the packet before the
//! keyframe. A decoder that opens at a later keyframe (a seek, a resume, a new surface) then never gets them.
//!
//! A keyframe gets those sets in force there that it does not have itself: the last of each kind and ID. After a
//! seek the packets in between were not read, so they are those of the last known change before it. A change that
//! nobody has read yet cannot be known: the film's next sets correct it.
//!
//! What this keeps and reads ahead has fixed limits. A film that passes one of them gets no added sets.
//!
//! A film whose header has the sets passes through unchanged.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use oxideav_core::{
    AttachedPicture, Attachment, Chapter, CodecParameters, Demuxer, Error, MediaType, Packet, PacketMetadata, Result,
    StreamInfo,
};

use super::entry::rbsp;
use crate::headers::codec::{extract_nals, push_nal, video_framing, BitReader, Framing};

/// Bytes of all the sets in force at one time. Films use less than 1 KiB.
const MAX_SET_BYTES: usize = 16 * 1024;

/// Changes of the sets in one film.
const MAX_CHANGES: usize = 256;

/// Places where the sets are known. Most only confirm the sets before them, and share their memory. Past this
/// such a place is forgotten, so seeking never uses up a limit.
const MAX_PLACES: usize = 1024;

/// What the look ahead may read, and for how long. Without sets there is no picture at all, so the wait is long;
/// a newer seek ends it. The time is checked between packets.
const MAX_LOOK_AHEAD: usize = 256;
const MAX_LOOK_AHEAD_BYTES: usize = 8 * 1024 * 1024;
const MAX_LOOK_AHEAD_TIME: Duration = Duration::from_secs(10);

/// Kind and ID. In this order each set comes after the one it refers to.
type SetId = (u8, u32);
type Sets = BTreeMap<SetId, Arc<[u8]>>;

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

    /// `None` for a NAL unit of another layer: it says nothing about the base layer.
    fn kind(self, nal: &[u8]) -> Option<u8> {
        match self {
            Self::Hevc => (nal[0] & 1 == 0 && nal.get(1)? >> 3 == 0).then_some((nal[0] >> 1) & 0x3F),
            Self::H264 => Some(nal[0] & 0x1F),
        }
    }

    /// The kinds of set that a decoder cannot start without.
    fn needed(self) -> &'static [u8] {
        match self {
            Self::Hevc => &[32, 33, 34],
            Self::H264 => &[7, 8],
        }
    }

    fn is_delimiter(self, nal: &[u8]) -> bool {
        self.kind(nal) == Some(if self == Self::Hevc { 35 } else { 9 })
    }

    fn is_picture(self, nal: &[u8]) -> bool {
        self.kind(nal).is_some_and(|kind| match self {
            Self::Hevc => kind < 32,
            Self::H264 => (1..=5).contains(&kind),
        })
    }

    /// `None`: not a parameter set, or one that is cut before its ID.
    fn set_id(self, nal: &[u8]) -> Option<SetId> {
        let kind = self.kind(nal).filter(|kind| self.needed().contains(kind))?;
        // The ID is within the first 96 bytes of each kind.
        let start = nal.get(if self == Self::Hevc { 2 } else { 1 }..)?;
        let start = rbsp(&start[..start.len().min(128)]);
        let mut bits = BitReader::new(&start);
        let id = match kind {
            32 => bits.read(4)?,
            33 => {
                bits.skip(4)?;
                let layers = bits.read(3)?;
                // The nesting flag, then the general profile and level.
                bits.skip(1 + 88 + 8)?;
                if layers > 0 {
                    let mut present = 0;
                    for layer in 0..8 {
                        let (profile, level) = (bits.read(1)?, bits.read(1)?);
                        if layer < layers {
                            present += 88 * profile as usize + 8 * level as usize;
                        }
                    }
                    bits.skip(present)?;
                }
                bits.read_ue()?
            }
            7 => {
                bits.skip(24)?;
                bits.read_ue()?
            }
            _ => bits.read_ue()?,
        };
        Some((kind, id))
    }

    fn complete(self, kinds: impl Iterator<Item = u8> + Clone) -> bool {
        self.needed().iter().all(|needed| kinds.clone().any(|kind| kind == *needed))
    }

    fn header_complete(self, params: &CodecParameters) -> bool {
        let extra = &params.extradata;
        let nals = match video_framing(params) {
            Framing::AnnexB => extract_nals(extra, Framing::AnnexB),
            Framing::LengthPrefixed(_) => self.record_nals(extra).unwrap_or_default(),
        };
        self.complete(nals.iter().filter_map(|nal| self.kind(nal)))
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
    /// The sets in force where the reader is. `None` after a seek, until a packet comes.
    current: Option<Sets>,
    /// The sets in force from the keyframe with this time on.
    changes: BTreeMap<i64, Arc<Sets>>,
    /// Kinds of set read since the last seek. With all of them, `current` is no longer a guess.
    seen: Vec<u8>,
    /// `current` belongs in `changes` at the next keyframe.
    unsaved: bool,
    /// The film passed a limit: it gets no added sets.
    off: bool,
    active: bool,
}

impl Stream {
    fn new(codec: Codec, framing: Framing) -> Self {
        let (current, changes, seen) = Default::default();
        Self { codec, framing, current, changes, seen, unsaved: false, off: false, active: true }
    }

    /// The reader jumped: what is in force there is no longer known.
    fn jump(&mut self) {
        self.current = None;
        self.seen.clear();
        self.unsaved = false;
    }

    fn give_up(&mut self) {
        self.jump();
        self.changes.clear();
        self.off = true;
    }

    fn push(&mut self, packet: &mut Packet, keyframe: bool) {
        if self.off {
            return;
        }
        let nals = extract_nals(&packet.data, self.framing);
        let picture = nals.iter().position(|nal| self.codec.is_picture(nal)).unwrap_or(nals.len());
        // Sets after the picture count from the next one.
        let (before, after) = nals.split_at(picture);
        let time = packet.pts.or(packet.dts);
        if self.current.is_none() {
            self.current = time.and_then(|t| self.changes.range(..=t).next_back()).map(|(_, sets)| Sets::clone(sets));
        }
        self.learn(before);
        let mut data = None;
        if keyframe && !after.is_empty() {
            if let Some(time) = time {
                self.save(time);
            }
            data = self.with_sets(&packet.data, before);
        }
        self.learn(after);
        if let Some(data) = data {
            packet.data = data;
        }
    }

    fn learn(&mut self, nals: &[&[u8]]) {
        for nal in nals {
            let Some(id) = self.codec.set_id(nal).filter(|_| !self.off) else { continue };
            let sets = self.current.get_or_insert_default();
            if sets.get(&id).is_none_or(|known| **known != **nal) {
                let others: usize = sets.iter().filter(|(other, _)| **other != id).map(|(_, set)| set.len()).sum();
                if others + nal.len() > MAX_SET_BYTES {
                    self.give_up();
                    return;
                }
                sets.insert(id, Arc::from(*nal));
                self.unsaved = true;
            }
            if !self.seen.contains(&id.0) {
                self.seen.push(id.0);
                // The same sets as before the seek: they hold here too, whatever is found in between.
                self.unsaved |= self.seen.len() == self.codec.needed().len();
            }
        }
    }

    fn save(&mut self, time: i64) {
        let Some(sets) = self.current.as_ref().filter(|_| self.unsaved) else { return };
        let nearest = [self.changes.range(..=time).next_back(), self.changes.range(time..).next()];
        let same = nearest.into_iter().flatten().map(|(_, known)| known).find(|known| ***known == *sets).cloned();
        let sets = same.unwrap_or_else(|| Arc::new(sets.clone()));
        self.changes.insert(time, sets);
        self.unsaved = false;
        let pairs = || self.changes.iter().zip(self.changes.iter().skip(1));
        if pairs().filter(|((_, a), (_, b))| a != b).count() >= MAX_CHANGES {
            self.give_up();
        } else if self.changes.len() > MAX_PLACES {
            let repeated = pairs().find(|((_, a), (_, b))| a == b).map(|(_, (time, _))| *time);
            repeated.and_then(|time| self.changes.remove(&time));
        }
    }

    /// The packet with every set in force, each once and after what it refers to. `None`: it has them all, or
    /// they are not all known. `before` are its NAL units before the picture. All other bytes stay.
    fn with_sets(&self, data: &[u8], before: &[&[u8]]) -> Option<Vec<u8>> {
        let sets = self.current.as_ref().filter(|sets| self.codec.complete(sets.keys().map(|id| id.0)))?;
        let own: Vec<SetId> = before.iter().filter_map(|nal| self.codec.set_id(nal)).collect();
        if sets.keys().all(|id| own.contains(id)) {
            return None;
        }
        let mut whole = Vec::with_capacity(data.len() + sets.values().map(|set| set.len() + 4).sum::<usize>());
        let delimiters = before.iter().take_while(|nal| self.codec.is_delimiter(nal)).count();
        // Each NAL unit goes with the start code or length in front of it.
        let mut from = 0;
        for (at, nal) in before.iter().enumerate() {
            if at == delimiters {
                sets.values().for_each(|set| push_nal(&mut whole, set, self.framing));
            }
            let end = nal.as_ptr().addr() - data.as_ptr().addr() + nal.len();
            if self.codec.set_id(nal).is_none() {
                whole.extend_from_slice(&data[from..end]);
            }
            from = end;
        }
        if delimiters == before.len() {
            sets.values().for_each(|set| push_nal(&mut whole, set, self.framing));
        }
        whole.extend_from_slice(&data[from..]);
        Some(whole)
    }
}

/// `seeks` changes with each new seek, and when the player stops.
pub(super) fn wrap(inner: Box<dyn Demuxer>, seeks: impl Fn() -> u64 + Send + 'static) -> Box<dyn Demuxer> {
    wrap_with(inner, seeks, MAX_LOOK_AHEAD_TIME)
}

fn wrap_with(inner: Box<dyn Demuxer>, seeks: impl Fn() -> u64 + Send + 'static, wait: Duration) -> Box<dyn Demuxer> {
    let streams: HashMap<u32, Stream> = inner
        .streams()
        .iter()
        .filter(|s| s.params.media_type == MediaType::Video)
        .filter_map(|s| {
            let codec = Codec::of(&s.params).filter(|codec| !codec.header_complete(&s.params))?;
            Some((s.index, Stream::new(codec, video_framing(&s.params))))
        })
        .collect();
    if streams.is_empty() {
        return inner;
    }
    Box::new(ParameterSets {
        inner,
        streams,
        seeks: Box::new(seeks),
        wait,
        ready: VecDeque::new(),
        looked_ahead: false,
        last_metadata: PacketMetadata::default(),
    })
}

struct ParameterSets {
    inner: Box<dyn Demuxer>,
    streams: HashMap<u32, Stream>,
    seeks: Box<dyn Fn() -> u64 + Send>,
    /// How long one look ahead may take.
    wait: Duration,
    /// What the look ahead read, an error too.
    ready: VecDeque<Result<(Packet, PacketMetadata)>>,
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

    /// Reads on to the first sets, once, when a seek would leave before any came: a resume right after the open.
    /// False when a newer seek stopped it. The next look ahead then goes on from the same place.
    fn look_ahead(&mut self) -> bool {
        if self.looked_ahead {
            return true;
        }
        let (seek, start) = ((self.seeks)(), Instant::now());
        let mut bytes: usize = self.ready.iter().flatten().map(|(packet, _)| packet.data.len()).sum();
        while self.streams.values().any(|stream| stream.active && !stream.off && stream.changes.is_empty())
            && self.ready.len() < MAX_LOOK_AHEAD
            && bytes < MAX_LOOK_AHEAD_BYTES
            && start.elapsed() < self.wait
        {
            if (self.seeks)() != seek {
                return false;
            }
            let read = self.read();
            let failed = read.is_err();
            bytes += read.as_ref().map_or(0, |(packet, _)| packet.data.len());
            self.ready.push_back(read);
            if failed {
                break;
            }
        }
        self.looked_ahead = true;
        true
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
            Some(read) => read?,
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
        if !self.look_ahead() {
            // The reader must not leave before the sets came, and nobody waits for this seek any more.
            return Err(Error::other("a newer seek came"));
        }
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
    use oxideav_core::{CodecId, TimeBase};
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::SeqCst};

    /// Time, keyframe mark, and the bytes. `None`: a read error.
    type Fake = Option<(i64, bool, Vec<u8>)>;

    struct FakeDemuxer {
        streams: Vec<StreamInfo>,
        packets: Vec<Fake>,
        at: usize,
        seekable: bool,
        reads: Arc<AtomicUsize>,
        /// A newer seek comes during this read.
        seek_at_read: Option<usize>,
        seeks: Arc<AtomicU64>,
    }

    impl Demuxer for FakeDemuxer {
        fn format_name(&self) -> &str {
            "fake"
        }

        fn streams(&self) -> &[StreamInfo] {
            &self.streams
        }

        fn next_packet(&mut self) -> Result<Packet> {
            if Some(self.reads.fetch_add(1, SeqCst) + 1) == self.seek_at_read {
                self.seeks.fetch_add(1, SeqCst);
            }
            let packet = self.packets.get(self.at).ok_or(Error::Eof)?;
            self.at += 1;
            let (pts, keyframe, data) = packet.clone().ok_or_else(|| Error::invalid("a damaged place"))?;
            let mut packet = Packet::new(0, TimeBase::new(1, 1_000), data);
            packet.pts = Some(pts);
            packet.flags.keyframe = keyframe;
            Ok(packet)
        }

        fn seek_to(&mut self, _: u32, pts: i64) -> Result<i64> {
            if !self.seekable {
                return Err(Error::unsupported("no seek"));
            }
            self.at = self.packets.iter().rposition(|p| p.as_ref().is_some_and(|p| p.1 && p.0 <= pts)).unwrap();
            Ok(self.packets[self.at].as_ref().unwrap().0)
        }
    }

    const FOUR: Framing = Framing::LengthPrefixed(4);

    /// `ue(id)` and then `version`, after `lead` bits of a set.
    fn with_id(head: &[u8], lead: &str, id: u32, version: u8) -> Vec<u8> {
        let code = format!("{:b}", id + 1);
        let mut bits = format!("{lead}{}{code}1", "0".repeat(code.len() - 1));
        while bits.len() % 8 != 0 {
            bits.push('1');
        }
        let mut nal = head.to_vec();
        nal.extend(bits.as_bytes().chunks(8).map(|b| u8::from_str_radix(std::str::from_utf8(b).unwrap(), 2).unwrap()));
        nal.extend([version, 0x80]);
        nal
    }

    fn vps(id: u8, version: u8) -> Vec<u8> {
        vec![32 << 1, 1, id << 4 | 0xF, version, 0x80]
    }

    /// One temporal layer more than the base, with its own profile and level: the ID comes after them.
    fn sps(id: u32, version: u8) -> Vec<u8> {
        let lead = format!("0000{}{}{}{}{}", "001", "1", "1".repeat(96), "1100000000000000", "1".repeat(96));
        with_id(&[33 << 1, 1], &lead, id, version)
    }

    fn pps(id: u32, version: u8) -> Vec<u8> {
        with_id(&[34 << 1, 1], "", id, version)
    }

    fn picture(payload: u8) -> Vec<u8> {
        vec![19 << 1, 1, payload, 0x80]
    }

    fn other(payload: u8) -> Vec<u8> {
        vec![1 << 1, 1, payload, 0x80]
    }

    fn sets(version: u8) -> Vec<Vec<u8>> {
        vec![vps(0, version), sps(0, version), pps(0, version)]
    }

    fn data(nals: &[Vec<u8>], framing: Framing) -> Vec<u8> {
        let mut data = Vec::new();
        nals.iter().for_each(|nal| push_nal(&mut data, nal, framing));
        data
    }

    fn at(pts: i64, keyframe: bool, parts: &[&[Vec<u8>]]) -> Fake {
        Some((pts, keyframe, data(&parts.concat(), FOUR)))
    }

    fn fake(codec: Codec, extradata: Vec<u8>, packets: Vec<Fake>) -> FakeDemuxer {
        let mut params = CodecParameters::video(CodecId::new(if codec == Codec::Hevc { "hevc" } else { "h264" }));
        params.extradata = extradata;
        let stream = StreamInfo { index: 0, time_base: TimeBase::new(1, 1_000), duration: None, start_time: None, params };
        FakeDemuxer {
            streams: vec![stream],
            packets,
            at: 0,
            seekable: true,
            reads: Arc::default(),
            seek_at_read: None,
            seeks: Arc::default(),
        }
    }

    fn start(inner: FakeDemuxer) -> Box<dyn Demuxer> {
        let seeks = inner.seeks.clone();
        wrap(Box::new(inner), move || seeks.load(SeqCst))
    }

    fn open(packets: Vec<Fake>) -> Box<dyn Demuxer> {
        start(fake(Codec::Hevc, empty_record(Codec::Hevc), packets))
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

    fn next(demuxer: &mut dyn Demuxer) -> Fake {
        let packet = demuxer.next_packet().unwrap();
        Some((packet.pts.unwrap(), packet.flags.keyframe, packet.data))
    }

    /// Sets 1 at the start. Sets 2 come after the picture at 3, so they count from the keyframe at 4.
    fn film() -> Vec<Fake> {
        let delimiter = [vec![35 << 1, 1, 0x50]];
        vec![
            at(0, true, &[&delimiter, &sets(1), &[picture(10)]]),
            at(1, false, &[&[other(11)]]),
            at(2, true, &[&delimiter, &[picture(12)]]),
            at(3, false, &[&[other(13)], &sets(2)]),
            at(4, true, &[&[picture(14)]]),
            at(5, false, &[&[other(15)]]),
            at(6, true, &[&[picture(16)]]),
        ]
    }

    #[test]
    fn each_keyframe_gets_the_sets_in_force_there() {
        let mut demuxer = open(film());
        let mut want = film();
        want[2] = at(2, true, &[&[vec![35 << 1, 1, 0x50]], &sets(1), &[picture(12)]]);
        want[4] = at(4, true, &[&sets(2), &[picture(14)]]);
        want[6] = at(6, true, &[&sets(2), &[picture(16)]]);
        for packet in want {
            assert_eq!(next(&mut *demuxer), packet);
        }
    }

    #[test]
    fn a_seek_uses_the_last_change_before_it() {
        let mut demuxer = open(film());
        for _ in film() {
            demuxer.next_packet().unwrap();
        }
        for (to, version, payload) in [(4, 2, 14), (6, 2, 16), (4, 2, 14)] {
            demuxer.seek_to(0, to).unwrap();
            assert_eq!(next(&mut *demuxer), at(to, true, &[&sets(version), &[picture(payload)]]));
        }
        demuxer.seek_to(0, 2).unwrap();
        assert_eq!(next(&mut *demuxer), at(2, true, &[&[vec![35 << 1, 1, 0x50]], &sets(1), &[picture(12)]]));
    }

    /// The film's sets at 4 were never read. The sets on hand are not known to be old, and the next change wins.
    #[test]
    fn a_change_that_was_jumped_over_is_corrected_by_the_next_sets() {
        let mut packets = film();
        packets.push(at(7, true, &[&sets(3), &[picture(17)]]));
        packets.push(at(8, true, &[&[picture(18)]]));
        let mut demuxer = open(packets.clone());
        demuxer.next_packet().unwrap();
        demuxer.seek_to(0, 6).unwrap();
        assert_eq!(next(&mut *demuxer), at(6, true, &[&sets(1), &[picture(16)]]));
        assert_eq!(next(&mut *demuxer), packets[7]);
        assert_eq!(next(&mut *demuxer), at(8, true, &[&sets(3), &[picture(18)]]));
    }

    /// After a jump to 6, sets 1 come again, in the packet before the keyframe at 7. That stays known when the
    /// jump back finds sets 2 at 4.
    #[test]
    fn sets_seen_after_a_jump_are_kept_for_their_place() {
        let mut packets = film();
        packets.push(at(6, false, &[&[other(20)], &sets(1)]));
        packets.push(at(7, true, &[&[picture(17)]]));
        packets.push(at(8, true, &[&[picture(18)]]));
        let mut demuxer = open(packets);
        demuxer.next_packet().unwrap();
        demuxer.seek_to(0, 6).unwrap();
        for _ in 0..3 {
            demuxer.next_packet().unwrap();
        }
        demuxer.seek_to(0, 2).unwrap();
        for _ in 2..=4 {
            demuxer.next_packet().unwrap();
        }
        demuxer.seek_to(0, 8).unwrap();
        assert_eq!(next(&mut *demuxer), at(8, true, &[&sets(1), &[picture(18)]]));
    }

    /// Two groups of sets. The film repeats only group 1, then only one SPS.
    #[test]
    fn sets_are_kept_by_id_and_come_in_order() {
        let first = [vps(0, 1), sps(0, 1), pps(0, 1), sps(1, 1), pps(1, 1)];
        let mut demuxer = open(vec![
            at(0, true, &[&first, &[picture(10)]]),
            at(1, true, &[&[vps(0, 1), sps(1, 2), pps(1, 2)], &[picture(11)]]),
            at(2, true, &[&[sps(0, 3)], &[picture(12)]]),
        ]);
        demuxer.next_packet().unwrap();
        let second = [vps(0, 1), sps(0, 1), sps(1, 2), pps(0, 1), pps(1, 2)];
        assert_eq!(next(&mut *demuxer), at(1, true, &[&second, &[picture(11)]]));
        let third = [vps(0, 1), sps(0, 3), sps(1, 2), pps(0, 1), pps(1, 2)];
        assert_eq!(next(&mut *demuxer), at(2, true, &[&third, &[picture(12)]]));
    }

    #[test]
    fn sets_of_a_second_layer_do_not_replace_the_base_layer() {
        let mut upper = sets(9);
        upper.iter_mut().for_each(|nal| nal[1] |= 1 << 3);
        let mut demuxer = open(vec![
            at(0, true, &[&sets(1), &upper, &[picture(10)]]),
            at(1, true, &[&upper, &[picture(11)]]),
        ]);
        demuxer.next_packet().unwrap();
        assert_eq!(next(&mut *demuxer), at(1, true, &[&sets(1), &upper, &[picture(11)]]));
    }

    #[test]
    fn a_resume_before_the_first_packet_has_the_sets() {
        for (record, framing) in [(empty_record(Codec::Hevc), FOUR), (Vec::new(), Framing::AnnexB)] {
            let packets = [[sets(1), vec![picture(10)]].concat(), vec![picture(12)]];
            let packets = packets.iter().enumerate().map(|(i, nals)| Some((i as i64, true, data(nals, framing)))).collect();
            let mut demuxer = start(fake(Codec::Hevc, record, packets));
            demuxer.seek_to(0, 1).unwrap();
            let want = data(&[sets(1), vec![picture(12)]].concat(), framing);
            assert_eq!(next(&mut *demuxer), Some((1, true, want)));
        }
    }

    #[test]
    fn a_failed_seek_loses_no_packet_and_no_error() {
        let plain = |pts| at(pts, false, &[&[other(1)]]);
        let mut inner = fake(Codec::Hevc, empty_record(Codec::Hevc), vec![plain(0), None, plain(2)]);
        inner.seekable = false;
        let mut demuxer = start(inner);
        assert!(demuxer.seek_to(0, 2).is_err());
        assert_eq!(next(&mut *demuxer), plain(0));
        assert!(matches!(demuxer.next_packet(), Err(Error::InvalidData(_))));
        assert_eq!(next(&mut *demuxer), plain(2));
    }

    #[test]
    fn the_look_ahead_is_limited() {
        let small = at(0, true, &[&[picture(1)]]);
        let large = Some((0, true, data(&[vec![19 << 1; MAX_LOOK_AHEAD_BYTES / 4]], FOUR)));
        let long = Duration::from_secs(3600);
        for (packet, wait, want) in [(&small, long, MAX_LOOK_AHEAD), (&large, long, 4), (&small, Duration::ZERO, 0)] {
            let inner = fake(Codec::Hevc, empty_record(Codec::Hevc), vec![packet.clone(); 2 * MAX_LOOK_AHEAD]);
            let reads = inner.reads.clone();
            let mut demuxer = wrap_with(Box::new(inner), || 0, wait);
            for _ in 0..2 {
                demuxer.seek_to(0, 0).unwrap();
                assert_eq!(reads.load(SeqCst), want, "only the first seek reads ahead");
            }
            assert_eq!(next(&mut *demuxer), *packet);
        }
    }

    /// The newer seek comes at the second packet, the sets in the third.
    #[test]
    fn a_newer_seek_goes_on_with_the_look_ahead() {
        let mut inner = fake(Codec::Hevc, empty_record(Codec::Hevc), vec![
            at(0, true, &[&[picture(10)]]),
            at(1, false, &[&[other(11)]]),
            at(2, false, &[&[other(12)], &sets(1)]),
            at(3, true, &[&[picture(13)]]),
            at(4, true, &[&[picture(14)]]),
        ]);
        inner.seek_at_read = Some(2);
        let reads = inner.reads.clone();
        let mut demuxer = start(inner);
        assert!(demuxer.seek_to(0, 3).is_err());
        assert_eq!(reads.load(SeqCst), 2, "the newer seek does not wait");
        demuxer.seek_to(0, 4).unwrap();
        assert_eq!(next(&mut *demuxer), at(4, true, &[&sets(1), &[picture(14)]]));
    }

    /// Most keyframes have sets, which change once, halfway. The two without still get the right ones.
    #[test]
    fn seeking_does_not_use_up_a_limit() {
        for seeks in [300, MAX_PLACES as i64 + 10] {
            let version = |i| if i < seeks / 2 { 1 } else { 2 };
            let packets = (0..=seeks).map(|i| match i {
                _ if i == 10 || i == seeks => at(i, true, &[&[picture(7)]]),
                _ => at(i, true, &[&sets(version(i)), &[picture(7)]]),
            });
            let mut demuxer = open(packets.collect());
            for to in 0..seeks {
                demuxer.seek_to(0, to).unwrap();
                demuxer.next_packet().unwrap();
            }
            for bare in [10, seeks] {
                demuxer.seek_to(0, bare).unwrap();
                assert_eq!(next(&mut *demuxer), at(bare, true, &[&sets(version(bare)), &[picture(7)]]), "{seeks} seeks");
            }
        }
    }

    /// Past a limit no sets are added, the old ones least of all.
    #[test]
    fn a_film_past_a_limit_gets_no_added_sets() {
        let mut huge = pps(0, 2);
        huge.resize(MAX_SET_BYTES, 0x55);
        let mut demuxer = open(vec![
            at(0, true, &[&sets(1), &[picture(10)]]),
            at(1, true, &[&[huge.clone()], &[picture(11)]]),
            at(2, true, &[&[picture(12)]]),
        ]);
        demuxer.next_packet().unwrap();
        assert_eq!(next(&mut *demuxer), at(1, true, &[&[huge], &[picture(11)]]));
        assert_eq!(next(&mut *demuxer), at(2, true, &[&[picture(12)]]));

        for (changes, added) in [(MAX_CHANGES, true), (MAX_CHANGES + 1, false)] {
            let last = sets(((changes - 1) % 2) as u8);
            let mut packets: Vec<Fake> =
                (0..changes).map(|i| at(i as i64, true, &[&sets((i % 2) as u8), &[picture(1)]])).collect();
            packets.push(at(changes as i64, true, &[&[picture(2)]]));
            let mut demuxer = open(packets);
            for _ in 0..changes {
                demuxer.next_packet().unwrap();
            }
            let want: &[Vec<u8>] = if added { &last } else { &[] };
            assert_eq!(next(&mut *demuxer), at(changes as i64, true, &[want, &[picture(2)]]), "{changes} changes");
        }
    }

    /// A NAL unit that says it is longer than the packet: its bytes stay.
    #[test]
    fn a_truncated_packet_keeps_its_bytes() {
        let mut cut = data(&[picture(11)], FOUR);
        cut.extend([0, 0, 1, 0, 2, 1, 7]);
        let mut demuxer = open(vec![at(0, true, &[&sets(1), &[picture(10)]]), Some((1, true, cut.clone()))]);
        demuxer.next_packet().unwrap();
        let want = [data(&sets(1), FOUR), cut].concat();
        assert_eq!(next(&mut *demuxer), Some((1, true, want)));
    }

    #[test]
    fn mixed_start_codes_stay_as_they_are() {
        let short = |nal: &[u8]| [&[0, 0, 1], nal].concat();
        let long = |nal: &[u8]| [&[0, 0, 0, 1], nal].concat();
        let sei = [39 << 1, 1, 5, 0x80];
        let first = [short(&vps(0, 1)), long(&sps(0, 1)), short(&pps(0, 1)), long(&picture(10))].concat();
        let second = [short(&sei), long(&pps(0, 2)), short(&picture(11)), long(&other(12))].concat();
        let packets = vec![Some((0, true, first.clone())), Some((1, true, second))];
        let mut demuxer = start(fake(Codec::Hevc, Vec::new(), packets));
        assert_eq!(next(&mut *demuxer), Some((0, true, first)));
        let added = data(&[vps(0, 1), sps(0, 1), pps(0, 2)], Framing::AnnexB);
        let want = [added, short(&sei), short(&picture(11)), long(&other(12))].concat();
        assert_eq!(next(&mut *demuxer), Some((1, true, want)));
    }

    #[test]
    fn h264_keyframes_get_their_sets_too() {
        let set = |kind: u8, id, version| with_id(&if kind == 7 { vec![0x67, 100, 0, 40] } else { vec![0x68] }, "", id, version);
        let (delimiter, sets) = (vec![9, 0x10], [set(7, 0, 1), set(7, 1, 1), set(8, 0, 1), set(8, 1, 1)]);
        let packets = vec![
            at(0, true, &[&[delimiter.clone()], &sets, &[vec![0x65, 10, 0x80]]]),
            at(1, false, &[&[vec![0x41, 11, 0x80]]]),
            at(2, true, &[&[delimiter.clone(), set(7, 1, 2)], &[vec![0x65, 12, 0x80]]]),
        ];
        let mut demuxer = start(fake(Codec::H264, empty_record(Codec::H264), packets.clone()));
        assert_eq!(next(&mut *demuxer), packets[0]);
        assert_eq!(next(&mut *demuxer), packets[1]);
        let want = [delimiter, set(7, 0, 1), set(7, 1, 2), set(8, 0, 1), set(8, 1, 1), vec![0x65, 12, 0x80]];
        assert_eq!(next(&mut *demuxer), at(2, true, &[&want]));
    }

    #[test]
    fn a_header_with_sets_leaves_every_byte_alone() {
        let mut hvcc = empty_record(Codec::Hevc);
        hvcc[22] = 3;
        for nal in sets(1) {
            hvcc.extend([0x80 | nal[0] >> 1, 0, 1, 0, nal.len() as u8]);
            hvcc.extend(nal);
        }
        let avcc = vec![1, 100, 0, 40, 0xFF, 0xE1, 0, 3, 0x67, 1, 0x80, 1, 0, 3, 0x68, 1, 0x80];
        for (codec, record, idr) in [(Codec::Hevc, hvcc, 38), (Codec::H264, avcc, 5)] {
            let packets = vec![at(0, true, &[&[vec![idr, 1, 1]]]), at(1, true, &[&[vec![idr, 1, 2]]])];
            let mut demuxer = start(fake(codec, record, packets.clone()));
            assert_eq!([next(&mut *demuxer), next(&mut *demuxer)].as_slice(), packets);
        }
    }
}
