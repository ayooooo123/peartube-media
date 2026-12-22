//! Matroska (`oxideav-mkv`) rich metadata bridge (`#![forbid(unsafe_code)]`).
//!
//! `oxideav_mkv::demux::MkvDemuxer` parses `BlockAdditionMapping` (`dvcC` /
//! `dvvC` Dolby Vision records, ITU-T T.35 `HDR10+`), `VideoColour` (`Colour`
//! H.273 code points, `MasteringMetadata` SMPTE ST 2086, `MaxCLL` / `MaxFALL`),
//! and `Chapters` (`Edition` / `ChapterAtom`) on its typed surface without
//! attaching them to `StreamInfo::params`. Opening Matroska/WebM through
//! [`open_mkv_enriched`] preserves full `Demuxer` behavior while surfacing
//! container HDR10, Dolby Vision, HDR10+ side-data, and chapters to the engine
//! and platform video sinks.

#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::time::Duration;

use oxideav_core::{
    CodecParameters, CodecResolver, ColorPrimaries, ColorRange, ColorSignal, Demuxer,
    MatrixCoefficients, Packet, PacketMetadata, ReadSeek, Result, StreamInfo,
    TransferCharacteristics,
};
use oxideav_mkv::demux::{MasteringMetadata, MkvDemuxer, SeekPrecision, VideoColour};

use crate::cue::{Chapter, finalize_chapter_ends};

pub const OPT_CONTAINER_DOVI: &str = "container.dovi_record";
pub const OPT_CONTAINER_MDCV: &str = "container.hdr_mdcv";
pub const OPT_CONTAINER_CLLI: &str = "container.hdr_clli";

const ADD_ID_TYPE_DVCC: u64 = 0x6476_6343; // "dvcC"
const ADD_ID_TYPE_DVVC: u64 = 0x6476_7643; // "dvvC"
const ADD_ID_TYPE_ITU_T_T35: u64 = 4; // Matroska IANA ITU-T T.35 (HDR10+ ST 2094-40)
/// Maximum gap between a track's nearest preceding `CuePoint` and the seek
/// target for `SeekPrecision::Index` to be used. Real remuxes write video cues
/// at every Cluster/keyframe (typically 1-10 s); larger gaps indicate sparse or
/// truncated cues where `SeekPrecision::KeyFrame` should refine to the nearest
/// preceding keyframe.
const MAX_INDEX_CUE_GAP_NS: u64 = 15_000_000_000;
/// Maximum interleaved packets peeked after an index-level seek to confirm the
/// landed cue delivers a keyframe of the sought track at or before the target.
const MAX_CUE_VERIFY_PACKETS: usize = 64;
/// Maximum aggregate packet bytes retained while verifying an index-level seek
/// landing (safe on 32-bit Android TV). Exceeding this cap drops the peek
/// buffer and falls back cleanly to `SeekPrecision::KeyFrame`.
const MAX_CUE_VERIFY_BYTES: usize = 16 * 1024 * 1024;

pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

pub(crate) fn hex_decode(hex: &str) -> Option<Vec<u8>> {
    if hex.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(hex.len() / 2);
    let bytes = hex.as_bytes();
    for pair in bytes.chunks_exact(2) {
        let hi = match pair[0] {
            b'0'..=b'9' => pair[0] - b'0',
            b'a'..=b'f' => pair[0] - b'a' + 10,
            b'A'..=b'F' => pair[0] - b'A' + 10,
            _ => return None,
        };
        let lo = match pair[1] {
            b'0'..=b'9' => pair[1] - b'0',
            b'a'..=b'f' => pair[1] - b'a' + 10,
            b'A'..=b'F' => pair[1] - b'A' + 10,
            _ => return None,
        };
        out.push((hi << 4) | lo);
    }
    Some(out)
}

/// Encodes Matroska `MasteringMetadata` into the canonical 24-byte `mdcv`
/// (SMPTE ST 2086 / ISO 14496-12) big-endian layout: G, B, R, white point in
/// `0.00002` units (`u16`), followed by `max_luminance` and `min_luminance` in
/// `0.0001 cd/m²` units (`u32`).
fn encode_mdcv(m: &MasteringMetadata) -> Option<[u8; 24]> {
    let gx = m.primary_g_chromaticity_x()?;
    let gy = m.primary_g_chromaticity_y()?;
    let bx = m.primary_b_chromaticity_x()?;
    let by = m.primary_b_chromaticity_y()?;
    let rx = m.primary_r_chromaticity_x()?;
    let ry = m.primary_r_chromaticity_y()?;
    let wx = m.white_point_chromaticity_x()?;
    let wy = m.white_point_chromaticity_y()?;
    let max_lum = m.luminance_max()?;
    let min_lum = m.luminance_min()?;

    let q_chroma = |v: f64| -> Option<u16> {
        if !v.is_finite() || !(0.0..=1.0).contains(&v) {
            return None;
        }
        Some((v * 50_000.0).round().clamp(0.0, 50_000.0) as u16)
    };
    let q_lum = |v: f64| -> Option<u32> {
        if !v.is_finite() || v < 0.0 {
            return None;
        }
        Some((v * 10_000.0).round().clamp(0.0, u32::MAX as f64) as u32)
    };

    let mut out = [0u8; 24];
    let coords = [
        q_chroma(gx)?,
        q_chroma(gy)?,
        q_chroma(bx)?,
        q_chroma(by)?,
        q_chroma(rx)?,
        q_chroma(ry)?,
        q_chroma(wx)?,
        q_chroma(wy)?,
    ];
    for (idx, c) in coords.into_iter().enumerate() {
        out[idx * 2..idx * 2 + 2].copy_from_slice(&c.to_be_bytes());
    }
    out[16..20].copy_from_slice(&q_lum(max_lum)?.to_be_bytes());
    out[20..24].copy_from_slice(&q_lum(min_lum)?.to_be_bytes());
    Some(out)
}

