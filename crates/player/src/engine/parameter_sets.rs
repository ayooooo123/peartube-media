//! Puts parameter sets on every HEVC and H.264 keyframe of a film whose header has none.
//!
//! Such a film sends its sets between the pictures, and some send them only once, or in the packet before the
//! keyframe. A decoder that opens at a later keyframe (a seek, a resume, a new surface) then never gets them.
//!
//! A keyframe gets those sets in force there that it does not have itself: the last of each kind and ID. After a
//! seek the packets in between were not read, so they are the last ones known before it. A change that nobody has
//! read yet cannot be known: the film's next sets correct it.
//!
//! What this keeps and reads ahead has fixed limits. A film that passes one of them gets no added sets.
//!
//! A film whose header has the sets passes through unchanged.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use hevc_packets::Bits;
use oxideav_core::{
    AttachedPicture, Attachment, Chapter, CodecParameters, Demuxer, MediaType, Packet, PacketMetadata, Result,
    StreamInfo,
};

use crate::headers::codec::{extract_nals, push_nal, video_framing, Framing};

/// Bytes of all the different sets of one film. One group of sets is less than 1 KiB.
const MAX_SET_BYTES: usize = 256 * 1024;

/// Sets to remember, each with its place. Past this a repeat is forgotten, so seeking never uses up a limit.
const MAX_SETS: usize = 1024;

/// What the look ahead may read, and for how long. Without sets there is no picture at all, so the wait is long;
/// a newer seek ends it. The time is checked between packets.
const MAX_LOOK_AHEAD: usize = 256;
const MAX_LOOK_AHEAD_BYTES: usize = 8 * 1024 * 1024;
const MAX_LOOK_AHEAD_TIME: Duration = Duration::from_secs(10);

/// Kind and ID. In this order each set comes after the one it refers to.
type SetId = (u8, u32);

/// A time, and whether a picture of that time came before.
type Place = (i64, bool);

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

    /// `None`: not a parameter set, or one that is cut or damaged before its ID.
    fn set_id(self, nal: &[u8]) -> Option<SetId> {
        if self == Self::Hevc {
            return hevc_packets::set_id(nal);
        }
        let mut bits = Bits::new(nal.get(1..)?);
        let kind = nal[0] & 0x1F;
        let (id, max) = match kind {
            7 => {
                bits.skip(24)?;
                (bits.ue()?, 31)
            }
            8 => {
                let id = bits.ue()?;
                if bits.ue()? > 31 {
                    return None;
                }
                (id, 255)
            }
            _ => return None,
        };
        (id <= max).then_some((kind, id))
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
    /// Every set that was read, at its place. In force at a place is the last one of each ID up to there.
    history: BTreeMap<SetId, BTreeMap<Place, Arc<[u8]>>>,
    /// Where the reader is. `None` after a jump, until a packet with a time comes.
    at: Option<Place>,
    /// The last set of each ID since a jump, until the first packet with a time gives them their place.
    untimed: BTreeMap<SetId, Vec<u8>>,
    /// A picture was read since the last jump.
    pictured: bool,
    /// The film passed a limit: it gets no added sets.
    off: bool,
    active: bool,
}

impl Stream {
    fn new(codec: Codec, framing: Framing) -> Self {
        let (history, untimed) = Default::default();
        Self { codec, framing, history, at: None, untimed, pictured: false, off: false, active: true }
    }

    fn jump(&mut self) {
        self.at = None;
        self.untimed.clear();
        self.pictured = false;
    }

    fn give_up(&mut self) {
        self.history.clear();
        self.untimed.clear();
        self.off = true;
    }

    fn push(&mut self, packet: &mut Packet, keyframe: bool) {
        // Never back: a picture that is shown before the keyframe but comes after it counts from there.
        self.at = self.at.max(packet.pts.or(packet.dts).map(|time| (time, false)));
        if self.at.is_some() {
            std::mem::take(&mut self.untimed).values().for_each(|nal| self.store(nal));
        }
        let nals = extract_nals(&packet.data, self.framing);
        let picture = nals.iter().position(|nal| self.codec.is_picture(nal)).unwrap_or(nals.len());
        // Sets after the picture count from the next one.
        let (before, after) = nals.split_at(picture);
        before.iter().for_each(|nal| self.store(nal));
        let mut data = None;
        if !after.is_empty() {
            data = keyframe.then(|| self.with_sets(&packet.data, before)).flatten();
            self.at = self.at.map(|(time, _)| (time, true));
            self.pictured = true;
        }
        after.iter().for_each(|nal| self.store(nal));
        if let Some(data) = data {
            packet.data = data;
        }
    }

