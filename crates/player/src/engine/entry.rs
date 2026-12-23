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

use std::collections::HashMap;

use oxideav_av1::sequence_header::{SELECT_INTEGER_MV, SELECT_SCREEN_CONTENT_TOOLS};
use oxideav_av1::{parse_sequence_header, SequenceHeader};
use oxideav_core::CodecParameters;
use oxideav_h265::bitreader::BitReader;
use oxideav_h265::nal::NalHeader;
use oxideav_h265::poc::{NalKind, PocState};
use oxideav_h265::pps::PicParameterSet;
use oxideav_h265::slice::{SliceSegmentHeader, SliceType};
use oxideav_h265::sps::{MaterializedShortTermRefPicSet, SeqParameterSet};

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

/// The NAL units of HEVC extradata: an hvcC record's arrays (up to where
/// the record ends early), or Annex B NAL units.
fn hevc_parameter_sets(extradata: &[u8]) -> Vec<&[u8]> {
    if hevc_framing(extradata) == Framing::AnnexB {
        return nals(extradata, Framing::AnnexB);
    }
    let mut out = Vec::new();
    // configurationVersion .. lengthSizeMinusOne, then numOfArrays arrays
    // of (type byte, u16 count, count u16-length NAL units).
    let mut walk = || -> Option<()> {
        let mut at = 23;
        for _ in 0..*extradata.get(22)? {
            let count = u16::from_be_bytes([*extradata.get(at + 1)?, *extradata.get(at + 2)?]);
            at += 3;
            for _ in 0..count {
                let len = usize::from(u16::from_be_bytes([*extradata.get(at)?, *extradata.get(at + 1)?]));
                out.push(extradata.get(at + 2..at + 2 + len)?);
                at += 2 + len;
            }
        }
        Some(())
    };
    walk();
    out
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
                let Some(seq) = seq.as_ref() else { return false };
                let (temporal, spatial) = obu_layer(unit.bytes);
                let header = av1_frame_header(unit.payload, seq, temporal, spatial);
                if !matches!(header, Some(Av1Frame::Coded { frame_type: 1 | 2, refresh: 0, .. })) {
                    return false;
                }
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

/// `temporal_id` and `spatial_id` of an OBU's extension header, 0 without
/// one.
fn obu_layer(obu: &[u8]) -> (u8, u8) {
    // obu_extension_header: temporal_id f(3), spatial_id f(2)
    match obu {
        [header, ext, ..] if header & 4 != 0 => (ext >> 5, (ext >> 3) & 3),
        _ => (0, 0),
    }
}

/// What an AV1 frame header does with the eight reference slots.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Av1Frame {
    /// `show_existing_frame` of the frame in `slot`.
    Existing { slot: usize },
    /// A coded frame: KEY_FRAME 0, INTER_FRAME 1, INTRA_ONLY_FRAME 2,
    /// SWITCH_FRAME 3. It writes the slots set in `refresh` (bit i, slot
    /// i) and predicts from `refs`.
    Coded { frame_type: u32, refresh: u8, refs: Av1Refs },
}

/// The slots a coded AV1 frame predicts from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Av1Refs {
    /// An intra frame: none.
    Intra,
    /// `ref_frame_idx[7]`. `primary_ref_frame` (the CDFs, segmentation,
    /// loop filter deltas a frame loads) and `film_grain_params_ref_idx`
    /// name one of them.
    Slots([u8; 7]),
    /// `frame_refs_short_signaling`: `set_frame_refs()` picks them from
    /// the slots' order hints, so any slot.
    Any,
}

