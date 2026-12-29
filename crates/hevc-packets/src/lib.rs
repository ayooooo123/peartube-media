//! Gives every HEVC picture one packet with all its NAL units.
//!
//! Some files split a group of pictures wrongly: the last picture comes
//! without its Dolby Vision metadata (RPU), and a packet of its own follows
//! with the parameter sets of the next keyframe and that RPU, but no picture.
//! A Dolby Vision decoder then shows one picture without metadata, and the TV
//! leaves Dolby Vision and comes back, with a black screen, at every keyframe.
//!
//! [`wrap`] puts such NAL units where they belong: what follows a picture (RPU,
//! enhancement layer, suffix SEI) into the picture before, the rest into the
//! picture after. An RPU goes to the picture before only if that one waits for
//! it. Otherwise it goes to the next picture, if that has none of its own.
//! No packet without a picture leaves [`wrap`].
//!
//! Only a picture without an RPU, in a stream that has them, waits for the next
//! packet. All other pictures pass at once.

#![forbid(unsafe_code)]

use std::collections::{HashMap, VecDeque};

use oxideav_core::{
    AttachedPicture, Attachment, Chapter, Demuxer, Error, MediaType, Packet, PacketMetadata,
    Result, StreamInfo,
};

/// How the stream's video packets are framed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Framing {
    LengthPrefixed(u8),
    AnnexB,
}

pub fn extract_nals<'a>(data: &'a [u8], framing: Framing) -> Vec<&'a [u8]> {
    let mut nals = Vec::new();
    match framing {
        Framing::LengthPrefixed(size) => {
            let s = size as usize;
            if s > 0 {
                let mut pos = 0;
                while pos + s <= data.len() {
                    let mut len = 0usize;
                    for &b in &data[pos..pos + s] {
                        len = (len << 8) | (b as usize);
                    }
                    pos += s;
                    if pos + len > data.len() {
                        break;
                    }
                    if len > 0 {
                        nals.push(&data[pos..pos + len]);
                    }
                    pos += len;
                }
            }
        }
        Framing::AnnexB => {
            let mut i = 0;
            let mut starts = Vec::new();
            while i + 2 < data.len() {
                if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
                    starts.push(i);
                    i += 3;
                } else {
                    i += 1;
                }
            }
            for (idx, &start) in starts.iter().enumerate() {
                let nalu_start = start + 3;
                let next_start = starts.get(idx + 1).copied().unwrap_or(data.len());
                let mut nalu_end = next_start;
                while nalu_end > nalu_start && data[nalu_end - 1] == 0 {
                    nalu_end -= 1;
                }
                if nalu_end > nalu_start {
                    nals.push(&data[nalu_start..nalu_end]);
                }
            }
        }
    }
    nals
}

/// Appends one NAL unit to a packet with this framing.
pub fn push_nal(packet: &mut Vec<u8>, nal: &[u8], framing: Framing) {
    match framing {
        Framing::AnnexB => packet.extend_from_slice(&[0, 0, 0, 1]),
        Framing::LengthPrefixed(size) => {
            packet.extend_from_slice(&(nal.len() as u32).to_be_bytes()[4 - usize::from(size)..]);
        }
    }
    packet.extend_from_slice(nal);
}

/// HEVCDecoderConfigurationRecord extradata (FFmpeg's hevc decoder takes
/// extradata not starting with a start code as one) frames NAL units by
/// length.
fn framing_of(extradata: &[u8]) -> Framing {
    if extradata.len() < 23 || extradata.starts_with(&[0, 0, 1]) || extradata.starts_with(&[0, 0, 0, 1]) {
        Framing::AnnexB
    } else {
        Framing::LengthPrefixed((extradata[21] & 3) + 1)
    }
}

const VPS: u8 = 32;
const SPS: u8 = 33;
const PPS: u8 = 34;
const AUD: u8 = 35;
const SUFFIX_SEI: u8 = 40;
const RPU: u8 = 62;
const ENHANCEMENT_LAYER: u8 = 63;

/// Packets without a picture that a picture waits through for its RPU.
const MAX_WAIT: u8 = 2;

