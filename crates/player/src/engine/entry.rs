//! Where a seek starts decoding video.
//!
//! A seek lands where the container marks random access: Matroska's
//! keyframe bit and Cues, MP4's sync samples, a transport stream's key
//! packets. For H.264 and HEVC such a mark is not always a picture a decoder
//! can start from. A non-IDR I picture without a recovery point keeps the
//! reference pictures before it, and the pictures after it may predict from
//! them (x264's open-GOP I frames once their recovery-point SEI is gone,
//! encoders that mark every I frame). Decoding from there loses or damages
//! those pictures; FFmpeg's decoder shows nothing until it recovers. FFmpeg's
//! `-ss` gets every picture from the target on because it lands on an
//! earlier point (fftools seeks 3/23 s before the target when a stream has
//! a decoding delay).
//!
//! [`entry`] tells a picture a decoder can start from (IDR, a recovery
//! point, an HEVC IRAP picture) from one that depends on earlier pictures.
//! A seek whose landing is a dependent picture goes back to the random
//! access point before it until it reaches one to start from, at most
//! [`LOOKBACK_SECS`] before the target, and decodes from there; the
//! pictures before the target are dropped as after any seek. Every other
//! codec starts at its keyframes.
//!
//! An H.264 recovery point whose `recovery_frame_cnt` is above zero (a
//! gradual decoding refresh such as x264's `--intra-refresh`, where a
//! column of intra blocks sweeps the picture) is complete only that many
//! frames later: the pictures shown before then are partly built from
//! references the decoder never had. FFmpeg's decoder outputs none of them
//! (h264_slice.c `h264_field_start` and `h264_select_output_frame`).
//! [`Recovery`] finds the picture where it recovers. A seek whose target
//! comes before that goes back to the random-access point before it too;
//! where it cannot go back further, the pictures before the recovery are
//! not shown, as FFmpeg shows none.

use oxideav_av1::sequence_header::{SELECT_INTEGER_MV, SELECT_SCREEN_CONTENT_TOOLS};
use oxideav_av1::{parse_sequence_header, SequenceHeader};
use oxideav_core::CodecParameters;

use crate::headers::codec::{av1_record, obu_units};

/// How far before its target a seek goes back for a picture to start from:
/// the longest IDR distance of common encodes (x264's default 250 frames at
/// 25 fps). Past it the seek starts at the earliest random-access point it
/// reached.
pub(super) const LOOKBACK_SECS: f64 = 10.0;

/// What decoding from a random-access packet gives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Entry {
    /// Every picture from this one on, in presentation order, decodes as
    /// from the start of the stream.
    Refresh,
    /// An H.264 recovery point with `recovery_frame_cnt` of `frames`, above
    /// zero: the pictures are complete from the one [`Recovery`] finds.
    Recovery { frames: u32 },
    /// Pictures after this one may predict from pictures before it.
    Dependent,
}

/// Whether [`entry`] can tell anything but [`Entry::Refresh`] for the
/// codec of `params`.
pub(super) fn checked(params: &CodecParameters) -> bool {
    matches!(params.codec_id.as_str(), "h264" | "hevc" | "h265")
}

/// What starting to decode at `data`, a random-access packet of a stream of
/// `params`, gives. H.264: an IDR picture, or a recovery-point SEI (FFmpeg's
/// keyframes) with a `recovery_frame_cnt` of zero, starts one; a larger
/// count recovers later. HEVC: an IRAP picture (IDR, CRA, BLA; a CRA's
/// leading pictures precede it on screen) or a recovery-point SEI. A packet
/// with no picture of its own, or one that does not parse, is taken as the
/// container says.
pub(super) fn entry(params: &CodecParameters, data: &[u8]) -> Entry {
    match params.codec_id.as_str() {
        "h264" => {
            let unit = h264_access_unit(params, data);
            match unit.recovery {
                _ if unit.idr => Entry::Refresh,
                Some(0) => Entry::Refresh,
                Some(frames) => Entry::Recovery { frames },
                None if unit.picture => Entry::Dependent,
                None => Entry::Refresh,
            }
        }
        "hevc" | "h265" => hevc(&nals(data, hevc_framing(&params.extradata))),
        _ => Entry::Refresh,
    }
}

/// Whether no picture predicts from the picture `data` holds, and decoding
/// it changes no state a later picture reads. Such a picture before a
/// seek's target is not decoded at all (FFmpeg's `skip_frame=nonref`, mpv's
/// `hr-seek-framedrop`).
/// - H.264: an access unit whose slices all have `nal_ref_idc` 0.
/// - HEVC: see [`hevc_non_reference`].
/// - AV1: see [`av1_non_reference`].
///
/// False for anything else, for anything that does not parse, and for a
/// packet that also carries parameter sets (H.264, HEVC) or a sequence
/// header (AV1): the pictures after it need those. In doubt a picture is
/// decoded: a wrong skip damages pictures, a missed one only costs time.
///
/// One per stream: it keeps what the stream's packets tell. A seek decodes
/// from a keyframe, which carries both of these in a stream that repeats
/// them (MPEG-TS has no extradata).
#[derive(Default)]
pub(super) struct NonReference {
    /// HEVC: the highest top temporal sub-layer an SPS in a packet told.
    hevc_top: Option<u8>,
    /// AV1: the sequence header in force, which is the last one a packet
    /// carried, else the av1C record's. The outer None: not looked for
    /// yet. The inner None: it did not parse, or there is none.
    av1_sequence: Option<Option<SequenceHeader>>,
}

impl NonReference {
    /// Whether `data`, a packet of the stream of `params`, holds such a
    /// picture.
    pub(super) fn check(&mut self, params: &CodecParameters, data: &[u8]) -> bool {
        match params.codec_id.as_str() {
            "h264" => {
                let unit = h264_access_unit(params, data);
                unit.picture && !unit.reference && !unit.parameter_sets
            }
            "hevc" | "h265" => hevc_non_reference(params, data, &mut self.hevc_top),
            "av1" => av1_non_reference(params, data, &mut self.av1_sequence),
            _ => false,
        }
    }
}

/// HEVC: the packet has a slice, and every NAL unit in it is one of these,
/// with a valid header and in layer 0 (`nuh_layer_id` 0):
/// - a slice of a sub-layer non-reference picture (TRAIL_N, TSA_N, STSA_N,
///   RADL_N, RASL_N) in the stream's highest temporal sub-layer, all of one
///   `TemporalId`. Pictures of a higher sub-layer may predict from a
///   sub-layer non-reference picture, so one below the top is decoded. Such
///   a picture is not `prevTid0Pic` either (H.265 8.3.1), so later picture
///   order counts do not depend on it.
/// - an access unit delimiter, filler data, an SEI, or a Dolby Vision RPU
///   (type 62). The player reads each RPU on its own, for the picture it
///   comes with, so a skipped picture's RPU is not missed.
///
/// Anything else keeps the packet:
/// - a VPS, SPS or PPS, which the pictures after it need;
/// - a Dolby Vision enhancement layer, as NAL unit type 63 (the wrapper is
///   not opened) or as NAL units of another layer. A second decoder reads
///   it, and its pictures have references of their own;
/// - an end of sequence or of bitstream, which changes how the next
///   picture is decoded;
/// - a reserved or unspecified type, a header with `forbidden_zero_bit`
///   set or `nuh_temporal_id_plus1` 0, and a NAL unit shorter than its
///   header.
///
/// The top sub-layer is the highest that any of these tells: the hvcC
/// record's `numTemporalLayers`, an SPS (`sps_max_sub_layers_minus1`) in
/// the extradata, and each SPS in this or an earlier packet (`in_band`).
/// One too high only keeps pictures; one too low skips pictures that
/// others predict from, so a later or damaged SPS never lowers it. With
/// none, nothing is skipped.
fn hevc_non_reference(params: &CodecParameters, data: &[u8], in_band: &mut Option<u8>) -> bool {
    let mut skip = true;
    let mut temporal_id = None;
    for nal in nals(data, hevc_framing(&params.extradata)) {
        // Every SPS is read, whatever else the packet holds: one missed
        // could leave the top sub-layer too low.
        *in_band = (*in_band).max(hevc_sps_top(nal));
        match hevc_nal_header(nal) {
            // TRAIL_N, TSA_N, STSA_N, RADL_N, RASL_N
            Some((0 | 2 | 4 | 6 | 8, 0, id)) if temporal_id.is_none_or(|t| t == id) => temporal_id = Some(id),
            // AUD, filler data, prefix and suffix SEI, Dolby Vision RPU
            Some((35 | 38 | 39 | 40 | 62, 0, _)) => {}
            _ => skip = false,
        }
    }
    skip && temporal_id.is_some() && temporal_id == (*in_band).max(hevc_top_sub_layer(&params.extradata))
}

