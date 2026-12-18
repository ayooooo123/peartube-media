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
/// False for anything else, and for anything that does not parse.
///
/// One per stream: it keeps what the stream's packets tell, the HEVC top
/// temporal sub-layer of an in-band SPS where the extradata has none
/// (MPEG-TS). A seek decodes from a keyframe, which carries the SPS there.
#[derive(Default)]
pub(super) struct NonReference {
    hevc_top: Option<u8>,
}

impl NonReference {
    /// Whether `data`, a packet of the stream of `params`, holds such a
    /// picture.
    pub(super) fn check(&mut self, params: &CodecParameters, data: &[u8]) -> bool {
        match params.codec_id.as_str() {
            "h264" => {
                let unit = h264_access_unit(params, data);
                unit.picture && !unit.reference
            }
            "hevc" | "h265" => hevc_non_reference(params, data, &mut self.hevc_top),
            "av1" => av1_non_reference(params, data),
            _ => false,
        }
    }
}

/// HEVC: every slice is a sub-layer non-reference picture (TRAIL_N, TSA_N,
/// STSA_N, RADL_N, RASL_N, RSV_VCL_N10/12/14) in the stream's highest
/// temporal sub-layer. Pictures of a higher sub-layer may predict from a
/// sub-layer non-reference picture, so one below the top is decoded. The
/// top sub-layer comes from the hvcC record's `numTemporalLayers` or from an
/// SPS (`sps_max_sub_layers_minus1`) in the extradata or in this or an
/// earlier packet (`in_band`); with neither, nothing is skipped. Such a
/// picture is not `prevTid0Pic` either (H.265 8.3.1), so later picture
/// order counts do not depend on it.
fn hevc_non_reference(params: &CodecParameters, data: &[u8], in_band: &mut Option<u8>) -> bool {
    let mut top = in_band.or_else(|| hevc_top_sub_layer(&params.extradata));
    let mut temporal_id = None;
    for nal in nals(data, hevc_framing(&params.extradata)) {
        if nal.len() < 2 {
            continue;
        }
        match (nal[0] >> 1) & 0x3F {
            // An SPS ahead of the slices.
            33 if nal.len() > 2 => {
                *in_band = Some((nal[2] >> 1) & 7);
                top = *in_band;
            }
            kind @ 0..=14 if kind % 2 == 0 => {
                let Some(id) = (nal[1] & 7).checked_sub(1) else { return false };
                if temporal_id.is_some_and(|t| t != id) {
                    return false;
                }
                temporal_id = Some(id);
            }
            // Any other slice: a reference picture or an IRAP picture.
            0..=31 => return false,
            _ => {}
        }
    }
    temporal_id.is_some() && temporal_id == top
}

/// The highest `TemporalId` of an HEVC stream, from its extradata: an hvcC
/// record's `numTemporalLayers` when it is known (not 0), else
/// `sps_max_sub_layers_minus1` of an SPS in the record's arrays or in Annex
/// B extradata.
fn hevc_top_sub_layer(extradata: &[u8]) -> Option<u8> {
    let sps_top = |nal: &[u8]| (nal.len() > 2 && (nal[0] >> 1) & 0x3F == 33).then(|| (nal[2] >> 1) & 7);
    match hevc_framing(extradata) {
        Framing::AnnexB => nals(extradata, Framing::AnnexB).into_iter().find_map(sps_top),
        Framing::Length(_) => {
            let layers = (extradata[21] >> 3) & 7;
            if layers > 0 {
                return Some(layers - 1);
            }
            // configurationVersion .. lengthSizeMinusOne, then numOfArrays
            // arrays of (type byte, u16 count, count u16-length NAL units).
            let mut at = 23;
            for _ in 0..*extradata.get(22)? {
                let count = u16::from_be_bytes([*extradata.get(at + 1)?, *extradata.get(at + 2)?]);
                at += 3;
                for _ in 0..count {
                    let len = usize::from(u16::from_be_bytes([*extradata.get(at)?, *extradata.get(at + 1)?]));
                    let nal = extradata.get(at + 2..at + 2 + len)?;
                    if let Some(top) = sps_top(nal) {
                        return Some(top);
                    }
                    at += 2 + len;
                }
            }
            None
        }
    }
}