fn apply_mkv_colour(params: &mut CodecParameters, vc: &VideoColour) {
    let mut sig: ColorSignal = params.color_signal;
    let prim_raw = vc.primaries().to_raw();
    if sig.primaries.is_unspecified() && prim_raw != 2 && prim_raw <= u8::MAX as u64 {
        sig.primaries = ColorPrimaries(prim_raw as u8);
    }
    let trc_raw = vc.transfer_characteristics().to_raw();
    if sig.transfer.is_unspecified() && trc_raw != 2 && trc_raw <= u8::MAX as u64 {
        sig.transfer = TransferCharacteristics(trc_raw as u8);
    }
    let mat_raw = vc.matrix_coefficients().to_raw();
    if sig.matrix.is_unspecified() && mat_raw != 2 && mat_raw <= u8::MAX as u64 {
        sig.matrix = MatrixCoefficients(mat_raw as u8);
    }
    if sig.range.is_unspecified() {
        sig.range = match vc.range().to_raw() {
            1 => ColorRange::Limited,
            2 => ColorRange::Full,
            _ => ColorRange::Unspecified,
        };
    }
    params.color_signal = sig;

    if let Some(mdcv) = vc.mastering_metadata().and_then(encode_mdcv) {
        params.options.insert(OPT_CONTAINER_MDCV, hex_encode(&mdcv));
    }
    let cll = vc.max_cll().unwrap_or(0).min(u16::MAX as u64) as u16;
    let fall = vc.max_fall().unwrap_or(0).min(u16::MAX as u64) as u16;
    if cll > 0 || fall > 0 {
        let mut clli = [0u8; 4];
        clli[0..2].copy_from_slice(&cll.to_be_bytes());
        clli[2..4].copy_from_slice(&fall.to_be_bytes());
        params.options.insert(OPT_CONTAINER_CLLI, hex_encode(&clli));
    }
}

fn extract_mkv_chapters(dmx: &MkvDemuxer, duration: Option<Duration>) -> Vec<Chapter> {
    let editions = dmx.chapters();
    let Some(ed) = editions
        .iter()
        .find(|e| e.default && !e.hidden)
        .or_else(|| editions.iter().find(|e| !e.hidden))
        .or_else(|| editions.first())
    else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(ed.chapters.len());
    for atom in &ed.chapters {
        if atom.hidden || !atom.enabled {
            continue;
        }
        let title = atom.displays.first().map(|d| d.string.clone());
        let start = Duration::from_nanos(atom.time_start_ns);
        let end = atom.time_end_ns.map(Duration::from_nanos);
        out.push(Chapter {
            title,
            performer: None,
            start,
            end,
        });
    }
    finalize_chapter_ends(&mut out, duration);
    out
}

struct MkvRichDemuxer {
    inner: MkvDemuxer,
    streams: Vec<StreamInfo>,
    /// Per-stream BlockAddID carrying ITU-T T.35 (HDR10+) dynamic metadata, if any.
    t35_add_ids: Vec<Option<u64>>,
    /// Sorted, deduplicated `CueTime` timestamps (in nanoseconds) per stream
    /// index for tracks that have direct, non-virtual `CueClusterPosition`
    /// entries. Empty when the track has no usable cues of its own.
    track_cue_times_ns: Option<Vec<Vec<u64>>>,
    /// Segment duration in nanoseconds, when declared.
    duration_ns: Option<u64>,
    active_streams: Option<Vec<u32>>,
    /// Packets peeked while verifying an index-level seek landing so valid
    /// keyframe cues incur zero extra seeks and lose zero packets.
    buffered: VecDeque<(Packet, PacketMetadata)>,
    /// Aggregate byte cap for `self.buffered` during index-landing verification.
    max_cue_verify_bytes: usize,
    /// Metadata for the most recent packet returned by [`Demuxer::next_packet`].
    last_metadata: PacketMetadata,
}

impl MkvRichDemuxer {
    /// Returns true only when `stream_index` has a usable `CuePoint` of its own
    /// at or before `timestamp` within [`MAX_INDEX_CUE_GAP_NS`], so index-level
    /// seeking lands on a nearby indexed keyframe instead of falling back to
    /// another track's cues or a sparse/missing index.
    fn has_usable_cue_for(&self, stream_index: u32, timestamp: i64) -> bool {
        let Some(stream) = self.streams.get(stream_index as usize) else {
            return false;
        };
        let Some(times) = self.track_cue_times_ns.as_ref().and_then(|all| all.get(stream_index as usize)) else {
            return false;
        };
        if times.is_empty() {
            return false;
        }
        // A long file with only a single cue (e.g. a lone cue at t=0) is sparse;
        // retain KeyFrame precision so seeks find intermediate keyframes.
        if times.len() < 2
            && self
                .duration_ns
                .is_some_and(|dur| dur > MAX_INDEX_CUE_GAP_NS)
        {
            return false;
        }
        let target_secs = stream.time_base.seconds_of(timestamp).max(0.0);
        let target_ns = (target_secs * 1_000_000_000.0).round() as u64;
        let at = times.partition_point(|&t| t <= target_ns);
        let Some(&cue_ns) = at.checked_sub(1).and_then(|i| times.get(i)) else {
            return false;
        };
        target_ns.saturating_sub(cue_ns) <= MAX_INDEX_CUE_GAP_NS
    }

    fn read_enriched_packet(
        &mut self,
        keep_stream: Option<u32>,
    ) -> Result<(Packet, PacketMetadata)> {
        let mut pkt = loop {
            let pkt = self.inner.next_packet()?;
            if let Some(active) = &self.active_streams
                && !active.contains(&pkt.stream_index)
                && keep_stream != Some(pkt.stream_index)
            {
                continue;
            }
            break pkt;
        };
        let meta = self.inner.packet_metadata();
        let si = pkt.stream_index as usize;
        // When an AV1 track carries ITU-T T.35 HDR10+ dynamic metadata in a
        // Matroska BlockAddition (`BlockAddIDType == 4`), prepend it as an AV1
        // Metadata OBU (`obu_type = 5`, `metadata_type = 4`) so downstream
        // sinks and hardware decoders see the dynamic curve inline.
        if let Some(Some(want_id)) = self.t35_add_ids.get(si).copied()
            && self
                .streams
                .get(si)
                .is_some_and(|s| s.params.codec_id.as_str() == "av1")
            && let Some(add) = self
                .inner
                .block_additions()
                .iter()
                .find(|a| a.block_add_id() == want_id)
        {
            let payload = add.data();
            if !payload.is_empty() && payload.len() <= 8192 {
                let obu = build_av1_t35_obu(payload);
                let mut combined = Vec::with_capacity(obu.len() + pkt.data.len());
                combined.extend_from_slice(&obu);
                combined.extend_from_slice(&pkt.data);
                pkt.data = combined;
            }
        }
        Ok((pkt, meta))
    }

    /// Peeks forward on the already-open stream after a `SeekPrecision::Index`
    /// seek to confirm the first packet of `stream_index` is a keyframe at or
    /// before `timestamp`. Peeked packets stay queued in `self.buffered` so
    /// valid keyframe cues cost zero extra seeks, bounded by both
    /// [`MAX_CUE_VERIFY_PACKETS`] and `self.max_cue_verify_bytes`.
    fn verify_index_landing(&mut self, stream_index: u32, timestamp: i64) -> Result<bool> {
        let mut buffered_bytes: usize = 0;
        for _ in 0..MAX_CUE_VERIFY_PACKETS {
            match self.read_enriched_packet(Some(stream_index)) {
                Ok((pkt, meta)) => {
                    let next_bytes = buffered_bytes.saturating_add(pkt.data.len());
                    if next_bytes > self.max_cue_verify_bytes {
                        self.buffered.clear();
                        return Ok(false);
                    }
                    buffered_bytes = next_bytes;
                    let is_target_stream = pkt.stream_index == stream_index;
                    let is_valid_keyframe = is_target_stream
                        && (pkt.flags.keyframe || meta.container_keyframe)
                        && pkt.pts.or(pkt.dts).is_some_and(|ts| ts <= timestamp);
                    self.buffered.push_back((pkt, meta));
                    if is_target_stream {
                        return Ok(is_valid_keyframe);
                    }
                }
                Err(oxideav_core::Error::Eof) => return Ok(false),
                Err(err) => return Err(err),
            }
        }
        Ok(false)
    }
}