/// An HEVC NAL unit header (H.265 7.3.1.2): `nal_unit_type`, `nuh_layer_id`
/// and `TemporalId`. None for a NAL unit shorter than its header, one with
/// `forbidden_zero_bit` set, and one with `nuh_temporal_id_plus1` 0.
fn hevc_nal_header(nal: &[u8]) -> Option<(u8, u8, u8)> {
    let &[first, second, ..] = nal else { return None };
    let temporal_id = (second & 7).checked_sub(1)?;
    (first & 0x80 == 0).then_some(((first >> 1) & 0x3F, ((first & 1) << 5) | (second >> 3), temporal_id))
}

/// The length of the shortest NAL unit that can be an HEVC SPS: the header
/// (2 bytes), the byte with `sps_max_sub_layers_minus1`, the general
/// `profile_tier_level` (12 bytes) and a byte of what follows.
const HEVC_SPS_MIN_LEN: usize = 16;

/// `sps_max_sub_layers_minus1` of `nal` when it is an SPS of layer 0 with a
/// valid header, long enough to be whole, and the value is not the
/// reserved 7. Anything else teaches nothing.
fn hevc_sps_top(nal: &[u8]) -> Option<u8> {
    let top = (nal.get(2)? >> 1) & 7;
    (nal.len() >= HEVC_SPS_MIN_LEN && top < 7 && hevc_nal_header(nal) == Some((33, 0, 0))).then_some(top)
}

/// The highest `TemporalId` of an HEVC stream, from its extradata: the
/// highest of an hvcC record's `numTemporalLayers` (when it is known, not
/// 0) and `sps_max_sub_layers_minus1` of each SPS in the record's arrays,
/// or of each SPS in Annex B extradata. Arrays that end early keep what
/// was read before the end.
fn hevc_top_sub_layer(extradata: &[u8]) -> Option<u8> {
    match hevc_framing(extradata) {
        Framing::AnnexB => nals(extradata, Framing::AnnexB).into_iter().filter_map(hevc_sps_top).max(),
        Framing::Length(_) => {
            let mut top = ((extradata[21] >> 3) & 7).checked_sub(1);
            // configurationVersion .. lengthSizeMinusOne, then numOfArrays
            // arrays of (type byte, u16 count, count u16-length NAL units).
            let mut arrays = || {
                let mut at = 23;
                for _ in 0..*extradata.get(22)? {
                    let count = u16::from_be_bytes([*extradata.get(at + 1)?, *extradata.get(at + 2)?]);
                    at += 3;
                    for _ in 0..count {
                        let len = usize::from(u16::from_be_bytes([*extradata.get(at)?, *extradata.get(at + 1)?]));
                        top = top.max(hevc_sps_top(extradata.get(at + 2..at + 2 + len)?));
                        at += 2 + len;
                    }
                }
                Some(())
            };
            arrays();
            top
        }
    }
}

/// AV1: the temporal unit has a frame header, and every frame header in it
/// is a non-key, non-switch frame with `refresh_frame_flags` 0 that is not
/// a `show_existing_frame`. Such a frame writes no reference slot, and AV1
/// keeps every state a later frame loads (CDFs, segmentation, loop filter
/// deltas, film grain, global motion) in the slots (H.264's and HEVC's
/// rule, as FFmpeg's libdav1d skip filter applies it). VP9 is not
/// skipped: a frame there can save probability contexts without refreshing a
/// reference.
///
/// The frame headers are read with the sequence header in force
/// (`sequence`): the last one a packet carried, else the av1C record's.
/// One that does not parse leaves none in force, the record's neither,
/// until a packet carries a whole one. With none, nothing is skipped.
///
/// The packet is kept as well when:
/// - it carries a sequence header, which the frames after it need;
/// - the OBU walk does not read it to its end (`obu_forbidden_bit`, a size
///   past the end, a missing extension byte): what the rest holds is
///   unknown;
/// - it has an OBU that is not a temporal delimiter, frame header, frame,
///   redundant frame header, tile group, metadata or padding.
fn av1_non_reference(params: &CodecParameters, data: &[u8], sequence: &mut Option<Option<SequenceHeader>>) -> bool {
    let mut skip = true;
    let mut frames = false;
    let mut read = 0;
    for unit in obu_units(data) {
        read += unit.bytes.len();
        match unit.kind {
            // OBU_SEQUENCE_HEADER
            1 => {
                *sequence = Some(parse_sequence_header(unit.payload).ok());
                skip = false;
            }
            // OBU_FRAME_HEADER, OBU_FRAME, OBU_REDUNDANT_FRAME_HEADER
            3 | 6 | 7 if skip => {
                let seq = sequence.get_or_insert_with(|| {
                    av1_record(&params.extradata)
                        .and_then(|record| obu_units(&record[4..]).find(|u| u.kind == 1))
                        .and_then(|u| parse_sequence_header(u.payload).ok())
                });
                // obu_extension_header: temporal_id f(3), spatial_id f(2)
                let (temporal, spatial) = match unit.bytes {
                    [header, ext, ..] if header & 4 != 0 => (ext >> 5, (ext >> 3) & 3),
                    _ => (0, 0),
                };
                let refresh = seq.as_ref().and_then(|seq| av1_refresh_frame_flags(unit.payload, seq, temporal, spatial));
                skip = refresh == Some(0);
                frames = true;
            }
            // OBU_TEMPORAL_DELIMITER, OBU_TILE_GROUP, OBU_METADATA,
            // OBU_PADDING, and the frames of a packet that is kept anyway.
            2..=7 | 15 => {}
            // OBU_TILE_LIST and the reserved types.
            _ => skip = false,
        }
    }
    skip && frames && read == data.len()
}