    fn store(&mut self, nal: &[u8]) {
        let (false, Some(id)) = (self.off, self.codec.set_id(nal)) else { return };
        let Some(at) = self.at else {
            self.untimed.insert(id, nal.to_vec());
            if self.untimed.values().map(Vec::len).sum::<usize>() > MAX_SET_BYTES {
                self.give_up();
            }
            return;
        };
        let known = self.history.entry(id).or_default();
        let nearest = [known.range(..=at).next_back(), known.range(at..).next()];
        let same = nearest.into_iter().flatten().map(|(_, set)| set).find(|set| ***set == *nal).cloned();
        known.insert(at, same.unwrap_or_else(|| Arc::from(nal)));

        let (mut count, mut bytes, mut repeat) = (0, 0, None);
        for (id, known) in &self.history {
            let mut last = None;
            for (at, set) in known {
                if last.replace(set) == Some(set) {
                    repeat = repeat.or(Some((*id, *at)));
                } else {
                    bytes += set.len();
                }
            }
            count += known.len();
        }
        if bytes > MAX_SET_BYTES || (count > MAX_SETS && repeat.is_none()) {
            self.give_up();
        } else if let Some((id, at)) = repeat.filter(|_| count > MAX_SETS) {
            self.history.get_mut(&id).and_then(|known| known.remove(&at));
        }
    }

    /// The sets in force where the reader is, each after what it refers to. `None`: they are not all known.
    fn in_force(&self) -> Option<Vec<(SetId, &[u8])>> {
        // Without a time the place is not known, so only what was read since the jump counts.
        let mut sets: Vec<(SetId, &[u8])> = self.untimed.iter().map(|(id, set)| (*id, &**set)).collect();
        if let Some(at) = self.at {
            for (id, known) in &self.history {
                sets.extend(known.range(..=at).next_back().map(|(_, set)| (*id, &**set)));
            }
        }
        self.codec.complete(sets.iter().map(|(id, _)| id.0)).then_some(sets)
    }

    /// The packet with every set in force, each once. `None`: it has them all, or they are not all known.
    /// `before` are its NAL units before the picture. All other bytes stay.
    fn with_sets(&self, data: &[u8], before: &[&[u8]]) -> Option<Vec<u8>> {
        let mut sets = self.in_force()?;
        let own: Vec<SetId> = before.iter().filter_map(|nal| self.codec.set_id(nal)).collect();
        if sets.iter().all(|(id, _)| own.contains(id)) {
            return None;
        }
        // The picture's shape is read from the first SPS, so its own sets of a kind stay in front.
        sets.sort_by_key(|(id, _)| (id.0, own.iter().position(|own| own == id).unwrap_or(usize::MAX)));
        let end = |nal: &[u8]| nal.as_ptr().addr() - data.as_ptr().addr() + nal.len();
        let (delimiters, rest) = before.split_at(before.iter().take_while(|nal| self.codec.is_delimiter(nal)).count());
        let mut from = delimiters.last().map_or(0, |nal| end(nal));
        let mut whole = data[..from].to_vec();
        sets.iter().for_each(|(_, set)| push_nal(&mut whole, set, self.framing));
        // Each NAL unit goes with the start code or length in front of it.
        for nal in rest {
            if self.codec.set_id(nal).is_none() {
                whole.extend_from_slice(&data[from..end(nal)]);
            }
            from = end(nal);
        }
        whole.extend_from_slice(&data[from..]);
        Some(whole)
    }
}

#[derive(Clone, Copy)]
pub(super) enum Interrupt {
    /// A newer seek waits.
    Seek,
    Stop,
}
pub(super) fn wrap(
    inner: Box<dyn Demuxer>,
    interrupted: impl Fn() -> Option<Interrupt> + Send + 'static,
) -> Box<dyn Demuxer> {
    wrap_with(inner, interrupted, MAX_LOOK_AHEAD_TIME)
}