fn collect_track_cue_times_ns(dmx: &MkvDemuxer, stream_count: usize) -> Vec<Vec<u64>> {
    let mut per_stream = vec![Vec::new(); stream_count];
    let Some(first_seg) = dmx.segments().first() else {
        return per_stream;
    };
    let scale_ns = first_seg.timestamp_scale_ns().max(1);
    let track_map = first_seg.track_map();
    for cp in dmx.cue_points() {
        let time_ns = cp.time.saturating_mul(scale_ns);
        for tp in &cp.track_positions {
            if tp.cluster_position.is_none() {
                continue;
            }
            let Some(stream_idx) = track_map
                .iter()
                .find_map(|&(track_num, idx)| (track_num == tp.track).then_some(idx)?)
            else {
                continue;
            };
            if dmx.track_operation(stream_idx).is_some() {
                continue;
            }
            if let Some(slot) = per_stream.get_mut(stream_idx as usize) {
                slot.push(time_ns);
            }
        }
    }
    for times in &mut per_stream {
        times.sort_unstable();
        times.dedup();
    }
    per_stream
}

impl Demuxer for MkvRichDemuxer {
    fn format_name(&self) -> &str {
        self.inner.format_name()
    }

    fn streams(&self) -> &[StreamInfo] {
        &self.streams
    }

    fn set_active_streams(&mut self, stream_indices: &[u32]) {
        self.inner.set_active_streams(stream_indices);
        self.active_streams = Some(stream_indices.to_vec());
        self.buffered
            .retain(|(pkt, _)| stream_indices.contains(&pkt.stream_index));
    }

    fn next_packet(&mut self) -> Result<Packet> {
        if let Some((pkt, meta)) = self.buffered.pop_front() {
            self.last_metadata = meta;
            return Ok(pkt);
        }
        let (pkt, meta) = self.read_enriched_packet(None)?;
        self.last_metadata = meta;
        Ok(pkt)
    }

    fn seek_to(&mut self, stream_index: u32, timestamp: i64) -> Result<i64> {
        if self.track_cue_times_ns.is_none() {
            self.inner.load_index()?;
            self.track_cue_times_ns = Some(collect_track_cue_times_ns(&self.inner, self.streams.len()));
        }
        self.buffered.clear();
        self.last_metadata = PacketMetadata::default();
        if self.has_usable_cue_for(stream_index, timestamp) {
            self.inner.set_seek_precision(SeekPrecision::Index);
            let landed = self.inner.seek_to(stream_index, timestamp)?;
            if self.verify_index_landing(stream_index, timestamp)? {
                return Ok(landed);
            }
            // The cue pointed to a non-keyframe or missed the sought track
            // before `timestamp`; discard peeked packets and refine cleanly.
            self.buffered.clear();
        }
        self.inner.set_seek_precision(SeekPrecision::KeyFrame);
        self.inner.seek_to(stream_index, timestamp)
    }

    fn duration_micros(&self) -> Option<i64> {
        self.inner.duration_micros()
    }

    fn metadata(&self) -> &[(String, String)] {
        self.inner.metadata()
    }

    fn packet_metadata(&self) -> PacketMetadata {
        self.last_metadata.clone()
    }
}

fn build_av1_t35_obu(t35_bytes: &[u8]) -> Vec<u8> {
    // OBU header: obu_type = 5 (OBU_METADATA) => (5 << 3) | 0x02 (obu_has_size_field = 1) = 0x2A.
    // Payload: metadata_type LEB128 = 4 (METADATA_TYPE_ITUT_T35) + t35_bytes.
    let body_len = 1 + t35_bytes.len();
    let mut out = Vec::with_capacity(2 + 4 + body_len);
    out.push(0x2A);
    let mut rem = body_len;
    loop {
        let mut byte = (rem & 0x7F) as u8;
        rem >>= 7;
        if rem != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if rem == 0 {
            break;
        }
    }
    out.push(0x04); // METADATA_TYPE_ITUT_T35
    out.extend_from_slice(t35_bytes);
    out
}

/// Opens a Matroska/WebM stream with enriched HDR10, Dolby Vision, HDR10+, and
/// chapter metadata, returning the boxed [`Demuxer`] plus extracted chapters.
pub fn open_mkv_enriched(
    input: Box<dyn ReadSeek>,
    codecs: &dyn CodecResolver,
) -> Result<(Box<dyn Demuxer>, Vec<Chapter>)> {
    let (demuxer, chapters) = open_mkv_enriched_inner(input, codecs, MAX_CUE_VERIFY_BYTES)?;
    Ok((Box::new(demuxer), chapters))
}

#[cfg(test)]
fn open_mkv_enriched_with_verify_byte_cap(
    input: Box<dyn ReadSeek>,
    codecs: &dyn CodecResolver,
    max_cue_verify_bytes: usize,
) -> Result<(MkvRichDemuxer, Vec<Chapter>)> {
    open_mkv_enriched_inner(input, codecs, max_cue_verify_bytes)
}