/// NAL units to keep for the next picture. A stream with more of them and no
/// picture is damaged.
const MAX_PENDING: usize = 64;

pub fn wrap(inner: Box<dyn Demuxer>) -> Box<dyn Demuxer> {
    let streams: HashMap<u32, Stream> = inner
        .streams()
        .iter()
        .filter(|s| {
            s.params.media_type == MediaType::Video
                && matches!(s.params.codec_id.as_str(), "hevc" | "h265")
        })
        .map(|s| (s.index, Stream::new(framing_of(&s.params.extradata))))
        .collect();
    if streams.is_empty() {
        return inner;
    }
    Box::new(PicturePackets {
        inner,
        streams,
        ready: VecDeque::new(),
        last_metadata: PacketMetadata::default(),
        eof: false,
    })
}

fn kind(nal: &[u8]) -> u8 {
    (nal[0] >> 1) & 0x3F
}

/// In the enhancement layer: `nuh_layer_id` is not 0.
fn is_enhancement(nal: &[u8]) -> bool {
    nal[0] & 1 != 0 || nal.get(1).is_some_and(|&byte| byte >> 3 != 0)
}

fn is_picture(nal: &[u8]) -> bool {
    kind(nal) < VPS && !is_enhancement(nal)
}

/// What comes behind the slices of a picture, in the same access unit.
fn is_trailing(nal: &[u8]) -> bool {
    matches!(kind(nal), SUFFIX_SEI | RPU | ENHANCEMENT_LAYER) || is_enhancement(nal)
}

/// Reads the start of a NAL unit's payload, without its emulation prevention bytes.
pub struct Bits {
    data: Vec<u8>,
    at: usize,
}

impl Bits {
    pub fn new(payload: &[u8]) -> Self {
        let (mut data, mut zeros) = (Vec::new(), 0);
        // The IDs of all parameter sets are well within this.
        for &byte in payload.iter().take(160) {
            if zeros >= 2 && byte == 3 {
                zeros = 0;
                continue;
            }
            zeros = if byte == 0 { zeros + 1 } else { 0 };
            data.push(byte);
        }
        Self { data, at: 0 }
    }

    /// At most 32 bits.
    pub fn read(&mut self, count: usize) -> Option<u32> {
        let mut value = 0;
        for _ in 0..count {
            let byte = self.data.get(self.at / 8)?;
            value = value << 1 | u32::from(byte >> (7 - self.at % 8) & 1);
            self.at += 1;
        }
        Some(value)
    }

    pub fn skip(&mut self, count: usize) -> Option<()> {
        self.at += count;
        (self.at <= self.data.len() * 8).then_some(())
    }

    /// An Exp-Golomb `ue(v)`.
    pub fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.read(1)? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some((1 << zeros) - 1 + self.read(zeros)?)
    }
}

/// The kind and ID of a parameter set of the base layer. `None` for all else, and for a set that is cut or
/// damaged before its ID.
pub fn set_id(nal: &[u8]) -> Option<(u8, u32)> {
    let kind = kind(nal);
    if is_enhancement(nal) || !(VPS..=PPS).contains(&kind) {
        return None;
    }
    let mut bits = Bits::new(nal.get(2..)?);
    let (id, max) = match kind {
        VPS => (bits.read(4)?, 15),
        SPS => {
            bits.skip(4)?;
            let layers = bits.read(3)?;
            if layers > 6 {
                return None;
            }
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
            (bits.ue()?, 15)
        }
        _ => {
            let id = bits.ue()?;
            if bits.ue()? > 15 {
                return None;
            }
            (id, 63)
        }
    };
    (id <= max).then_some((kind, id))
}

type Queued = (Packet, PacketMetadata);

struct Stream {
    framing: Framing,
    rpu_seen: bool,
    /// A picture without an RPU, until its RPU or the next picture comes.
    held: Option<Queued>,
    /// Packets without a picture since then.
    waited: u8,
    /// NAL units of packets without a picture, for the start of the next picture.
    pending: Vec<Vec<u8>>,
    /// The same for its end: an RPU, and the enhancement layer with it.
    pending_end: Vec<Vec<u8>>,
    /// One of those packets was marked as a keyframe.
    pending_keyframe: bool,
}