fn wrap_with(
    inner: Box<dyn Demuxer>,
    interrupted: impl Fn() -> Option<Interrupt> + Send + 'static,
    wait: Duration,
) -> Box<dyn Demuxer> {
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
        interrupted: Box::new(interrupted),
        wait,
        ready: VecDeque::new(),
        look_ahead: LookAhead::Due,
        last_metadata: PacketMetadata::default(),
    })
}

#[derive(PartialEq)]
enum LookAhead {
    Due,
    /// It was interrupted, and the reader has left the start of the film.
    DueFromStart,
    Done,
}

struct ParameterSets {
    inner: Box<dyn Demuxer>,
    streams: HashMap<u32, Stream>,
    interrupted: Box<dyn Fn() -> Option<Interrupt> + Send>,
    /// How long one look ahead may take.
    wait: Duration,
    /// What the look ahead read, an error too.
    ready: VecDeque<Result<(Packet, PacketMetadata)>>,
    look_ahead: LookAhead,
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
    /// An interrupted one is made up for at the next seek.
    fn look_ahead(&mut self, stream_index: u32) {
        let before = std::mem::replace(&mut self.look_ahead, LookAhead::Done);
        if before == LookAhead::Done {
            return;
        }
        if before == LookAhead::DueFromStart {
            if self.inner.seek_to(stream_index, 0).is_err() {
                return;
            }
            self.jumped();
        }
        let (start, mut bytes) = (Instant::now(), 0);
        loop {
            // A seek would clear sets that still wait for a time.
            let due = |stream: &&Stream| {
                stream.active && !stream.off && (!stream.untimed.is_empty() || stream.in_force().is_none())
            };
            let mut due = self.streams.values().filter(due).peekable();
            if due.peek().is_none() {
                return;
            }
            let interrupted = match (self.interrupted)() {
                None => false,
                // A seek to the start may land behind sets that come before the first picture: read those now.
                Some(Interrupt::Seek) => due.all(|stream| stream.pictured && stream.untimed.is_empty()),
                Some(Interrupt::Stop) => true,
            };
            if interrupted {
                self.look_ahead = LookAhead::DueFromStart;
                return;
            }
            if self.ready.len() >= MAX_LOOK_AHEAD || bytes >= MAX_LOOK_AHEAD_BYTES || start.elapsed() >= self.wait {
                return;
            }
            let read = self.read();
            let failed = read.is_err();
            bytes += read.as_ref().map_or(0, |(packet, _)| packet.data.len());
            self.ready.push_back(read);
            if failed {
                return;
            }
        }
    }

    /// What was read ahead is not next any more, and what is in force there is not known yet.
    fn jumped(&mut self) {
        self.ready.clear();
        self.last_metadata = PacketMetadata::default();
        self.streams.values_mut().for_each(Stream::jump);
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
        self.look_ahead(stream_index);
        // After a failed seek the reader goes on with what the look ahead read.
        let landed = self.inner.seek_to(stream_index, pts)?;
        self.jumped();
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
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};

    /// Time (negative: none), keyframe mark, and the bytes. `None`: a read error.
    type Fake = Option<(i64, bool, Vec<u8>)>;

    struct FakeDemuxer {
        streams: Vec<StreamInfo>,
        packets: Vec<Fake>,
        at: usize,
        seekable: bool,
        reads: Arc<AtomicUsize>,
        /// The packets come again and again.
        endless: bool,
        /// A newer seek comes during this read.
        interrupt_at_read: Option<usize>,
        interrupted: Arc<AtomicBool>,
    }

    impl Demuxer for FakeDemuxer {
        fn format_name(&self) -> &str {
            "fake"
        }

        fn streams(&self) -> &[StreamInfo] {
            &self.streams
        }

        fn next_packet(&mut self) -> Result<Packet> {
            if Some(self.reads.fetch_add(1, SeqCst) + 1) == self.interrupt_at_read {
                self.interrupted.store(true, SeqCst);
            }
            let at = if self.endless { self.at % self.packets.len() } else { self.at };
            let packet = self.packets.get(at).ok_or(Error::Eof)?;
            self.at += 1;
            let (pts, keyframe, data) = packet.clone().ok_or_else(|| Error::invalid("a damaged place"))?;
            let mut packet = Packet::new(0, TimeBase::new(1, 1_000), data);
            packet.pts = (pts >= 0).then_some(pts);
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
            endless: false,
            interrupt_at_read: None,
            interrupted: Arc::default(),
        }
    }