/// AV1: the temporal unit has a frame header, and every frame header in it
/// is a non-key, non-switch frame with `refresh_frame_flags` 0 that is not
/// a `show_existing_frame`. Such a frame writes no reference slot, and AV1
/// keeps every state a later frame loads (CDFs, segmentation, loop filter
/// deltas, film grain, global motion) in the slots (H.264's and HEVC's
/// rule, as Deckard FFmpeg's libdav1d skip filter applies it). VP9 is not
/// skipped: a frame there can save probability contexts without refreshing a
/// reference. The sequence header comes from the packet or the av1C record.
fn av1_non_reference(params: &CodecParameters, data: &[u8]) -> bool {
    let mut seq: Option<SequenceHeader> = None;
    let mut frames = false;
    for unit in obu_units(data) {
        match unit.kind {
            1 => seq = parse_sequence_header(unit.payload).ok(),
            // OBU_FRAME_HEADER, OBU_FRAME
            3 | 6 => {
                if seq.is_none() {
                    seq = av1_record(&params.extradata)
                        .and_then(|record| obu_units(&record[4..]).find(|u| u.kind == 1))
                        .and_then(|u| parse_sequence_header(u.payload).ok());
                }
                let Some(seq) = seq.as_ref() else { return false };
                // obu_extension_header: temporal_id f(3), spatial_id f(2)
                let (temporal, spatial) = match unit.bytes {
                    [header, ext, ..] if header & 4 != 0 => (ext >> 5, (ext >> 3) & 3),
                    _ => (0, 0),
                };
                if av1_refresh_frame_flags(unit.payload, seq, temporal, spatial) != Some(0) {
                    return false;
                }
                frames = true;
            }
            _ => {}
        }
    }
    frames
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
    if let Some(model) = model {
        if b.read(1)? == 1 {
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

    /// A sub-layer non-reference slice is skipped only in the top temporal
    /// sub-layer: a picture of a higher sub-layer may predict from it.
    #[test]
    fn hevc_non_reference_pictures_are_top_sub_layer_n_slices() {
        let trail_n = |tid: u8| vec![0, tid + 1, 0xD0]; // TRAIL_N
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
        // An SPS (sps_max_sub_layers_minus1 0) in the packet or the extradata tells it.
        let sps: &[u8] = &[33 << 1, 1, 0x01];
        assert!(non_reference(&params("hevc", &[]), &annex_b(&[sps, &trail_n(0)])));
        assert!(non_reference(&params("hevc", &annex_b(&[sps])), &annex_b(&[&trail_n(0)])));
        // An SPS in a keyframe tells it for the packets after it.
        let mut stream = NonReference::default();
        let ts = params("hevc", &[]);
        assert!(!stream.check(&ts, &annex_b(&[sps, &[19 << 1, 1, 0xAF]])));
        assert!(stream.check(&ts, &annex_b(&[&trail_n(0)])));
        // In the hvcC arrays: one array of one SPS.
        let mut arrays = hvcc(0);
        arrays[22] = 1;
        arrays.extend_from_slice(&[0x80 | 33, 0, 1, 0, 3]);
        arrays.extend_from_slice(sps);
        assert!(non_reference(&params("hevc", &arrays), &length_prefixed(&[&trail_n(0)])));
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
                if self.bits % 8 == 0 {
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

    /// A 320x240 profile-0 sequence header: 7 order-hint bits, screen
    /// content tools and integer MV chosen per frame, no frame ids, no
    /// decoder model.
    fn av1_sequence_header() -> Vec<u8> {
        let mut w = BitWriter::default();
        w.put(3, 0).put(1, 0).put(1, 0).put(1, 0).put(1, 0); // profile, still, reduced, timing, display delay
        w.put(5, 0).put(12, 0).put(5, 0); // one operating point, idc 0, level 0
        w.put(4, 8).put(4, 8).put(9, 319).put(9, 239); // frame size bits and maxima
        w.put(1, 0); // frame_id_numbers_present_flag
        w.put(7, 0); // 128x128 SB, filter intra, intra edge, interintra, masked, warped, dual filter
        w.put(1, 1).put(1, 0).put(1, 0); // enable_order_hint, jnt_comp, ref_frame_mvs
        w.put(1, 1).put(1, 1).put(3, 6); // choose screen content tools, choose integer mv, order hint bits 7
        w.put(3, 0); // superres, cdef, restoration
        w.put(1, 0).put(1, 0).put(1, 0).put(1, 0).put(2, 0).put(1, 0); // color config
        w.put(1, 0).put(1, 1); // film grain, trailing bit
        let seq = parse_sequence_header(&w.bytes).unwrap();
        assert_eq!((seq.order_hint_bits, seq.seq_force_screen_content_tools, seq.seq_force_integer_mv), (7, 2, 2));
        obu(1, &w.bytes)
    }

    /// An OBU_FRAME whose header has `frame_type`, shows itself, picks
    /// screen content tools (so `force_integer_mv` is read),
    /// `primary_ref_frame` 7 and `refresh_frame_flags` `refresh`, then
    /// set bits: a misread by one bit either way reads a set bit.
    fn av1_frame(frame_type: u32, refresh: u32) -> Vec<u8> {
        let mut w = BitWriter::default();
        w.put(1, 0).put(2, frame_type).put(1, 1); // show_existing_frame, frame_type, show_frame
        w.put(1, 0).put(1, 0).put(1, 1).put(1, 0); // error resilient, cdf update, screen content, integer mv
        w.put(1, 0).put(7, 5).put(3, 7).put(8, refresh); // size override, order hint, primary ref, refresh
        w.put(16, 0xFFFF);
        obu(6, &w.bytes)
    }

    #[test]
    fn av1_non_reference_frames_refresh_no_slot() {
        let record: Vec<u8> = [0x81, 0x00, 0x0C, 0x00].into_iter().chain(av1_sequence_header()).collect();
        let p = params("av1", &record);
        let td = obu(2, &[]);
        let unit = |frames: &[Vec<u8>]| -> Vec<u8> { td.iter().chain(frames.iter().flatten()).copied().collect() };
        assert!(non_reference(&p, &unit(&[av1_frame(1, 0)])));
        assert!(!non_reference(&p, &unit(&[av1_frame(1, 0x01)])));
        assert!(!non_reference(&p, &unit(&[av1_frame(1, 0x80)])));
        // INTRA_ONLY: no primary_ref_frame, so the refresh field moves up.
        assert!(!non_reference(&p, &unit(&[av1_frame(2, 0)])));
        assert!(!non_reference(&p, &unit(&[av1_frame(0, 0)]))); // key frame
        assert!(!non_reference(&p, &unit(&[obu(3, &[0x80])]))); // show_existing_frame
        assert!(!non_reference(&p, &unit(&[av1_frame(1, 0), av1_frame(1, 0x04)])));
        assert!(!non_reference(&p, &td)); // no frame at all
        // The sequence header from the packet when the extradata has none.
        let bare = params("av1", &[]);
        assert!(!non_reference(&bare, &unit(&[av1_frame(1, 0)])));
        assert!(non_reference(&bare, &unit(&[av1_sequence_header(), av1_frame(1, 0)])));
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
            let _ = std::fs::remove_file(&path);
        }
    }
}