impl Stream {
    fn new(framing: Framing) -> Self {
        Self {
            framing,
            rpu_seen: false,
            held: None,
            waited: 0,
            pending: Vec::new(),
            pending_end: Vec::new(),
            pending_keyframe: false,
        }
    }

    /// Forgets the packets around a seek, not what the stream is.
    fn reset(&mut self) {
        *self = Self { rpu_seen: self.rpu_seen, ..Self::new(self.framing) };
    }

    fn push(&mut self, (mut packet, mut metadata): Queued, ready: &mut VecDeque<Queued>) {
        let nals = extract_nals(&packet.data, self.framing);
        if nals.is_empty() {
            // Damaged data still goes to the decoder. Nothing at all does not.
            if packet.data.iter().any(|&byte| byte != 0) {
                ready.extend(self.held.take());
                ready.push_back((packet, metadata));
            }
            return;
        }
        let is_rpu = |nal: &&[u8]| kind(nal) == RPU;
        let mut has_rpu = nals.iter().any(is_rpu);
        if !nals.iter().any(|nal| is_picture(nal)) {
            self.pending_keyframe |= packet.flags.keyframe || metadata.container_keyframe;
            let (mut after, before): (Vec<&[u8]>, Vec<&[u8]>) =
                nals.iter().partition(|nal| is_trailing(nal));
            // The RPU is the last NAL unit of its picture.
            after.sort_by_key(is_rpu);
            if self.pending.len() + self.pending_end.len() + nals.len() > MAX_PENDING {
                self.pending.clear();
                self.pending_end.clear();
            }
            self.pending.extend(before.into_iter().map(<[u8]>::to_vec));
            if let Some((held, _)) = &mut self.held {
                for nal in after {
                    push_nal(&mut held.data, nal, self.framing);
                }
                self.waited += 1;
                if has_rpu || self.waited == MAX_WAIT {
                    ready.extend(self.held.take());
                }
            } else {
                let after = after.into_iter().filter(|nal| kind(nal) != SUFFIX_SEI);
                self.pending_end.extend(after.map(<[u8]>::to_vec));
            }
            return;
        }

        let keyframe = nals.iter().any(|nal| is_picture(nal) && (16..24).contains(&kind(nal)));
        let rebuilt = self.with_pending(&nals);
        if let Some(data) = rebuilt {
            packet.data = data;
        }
        self.pending.clear();
        let end = std::mem::take(&mut self.pending_end);
        if !has_rpu && end.iter().any(|nal| kind(nal) == RPU) {
            for nal in &end {
                push_nal(&mut packet.data, nal, self.framing);
            }
            has_rpu = true;
        }
        if std::mem::take(&mut self.pending_keyframe) && keyframe {
            packet.flags.keyframe = true;
            metadata.container_keyframe = true;
        }
        ready.extend(self.held.take());
        self.rpu_seen |= has_rpu;
        if self.rpu_seen && !has_rpu {
            self.held = Some((packet, metadata));
            self.waited = 0;
        } else {
            ready.push_back((packet, metadata));
        }
    }

    /// The picture `nals` with the pending NAL units before its first slice.
    /// Its own parameter sets before that slice replace pending ones of the same kind and ID.
    /// `None`: nothing to add, so it stays as it is.
    fn with_pending(&self, nals: &[&[u8]]) -> Option<Vec<u8>> {
        let is_set = |nal: &&[u8]| (VPS..=PPS).contains(&kind(nal));
        let is_aud = |nal: &&[u8]| kind(nal) == AUD;
        let own = nals.iter().take_while(|nal| !is_picture(nal));
        // Without both IDs the picture's own NAL unit counts for the whole kind.
        let same = |a: &[u8], b: &[u8]| {
            kind(a) == kind(b) && set_id(a).zip(set_id(b)).is_none_or(|(a, b)| a == b)
        };
        let pending: Vec<&[u8]> = self
            .pending
            .iter()
            .map(Vec::as_slice)
            .filter(|nal| !((is_set(nal) || is_aud(nal)) && own.clone().any(|own| same(own, nal))))
            .collect();
        if pending.is_empty() {
            return None;
        }
        // Order of an access unit: delimiter, parameter sets, SEI, slices.
        let header = nals.iter().take_while(|nal| is_aud(nal) || is_set(nal)).count();
        // Each set comes after the one it refers to: VPS, SPS, PPS.
        let rank = |nal: &&[u8]| if is_aud(nal) { 0 } else if is_set(nal) { kind(nal) } else { u8::MAX };
        // The picture's own come first in each kind: the picture's shape is read from the first SPS.
        let mut first: Vec<&[u8]> = nals[..header].iter().copied().chain(pending).collect();
        first.sort_by_key(rank);
        let mut data = Vec::new();
        for nal in first.iter().chain(&nals[header..]) {
            push_nal(&mut data, nal, self.framing);
        }
        Some(data)
    }
}