    fn start(inner: FakeDemuxer) -> Box<dyn Demuxer> {
        let interrupted = inner.interrupted.clone();
        wrap(Box::new(inner), move || interrupted.load(SeqCst).then_some(Interrupt::Seek))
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
        Some((packet.pts.unwrap_or(-1), packet.flags.keyframe, packet.data))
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

    /// Two groups of sets. The film repeats only group 1, then only one SPS, then both SPS the other way round.
    #[test]
    fn sets_are_kept_by_id_and_come_in_order() {
        let first = [vps(0, 1), sps(0, 1), pps(0, 1), sps(1, 1), pps(1, 1)];
        let mut demuxer = open(vec![
            at(0, true, &[&first, &[picture(10)]]),
            at(1, true, &[&[vps(0, 1), sps(1, 2), pps(1, 2)], &[picture(11)]]),
            at(2, true, &[&[sps(0, 3)], &[picture(12)]]),
            at(3, true, &[&[sps(1, 2), sps(0, 3)], &[picture(13)]]),
        ]);
        demuxer.next_packet().unwrap();
        let second = [vps(0, 1), sps(1, 2), sps(0, 1), pps(1, 2), pps(0, 1)];
        assert_eq!(next(&mut *demuxer), at(1, true, &[&second, &[picture(11)]]));
        let third = [vps(0, 1), sps(0, 3), sps(1, 2), pps(0, 1), pps(1, 2)];
        assert_eq!(next(&mut *demuxer), at(2, true, &[&third, &[picture(12)]]));
        let fourth = [vps(0, 1), sps(1, 2), sps(0, 3), pps(0, 1), pps(1, 2)];
        assert_eq!(next(&mut *demuxer), at(3, true, &[&fourth, &[picture(13)]]));
    }

    /// One keyframe has two PPS 0. The last one counts, there and at the next keyframe.
    #[test]
    fn the_last_of_two_sets_with_one_id_counts() {
        let mut demuxer = open(vec![
            at(0, true, &[&sets(1), &[picture(10)]]),
            at(1, true, &[&[pps(0, 2), pps(0, 3)], &[picture(11)]]),
            at(2, true, &[&[picture(12)]]),
        ]);
        demuxer.next_packet().unwrap();
        let last = [vps(0, 1), sps(0, 1), pps(0, 3)];
        assert_eq!(next(&mut *demuxer), at(1, true, &[&last, &[picture(11)]]));
        assert_eq!(next(&mut *demuxer), at(2, true, &[&last, &[picture(12)]]));
    }

    /// The film starts with an SPS 0 of 4:3 pixels. A later keyframe has its own SPS 1, of square pixels.
    fn keeps_the_shape_of_its_own_sps(codec: Codec, first: &[Vec<u8>], own: &[Vec<u8>], idr: Vec<u8>) {
        let idr = [idr];
        let packets = vec![at(0, true, &[first, &idr]), at(1, true, &[own, &idr])];
        let mut demuxer = start(fake(codec, empty_record(codec), packets));
        let params = demuxer.streams()[0].params.clone();
        for shape in [Some((4, 3)), None] {
            let packet = demuxer.next_packet().unwrap();
            let sps_0 = &first[first.len() - 2];
            assert!(extract_nals(&packet.data, FOUR).contains(&&sps_0[..]), "SPS 0 is there");
            assert_eq!(super::super::aspect::pixel_aspect(&params, &packet.data), Some(shape));
        }
    }

    #[test]
    fn an_h264_keyframe_keeps_the_shape_of_its_own_sps() {
        let first = [vec![0x67, 0x42, 0, 0x1E, 0xDA, 5, 7, 0xEC, 0x38, 2], h264_set(8, 0, 1)];
        let own = [vec![0x67, 0x42, 0, 0x1E, 0x56, 0x81, 0x41, 0xFB, 1, 0, 0x80], h264_set(8, 1, 1)];
        keeps_the_shape_of_its_own_sps(Codec::H264, &first, &own, vec![0x65, 10, 0x80]);
    }

    #[test]
    fn an_hevc_keyframe_keeps_the_shape_of_its_own_sps() {
        // One layer, Main, level 3.1.
        let hevc_sps = |end: &[u8]| {
            [[0x42, 1, 1, 1, 0x60, 0, 0, 3, 0, 0xB0, 0, 0, 3, 0, 0, 3, 0, 0x5D].as_slice(), end].concat()
        };
        let sps_0 = hevc_sps(&[0xA0, 0x0A, 8, 0x0F, 0x16, 0x5A, 0xE4, 0x93, 8, 0xC3, 0x80, 8]);
        let sps_1 = hevc_sps(&[0x48, 2, 0x82, 3, 0xC5, 0x96, 0xB9, 0x24, 0xC2, 0x30, 0x10, 2]);
        keeps_the_shape_of_its_own_sps(Codec::Hevc, &[vps(0, 1), sps_0, pps(0, 1)], &[sps_1, pps(1, 1)], picture(10));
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
            let mut inner = fake(Codec::Hevc, empty_record(Codec::Hevc), vec![packet.clone()]);
            inner.endless = true;
            let reads = inner.reads.clone();
            let mut demuxer = wrap_with(Box::new(inner), || None, wait);
            for _ in 0..2 {
                demuxer.seek_to(0, 0).unwrap();
                assert_eq!(reads.load(SeqCst), want, "only the first seek reads ahead");
            }
            assert_eq!(next(&mut *demuxer), *packet);
        }
    }