/// `refresh_frame_flags` of an AV1 `uncompressed_header()` (AV1 5.9.2) of
/// an inter or intra-only frame, read up to that field. None for a key
/// frame, a switch frame, a `show_existing_frame`, a reduced still-picture
/// header, and a header that ends early.
fn av1_refresh_frame_flags(header: &[u8], seq: &SequenceHeader, temporal: u8, spatial: u8) -> Option<u32> {
    if seq.reduced_still_picture_header {
        return None;
    }
    let mut b = Bits { data: header, at: 0 };
    if b.read(1)? == 1 {
        return None; // show_existing_frame
    }
    // KEY_FRAME 0, INTER_FRAME 1, INTRA_ONLY_FRAME 2, SWITCH_FRAME 3
    let frame_type = b.read(2)?;
    if frame_type == 0 || frame_type == 3 {
        return None;
    }
    let show_frame = b.read(1)? == 1;
    let model = seq.decoder_model_info.as_ref().filter(|_| seq.decoder_model_info_present_flag);
    let equal_interval = seq.timing_info.as_ref().is_some_and(|t| t.equal_picture_interval);
    if let Some(model) = model.filter(|_| show_frame && !equal_interval) {
        b.read(u32::from(model.frame_presentation_time_length_minus_1) + 1)?;
    }
    if !show_frame {
        b.read(1)?; // showable_frame
    }
    let error_resilient = b.read(1)? == 1;
    b.read(1)?; // disable_cdf_update
    let screen_content_tools = match seq.seq_force_screen_content_tools {
        SELECT_SCREEN_CONTENT_TOOLS => b.read(1)?,
        forced => u32::from(forced),
    };
    if screen_content_tools != 0 && seq.seq_force_integer_mv == SELECT_INTEGER_MV {
        b.read(1)?; // force_integer_mv
    }
    if seq.frame_id_numbers_present_flag {
        let id_len = u32::from(seq.additional_frame_id_length_minus_1) + u32::from(seq.delta_frame_id_length_minus_2) + 3;
        if id_len > 16 {
            return None;
        }
        b.read(id_len)?; // current_frame_id
    }
    b.read(1)?; // frame_size_override_flag
    b.read(u32::from(seq.order_hint_bits))?;
    if frame_type != 2 && !error_resilient {
        b.read(3)?; // primary_ref_frame
    }
    if let Some(model) = model
        && b.read(1)? == 1
    {
        // buffer_removal_time_present_flag
        for op in seq.operating_points.iter().filter(|op| op.decoder_model_present_for_this_op) {
            let idc = u32::from(op.operating_point_idc);
            let in_temporal = (idc >> temporal) & 1 == 1;
            let in_spatial = (idc >> (u32::from(spatial) + 8)) & 1 == 1;
            if idc == 0 || (in_temporal && in_spatial) {
                b.read(u32::from(model.buffer_removal_time_length_minus_1) + 1)?;
            }
        }
    }
    b.read(8)
}

/// Reads bits most significant first.
struct Bits<'a> {
    data: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    /// The next `n` bits, `n` at most 32. None past the end.
    fn read(&mut self, n: u32) -> Option<u32> {
        let mut value = 0u32;
        for _ in 0..n {
            let byte = *self.data.get(self.at / 8)?;
            value = (value << 1) | u32::from((byte >> (7 - self.at % 8)) & 1);
            self.at += 1;
        }
        Some(value)
    }
}

/// Follows an H.264 stream in decoding order from a recovery point
/// ([`Entry::Recovery`]) to the picture FFmpeg's decoder marks recovered
/// (h264_slice.c `h264_field_start`): the reference picture whose
/// `frame_num` is `recovery_frame_cnt` past the recovery point's, an IDR
/// picture, or the sooner one a later recovery point names. FFmpeg outputs
/// no picture shown before it. `frame_num` grows by one after each
/// reference picture, which this counts (frame pictures without
/// `frame_num` gaps).
pub(super) struct Recovery {
    /// The next picture's `frame_num`, counted from the recovery point's.
    frame_num: u32,
    /// The recovered picture's `frame_num`, counted the same way.
    recovers: u32,
}

impl Recovery {
    pub(super) fn new() -> Recovery {
        Recovery { frame_num: 0, recovers: u32::MAX }
    }

    /// The next access unit in decoding order, the recovery point's own
    /// first: whether it holds the recovered picture.
    pub(super) fn recovered(&mut self, params: &CodecParameters, data: &[u8]) -> bool {
        let unit = h264_access_unit(params, data);
        if !unit.picture {
            return false;
        }
        if let Some(frames) = unit.recovery {
            self.recovers = self.recovers.min(self.frame_num.saturating_add(frames));
        }
        let recovered = unit.idr || (unit.reference && self.frame_num == self.recovers);
        if unit.reference {
            self.frame_num = self.frame_num.saturating_add(1);
        }
        recovered
    }
}

/// What one H.264 access unit holds, as far as starting to decode goes.
#[derive(Default)]
struct AccessUnit {
    /// It has a slice.
    picture: bool,
    /// A slice has `nal_ref_idc` above zero.
    reference: bool,
    /// It has an SPS, a PPS, an SPS extension or a subset SPS.
    parameter_sets: bool,
    /// It has an IDR slice.
    idr: bool,
    /// Its recovery-point SEI's `recovery_frame_cnt`; FFmpeg ignores one of
    /// 2^16 or more (h264_sei.c).
    recovery: Option<u32>,
}

fn h264_access_unit(params: &CodecParameters, data: &[u8]) -> AccessUnit {
    let mut unit = AccessUnit::default();
    for nal in nals(data, h264_framing(&params.extradata)) {
        let Some(&header) = nal.first() else { continue };
        match header & 0x1F {
            // non-IDR slice, slice data partition A to C, IDR slice
            kind @ 1..=5 => {
                unit.picture = true;
                unit.reference |= header & 0x60 != 0;
                unit.idr |= kind == 5;
            }
            // SEI
            6 if unit.recovery.is_none() => {
                unit.recovery = sei_payload(&rbsp(&nal[1..]), 6).and_then(ue).filter(|&count| count < 1 << 16);
            }
            7 | 8 | 13 | 15 => unit.parameter_sets = true,
            _ => {}
        }
    }
    unit
}

fn hevc(nals: &[&[u8]]) -> Entry {
    let mut picture = false;
    for nal in nals {
        if nal.len() < 2 {
            continue;
        }
        match (nal[0] >> 1) & 0x3F {
            // IRAP: BLA, IDR, CRA and the reserved IRAP types
            16..=23 => return Entry::Refresh,
            // prefix SEI
            39 if sei_payload(&rbsp(&nal[2..]), 6).is_some() => return Entry::Refresh,
            0..=31 => picture = true,
            _ => {}
        }
    }
    if picture { Entry::Dependent } else { Entry::Refresh }
}

/// How a stream's packets frame their NAL units.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Framing {
    /// Start codes (MPEG-TS, raw streams).
    AnnexB,
    /// Big-endian lengths of this many bytes (MP4, Matroska).
    Length(usize),
}

/// AVCDecoderConfigurationRecord extradata (configurationVersion 1, as
/// FFmpeg's h264 decoder tells it) frames NAL units by length; anything
/// else is Annex B. The packets are never sniffed: a 4-byte length of 256
/// to 511 starts with `00 00 01`.
pub(super) fn h264_framing(extradata: &[u8]) -> Framing {
    match extradata {
        [1, _, _, _, size, ..] => Framing::Length(usize::from(size & 3) + 1),
        _ => Framing::AnnexB,
    }
}

/// HEVCDecoderConfigurationRecord extradata (FFmpeg's hevc decoder takes
/// extradata not starting with a start code as one) frames NAL units by
/// length.
pub(super) fn hevc_framing(extradata: &[u8]) -> Framing {
    if extradata.len() < 23 || extradata.starts_with(&[0, 0, 1]) || extradata.starts_with(&[0, 0, 0, 1]) {
        Framing::AnnexB
    } else {
        Framing::Length(usize::from(extradata[21] & 3) + 1)
    }
}

