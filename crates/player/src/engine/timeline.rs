//! Normalize non-zero broadcast timelines onto a zero-based playback axis.
//!
//! Live MPEG-TS relays and broadcast/Blu-ray `.ts`/`.m2ts` captures carry
//! running 33-bit 90 kHz PTS/DTS values (for example `4_515_120_180` =
//! `50_168.002 s` = 13h 56m). The player's `MasterClock` begins at `0 s`,
//! `MpegTsDemuxer::duration_micros()` reports relative duration (`last_pcr -
//! first_pcr`), and sinks pace against `MasterClock`. Without rebasing,
//! realtime audio preroll and video presentation wait hours for `MasterClock`
//! to catch up to the raw broadcast PTS and user seeks against `0..duration`
//! clamp to the start of the stream.
//!
//! [`wrap`] inspects opening audio/video packets lazily on the first
//! `next_packet()` or `seek_to()` call:
//! - Normal zero-based files, negative audio priming timestamps, and late-
//!   starting secondary tracks hit the fast path on the first packet and pass
//!   through untouched with zero extra reads.
//! - Finite/seekable files with a small container mux delay (such as FFmpeg's
//!   default `~1.4 s` MPEG-TS `muxdelay`, below `SEEKABLE_REBASE_THRESHOLD_SECS`)
//!   also pass through untouched.
//! - Unbounded/live streams starting at or above `LIVE_REBASE_THRESHOLD_SECS`
//!   and finite/seekable streams starting at or above
//!   `SEEKABLE_REBASE_THRESHOLD_SECS` subtract a single stream-wide `origin`
//!   (the earliest opening audio/video timestamp) from every packet's `pts`
//!   and `dts` across all streams (audio, video, and subtitles) and translate
//!   `seek_to` targets and return values by `+origin` / `-origin`.

use std::collections::{HashMap, VecDeque};

use oxideav_core::{
    AttachedPicture, Attachment, Chapter, Demuxer, Error, MediaType, Packet, PacketMetadata,
    Result, StreamInfo, TimeBase,
};

/// Unbounded/live streams starting at or above 0.5 s rebase to 0 s so they
/// begin immediately without stalling on broadcast PTS or muxdelay.
const LIVE_REBASE_THRESHOLD_SECS: f64 = 0.5;

/// Finite/seekable streams starting at or above 3.0 s rebase to 0 s (below
/// `READY_TIMEOUT = 5 s` and well above FFmpeg's default `~1.4 s` MPEG-TS
/// muxdelay so finite container fixtures keep exact container timestamps).
const SEEKABLE_REBASE_THRESHOLD_SECS: f64 = 3.0;

/// Bounds on the opening peek window while collecting the earliest timestamp
/// across active audio and video streams.
const MAX_PEEK_PACKETS: usize = 128;
const MAX_PEEK_BYTES: usize = 4 * 1024 * 1024;
const MAX_PEEK_SPAN_SECS: f64 = 1.5;
const MAX_UNTIMED_AV_PACKETS: usize = 16;