/// An AV1 `uncompressed_header()` (AV1 5.9.2) read up to `ref_frame_idx`.
/// None for a header that ends early or uses frame ids longer than 16 bits.
fn av1_frame_header(header: &[u8], seq: &SequenceHeader, temporal: u8, spatial: u8) -> Option<Av1Frame> {
    if seq.reduced_still_picture_header {
        return Some(Av1Frame::Coded { frame_type: 0, refresh: 0xFF, refs: Av1Refs::Intra });
    }
    let id_len = u32::from(seq.additional_frame_id_length_minus_1) + u32::from(seq.delta_frame_id_length_minus_2) + 3;
    if seq.frame_id_numbers_present_flag && id_len > 16 {
        return None;
    }
    let mut b = Bits { data: header, at: 0 };
    if b.read(1)? == 1 {
        return Some(Av1Frame::Existing { slot: b.read(3)? as usize });
    }
    let frame_type = b.read(2)?;
    let intra = frame_type == 0 || frame_type == 2;
    let show_frame = b.read(1)? == 1;
    let model = seq.decoder_model_info.as_ref().filter(|_| seq.decoder_model_info_present_flag);
    let equal_interval = seq.timing_info.as_ref().is_some_and(|t| t.equal_picture_interval);
    if let Some(model) = model.filter(|_| show_frame && !equal_interval) {
        b.read(u32::from(model.frame_presentation_time_length_minus_1) + 1)?;
    }
    if !show_frame {
        b.read(1)?; // showable_frame
    }
    // A switch frame and a shown key frame refresh every slot and are
    // error resilient without saying so.
    let every_slot = frame_type == 3 || (frame_type == 0 && show_frame);
    let error_resilient = every_slot || b.read(1)? == 1;
    b.read(1)?; // disable_cdf_update
    let screen_content_tools = match seq.seq_force_screen_content_tools {
        SELECT_SCREEN_CONTENT_TOOLS => b.read(1)?,
        forced => u32::from(forced),
    };
    if screen_content_tools != 0 && seq.seq_force_integer_mv == SELECT_INTEGER_MV {
        b.read(1)?; // force_integer_mv
    }
    if seq.frame_id_numbers_present_flag {
        b.read(id_len)?; // current_frame_id
    }
    if frame_type != 3 {
        b.read(1)?; // frame_size_override_flag
    }
    b.read(u32::from(seq.order_hint_bits))?;
    if !intra && !error_resilient {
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
    let refresh = if every_slot { 0xFF } else { b.read(8)? as u8 };
    if intra {
        return Some(Av1Frame::Coded { frame_type, refresh, refs: Av1Refs::Intra });
    }
    if error_resilient && seq.enable_order_hint {
        for _ in 0..8 {
            b.read(u32::from(seq.order_hint_bits))?; // ref_order_hint
        }
    }
    if seq.enable_order_hint && b.read(1)? == 1 {
        return Some(Av1Frame::Coded { frame_type, refresh, refs: Av1Refs::Any });
    }
    let mut refs = [0u8; 7];
    for slot in &mut refs {
        *slot = b.read(3)? as u8;
        if seq.frame_id_numbers_present_flag {
            b.read(u32::from(seq.delta_frame_id_length_minus_2) + 2)?; // delta_frame_id_minus_1
        }
    }
    Some(Av1Frame::Coded { frame_type, refresh, refs: Av1Refs::Slots(refs) })
}

/// How many packets past the first one a seek shows [`Closure`] reads at
/// most to learn which earlier pictures the later ones still predict from
/// (an AV1 or HEVC hierarchical mini-GOP is at most 32 pictures).
pub(super) const CLOSURE_PAST_SHOWN: usize = 48;

/// Which of the packets from a seek's start, in decoding order, the
/// pictures it shows need decoded: the ones shown (from the target on),
/// and, transitively, every picture one of those predicts from. The rest,
/// pictures before the target nothing shown predicts from, are not decoded
/// at all, so a seek decodes the target's prediction chain rather than its
/// whole GOP (FFmpeg decodes every picture from the keyframe; Deckard
/// FFmpeg's AV1 seek skips the frames that refresh no slot).
/// - AV1: a frame predicts from the frames in the reference slots its
///   `ref_frame_idx` names (`primary_ref_frame` and the film grain it
///   loads are among them); `show_existing_frame` shows a slot's frame.
/// - HEVC: a picture predicts from the pictures its reference picture set
///   marks used by the current picture; the pictures a later one may
///   predict from are those its set keeps. A skipped picture must not
///   change the picture order count a decoded one derives either
///   ([`HevcDpb::recount`]).
///
/// H.264's `frame_num` gaps and sliding-window marking make skipping a
/// reference picture unsafe; it keeps [`NonReference`]'s rule.
///
/// Packets after the last one given are taken to predict from any picture
/// a later one may reference ([`Closure::needed`]), so stopping early is
/// safe; [`Closure::settled`] tells when reading on changes nothing.
/// Anything the models do not follow (an entry that is not a random-access
/// point, long-term references, scalable layers, Dolby Vision's enhancement
/// layer, a header that does not parse) gives up the whole closure
/// ([`Closure::push`]).
pub(super) struct Closure {
    model: Model,
    /// Per packet, in decoding order: the earlier packets it predicts from.
    deps: Vec<Vec<usize>>,
    /// Per packet: decoded whatever else does (shown, or carries headers).
    roots: Vec<bool>,
    /// The first packet shown.
    first_shown: Option<usize>,
}

enum Model {
    Av1(Av1Slots),
    Hevc(HevcDpb),
}

/// What a model learnt from one packet.
#[derive(Default)]
struct Step {
    deps: Vec<usize>,
    /// It must be decoded: it carries stream headers, an end of sequence or
    /// no picture.
    root: bool,
}

impl Closure {
    /// A closure for the stream of `params`; None for a codec without a
    /// model.
    pub(super) fn new(params: &CodecParameters) -> Option<Closure> {
        let model = match params.codec_id.as_str() {
            "av1" => Model::Av1(Av1Slots::new(params)),
            "hevc" | "h265" => Model::Hevc(HevcDpb::new(params)),
            _ => return None,
        };
        Some(Closure { model, deps: Vec::new(), roots: Vec::new(), first_shown: None })
    }

    /// Takes the next packet in decoding order, the first one a
    /// random-access packet; `shown` when its picture is shown (at or after
    /// the target, or without a pts). False when the models cannot follow
    /// the stream: every packet must be decoded.
    pub(super) fn push(&mut self, data: &[u8], shown: bool) -> bool {
        let node = self.deps.len();
        let step = match &mut self.model {
            Model::Av1(slots) => slots.push(data, node),
            Model::Hevc(dpb) => dpb.push(data, node),
        };
        let Some(step) = step else { return false };
        self.deps.push(step.deps);
        self.roots.push(shown || step.root);
        if shown && self.first_shown.is_none() {
            self.first_shown = Some(node);
        }
        true
    }

    /// Whether reading on cannot add a packet given so far to
    /// [`Closure::needed`]: one is shown, and every picture a later packet
    /// may predict from is needed already, or [`CLOSURE_PAST_SHOWN`]
    /// packets came after the first shown.
    pub(super) fn settled(&self) -> bool {
        let Some(first) = self.first_shown else { return false };
        if self.deps.len() - first > CLOSURE_PAST_SHOWN {
            return true;
        }
        let need = self.reach(&[]);
        self.live().iter().all(|&i| need[i])
    }

    /// Per packet given, whether it must be decoded.
    pub(super) fn needed(&self) -> Vec<bool> {
        let mut extra = self.live();
        loop {
            let need = self.reach(&extra);
            let missing = match &self.model {
                Model::Av1(_) => None,
                Model::Hevc(dpb) => dpb.recount(&need),
            };
            match missing {
                None => return need,
                Some(i) if !need[i] => extra.push(i),
                Some(_) => return vec![true; need.len()],
            }
        }
    }

    /// The packets whose pictures a later packet may predict from.
    fn live(&self) -> Vec<usize> {
        match &self.model {
            Model::Av1(slots) => slots.live(),
            Model::Hevc(dpb) => dpb.dpb.iter().map(|&(_, node)| node).collect(),
        }
    }

    /// The roots, `extra` and every packet they predict from.
    fn reach(&self, extra: &[usize]) -> Vec<bool> {
        let mut need = self.roots.clone();
        for &i in extra {
            need[i] = true;
        }
        // Packets predict only from earlier ones.
        for i in (0..need.len()).rev() {
            if need[i] {
                for &dep in &self.deps[i] {
                    need[dep] = true;
                }
            }
        }
        need
    }
}

/// The AV1 reference slots: which packet wrote each, and whether that
/// frame is a key frame (a `show_existing_frame` of one refreshes every
/// slot).
struct Av1Slots {
    seq: Option<SequenceHeader>,
    slots: [Option<(usize, bool)>; 8],
}

impl Av1Slots {
    fn new(params: &CodecParameters) -> Av1Slots {
        let seq = av1_record(&params.extradata)
            .and_then(|record| obu_units(&record[4..]).find(|u| u.kind == 1))
            .and_then(|u| parse_sequence_header(u.payload).ok());
        Av1Slots { seq, slots: [None; 8] }
    }

    fn push(&mut self, data: &[u8], node: usize) -> Option<Step> {
        let mut step = Step::default();
        let mut frames = false;
        for unit in obu_units(data) {
            match unit.kind {
                1 => {
                    self.seq = Some(parse_sequence_header(unit.payload).ok()?);
                    step.root = true;
                }
                // OBU_FRAME_HEADER, OBU_FRAME
                3 | 6 => {
                    let (temporal, spatial) = obu_layer(unit.bytes);
                    if spatial != 0 {
                        return None;
                    }
                    frames = true;
                    let header = av1_frame_header(unit.payload, self.seq.as_ref()?, temporal, spatial)?;
                    let mut read = |slot: usize| -> Option<bool> {
                        let (owner, key) = self.slots[slot]?;
                        if owner != node && !step.deps.contains(&owner) {
                            step.deps.push(owner);
                        }
                        Some(key)
                    };
                    match header {
                        Av1Frame::Existing { slot } => {
                            if read(slot)? {
                                self.slots = [Some((node, true)); 8];
                            }
                        }
                        Av1Frame::Coded { frame_type, refresh, refs } => {
                            match refs {
                                Av1Refs::Intra => {}
                                Av1Refs::Slots(slots) => {
                                    for slot in slots {
                                        read(usize::from(slot))?;
                                    }
                                }
                                Av1Refs::Any => {
                                    for slot in 0..8 {
                                        read(slot)?;
                                    }
                                }
                            }
                            for (i, slot) in self.slots.iter_mut().enumerate() {
                                if (refresh >> i) & 1 == 1 {
                                    *slot = Some((node, frame_type == 0));
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        step.root |= !frames;
        Some(step)
    }

    fn live(&self) -> Vec<usize> {
        let mut live: Vec<usize> = self.slots.iter().flatten().map(|&(node, _)| node).collect();
        live.sort_unstable();
        live.dedup();
        live
    }
}

/// The HEVC pictures a decoder holds for reference, by picture order count
/// (H.265 8.3.1, 8.3.2), with the parameter sets that parse their slice
/// headers.
struct HevcDpb {
    framing: Framing,
    sps: HashMap<u8, (SeqParameterSet, Vec<MaterializedShortTermRefPicSet>)>,
    pps: HashMap<u8, PicParameterSet>,
    poc: PocState,
    /// The next picture starts a coded video sequence: the first one, or
    /// one after an end of sequence (its NoRaslOutputFlag).
    restart: bool,
    /// The RASL pictures of the latest IRAP picture are not decoded.
    rasl_dropped: bool,
    /// The pictures a later one may predict from: POC and packet.
    dpb: Vec<(i32, usize)>,
    /// Per packet: how its picture's order count is derived, for a picture
    /// the decoder decodes.
    counts: Vec<Option<PocStep>>,
}

#[derive(Clone, Copy)]
struct PocStep {
    kind: NalKind,
    temporal: u8,
    lsb: u32,
    max_lsb: u32,
    restart: bool,
    poc: i32,
}

impl PocStep {
    /// A `prevTid0Pic` for the pictures after it (H.265 8.3.1).
    fn anchors(&self) -> bool {
        self.temporal == 0 && !(self.kind.is_rasl() || self.kind.is_radl() || self.kind.is_slnr())
    }
}

impl HevcDpb {
    fn new(params: &CodecParameters) -> HevcDpb {
        let mut dpb = HevcDpb {
            framing: hevc_framing(&params.extradata),
            sps: HashMap::new(),
            pps: HashMap::new(),
            poc: PocState::new(),
            restart: true,
            rasl_dropped: false,
            dpb: Vec::new(),
            counts: Vec::new(),
        };
        for nal in hevc_parameter_sets(&params.extradata) {
            // A parameter set that does not parse here may be replaced in band.
            let _ = dpb.parameter_set(nal);
        }
        dpb
    }

    /// Keeps an SPS or PPS NAL unit; None when it does not parse.
    fn parameter_set(&mut self, nal: &[u8]) -> Option<()> {
        match nal.first().map(|b| (b >> 1) & 0x3F) {
            Some(33) => {
                let sps = SeqParameterSet::parse(&rbsp(nal.get(2..)?)).ok()?;
                let sets = sps.materialize_short_term_ref_pic_sets().ok()?;
                self.sps.insert(sps.sps_id, (sps, sets));
            }
            Some(34) => {
                let pps = PicParameterSet::parse(&rbsp(nal.get(2..)?)).ok()?;
                self.pps.insert(pps.pps_id, pps);
            }
            _ => {}
        }
        Some(())
    }

    fn push(&mut self, data: &[u8], node: usize) -> Option<Step> {
        let mut step = Step::default();
        let mut picture = None;
        let (mut end_of_sequence, mut slices) = (false, 0);
        for nal in nals(data, self.framing) {
            if nal.len() < 2 {
                continue;
            }
            let header = NalHeader::parse(nal).ok()?;
            if header.nuh_layer_id != 0 {
                return None;
            }
            match header.nal_unit_type {
                // VPS, SPS, PPS
                32..=34 => {
                    self.parameter_set(nal)?;
                    step.root = true;
                }
                36 => end_of_sequence = true,
                // Reserved VCL types.
                22..=31 => return None,
                // Dolby Vision profile 7's enhancement layer: the base
                // rule ([`NonReference`]) keeps every packet carrying it.
                63 => return None,
                kind @ 0..=21 => {
                    // The slice header is well within the payload's start.
                    let payload = &nal[2..nal.len().min(4096 + 2)];
                    let rbsp = rbsp(payload);
                    slices += 1;
                    if rbsp.first()? & 0x80 == 0 {
                        continue; // a later slice segment of the picture
                    }
                    if picture.is_some() {
                        return None;
                    }
                    let mut bits = BitReader::new(&rbsp);
                    bits.u1().ok()?;
                    if (16..=23).contains(&kind) {
                        bits.u1().ok()?; // no_output_of_prior_pics_flag
                    }
                    let pps = self.pps.get(&u8::try_from(bits.ue().ok()?).ok()?)?;
                    let (sps, _) = self.sps.get(&pps.sps_id)?;
                    let slice = SliceSegmentHeader::parse(&rbsp, kind, sps, pps).ok()?;
                    let plain_lists = !pps.lists_modification_present_flag && !pps.extension_flags.as_ref().is_some_and(|e| e.pps_scc_extension_flag);
                    picture = Some((NalKind::new(kind), header.temporal_id, slice, pps.sps_id, plain_lists));
                }
                _ => {}
            }
        }
        let Some((kind, temporal, slice, sps_id, plain_lists)) = picture else {
            self.counts.push(None);
            self.restart |= end_of_sequence;
            step.root = true;
            return Some(step);
        };
        // The decoder restarts at the next IRAP picture only if it sees the
        // end of sequence.
        step.root |= end_of_sequence;
        let restart = kind.is_irap() && (kind.is_idr() || kind.is_bla() || self.restart);
        if kind.is_irap() {
            self.rasl_dropped = restart;
        }
        self.restart = end_of_sequence;
        // Never decoded: it predicts from pictures before the IRAP picture.
        if kind.is_rasl() && self.rasl_dropped {
            self.counts.push(None);
            return Some(step);
        }
        if !slice.long_term_ref_pics.is_empty() {
            return None;
        }
        let (sps, sets) = self.sps.get(&sps_id)?;
        let lsb = slice.slice_pic_order_cnt_lsb.unwrap_or(0);
        let max_lsb = sps.max_pic_order_cnt_lsb();
        let derived = self.poc.derive(kind, restart, lsb, max_lsb);
        let count = PocStep { kind, temporal, lsb, max_lsb, restart, poc: derived.val };
        if count.anchors() {
            self.poc.update_prev_tid0(derived);
        }
        self.counts.push(Some(count));
        if restart {
            self.dpb.clear();
        }
        let inline;
        let rps = if kind.is_idr() {
            None
        } else if slice.short_term_ref_pic_set_sps_flag == Some(true) {
            Some(sets.get(slice.short_term_ref_pic_set_idx.unwrap_or(0) as usize)?)
        } else {
            let set = slice.inline_short_term_ref_pic_set.as_ref()?;
            let source = if set.inter_ref_pic_set_prediction_flag {
                let at = sets.len().checked_sub(set.delta_idx_minus1 as usize + 1)?;
                Some(sets.get(at)?)
            } else {
                None
            };
            inline = set.materialize(source).ok()?;
            Some(&inline)
        };
        let mut kept = Vec::new();
        // RefPicSetStCurrBefore, then RefPicSetStCurrAfter.
        let mut curr = [Vec::new(), Vec::new()];
        if let Some(rps) = rps {
            let negative = rps.delta_poc_s0.iter().zip(&rps.used_by_curr_pic_s0).map(|e| (e, 0));
            let positive = rps.delta_poc_s1.iter().zip(&rps.used_by_curr_pic_s1).map(|e| (e, 1));
            for ((&delta, &used), set) in negative.chain(positive) {
                let poc = count.poc.wrapping_add(delta);
                match self.dpb.iter().find(|&&(p, _)| p == poc) {
                    Some(&entry) => {
                        kept.push(entry);
                        if used {
                            curr[set].push(entry.1);
                        }
                    }
                    // A reference from before the entry.
                    None if used => return None,
                    None => {}
                }
            }
        }
        let [before, after] = curr;
        // RefPicList0 is the first num_ref_idx_l0_active of StCurrBefore,
        // StCurrAfter repeated, RefPicList1 of StCurrAfter, StCurrBefore
        // (H.265 8.3.4): an encoder (x265) marks every picture it keeps
        // used, and the lists name the ones it predicts from. With one
        // slice per picture and no list modification the slice header
        // says which; otherwise each used picture counts.
        fn list<'a>(first: &'a [usize], second: &'a [usize], active_minus1: u8) -> impl Iterator<Item = &'a usize> {
            first.iter().chain(second).take(usize::from(active_minus1) + 1)
        }
        let (l0, l1) = (slice.num_ref_idx_l0_active_minus1, slice.num_ref_idx_l1_active_minus1);
        step.deps = match (slice.slice_type, l0, l1) {
            _ if slices != 1 => before.into_iter().chain(after).collect(),
            (Some(SliceType::I), ..) => Vec::new(),
            (Some(SliceType::P), Some(l0), _) if plain_lists => list(&before, &after, l0).copied().collect(),
            (Some(SliceType::B), Some(l0), Some(l1)) if plain_lists => {
                list(&before, &after, l0).chain(list(&after, &before, l1)).copied().collect()
            }
            _ => before.into_iter().chain(after).collect(),
        };
        kept.push((count.poc, node));
        self.dpb = kept;
        Some(step)
    }

    /// A decoded picture (`need`) whose order count comes out different
    /// when the pictures not needed are not decoded: its `prevTid0Pic`
    /// (H.265 8.3.1) was skipped and the count's MSB wraps otherwise. The
    /// skipped `prevTid0Pic` before the first such picture, which must be
    /// decoded; the picture itself when there is none.
    fn recount(&self, need: &[bool]) -> Option<usize> {
        let mut poc = PocState::new();
        for (i, count) in self.counts.iter().enumerate() {
            let Some(count) = count.filter(|_| need[i]) else { continue };
            let derived = poc.derive(count.kind, count.restart, count.lsb, count.max_lsb);
            if derived.val != count.poc {
                let skipped = (0..i).rev().find(|&j| !need[j] && self.counts[j].is_some_and(|c| c.anchors()));
                return Some(skipped.unwrap_or(i));
            }
            if count.anchors() {
                poc.update_prev_tid0(derived);
            }
        }
        None
    }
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

    /// The video stream of the file at `path` and its packets in decoding
    /// order.
    fn video_packets(path: &std::path::Path) -> (oxideav_core::StreamInfo, Vec<oxideav_core::Packet>) {
        use oxideav_core::{Error, MediaType};
        let ctx = codecs::context();
        let format = refcheck::probe_container(&ctx, path).unwrap();
        let file = Box::new(std::fs::File::open(path).unwrap());
        let mut demux = ctx.containers.open_demuxer(&format, file, &ctx.codecs).unwrap();
        let stream = demux.streams().iter().find(|s| s.params.media_type == MediaType::Video).unwrap().clone();
        let mut packets = Vec::new();
        loop {
            match demux.next_packet() {
                Ok(packet) if packet.stream_index == stream.index => packets.push(packet),
                Ok(_) => {}
                Err(Error::Eof) => break,
                Err(e) => panic!("{}: demux: {e}", path.display()),
            }
        }
        (stream, packets)
    }

    /// Which packets a seek showing from `show_from` (pts) decodes, as the
    /// engine picks them: [`Closure`] over the packets it reads before it
    /// settles, [`NonReference`] for every packet before the target. The
    /// `Closure` cost is in what the caller times.
    fn seek_decodes(stream: &oxideav_core::StreamInfo, packets: &[oxideav_core::Packet], show_from: i64, closure: bool) -> Vec<bool> {
        let shown = |p: &oxideav_core::Packet| p.pts.is_none_or(|pts| pts >= show_from);
        let mut needed = Vec::new();
        if closure {
            let mut plan = Closure::new(&stream.params).unwrap();
            for packet in packets {
                if plan.settled() {
                    break;
                }
                // The encodes here use nothing the models give up on.
                assert!(plan.push(&packet.data, shown(packet)), "the closure gave up");
            }
            needed = plan.needed();
        }
        let mut non_ref = NonReference::default();
        packets
            .iter()
            .enumerate()
            .map(|(i, p)| shown(p) || (needed.get(i) != Some(&false) && !non_ref.check(&stream.params, &p.data)))
            .collect()
    }

    /// Decodes the packets `decode` picks; the pictures out, pts and MD5.
    fn decode_md5(stream: &oxideav_core::StreamInfo, packets: &[oxideav_core::Packet], decode: &[bool]) -> Vec<(Option<i64>, String)> {
        use oxideav_core::{Error, Frame};
        let ctx = codecs::context();
        let mut decoder = ctx.codecs.first_decoder(&stream.params).unwrap();
        let mut pictures = Vec::new();
        let drain = |decoder: &mut dyn oxideav_core::Decoder, pictures: &mut Vec<(Option<i64>, String)>| loop {
            match decoder.receive_frame() {
                Ok(Frame::Video(f)) => pictures.push((f.pts, refcheck::md5_hex(&refcheck::pack(&f, &[(320, 240), (160, 120), (160, 120)])))),
                Ok(_) => {}
                Err(Error::NeedMore | Error::Eof) => break,
                Err(e) => panic!("receive: {e}"),
            }
        };
        for (packet, _) in packets.iter().zip(decode).filter(|&(_, &d)| d) {
            decoder.send_packet(packet).unwrap();
            drain(decoder.as_mut(), &mut pictures);
        }
        decoder.flush().unwrap();
        drain(decoder.as_mut(), &mut pictures);
        pictures
    }

    /// Real encodes: a seek to pictures across them, decoding from the
    /// random-access packet before its target only the packets [`Closure`]
    /// keeps (and none [`NonReference`] skips), shows every picture from its
    /// target on bit-exact, and decodes fewer packets than the
    /// non-reference rule alone where the GOP is hierarchical (SVT-AV1).
    /// libaom's frames name several reference slots each; the open-GOP
    /// encode starts most seeks at a CRA picture whose RASL pictures are
    /// not decoded.
    #[test]
    fn seeking_decodes_only_what_the_target_needs_bit_exact() {
        let x265: &[&str] = &["-c:v", "libx265", "-preset", "medium", "-x265-params",
            "log-level=error:keyint=300:min-keyint=300:scenecut=0:bframes=4:b-pyramid=1"];
        // One reference picture per P picture: the B pyramid of a mini-GOP
        // before the target's is predicted from by nothing shown.
        let x265_ref1: &[&str] = &["-c:v", "libx265", "-preset", "medium", "-x265-params",
            "log-level=error:keyint=300:min-keyint=300:scenecut=0:bframes=4:b-pyramid=1:ref=1"];
        let x265_open: &[&str] = &["-c:v", "libx265", "-preset", "medium", "-x265-params",
            "log-level=error:keyint=50:min-keyint=50:scenecut=0:open-gop=1:bframes=4:b-pyramid=1:ref=1"];
        let encodes: [(&str, &[&str]); 6] = [
            ("hevc.mkv", x265),
            ("hevc.ts", x265),
            ("hevc_ref1.mkv", x265_ref1),
            ("hevc_open.mkv", x265_open),
            ("av1.mkv", &["-c:v", "libsvtav1", "-preset", "10", "-g", "300", "-svtav1-params", "hierarchical-levels=3"]),
            ("av1_aom.mkv", &["-c:v", "libaom-av1", "-cpu-used", "8", "-g", "300", "-lag-in-frames", "25", "-b:v", "300k"]),
        ];
        for (name, codec) in encodes {
            let path = std::env::temp_dir().join(format!("peartube_seek_closure_{}_{name}", std::process::id()));
            let status = std::process::Command::new(refcheck::system_ffmpeg())
                .args(["-nostdin", "-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=size=320x240:rate=25:duration=12",
                    "-pix_fmt", "yuv420p"])
                .args(codec)
                .arg(&path)
                .status()
                .unwrap();
            assert!(status.success(), "encode {name}");
            let (stream, packets) = video_packets(&path);
            std::fs::remove_file(&path).expect("remove temp fixture");
            let all = decode_md5(&stream, &packets, &vec![true; packets.len()]);
            assert_eq!(all.len(), 300, "{name}: complete decode");
            let mut order: Vec<i64> = all.iter().map(|(pts, _)| pts.unwrap()).collect();
            order.sort_unstable();
            let reference: std::collections::HashMap<_, _> = all.into_iter().collect();
            for target in [60, 150, 240, 299] {
                let show_from = order[target];
                // Where a seek lands: the latest random-access packet at or
                // before the target.
                let start = (0..packets.len())
                    .rev()
                    .find(|&i| packets[i].flags.keyframe && packets[i].pts.is_some_and(|pts| pts <= show_from))
                    .unwrap();
                let packets = &packets[start..];
                let decode = seek_decodes(&stream, packets, show_from, true);
                let non_ref = seek_decodes(&stream, packets, show_from, false);
                let before = |d: &[bool]| packets.iter().zip(d).filter(|&(p, &d)| d && p.pts < Some(show_from)).count();
                let (kept, kept_non_ref) = (before(&decode), before(&non_ref));
                let mut shown: Vec<_> = decode_md5(&stream, packets, &decode)
                    .into_iter()
                    .filter(|(pts, _)| pts.is_some_and(|pts| pts >= show_from))
                    .collect();
                shown.sort_unstable();
                assert_eq!(shown.len(), 300 - target, "{name} target {target}: pictures shown");
                for (pts, md5) in &shown {
                    assert_eq!(reference.get(pts), Some(md5), "{name} target {target}: picture at pts {pts:?}");
                }
                assert!(kept <= kept_non_ref, "{name} target {target}: {kept} packets before it, non-reference rule {kept_non_ref}");
                if matches!(name, "av1.mkv" | "hevc_ref1.mkv") && target >= 150 {
                    assert!(kept < kept_non_ref, "{name} target {target}: closure {kept} vs non-reference rule {kept_non_ref}");
                }
                eprintln!("{name} target {target}: decoded {kept} packets before it (non-reference rule {kept_non_ref}), {} shown bit-exact", shown.len());
            }
        }
    }

    /// An end of sequence (NAL type 36) at the end of the packet before a
    /// CRA picture: the decoder restarts there and drops the CRA's RASL
    /// pictures. A seek into that RASL range keeps the end of sequence's
    /// packet, so the decoder refuses no packet and shows every picture the
    /// non-reference rule alone shows.
    #[test]
    fn seeking_past_an_end_of_sequence_keeps_its_packet() {
        use oxideav_core::{Error, Frame};
        let path = std::env::temp_dir().join(format!("peartube_seek_eos_{}.ts", std::process::id()));
        let status = std::process::Command::new(refcheck::system_ffmpeg())
            .args(["-nostdin", "-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=size=320x240:rate=25:duration=6",
                "-pix_fmt", "yuv420p", "-c:v", "libx265", "-preset", "medium", "-x265-params",
                "log-level=error:keyint=50:min-keyint=50:scenecut=0:open-gop=1:bframes=4:b-pyramid=1:ref=1"])
            .arg(&path)
            .status()
            .unwrap();
        assert!(status.success(), "encode");
        let (stream, mut packets) = video_packets(&path);
        std::fs::remove_file(&path).expect("remove temp fixture");
        assert_eq!(hevc_framing(&stream.params.extradata), Framing::AnnexB);
        let kind = |p: &oxideav_core::Packet| {
            nals(&p.data, Framing::AnnexB).iter().filter_map(|n| hevc_nal_header(n)).map(|h| h.0).find(|&t| t <= 21)
        };
        let cra = (1..packets.len()).find(|&i| kind(&packets[i]) == Some(21)).expect("a CRA picture");
        let rasl: Vec<i64> =
            packets[cra + 1..].iter().take_while(|p| matches!(kind(p), Some(8 | 9))).filter_map(|p| p.pts).collect();
        let show_from = *rasl.iter().min().expect("RASL pictures");
        let eos = &mut packets[cra - 1];
        let mut data = eos.data.to_vec();
        data.extend_from_slice(&[0, 0, 1, 0x48, 0x01]);
        let mut with_eos = oxideav_core::Packet::new(eos.stream_index, eos.time_base, data);
        (with_eos.pts, with_eos.dts, with_eos.duration, with_eos.flags) = (eos.pts, eos.dts, eos.duration, eos.flags);
        *eos = with_eos;
        // As the engine feeds them: a packet the decoder refuses is dropped.
        let shown = |decode: &[bool]| {
            let ctx = codecs::context();
            let mut decoder = ctx.codecs.first_decoder(&stream.params).unwrap();
            let (mut refused, mut shown) = (0, 0);
            for (packet, _) in packets.iter().zip(decode).filter(|&(_, &d)| d) {
                if decoder.send_packet(packet).is_err() {
                    refused += 1;
                    continue;
                }
                loop {
                    match decoder.receive_frame() {
                        Ok(Frame::Video(f)) => shown += usize::from(f.pts.is_some_and(|pts| pts >= show_from)),
                        Ok(_) => {}
                        Err(Error::NeedMore | Error::Eof) => break,
                        Err(e) => panic!("receive: {e}"),
                    }
                }
            }
            (refused, shown)
        };
        let closure = seek_decodes(&stream, &packets, show_from, true);
        assert!(closure[cra - 1], "the end of sequence's packet is decoded");
        let (refused, pictures) = shown(&closure);
        assert_eq!(refused, 0, "packets refused");
        assert_eq!(pictures, shown(&seek_decodes(&stream, &packets, show_from, false)).1, "pictures shown");
        assert!(pictures > 50, "{pictures} pictures shown");
    }

    /// Dolby Vision profile 7 carries its enhancement layer in NAL units of
    /// type 63 beside the base layer: the closure gives up, and every such
    /// packet stays decoded as the non-reference rule keeps it.
    #[test]
    fn a_dolby_vision_enhancement_layer_gives_up_the_closure() {
        let p = params("hevc", &[]);
        let mut closure = Closure::new(&p).unwrap();
        let enhancement = annex_b(&[&[0x7E, 0x01, 0x26, 0x09, 0xDE, 0xAD]]);
        assert!(!closure.push(&enhancement, false));
        assert!(!non_reference(&p, &enhancement));
    }

    /// A skipped picture whose order count a decoded picture's derives from
    /// (its `prevTid0Pic`) stays decoded: with 4-bit order count LSBs the
    /// picture at LSB 2 counts 18 after the one at 12, and 2 after the one
    /// at 6.
    #[test]
    fn the_picture_an_order_count_derives_from_stays_decoded() {
        let mut dpb = HevcDpb::new(&params("hevc", &[]));
        let count = |kind: u8, lsb: u32, poc: i32| Some(PocStep { kind: NalKind::new(kind), temporal: 0, lsb, max_lsb: 16, restart: kind == 19, poc });
        dpb.counts = vec![count(19, 0, 0), count(1, 6, 6), count(1, 12, 12), count(1, 2, 18)];
        let closure = Closure {
            model: Model::Hevc(dpb),
            deps: vec![Vec::new(), vec![0], vec![1], vec![1]],
            roots: vec![false, false, false, true],
            first_shown: Some(3),
        };
        assert_eq!(closure.needed(), [true, true, true, true]);
    }

    /// The closure reads at most [`CLOSURE_PAST_SHOWN`] packets past the
    /// first one shown, and then decodes every picture a later packet may
    /// still predict from.
    #[test]
    fn the_closure_settles_after_its_read_ahead_cap() {
        let mut slots = Av1Slots { seq: None, slots: [None; 8] };
        // Packet 0 holds a slot nothing given predicts from.
        slots.slots[7] = Some((0, true));
        let mut closure = Closure { model: Model::Av1(slots), deps: vec![Vec::new()], roots: vec![false], first_shown: None };
        for n in 1..=CLOSURE_PAST_SHOWN + 1 {
            assert!(!closure.settled(), "settled after {n} packets");
            closure.deps.push(Vec::new());
            closure.roots.push(true);
            closure.first_shown.get_or_insert(n);
        }
        assert!(closure.settled());
        assert!(closure.needed()[0], "a picture a later packet may predict from");
    }

    /// Frames decoded and decode time per seek into a GOP, from its
    /// keyframe to the target picture out of the decoder: every packet, the
    /// non-reference rule, the closure. Fixtures `av1.mkv`, `hevc.mkv` and
    /// `hevc_ref1.mkv`, those present, in `$SEEK_CLOSURE_FIXTURES`; run
    /// with `--release --ignored`.
    #[test]
    #[ignore]
    fn seek_closure_bench() {
        use oxideav_core::{Error, Frame};
        let dir = std::path::PathBuf::from(std::env::var("SEEK_CLOSURE_FIXTURES").unwrap());
        let gop: usize = std::env::var("SEEK_CLOSURE_GOP").map_or(240, |g| g.parse().unwrap());
        // One mode alone (0 full, 1 non-reference, 2 closure), to measure
        // its peak memory and CPU time from outside.
        let only: Option<usize> = std::env::var("SEEK_CLOSURE_MODE").ok().map(|m| m.parse().unwrap());
        for name in ["av1.mkv", "hevc.mkv", "hevc_ref1.mkv"] {
            if !dir.join(name).exists() {
                continue;
            }
            let (stream, packets) = video_packets(&dir.join(name));
            let mut order: Vec<i64> = packets.iter().filter_map(|p| p.pts).collect();
            order.sort_unstable();
            // Coded frames in a packet: AV1 frame headers that are not
            // show_existing_frame, else one.
            let frames = |p: &oxideav_core::Packet| match name {
                "av1.mkv" => obu_units(&p.data).filter(|u| matches!(u.kind, 3 | 6) && u.payload.first().is_some_and(|b| b & 0x80 == 0)).count(),
                _ => 1,
            };
            for percent in [25, 50, 100] {
                let target = order[gop * percent / 100 - 1];
                let mut results: [Vec<(f64, usize, usize)>; 3] = Default::default();
                for _ in 0..3 {
                    for (mode, result) in results.iter_mut().enumerate().filter(|(m, _)| only.is_none_or(|o| o == *m)) {
                        let ctx = codecs::context();
                        let mut decoder = ctx.codecs.first_decoder(&stream.params).unwrap();
                        let start = std::time::Instant::now();
                        let decode = match mode {
                            0 => vec![true; packets.len()],
                            _ => seek_decodes(&stream, &packets, target, mode == 2),
                        };
                        let (mut sent, mut coded, mut out) = (0, 0, false);
                        for (packet, _) in packets.iter().zip(&decode).filter(|&(_, &d)| d) {
                            decoder.send_packet(packet).unwrap();
                            sent += 1;
                            coded += frames(packet);
                            loop {
                                match decoder.receive_frame() {
                                    Ok(Frame::Video(f)) => out |= f.pts == Some(target),
                                    Ok(_) => {}
                                    Err(Error::NeedMore | Error::Eof) => break,
                                    Err(e) => panic!("receive: {e}"),
                                }
                            }
                            if out {
                                break;
                            }
                        }
                        if !out {
                            decoder.flush().unwrap();
                            while let Ok(frame) = decoder.receive_frame() {
                                out |= matches!(frame, Frame::Video(f) if f.pts == Some(target));
                            }
                        }
                        assert!(out, "{name} {percent}%: target not decoded");
                        result.push((start.elapsed().as_secs_f64() * 1000.0, sent, coded));
                    }
                }
                for (mode, result) in ["full", "non-reference", "closure"].iter().zip(&mut results).filter(|(_, r)| !r.is_empty()) {
                    result.sort_by(|a, b| a.0.total_cmp(&b.0));
                    let runs: Vec<String> = result.iter().map(|r| format!("{:.1}", r.0)).collect();
                    println!("{name} target {percent}% of GOP: {mode}: {} packets, {} frames, median {:.1} ms (runs {})",
                        result[1].1, result[1].2, result[1].0, runs.join(", "));
                }
            }
        }
    }
}