/// The NAL units of one packet.
pub(super) fn nals(data: &[u8], framing: Framing) -> Vec<&[u8]> {
    let mut out = Vec::new();
    match framing {
        Framing::Length(size) => {
            let mut at = 0;
            while at + size <= data.len() {
                let len = data[at..at + size].iter().fold(0usize, |n, &b| (n << 8) | usize::from(b));
                at += size;
                let end = at.saturating_add(len).min(data.len());
                out.push(&data[at..end]);
                at = end;
            }
        }
        Framing::AnnexB => {
            let starts: Vec<usize> = (0..data.len().saturating_sub(2))
                .filter(|&i| data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1)
                .map(|i| i + 3)
                .collect();
            for (k, &start) in starts.iter().enumerate() {
                let end = starts.get(k + 1).map_or(data.len(), |&next| next - 3);
                out.push(&data[start..end.max(start)]);
            }
        }
    }
    out
}

/// A NAL unit's payload without its emulation-prevention bytes.
pub(super) fn rbsp(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len());
    let mut zeros = 0;
    for &b in payload {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

/// The payload of an SEI RBSP's first message of `payload_type` (6, the
/// recovery point, in both H.264 and HEVC).
fn sei_payload(rbsp: &[u8], payload_type: usize) -> Option<&[u8]> {
    let mut at = 0;
    // more_rbsp_data: messages until the stop bit.
    while at < rbsp.len() && rbsp[at..] != [0x80] {
        let (kind, next) = sei_number(rbsp, at)?;
        let (size, next) = sei_number(rbsp, next)?;
        let end = next.saturating_add(size);
        if kind == payload_type {
            return rbsp.get(next..end.min(rbsp.len()));
        }
        at = end;
    }
    None
}

/// The Exp-Golomb `ue(v)` at the start of `bits`.
fn ue(bits: &[u8]) -> Option<u32> {
    let bit = |i: usize| bits.get(i / 8).map(|byte| (byte >> (7 - i % 8)) & 1);
    let mut zeros = 0;
    while bit(zeros)? == 0 {
        zeros += 1;
        if zeros > 31 {
            return None;
        }
    }
    let mut value = 1u64;
    for i in 0..zeros {
        value = (value << 1) | u64::from(bit(zeros + 1 + i)?);
    }
    u32::try_from(value - 1).ok()
}

/// An SEI payload type or size: 0xFF bytes adding 255 each, then the last
/// byte. The value and where the next field starts.
fn sei_number(rbsp: &[u8], mut at: usize) -> Option<(usize, usize)> {
    let mut value = 0usize;
    loop {
        let byte = *rbsp.get(at)?;
        at += 1;
        value = value.saturating_add(usize::from(byte));
        if byte != 0xFF {
            return Some((value, at));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxideav_core::CodecId;

    /// [`NonReference::check`] with nothing learnt from earlier packets.
    fn non_reference(params: &CodecParameters, data: &[u8]) -> bool {
        NonReference::default().check(params, data)
    }

    fn params(codec: &str, extradata: &[u8]) -> CodecParameters {
        let mut p = CodecParameters::video(CodecId::new(codec));
        p.extradata = extradata.to_vec();
        p
    }

    fn length_prefixed(nals: &[&[u8]]) -> Vec<u8> {
        nals.iter().flat_map(|n| (n.len() as u32).to_be_bytes().into_iter().chain(n.iter().copied())).collect()
    }

    fn annex_b(nals: &[&[u8]]) -> Vec<u8> {
        nals.iter().flat_map(|n| [0, 0, 0, 1].into_iter().chain(n.iter().copied())).collect()
    }

    const AVCC: &[u8] = &[1, 0x64, 0, 0x1F, 0xFF, 0xE1];
    const IDR: &[u8] = &[0x65, 0x88, 0x84];
    const NON_IDR_I: &[u8] = &[0x41, 0x9A, 0x00];
    const AUD: &[u8] = &[0x09, 0x10];
    /// x264's version string SEI (user data unregistered), then a recovery
    /// point: the second message is the one that counts.
    const SEI_USER_THEN_RECOVERY: &[u8] = &[0x06, 0x05, 0x02, 0xAB, 0xCD, 0x06, 0x01, 0xC4, 0x80];
    const SEI_BUFFERING_PERIOD: &[u8] = &[0x06, 0x00, 0x01, 0x80, 0x80];

    #[test]
    fn h264_idr_and_recovery_points_start_decoding_other_i_frames_depend() {
        let p = params("h264", AVCC);
        assert_eq!(entry(&p, &length_prefixed(&[AUD, IDR])), Entry::Refresh);
        assert_eq!(entry(&p, &length_prefixed(&[SEI_USER_THEN_RECOVERY, NON_IDR_I])), Entry::Refresh);
        assert_eq!(entry(&p, &length_prefixed(&[SEI_BUFFERING_PERIOD, NON_IDR_I])), Entry::Dependent);
        assert_eq!(entry(&p, &length_prefixed(&[AUD, NON_IDR_I])), Entry::Dependent);
        // No picture: the container's mark stands.
        assert_eq!(entry(&p, &length_prefixed(&[AUD])), Entry::Refresh);
    }

    #[test]
    fn h264_without_avcc_extradata_is_annex_b() {
        let p = params("h264", &[]);
        assert_eq!(entry(&p, &annex_b(&[AUD, NON_IDR_I])), Entry::Dependent);
        assert_eq!(entry(&p, &annex_b(&[AUD, IDR])), Entry::Refresh);
        // A 3-byte start code too.
        let mut short = vec![0, 0, 1];
        short.extend_from_slice(IDR);
        assert_eq!(entry(&p, &short), Entry::Refresh);
    }

    /// An emulation-prevention byte inside an SEI payload ahead of the
    /// recovery point must not shift the message boundaries.
    #[test]
    fn h264_sei_parsing_drops_emulation_prevention() {
        let p = params("h264", AVCC);
        // payload type 5, size 3: 00 00 03 01 escapes the payload 00 00 01.
        let sei: &[u8] = &[0x06, 0x05, 0x03, 0x00, 0x00, 0x03, 0x01, 0x06, 0x01, 0xC4, 0x80];
        assert_eq!(entry(&p, &length_prefixed(&[sei, NON_IDR_I])), Entry::Refresh);
    }

    #[test]
    fn hevc_irap_pictures_start_decoding_trailing_pictures_depend() {
        let hvcc = {
            let mut e = vec![1u8; 23];
            e[21] = 0x03;
            e
        };
        let p = params("hevc", &hvcc);
        let cra: &[u8] = &[21 << 1, 1, 0xAF];
        let idr: &[u8] = &[19 << 1, 1, 0xAF];
        let trail_r: &[u8] = &[1 << 1, 1, 0xD0];
        let recovery: &[u8] = &[39 << 1, 1, 0x06, 0x01, 0x80, 0x80];
        assert_eq!(entry(&p, &length_prefixed(&[cra])), Entry::Refresh);
        assert_eq!(entry(&p, &length_prefixed(&[idr])), Entry::Refresh);
        assert_eq!(entry(&p, &length_prefixed(&[trail_r])), Entry::Dependent);
        assert_eq!(entry(&p, &length_prefixed(&[recovery, trail_r])), Entry::Refresh);
        assert_eq!(entry(&params("hevc", &[]), &annex_b(&[trail_r])), Entry::Dependent);
    }

    /// Only an access unit whose every slice has nal_ref_idc 0 is one no
    /// other picture predicts from.
    #[test]
    fn h264_non_reference_pictures() {
        let p = params("h264", AVCC);
        let b_nonref: &[u8] = &[0x01, 0x9E, 0x00];
        let b_ref: &[u8] = &[0x21, 0x9E, 0x00];
        assert!(non_reference(&p, &length_prefixed(&[AUD, b_nonref, b_nonref])));
        assert!(!non_reference(&p, &length_prefixed(&[AUD, b_nonref, b_ref])));
        assert!(!non_reference(&p, &length_prefixed(&[NON_IDR_I])));
        assert!(!non_reference(&p, &length_prefixed(&[AUD])));
        assert!(!non_reference(&params("hevc", &[]), &annex_b(&[&[1 << 1, 1, 0xD0]])));
    }

    /// A packet that carries parameter sets is decoded: skipping it would
    /// drop them, and the pictures after it need them.
    #[test]
    fn h264_packets_with_parameter_sets_are_not_skipped() {
        let p = params("h264", AVCC);
        let b_nonref: &[u8] = &[0x01, 0x9E, 0x00];
        // SPS, PPS, SPS extension, subset SPS
        for header in [0x67u8, 0x68, 0x6D, 0x6F] {
            let set: &[u8] = &[header, 0x64, 0x00, 0x1F];
            assert!(!non_reference(&p, &length_prefixed(&[set, b_nonref])), "NAL header {header:#x}");
            assert!(!non_reference(&p, &length_prefixed(&[b_nonref, set])), "NAL header {header:#x} behind the slice");
        }
        assert!(non_reference(&p, &length_prefixed(&[AUD, SEI_BUFFERING_PERIOD, b_nonref])));
    }

    /// A recovery point with recovery_frame_cnt 2 recovers at the reference
    /// picture two frame_nums on; non-reference pictures do not advance
    /// frame_num.
    #[test]
    fn h264_recovery_point_with_a_count_recovers_that_many_reference_frames_later() {
        let p = params("h264", AVCC);
        // recovery_frame_cnt ue(v) 2 = 011, exact_match 1, broken_link 0,
        // changing_slice_group_idc 00, payload alignment 1.
        let recovery_2: &[u8] = &[0x06, 0x06, 0x01, 0x71, 0x80];
        let p_ref: &[u8] = &[0x41, 0x9A, 0x00];
        let b_nonref: &[u8] = &[0x01, 0x9E, 0x00];
        let entry_unit = length_prefixed(&[AUD, recovery_2, p_ref]);
        assert_eq!(entry(&p, &entry_unit), Entry::Recovery { frames: 2 });
        let mut recovery = Recovery::new();
        let order = [&entry_unit, &length_prefixed(&[b_nonref]), &length_prefixed(&[p_ref]),
            &length_prefixed(&[b_nonref]), &length_prefixed(&[p_ref])];
        let recovered: Vec<bool> = order.iter().map(|unit| recovery.recovered(&p, unit)).collect();
        assert_eq!(recovered, [false, false, false, false, true]);
    }

    /// A later recovery point that names a sooner picture, or an IDR
    /// picture, ends the recovery there, as in FFmpeg.
    #[test]
    fn h264_recovery_ends_early_at_a_sooner_recovery_point_or_an_idr() {
        let p = params("h264", AVCC);
        let recovery_9: &[u8] = &[0x06, 0x06, 0x01, 0x15, 0x80];
        let p_ref: &[u8] = &[0x41, 0x9A, 0x00];
        let recovery_0: &[u8] = &[0x06, 0x06, 0x01, 0xC4, 0x80];
        let mut recovery = Recovery::new();
        assert_eq!(entry(&p, &length_prefixed(&[recovery_9, p_ref])), Entry::Recovery { frames: 9 });
        assert!(!recovery.recovered(&p, &length_prefixed(&[recovery_9, p_ref])));
        assert!(recovery.recovered(&p, &length_prefixed(&[recovery_0, p_ref])));
        let mut recovery = Recovery::new();
        assert!(!recovery.recovered(&p, &length_prefixed(&[recovery_9, p_ref])));
        assert!(recovery.recovered(&p, &length_prefixed(&[AUD, IDR])));
    }

    /// An hvcC record with `numTemporalLayers` `layers` and no arrays.
    fn hvcc(layers: u8) -> Vec<u8> {
        let mut e = vec![1u8; 23];
        e[21] = (layers << 3) | 3;
        e[22] = 0;
        e
    }

    /// A TRAIL_N slice of layer 0 with `TemporalId` `tid`.
    fn trail_n(tid: u8) -> Vec<u8> {
        vec![0, tid + 1, 0xD0]
    }

    /// An SPS NAL unit of layer 0 with `sps_max_sub_layers_minus1` `top`,
    /// as long as a real one: the NAL unit header, the byte with the field,
    /// the 12 bytes of the general `profile_tier_level` and the start of
    /// what follows.
    fn hevc_sps(top: u8) -> Vec<u8> {
        let mut sps = vec![33 << 1, 1, (top << 1) | 1];
        sps.extend_from_slice(&[0x01, 0x60, 0x80, 0x80, 0x80, 0x90, 0x80, 0x80, 0x80, 0x80, 0x80, 0x5D]);
        sps.extend_from_slice(&[0xA0, 0x0A, 0x08, 0x0F, 0x16]);
        sps
    }

    const HEVC_IDR: &[u8] = &[19 << 1, 1, 0xAF];

    /// A sub-layer non-reference slice is skipped only in the top temporal
    /// sub-layer: a picture of a higher sub-layer may predict from it.
    #[test]
    fn hevc_non_reference_pictures_are_top_sub_layer_n_slices() {
        let trail_r: &[u8] = &[1 << 1, 1, 0xD0];
        let cra: &[u8] = &[21 << 1, 1, 0xAF];
        let p = params("hevc", &hvcc(1));
        assert!(non_reference(&p, &length_prefixed(&[&trail_n(0)])));
        assert!(non_reference(&p, &length_prefixed(&[&[8 << 1, 1, 0xD0]]))); // RASL_N
        assert!(!non_reference(&p, &length_prefixed(&[trail_r])));
        assert!(!non_reference(&p, &length_prefixed(&[&trail_n(0), trail_r])));
        assert!(!non_reference(&p, &length_prefixed(&[cra])));
        let two_layers = params("hevc", &hvcc(2));
        assert!(!non_reference(&two_layers, &length_prefixed(&[&trail_n(0)])));
        assert!(non_reference(&two_layers, &length_prefixed(&[&trail_n(1)])));
        // Top sub-layer unknown: nothing is skipped.
        assert!(!non_reference(&params("hevc", &hvcc(0)), &length_prefixed(&[&trail_n(0)])));
        assert!(!non_reference(&params("hevc", &[]), &annex_b(&[&trail_n(0)])));
        // An SPS (sps_max_sub_layers_minus1 0) in the extradata tells it.
        let sps = hevc_sps(0);
        assert!(non_reference(&params("hevc", &annex_b(&[&sps])), &annex_b(&[&trail_n(0)])));
        // One in a packet does not make its own packet one to skip: the
        // packet carries the SPS to the decoder.
        assert!(!non_reference(&params("hevc", &[]), &annex_b(&[&sps, &trail_n(0)])));
        // An SPS in a keyframe tells it for the packets after it.
        let mut stream = NonReference::default();
        let ts = params("hevc", &[]);
        assert!(!stream.check(&ts, &annex_b(&[&sps, HEVC_IDR])));
        assert!(stream.check(&ts, &annex_b(&[&trail_n(0)])));
        // In the hvcC arrays: one array of one SPS.
        let mut arrays = hvcc(0);
        arrays[22] = 1;
        arrays.extend_from_slice(&[0x80 | 33, 0, 1, 0, sps.len() as u8]);
        arrays.extend_from_slice(&sps);
        assert!(non_reference(&params("hevc", &arrays), &length_prefixed(&[&trail_n(0)])));
    }

    /// Dolby Vision keeps its enhancement layer in the packets of the base
    /// layer: NAL unit type 63 wraps an enhancement-layer NAL unit, or the
    /// NAL units have a `nuh_layer_id` above 0. A second decoder reads
    /// them, and its pictures have references of their own, so such a
    /// packet is decoded. The RPU (type 62) alone leaves a packet one to
    /// skip.
    #[test]
    fn hevc_packets_with_an_enhancement_layer_are_not_skipped() {
        let p = params("hevc", &hvcc(1));
        let rpu: &[u8] = &[62 << 1, 1, 0x19, 0x08, 0x09];
        // The two bytes of the wrapper, then an enhancement-layer TRAIL_R slice.
        let wrapped_trail_r: &[u8] = &[63 << 1, 1, 1 << 1, 1, 0xD0];
        assert!(!non_reference(&p, &length_prefixed(&[&trail_n(0), rpu, wrapped_trail_r])));
        // The wrapper is not opened: one around a TRAIL_N slice is decoded too.
        let wrapped_trail_n: &[u8] = &[63 << 1, 1, 0, 1, 0xD0];
        assert!(!non_reference(&p, &length_prefixed(&[&trail_n(0), rpu, wrapped_trail_n])));
        // A TRAIL_N slice of nuh_layer_id 1, with the base layer's and alone.
        let layer_1_trail_n: &[u8] = &[0, (1 << 3) | 1, 0xD0];
        assert!(!non_reference(&p, &length_prefixed(&[&trail_n(0), layer_1_trail_n])));
        assert!(!non_reference(&p, &length_prefixed(&[layer_1_trail_n])));
        // nuh_layer_id 32: its top bit is the last bit of the first header byte.
        assert!(!non_reference(&p, &length_prefixed(&[&trail_n(0), &[1, 1, 0xD0]])));
        // An SEI of nuh_layer_id 1.
        assert!(!non_reference(&p, &length_prefixed(&[&trail_n(0), &[39 << 1, (1 << 3) | 1, 0x89, 0x01, 0x80]])));
        assert!(non_reference(&p, &length_prefixed(&[&trail_n(0), rpu])));
    }

    /// Only NAL unit types known to leave the pictures after them alone go
    /// with a skipped picture: access unit delimiter, filler data, SEI,
    /// RPU. With a reserved or unspecified type, an end of sequence or of
    /// bitstream, or a NAL unit too short for its header, the packet is
    /// decoded.
    #[test]
    fn hevc_packets_with_unknown_nal_units_are_not_skipped() {
        let p = params("hevc", &hvcc(1));
        // RSV_VCL_N10, RSV_VCL_N12, RSV_VCL_N14
        for kind in [10u8, 12, 14] {
            assert!(!non_reference(&p, &length_prefixed(&[&[kind << 1, 1, 0xD0]])), "slice type {kind}");
        }
        // EOS, EOB, RSV_NVCL41, RSV_NVCL47, UNSPEC48, UNSPEC61
        for kind in [36u8, 37, 41, 47, 48, 61] {
            assert!(!non_reference(&p, &length_prefixed(&[&trail_n(0), &[kind << 1, 1]])), "NAL unit type {kind}");
        }
        assert!(!non_reference(&p, &length_prefixed(&[&trail_n(0), &[35 << 1]])));
        // AUD, prefix SEI, the slice, suffix SEI, filler data.
        let known = length_prefixed(&[
            &[35 << 1, 1, 0x50],
            &[39 << 1, 1, 0x89, 0x01, 0x80, 0x80],
            &trail_n(0),
            &[40 << 1, 1, 0x89, 0x01, 0x80, 0x80],
            &[38 << 1, 1, 0xFF, 0x80],
        ]);
        assert!(non_reference(&p, &known));
    }

    /// The top sub-layer is only ever raised by what a packet holds: a
    /// damaged SPS that tells a lower one than the extradata, or than an
    /// SPS before it, would get pictures skipped that others predict from.
    #[test]
    fn hevc_damaged_sps_does_not_lower_the_top_sub_layer() {
        let two_layers = params("hevc", &hvcc(2));
        // Three bytes, too short for an SPS; it tells one sub-layer.
        let short_sps: &[u8] = &[33 << 1, 1, 0x01];
        let mut stream = NonReference::default();
        assert!(!stream.check(&two_layers, &length_prefixed(&[short_sps, HEVC_IDR])));
        assert!(!stream.check(&two_layers, &length_prefixed(&[&trail_n(0)])));
        assert!(stream.check(&two_layers, &length_prefixed(&[&trail_n(1)])));
        // A whole SPS in a packet does not lower what the extradata tells either.
        let mut stream = NonReference::default();
        assert!(!stream.check(&two_layers, &length_prefixed(&[&hevc_sps(0), HEVC_IDR])));
        assert!(!stream.check(&two_layers, &length_prefixed(&[&trail_n(0)])));
        assert!(stream.check(&two_layers, &length_prefixed(&[&trail_n(1)])));
        // A higher one raises it, and a lower one after that does not lower it.
        let one_layer = params("hevc", &hvcc(1));
        let mut stream = NonReference::default();
        assert!(!stream.check(&one_layer, &length_prefixed(&[&hevc_sps(1), HEVC_IDR])));
        assert!(!stream.check(&one_layer, &length_prefixed(&[&hevc_sps(0), HEVC_IDR])));
        assert!(!stream.check(&one_layer, &length_prefixed(&[&trail_n(0)])));
        assert!(stream.check(&one_layer, &length_prefixed(&[&trail_n(1)])));
        // The count of the hvcC record and the SPS in its arrays differ: the higher.
        let sps = hevc_sps(1);
        let mut arrays = hvcc(1);
        arrays[22] = 1;
        arrays.extend_from_slice(&[0x80 | 33, 0, 1, 0, sps.len() as u8]);
        arrays.extend_from_slice(&sps);
        let differ = params("hevc", &arrays);
        assert!(!non_reference(&differ, &length_prefixed(&[&trail_n(0)])));
        assert!(non_reference(&differ, &length_prefixed(&[&trail_n(1)])));
        // With no extradata: an SPS that is too short, of another layer, or
        // with forbidden_zero_bit set teaches nothing.
        let bare = params("hevc", &[]);
        let (mut layer_1, mut forbidden) = (hevc_sps(0), hevc_sps(0));
        layer_1[1] = (1 << 3) | 1;
        forbidden[0] |= 0x80;
        let damaged: [&[u8]; 3] = [short_sps, &layer_1, &forbidden];
        for sps in damaged {
            let mut stream = NonReference::default();
            assert!(!stream.check(&bare, &annex_b(&[sps, HEVC_IDR])));
            assert!(!stream.check(&bare, &annex_b(&[&trail_n(0)])), "SPS {sps:02x?}");
        }
        // A NAL unit header with forbidden_zero_bit set, or with
        // nuh_temporal_id_plus1 0: the packet is damaged.
        assert!(!non_reference(&one_layer, &length_prefixed(&[&[0x80, 0x01, 0xD0]])));
        assert!(!non_reference(&one_layer, &length_prefixed(&[&trail_n(0), &[0x80 | (39 << 1), 1, 0x89, 0x01, 0x80]])));
        assert!(!non_reference(&one_layer, &length_prefixed(&[&trail_n(0), &[35 << 1, 0, 0x50]])));
    }

    /// A packet with a VPS, SPS or PPS is decoded: skipping it would drop
    /// the parameter sets, and the pictures after it need them. Its SPS
    /// still tells the top sub-layer for the packets after it.
    #[test]
    fn hevc_packets_with_parameter_sets_are_not_skipped() {
        let p = params("hevc", &hvcc(1));
        let vps: &[u8] = &[32 << 1, 1, 0x0C, 0x01];
        let pps: &[u8] = &[34 << 1, 1, 0xC1, 0x72];
        assert!(!non_reference(&p, &length_prefixed(&[vps, &trail_n(0)])));
        assert!(!non_reference(&p, &length_prefixed(&[&hevc_sps(0), &trail_n(0)])));
        assert!(!non_reference(&p, &length_prefixed(&[pps, &trail_n(0)])));
        assert!(!non_reference(&p, &length_prefixed(&[&trail_n(0), pps])));
        let (ts, mut stream) = (params("hevc", &[]), NonReference::default());
        assert!(!stream.check(&ts, &annex_b(&[&hevc_sps(0), &trail_n(0)])));
        assert!(stream.check(&ts, &annex_b(&[&trail_n(0)])));
    }

    /// Writes bits most significant first.
    #[derive(Default)]
    struct BitWriter {
        bytes: Vec<u8>,
        bits: usize,
    }

    impl BitWriter {
        fn put(&mut self, n: u32, value: u32) -> &mut Self {
            for i in (0..n).rev() {
                if self.bits.is_multiple_of(8) {
                    self.bytes.push(0);
                }
                *self.bytes.last_mut().unwrap() |= (((value >> i) & 1) as u8) << (7 - self.bits % 8);
                self.bits += 1;
            }
            self
        }
    }

    fn obu(kind: u8, payload: &[u8]) -> Vec<u8> {
        assert!(payload.len() < 128);
        let mut out = vec![(kind << 3) | 2, payload.len() as u8];
        out.extend_from_slice(payload);
        out
    }

    /// A 320x240 profile-0 sequence header: `order_hint_bits` order-hint
    /// bits, screen content tools and integer MV chosen per frame, no frame
    /// ids, no decoder model.
    fn av1_sequence_header_with(order_hint_bits: u32) -> Vec<u8> {
        let mut w = BitWriter::default();
        w.put(3, 0).put(1, 0).put(1, 0).put(1, 0).put(1, 0); // profile, still, reduced, timing, display delay
        w.put(5, 0).put(12, 0).put(5, 0); // one operating point, idc 0, level 0
        w.put(4, 8).put(4, 8).put(9, 319).put(9, 239); // frame size bits and maxima
        w.put(1, 0); // frame_id_numbers_present_flag
        w.put(7, 0); // 128x128 SB, filter intra, intra edge, interintra, masked, warped, dual filter
        w.put(1, 1).put(1, 0).put(1, 0); // enable_order_hint, jnt_comp, ref_frame_mvs
        w.put(1, 1).put(1, 1).put(3, order_hint_bits - 1); // choose screen content tools, choose integer mv, order hint bits
        w.put(3, 0); // superres, cdef, restoration
        w.put(1, 0).put(1, 0).put(1, 0).put(1, 0).put(2, 0).put(1, 0); // color config
        w.put(1, 0).put(1, 1); // film grain, trailing bit
        let seq = parse_sequence_header(&w.bytes).unwrap();
        assert_eq!(u32::from(seq.order_hint_bits), order_hint_bits);
        assert_eq!((seq.seq_force_screen_content_tools, seq.seq_force_integer_mv), (2, 2));
        obu(1, &w.bytes)
    }

    /// The sequence header the frames of [`av1_frame`] are written for: 7
    /// order-hint bits.
    fn av1_sequence_header() -> Vec<u8> {
        av1_sequence_header_with(7)
    }

    /// An OBU_FRAME whose header has `frame_type` (KEY_FRAME 0, INTER_FRAME
    /// 1 or INTRA_ONLY_FRAME 2), shows itself, picks screen content tools
    /// (so `force_integer_mv` is read) and has a 7-bit order hint. An inter
    /// frame then has `primary_ref_frame` 7; an inter and an intra-only
    /// frame have `refresh_frame_flags` `refresh`. A shown key frame has
    /// neither, and no `error_resilient_mode`. Then set bits: a misread by
    /// one bit either way reads a set bit.
    fn av1_frame(frame_type: u32, refresh: u32) -> Vec<u8> {
        let (key, intra) = (frame_type == 0, frame_type != 1);
        let mut w = BitWriter::default();
        w.put(1, 0).put(2, frame_type).put(1, 1); // show_existing_frame, frame_type, show_frame
        if !key {
            w.put(1, 0); // error_resilient_mode
        }
        w.put(1, 0).put(1, 1).put(1, 0); // disable_cdf_update, allow_screen_content_tools, force_integer_mv
        w.put(1, 0).put(7, 5); // frame_size_override_flag, order_hint
        if !intra {
            w.put(3, 7); // primary_ref_frame
        }
        if !key {
            w.put(8, refresh); // refresh_frame_flags
        }
        w.put(16, 0xFFFF);
        obu(6, &w.bytes)
    }

    /// Stream parameters whose av1C record holds `sequence_header`.
    fn av1_params(sequence_header: Vec<u8>) -> CodecParameters {
        let record: Vec<u8> = [0x81, 0x00, 0x0C, 0x00].into_iter().chain(sequence_header).collect();
        params("av1", &record)
    }

    /// A temporal unit: a temporal delimiter, then `obus`.
    fn av1_unit(obus: &[Vec<u8>]) -> Vec<u8> {
        obu(2, &[]).into_iter().chain(obus.iter().flatten().copied()).collect()
    }

    #[test]
    fn av1_non_reference_frames_refresh_no_slot() {
        let p = av1_params(av1_sequence_header());
        assert!(non_reference(&p, &av1_unit(&[av1_frame(1, 0)])));
        assert!(!non_reference(&p, &av1_unit(&[av1_frame(1, 0x01)])));
        assert!(!non_reference(&p, &av1_unit(&[av1_frame(1, 0x80)])));
        // INTRA_ONLY has no primary_ref_frame: refresh_frame_flags comes
        // right after the order hint. Read three bits later, the flags of
        // the first frame would take in the set bits behind them.
        assert!(non_reference(&p, &av1_unit(&[av1_frame(2, 0)])));
        assert!(!non_reference(&p, &av1_unit(&[av1_frame(2, 0x10)])));
        assert!(!non_reference(&p, &av1_unit(&[av1_frame(0, 0)]))); // key frame
        assert!(!non_reference(&p, &av1_unit(&[obu(3, &[0x80])]))); // show_existing_frame
        assert!(!non_reference(&p, &av1_unit(&[av1_frame(1, 0), av1_frame(1, 0x04)])));
        assert!(!non_reference(&p, &av1_unit(&[]))); // no frame at all
        // No sequence header in the extradata: one in a packet tells it for
        // the packets after it. Its own packet carries it to the decoder.
        let bare = params("av1", &[]);
        assert!(!non_reference(&bare, &av1_unit(&[av1_frame(1, 0)])));
        assert!(!non_reference(&bare, &av1_unit(&[av1_sequence_header(), av1_frame(1, 0)])));
        let mut stream = NonReference::default();
        assert!(!stream.check(&bare, &av1_unit(&[av1_sequence_header(), av1_frame(0, 0)])));
        assert!(stream.check(&bare, &av1_unit(&[av1_frame(1, 0)])));
    }

    /// A packet with a sequence header is decoded: skipping it would drop
    /// the header, and the frames after it need it.
    #[test]
    fn av1_packets_with_a_sequence_header_are_not_skipped() {
        let p = av1_params(av1_sequence_header());
        assert!(!non_reference(&p, &av1_unit(&[av1_sequence_header(), av1_frame(1, 0)])));
        assert!(!non_reference(&p, &av1_unit(&[av1_frame(1, 0), av1_sequence_header()])));
        assert!(non_reference(&p, &av1_unit(&[av1_frame(1, 0)])));
    }

    /// A sequence header that does not parse leaves the frame headers
    /// after it unreadable. The header of the av1C record does not stand
    /// in for it, in its own packet or in the packets after it, until a
    /// packet carries a whole one.
    #[test]
    fn av1_damaged_sequence_header_is_not_replaced_by_the_records() {
        let p = av1_params(av1_sequence_header());
        // seq_profile 7 is reserved.
        let damaged = obu(1, &[0xE0, 0, 0, 0]);
        assert!(!non_reference(&p, &av1_unit(&[damaged.clone(), av1_frame(1, 0)])));
        let mut stream = NonReference::default();
        assert!(!stream.check(&p, &av1_unit(&[damaged, av1_frame(0, 0)])));
        assert!(!stream.check(&p, &av1_unit(&[av1_frame(1, 0)])));
        assert!(!stream.check(&p, &av1_unit(&[av1_sequence_header(), av1_frame(0, 0)])));
        assert!(stream.check(&p, &av1_unit(&[av1_frame(1, 0)])));
    }

    /// The sequence header a packet carried is the one in force for the
    /// frames after it, not the one of the av1C record. Here the record
    /// has 5 order-hint bits and the stream 7: read with the record's, the
    /// flags of a frame start two bits early and take in set bits.
    #[test]
    fn av1_sequence_header_of_a_packet_replaces_the_records() {
        let stale = av1_params(av1_sequence_header_with(5));
        assert!(!non_reference(&stale, &av1_unit(&[av1_frame(1, 0)])));
        let mut stream = NonReference::default();
        assert!(!stream.check(&stale, &av1_unit(&[av1_sequence_header(), av1_frame(0, 0)])));
        assert!(stream.check(&stale, &av1_unit(&[av1_frame(1, 0)])));
        assert!(!stream.check(&stale, &av1_unit(&[av1_frame(1, 0x02)])));
    }

    /// A packet the OBU walk does not read to its end is damaged, and what
    /// its unread bytes hold is unknown: it is decoded. So is one with an
    /// OBU of a reserved type.
    #[test]
    fn av1_packets_not_read_to_the_end_are_not_skipped() {
        let p = av1_params(av1_sequence_header());
        let with_tail =
            |tail: &[u8]| -> Vec<u8> { av1_unit(&[av1_frame(1, 0)]).into_iter().chain(tail.iter().copied()).collect() };
        assert!(!non_reference(&p, &with_tail(&[0x80]))); // obu_forbidden_bit
        assert!(!non_reference(&p, &with_tail(&[(6 << 3) | 2, 0x7F]))); // a size past the end
        assert!(!non_reference(&p, &with_tail(&[(2 << 3) | 4]))); // no extension byte
        assert!(!non_reference(&p, &with_tail(&obu(9, &[])))); // a reserved type
        assert!(!non_reference(&p, &with_tail(&obu(8, &[0, 0])))); // OBU_TILE_LIST
        assert!(non_reference(&p, &with_tail(&obu(15, &[0, 0])))); // OBU_PADDING
        assert!(non_reference(&p, &with_tail(&obu(5, &[1, 0, 40, 0, 10, 0x80])))); // OBU_METADATA
    }

    /// Real encodes: decoding a stream without the packets
    /// [`non_reference`] picks gives every other picture bit-exact, and the
    /// encoder's hierarchical GOP has such packets to skip.
    #[test]
    fn skipping_non_reference_packets_leaves_every_other_picture_bit_exact() {
        use oxideav_core::{Error, Frame, MediaType};
        let encodes: [(&str, &[&str]); 3] = [
            ("hevc.mkv", &["-c:v", "libx265", "-preset", "medium", "-x265-params", "log-level=error:bframes=4:b-pyramid=1"]),
            ("hevc.ts", &["-c:v", "libx265", "-preset", "medium", "-x265-params", "log-level=error:bframes=4:b-pyramid=1"]),
            ("av1.mkv", &["-c:v", "libsvtav1", "-preset", "10", "-svtav1-params", "hierarchical-levels=3"]),
        ];
        for (name, codec) in encodes {
            let path = std::env::temp_dir().join(format!("peartube_nonref_skip_{}_{name}", std::process::id()));
            let status = std::process::Command::new(refcheck::system_ffmpeg())
                .args(["-nostdin", "-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=size=320x240:rate=25:duration=4",
                    "-pix_fmt", "yuv420p"])
                .args(codec)
                .arg(&path)
                .status()
                .unwrap();
            assert!(status.success(), "encode {name}");
            let ctx = codecs::context();
            let format = refcheck::probe_container(&ctx, &path).unwrap();
            let decode = |skip: bool| {
                let file = Box::new(std::fs::File::open(&path).unwrap());
                let mut demux = ctx.containers.open_demuxer(&format, file, &ctx.codecs).unwrap();
                let stream = demux.streams().iter().find(|s| s.params.media_type == MediaType::Video).unwrap().clone();
                let mut decoder = ctx.codecs.first_decoder(&stream.params).unwrap();
                let (mut pictures, mut skipped, mut non_ref) = (Vec::new(), 0, NonReference::default());
                let drain = |decoder: &mut dyn oxideav_core::Decoder, pictures: &mut Vec<(Option<i64>, String)>| loop {
                    match decoder.receive_frame() {
                        Ok(Frame::Video(f)) => pictures.push((f.pts, refcheck::md5_hex(&refcheck::pack(&f, &[(320, 240), (160, 120), (160, 120)])))),
                        Ok(_) => {}
                        Err(Error::NeedMore | Error::Eof) => break,
                        Err(e) => panic!("{name}: receive: {e}"),
                    }
                };
                loop {
                    match demux.next_packet() {
                        Ok(packet) if packet.stream_index == stream.index => {
                            if skip && non_ref.check(&stream.params, &packet.data) {
                                skipped += 1;
                                continue;
                            }
                            decoder.send_packet(&packet).unwrap();
                            drain(decoder.as_mut(), &mut pictures);
                        }
                        Ok(_) => {}
                        Err(Error::Eof) => break,
                        Err(e) => panic!("{name}: demux: {e}"),
                    }
                }
                decoder.flush().unwrap();
                drain(decoder.as_mut(), &mut pictures);
                (pictures, skipped)
            };
            let (all, none_skipped) = decode(false);
            let (kept, skipped) = decode(true);
            assert_eq!((all.len(), none_skipped), (100, 0), "{name}: complete decode");
            assert!(skipped >= 20, "{name}: {skipped} non-reference packets of 100");
            assert_eq!(kept.len() + skipped, all.len(), "{name}: one picture per kept packet");
            let reference: std::collections::HashMap<_, _> = all.into_iter().collect();
            for (pts, md5) in &kept {
                assert_eq!(reference.get(pts), Some(md5), "{name}: picture at pts {pts:?}");
            }
            eprintln!("{name}: skipped {skipped}/100 packets, {} pictures bit-exact", kept.len());
            std::fs::remove_file(&path).expect("remove the encoded fixture");
        }
    }
}