    /// The interruption comes at the second packet, the sets in the third. The old seek still lands and plays.
    #[test]
    fn an_interrupted_look_ahead_is_made_up_for_at_the_next_seek() {
        let mut inner = fake(Codec::Hevc, empty_record(Codec::Hevc), vec![
            at(0, true, &[&[picture(10)]]),
            at(1, false, &[&[other(11)]]),
            at(2, false, &[&[other(12)], &sets(1)]),
            at(3, true, &[&[picture(13)]]),
            at(4, true, &[&[picture(14)]]),
        ]);
        inner.interrupt_at_read = Some(2);
        let (reads, interrupted) = (inner.reads.clone(), inner.interrupted.clone());
        let mut demuxer = start(inner);
        assert_eq!(demuxer.seek_to(0, 3).unwrap(), 3);
        assert_eq!(reads.load(SeqCst), 2, "the newer seek does not wait");
        assert_eq!(next(&mut *demuxer), at(3, true, &[&[picture(13)]]));
        interrupted.store(false, SeqCst);
        demuxer.seek_to(0, 4).unwrap();
        assert_eq!(next(&mut *demuxer), at(4, true, &[&sets(1), &[picture(14)]]));
    }

    /// The only sets come before the first keyframe, in a packet of their own, and a seek to the start lands on
    /// that keyframe. A newer seek that already waits still lets them be read; a stop does not.
    #[test]
    fn sets_before_the_first_picture_are_read_though_a_newer_seek_waits() {
        let packets = vec![
            at(0, false, &[&sets(1)]),
            at(0, true, &[&[picture(10)]]),
            at(2, true, &[&[picture(12)]]),
            at(3, true, &[&[picture(13)]]),
        ];
        let inner = fake(Codec::Hevc, empty_record(Codec::Hevc), packets.clone());
        inner.interrupted.store(true, SeqCst);
        let mut demuxer = start(inner);
        for (to, payload) in [(2, 12), (3, 13)] {
            demuxer.seek_to(0, to).unwrap();
            assert_eq!(next(&mut *demuxer), at(to, true, &[&sets(1), &[picture(payload)]]));
        }

        let inner = fake(Codec::Hevc, empty_record(Codec::Hevc), packets);
        let reads = inner.reads.clone();
        let mut demuxer = wrap_with(Box::new(inner), || Some(Interrupt::Stop), MAX_LOOK_AHEAD_TIME);
        assert_eq!(demuxer.seek_to(0, 2).unwrap(), 2, "a stop is not a failed seek");
        assert_eq!(reads.load(SeqCst), 0, "a stop does not wait");
    }