/// Wraps a demuxer so streams with non-zero broadcast timelines are normalized
/// to start at `0 s` while zero-based streams pass through untouched.
pub(super) fn wrap(inner: Box<dyn Demuxer>) -> Box<dyn Demuxer> {
    let streams = inner.streams();
    let has_duration =
        inner.duration_micros().is_some() || streams.iter().any(|s| s.duration.is_some());
    let threshold_secs = if has_duration {
        SEEKABLE_REBASE_THRESHOLD_SECS
    } else {
        LIVE_REBASE_THRESHOLD_SECS
    };

    let mut all_av = Vec::new();
    let mut stream_time_bases = HashMap::with_capacity(streams.len());
    for s in streams {
        stream_time_bases.insert(s.index, s.time_base);
        if matches!(s.params.media_type, MediaType::Video | MediaType::Audio) {
            all_av.push(s.index);
        }
    }

    // Subtitle-only / data-only streams must never be rebased (a standalone
    // subtitle file's first cue legitimately starts seconds into playback).
    let state = if all_av.is_empty() {
        OriginState::Passthrough
    } else {
        OriginState::Undecided
    };

    Box::new(TimelineDemuxer {
        inner,
        threshold_secs,
        expected_av: all_av.clone(),
        all_av,
        stream_time_bases,
        state,
        buffered: VecDeque::new(),
        pending_eof: false,
        pending_err: None,
        last_metadata: PacketMetadata::default(),
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Origin {
    ticks: i64,
    time_base: TimeBase,
}

impl Origin {
    fn seconds(self) -> f64 {
        self.time_base.seconds_of(self.ticks)
    }

    /// True when `self` represents an earlier instant than `other`.
    fn is_earlier_than(self, other: Origin) -> bool {
        if self.time_base == other.time_base {
            return self.ticks < other.ticks;
        }
        // Compare ticks_a * (num_a / den_a) < ticks_b * (num_b / den_b)
        // <=> ticks_a * num_a * den_b < ticks_b * num_b * den_a (positive dens).
        let lhs = i128::from(self.ticks)
            .checked_mul(i128::from(self.time_base.num()))
            .and_then(|v| v.checked_mul(i128::from(other.time_base.den())));
        let rhs = i128::from(other.ticks)
            .checked_mul(i128::from(other.time_base.num()))
            .and_then(|v| v.checked_mul(i128::from(self.time_base.den())));
        match (lhs, rhs) {
            (Some(a), Some(b)) => a < b,
            _ => self.seconds() < other.seconds(),
        }
    }

    /// Converts this origin into `dst` ticks, preserving exact identity when
    /// time bases match and truncating toward zero otherwise so positive
    /// timestamps do not round below zero.
    fn in_time_base(self, dst: TimeBase) -> Option<i64> {
        if !self.time_base.is_valid() || !dst.is_valid() {
            return None;
        }
        if self.time_base == dst {
            return Some(self.ticks);
        }
        let num = i128::from(self.ticks)
            .checked_mul(i128::from(self.time_base.num()))?
            .checked_mul(i128::from(dst.den()))?;
        let den = i128::from(self.time_base.den()).checked_mul(i128::from(dst.num()))?;
        if den == 0 {
            return None;
        }
        i64::try_from(num / den).ok()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OriginState {
    Undecided,
    Passthrough,
    Rebased { origin: Origin },
}

struct TimelineDemuxer {
    inner: Box<dyn Demuxer>,
    threshold_secs: f64,
    all_av: Vec<u32>,
    expected_av: Vec<u32>,
    stream_time_bases: HashMap<u32, TimeBase>,
    state: OriginState,
    buffered: VecDeque<(Packet, PacketMetadata)>,
    pending_eof: bool,
    pending_err: Option<Error>,
    last_metadata: PacketMetadata,
}

impl TimelineDemuxer {
    fn resolve_origin(&mut self) {
        if self.state != OriginState::Undecided {
            return;
        }
        if self.expected_av.is_empty() {
            self.state = OriginState::Passthrough;
            return;
        }

        let mut seen_av: Vec<u32> = Vec::with_capacity(self.expected_av.len());
        let mut min_av: Option<Origin> = None;
        let mut max_av_secs: Option<f64> = None;
        let mut buffered_bytes = 0usize;
        let mut untimed_av = 0usize;

        loop {
            match self.inner.next_packet() {
                Ok(pkt) => {
                    let meta = self.inner.packet_metadata();
                    let is_av = self.all_av.contains(&pkt.stream_index);
                    if is_av {
                        if let Some(ticks) = pkt.pts.or(pkt.dts)
                            && pkt.time_base.is_valid()
                        {
                            let secs = pkt.time_base.seconds_of(ticks);
                            if secs < self.threshold_secs {
                                self.buffered.push_back((pkt, meta));
                                self.state = OriginState::Passthrough;
                                return;
                            }
                            let candidate = Origin {
                                ticks,
                                time_base: pkt.time_base,
                            };
                            min_av = Some(match min_av {
                                Some(cur) if !candidate.is_earlier_than(cur) => cur,
                                _ => candidate,
                            });
                            max_av_secs = Some(max_av_secs.map_or(secs, |m| m.max(secs)));
                            if !seen_av.contains(&pkt.stream_index) {
                                seen_av.push(pkt.stream_index);
                            }
                        } else {
                            untimed_av += 1;
                        }
                    }

                    buffered_bytes = buffered_bytes.saturating_add(pkt.data.len());
                    self.buffered.push_back((pkt, meta));

                    if min_av.is_none() && untimed_av >= MAX_UNTIMED_AV_PACKETS {
                        break;
                    }
                    let all_expected_seen =
                        self.expected_av.iter().all(|idx| seen_av.contains(idx));
                    let span_exceeded = match (min_av, max_av_secs) {
                        (Some(min), Some(max_s)) => max_s - min.seconds() >= MAX_PEEK_SPAN_SECS,
                        _ => false,
                    };
                    if all_expected_seen
                        || self.buffered.len() >= MAX_PEEK_PACKETS
                        || buffered_bytes >= MAX_PEEK_BYTES
                        || span_exceeded
                    {
                        break;
                    }
                }
                Err(Error::Eof) => {
                    self.pending_eof = true;
                    break;
                }
                Err(err) => {
                    self.pending_err = Some(err);
                    break;
                }
            }
        }

        if let Some(origin) = min_av
            && origin.seconds() >= self.threshold_secs
        {
            self.state = OriginState::Rebased { origin };
            for (pkt, _) in &mut self.buffered {
                rebase_packet(pkt, origin);
            }
        } else {
            self.state = OriginState::Passthrough;
        }
    }

    fn time_base_for(&self, stream_index: u32) -> Option<TimeBase> {
        self.stream_time_bases
            .get(&stream_index)
            .copied()
            .or_else(|| {
                self.inner
                    .streams()
                    .iter()
                    .find(|s| s.index == stream_index)
                    .map(|s| s.time_base)
            })
    }
}

fn rebase_packet(pkt: &mut Packet, origin: Origin) {
    let Some(offset) = origin.in_time_base(pkt.time_base) else {
        return;
    };
    if let Some(pts) = pkt.pts {
        pkt.pts = Some(pts.saturating_sub(offset));
    }
    if let Some(dts) = pkt.dts {
        pkt.dts = Some(dts.saturating_sub(offset));
    }
}

impl Demuxer for TimelineDemuxer {
    fn format_name(&self) -> &str {
        self.inner.format_name()
    }

    fn streams(&self) -> &[StreamInfo] {
        self.inner.streams()
    }

    fn next_packet(&mut self) -> Result<Packet> {
        if self.state == OriginState::Undecided {
            self.resolve_origin();
        }
        if let Some((pkt, meta)) = self.buffered.pop_front() {
            self.last_metadata = meta;
            return Ok(pkt);
        }
        if let Some(err) = self.pending_err.take() {
            return Err(err);
        }
        if self.pending_eof {
            return Err(Error::Eof);
        }
        let mut pkt = self.inner.next_packet()?;
        self.last_metadata = self.inner.packet_metadata();
        if let OriginState::Rebased { origin } = self.state {
            rebase_packet(&mut pkt, origin);
        }
        Ok(pkt)
    }

    fn packet_metadata(&self) -> PacketMetadata {
        self.last_metadata.clone()
    }

    fn set_active_streams(&mut self, indices: &[u32]) {
        if self.state == OriginState::Undecided {
            self.expected_av = self
                .all_av
                .iter()
                .copied()
                .filter(|idx| indices.contains(idx))
                .collect();
        }
        self.inner.set_active_streams(indices);
    }

    fn seek_to(&mut self, stream_index: u32, pts: i64) -> Result<i64> {
        if self.state == OriginState::Undecided {
            self.resolve_origin();
        }
        self.buffered.clear();
        self.pending_eof = false;
        self.pending_err = None;
        self.last_metadata = PacketMetadata::default();

        match self.state {
            OriginState::Rebased { origin } => {
                let offset = self
                    .time_base_for(stream_index)
                    .and_then(|tb| origin.in_time_base(tb))
                    .unwrap_or(0);
                let raw_target = pts.saturating_add(offset);
                let landed = self.inner.seek_to(stream_index, raw_target)?;
                Ok(landed.saturating_sub(offset))
            }
            OriginState::Passthrough | OriginState::Undecided => {
                self.inner.seek_to(stream_index, pts)
            }
        }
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
    use oxideav_core::{CodecId, CodecParameters};

    struct FakeDemuxer {
        streams: Vec<StreamInfo>,
        packets: Vec<(Packet, PacketMetadata)>,
        cursor: usize,
        duration_us: Option<i64>,
        last_meta: PacketMetadata,
        last_seek: Option<(u32, i64)>,
        reads: usize,
    }

    impl FakeDemuxer {
        fn new(
            streams: Vec<StreamInfo>,
            packets: Vec<(Packet, PacketMetadata)>,
            duration_us: Option<i64>,
        ) -> Self {
            Self {
                streams,
                packets,
                cursor: 0,
                duration_us,
                last_meta: PacketMetadata::default(),
                last_seek: None,
                reads: 0,
            }
        }
    }

    impl Demuxer for FakeDemuxer {
        fn format_name(&self) -> &str {
            "mpegts"
        }

        fn streams(&self) -> &[StreamInfo] {
            &self.streams
        }

        fn next_packet(&mut self) -> Result<Packet> {
            if self.cursor >= self.packets.len() {
                return Err(Error::Eof);
            }
            self.reads += 1;
            let (pkt, meta) = self.packets[self.cursor].clone();
            self.cursor += 1;
            self.last_meta = meta;
            Ok(pkt)
        }

        fn packet_metadata(&self) -> PacketMetadata {
            self.last_meta.clone()
        }

        fn seek_to(&mut self, stream_index: u32, pts: i64) -> Result<i64> {
            self.last_seek = Some((stream_index, pts));
            let pos = self
                .packets
                .iter()
                .position(|(p, _)| p.stream_index == stream_index && p.pts.unwrap_or(0) >= pts)
                .unwrap_or(self.packets.len());
            self.cursor = pos;
            Ok(self
                .packets
                .get(pos)
                .and_then(|(p, _)| p.pts)
                .unwrap_or(pts))
        }

        fn duration_micros(&self) -> Option<i64> {
            self.duration_us
        }
    }

    fn video_stream(index: u32, tb: TimeBase) -> StreamInfo {
        StreamInfo {
            index,
            time_base: tb,
            duration: None,
            start_time: None,
            params: CodecParameters::video(CodecId::new("h264")),
        }
    }

    fn audio_stream(index: u32, tb: TimeBase) -> StreamInfo {
        StreamInfo {
            index,
            time_base: tb,
            duration: None,
            start_time: None,
            params: CodecParameters::audio(CodecId::new("aac")),
        }
    }

    fn sub_stream(index: u32, tb: TimeBase) -> StreamInfo {
        StreamInfo {
            index,
            time_base: tb,
            duration: None,
            start_time: None,
            params: CodecParameters::subtitle(CodecId::new("dvbsub")),
        }
    }

    fn pkt(
        stream: u32,
        tb: TimeBase,
        pts: Option<i64>,
        dts: Option<i64>,
        key: bool,
    ) -> (Packet, PacketMetadata) {
        let mut p = Packet::new(stream, tb, vec![0xAA; 16]);
        p.pts = pts;
        p.dts = dts;
        let mut m = PacketMetadata::default();
        m.container_keyframe = key;
        (p, m)
    }

    #[test]
    fn zero_based_and_negative_priming_streams_pass_through_untouched() {
        let tb = TimeBase::new(1, 48_000);
        let raw = FakeDemuxer::new(
            vec![audio_stream(0, tb)],
            vec![
                pkt(0, tb, Some(-2220), Some(-2220), true),
                pkt(0, tb, Some(-1196), Some(-1196), false),
                pkt(0, tb, Some(0), Some(0), false),
            ],
            None,
        );
        let mut d = wrap(Box::new(raw));
        let p0 = d.next_packet().unwrap();
        assert_eq!(p0.pts, Some(-2220));
        assert!(d.packet_metadata().container_keyframe);
        let p1 = d.next_packet().unwrap();
        assert_eq!(p1.pts, Some(-1196));
        assert!(!d.packet_metadata().container_keyframe);
        let p2 = d.next_packet().unwrap();
        assert_eq!(p2.pts, Some(0));
    }

    #[test]
    fn late_starting_audio_does_not_trigger_rebase_even_if_audio_arrives_first() {
        let tb = TimeBase::new(1, 1000);
        let raw = FakeDemuxer::new(
            vec![video_stream(0, tb), audio_stream(1, tb)],
            vec![
                pkt(1, tb, Some(650), Some(650), true),
                pkt(0, tb, Some(0), Some(0), true),
                pkt(0, tb, Some(40), Some(40), false),
            ],
            None,
        );
        let mut d = wrap(Box::new(raw));
        let p0 = d.next_packet().unwrap();
        assert_eq!((p0.stream_index, p0.pts), (1, Some(650)));
        let p1 = d.next_packet().unwrap();
        assert_eq!((p1.stream_index, p1.pts), (0, Some(0)));
        let p2 = d.next_packet().unwrap();
        assert_eq!((p2.stream_index, p2.pts), (0, Some(40)));
    }

    #[test]
    fn seekable_small_muxdelay_passes_through_while_live_muxdelay_rebases() {
        let tb = TimeBase::new(1, 90_000);
        let first = 133_200; // 1.48 s (FFmpeg default mpegts muxdelay)

        // Finite/seekable: stays untouched (< 3.0 s threshold).
        let seekable = FakeDemuxer::new(
            vec![video_stream(0, tb)],
            vec![pkt(0, tb, Some(first), Some(first - 3600), true)],
            Some(8_000_000),
        );
        let mut d = wrap(Box::new(seekable));
        let p = d.next_packet().unwrap();
        assert_eq!(p.pts, Some(first));
        assert_eq!(p.dts, Some(first - 3600));

        // Live/unbounded: rebases to 0 (>= 0.5 s threshold).
        let live = FakeDemuxer::new(
            vec![video_stream(0, tb)],
            vec![pkt(0, tb, Some(first), Some(first - 3600), true)],
            None,
        );
        let mut d_live = wrap(Box::new(live));
        let p_live = d_live.next_packet().unwrap();
        assert_eq!(p_live.pts, Some(0));
        assert_eq!(p_live.dts, Some(-3600));
    }

    #[test]
    fn live_broadcast_ts_rebases_all_streams_from_earliest_av_and_preserves_metadata() {
        let tb = TimeBase::new(1, 90_000);
        let base: i64 = 4_515_120_180; // 50,168.002 s
        let audio0 = base - 1_980; // audio 22 ms earlier than video
        let raw = FakeDemuxer::new(
            vec![video_stream(0, tb), audio_stream(1, tb), sub_stream(2, tb)],
            vec![
                pkt(0, tb, Some(base), Some(base - 3_600), true),
                pkt(1, tb, Some(audio0), Some(audio0), false),
                pkt(2, tb, Some(base + 90_000), Some(base + 90_000), false),
                // Wrap-extended 64-bit timestamp past 2^33 stays monotonic after rebase.
                pkt(
                    0,
                    tb,
                    Some(base + 4_500_000_000),
                    Some(base + 4_500_000_000),
                    false,
                ),
            ],
            None,
        );
        let mut d = wrap(Box::new(raw));
        let p0 = d.next_packet().unwrap();
        assert_eq!(
            (p0.stream_index, p0.pts, p0.dts),
            (0, Some(1_980), Some(-1_620))
        );
        assert!(d.packet_metadata().container_keyframe);

        let p1 = d.next_packet().unwrap();
        assert_eq!((p1.stream_index, p1.pts, p1.dts), (1, Some(0), Some(0)));
        assert!(!d.packet_metadata().container_keyframe);

        let p2 = d.next_packet().unwrap();
        assert_eq!((p2.stream_index, p2.pts), (2, Some(91_980)));

        let p3 = d.next_packet().unwrap();
        assert_eq!(p3.pts, Some(4_500_001_980));
    }

    #[test]
    fn seekable_broadcast_translates_seek_both_before_and_after_first_read() {
        let tb = TimeBase::new(1, 90_000);
        let base: i64 = 4_515_120_180;
        let packets = vec![
            pkt(0, tb, Some(base), Some(base), true),
            pkt(1, tb, Some(base), Some(base), true),
            pkt(0, tb, Some(base + 180_000), Some(base + 180_000), true), // +2.0 s
            pkt(0, tb, Some(base + 270_000), Some(base + 270_000), false), // +3.0 s
        ];

        // Seek BEFORE first next_packet():
        let raw = FakeDemuxer::new(
            vec![video_stream(0, tb), audio_stream(1, tb)],
            packets.clone(),
            Some(4_000_000),
        );
        let mut d = wrap(Box::new(raw));
        let landed = d.seek_to(0, 180_000).unwrap();
        assert_eq!(landed, 180_000);
        let p = d.next_packet().unwrap();
        assert_eq!(p.pts, Some(180_000));

        // Seek back to 0 AFTER reading:
        let landed0 = d.seek_to(0, 0).unwrap();
        assert_eq!(landed0, 0);
        let p0 = d.next_packet().unwrap();
        assert_eq!(p0.pts, Some(0));
    }

    #[test]
    fn subtitle_only_stream_is_never_rebased() {
        let tb = TimeBase::new(1, 90_000);
        let raw = FakeDemuxer::new(
            vec![sub_stream(0, tb)],
            vec![pkt(0, tb, Some(900_000), Some(900_000), true)], // 10.0 s
            None,
        );
        let mut d = wrap(Box::new(raw));
        let p = d.next_packet().unwrap();
        assert_eq!(p.pts, Some(900_000));
    }

    #[test]
    fn mixed_time_bases_rebase_cleanly() {
        let v_tb = TimeBase::new(1, 90_000);
        let a_tb = TimeBase::new(1, 48_000);
        let raw = FakeDemuxer::new(
            vec![video_stream(0, v_tb), audio_stream(1, a_tb)],
            vec![
                pkt(0, v_tb, Some(9_000_000), Some(9_000_000), true), // 100.0 s
                pkt(1, a_tb, Some(4_800_000), Some(4_800_000), true), // 100.0 s
                pkt(1, a_tb, Some(4_848_000), Some(4_848_000), false), // 101.0 s
            ],
            None,
        );
        let mut d = wrap(Box::new(raw));
        assert_eq!(d.next_packet().unwrap().pts, Some(0));
        assert_eq!(d.next_packet().unwrap().pts, Some(0));
        assert_eq!(d.next_packet().unwrap().pts, Some(48_000));
    }
}