struct PicturePackets {
    inner: Box<dyn Demuxer>,
    streams: HashMap<u32, Stream>,
    ready: VecDeque<Queued>,
    last_metadata: PacketMetadata,
    eof: bool,
}

impl Demuxer for PicturePackets {
    fn format_name(&self) -> &str {
        self.inner.format_name()
    }

    fn streams(&self) -> &[StreamInfo] {
        self.inner.streams()
    }

    fn next_packet(&mut self) -> Result<Packet> {
        loop {
            if let Some((packet, metadata)) = self.ready.pop_front() {
                self.last_metadata = metadata;
                return Ok(packet);
            }
            if self.eof {
                return Err(Error::Eof);
            }
            match self.inner.next_packet() {
                Ok(packet) => {
                    let metadata = self.inner.packet_metadata();
                    if let Some(stream) = self.streams.get_mut(&packet.stream_index) {
                        stream.push((packet, metadata), &mut self.ready);
                    } else {
                        self.last_metadata = metadata;
                        return Ok(packet);
                    }
                }
                Err(Error::Eof) => {
                    self.eof = true;
                    for stream in self.streams.values_mut() {
                        self.ready.extend(stream.held.take());
                    }
                }
                Err(err) => return Err(err),
            }
        }
    }

    fn packet_metadata(&self) -> PacketMetadata {
        self.last_metadata.clone()
    }

    fn set_active_streams(&mut self, indices: &[u32]) {
        for (index, stream) in &mut self.streams {
            if !indices.contains(index) {
                stream.reset();
            }
        }
        self.inner.set_active_streams(indices);
    }