    /// Films of four groups with whole and partial sets, repeats and a second ID, read in every order. Each
    /// keyframe has what a plain read from the start of the film finds in the packets that were read so far.
    #[test]
    fn every_order_of_reads_finds_the_sets_in_force() {
        type Part = (SetId, Vec<u8>);
        let full = |v| vec![((32, 0), vps(0, v)), ((33, 0), sps(0, v)), ((34, 0), pps(0, v))];
        let one = |v| vec![((34, 0), pps(0, v))];
        // Before the picture of the keyframe, and after the picture behind it.
        let kinds: [(Vec<Part>, Vec<Part>); 6] = [
            (vec![], vec![]),
            (one(1), vec![]),
            (one(2), vec![]),
            (vec![], one(2)),
            (full(3), one(1)),
            (vec![((33, 1), sps(1, 4)), ((34, 1), pps(1, 4))], vec![]),
        ];
        let orders: Vec<[i64; 4]> = (0..256)
            .map(|n| [n & 3, n >> 2 & 3, n >> 4 & 3, n >> 6])
            .filter(|order| (0..4).all(|group| order.contains(&group)))
            .collect();
        assert_eq!(orders.len(), 24);
        let bytes = |parts: &[Part]| parts.iter().map(|(_, nal)| nal.clone()).collect::<Vec<_>>();
        let first = (full(1), vec![]);
        for film in 0..216 {
            let groups = [&first, &kinds[film % 6], &kinds[film / 6 % 6], &kinds[film / 36]];
            // The sets of each packet: a keyframe, the picture behind it, and so on.
            let parts: Vec<&[Part]> = groups.iter().flat_map(|(before, after)| [&before[..], &after[..]]).collect();
            let keyframe = |group: usize, sets: &[Vec<u8>]| at(2 * group as i64, true, &[sets, &[picture(group as u8)]]);
            let behind = |group: usize| at(2 * group as i64 + 1, false, &[&[other(9)], &bytes(parts[2 * group + 1])]);
            let packets: Vec<Fake> =
                (0..4).flat_map(|group| [keyframe(group, &bytes(parts[2 * group])), behind(group)]).collect();
            for order in &orders {
                let mut demuxer = open(packets.clone());
                // The look ahead of the first seek reads the first packet.
                let mut read = [true, false, false, false, false, false, false, false];
                for group in order.iter().chain(&[0, 1, 2, 3]).map(|group| *group as usize) {
                    read[2 * group] = true;
                    let in_force: BTreeMap<SetId, Vec<u8>> =
                        (0..=2 * group).filter(|packet| read[*packet]).flat_map(|packet| parts[packet].to_vec()).collect();
                    // Those of the keyframe itself come first of their kind.
                    let mut in_force: Vec<Part> = in_force.into_iter().collect();
                    in_force.sort_by_key(|(id, _)| (id.0, !parts[2 * group].iter().any(|(own, _)| own == id)));
                    let in_force = bytes(&in_force);
                    let place = format!("film {film}, order {order:?}, group {group}");
                    demuxer.seek_to(0, 2 * group as i64).unwrap();
                    assert_eq!(next(&mut *demuxer), keyframe(group, &in_force), "{place}");
                    assert_eq!(next(&mut *demuxer), behind(group), "{place}");
                    read[2 * group + 1] = true;
                }
            }
        }
    }

    /// The picture at 2 is shown before the keyframe at 4 but comes after it, with sets for what follows.
    #[test]
    fn sets_behind_a_keyframe_do_not_count_for_it() {
        let mut demuxer = open(vec![
            at(0, true, &[&sets(1), &[picture(10)]]),
            at(4, true, &[&[picture(14)]]),
            at(2, false, &[&[other(12)], &sets(2)]),
            at(6, true, &[&[picture(16)]]),
        ]);
        for _ in 0..4 {
            demuxer.next_packet().unwrap();
        }
        for (to, version, payload) in [(4, 1, 14), (6, 2, 16)] {
            demuxer.seek_to(0, to).unwrap();
            assert_eq!(next(&mut *demuxer), at(to, true, &[&sets(version), &[picture(payload)]]));
        }
    }