fn open_mkv_enriched_inner(
    input: Box<dyn ReadSeek>,
    codecs: &dyn CodecResolver,
    max_cue_verify_bytes: usize,
) -> Result<(MkvRichDemuxer, Vec<Chapter>)> {
    let inner = oxideav_mkv::demux::open_for_playback(input, codecs)?;
    let mut streams = inner.streams().to_vec();
    let mut t35_add_ids = vec![None; streams.len()];

    for s in &mut streams {
        let idx = s.index;
        if let Some(vc) = inner.video_colour(idx) {
            apply_mkv_colour(&mut s.params, vc);
        }
        // A container that omits `Colour` (or leaves its fields unspecified)
        // must not make a PQ film claim SDR: fall back to the bitstream VUI.
        crate::headers::codec::fill_color_from_bitstream(&mut s.params);
        for mapping in inner.block_addition_mappings(idx) {
            match mapping.addid_type {
                ADD_ID_TYPE_DVCC | ADD_ID_TYPE_DVVC => {
                    if let Some(extra) = &mapping.extra_data {
                        if extra.len() >= 24 {
                            s.params
                                .options
                                .insert(OPT_CONTAINER_DOVI, hex_encode(&extra[..24]));
                        }
                    }
                }
                ADD_ID_TYPE_ITU_T_T35 => {
                    if let Some(slot) = t35_add_ids.get_mut(idx as usize) {
                        *slot = Some(mapping.value.unwrap_or(4));
                    }
                }
                _ => {}
            }
        }
    }

    let duration = inner
        .duration_micros()
        .filter(|&us| us > 0)
        .map(|us| Duration::from_micros(us as u64));
    let mut chapters = extract_mkv_chapters(&inner, duration);
    if chapters.is_empty() {
        for (k, v) in inner.metadata() {
            if k.eq_ignore_ascii_case("CUESHEET") {
                let mut sheet = crate::cue::parse_cue_sheet(v);
                finalize_chapter_ends(&mut sheet.chapters, duration);
                if !sheet.chapters.is_empty() {
                    chapters = sheet.chapters;
                    break;
                }
            }
        }
    }

    let duration_ns = duration.map(|d| d.as_nanos().min(u64::MAX as u128) as u64);

    Ok((
        MkvRichDemuxer {
            inner,
            streams,
            t35_add_ids,
            track_cue_times_ns: None,
            duration_ns,
            active_streams: None,
            buffered: VecDeque::new(),
            max_cue_verify_bytes,
            last_metadata: PacketMetadata::default(),
        },
        chapters,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxideav_core::{MediaType, RuntimeContext};
    use std::io::Cursor;

    fn ebml_id(id: u32) -> Vec<u8> {
        if id <= 0xFF {
            vec![id as u8]
        } else if id <= 0xFFFF {
            (id as u16).to_be_bytes().to_vec()
        } else if id <= 0xFF_FFFF {
            let b = id.to_be_bytes();
            vec![b[1], b[2], b[3]]
        } else {
            id.to_be_bytes().to_vec()
        }
    }

    fn ebml_vint_len(len: usize) -> Vec<u8> {
        if len < 0x7F {
            vec![0x80 | (len as u8)]
        } else if len < 0x3FFF {
            let v = 0x4000 | (len as u16);
            v.to_be_bytes().to_vec()
        } else {
            let v = 0x1000_0000 | (len as u32);
            v.to_be_bytes().to_vec()
        }
    }

    fn elem(id: u32, body: &[u8]) -> Vec<u8> {
        let mut out = ebml_id(id);
        out.extend_from_slice(&ebml_vint_len(body.len()));
        out.extend_from_slice(body);
        out
    }

    fn elem_uint(id: u32, val: u64) -> Vec<u8> {
        let raw = val.to_be_bytes();
        let first = raw.iter().position(|&b| b != 0).unwrap_or(7);
        elem(id, &raw[first..])
    }

    fn elem_f64(id: u32, val: f64) -> Vec<u8> {
        elem(id, &val.to_be_bytes())
    }

    #[test]
    fn mkv_dovi_block_addition_and_hdr10_colour_roundtrip_into_stream_params() {
        let ebml_hdr = elem(
            0x1A45_DFA3,
            &[
                elem_uint(0x4286, 1),
                elem_uint(0x42F7, 1),
                elem_uint(0x42F2, 4),
                elem_uint(0x42F3, 8),
                elem(0x4282, b"matroska"),
                elem_uint(0x4287, 4),
                elem_uint(0x4285, 2),
            ]
            .concat(),
        );
        let info = elem(
            0x1549_A966,
            &[elem_uint(0x2AD7B1, 1_000_000), elem_f64(0x4489, 60_000.0)].concat(),
        );
        let mastering = elem(
            0x55D0,
            &[
                elem_f64(0x55D1, 0.680),
                elem_f64(0x55D2, 0.320),
                elem_f64(0x55D3, 0.265),
                elem_f64(0x55D4, 0.690),
                elem_f64(0x55D5, 0.150),
                elem_f64(0x55D6, 0.060),
                elem_f64(0x55D7, 0.3127),
                elem_f64(0x55D8, 0.3290),
                elem_f64(0x55D9, 1000.0),
                elem_f64(0x55DA, 0.005),
            ]
            .concat(),
        );
        let colour = elem(
            0x55B0,
            &[
                elem_uint(0x55B1, 9),  // BT.2020 NCL
                elem_uint(0x55B9, 1),  // Broadcast/Limited
                elem_uint(0x55BA, 16), // SMPTE ST 2084 PQ
                elem_uint(0x55BB, 9),  // BT.2020 primaries
                elem_uint(0x55BC, 1000), // MaxCLL
                elem_uint(0x55BD, 400),  // MaxFALL
                mastering,
            ]
            .concat(),
        );
        let video = elem(
            0xE0,
            &[elem_uint(0xB0, 3840), elem_uint(0xBA, 2160), colour].concat(),
        );
        let dovi_rec = crate::headers::codec::build_dovi_record(7, 6, true, true, true, 0);
        let bam = elem(
            0x41E4,
            &[
                elem_uint(0x41F0, 2),
                elem(0x41A4, b"Dolby Vision configuration"),
                elem_uint(0x41E7, ADD_ID_TYPE_DVCC),
                elem(0x41ED, &dovi_rec),
            ]
            .concat(),
        );
        let track_entry = elem(
            0xAE,
            &[
                elem_uint(0xD7, 1),
                elem_uint(0x73C5, 1),
                elem_uint(0x83, 1),
                elem(0x86, b"V_MPEGH/ISO/HEVC"),
                video,
                bam,
            ]
            .concat(),
        );
        let tracks = elem(0x1654_AE6B, &track_entry);
        let chap_disp = elem(0x80, &elem(0x85, b"Prologue"));
        let chap_atom = elem(
            0xB6,
            &[
                elem_uint(0x73C4, 1),
                elem_uint(0x91, 0),
                elem_uint(0x92, 60_000_000_000),
                chap_disp,
            ]
            .concat(),
        );
        let chapters_el = elem(0x1043_A770, &elem(0x45B9, &chap_atom));
        let cluster = elem(
            0x1F43_B675,
            &[
                elem_uint(0xE7, 0),
                elem(0xA3, &[0x81, 0x00, 0x00, 0x80, 0x00, 0x00, 0x00, 0x01, 0x40, 0x01]),
            ]
            .concat(),
        );
        let segment = elem(0x1853_8067, &[info, tracks, chapters_el, cluster].concat());
        let mkv_bytes = [ebml_hdr, segment].concat();

        let mut ctx = RuntimeContext::new();
        oxideav_h265::__oxideav_entry(&mut ctx);
        let (dmx, chapters) =
            open_mkv_enriched(Box::new(Cursor::new(mkv_bytes)), &ctx.codecs).expect("open enriched");
        assert_eq!(chapters.len(), 1);
        assert_eq!(chapters[0].title.as_deref(), Some("Prologue"));
        assert_eq!(chapters[0].end, Some(Duration::from_secs(60)));

        let vstream = dmx.streams().iter().find(|s| s.params.media_type == MediaType::Video).unwrap();
        assert_eq!(vstream.params.color_signal.primaries, ColorPrimaries::BT2020);
        assert_eq!(vstream.params.color_signal.transfer, TransferCharacteristics::SMPTE_ST2084);
        let parsed_dovi = hex_decode(vstream.params.options.get(OPT_CONTAINER_DOVI).unwrap()).unwrap();
        assert_eq!(parsed_dovi.as_slice(), &dovi_rec);
        let parsed_clli = hex_decode(vstream.params.options.get(OPT_CONTAINER_CLLI).unwrap()).unwrap();
        assert_eq!(parsed_clli, vec![0x03, 0xE8, 0x01, 0x90]);
        let parsed_mdcv = hex_decode(vstream.params.options.get(OPT_CONTAINER_MDCV).unwrap()).unwrap();
        assert_eq!(parsed_mdcv.len(), 24);
    }

    #[test]
    fn open_mkv_enriched_uses_index_seek_precision_without_per_block_scan() {
        check_index_seek(false, None);
        check_index_seek(true, None);
    }

    #[test]
    fn first_seek_surfaces_an_unreadable_tail_before_replaying_media() {
        check_index_seek(true, Some(std::io::ErrorKind::TimedOut));
    }

    #[test]
    fn unsupported_live_seek_keeps_the_forward_cursor_available() {
        check_index_seek(true, Some(std::io::ErrorKind::Unsupported));
    }

    fn check_index_seek(trailing: bool, failure: Option<std::io::ErrorKind>) {
        use std::io::{Read, Seek, SeekFrom};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingReadSeek {
            inner: Cursor<Vec<u8>>,
            seeks: Arc<AtomicUsize>,
            unavailable_from: Option<(u64, std::io::ErrorKind)>,
        }

        impl Read for CountingReadSeek {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if let Some((at, kind)) = self.unavailable_from && self.inner.position() >= at {
                    return Err(std::io::Error::new(kind, "index unavailable"));
                }
                self.inner.read(buf)
            }
        }

        impl Seek for CountingReadSeek {
            fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
                if !matches!(pos, SeekFrom::Current(0)) {
                    self.seeks.fetch_add(1, Ordering::SeqCst);
                }
                self.inner.seek(pos)
            }
        }

        let ebml_hdr = elem(
            0x1A45_DFA3,
            &[
                elem_uint(0x4286, 1),
                elem_uint(0x42F7, 1),
                elem_uint(0x42F2, 4),
                elem_uint(0x42F3, 8),
                elem(0x4282, b"matroska"),
                elem_uint(0x4287, 4),
                elem_uint(0x4285, 2),
            ]
            .concat(),
        );
        let info = elem(
            0x1549_A966,
            &[elem_uint(0x2AD7B1, 1_000_000), elem_f64(0x4489, 10_000.0)].concat(),
        );
        let track_entry = elem(
            0xAE,
            &[
                elem_uint(0xD7, 1),
                elem_uint(0x73C5, 1),
                elem_uint(0x83, 1),
                elem(0x86, b"V_MPEGH/ISO/HEVC"),
                elem(
                    0xE0,
                    &[elem_uint(0xB0, 3840), elem_uint(0xBA, 2160)].concat(),
                ),
            ]
            .concat(),
        );
        let tracks = elem(0x1654_AE6B, &track_entry);

        // Each frame payload is 128 KiB (exceeding BufInput's 64 KiB window) so
        // `SeekPrecision::KeyFrame`'s forward scan would issue a positioned seek
        // per block plus a backward seek to the refined keyframe.
        let make_block = |rel_ms: i16, keyframe: bool| {
            let mut body = Vec::with_capacity(4 + 128 * 1024);
            body.push(0x81); // track 1
            body.extend_from_slice(&rel_ms.to_be_bytes());
            body.push(if keyframe { 0x80 } else { 0x00 });
            body.resize(4 + 128 * 1024, if keyframe { 0xAA } else { 0x55 });
            elem(0xA3, &body)
        };
        let cluster = elem(
            0x1F43_B675,
            &[
                elem_uint(0xE7, 0),
                make_block(0, true),
                make_block(1000, false),
                make_block(2000, false),
                make_block(3000, true),
                make_block(4000, false),
            ]
            .concat(),
        );

        let build_cues = |cluster_rel: u32| {
            let tp = elem(
                0xB7,
                &[elem_uint(0xF7, 1), elem(0xF1, &cluster_rel.to_be_bytes())].concat(),
            );
            let cp = elem(0xBB, &[elem_uint(0xB3, 0), tp].concat());
            elem(0x1C53_BB6B, &cp)
        };
        let head = |offset: u32| elem(0x114D_9B74, &elem(0x4DBB, &[
            elem(0x53AB, &0x1C53_BB6Bu32.to_be_bytes()), elem(0x53AC, &offset.to_be_bytes()),
        ].concat()));
        let prefix = if trailing { head(0).len() } else { build_cues(0).len() };
        let cluster_rel = (info.len() + tracks.len() + prefix) as u32;
        let cues = build_cues(cluster_rel);
        let cues_len = cues.len();
        let body = if trailing {
            [head(cluster_rel + cluster.len() as u32), info, tracks, cluster, cues].concat()
        } else {
            [info, tracks, cues, cluster].concat()
        };
        let mkv_bytes = [ebml_hdr, elem(0x1853_8067, &body)].concat();

        let seeks = Arc::new(AtomicUsize::new(0));
        let input = CountingReadSeek {
            unavailable_from: failure.map(|kind| ((mkv_bytes.len() - cues_len) as u64, kind)),
            inner: Cursor::new(mkv_bytes),
            seeks: Arc::clone(&seeks),
        };
        let mut ctx = RuntimeContext::new();
        oxideav_h265::__oxideav_entry(&mut ctx);
        let (mut dmx, _) =
            open_mkv_enriched(Box::new(input), &ctx.codecs).expect("open enriched");

        // Advance past the first packet, then reset the seek counter before seeking.
        let _ = dmx.next_packet().expect("initial packet");
        seeks.store(0, Ordering::SeqCst);

        if let Some(kind) = failure {
            use super::super::{Lane, PipelineThread, PlayerOptions, Run, do_seek, run_and_join, smoothness_tests};
            let shared = smoothness_tests::test_shared();
            shared.request_seek(Duration::from_millis(3500));
            let streams = dmx.streams().to_vec();
            let tb = streams[0].time_base;
            let audio = Lane::new();
            let mut run = Run {
                shared: &shared, demuxer: &mut *dmx, streams: &streams,
                options: &PlayerOptions::default(), select_gen: shared.select_gen.load(Ordering::SeqCst),
                video_lane: &Lane::new(), audio_lane: &audio, sub_lane: &Lane::new(),
                demux_cv: &Arc::default(), video_tb: tb, audio_tb: tb, sub_tb: tb,
                current_video: Some(0), current_audio: None, current_subtitle: None,
                video_thread: None, audio_thread: None, sub_thread: None,
                replay: VecDeque::new(), subtitle_read_ahead: Vec::new(),
                last_non_audio: None, refresh_until: None,
            };
            if kind == std::io::ErrorKind::Unsupported {
                let target = shared.seek_target.lock().unwrap();
                do_seek(&mut run, target, shared.seek_gen.load(Ordering::SeqCst), &mut false);
                assert!(shared.state.lock().error.is_none());
                assert_eq!(run.demuxer.next_packet().unwrap().pts, Some(1000));
                return;
            }
            shared.state.lock().error = Some("other track unavailable".into());
            let waiting = Arc::clone(&audio);
            let (done, result) = std::sync::mpsc::channel();
            run.audio_thread = Some(PipelineThread::spawn("waiting-audio", move |retired| {
                let mut queue = waiting.queue.lock();
                let until = std::time::Instant::now() + Duration::from_secs(2);
                while !retired.load(Ordering::SeqCst) {
                    if waiting.cv.wait_until(&mut queue, until).timed_out() {
                        break;
                    }
                }
                done.send(retired.load(Ordering::SeqCst)).unwrap();
            }));
            run_and_join(&mut run);
            assert!(result.recv().unwrap(), "audio was not retired");
            let state = shared.state.lock();
            assert!(state.error.as_deref().is_some_and(|e| e.contains("index unavailable")));
            assert!(!state.playing);
            return;
        }
        let landed = dmx.seek_to(0, 3500).expect("seek to 3500 ms");
        let pkt = dmx.next_packet().expect("packet after seek");

        assert_eq!(
            landed, 0,
            "SeekPrecision::Index should land on CueTime 0 without scanning forward"
        );
        assert_eq!(pkt.pts, Some(0));
        assert!(pkt.flags.keyframe);
        assert!(
            seeks.load(Ordering::SeqCst) <= if trailing { 2 } else { 1 },
            "index-precision seek must not issue per-block seeks across large frames (got {})",
            seeks.load(Ordering::SeqCst)
        );
    }

    #[test]
    fn open_mkv_enriched_retains_keyframe_precision_when_video_track_lacks_usable_cues() {
        let ebml_hdr = elem(
            0x1A45_DFA3,
            &[
                elem_uint(0x4286, 1),
                elem_uint(0x42F7, 1),
                elem_uint(0x42F2, 4),
                elem_uint(0x42F3, 8),
                elem(0x4282, b"matroska"),
                elem_uint(0x4287, 4),
                elem_uint(0x4285, 2),
            ]
            .concat(),
        );
        let info = elem(
            0x1549_A966,
            &[elem_uint(0x2AD7B1, 1_000_000), elem_f64(0x4489, 60_000.0)].concat(),
        );
        // Track 1: video (H.265). Track 2: audio (AAC).
        let video_track = elem(
            0xAE,
            &[
                elem_uint(0xD7, 1),
                elem_uint(0x73C5, 1),
                elem_uint(0x83, 1),
                elem(0x86, b"V_MPEGH/ISO/HEVC"),
                elem(
                    0xE0,
                    &[elem_uint(0xB0, 1920), elem_uint(0xBA, 1080)].concat(),
                ),
            ]
            .concat(),
        );
        let audio_track = elem(
            0xAE,
            &[
                elem_uint(0xD7, 2),
                elem_uint(0x73C5, 2),
                elem_uint(0x83, 2),
                elem(0x86, b"A_AAC"),
                elem(
                    0xE1,
                    &[elem_f64(0xB5, 48_000.0), elem_uint(0x9F, 2)].concat(),
                ),
            ]
            .concat(),
        );
        let tracks = elem(0x1654_AE6B, &[video_track, audio_track].concat());

        let make_block = |track_vint: u8, rel_ms: i16, keyframe: bool| {
            let mut body = Vec::with_capacity(16);
            body.push(track_vint);
            body.extend_from_slice(&rel_ms.to_be_bytes());
            body.push(if keyframe { 0x80 } else { 0x00 });
            body.extend_from_slice(&[0x00, 0x00, 0x00, 0x02, 0x40, 0x01]);
            elem(0xA3, &body)
        };
        // Cluster 0 starts at 0 ms with a video keyframe; Cluster 1 starts at
        // 2000 ms with an audio block and a non-keyframe video block, followed
        // by a video keyframe at 3000 ms and a non-keyframe at 3500 ms.
        let cluster0 = elem(
            0x1F43_B675,
            &[
                elem_uint(0xE7, 0),
                make_block(0x81, 0, true),
                make_block(0x82, 0, true),
            ]
            .concat(),
        );
        let cluster1 = elem(
            0x1F43_B675,
            &[
                elem_uint(0xE7, 2000),
                make_block(0x82, 0, true),
                make_block(0x81, 0, false),
                make_block(0x81, 1000, true),
                make_block(0x81, 1500, false),
            ]
            .concat(),
        );

        // Case 1: Cues exist ONLY for track 2 (audio), pointing to Cluster 1 at
        // 2000 ms (where video starts on a non-keyframe). Seeking video to 3500 ms
        // must keep KeyFrame precision and land on the video keyframe at 3000 ms.
        let build_audio_only_cues = |c0_rel: u32, c1_rel: u32| {
            let cp0 = elem(
                0xBB,
                &[
                    elem_uint(0xB3, 0),
                    elem(
                        0xB7,
                        &[elem_uint(0xF7, 2), elem(0xF1, &c0_rel.to_be_bytes())].concat(),
                    ),
                ]
                .concat(),
            );
            let cp1 = elem(
                0xBB,
                &[
                    elem_uint(0xB3, 2000),
                    elem(
                        0xB7,
                        &[elem_uint(0xF7, 2), elem(0xF1, &c1_rel.to_be_bytes())].concat(),
                    ),
                ]
                .concat(),
            );
            elem(0x1C53_BB6B, &[cp0, cp1].concat())
        };
        let cues_len = build_audio_only_cues(0, 0).len();
        let c0_rel = (info.len() + tracks.len() + cues_len) as u32;
        let c1_rel = c0_rel + cluster0.len() as u32;
        let cues_audio_only = build_audio_only_cues(c0_rel, c1_rel);
        assert_eq!(cues_audio_only.len(), cues_len);

        let segment_audio_cues = elem(
            0x1853_8067,
            &[
                info.clone(),
                tracks.clone(),
                cues_audio_only,
                cluster0.clone(),
                cluster1.clone(),
            ]
            .concat(),
        );
        let mkv_audio_cues = [ebml_hdr.clone(), segment_audio_cues].concat();

        let mut ctx = RuntimeContext::new();
        oxideav_h265::__oxideav_entry(&mut ctx);
        let (mut dmx, _) =
            open_mkv_enriched(Box::new(Cursor::new(mkv_audio_cues)), &ctx.codecs).expect("open");
        let video_idx = dmx
            .streams()
            .iter()
            .find(|s| s.params.media_type == MediaType::Video)
            .unwrap()
            .index;

        let landed = dmx.seek_to(video_idx, 3500).expect("seek video");
        assert_eq!(
            landed, 3000,
            "video track without cues must retain KeyFrame precision and land on preceding keyframe"
        );
        let pkt = loop {
            let p = dmx.next_packet().expect("next packet");
            if p.stream_index == video_idx {
                break p;
            }
        };
        assert_eq!(pkt.pts, Some(3000));
        assert!(pkt.flags.keyframe);

        // Case 2: Sparse cues on a 60 s video track (single cue at t=0 only).
        // Seeking to 3500 ms must still retain KeyFrame precision and land on
        // the preceding keyframe at 3000 ms rather than jumping back to t=0.
        let build_sparse_video_cue = |c0_rel: u32| {
            let cp0 = elem(
                0xBB,
                &[
                    elem_uint(0xB3, 0),
                    elem(
                        0xB7,
                        &[elem_uint(0xF7, 1), elem(0xF1, &c0_rel.to_be_bytes())].concat(),
                    ),
                ]
                .concat(),
            );
            elem(0x1C53_BB6B, &cp0)
        };
        let sparse_len = build_sparse_video_cue(0).len();
        let sparse_c0_rel = (info.len() + tracks.len() + sparse_len) as u32;
        let sparse_cues = build_sparse_video_cue(sparse_c0_rel);
        let segment_sparse = elem(
            0x1853_8067,
            &[info, tracks, sparse_cues, cluster0, cluster1].concat(),
        );
        let mkv_sparse = [ebml_hdr, segment_sparse].concat();

        let (mut dmx_sparse, _) =
            open_mkv_enriched(Box::new(Cursor::new(mkv_sparse)), &ctx.codecs).expect("open sparse");
        let landed_sparse = dmx_sparse
            .seek_to(video_idx, 3500)
            .expect("seek sparse video");
        assert_eq!(
            landed_sparse, 3000,
            "sparse single-cue 60 s video track must retain KeyFrame precision"
        );
    }

    #[test]
    fn open_mkv_enriched_falls_back_to_keyframe_when_same_track_cue_hits_non_keyframe() {
        let ebml_hdr = elem(
            0x1A45_DFA3,
            &[
                elem_uint(0x4286, 1),
                elem_uint(0x42F7, 1),
                elem_uint(0x42F2, 4),
                elem_uint(0x42F3, 8),
                elem(0x4282, b"webm"),
                elem_uint(0x4287, 4),
                elem_uint(0x4285, 2),
            ]
            .concat(),
        );
        let info = elem(
            0x1549_A966,
            &[elem_uint(0x2AD7B1, 1_000_000), elem_f64(0x4489, 20_000.0)].concat(),
        );
        let vp9_track = elem(
            0xAE,
            &[
                elem_uint(0xD7, 1),
                elem_uint(0x73C5, 1),
                elem_uint(0x83, 1),
                elem(0x86, b"V_VP9"),
                elem(
                    0xE0,
                    &[elem_uint(0xB0, 1920), elem_uint(0xBA, 1080)].concat(),
                ),
            ]
            .concat(),
        );
        let tracks = elem(0x1654_AE6B, &vp9_track);

        let make_block = |rel_ms: i16, keyframe: bool| {
            let mut body = Vec::with_capacity(12);
            body.push(0x81); // track 1
            body.extend_from_slice(&rel_ms.to_be_bytes());
            body.push(if keyframe { 0x80 } else { 0x00 });
            if keyframe {
                // VP9 Profile 0 keyframe uncompressed header (`frame_type = 0`, sync `49 83 42`).
                body.extend_from_slice(&[0x82, 0x49, 0x83, 0x42, 0x00, 0x01]);
            } else {
                // VP9 Profile 0 inter-frame uncompressed header (`frame_type = 1`).
                body.extend_from_slice(&[0x86, 0x00, 0x00, 0x00, 0x00, 0x01]);
            }
            elem(0xA3, &body)
        };

        // VP9 stream with keyframes at 8 s and 12 s, and a same-track cue
        // pointing at a non-keyframe Cluster at 10 s.
        let cluster_8s = elem(
            0x1F43_B675,
            &[
                elem_uint(0xE7, 8000),
                make_block(0, true),
                make_block(1000, false),
            ]
            .concat(),
        );
        let cluster_10s = elem(
            0x1F43_B675,
            &[
                elem_uint(0xE7, 10_000),
                make_block(0, false),
                make_block(1000, false),
            ]
            .concat(),
        );
        let cluster_12s = elem(
            0x1F43_B675,
            &[elem_uint(0xE7, 12_000), make_block(0, true)].concat(),
        );

        let build_cues = |c8: u32, c10: u32, c12: u32| {
            let mk_cp = |time_ms: u64, off: u32| {
                elem(
                    0xBB,
                    &[
                        elem_uint(0xB3, time_ms),
                        elem(
                            0xB7,
                            &[elem_uint(0xF7, 1), elem(0xF1, &off.to_be_bytes())].concat(),
                        ),
                    ]
                    .concat(),
                )
            };
            elem(
                0x1C53_BB6B,
                &[mk_cp(8000, c8), mk_cp(10_000, c10), mk_cp(12_000, c12)].concat(),
            )
        };
        let cues_len = build_cues(0, 0, 0).len();
        let c8 = (info.len() + tracks.len() + cues_len) as u32;
        let c10 = c8 + cluster_8s.len() as u32;
        let c12 = c10 + cluster_10s.len() as u32;
        let cues = build_cues(c8, c10, c12);
        assert_eq!(cues.len(), cues_len);

        let segment = elem(
            0x1853_8067,
            &[info, tracks, cues, cluster_8s, cluster_10s, cluster_12s].concat(),
        );
        let mkv_bytes = [ebml_hdr, segment].concat();

        let ctx = RuntimeContext::new();
        let (mut dmx, _) =
            open_mkv_enriched(Box::new(Cursor::new(mkv_bytes)), &ctx.codecs).expect("open vp9");

        // Seeking to 11 s must detect the 10 s cue is not a keyframe and fall
        // back to KeyFrame precision, landing on the preceding 8 s keyframe
        // instead of starting late at 12 s.
        let landed = dmx.seek_to(0, 11_000).expect("seek to 11 s");
        assert_eq!(
            landed, 8000,
            "non-keyframe cue at 10 s must fall back to preceding 8 s keyframe"
        );
        let pkt = dmx.next_packet().expect("first packet after seek");
        assert_eq!(pkt.pts, Some(8000));
        assert!(pkt.flags.keyframe);
    }

    #[test]
    fn open_mkv_enriched_falls_back_to_keyframe_when_cue_verify_exceeds_byte_cap() {
        let ebml_hdr = elem(
            0x1A45_DFA3,
            &[
                elem_uint(0x4286, 1),
                elem_uint(0x42F7, 1),
                elem_uint(0x42F2, 4),
                elem_uint(0x42F3, 8),
                elem(0x4282, b"webm"),
                elem_uint(0x4287, 4),
                elem_uint(0x4285, 2),
            ]
            .concat(),
        );
        let info = elem(
            0x1549_A966,
            &[elem_uint(0x2AD7B1, 1_000_000), elem_f64(0x4489, 10_000.0)].concat(),
        );
        let vp9_track = elem(
            0xAE,
            &[
                elem_uint(0xD7, 1),
                elem_uint(0x73C5, 1),
                elem_uint(0x83, 1),
                elem(0x86, b"V_VP9"),
                elem(
                    0xE0,
                    &[elem_uint(0xB0, 1920), elem_uint(0xBA, 1080)].concat(),
                ),
            ]
            .concat(),
        );
        let audio_track = elem(
            0xAE,
            &[
                elem_uint(0xD7, 2),
                elem_uint(0x73C5, 2),
                elem_uint(0x83, 2),
                elem(0x86, b"A_OPUS"),
                elem(0xE1, &[elem_f64(0xB5, 48_000.0), elem_uint(0x9F, 2)].concat()),
            ]
            .concat(),
        );
        let tracks = elem(0x1654_AE6B, &[vp9_track, audio_track].concat());

        let make_video_kf = |rel_ms: i16| {
            let mut body = Vec::with_capacity(12);
            body.push(0x81); // track 1
            body.extend_from_slice(&rel_ms.to_be_bytes());
            body.push(0x80); // keyframe
            body.extend_from_slice(&[0x82, 0x49, 0x83, 0x42, 0x00, 0x01]);
            elem(0xA3, &body)
        };
        let make_audio_pkt = |rel_ms: i16, payload_len: usize, tag: u8| {
            let mut body = Vec::with_capacity(4 + payload_len);
            body.push(0x82); // track 2
            body.extend_from_slice(&rel_ms.to_be_bytes());
            body.push(0x80);
            body.resize(4 + payload_len, tag);
            elem(0xA3, &body)
        };

        // Cluster 0 at 0 ms, Cluster 1 at 3000 ms with four 512-byte audio
        // packets (2048 B total) interleaved ahead of the 3000 ms video keyframe.
        let cluster0 = elem(
            0x1F43_B675,
            &[elem_uint(0xE7, 0), make_video_kf(0)].concat(),
        );
        let cluster1 = elem(
            0x1F43_B675,
            &[
                elem_uint(0xE7, 3000),
                make_audio_pkt(0, 512, 0x11),
                make_audio_pkt(20, 512, 0x22),
                make_audio_pkt(40, 512, 0x33),
                make_audio_pkt(60, 512, 0x44),
                make_video_kf(0),
            ]
            .concat(),
        );

        let build_cues = |c0: u32, c1: u32| {
            let mk_cp = |time_ms: u64, off: u32| {
                elem(
                    0xBB,
                    &[
                        elem_uint(0xB3, time_ms),
                        elem(
                            0xB7,
                            &[elem_uint(0xF7, 1), elem(0xF1, &off.to_be_bytes())].concat(),
                        ),
                    ]
                    .concat(),
                )
            };
            elem(0x1C53_BB6B, &[mk_cp(0, c0), mk_cp(3000, c1)].concat())
        };
        let cues_len = build_cues(0, 0).len();
        let c0 = (info.len() + tracks.len() + cues_len) as u32;
        let c1 = c0 + cluster0.len() as u32;
        let cues = build_cues(c0, c1);
        assert_eq!(cues.len(), cues_len);

        let segment = elem(
            0x1853_8067,
            &[info, tracks, cues, cluster0, cluster1].concat(),
        );
        let mkv_bytes = [ebml_hdr, segment].concat();

        let ctx = RuntimeContext::new();

        // Tight 1024-byte cap: 4 x 512 B interleaved audio packets exceed the
        // peek-queue byte cap, so verification must drop `buffered` and fall
        // back cleanly to `SeekPrecision::KeyFrame`.
        let (mut dmx_tight, _) = open_mkv_enriched_with_verify_byte_cap(
            Box::new(Cursor::new(mkv_bytes.clone())),
            &ctx.codecs,
            1024,
        )
        .expect("open tight");
        let video_idx = dmx_tight
            .streams()
            .iter()
            .find(|s| s.params.media_type == MediaType::Video)
            .unwrap()
            .index;
        let landed_tight = dmx_tight.seek_to(video_idx, 3500).expect("seek tight");
        assert_eq!(landed_tight, 3000);
        assert!(
            dmx_tight.buffered.is_empty(),
            "byte-cap overflow must drop peek buffer and fall back to KeyFrame precision"
        );
        let pkt_tight = loop {
            let p = dmx_tight.next_packet().expect("next packet tight");
            if p.stream_index == video_idx {
                break p;
            }
        };
        assert_eq!(pkt_tight.pts, Some(3000));
        assert!(pkt_tight.flags.keyframe);

        // Generous 4096-byte cap: verification fits within the byte cap and
        // stays on `SeekPrecision::Index`, retaining all 4 buffered audio
        // packets plus the video keyframe for FIFO replay.
        let (mut dmx_wide, _) = open_mkv_enriched_with_verify_byte_cap(
            Box::new(Cursor::new(mkv_bytes)),
            &ctx.codecs,
            4096,
        )
        .expect("open wide");
        let landed_wide = dmx_wide.seek_to(video_idx, 3500).expect("seek wide");
        assert_eq!(landed_wide, 3000);
        assert_eq!(
            dmx_wide.buffered.len(),
            5,
            "valid cue under byte cap must retain 4 audio packets + 1 video keyframe without fallback"
        );
        let mut audio_seen = 0usize;
        let pkt_wide = loop {
            let p = dmx_wide.next_packet().expect("next packet wide");
            if p.stream_index == video_idx {
                break p;
            }
            audio_seen += 1;
        };
        assert_eq!(audio_seen, 4, "valid buffered audio packets must replay in FIFO order");
        assert_eq!(pkt_wide.pts, Some(3000));
        assert!(pkt_wide.flags.keyframe);
    }
}