    fn seek_to(&mut self, stream_index: u32, pts: i64) -> Result<i64> {
        self.ready.clear();
        self.last_metadata = PacketMetadata::default();
        self.eof = false;
        for stream in self.streams.values_mut() {
            stream.reset();
        }
        self.inner.seek_to(stream_index, pts)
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
    use oxideav_core::{CodecId, CodecParameters, TimeBase};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const MS: TimeBase = TimeBase::new(1, 1_000);

    /// Synthetic packets: time, keyframe mark, and (NAL type, payload byte).
    type Fake = (i64, bool, Vec<(u8, u8)>);

    struct FakeDemuxer {
        streams: Vec<StreamInfo>,
        packets: Vec<Fake>,
        framing: Framing,
        at: usize,
        reads: Arc<AtomicUsize>,
    }

    fn bytes(nals: &[(u8, u8)], framing: Framing) -> Vec<u8> {
        let mut data = Vec::new();
        for &(kind, payload) in nals {
            push_nal(&mut data, &[kind << 1, 1, payload, 0x80], framing);
        }
        data
    }

    impl Demuxer for FakeDemuxer {
        fn format_name(&self) -> &str {
            "fake"
        }

        fn streams(&self) -> &[StreamInfo] {
            &self.streams
        }

        fn next_packet(&mut self) -> Result<Packet> {
            let (pts, keyframe, nals) = self.packets.get(self.at).ok_or(Error::Eof)?;
            self.at += 1;
            self.reads.fetch_add(1, Ordering::SeqCst);
            let mut packet = Packet::new(0, MS, bytes(nals, self.framing));
            packet.pts = Some(*pts);
            packet.flags.keyframe = *keyframe;
            Ok(packet)
        }

        /// Seeks to the packet with this index.
        fn seek_to(&mut self, _: u32, pts: i64) -> Result<i64> {
            self.at = pts as usize;
            Ok(pts)
        }
    }

    fn open(packets: Vec<Fake>, framing: Framing) -> (Box<dyn Demuxer>, Arc<AtomicUsize>) {
        let mut params = CodecParameters::video(CodecId::new("hevc"));
        if let Framing::LengthPrefixed(size) = framing {
            // An hvcC header; byte 21 has the length size.
            params.extradata = vec![0; 23];
            params.extradata[0] = 1;
            params.extradata[21] = size - 1;
        }
        let reads = Arc::new(AtomicUsize::new(0));
        let inner = FakeDemuxer {
            streams: vec![StreamInfo {
                index: 0,
                time_base: MS,
                duration: None,
                start_time: None,
                params,
            }],
            packets,
            framing,
            at: 0,
            reads: Arc::clone(&reads),
        };
        (wrap(Box::new(inner)), reads)
    }

    fn next(demuxer: &mut dyn Demuxer, framing: Framing) -> Option<Fake> {
        match demuxer.next_packet() {
            Ok(packet) => {
                let nals = extract_nals(&packet.data, framing);
                assert_eq!(
                    packet.data.len(),
                    nals.iter().map(|nal| nal.len() + 4).sum::<usize>(),
                    "a wrong length or start code"
                );
                let nals = nals.iter().map(|nal| (kind(nal), nal[2])).collect();
                Some((packet.pts.unwrap(), packet.flags.keyframe, nals))
            }
            Err(Error::Eof) => None,
            Err(e) => panic!("{e}"),
        }
    }

    fn run(packets: Vec<Fake>) -> Vec<Fake> {
        let mut results = [Framing::LengthPrefixed(4), Framing::AnnexB].map(|framing| {
            let (mut demuxer, _) = open(packets.clone(), framing);
            std::iter::from_fn(|| next(&mut *demuxer, framing)).collect::<Vec<_>>()
        });
        assert_eq!(results[0], results[1], "both framings give the same pictures");
        std::mem::take(&mut results[0])
    }

    /// The sequence of a device log: at the end of each group the last picture
    /// has no RPU, and a packet without a picture has it.
    fn split_groups() -> Vec<Fake> {
        vec![
            (0, true, vec![(32, 1), (33, 2), (34, 3), (39, 4), (21, 5), (62, 6)]),
            (42, false, vec![(39, 7), (1, 8), (62, 9)]),
            (83, false, vec![(39, 10), (1, 11)]),
            (125, false, vec![(32, 1), (33, 2), (34, 3), (62, 12)]),
            (125, true, vec![(32, 1), (33, 2), (34, 3), (39, 13), (21, 14), (62, 15)]),
            (167, false, vec![(39, 16), (1, 17)]),
            (208, false, vec![(32, 1), (33, 2), (34, 3), (62, 18)]),
            (208, true, vec![(32, 1), (33, 2), (34, 3), (39, 19), (21, 20), (62, 21)]),
        ]
    }

    #[test]
    fn a_split_group_end_gives_the_last_picture_its_rpu() {
        assert_eq!(
            run(split_groups()),
            [
                (0, true, vec![(32, 1), (33, 2), (34, 3), (39, 4), (21, 5), (62, 6)]),
                (42, false, vec![(39, 7), (1, 8), (62, 9)]),
                (83, false, vec![(39, 10), (1, 11), (62, 12)]),
                (125, true, vec![(32, 1), (33, 2), (34, 3), (39, 13), (21, 14), (62, 15)]),
                (167, false, vec![(39, 16), (1, 17), (62, 18)]),
                (208, true, vec![(32, 1), (33, 2), (34, 3), (39, 19), (21, 20), (62, 21)]),
            ]
        );
    }

    #[test]
    fn the_end_of_the_film_releases_a_held_picture() {
        let picture = (0, true, vec![(21, 1), (62, 2)]);
        let last = (42, false, vec![(1, 3)]);
        assert_eq!(run(vec![picture.clone(), last.clone()]), [picture.clone(), last.clone()]);
        // Parameter sets with no picture behind them go nowhere.
        assert_eq!(
            run(vec![picture.clone(), last.clone(), (83, false, vec![(32, 1), (33, 2)])]),
            [picture, last]
        );
    }

    #[test]
    fn a_seek_drops_the_held_picture_and_pending_nal_units() {
        let framing = Framing::LengthPrefixed(4);
        let (mut demuxer, _) = open(split_groups(), framing);
        for _ in 0..2 {
            next(&mut *demuxer, framing);
        }
        // Reads the picture at 83 ms and the packet behind it.
        assert_eq!(next(&mut *demuxer, framing).unwrap().0, 83);
        demuxer.seek_to(0, 1).unwrap();
        assert_eq!(
            next(&mut *demuxer, framing).unwrap(),
            (42, false, vec![(39, 7), (1, 8), (62, 9)]),
            "no parameter sets from before the seek"
        );
        // Lands on the packet without a picture.
        demuxer.seek_to(0, 3).unwrap();
        assert_eq!(next(&mut *demuxer, framing).unwrap(), split_groups()[4]);
    }

    /// A picture is held across calls while packets of other streams pass.
    #[test]
    fn a_seek_drops_a_picture_that_still_waits() {
        let framing = Framing::LengthPrefixed(4);
        let packet = |pts: i64, nals: &[(u8, u8)]| {
            let mut packet = Packet::new(0, MS, bytes(nals, framing));
            packet.pts = Some(pts);
            (packet, PacketMetadata::default())
        };
        let mut stream = Stream::new(framing);
        let mut ready = VecDeque::new();
        stream.push(packet(0, &[(21, 1), (62, 2)]), &mut ready);
        stream.push(packet(42, &[(1, 3)]), &mut ready);
        assert_eq!(ready.len(), 1, "the picture at 42 ms waits");
        stream.reset();
        stream.push(packet(9_000, &[(21, 4), (62, 5)]), &mut ready);
        let times: Vec<_> = ready.iter().map(|(packet, _)| packet.pts.unwrap()).collect();
        assert_eq!(times, [0, 9_000]);
    }

    #[test]
    fn a_stream_without_rpus_is_never_held() {
        let pictures: Vec<Fake> =
            (0..5).map(|n| (n * 42, n == 0, vec![(39, 1), (if n == 0 { 19 } else { 1 }, n as u8)])).collect();
        let framing = Framing::LengthPrefixed(4);
        let (mut demuxer, reads) = open(pictures.clone(), framing);
        for (n, picture) in pictures.iter().enumerate() {
            assert_eq!(next(&mut *demuxer, framing).as_ref(), Some(picture));
            assert_eq!(reads.load(Ordering::SeqCst), n + 1, "no look-ahead");
        }
    }

    #[test]
    fn a_picture_with_its_rpu_is_never_held() {
        let framing = Framing::LengthPrefixed(4);
        let (mut demuxer, reads) = open(split_groups(), framing);
        for n in 1..=2 {
            next(&mut *demuxer, framing);
            assert_eq!(reads.load(Ordering::SeqCst), n, "no look-ahead");
        }
    }

    #[test]
    fn a_profile_7_enhancement_layer_goes_before_the_rpu() {
        let first = (0, true, vec![(21, 1), (63, 2), (62, 3)]);
        for order in [[(63, 5), (62, 6)], [(62, 6), (63, 5)]] {
            assert_eq!(
                run(vec![first.clone(), (42, false, vec![(1, 4)]), (83, false, order.to_vec())]),
                [first.clone(), (42, false, vec![(1, 4), (63, 5), (62, 6)])]
            );
        }
    }

    /// The picture has only a new PPS 0. The VPS, the SPS and PPS 1 that came before it still count.
    #[test]
    fn a_picture_with_some_sets_gets_the_others_that_waited() {
        let (old_0, new_0, pps_1) = ((34, 0xC1), (34, 0xC2), (34, 0x51));
        assert_eq!(
            run(vec![(0, false, vec![(32, 1), (33, 2), old_0, pps_1]), (0, true, vec![new_0, (19, 3)])]),
            [(0, true, vec![(32, 1), (33, 2), new_0, pps_1, (19, 3)])]
        );
    }

    /// A set behind the picture counts from the next one, so it does not replace the one that waits.
    #[test]
    fn a_set_behind_the_picture_does_not_replace_one_that_waited() {
        assert_eq!(
            run(vec![(0, false, vec![(34, 0xC1)]), (0, true, vec![(19, 3), (34, 0xC2)])]),
            [(0, true, vec![(34, 0xC1), (19, 3), (34, 0xC2)])]
        );
    }

    #[test]
    fn a_waiting_sps_goes_behind_the_pictures_own() {
        // The ID follows 12 bytes of profile and level.
        let sps = |id: u8| [[SPS << 1, 1, 1].as_slice(), &[0xFF; 12], &[id]].concat();
        let (own, waiting, picture) = (sps(0xFF), sps(0x5F), [19 << 1, 1, 3, 0x80]);
        assert_eq!((set_id(&own), set_id(&waiting)), (Some((SPS, 0)), Some((SPS, 1))));
        let mut stream = Stream::new(Framing::AnnexB);
        stream.pending = vec![waiting.clone()];
        let data = stream.with_pending(&[&own, &picture]).unwrap();
        assert_eq!(extract_nals(&data, Framing::AnnexB), [&own[..], &waiting, &picture]);
    }

    /// The IDs of these two SPS cannot be read: the older one must not win.
    #[test]
    fn a_waiting_set_without_a_readable_id_gives_way_to_the_pictures_own() {
        assert_eq!(
            run(vec![(0, false, vec![(33, 1)]), (0, true, vec![(33, 2), (19, 3)])]),
            [(0, true, vec![(33, 2), (19, 3)])]
        );
    }

    #[test]
    fn a_set_with_a_number_out_of_range_has_no_id() {
        let sps = |layers: u8| [[SPS << 1, 1, layers << 1 | 1].as_slice(), &[0xFF; 100]].concat();
        assert_eq!(set_id(&sps(6)), Some((SPS, 0)));
        assert_eq!(set_id(&sps(7)), None);
        assert_eq!(set_id(&[PPS << 1, 1, 0x02, 0x06]), Some((PPS, 63)));
        assert_eq!(set_id(&[PPS << 1, 1, 0x02, 0x0E]), None, "PPS 64");
        assert_eq!(set_id(&[PPS << 1, 1, 0x84, 0x20]), Some((PPS, 0)), "of SPS 15");
        assert_eq!(set_id(&[PPS << 1, 1, 0x84, 0x60]), None, "of SPS 16");
        assert_eq!(set_id(&[PPS << 1, 1 | 1 << 3, 0xC0]), None, "of the second layer");
        assert_eq!(set_id(&[SPS << 1, 1, 1, 0xFF]), None, "cut");
    }

    /// Without its own, the next picture needs the parameter sets, in access
    /// unit order, and the keyframe mark of the packet that carried them.
    #[test]
    fn parameter_sets_in_their_own_packet_go_into_the_next_picture() {
        assert_eq!(
            run(vec![
                (0, true, vec![(35, 1), (32, 2), (33, 3)]),
                (0, false, vec![(34, 4), (39, 5)]),
                (0, false, vec![(35, 6), (39, 7), (19, 8)]),
                (42, false, vec![(1, 9)]),
            ]),
            [
                (0, true, vec![(35, 6), (32, 2), (33, 3), (34, 4), (39, 5), (39, 7), (19, 8)]),
                (42, false, vec![(1, 9)]),
            ]
        );
        // The delimiter goes before the picture's own parameter sets, SEI behind them.
        assert_eq!(
            run(vec![(0, false, vec![(39, 1), (35, 2)]), (0, true, vec![(32, 3), (33, 4), (19, 5)])]),
            [(0, true, vec![(35, 2), (32, 3), (33, 4), (39, 1), (19, 5)])]
        );
    }
}