    /// Most keyframes have sets, which change once, halfway. The two without still get the right ones.
    #[test]
    fn seeking_does_not_use_up_a_limit() {
        for seeks in [300, MAX_SETS as i64 + 10] {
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
        huge.resize(MAX_SET_BYTES + 1, 0x55);
        let mut demuxer = open(vec![
            at(0, true, &[&sets(1), &[picture(10)]]),
            at(1, true, &[&[huge.clone()], &[picture(11)]]),
            at(2, true, &[&[picture(12)]]),
        ]);
        demuxer.next_packet().unwrap();
        assert_eq!(next(&mut *demuxer), at(1, true, &[&[huge], &[picture(11)]]));
        assert_eq!(next(&mut *demuxer), at(2, true, &[&[picture(12)]]));

        // Three sets change each time.
        for (changes, added) in [(MAX_SETS / 3, true), (MAX_SETS / 3 + 1, false)] {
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

    fn h264_set(kind: u8, id: u32, version: u8) -> Vec<u8> {
        with_id(if kind == 7 { &[0x67, 100, 0, 40] } else { &[0x68] }, "", id, version)
    }

    #[test]
    fn sets_in_a_packet_without_a_time_count_from_the_next_time() {
        let sets = [h264_set(7, 0, 1), h264_set(8, 0, 1)];
        let idr = |payload| [vec![0x65, payload, 0x80]];
        let packets = vec![at(-1, false, &[&sets]), at(0, true, &[&idr(10)]), at(1, true, &[&idr(11)])];
        let mut demuxer = start(fake(Codec::H264, empty_record(Codec::H264), packets.clone()));
        assert_eq!(next(&mut *demuxer), packets[0]);
        assert_eq!(next(&mut *demuxer), at(0, true, &[&sets, &idr(10)]));
        demuxer.seek_to(0, 1).unwrap();
        assert_eq!(next(&mut *demuxer), at(1, true, &[&sets, &idr(11)]));
    }

    #[test]
    fn a_keyframe_without_a_time_gets_the_sets_that_wait_for_one() {
        let packets = vec![
            at(-1, false, &[&sets(1)]),
            at(-1, true, &[&[picture(10)]]),
            at(-1, true, &[&[pps(0, 2), picture(11)]]),
            at(0, true, &[&[picture(12)]]),
        ];
        let mut demuxer = open(packets.clone());
        assert_eq!(next(&mut *demuxer), packets[0]);
        assert_eq!(next(&mut *demuxer), at(-1, true, &[&sets(1), &[picture(10)]]));
        let changed = [vps(0, 1), sps(0, 1), pps(0, 2)];
        assert_eq!(next(&mut *demuxer), at(-1, true, &[&changed, &[picture(11)]]));
        assert_eq!(next(&mut *demuxer), at(0, true, &[&changed, &[picture(12)]]));
    }

    /// The first picture has no time either. A newer seek waits until the sets have their place.
    #[test]
    fn a_newer_seek_does_not_lose_sets_that_wait_for_a_time() {
        let inner = fake(Codec::Hevc, empty_record(Codec::Hevc), vec![
            at(-1, false, &[&sets(1)]),
            at(-1, true, &[&[picture(10)]]),
            at(0, true, &[&[picture(11)]]),
            at(2, true, &[&[picture(12)]]),
            at(3, true, &[&[picture(13)]]),
        ]);
        inner.interrupted.store(true, SeqCst);
        let mut demuxer = start(inner);
        for (to, payload) in [(2, 12), (3, 13)] {
            demuxer.seek_to(0, to).unwrap();
            assert_eq!(next(&mut *demuxer), at(to, true, &[&sets(1), &[picture(payload)]]));
        }
    }

    #[test]
    fn h264_keyframes_get_their_sets_too() {
        let set = h264_set;
        let (delimiter, sets) = (vec![9, 0x10], [set(7, 0, 1), set(7, 1, 1), set(8, 0, 1), set(8, 1, 1)]);
        let packets = vec![
            at(0, true, &[&[delimiter.clone()], &sets, &[vec![0x65, 10, 0x80]]]),
            at(1, false, &[&[vec![0x41, 11, 0x80]]]),
            at(2, true, &[&[delimiter.clone(), set(7, 1, 2)], &[vec![0x65, 12, 0x80]]]),
        ];
        let mut demuxer = start(fake(Codec::H264, empty_record(Codec::H264), packets.clone()));
        assert_eq!(next(&mut *demuxer), packets[0]);
        assert_eq!(next(&mut *demuxer), packets[1]);
        let want = [delimiter, set(7, 1, 2), set(7, 0, 1), set(8, 0, 1), set(8, 1, 1), vec![0x65, 12, 0x80]];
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
