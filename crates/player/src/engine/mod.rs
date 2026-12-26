use std::collections::VecDeque;
use std::hash::{Hash, Hasher};
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use audio_trim::{Pcm, Trimmer};
use parking_lot::{Condvar, Mutex, MutexGuard};

use oxideav_core::{
    ChannelLayout, CodecParameters, Decoder, Demuxer, Frame, MediaType, Packet, PacketMetadata, ProbeData, RuntimeContext,
    OutputParamsWatch, SampleFormat, StreamInfo, TimeBase, VideoFrame, PROBE_SCORE_EXTENSION,
};

mod aspect;
mod captions;
mod entry;
mod decode_order;
pub(crate) mod time;
mod timeline;
pub mod mkv_meta;
pub use captions::{CAPTIONS_608, CAPTIONS_708};
use time::{MAX_MEDIA_DURATION, PresentFrom, nonneg_secs_to_duration, ticks_to_duration};

use std::task::Poll;
use crate::backend::{
    AudioOutputMode, AudioSink, Backend, Clock, FrameDecision, FrameRateMode, PcmFormat,
    PcmSlice, PictureReady, PreparedFrameId, ProducerId, SinkError, VideoControl, VideoError,
    VideoMode, VideoRequest, VideoSink, VideoTarget,
};
use crate::clock::MasterClock;
use crate::headless::find_headless;
use crate::source::{
    open_source, open_source_for_player, ByteSource, FirstByteTimeouts, ReadAheadSource, SourceMonitor,
};
use crate::subs::{run_subtitle_loop, SubtitlePipeline};

mod transport;
use transport::{Due, Live, Pipe, Preroll, Transport};

#[cfg(test)]
mod subtitle_tests;

#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("unsupported container: {0}")]
    UnsupportedContainer(String),
    #[error("failed to open demuxer: {0}")]
    Demuxer(String),
    #[error("other error: {0}")]
    Other(String),
}

#[derive(Clone, Debug)]
pub struct PlayerOptions {
    pub audio: Option<u32>,
    pub video: Option<u32>,
    pub subtitle: Option<u32>,
    pub realtime: bool,
    /// Optional wait for the first HTTP payload; ordinary sources use normal timeouts.
    pub first_byte_timeouts: Option<FirstByteTimeouts>,
    /// Local user-selected SF2 bank for MIDI. `None` makes MIDI report
    /// "needs a SoundFont". No bank is bundled or downloaded.
    pub soundfont: Option<PathBuf>,
    /// Runtime font discovery; a fixed directory disables OS fallback.
    pub fonts: subs_render::FontOptions,
    /// Audio output precision, multichannel, and bitstream passthrough routing.
    pub audio_mode: AudioOutputMode,
    /// Display refresh-rate matching policy (Dune-style AFR).
    pub frame_rate_mode: FrameRateMode,
    /// Reconstructs true 12-bit Dolby Vision Profile 7 FEL (`BL` + `NAL_UNSPEC63` `EL` +
    /// 3-channel MMR + Lanczos-3 2× upsampling + NLQ residual) via dual software HEVC
    /// decoders, surpassing FFmpeg `libavcodec`'s 10-bit BL-only decode.
    pub prefer_fel_12bit: bool,
    /// Uses the 128-tap 4-term Blackman-Harris 64-bit `f64` linear-phase ultrasonic DSD
    /// filter (`>95 dB` stopband attenuation above 28 kHz) instead of 48-tap `dsd2pcm`.
    pub steep_dsd_filter: bool,
}

impl Default for PlayerOptions {
    fn default() -> Self {
        Self {
            audio: None,
            video: None,
            subtitle: None,
            realtime: true,
            first_byte_timeouts: None,
            soundfont: None,
            fonts: subs_render::FontOptions::default(),
            audio_mode: AudioOutputMode::Auto,
            frame_rate_mode: FrameRateMode::Seamless,
            prefer_fel_12bit: false,
            steep_dsd_filter: false,
        }
    }
}

pub enum Event {
    Changed,
    Ended,
    Error(String),
}

#[derive(Clone, Debug, Default)]
pub struct State {
    pub position: Duration,
    pub duration: Option<Duration>,
    pub playing: bool,
    pub buffering: bool,
    pub ended: bool,
    pub error: Option<String>,
    pub tracks: Vec<Track>,
    pub chapters: Vec<crate::cue::Chapter>,
    pub audio: Option<u32>,
    pub video: Option<u32>,
    pub subtitle: Option<u32>,
    pub video_size: Option<(u32, u32)>,
    /// One pixel's width over its height, `(h, v)`, when not square: the
    /// picture shows `video_size.0 * h / v` wide. From the codec's headers,
    /// which may arrive with the first packets, after `video_size`.
    pub video_pixel_aspect: Option<(u32, u32)>,
    pub video_fps: Option<f64>,
    pub video_decoder: Option<String>,
    /// Dynamic-range signal summary (`"Dolby Vision P7 FEL (12-bit)"`, `"Dolby Vision P8.1"`, `"HDR10+"`, `"HDR10"`, `"HLG"`, `"SDR"`).
    pub video_dynamic_range: Option<String>,
    /// Decoded or bitstream active bit depth (`8`, `10`, `12`, `16`).
    pub video_bit_depth: Option<u8>,
    /// Chroma subsampling (`"4:2:0"`, `"4:2:2"`, `"4:4:4"`).
    pub video_chroma: Option<String>,
    /// Active audio sink transport & precision (`"Passthrough · TRUEHD (48.0 kHz)"`, `"PCM · 24-bit 96.0 kHz · 7.1"`).
    pub audio_output: Option<String>,
    pub dropped_frames: u64,
    /// Trim work lost to input limits. Playback continues with untrimmed
    /// samples; this is not an audio decoder error.
    pub audio_trim_fallbacks: audio_trim::Fallbacks,
}

#[derive(Clone, Debug)]
pub struct Track {
    pub stream: u32,
    pub kind: TrackKind,
    pub codec: String,
    pub language: Option<String>,
    pub title: Option<String>,
    pub default: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackKind {
    Audio,
    Video,
    Subtitle,
}

/// Queue bounds: duration paces normal playback; bytes also bound priming,
/// when nonvideo must wait for a reordered picture without blocking input.
/// `tests/headless.rs` `far_future_final_timestamp_does_not_hold_the_end`
/// bounds a held end by this horizon: change both together.
const QUEUE_MAX_SECS: f64 = 5.0;
pub(super) const VIDEO_MAX_BYTES: usize = 64 * 1024 * 1024;
const AUDIO_MAX_BYTES: usize = 8 * 1024 * 1024;
const SUB_MAX_BYTES: usize = 1024 * 1024;

/// A broken platform decoder must fail visibly, not let audio run ahead
/// without a decoded picture. User pauses and waits for network bytes do
/// not count; other buffering does.
const READY_TIMEOUT: Duration = Duration::from_secs(5);

/// Threshold for aligning audio write timestamps handed to the sink. Container
/// stamps rounded to milliseconds, as remuxes of millisecond-timed files carry,
/// jitter by up to a millisecond around the frames' real positions; Apple's
/// renderer plays each write at its stamp, so they must be contiguous (Android
/// already plays writes back to back). This aligns what the sink sees, not the
/// engine's trims or seek cuts. 40 ms is GStreamer audiobasesink's default
/// alignment threshold.
const AUDIO_ALIGN_SECS: f64 = 0.040;

/// Side data travels with its packet, including across equal-PTS laces.
#[derive(Clone)]
pub(crate) struct QueuedPacket {
    pub(crate) packet: Packet,
    pub(crate) metadata: PacketMetadata,
}

#[derive(Default)]
pub(crate) struct PacketQueue {
    packets: VecDeque<QueuedPacket>,
    timestamps: VecDeque<i64>,
    bytes: usize,
}

impl PacketQueue {
    fn push_back(&mut self, packet: QueuedPacket) {
        self.bytes += packet_charge(&packet.packet, &packet.metadata);
        if let Some(ticks) = packet.packet.pts.or(packet.packet.dts) {
            self.timestamps.push_back(ticks);
        }
        self.packets.push_back(packet);
    }

    pub(crate) fn pop_front(&mut self) -> Option<QueuedPacket> {
        let packet = self.packets.pop_front()?;
        self.bytes -= packet_charge(&packet.packet, &packet.metadata);
        if packet.packet.pts.or(packet.packet.dts).is_some() {
            self.timestamps.pop_front();
        }
        Some(packet)
    }

    fn clear(&mut self) {
        self.packets.clear();
        self.timestamps.clear();
        self.bytes = 0;
    }
}

impl std::ops::Deref for PacketQueue {
    type Target = VecDeque<QueuedPacket>;

    fn deref(&self) -> &Self::Target {
        &self.packets
    }
}

/// One decoder lane. A lane owns its packet queue and wakes the demux loop
/// whenever it drains, so the demuxer never stalls behind a slow sink.
pub(crate) struct Lane {
    pub(crate) queue: Mutex<PacketQueue>,
    pub(crate) cv: Condvar,
    /// Seek generation the queued packets belong to; changed only with
    /// `queue` locked, when the demuxer empties the lane for a seek.
    pub(crate) seek_gen: AtomicU64,
    /// A pipeline thread drains the lane (see `Consumer`); changed only with
    /// `queue` locked. Without one, packets for the lane are dropped:
    /// queued, they would fill it and park the demuxer for good.
    consumed: AtomicBool,
    // VecDeque avoids O(N) memmove on 1200 Hz TrueHD packet pops.
}

/// What a pipeline got from its lane.
enum Pop {
    Packet(QueuedPacket),
    /// The demuxer's end marker.
    Eof,
    /// The lane holds packets of a seek the pipeline has not reset for, or
    /// the caller's `wake` condition turned true while it waited.
    Wake,
}

impl Lane {
    fn new() -> Arc<Lane> {
        Arc::new(Lane {
            queue: Mutex::new(PacketQueue::default()),
            cv: Condvar::new(),
            seek_gen: AtomicU64::new(0),
            consumed: AtomicBool::new(false),
        })
    }

    fn push(&self, packet: QueuedPacket) {
        let mut q = self.queue.lock();
        if !self.consumed.load(Ordering::SeqCst) {
            return;
        }
        q.push_back(packet);
        drop(q);
        self.cv.notify_one();
    }

    fn push_eof(&self) {
        let mut q = self.queue.lock();
        if !self.consumed.load(Ordering::SeqCst) {
            return;
        }
        q.push_eof_marker();
        drop(q);
        self.cv.notify_all();
    }

    /// Empties the lane for the demuxer's seek `generation`: what it queues
    /// next comes from the seek target.
    fn clear_for_seek(&self, generation: u64) {
        let mut q = self.queue.lock();
        q.clear();
        self.seek_gen.store(generation, Ordering::SeqCst);
        drop(q);
        self.cv.notify_all();
    }

    /// Media span (seconds between the first and last pts) and bytes queued.
    fn queued(&self, time_base: TimeBase) -> (f64, usize) {
        let q = self.queue.lock();
        let span = match (q.timestamps.front(), q.timestamps.back()) {
            (Some(&first), Some(&last)) => {
                (time_base.seconds_of(last) - time_base.seconds_of(first)).max(0.0)
            }
            _ => 0.0,
        };
        #[cfg(debug_assertions)]
        {
            let mut first = None;
            let mut last = None;
            let mut bytes = 0;
            for packet in q.iter() {
                if let Some(ticks) = packet.packet.pts.or(packet.packet.dts) {
                    let secs = time_base.seconds_of(ticks);
                    first.get_or_insert(secs);
                    last = Some(secs);
                }
                bytes += packet_charge(&packet.packet, &packet.metadata);
            }
            let scanned_span = match (first, last) {
                (Some(a), Some(b)) => (b - a).max(0.0),
                _ => 0.0,
            };
            debug_assert_eq!((span, q.bytes), (scanned_span, bytes), "packet queue accounting diverged");
        }
        (span, q.bytes)
    }


    /// The next packet or the end marker for seek generation `seen_seek`,
    /// waiting while there is none: packets queued before the demuxer
    /// applied that seek are never handed out, and `Wake` asks a pipeline
    /// that has not reset for the demuxer's newest seek to do so first. An
    /// empty lane short of its end starves the pipeline: `report(true)` when
    /// that starts and `report(false)` once a packet or the end arrives
    /// (`starved` carries the reported state across calls; both reports run
    /// with the lane unlocked). Also returns `Wake` as soon as `wake` holds
    /// while waiting.
    fn pop(
        &self,
        seen_seek: u64,
        demux_cv: &Condvar,
        wake: impl Fn() -> bool,
        starved: &mut bool,
        report: impl Fn(bool),
    ) -> Pop {
        let mut q = self.queue.lock();
        let popped = loop {
            let generation = self.seek_gen.load(Ordering::SeqCst);
            if generation > seen_seek {
                break Pop::Wake;
            }
            if wake() {
                break Pop::Wake;
            }
            let current = generation == seen_seek;
            match q.front() {
                Some(p) if current && p.packet.stream_index == u32::MAX => {
                    q.pop_front();
                    break Pop::Eof;
                }
                Some(_) if current => break Pop::Packet(q.pop_front().unwrap()),
                _ if !*starved => {
                    *starved = true;
                    MutexGuard::unlocked(&mut q, || report(true));
                }
                _ => {
                    demux_cv.notify_one();
                    self.cv.wait_for(&mut q, Duration::from_millis(100));
                }
            }
        };
        drop(q);
        if *starved && !matches!(popped, Pop::Wake) {
            *starved = false;
            report(false);
        }
        demux_cv.notify_one();
        popped
    }
}

/// Bytes charged for one packet in a queue or held buffer.
pub(super) fn packet_charge(packet: &Packet, metadata: &PacketMetadata) -> usize {
    let side_bytes = metadata.webvtt.as_ref().map_or(0, |m| {
        std::mem::size_of_val(m.as_ref()) + m.identifier.capacity() + m.settings.capacity()
    });
    std::mem::size_of::<QueuedPacket>() + packet.data.capacity() + side_bytes
}

/// Marks a lane as drained by one pipeline thread, from spawn until that
/// thread ends, however it ends: its stream has no decoder, the decoder gave
/// up, a selection switch retired it, it panicked, or it played to the end.
/// The lane then empties and queues nothing more, so the demuxer never waits
/// on a lane that nobody drains.
struct Consumer {
    lane: Arc<Lane>,
    demux_cv: Arc<Condvar>,
}

impl Consumer {
    fn new(lane: &Arc<Lane>, demux_cv: &Arc<Condvar>) -> Consumer {
        let q = lane.queue.lock();
        lane.consumed.store(true, Ordering::SeqCst);
        drop(q);
        Consumer {
            lane: Arc::clone(lane),
            demux_cv: Arc::clone(demux_cv),
        }
    }
}

impl Drop for Consumer {
    fn drop(&mut self) {
        let mut q = self.lane.queue.lock();
        self.lane.consumed.store(false, Ordering::SeqCst);
        q.clear();
        drop(q);
        // The demuxer may be waiting for this lane to make room or drain.
        self.demux_cv.notify_all();
    }
}

/// A running pipeline thread and the flag that retires it. A selection
/// switch retires the old thread, and waits for it, before the new one
/// starts: a lane has one consumer at a time, and nothing the old thread
/// still had in hand reaches a sink after the switch.
struct PipelineThread {
    handle: JoinHandle<()>,
    retired: Arc<AtomicBool>,
}

impl PipelineThread {
    /// Runs `body` on a new thread called `name`, handing it its retire flag.
    fn spawn(
        name: &str,
        body: impl FnOnce(Arc<AtomicBool>) + Send + 'static,
    ) -> std::io::Result<PipelineThread> {
        let retired = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&retired);
        let handle = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || body(flag))?;
        Ok(PipelineThread { handle, retired })
    }

    /// Marks the lane retired and wakes it wherever it waits (on its lane or
    /// the clock) without joining: the teardown wakes every survivor before
    /// its first join, so a stuck lane cannot delay retiring the others.
    fn retire_lane(&self, shared: &SharedState, lane: &Lane) {
        self.retired.store(true, Ordering::SeqCst);
        // Wake it wherever it waits: on its lane or on the clock.
        drop(lane.queue.lock());
        lane.cv.notify_all();
        shared.wake_clock_waiters();
    }

    /// Stops the thread without stopping the player, and waits for it.
    fn retire(self, shared: &SharedState, lane: &Lane) {
        self.retire_lane(shared, lane);
        self.join();
    }

    fn join(self) {
        let _ = self.handle.join();
    }
}

trait PushEof {
    fn push_eof_marker(&mut self);
}
impl PushEof for PacketQueue {
    fn push_eof_marker(&mut self) {
        // EOF marker: a packet with stream_index == u32::MAX.
        self.push_back(QueuedPacket {
            packet: Packet {
                stream_index: u32::MAX,
                time_base: TimeBase::new(1, 1000),
                pts: None,
                dts: None,
                duration: None,
                flags: Default::default(),
                data: Vec::new(),
            },
            metadata: PacketMetadata::default(),
        });
    }
}

/// End of `p` in seconds (pts, else dts, plus its duration).
fn packet_end_secs(p: &Packet) -> Option<f64> {
    if !p.time_base.is_valid() || !p.time_base.seconds_of(1).is_finite() {
        return None;
    }
    let start = p.pts.or(p.dts)?;
    let end = start.saturating_add(p.duration.unwrap_or(0).max(0));
    let secs = p.time_base.seconds_of(end);
    if !secs.is_finite() || secs < 0.0 || secs > time::MAX_MEDIA_DURATION.as_secs_f64() {
        return None;
    }
    Some(secs)
}

fn chapter_timestamp_to_duration(ts: oxideav_core::Timestamp) -> Option<Duration> {
    if ts.base.num() <= 0 || ts.base.den() <= 0 {
        return None;
    }
    if ts.value <= 0 {
        return Some(Duration::ZERO);
    }
    let nanos = ts.checked_rescale(TimeBase::NANOS)?.value;
    u64::try_from(nanos).ok().map(Duration::from_nanos)
}

fn fill_missing_chapter_ends(
    chapters: &mut [crate::cue::Chapter],
    total_duration: Option<Duration>,
) {
    for i in 0..chapters.len() {
        if chapters[i].end.is_some() {
            continue;
        }
        if let Some(next_start) = chapters.get(i + 1).map(|c| c.start) {
            if next_start >= chapters[i].start {
                chapters[i].end = Some(next_start);
            }
        } else if let Some(dur) = total_duration
            && dur >= chapters[i].start
        {
            chapters[i].end = Some(dur);
        }
    }
}

fn chapters_from_demuxer(
    raw: &[oxideav_core::Chapter],
    total_duration: Option<Duration>,
) -> Vec<crate::cue::Chapter> {
    let mut out = Vec::with_capacity(raw.len());
    for ch in raw {
        let Some(start) = chapter_timestamp_to_duration(ch.start) else {
            continue;
        };
        let end = chapter_timestamp_to_duration(ch.end).filter(|&end| end > start);
        let title = ch
            .title
            .as_deref()
            .map(|t| t.trim_matches(|c: char| c == '\0' || c.is_whitespace()))
            .filter(|t| !t.is_empty())
            .map(str::to_string);
        out.push(crate::cue::Chapter {
            title,
            performer: None,
            start,
            end,
        });
    }
    out.sort_by_key(|c| c.start);
    fill_missing_chapter_ends(&mut out, total_duration);
    out
}

struct SharedState {
    state: Mutex<State>,
    stopped: Arc<AtomicBool>,
    /// The playback failed (`set_error`); set with `state` locked. A stream
    /// error that leaves the rest playing does not count.
    failed: AtomicBool,
    /// A terminal audio-sink failure (device lost) deferred because a video
    /// lane was still playing. `retire_video` surfaces it when the last video
    /// lane goes, so the last-media-lane decision is coordinated with
    /// `audio_sink_failed` instead of racing it.
    audio_failure_deferred: AtomicBool,
    /// Paired with `state` for `Player::wait`.
    condvar: Condvar,
    on_event: Arc<dyn Fn(Event) + Send + Sync>,
    last_changed: Mutex<Instant>,
    /// The demuxer's source, for suspend/resume.
    source: Mutex<Option<SourceMonitor>>,
    /// Monotonic counter bumped by every `seek`. The demux loop applies the
    /// newest request; decoder threads compare their local copy against it to
    /// detect a seek they have not yet honoured.
    seek_gen: AtomicU64,
    /// Target of the latest `seek`; the demux loop applies it once per
    /// generation.
    pub(crate) seek_target: Mutex<Option<SeekTarget>>,
    /// Seek the demux loop has applied (`seek_to` returned): generation and
    /// target. Decoder threads read it to drop pre-target output.
    pub(crate) active_seek: Mutex<Option<Seek>>,
    /// The video packets before a seek's target its shown pictures do not
    /// predict from (`plan_seek_skips`).
    seek_skips: Mutex<SeekSkips>,
    /// The video pipeline decodes in software (`VideoSession::sw_decoder`),
    /// as of the latest packet it took: only then does `plan_seek_skips`
    /// read ahead.
    software_video: AtomicBool,
    /// Video wake latch for bounded non-blocking waits.
    pub(crate) video_wake: AtomicBool,
    /// When true, the video pipeline drains video packets paced against the
    /// master clock without requiring a video surface or holding the clock.
    background_audio: AtomicBool,
    /// Monotonic counter incremented on every `false -> true` transition of
    /// `background_audio` so `video_pump` never misses a rapid `true -> false`
    /// surface-recreation pulse (e.g. Android System PiP `surfaceDestroyed`
    /// followed within milliseconds by `surfaceCreated`).
    background_audio_epoch: AtomicU64,
    /// Selection written by `select_audio` / `select_subtitle`; the demux
    /// loop applies it (flush + respawn the pipeline) and mirrors `state`.
    wanted_audio: Mutex<AudioChoice>,
    wanted_video: Mutex<Option<u32>>,
    wanted_subtitle: Mutex<Option<u32>>,
    /// Bumped on every selection change; the demux loop compares to detect it.
    select_gen: AtomicU64,
    /// The playback has video or audio pipelines (playing or played out),
    /// as its selection stands: subtitles beside them end with the screen
    /// clear. Set by the demux thread whenever it starts or retires them.
    beside_media: AtomicBool,
    backend: Arc<dyn Backend>,
    /// The playback's clock (see `MasterClock`); `transport` decides when
    /// it runs.
    master: Arc<MasterClock>,
    /// The playback's audio output while no audio pipeline holds it: made
    /// before the video output (an Apple video layer joins the audio
    /// output's synchronizer) and kept across audio track switches, so the
    /// playback has one audio clock throughout.
    audio_sink: Mutex<Option<Box<dyn AudioSink>>>,
    /// Play/pause intent and the buffering hold; decides when the clock
    /// runs (see `transport`).
    transport: Mutex<Transport>,
    /// Paired with `transport`: notified whenever the clock's run state,
    /// position or the hold changes.
    transport_cv: Condvar,
    /// Lock-free mirror of `Transport::running`.
    running: AtomicBool,
    /// The playback's lanes, woken when the clock starts or stops so idle
    /// pipelines pause or resume their sinks.
    lanes: Mutex<Vec<Arc<Lane>>>,
    ctx: Arc<RuntimeContext>,
    soundfont: Option<PathBuf>,
    pub(crate) audio_mode: AudioOutputMode,
    pub(crate) frame_rate_mode: FrameRateMode,
    pub(crate) prefer_fel_12bit: bool,
    pub(crate) steep_dsd_filter: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum SeekOrigin {
    User,
    InternalRecovery {
        deadline: Instant,
    },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct SeekTarget {
    pub(crate) target: Duration,
    pub(crate) origin: SeekOrigin,
}

/// The video packets of seek generation `generation` its video pipeline
/// does not decode, by pts, sorted.
#[derive(Default)]
struct SeekSkips {
    generation: u64,
    pts: Vec<i64>,
}

impl SeekSkips {
    fn skips(&self, generation: u64, pts: i64) -> bool {
        self.generation == generation && self.pts.binary_search(&pts).is_ok()
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Seek {
    pub(crate) generation: u64,
    /// Target in seconds.
    pub(crate) target: f64,
    /// Where the video shows from, in seconds: the target, or later when the
    /// seek starts at a recovery point that recovers after it
    /// (`enter_video`).
    pub(crate) show_from: f64,
    pub(crate) origin: SeekOrigin,
}

/// The audio track asked for: the playback's default, or one the caller
/// chose (`None`: no audio). A switch of another kind keeps the default.
#[derive(Clone, Copy, Debug, PartialEq)]
enum AudioChoice {
    Default,
    Chosen(Option<u32>),
}

impl SharedState {
    /// The clock every sink of this playback follows: the audio output's
    /// clock while audio plays, else the free-running clock; either stands
    /// still while buffering or paused.
    fn sink_clock(&self) -> Arc<dyn Clock> {
        self.master.clone()
    }

    fn clamp_seek_target(&self, to: Duration) -> Duration {
        let limit = self
            .state
            .lock()
            .duration
            .filter(|d| !d.is_zero())
            .map_or(MAX_MEDIA_DURATION, |d| d.min(MAX_MEDIA_DURATION));
        to.min(limit)
    }

    /// Moves playback to `to`: the demux loop applies the newest request,
    /// and each pipeline starts over when it sees the generation change.
    fn request_seek(&self, to: Duration) {
        let to = self.clamp_seek_target(to);
        self.seek_clock(to);
        self.state.lock().position = to;
        notify_changed(self);
    }
}

enum MediaInput {
    Url(String),
    Custom {
        source: ReadAheadSource,
        extension_hint: Option<String>,
    },
}

pub struct Player {
    shared: Arc<SharedState>,
    /// Runs the playback: opens the source, owns the demuxer, and spawns and
    /// joins the pipeline threads.
    pipeline: Option<JoinHandle<()>>,
}

impl Player {
    pub fn open(
        url: &str,
        backend: Arc<dyn Backend>,
        ctx: Arc<RuntimeContext>,
        options: PlayerOptions,
        on_event: impl Fn(Event) + Send + Sync + 'static,
    ) -> Player {
        Self::open_inner(
            MediaInput::Url(url.to_string()),
            None,
            backend,
            ctx,
            options,
            Arc::new(on_event),
        )
    }

    /// Opens playback directly from a host-provided [`ByteSource`] (such as a
    /// `bare-rpc` IPC media session or an in-process store) with no loopback
    /// HTTP server. The source's [`SourceMonitor`] is registered before the
    /// pipeline thread starts, so dropping [`Player`] cancels any in-flight
    /// read immediately.
    pub fn open_source(
        source: Arc<dyn ByteSource>,
        backend: Arc<dyn Backend>,
        ctx: Arc<RuntimeContext>,
        options: PlayerOptions,
        on_event: impl Fn(Event) + Send + Sync + 'static,
    ) -> Player {
        let extension_hint = source
            .extension_hint()
            .map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase())
            .filter(|e| !e.is_empty());
        let read_ahead = ReadAheadSource::from_byte_source(source);
        let monitor = read_ahead.monitor();
        Self::open_inner(
            MediaInput::Custom {
                source: read_ahead,
                extension_hint,
            },
            Some(monitor),
            backend,
            ctx,
            options,
            Arc::new(on_event),
        )
    }

    fn open_inner(
        input: MediaInput,
        initial_monitor: Option<SourceMonitor>,
        backend: Arc<dyn Backend>,
        ctx: Arc<RuntimeContext>,
        options: PlayerOptions,
        on_event_arc: Arc<dyn Fn(Event) + Send + Sync>,
    ) -> Player {
        let backend = backend.player_scope().unwrap_or(backend);
        // Playing is the intent; the clock holds at the start (buffering)
        // until the first audio/video is ready.
        let initial_state = State {
            playing: true,
            buffering: true,
            ..State::default()
        };

        let stopped = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(SharedState {
            state: Mutex::new(initial_state),
            stopped,
            failed: AtomicBool::new(false),
            audio_failure_deferred: AtomicBool::new(false),
            condvar: Condvar::new(),
            on_event: on_event_arc,
            last_changed: Mutex::new(Instant::now() - Duration::from_secs(1)),
            source: Mutex::new(None),
            seek_gen: AtomicU64::new(0),
            seek_target: Mutex::new(None),
            active_seek: Mutex::new(None),
            seek_skips: Mutex::default(),
            software_video: AtomicBool::new(false),
            video_wake: AtomicBool::new(false),
            background_audio: AtomicBool::new(false),
            background_audio_epoch: AtomicU64::new(0),
            wanted_audio: Mutex::new(options.audio.map_or(AudioChoice::Default, |stream| AudioChoice::Chosen(Some(stream)))),
            wanted_video: Mutex::new(options.video),
            wanted_subtitle: Mutex::new(options.subtitle),
            select_gen: AtomicU64::new(1),
            beside_media: AtomicBool::new(false),
            backend,
            master: Arc::new(MasterClock::new()),
            audio_sink: Mutex::new(None),
            transport: Mutex::new(Transport::new()),
            transport_cv: Condvar::new(),
            running: AtomicBool::new(false),
            lanes: Mutex::new(Vec::new()),
            ctx,
            soundfont: options.soundfont.clone(),
            audio_mode: options.audio_mode,
            frame_rate_mode: options.frame_rate_mode,
            prefer_fel_12bit: options.prefer_fel_12bit,
            steep_dsd_filter: options.steep_dsd_filter,
        });

        if let Some(monitor) = initial_monitor {
            let weak: Weak<SharedState> = Arc::downgrade(&shared);
            monitor.on_starved(move |starved| {
                if let Some(shared) = weak.upgrade() {
                    shared.source_starved(starved);
                }
            });
            *shared.source.lock() = Some(monitor);
        }

        let shared_clone = Arc::clone(&shared);

        let pipeline = match std::thread::Builder::new()
            .name("peartube-player-pipeline".into())
            .spawn(move || {
                #[cfg(target_os = "macos")]
                crate::clock::pin_ecore();
                #[cfg(target_os = "ios")]
                crate::clock::request_qos(false);
                let shared_on_panic = Arc::clone(&shared_clone);
                if let Err(payload) = std::panic::catch_unwind(AssertUnwindSafe(move || {
                    run_player_pipeline(input, options, shared_clone);
                })) && !shared_on_panic.stopped.load(Ordering::SeqCst)
                {
                    set_error(
                        &shared_on_panic,
                        format!("player pipeline panicked: {}", panic_message(payload)),
                    );
                }
            }) {
            Ok(handle) => Some(handle),
            Err(e) => {
                set_error(&shared, format!("failed to spawn player pipeline thread: {e}"));
                None
            }
        };

        Player {
            shared,
            pipeline,
        }
    }

    /// The user's intent; the clock also waits for data while buffering.
    pub fn play(&self) {
        self.shared.set_paused(false);
        self.shared.state.lock().playing = true;
        notify_changed(&self.shared);
    }

    /// The user's intent: stays paused when buffering ends.
    pub fn pause(&self) {
        self.shared.set_paused(true);
        self.shared.state.lock().playing = false;
        notify_changed(&self.shared);
    }

    pub fn seek(&self, to: Duration) {
        self.shared.request_seek(to);
    }

    pub fn select_audio(&self, stream: Option<u32>) {
        *self.shared.wanted_audio.lock() = AudioChoice::Chosen(stream);
        self.shared.select_gen.fetch_add(1, Ordering::SeqCst);
        self.shared.condvar.notify_all();
        notify_changed(&self.shared);
    }

    pub fn select_subtitle(&self, stream: Option<u32>) {
        *self.shared.wanted_subtitle.lock() = stream;
        self.shared.select_gen.fetch_add(1, Ordering::SeqCst);
        self.shared.condvar.notify_all();
        notify_changed(&self.shared);
    }

    pub fn suspend(&self) {
        self.pause();
        if let Some(src) = &*self.shared.source.lock() {
            src.suspend();
        }
        self.shared.backend.suspend();
        notify_changed(&self.shared);
    }

    pub fn resume(&self) {
        if let Some(src) = &*self.shared.source.lock() {
            src.resume();
        }
        self.shared.backend.resume();
        self.play();
    }

    /// Resumes the source and platform backend after [`Self::suspend`] while
    /// keeping transport playback paused.
    pub fn resume_paused(&self) {
        self.pause();
        if let Some(src) = &*self.shared.source.lock() {
            src.resume();
        }
        self.shared.backend.resume();
        self.shared.video_wake.store(true, Ordering::SeqCst);
        self.shared.wake_clock_waiters();
        notify_changed(&self.shared);
    }

    /// Enables or disables background audio-only mode. When enabled, the video
    /// pipeline stops feeding its decoder/sink and drains video packets paced
    /// against the playback clock without stalling or buffering audio, allowing
    /// audio to continue uninterrupted while no video output surface is bound
    /// (for example when a mobile screen is locked). When disabled and a video
    /// output is available again, video resumes at the next keyframe without a
    /// recovery seek.
    pub fn set_background_audio(&self, enabled: bool) {
        let prev = self.shared.background_audio.swap(enabled, Ordering::SeqCst);
        if prev != enabled {
            if enabled {
                self.shared.background_audio_epoch.fetch_add(1, Ordering::SeqCst);
            }
            self.shared.video_wake.store(true, Ordering::SeqCst);
            self.shared.wake_clock_waiters();
            self.shared.wake_lanes();
        }
    }

    pub fn state(&self) -> State {
        let mut st = self.shared.state.lock();
        st.position = self.shared.master.now().unwrap_or(st.position);
        st.clone()
    }

    /// Blocks until the playback ended or failed (a stream error that leaves
    /// the rest playing does not end the wait), or the player is dropped.
    pub fn wait(&self) -> State {
        self.wait_after_lock(|| {})
    }

    /// Test support: [`Self::wait`], but runs `signal` while holding the state
    /// lock before the first predicate check. A test's signal therefore proves
    /// the waiter has acquired the state lock, and any later `set_error` must
    /// wait for the waiter to park on the condvar before it can publish.
    #[doc(hidden)]
    pub fn wait_after_lock(&self, signal: impl FnOnce()) -> State {
        let mut st = self.shared.state.lock();
        signal();
        while !st.ended
            && !self.shared.failed.load(Ordering::SeqCst)
            && !self.shared.stopped.load(Ordering::SeqCst)
        {
            self.shared.condvar.wait(&mut st);
        }
        st.position = self.shared.master.now().unwrap_or(st.position);
        st.clone()
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.shared.stopped.store(true, Ordering::SeqCst);
        self.shared.stop();
        // Unblock any pending backend setup (such as Apple main-queue audio
        // creation) before joining the pipeline thread from the UI/main thread.
        self.shared.backend.cancel();
        // A demuxer waiting on a stalled source gets an error instead of
        // the bytes, and the playback winds down without them.
        let opened = match &*self.shared.source.lock() {
            Some(source) => {
                source.stop();
                true
            }
            None => false,
        };
        self.shared.condvar.notify_all();
        if let Some(pipeline) = self.pipeline.take() {
            // Until the source exists the pipeline thread may sit in the
            // request that opens it, which a stalled peer can hold for as
            // long as it likes: leave it then (it ends as soon as that
            // returns, see `run_player_pipeline`).
            if opened {
                let _ = pipeline.join();
            }
        }
    }
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(msg) = payload.downcast_ref::<&str>() {
        (*msg).to_string()
    } else if let Some(msg) = payload.downcast_ref::<String>() {
        msg.clone()
    } else {
        "unknown panic".to_string()
    }
}

/// `Event::Changed`, at most every 100 ms.
fn notify_changed(shared: &SharedState) {
    let should_notify = {
        let mut last = shared.last_changed.lock();
        let now = Instant::now();
        if now.duration_since(*last) >= Duration::from_millis(100) {
            *last = now;
            true
        } else {
            false
        }
    };
    if should_notify {
        (shared.on_event)(Event::Changed);
    }
}

/// `Event::Changed` that must not be dropped (buffering started or ended).
fn notify_changed_now(shared: &SharedState) {
    *shared.last_changed.lock() = Instant::now();
    (shared.on_event)(Event::Changed);
}

fn set_error(shared: &SharedState, err: String) {
    {
        // Claim the terminal failure once under the state lock: a panicking
        // `Error` callback re-enters here from the pipeline catch, and a second
        // report must not overwrite the original diagnostic or re-invoke the
        // callback.
        let mut st = shared.state.lock();
        if shared.failed.load(Ordering::SeqCst) {
            return;
        }
        // A terminal failure replaces any nonfatal lane warning that may
        // have occupied `error`, and always stops the clock's `playing`.
        st.error = Some(err.clone());
        st.playing = false;
        // Publish the failure only after the terminal `State` is stored, so a
        // `wait()` can never observe `failed` without the matching error (or
        // with `playing` still set).
        shared.failed.store(true, Ordering::SeqCst);
    }
    // Wake waiters immediately after publishing, BEFORE stopping the source:
    // the stop runs the host `ByteSource::cancel` hook synchronously, which
    // may block or panic, and a parked waiter must not stay parked.
    shared.condvar.notify_all();
    // Cancel a demuxer blocked on a source read so the loop observes the
    // failure and exits instead of pulling more packets. Do not hold the
    // source mutex across the host hook.
    let source = shared.source.lock().clone();
    if let Some(source) = source {
        source.stop();
    }
    shared.finish();
    (shared.on_event)(Event::Error(err));
}

fn set_ended(shared: &SharedState) {
    {
        let mut st = shared.state.lock();
        st.ended = true;
        st.playing = false;
    }
    shared.finish();
    (shared.on_event)(Event::Ended);
    shared.condvar.notify_all();
}

fn run_player_pipeline(
    input: MediaInput,
    options: PlayerOptions,
    shared: Arc<SharedState>,
) {
    let ctx = &*shared.ctx;
    // 1. One read-ahead source feeds the probe and then the demuxer. The
    //    engine keeps its monitor: starvation reports drive the buffering
    //    hold, suspend/resume pause the download. A VobSub index (`.idx`)
    //    plays from its program stream (`.sub`): that is the source.
    // Resolve `.cue` disc sheets before opening the underlying lossless audio stream.
    let mut initial_chapters: Vec<crate::cue::Chapter> = Vec::new();
    let (mut source, vobsub_index_url, ext_hint): (ReadAheadSource, Option<String>, Option<String>) =
        match input {
            MediaInput::Custom {
                source,
                extension_hint,
            } => (source, None, extension_hint),
            MediaInput::Url(url) => {
                let effective_url = {
                    if crate::cue::is_cue_url(&url) {
                        let mut cue_src = match open_source(&url) {
                            Ok(s) => s,
                            Err(e) => {
                                if !shared.stopped.load(Ordering::SeqCst) {
                                    set_error(&shared, format!("failed to open CUE sheet: {e}"));
                                }
                                return;
                            }
                        };
                        let mut raw = Vec::new();
                        use std::io::Read;
                        if let Err(e) = (&mut cue_src)
                            .take((crate::cue::MAX_CUE_BYTES + 1) as u64)
                            .read_to_end(&mut raw)
                        {
                            if !shared.stopped.load(Ordering::SeqCst) {
                                set_error(&shared, format!("failed to read CUE sheet: {e}"));
                            }
                            return;
                        }
                        if raw.len() > crate::cue::MAX_CUE_BYTES {
                            if !shared.stopped.load(Ordering::SeqCst) {
                                set_error(
                                    &shared,
                                    format!(
                                        "CUE sheet exceeds {} byte limit",
                                        crate::cue::MAX_CUE_BYTES
                                    ),
                                );
                            }
                            return;
                        }
                        let text = String::from_utf8_lossy(&raw);
                        let sheet = crate::cue::parse_cue_sheet(&text);
                        let Some(audio_file) = sheet.audio_file.as_deref() else {
                            if !shared.stopped.load(Ordering::SeqCst) {
                                set_error(
                                    &shared,
                                    "CUE sheet declares no safe local FILE entry".into(),
                                );
                            }
                            return;
                        };
                        let Some(resolved) = crate::cue::resolve_sibling_url(&url, audio_file)
                        else {
                            if !shared.stopped.load(Ordering::SeqCst) {
                                set_error(
                                    &shared,
                                    "failed to resolve CUE audio FILE sibling".into(),
                                );
                            }
                            return;
                        };
                        initial_chapters = sheet.chapters;
                        resolved
                    } else {
                        url
                    }
                };

                let vobsub = crate::source::vobsub_stream_url(&effective_url);
                let source = match open_source_for_player(
                    vobsub.as_deref().unwrap_or(&effective_url),
                    options.first_byte_timeouts,
                    Some(&shared.stopped),
                ) {
                    Ok(s) => s,
                    Err(e) => {
                        if !shared.stopped.load(Ordering::SeqCst) {
                            set_error(&shared, format!("failed to open source: {e}"));
                        }
                        return;
                    }
                };
                let monitor = source.monitor();
                let weak: Weak<SharedState> = Arc::downgrade(&shared);
                monitor.on_starved(move |starved| {
                    if let Some(shared) = weak.upgrade() {
                        shared.source_starved(starved);
                    }
                });
                *shared.source.lock() = Some(monitor);
                let ext = extension_from_url(&effective_url);
                (source, vobsub.map(|_| effective_url), ext)
            }
        };

    if shared.stopped.load(Ordering::SeqCst) {
        return;
    }

    let demuxer = if let Some(index_url) = vobsub_index_url {
        let opened = open_source(&index_url).map_err(|e| e.to_string()).and_then(|index| {
            subs_bitmap::open_vobsub(Box::new(index), Box::new(source)).map_err(|e| e.to_string())
        });
        match opened {
            Ok(d) => d,
            Err(e) => {
                if !shared.stopped.load(Ordering::SeqCst) {
                    set_error(&shared, format!("failed to open demuxer: {e}"));
                }
                return;
            }
        }
    } else {
        let container = match probe_container(ext_hint.as_deref(), &mut source, &shared) {
            Ok(c) => c,
            Err(e) => {
                if !shared.stopped.load(Ordering::SeqCst) {
                    set_error(&shared, e);
                }
                return;
            }
        };

        let buffered_source = std::io::BufReader::with_capacity(64 * 1024, source);
        if container == "matroska" || container == "webm" {
            match mkv_meta::open_mkv_enriched(Box::new(buffered_source), &ctx.codecs) {
                Ok((d, mkv_chaps)) => {
                    if initial_chapters.is_empty() {
                        initial_chapters = mkv_chaps;
                    }
                    d
                }
                Err(e) => {
                    if !shared.stopped.load(Ordering::SeqCst) {
                        set_error(&shared, format!("failed to open demuxer: {e}"));
                    }
                    return;
                }
            }
        } else {
            match ctx.containers.open_demuxer(&container, Box::new(buffered_source), &ctx.codecs) {
                Ok(d) => d,
                Err(e) => {
                    if !shared.stopped.load(Ordering::SeqCst) {
                        set_error(&shared, format!("failed to open demuxer: {e}"));
                    }
                    return;
                }
            }
        }
    };
    let mut demuxer = decode_order::wrap(hevc_packets::wrap(timeline::wrap(demuxer)));

    // 4. Streams (cap 64; drop video tracks above the size limits).
    let streams_all = demuxer.streams();
    let count = streams_all.len().min(64);
    let mut streams: Vec<StreamInfo> = streams_all[..count].to_vec();

    let mut tracks = Vec::new();
    let mut first_audio = None;
    let mut first_video = None;
    let mut first_subtitle = None;
    for s in &streams {
        let kind = match s.params.media_type {
            MediaType::Audio => {
                if first_audio.is_none() {
                    first_audio = Some(s.index);
                }
                TrackKind::Audio
            }
            MediaType::Video => {
                let w = s.params.width.unwrap_or(0);
                let h = s.params.height.unwrap_or(0);
                if w > 16384 || h > 16384 || u64::from(w) * u64::from(h) > 8192 * 8192 {
                    continue;
                }
                if first_video.is_none() {
                    first_video = Some(s.index);
                }
                TrackKind::Video
            }
            MediaType::Subtitle => {
                if first_subtitle.is_none() {
                    first_subtitle = Some(s.index);
                }
                TrackKind::Subtitle
            }
            _ => continue,
        };
        tracks.push(Track {
            stream: s.index,
            kind,
            codec: s.params.codec_id.as_str().to_string(),
            language: s.params.language.clone(),
            title: None,
            default: false,
        });
    }

    let duration = demuxer
        .duration_micros()
        .map(|us| Duration::from_micros(us.max(0) as u64))
        .or_else(|| {
            streams
                .iter()
                .filter_map(|s| s.duration.and_then(|d| ticks_to_duration(s.time_base, d)))
                .max()
        });
    // Captions in the video: selectable streams, tracks once data shows up.
    captions::add_streams(&mut streams, shared.wanted_video.lock().or(first_video));

    // 5. Selection. The pipeline thread owns `current_*`; `select_*` writes
    // `wanted_*` and bumps `select_gen` so the demux loop applies switches.
    // Read the generation first: a switch made while this reads `wanted_*`
    // then still counts as new.
    let select_gen = shared.select_gen.load(Ordering::SeqCst);
    let options_video = *shared.wanted_video.lock();
    let current_video = options_video.or(first_video);
    let current_audio = match *shared.wanted_audio.lock() {
        AudioChoice::Default => first_audio,
        AudioChoice::Chosen(stream) => stream,
    };
    let current_subtitle = *shared.wanted_subtitle.lock();

    {
        if initial_chapters.is_empty() {
            for (k, v) in demuxer.metadata() {
                if k.eq_ignore_ascii_case("CUESHEET") {
                    initial_chapters = crate::cue::parse_cue_sheet(v).chapters;
                    break;
                }
            }
        }
        if initial_chapters.is_empty() {
            initial_chapters = chapters_from_demuxer(demuxer.chapters(), duration);
        } else {
            crate::cue::finalize_chapter_ends(&mut initial_chapters, duration);
        }
        let mut st = shared.state.lock();
        st.tracks = tracks;
        st.chapters = initial_chapters;
        st.audio = current_audio;
        st.video = current_video;
        st.subtitle = current_subtitle;
        st.duration = duration;
        st.video_size = current_video.and_then(|idx| {
            streams.iter().find(|s| s.index == idx).and_then(|s| {
                let (w, h) = (s.params.width?, s.params.height?);
                (w > 0 && h > 0).then_some((w, h))
            })
        });
        st.video_pixel_aspect = current_video
            .and_then(|idx| streams.iter().find(|s| s.index == idx))
            .and_then(|s| aspect::pixel_aspect(&s.params, &[]))
            .flatten();
        st.video_fps = current_video.and_then(|idx| {
            streams.iter().find(|s| s.index == idx).and_then(|s| {
                s.params
                    .frame_rate
                    .filter(|r| r.num > 0 && r.den > 0)
                    .map(|r| r.num as f64 / r.den as f64)
                    .or_else(|| crate::headers::codec::video_config(&s.params, &[]).and_then(|c| c.frame_rate))
                    .or_else(|| vc1_extradata_fps(&s.params))
                    .filter(|fps| (1.0..=240.0).contains(fps))
            })
        });
        #[cfg(target_os = "macos")]
        if let Some(fps) = st.video_fps {
            let _ = crate::apple::match_macos_display_refresh_rate(fps, shared.frame_rate_mode);
        }
        if let Some(vs) = current_video.and_then(|idx| streams.iter().find(|s| s.index == idx)) {
            st.video_decoder = Some(vs.params.codec_id.as_str().to_string());
            let (dr, bd, chr) = describe_video_signal(&vs.params, shared.prefer_fel_12bit);
            st.video_dynamic_range = Some(dr);
            st.video_bit_depth = bd;
            st.video_chroma = chr;
        }
    }
    notify_changed(&shared);

    // Tell the headless registry which streams the captures describe.
    if let Some(headless) = find_headless(Arc::as_ptr(&shared.backend) as *const () as usize) {
        let info = |idx: Option<u32>, kind: MediaType| {
            idx.and_then(|i| {
                streams
                    .iter()
                    .find(|s| s.index == i && s.params.media_type == kind)
                    .map(|s| (i, s.params.codec_id.as_str().to_string()))
            })
        };
        headless.set_active_streams(
            info(current_video, MediaType::Video),
            info(current_audio, MediaType::Audio),
            info(current_subtitle, MediaType::Subtitle),
            options.realtime,
        );
        headless.set_clock(shared.sink_clock());
    }

    // 6. Lanes + sinks.
    let video_lane = Lane::new();
    let audio_lane = Lane::new();
    let sub_lane = Lane::new();
    *shared.lanes.lock() = vec![
        Arc::clone(&video_lane),
        Arc::clone(&audio_lane),
        Arc::clone(&sub_lane),
    ];
    let demux_cv = Arc::new(Condvar::new());
    let video_tb = current_video
        .and_then(|i| streams.iter().find(|s| s.index == i))
        .map(|s| s.time_base)
        .unwrap_or_else(|| TimeBase::new(1, 1000));
    let audio_tb = current_audio
        .and_then(|i| streams.iter().find(|s| s.index == i))
        .map(|s| s.time_base)
        .unwrap_or_else(|| TimeBase::new(1, 1000));
    let sub_tb = current_subtitle
        .and_then(|i| streams.iter().find(|s| s.index == i))
        .map(|s| s.time_base)
        .unwrap_or_else(|| TimeBase::new(1, 1000));

    // 7. Pipeline threads. The demux loop replaces the audio and subtitle
    // pipelines on a selection switch; the video pipeline stays fixed (the
    // public API cannot switch it mid-playback).
    let realtime = options.realtime;
    let mut run = Run {
        shared: &shared,
        demuxer: &mut *demuxer,
        streams: &streams,
        options: &options,
        video_lane: &video_lane,
        audio_lane: &audio_lane,
        sub_lane: &sub_lane,
        demux_cv: &demux_cv,
        video_tb,
        audio_tb,
        sub_tb,
        select_gen,
        current_video,
        current_audio,
        current_subtitle,
        video_thread: None,
        audio_thread: None,
        sub_thread: None,
        replay: VecDeque::new(),
        subtitle_read_ahead: streams.iter().filter(|s| s.params.media_type == MediaType::Subtitle)
            .map(|s| (s.index, PacketQueue::default())).collect(),
        last_non_audio: None,
        refresh_until: None,
    };
    let video_stream = find_stream(&streams, current_video);
    let audio_stream = find_stream(&streams, current_audio);
    // The audio output comes first: the video output may join its clock
    // (an Apple video layer joins the audio's synchronizer).
    if audio_stream.is_some() {
        if shared.stopped.load(Ordering::SeqCst) {
            return;
        }
        let Some(sink) = shared.backend.try_audio() else {
            return;
        };
        if shared.stopped.load(Ordering::SeqCst) {
            return;
        }
        *shared.audio_sink.lock() = Some(sink);
    }
    run.video_thread = video_stream
        .and_then(|stream| spawn_video(&shared, stream, &video_lane, &demux_cv, realtime));
    run.audio_thread = audio_stream
        .and_then(|stream| spawn_audio(&shared, stream, &audio_lane, &demux_cv, realtime, None));
    shared.beside_media.store(run.video_thread.is_some() || run.audio_thread.is_some(), Ordering::SeqCst);
    run.sub_thread = find_stream(&streams, current_subtitle)
        .and_then(|stream| spawn_subtitles(&shared, stream, &sub_lane, &demux_cv, realtime, &options.fonts, run.demuxer.attachments(), false));

    // 8. From here the buffering hold follows the pipelines' data.
    shared.pipelines_started();
    run_demux_loop(&mut run);

    // Subtitles never hold the end of a playback with video or audio: a
    // state still up when those have played (its end can be minutes or
    // hours out) comes down with them. Alone, subtitles play to their last
    // end; without realtime nothing waits on the clock and the pipeline
    // ends once its lane has drained.
    let paced = run.video_thread.is_some() || run.audio_thread.is_some();
    // On a terminal failure the reporting pipeline thread has already
    // exited; any survivor may still be blocked on its lane or the clock,
    // so retire (wake + join) it instead of joining it bare.
    let terminal = shared.failed.load(Ordering::SeqCst);
    if terminal {
        // Wake every surviving lane BEFORE the first join: a failing worker
        // may still be inside its Error callback, and joining it first would
        // delay retiring the audio and subtitle lanes (item 3).
        if let Some(thread) = &run.video_thread {
            thread.retire_lane(&shared, run.video_lane);
        }
        if let Some(thread) = &run.audio_thread {
            thread.retire_lane(&shared, run.audio_lane);
        }
        if let Some(thread) = &run.sub_thread {
            thread.retire_lane(&shared, run.sub_lane);
        }
        if let Some(thread) = run.video_thread.take() {
            thread.join();
        }
        if let Some(thread) = run.audio_thread.take() {
            thread.join();
        }
        if let Some(thread) = run.sub_thread.take() {
            thread.join();
        }
    } else {
        if let Some(thread) = run.video_thread.take() {
            thread.join();
        }
        if let Some(thread) = run.audio_thread.take() {
            thread.join();
        }
        if let Some(subtitles) = run.sub_thread.take() {
            if paced && realtime {
                subtitles.retire(&shared, run.sub_lane);
            } else {
                subtitles.join();
            }
        }
    }
    // Everything has played: the idle audio output stops with the clock.
    if let Some(sink) = shared.audio_sink.lock().as_mut() {
        sink.pause();
    }

    // A stream that lost its decoder leaves an error in `State` while the
    // rest plays on; the playback still ends. Only a failure (`set_error`)
    // or a drop ends it otherwise. If the host cancel hook panicked while a
    // failed lane was unwinding, `set_error` set `failed` before calling the
    // hook but never reached `finish()`: publishing `Ended` then would
    // overwrite the failure, so guard on `failed` too.
    if !shared.stopped.load(Ordering::SeqCst)
        && !shared.finished()
        && !shared.failed.load(Ordering::SeqCst)
    {
        set_ended(&shared);
    }
}

fn find_stream(streams: &[StreamInfo], index: Option<u32>) -> Option<StreamInfo> {
    let index = index?;
    streams.iter().find(|s| s.index == index).cloned()
}

/// The stream's decoder, built from the registry. Seeks build a fresh one
/// rather than calling `Decoder::reset`, which may drop state the codec
/// parameters set up: oxideav-h264's reset forgets the avcC SPS/PPS, after
/// which every slice fails. H.264 whose extradata is Annex B (NUT, AVI, or
/// any stream muxed with global headers outside MP4/Matroska) reaches the
/// decoder in-band, as a packet of its own ahead of the stream: that decoder
/// reads only avcC extradata, while FFmpeg's accepts both forms.
fn make_decoder(ctx: &RuntimeContext, params: &CodecParameters) -> oxideav_core::Result<Box<dyn Decoder>> {
    let built = std::panic::catch_unwind(AssertUnwindSafe(|| {
        let annex_b_h264 = params.codec_id.as_str() == "h264" && is_annex_b(&params.extradata);
        let mut bare = params.clone();
        let parameter_sets = if annex_b_h264 { std::mem::take(&mut bare.extradata) } else { Vec::new() };
        let mut decoder = software_decoder(ctx, &bare)?;
        // Decoders that split work across threads, with output identical to the
        // serial decode: H.264 (frame threads, wavefront deblocking), VC-1
        // (B-picture coordinator), HEVC (wavefront, tiles, row-parallel in-loop
        // filters), VP9 (tile columns, row pipeline, frame threads) and AV1
        // (frame lookahead, row-parallel deblocking, CDEF and loop restoration).
        // The budget is set before the first packet, so a decoder that sizes its
        // workers on its first input sees it.
        #[cfg(not(target_arch = "wasm32"))]
        if matches!(params.codec_id.as_str(), "h264" | "vc1" | "h265" | "hevc" | "vp9" | "av1") {
            decoder.set_execution_context(&oxideav_core::ExecutionContext::auto());
        }
        if annex_b_h264 {
            decoder.send_packet(&Packet {
                stream_index: 0,
                time_base: TimeBase::new(1, 1000),
                pts: None,
                dts: None,
                duration: None,
                flags: Default::default(),
                data: parameter_sets,
            })?;
        }
        Ok(decoder)
    }));
    built.unwrap_or_else(|_| Err(oxideav_core::Error::Other("decoder panicked while opening".into())))
}

/// The registry's first decoder for `params`. With the `dav1d` feature on
/// macOS and iOS, AV1 goes to dav1d instead, with oxideav-av1 as its
/// fallback; VideoToolbox's hardware path comes before either.
fn software_decoder(ctx: &RuntimeContext, params: &CodecParameters) -> oxideav_core::Result<Box<dyn Decoder>> {
    #[cfg(all(feature = "dav1d", any(target_os = "macos", target_os = "ios")))]
    if params.codec_id.as_str() == "av1" {
        return crate::apple::dav1d::software_decoder(params);
    }
    ctx.codecs.first_decoder(params)
}

/// Annex B framing: the bytes start with a start code. (An avcC record
/// starts with its version, 1.)
fn is_annex_b(data: &[u8]) -> bool {
    data.starts_with(&[0, 0, 1]) || data.starts_with(&[0, 0, 0, 1])
}

fn spawn_video(
    shared: &Arc<SharedState>,
    stream: StreamInfo,
    lane: &Arc<Lane>,
    demux_cv: &Arc<Condvar>,
    realtime: bool,
) -> Option<PipelineThread> {
    let consumer = Consumer::new(lane, demux_cv);
    let live = Live::new(shared, Pipe::Video);
    let sink = shared.backend.video_with_frame_rate(shared.sink_clock(), shared.frame_rate_mode);
    let (shared_for_thread, lane, demux_cv) =
        (Arc::clone(shared), Arc::clone(lane), Arc::clone(demux_cv));
    match PipelineThread::spawn("peartube-video", move |retired| {
        let _guards = (live, consumer);
        #[cfg(target_os = "macos")]
        if realtime {
            if let Err(error) = crate::clock::timing::initialize_worker() {
                eprintln!("macOS video worker scheduling setup failed: {error}");
            }
        }
        #[cfg(target_os = "ios")]
        crate::clock::request_qos(false);
        let shared_on_panic = Arc::clone(&shared_for_thread);
        if let Err(payload) = std::panic::catch_unwind(AssertUnwindSafe(move || {
            run_video_thread(stream, sink, lane, demux_cv, shared_for_thread, realtime, retired);
        })) && !shared_on_panic.stopped.load(Ordering::SeqCst)
        {
            set_error(
                &shared_on_panic,
                format!("video pipeline panicked: {}", panic_message(payload)),
            );
        }
    }) {
        Ok(thread) => Some(thread),
        Err(e) => {
            set_error(shared, format!("failed to spawn video thread: {e}"));
            None
        }
    }
}

fn spawn_audio(
    shared: &Arc<SharedState>,
    stream: StreamInfo,
    lane: &Arc<Lane>,
    demux_cv: &Arc<Condvar>,
    realtime: bool,
    start_at: Option<Duration>,
) -> Option<PipelineThread> {
    let held = shared.audio_sink.lock().take();
    let sink = match held {
        Some(sink) => sink,
        None => shared.backend.try_audio()?,
    };
    let consumer = Consumer::new(lane, demux_cv);
    let live = Live::new(shared, Pipe::Audio);
    let (shared_for_thread, lane, demux_cv) =
        (Arc::clone(shared), Arc::clone(lane), Arc::clone(demux_cv));
    match PipelineThread::spawn("peartube-audio", move |retired| {
        let _guards = (live, consumer);
        #[cfg(target_os = "macos")]
        crate::clock::request_audio_qos();
        #[cfg(target_os = "ios")]
        crate::clock::request_qos(true);
        let mut output = AudioOutput {
            shared: Arc::clone(&shared_for_thread),
            sink: Some(sink),
        };
        if let Some(sink) = output.sink.as_deref_mut() {
            // However the pipeline fails, the track stops being the audio
            // track, as when its decoder fails: a panic outside the decoder
            // calls included.
            let failed = Arc::clone(&shared_for_thread);
            let run = std::panic::catch_unwind(AssertUnwindSafe(|| {
                run_audio_thread(
                    stream,
                    sink,
                    lane,
                    demux_cv,
                    shared_for_thread,
                    realtime,
                    retired,
                    start_at,
                )
            }));
            if run.is_err() {
                audio_failed(&failed, "audio pipeline failed".into());
            }
        }
    }) {
        Ok(thread) => Some(thread),
        Err(e) => {
            audio_failed(shared, format!("failed to spawn audio thread: {e}"));
            None
        }
    }
}

/// The playback's audio output while an audio pipeline holds it. However
/// the pipeline ends, the output's clock stops leading (the free clock
/// carries on from where it was) and the output goes back to
/// `SharedState::audio_sink` for the next audio pipeline.
struct AudioOutput {
    shared: Arc<SharedState>,
    sink: Option<Box<dyn AudioSink>>,
}

impl Drop for AudioOutput {
    fn drop(&mut self) {
        self.shared.master.release_audio();
        *self.shared.audio_sink.lock() = self.sink.take();
    }
}

/// `native`: the platform player plays the media, so no video or audio
/// pipeline bounds the read-ahead; the native route's feeder does.
#[allow(clippy::too_many_arguments)]
fn spawn_subtitles(
    shared: &Arc<SharedState>,
    stream: StreamInfo,
    lane: &Arc<Lane>,
    demux_cv: &Arc<Condvar>,
    realtime: bool,
    fonts: &subs_render::FontOptions,
    attachments: &[oxideav_core::Attachment],
    native: bool,
) -> Option<PipelineThread> {
    let consumer = Consumer::new(lane, demux_cv);
    let sink = shared.backend.subtitles();
    let clock = shared.sink_clock();
    let (shared_for_thread, lane, demux_cv) =
        (Arc::clone(shared), Arc::clone(lane), Arc::clone(demux_cv));
    let fonts = fonts.clone();
    let mut bytes = 0usize;
    let attachments: Vec<Arc<[u8]>> = attachments.iter().filter_map(|attachment| {
        let signature = attachment.data.get(..4)?;
        if ![&b"\0\x01\0\0"[..], &b"OTTO"[..], &b"ttcf"[..], &b"true"[..]].contains(&signature) { return None; }
        bytes = bytes.saturating_add(attachment.data.len());
        (bytes <= 64 << 20).then(|| Arc::from(attachment.data.as_slice()))
    }).collect();
    match PipelineThread::spawn("peartube-subtitles", move |retired| {
        let shared = shared_for_thread;
        let _consumer = consumer;
        let mut params = stream.params.clone();
        let (video_size, lanes) = (shared.state.lock().video_size, shared.lanes.lock().clone());
        // DVD, CVD and OGT place regions in video pixels. For a stream that
        // declares no canvas, FFmpeg's is the video's (fftools/ffmpeg_demux.c
        // sub2video); the DVD decoder's own `size:` line still takes
        // precedence, as dvdsubdec's does. The video size is known only from
        // the container at open: nothing publishes a decoded one, so without
        // it the decoders keep their 720x576, and nothing waits for a size.
        let video_pixels = matches!(params.codec_id.as_str(), "dvd_subtitle" | "dvdsub" | "vobsub" | "cvd_subtitle" | "ogt");
        let declared = params.width.unwrap_or(0) > 0 && params.height.unwrap_or(0) > 0;
        if let Some((width, height)) = video_size.filter(|_| video_pixels && !declared) {
            params.width = Some(params.width.unwrap_or(0).max(width));
            params.height = Some(params.height.unwrap_or(0).max(height));
        }
        let (w, h) = video_size.unwrap_or((320, 240));
        let decoder = match shared.ctx.codecs.first_decoder(&params) {
            Ok(d) => d,
            Err(_) => return,
        };
        let ctx = Arc::clone(&shared.ctx);
        let (seeks, members) = (Arc::clone(&shared), Arc::clone(&shared));
        // WebVTT cues are placed per their settings and the regions the
        // stream's header (extradata) defines.
        let webvtt = (params.codec_id.as_str() == subs_text::webvtt::CODEC_ID)
            .then(|| crate::webvtt::WebVttTrack::with_fonts(&params.extradata, &fonts));
        if let Some(track) = &webvtt {
            for data in &attachments { track.add_font(data.clone()); }
        }
        let ass = matches!(params.codec_id.as_str(), "ass" | "ssa").then(|| {
            let mut track = subs_render::Track::new();
            let header = subs_text::text_common::decode_subtitle_text(&params.extradata);
            track.process_codec_private(header.as_bytes());
            track
        });
        let pipeline = SubtitlePipeline {
            decoder,
            new_decoder: Box::new(move || ctx.codecs.first_decoder(&params)),
            clock,
            time_base: stream.time_base,
            video_width: w,
            video_height: h,
            realtime,
            lane,
            demux_cv,
            seek_generation: Box::new(move || seeks.seek_gen.load(Ordering::SeqCst)),
            // A video or audio pipeline drains its lane: the demuxer's
            // read-ahead is bounded by theirs.
            paced: Box::new(move || native || lanes.iter().take(2).any(|lane| lane.consumed.load(Ordering::SeqCst))),
            beside_media: Box::new(move || members.beside_media.load(Ordering::SeqCst)),
            stopped: shared.stopped.clone(),
            retired,
            webvtt,
            ass,
            fonts,
            attachments,
        };
        if let Err(payload) = std::panic::catch_unwind(AssertUnwindSafe(move || {
            run_subtitle_loop(pipeline, sink);
        })) {
            eprintln!("subtitle pipeline panicked: {}", panic_message(payload));
        }
    }) {
        Ok(thread) => Some(thread),
        Err(e) => {
            eprintln!("failed to spawn subtitles thread: {e}");
            None
        }
    }
}

fn extension_from_url(url: &str) -> Option<String> {
    let stripped = url.split(['?', '#']).next().unwrap_or(url);
    std::path::Path::new(stripped)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
}

/// Probes the first 256 KiB of `source` and rewinds it to the start (the
/// read-ahead ring still holds those bytes, so the demuxer re-reads them
/// without another request).
fn probe_container(
    ext: Option<&str>,
    source: &mut ReadAheadSource,
    shared: &SharedState,
) -> Result<String, String> {
    use std::io::{Read, Seek, SeekFrom};
    let ctx = &*shared.ctx;
    // One read returns what has arrived so far, which over a P2P stream can
    // be a few bytes: fill the buffer (or reach the end) before probing.
    let mut probe_buf = vec![0u8; 256 * 1024];
    let mut n = 0;
    while n < probe_buf.len() {
        if shared.stopped.load(Ordering::SeqCst) {
            return Err("stopped".into());
        }
        match source.read(&mut probe_buf[n..]) {
            Ok(0) => break,
            Ok(read) => n += read,
            Err(e) => return Err(format!("failed to read for probe: {e}")),
        }
    }
    source
        .seek(SeekFrom::Start(0))
        .map_err(|e| format!("failed to rewind after probing: {e}"))?;
    probe_buf.truncate(n);

    let probe_data = ProbeData {
        buf: &probe_buf,
        ext,
    };
    let candidates = ctx.containers.probe_candidates(&probe_data);
    let by_extension = ext.and_then(|e| ctx.containers.container_for_extension(e));
    match (candidates.first(), by_extension) {
        (Some(c), _) if c.score >= PROBE_SCORE_EXTENSION => Ok(c.name.to_string()),
        (_, Some(name)) => Ok(name.to_string()),
        _ => Err("no container claims this input".into()),
    }
}

/// What the demux loop works with: the demuxer, the lanes, the selection and
/// the pipeline threads it replaces on a selection switch.
struct Run<'a> {
    shared: &'a Arc<SharedState>,
    demuxer: &'a mut dyn Demuxer,
    streams: &'a [StreamInfo],
    options: &'a PlayerOptions,
    video_lane: &'a Arc<Lane>,
    audio_lane: &'a Arc<Lane>,
    sub_lane: &'a Arc<Lane>,
    demux_cv: &'a Arc<Condvar>,
    video_tb: TimeBase,
    audio_tb: TimeBase,
    sub_tb: TimeBase,
    /// The `SharedState::select_gen` the `current_*` selection reflects.
    select_gen: u64,
    current_video: Option<u32>,
    current_audio: Option<u32>,
    current_subtitle: Option<u32>,
    video_thread: Option<PipelineThread>,
    audio_thread: Option<PipelineThread>,
    sub_thread: Option<PipelineThread>,
    /// What the demuxer read while a seek looked for its entry point
    /// (`enter_video`), handed on before anything newer.
    replay: VecDeque<Read>,
    /// Future packets retained even while their subtitle track is inactive.
    subtitle_read_ahead: Vec<(u32, PacketQueue)>,
    last_non_audio: Option<PacketFence>,
    refresh_until: Option<PacketFence>,
}

/// One demuxer read: the packet and its metadata, the read's error, or the
/// demuxer's panic.
type Read = std::thread::Result<oxideav_core::Result<QueuedPacket>>;

#[derive(Clone, Copy, PartialEq, Eq)]
struct PacketFence(u32, Option<i64>, Option<i64>, u64);

fn packet_fence(packet: &Packet) -> PacketFence {
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    packet.data.hash(&mut hash);
    PacketFence(packet.stream_index, packet.pts, packet.dts, hash.finish())
}

/// Reads the demuxer's next packet with its metadata, catching a panic.
fn read_packet(demuxer: &mut dyn Demuxer) -> Read {
    std::panic::catch_unwind(AssertUnwindSafe(|| {
        let packet = demuxer.next_packet()?;
        let metadata = demuxer.packet_metadata();
        Ok::<_, oxideav_core::Error>(QueuedPacket { packet, metadata })
    }))
}

/// Video packets searched for the pixel's shape before giving up: headers
/// lead a stream, so a stream without one in its first packets has none.
const SHAPE_PACKETS: u32 = 64;

fn run_demux_loop(run: &mut Run<'_>) {
    let shared = run.shared;
    let mut active: Vec<u32> = [run.current_video, run.current_audio, run.current_subtitle]
        .into_iter()
        .flatten()
        .collect();
    active.extend(run.subtitle_read_ahead.iter().map(|(index, _)| *index));
    active.sort_unstable();
    active.dedup();
    run.demuxer.set_active_streams(&active);
    let mut eof = false;
    let mut full = false;
    let mut captions = captions::Captions::new(run);
    // The pixel's shape, when the setup bytes did not carry it: streams that
    // send their headers inline have it in the first video packets.
    let mut shape = find_stream(run.streams, run.current_video)
        .map(|s| s.params)
        .filter(|p| aspect::readable(p) && aspect::pixel_aspect(p, &[]).is_none());
    let mut shape_packets = 0;

    // Resolve a start inside an intra-refresh cycle before any packet
    // reaches a decoder. B-pyramid decode order can put a
    // displayable picture before the picture completing recovery.
    let streams = run.streams;
    if shared.seek_target.lock().is_none() {
        if let Some(stream) = streams.iter().find(|s| Some(s.index) == run.current_video) {
            if entry::checked(&stream.params)
                && matches!(read_to_random_access(run, stream.index, &stream.params),
                    Some((_, _, entry::Entry::Recovery { .. })))
            {
                if let Some(pts) = read_to_recovery(run, stream.index, &stream.params) {
                    *shared.active_seek.lock() = Some(Seek {
                        generation: 0,
                        target: 0.0,
                        show_from: stream.time_base.seconds_of(pts),
                        origin: SeekOrigin::User,
                    });
                }
            }
        }
    }

    while !shared.stopped.load(Ordering::SeqCst) && !shared.failed.load(Ordering::SeqCst) {
        // Selection switch: replace the changed pipelines.
        let gen_now = shared.select_gen.load(Ordering::SeqCst);
        if gen_now != run.select_gen {
            run.select_gen = gen_now;
            apply_selection_switch(run, &mut active);
            if eof {
                eof = false;
                shared.demux_eof(false);
            }
        }

        // Seek: apply each new request; a request already applied for this
        // generation is skipped so a slow seek_to doesn't re-run.
        let (latest, pending) = {
            let target = shared.seek_target.lock();
            (shared.seek_gen.load(Ordering::SeqCst), *target)
        };
        if let Some(target) = pending {
            let applied = (*shared.active_seek.lock()).map(|sk| sk.generation) == Some(latest);
            if !applied {
                do_seek(run, target, latest, &mut eof);
            }
        }

        // Keep byte bounds during priming, but let nonvideo queue past the
        // normal duration limit so a held audio output cannot strand the
        // video decoder before it has enough input to release the clock.
        let now_full = !eof && lanes_full(run);
        if now_full != full {
            full = now_full;
            shared.demux_full(full);
        }
        if full {
            let mut none: Option<()> = None;
            let guard = Mutex::new(&mut none);
            let mut g = guard.lock();
            run.demux_cv.wait_for(&mut g, Duration::from_millis(50));
            continue;
        }

        if eof {
            // Wait until the pipelines drained their lanes, end markers
            // included, so a trailing packet is never cut off, then leave. A
            // lane without a consumer is always empty (see `Consumer`).
            // Leaving ends `run_player_pipeline`, which joins the pipelines
            // and sets Ended. A seek or a selection switch clears lanes and
            // reopens `eof` at the top of this loop. In realtime, subtitles
            // beside video or audio do not hold the end: their last state
            // comes down when those have played (`run_player_pipeline`).
            let paced = run.options.realtime && (run.video_thread.is_some() || run.audio_thread.is_some());
            let subtitles = run.sub_thread.as_ref().filter(|_| !paced);
            let drained = [run.video_thread.as_ref(), run.audio_thread.as_ref(), subtitles]
                .into_iter().flatten().all(|thread| thread.handle.is_finished());
            if drained {
                return;
            }
            // Consumers notify `demux_cv` on every packet they take.
            let mut none: Option<()> = None;
            let guard = Mutex::new(&mut none);
            let mut g = guard.lock();
            run.demux_cv.wait_for(&mut g, Duration::from_millis(10));
            continue;
        }

        let packet_res = match run.replay.pop_front() {
            Some(read) => read,
            None => read_packet(run.demuxer),
        };
        match packet_res {
            Ok(Ok(packet)) => {
                let stream_id = packet.packet.stream_index;
                if let Some(fence) = run.refresh_until {
                    if let Some(end) = packet_end_secs(&packet.packet) {
                        if Some(stream_id) == run.current_audio {
                            shared.demuxed(Pipe::Audio, end);
                        }
                    }
                    if Some(stream_id) == run.current_audio {
                        run.audio_lane.push(packet);
                    } else if packet_fence(&packet.packet) == fence {
                        run.refresh_until = None;
                    }
                    continue;
                }
                if let Some((_, cache)) = run.subtitle_read_ahead.iter_mut().find(|(index, _)| *index == stream_id) {
                    let now = shared.master.now().unwrap_or_default().as_secs_f64();
                    while cache.front().is_some_and(|p| subtitle_start(&p.packet) <= now) {
                        cache.pop_front();
                    }
                    if subtitle_start(&packet.packet) > now {
                        cache.push_back(packet.clone());
                    }
                    while cache.bytes > SUB_MAX_BYTES
                        || cache.front().zip(cache.back()).is_some_and(|(first, last)|
                            subtitle_start(&last.packet) - subtitle_start(&first.packet) > QUEUE_MAX_SECS)
                    {
                        cache.pop_front();
                    }
                }
                let pipe = if Some(stream_id) == run.current_video {
                    Some(Pipe::Video)
                } else if Some(stream_id) == run.current_audio {
                    Some(Pipe::Audio)
                } else {
                    None
                };
                let end = pipe.and_then(|_| packet_end_secs(&packet.packet));
                if pipe == Some(Pipe::Video) {
                    captions.video_packet(run, &packet.packet);
                    if let Some(params) = &shape {
                        shape_packets += 1;
                        let found = aspect::pixel_aspect(params, &packet.packet.data);
                        if found.is_some() || shape_packets >= SHAPE_PACKETS {
                            shape = None;
                        }
                        if let Some(Some(pixel)) = found {
                            shared.state.lock().video_pixel_aspect = Some(pixel);
                            notify_changed(shared);
                        }
                    }
                }
                if pipe == Some(Pipe::Video)
                    || run.subtitle_read_ahead.iter().any(|(index, _)| *index == stream_id)
                {
                    run.last_non_audio = Some(packet_fence(&packet.packet));
                }
                match pipe {
                    Some(Pipe::Video) => run.video_lane.push(packet),
                    Some(Pipe::Audio) => run.audio_lane.push(packet),
                    None if Some(stream_id) == run.current_subtitle => run.sub_lane.push(packet),
                    // Inactive streams' packets are dropped.
                    None => {}
                }
                if let (Some(pipe), Some(end)) = (pipe, end) {
                    shared.demuxed(pipe, end);
                }
            }
            Ok(Err(oxideav_core::Error::Eof)) => {
                if run.refresh_until.take().is_some() {
                    shared.request_seek(shared.master.now().unwrap_or_default());
                    continue;
                }
                captions.finish(run);
                eof = true;
                run.video_lane.push_eof();
                run.audio_lane.push_eof();
                run.sub_lane.push_eof();
                shared.demux_eof(true);
            }
            Ok(Err(e)) => {
                // A source stopped by `Player::drop` (or a terminal failure
                // elsewhere) fails the read: that ends the loop, it is not a
                // fresh playback error.
                if !shared.stopped.load(Ordering::SeqCst) && !shared.failed.load(Ordering::SeqCst) {
                    set_error(shared, format!("demux error: {e}"));
                }
                return;
            }
            Err(_) => {
                if !shared.failed.load(Ordering::SeqCst) {
                    set_error(shared, "demuxer panicked".into());
                }
                return;
            }
        }
    }
}

fn lanes_full(run: &Run<'_>) -> bool {
    lanes_full_queues(
        run.shared.video_priming(),
        run.video_thread.is_some(),
        run.video_lane.queued(run.video_tb),
        run.audio_thread.is_some(),
        run.audio_lane.queued(run.audio_tb),
        run.sub_lane.queued(run.sub_tb),
    )
}

fn lanes_full_queues(
    priming: bool,
    has_video: bool,
    video: (f64, usize),
    has_audio: bool,
    audio: (f64, usize),
    sub: (f64, usize),
) -> bool {
    let full = |(secs, bytes): (f64, usize), max_bytes: usize, pace: bool| {
        bytes >= max_bytes || (pace && secs >= QUEUE_MAX_SECS)
    };
    // Video that decodes slower than real time piles up in its lane while the
    // audio lane drains. Pacing video at QUEUE_MAX_SECS then parks the demuxer
    // before it reaches the next audio: the audio clock stops, the video
    // consumer waits on it, and playback freezes (2856x2160 AV1 on a Pixel 5a
    // stopped at 16.5 s with video 5.0 s queued, audio 0). Conversely, long
    // audio-heavy clusters (e.g. 10 s YouTube Opus clusters) can fill the audio
    // lane past QUEUE_MAX_SECS before the next video packet arrives, starving
    // video to 0 packets. While either A/V lane starves, the other lanes are
    // held by their byte bounds alone.
    let audio_starved = has_audio && audio.1 == 0;
    let video_starved = has_video && video.1 == 0;
    full(video, VIDEO_MAX_BYTES, !audio_starved)
        || full(audio, AUDIO_MAX_BYTES, !(priming || video_starved))
        || full(sub, SUB_MAX_BYTES, !(priming || audio_starved || video_starved))
}

fn do_seek(run: &mut Run<'_>, pending: SeekTarget, generation: u64, eof: &mut bool) {
    let shared = run.shared;
    let target = pending.target;
    // Convert to the seek stream's time base. The demuxer seeks the video
    // stream when present, else audio, else stream 0.
    let seek_stream = run.current_video.or(run.current_audio).unwrap_or(0);
    let tb = run
        .streams
        .iter()
        .find(|s| s.index == seek_stream)
        .map(|s| s.time_base)
        .unwrap_or_else(|| TimeBase::new(1, 1000));
    let ticks = tb.ticks_of(target.as_secs_f64());

    // `seek_target` keeps the newest request: the generation decides what
    // has been applied, so a seek arriving meanwhile is not lost.
    *shared.active_seek.lock() = Some(Seek {
        generation,
        target: target.as_secs_f64(),
        show_from: target.as_secs_f64(),
        origin: pending.origin,
    });
    run.video_lane.clear_for_seek(generation);
    run.audio_lane.clear_for_seek(generation);
    run.sub_lane.clear_for_seek(generation);
    run.last_non_audio = None;
    run.refresh_until = None;
    run.replay.clear();
    for (_, cache) in &mut run.subtitle_read_ahead { cache.clear(); }
    *eof = false;
    shared.demux_seeked(generation);

    let seek_res = seek(run, seek_stream, ticks);
    if shared.seek_gen.load(Ordering::SeqCst) != generation {
        return;
    }
    if let Err(err) = &seek_res
        && matches!(pending.origin, SeekOrigin::InternalRecovery { .. })
    {
        set_error(run.shared, format!("internal video recovery seek failed: {err}"));
        return;
    }
    if seek_res.is_ok() && Some(seek_stream) == run.current_video {
        let entered = enter_video(run, seek_stream, target.as_secs_f64(), ticks);
        if shared.seek_gen.load(Ordering::SeqCst) != generation {
            return;
        }
        if let Some(recovered) = entered {
            if let Some(seek) = shared.active_seek.lock().as_mut().filter(|s| s.generation == generation) {
                seek.show_from = tb.seconds_of(recovered);
            }
        } else if matches!(pending.origin, SeekOrigin::InternalRecovery { .. }) {
            // None show_from is valid (refresh / recovery-before-target). Validate
            // the already-selected replay landing; do not consume the next GOP.
            if let Some(stream) = run.streams.iter().find(|s| s.index == seek_stream) {
                if entry::checked(&stream.params) {
                    if let Some(kind) = first_replay_entry(run, seek_stream, &stream.params) {
                        if matches!(kind, entry::Entry::Dependent) {
                            if shared.seek_gen.load(Ordering::SeqCst) != generation {
                                return;
                            }
                            set_error(
                                run.shared,
                                "internal video recovery failed: dependent landing without recovery point".into(),
                            );
                        }
                    }
                }
            }
        }
        plan_seek_skips(run, seek_stream, generation);
    }
}

/// Reads on, into `Run::replay`, from the video's first random-access
/// packet after a seek's landing until `entry::Closure` settles which of
/// the packets before the seek's `show_from` the pictures shown from there
/// predict from, and hands the video pipeline the others to leave
/// undecoded (`SeekSkips`). Reads at most `ENTRY_READ_LIMIT` packets and
/// `VIDEO_MAX_BYTES` of video; where it stops early, every picture a later
/// packet may predict from is decoded.
///
/// No packet reaches the video lane until it returns, so the seek's
/// preview waits for the whole read from the landing to the target plus
/// the closure's read-ahead past it. It runs only for video the pipeline
/// decodes in software (a platform decoder takes every packet), and stops
/// planning when a newer seek or a stop arrives.
fn plan_seek_skips(run: &mut Run<'_>, video: u32, generation: u64) {
    let shared = run.shared;
    if !shared.software_video.load(Ordering::SeqCst) {
        return;
    }
    let streams = run.streams;
    let Some(stream) = streams.iter().find(|s| s.index == video) else { return };
    let Some(mut closure) = entry::Closure::new(&stream.params) else { return };
    let Some(show_from) = shared.active_seek.lock().filter(|s| s.generation == generation).map(|s| s.show_from) else {
        return;
    };
    let mut window: Vec<Option<i64>> = Vec::new();
    let (mut at, mut bytes) = (0, 0usize);
    while !closure.settled() {
        if at == run.replay.len() {
            if at >= ENTRY_READ_LIMIT || bytes > VIDEO_MAX_BYTES {
                break;
            }
            if shared.seek_gen.load(Ordering::SeqCst) != generation || shared.stopped.load(Ordering::SeqCst) {
                return;
            }
            let read = read_packet(run.demuxer);
            let more = matches!(read, Ok(Ok(_)));
            run.replay.push_back(read);
            if !more {
                break;
            }
        }
        let Ok(Ok(q)) = &run.replay[at] else { break };
        at += 1;
        let random_access = q.packet.flags.keyframe || q.metadata.container_keyframe;
        if q.packet.stream_index != video || (window.is_empty() && !random_access) {
            continue;
        }
        bytes += q.packet.data.len();
        let shown = q.packet.pts.map_or(true, |pts| stream.time_base.seconds_of(pts) >= show_from);
        if !closure.push(&q.packet.data, shown) {
            return;
        }
        window.push(q.packet.pts);
    }
    let needed = closure.needed();
    let mut kept: Vec<i64> = window.iter().zip(&needed).filter(|&(_, &n)| n).filter_map(|(pts, _)| *pts).collect();
    kept.sort_unstable();
    // A pts that a needed packet shares stays decoded.
    let mut pts: Vec<i64> = window
        .iter()
        .zip(&needed)
        .filter(|&(_, &n)| !n)
        .filter_map(|(pts, _)| *pts)
        .filter(|pts| kept.binary_search(pts).is_err())
        .collect();
    pts.sort_unstable();
    *shared.seek_skips.lock() = SeekSkips { generation, pts };
}

/// `Demuxer::seek_to`; returns the demuxer error string on failure. A panic is
/// recorded as the playback's error.
fn seek(run: &mut Run<'_>, stream: u32, ticks: i64) -> Result<(), String> {
    match std::panic::catch_unwind(AssertUnwindSafe(|| run.demuxer.seek_to(stream, ticks))) {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => Err(e.to_string()),
        Err(payload) => {
            let msg = format!("demuxer panicked during seek: {}", panic_message(payload));
            set_error(run.shared, msg.clone());
            Err(msg)
        }
    }
}

/// After the demuxer landed for a seek to `target` (seconds; `ticks` in the
/// video stream's time base): when the video's first random-access picture
/// there depends on earlier pictures, or is a recovery point that recovers
/// after the target (`entry`), seeks to the random-access point before it,
/// until one a decoder can start from or `LOOKBACK_SECS` before the target.
/// The reads go to `Run::replay`; the video pipeline drops the pictures
/// before the target as after any seek. Returns where the video shows from
/// when that is past the target: the seek could not go back past a
/// recovery point that recovers later, and its pictures before then are
/// never shown, as FFmpeg's decoder outputs none of them.
fn enter_video(run: &mut Run<'_>, video: u32, target: f64, ticks: i64) -> Option<i64> {
    let streams = run.streams;
    let stream = streams.iter().find(|s| s.index == video)?;
    if !entry::checked(&stream.params) {
        return None;
    }
    let (params, tb) = (&stream.params, stream.time_base);
    let late = |recovered: Option<i64>| recovered.filter(|&r| r > ticks);
    // When the first landing recovers, and the landing before this one.
    let mut first: Option<Option<i64>> = None;
    let mut previous: Option<i64> = None;
    loop {
        let (key, pts, kind) = read_to_random_access(run, video, params)?;
        let key = key?;
        let pts = pts?;
        let recovers = match kind {
            // A Refresh landing shown after the target (decode-order files indexed by dts) must walk back like a Dependent landing.
            entry::Entry::Refresh if pts > ticks => None,
            entry::Entry::Refresh => return None,
            entry::Entry::Recovery { .. } => match read_to_recovery(run, video, params) {
                Some(recovered) if recovered <= ticks => return None,
                recovered => recovered,
            },
            entry::Entry::Dependent => None,
        };
        let first_recovers = *first.get_or_insert(recovers);
        if tb.seconds_of(key) <= target - entry::LOOKBACK_SECS {
            return late(recovers);
        }
        match previous {
            // As far back as the demuxer goes.
            Some(e) if key == e => return late(recovers),
            // The demuxer went forward instead: back where the seek landed
            // first.
            Some(e) if key > e => {
                run.replay.clear();
                if let Err(err) = seek(run, video, ticks) {
                    eprintln!("enter_video re-seek failed: {err}");
                }
                return late(first_recovers);
            }
            _ => {}
        }
        previous = Some(key);
        run.replay.clear();
        if seek(run, video, key - 1).is_err() {
            run.replay.clear();
            if let Err(err) = seek(run, video, ticks) {
                eprintln!("enter_video fallback re-seek failed: {err}");
            }
            return late(first_recovers);
        }
    }
}

/// Reads at most this many packets, holding at most a video lane's bytes,
/// past a seek's landing looking for the video's first random-access
/// packet.
const ENTRY_READ_LIMIT: usize = 4096;

/// Reads on, into `Run::replay`, to the first random-access packet of
/// stream `video`: its container decode stamp (dts, else pts), used as the
/// walk-back seek key; its pts, the presentation time it is shown at; and
/// what decoding from it gives. `None` when the reads ended or reached
/// `ENTRY_READ_LIMIT` packets or `VIDEO_MAX_BYTES` first.
fn read_to_random_access(run: &mut Run<'_>, video: u32, params: &CodecParameters) -> Option<(Option<i64>, Option<i64>, entry::Entry)> {
    let mut bytes = 0usize;
    for _ in 0..ENTRY_READ_LIMIT {
        let read = read_packet(run.demuxer);
        let found = match &read {
            Ok(Ok(q)) if q.packet.stream_index == video && (q.packet.flags.keyframe || q.metadata.container_keyframe) => {
                // Use the container's decode stamp for walk-back seeking so repaired pts does not stall on the same keyframe.
                Some((q.packet.dts.or(q.packet.pts), q.packet.pts, entry::entry(params, &q.packet.data)))
            }
            Ok(Ok(q)) => {
                bytes += q.packet.data.len();
                None
            }
            _ => {
                run.replay.push_back(read);
                return None;
            }
        };
        run.replay.push_back(read);
        if found.is_some() || bytes > VIDEO_MAX_BYTES {
            return found;
        }
    }
    None
}


/// Inspect the first random-access video packet already held in `replay`
/// without reading further from the demuxer.
fn first_replay_entry(run: &Run<'_>, video: u32, params: &CodecParameters) -> Option<entry::Entry> {
    for read in &run.replay {
        if let Ok(Ok(q)) = read {
            if q.packet.stream_index == video
                && (q.packet.flags.keyframe || q.metadata.container_keyframe)
            {
                return Some(entry::entry(params, &q.packet.data));
            }
        }
    }
    None
}

/// Reads on, into `Run::replay`, from a recovery point (the latest read) to
/// the picture where it recovers (`entry::Recovery`): that picture's pts.
/// `None` when the reads ended or reached `ENTRY_READ_LIMIT` packets or
/// `VIDEO_MAX_BYTES` first.
fn read_to_recovery(run: &mut Run<'_>, video: u32, params: &CodecParameters) -> Option<i64> {
    let mut recovery = entry::Recovery::new();
    match run.replay.back() {
        Some(Ok(Ok(q))) if recovery.recovered(params, &q.packet.data) => return q.packet.pts,
        Some(Ok(Ok(_))) => {}
        _ => return None,
    }
    let mut bytes = 0usize;
    for _ in 0..ENTRY_READ_LIMIT {
        let read = read_packet(run.demuxer);
        let found = match &read {
            Ok(Ok(q)) => {
                bytes += q.packet.data.len();
                (q.packet.stream_index == video && recovery.recovered(params, &q.packet.data)).then_some(q.packet.pts)
            }
            _ => {
                run.replay.push_back(read);
                return None;
            }
        };
        run.replay.push_back(read);
        if let Some(pts) = found {
            return pts;
        }
        if bytes > VIDEO_MAX_BYTES {
            return None;
        }
    }
    None
}

/// Writes a selection snapshot into `State` without resurrecting a dead audio
/// lane: audio state changes only when the audio selection changed, so a
/// subtitle-only switch cannot undo an `audio_sink_failed` retirement. The
/// deferred device loss is resolved separately, only once a replacement lane
/// actually takes over.
fn apply_selection_state(
    shared: &SharedState,
    audio_changed: bool,
    wanted_audio: Option<u32>,
    wanted_subtitle: Option<u32>,
) {
    let mut st = shared.state.lock();
    if audio_changed {
        st.audio = wanted_audio;
    }
    st.subtitle = wanted_subtitle;
}

/// Switch the selected pipeline while keeping already-delivered picture and
/// subtitle packets intact; audio alone re-reads from the playback clock.
fn apply_selection_switch(run: &mut Run<'_>, active: &mut Vec<u32>) {
    let shared = run.shared;

    // The default audio track stays whatever else changes.
    let wanted_audio = match *shared.wanted_audio.lock() {
        AudioChoice::Default => run.current_audio,
        AudioChoice::Chosen(stream) => stream,
    };
    let wanted_subtitle = *shared.wanted_subtitle.lock();
    let audio_changed = wanted_audio != run.current_audio;
    let sub_changed = wanted_subtitle != run.current_subtitle;

    // The old thread goes first: a lane has one consumer, and nothing the
    // old pipeline still holds may reach a sink once the new stream is the
    // selected one.
    if audio_changed {
        shared.switching_audio(true);
        if let Some(old) = run.audio_thread.take() {
            old.retire(shared, run.audio_lane);
        }
    }
    if sub_changed {
        if let Some(old) = run.sub_thread.take() {
            old.retire(shared, run.sub_lane);
        }
    }

    // The video stream stays as opened: the public API cannot switch it.
    run.current_audio = wanted_audio;
    run.current_subtitle = wanted_subtitle;
    let time_base = |index: Option<u32>| {
        find_stream(run.streams, index)
            .map(|s| s.time_base)
            .unwrap_or_else(|| TimeBase::new(1, 1000))
    };
    run.audio_tb = time_base(wanted_audio);
    run.sub_tb = time_base(wanted_subtitle);

    apply_selection_state(shared, audio_changed, wanted_audio, wanted_subtitle);
    notify_changed(shared);

    if let Some(headless) = find_headless(Arc::as_ptr(&shared.backend) as *const () as usize) {
        let info = |idx: Option<u32>, kind: MediaType| {
            idx.and_then(|i| {
                run.streams
                    .iter()
                    .find(|s| s.index == i && s.params.media_type == kind)
                    .map(|s| (i, s.params.codec_id.as_str().to_string()))
            })
        };
        headless.set_active_streams(
            info(run.current_video, MediaType::Video),
            info(run.current_audio, MediaType::Audio),
            info(run.current_subtitle, MediaType::Subtitle),
            run.options.realtime,
        );
    }

    *active = [run.current_video, run.current_audio, run.current_subtitle]
        .into_iter()
        .flatten()
        .collect();
    active.extend(run.subtitle_read_ahead.iter().map(|(index, _)| *index));
    active.sort_unstable();
    active.dedup();
    run.demuxer.set_active_streams(active);

    let realtime = run.options.realtime;
    if audio_changed {
        let stream = find_stream(run.streams, run.current_audio)
            .filter(|s| s.params.media_type == MediaType::Audio);
        if let Some(stream) = stream {
            let target = shared.master.now().unwrap_or_default();
            let refresh = if !sub_changed && run.replay.is_empty() {
                run.current_video.zip(run.last_non_audio)
                    .filter(|(_, fence)| Some(fence.0) == run.current_video
                        || run.subtitle_read_ahead.iter().any(|(index, _)| *index == fence.0))
                    .filter(|(video, _)| {
                        seek(run, *video, run.video_tb.ticks_of(target.as_secs_f64())).is_ok()
                    })
                    .map(|(_, fence)| fence)
            } else {
                None
            };
            if let Some(fence) = refresh {
                run.refresh_until = Some(fence);
                shared.pipe_pending(Pipe::Audio, shared.seek_gen.load(Ordering::SeqCst));
            } else {
                shared.request_seek(target);
            }
            run.audio_thread = spawn_audio(shared, stream, run.audio_lane, run.demux_cv, realtime, refresh.map(|_| target));
        }
        shared.switching_audio(false);
        if run.audio_thread.is_some() {
            // The replacement thread is running, but its decoder or output can
            // still fail: a deferred device loss stays pending until the
            // output actually opens (`audio_output_opened`), or until a lane
            // retirement resolves it under the `state` lock.
        } else {
            // No audio consumer remains (deselection, no backend sink, or the
            // replacement thread could not start): retire the lane and, if
            // that removed the last media lane, surface a deferred device loss
            // under the `state` lock.
            if let Some(terminal) = retire_media_lane(shared, None, false, true) {
                set_error(shared, terminal);
            }
        }
    }
    // Subtitles beside video or audio, running or new, end with them.
    shared.beside_media.store(run.video_thread.is_some() || run.audio_thread.is_some(), Ordering::SeqCst);
    if sub_changed {
        let stream = find_stream(run.streams, run.current_subtitle)
            .filter(|s| s.params.media_type == MediaType::Subtitle);
        if let Some(stream) = stream {
            run.sub_thread = spawn_subtitles(shared, stream, run.sub_lane, run.demux_cv, realtime, &run.options.fonts, run.demuxer.attachments(), false);
            // Reuse only not-yet-started cues: switching does not resurrect
            // the state that was already up, nor seek any media pipeline.
            let now = shared.master.now().unwrap_or_default().as_secs_f64();
            if let Some((_, cache)) = run.subtitle_read_ahead.iter().find(|(index, _)| Some(*index) == run.current_subtitle) {
                for packet in cache.iter().filter(|p| subtitle_start(&p.packet) > now) {
                    run.sub_lane.push(packet.clone());
                }
            }
        }
    }

}

fn subtitle_start(packet: &Packet) -> f64 {
    packet.time_base.seconds_of(packet.pts.or(packet.dts).unwrap_or(0))
}

/// The terminal diagnostic for a permanent audio-sink failure (device lost).
const AUDIO_SINK_FAILED: &str = "audio output failed: device lost";

/// Retires the named media lanes under one `state` lock and, when no media
/// lane survives, resolves a deferred device loss into the terminal diagnostic
/// to publish. `message` (if any) is the nonfatal warning the retirement
/// records. Keeping the clear and the last-lane decision in one lock means a
/// concurrent retirement in the opposite order cannot leave both lanes
/// cleared with the deferred terminal failure unpublished.
fn retire_media_lane(
    shared: &SharedState,
    message: Option<String>,
    video: bool,
    audio: bool,
) -> Option<String> {
    let mut st = shared.state.lock();
    if let Some(message) = message {
        st.error.get_or_insert(message);
    }
    if video {
        st.video = None;
        st.video_size = None;
        st.video_pixel_aspect = None;
        st.video_fps = None;
    }
    if audio {
        st.audio = None;
    }
    if st.video.is_none() && st.audio.is_none() && shared.audio_failure_deferred.swap(false, Ordering::SeqCst) {
        Some(AUDIO_SINK_FAILED.to_string())
    } else {
        None
    }
}

/// Records that an audio output actually opened: a device loss deferred onto
/// the retiring video lane is resolved only here, once a replacement output is
/// usable — not when `spawn_audio` returns a thread handle, because decoder
/// creation can still fail before the sink opens.
fn audio_output_opened(shared: &SharedState) {
    shared.audio_failure_deferred.store(false, Ordering::SeqCst);
}

/// Retires only the audio lane (a skipped or failed track while a video lane
/// still plays): the warning stays in `State.error` and the rest plays on. If
/// clearing the audio lane removed the last media lane, a deferred device loss
/// is surfaced as the terminal error instead.
fn audio_failed(shared: &SharedState, message: String) {
    let deferred = retire_media_lane(shared, Some(message), false, true);
    if let Some(terminal) = deferred {
        set_error(shared, terminal);
    } else {
        notify_changed(shared);
    }
}

/// A permanent audio-sink failure (device lost). With a video lane still
/// playing, retire only the audio and defer the terminal failure onto the
/// video lane's retirement; with no video lane left, publish it now. The clear
/// and the surviving-video check share one `state` lock so a concurrent
/// `retire_video` cannot leave both lanes cleared with no terminal failure
/// published (the live demux would keep pulling and `wait` stay blocked).
fn audio_sink_failed(shared: &SharedState) {
    let message = AUDIO_SINK_FAILED.to_string();
    let last = {
        let mut st = shared.state.lock();
        st.error.get_or_insert(message.clone());
        st.audio = None;
        if st.video.is_none() {
            true
        } else {
            shared.audio_failure_deferred.store(true, Ordering::SeqCst);
            false
        }
    };
    if last {
        set_error(shared, message);
    } else {
        notify_changed(shared);
    }
}

/// No decoder here plays this stream: the platform decoders refused it (a
/// Pi 4 TV refuses 7680x4320 HEVC, for example) and the build has no software
/// decoder for its codec. The message names the codec and the frame size, so
/// a viewer can tell "this TV can't play 8K" from a missing codec.
fn video_decoder_failed(shared: &SharedState, params: &CodecParameters, error: oxideav_core::Error) {
    if matches!(error, oxideav_core::Error::CodecNotFound(_)) {
        let size = match (params.width, params.height) {
            (Some(w), Some(h)) => format!(" at {w}x{h}"),
            _ => String::new(),
        };
        let codec = params.codec_id.as_str();
        retire_video(
            shared,
            format!("this device can't decode {codec} video{size} (no video decoder found: {error})"),
        );
    } else {
        set_error(shared, format!("video software decoder fallback failed: {error}"));
    }
}

/// Retires only the video stream, as for unsupported video: the warning stays
/// in `State.error` and decodable audio plays on. If the audio lane is gone
/// and a device loss was deferred onto it, this retirement removes the last
/// lane: surface that deferred terminal failure under the same `state` lock
/// that cleared the video, so the decision cannot race `audio_sink_failed`.
fn retire_video(shared: &SharedState, message: String) {
    let deferred = retire_media_lane(shared, Some(message), true, false);
    if let Some(terminal) = deferred {
        set_error(shared, terminal);
    } else {
        notify_changed_now(shared);
    }
}

fn record_trim_fallbacks(shared: &SharedState, trimmer: &mut Trimmer<Chunk>) {
    let fallbacks = trimmer.take_fallbacks();
    if !fallbacks.is_empty() {
        shared.state.lock().audio_trim_fallbacks.add(fallbacks);
    }
}

/// Packet lanes → decoder → sink, for one audio stream. The sink follows the
/// clock's run state (`play`/`pause`); while the clock stands still, PCM goes
/// out only up to `PREROLL` past it. From its first samples of each seek the
/// output's clock leads the playback. At EOF the pipeline ends once its last
/// samples are heard; it ends early when the player stops or a selection
/// switch sets `retired`. The encoder delay and end padding the container
/// declares (`PacketMetadata::audio_trim`) never reach the sink: they come
/// off the decoder's output through `audio_trim`, as `refcheck` removes
/// them, so the reference tests check what plays. A decoder's own start
/// delay comes off there too, once, unless the container's skip replaces it.
fn run_audio_thread(
    stream: StreamInfo,
    sink: &mut dyn AudioSink,
    lane: Arc<Lane>,
    demux_cv: Arc<Condvar>,
    shared: Arc<SharedState>,
    realtime: bool,
    retired: Arc<AtomicBool>,
    start_at: Option<Duration>,
) {
    sink.set_realtime(realtime);
    let mut decoder_params = stream.params.clone();
    if decoder_params.codec_id.as_str() == "midi" {
        if let Some(path) = &shared.soundfont {
            let Some(path) = path.to_str() else {
                audio_failed(&shared, "MIDI SoundFont path is not valid UTF-8".into());
                return;
            };
            decoder_params.options.insert("soundfont", path);
        }
    }
    if shared.steep_dsd_filter && decoder_params.codec_id.as_str().starts_with("dsd_") {
        decoder_params.options.insert("dsd_mode", "steep64");
    }
    // In `Auto` and `Passthrough`, offer AC-3, E-AC-3, DTS/DTS-HD MA, and TrueHD/MLP
    // compressed bitstreams to the sink first: Android TV HDMI eARC AVRs receive pure
    // IEC 61937 MAT/DTS-HD bitstreams and Apple receives AC-3/E-AC-3 Atmos, while any
    // non-passthrough endpoint declines cleanly and falls straight back to bit-exact PCM.
    let try_passthrough = match shared.audio_mode {
        AudioOutputMode::Auto | AudioOutputMode::Passthrough => {
            matches!(stream.params.codec_id.as_str(), "ac3" | "eac3" | "dts" | "truehd" | "mlp")
        }
        AudioOutputMode::BitPerfectPcm | AudioOutputMode::Stereo => false,
    };
    let (mut pending, mut pending_eof, mut seen_seek, present_from) = if try_passthrough {
        match play_compressed(&stream, sink, &lane, &demux_cv, &shared, realtime, &retired, start_at) {
            Passthrough::Played => return,
            Passthrough::Declined {
                pending,
                at_eof,
                seek_gen,
                present_from,
            } => (pending, at_eof, seek_gen, present_from),
        }
    } else {
        (VecDeque::new(), false, shared.seek_gen.load(Ordering::SeqCst), None)
    };
    let decoder_delay = audio_trim::take_decoder_delay(&mut decoder_params);
    let mut decoder = match make_decoder(&shared.ctx, &decoder_params) {
        Ok(d) => d,
        Err(e) => {
            // No decoder: the track is skipped (still listed in `tracks`)
            // and the rest plays on.
            let message = if decoder_params.codec_id.as_str() == "midi" {
                format!("MIDI playback failed: {e}")
            } else {
                format!("no audio decoder found: {e}")
            };
            audio_failed(&shared, message);
            return;
        }
    };

    let initial_format = stream
        .params
        .sample_format
        .map(PcmFormat::from_sample_format)
        .unwrap_or(PcmFormat::F32);
    let use_declick = realtime && shared.audio_mode != AudioOutputMode::BitPerfectPcm;
    let mut out = AudioOut {
        rate: stream.params.sample_rate.unwrap_or(48000),
        layout: stream.params.resolved_layout().unwrap_or(ChannelLayout::Stereo),
        format: initial_format,
        open: false,
        written: Written::default(),
        seen_seek_target: 0,
        primed: None,
        start_at: match (start_at, present_from) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        },
        fade_in: if use_declick && start_at.is_some() {
            crate::declick::PcmFadeIn::armed()
        } else {
            crate::declick::PcmFadeIn::idle()
        },
    };
    // The output may come from the previous track: none of that plays on.
    sink.flush();
    // Lossless codecs whose container header omits `sample_format` (e.g. TrueHD/MLP in MKV,
    // which decodes S32/S16 rather than F32) open once on the first decoded chunk so the
    // renderer is not opened as F32 and immediately torn down and reopened as S32.
    if stream.params.sample_format.is_some() {
        out.open = sink.open_pcm(out.rate, out.layout, out.format, shared.audio_mode).is_ok();
        if out.open {
            audio_output_opened(&shared);
            let desc = describe_pcm_output(out.format, out.rate, out.layout, shared.audio_mode, sink.output_channels());
            if shared.state.lock().audio_output.replace(desc.clone()) != Some(desc) {
                notify_changed(&shared);
            }
        }
    }
    let is_mlp_family = matches!(decoder_params.codec_id.as_str(), "truehd" | "mlp");
    let mut preseek_mlp_gop: Vec<QueuedPacket> = Vec::new();
    let mut preseek_replay: VecDeque<QueuedPacket> = VecDeque::new();
    let mut starved = false;
    let mut consecutive_errors = 0;
    let mut trimmer: Trimmer<Chunk> = Trimmer::with_decoder_delay(decoder_delay);
    let mut kept: Vec<Chunk> = Vec::new();
    // Where the decoder's output so far ends: where a frame without a pts
    // of its own starts.
    let mut decoded_end: Option<f64> = None;
    let mut output_stream = stream.clone();
    let mut output_watch = OutputParamsWatch::new();
    let quit = || shared.stopped.load(Ordering::SeqCst) || retired.load(Ordering::SeqCst);

    while !quit() {
        if !realtime {
            // Nothing waits on the clock: park while paused instead.
            shared.wait_while_paused(&retired);
            if quit() {
                break;
            }
        }
        sync_audio_sink(sink, &shared, &mut out.written.running);
        if realtime && let Some(at) = sink.take_recovery_position() {
            if shared.request_audio_recovery_seek(at, seen_seek) {
                continue;
            }
        }

        // Seek generation: start the decoder, the trims and the sink over,
        // drop pre-target output after the demuxer's seek lands.
        let gen_now = shared.seek_gen.load(Ordering::SeqCst);
        if gen_now != seen_seek {
            seen_seek = gen_now;
            pending.clear();
            pending_eof = false;
            sink.flush();
            out.written.running = None;
            out.start_at = None;
            out.written.end = None;
            if use_declick {
                out.fade_in.arm();
            }
            trimmer.reset();
            decoded_end = None;
            preseek_mlp_gop.clear();
            preseek_replay.clear();
            decoder = match make_decoder(&shared.ctx, &decoder_params) {
                Ok(d) => d,
                Err(e) => {
                    audio_failed(&shared, format!("audio decoder failed to restart: {e}"));
                    return;
                }
            };
            consecutive_errors = 0;
            output_stream.params = stream.params.clone();
            output_watch.reset();
        }

        // Pull a packet; the EOF marker ends this pipeline.
        let applied = out.written.running;
        let woken = || quit() || Some(shared.running()) != applied;
        let report = |dry| shared.pipe_starved(Pipe::Audio, dry);
        let (popped, from_pending) = if let Some(replayed) = preseek_replay.pop_front() {
            (Pop::Packet(replayed), false)
        } else if let Some(packet) = pending.pop_front() {
            (Pop::Packet(packet), true)
        } else if pending_eof {
            pending_eof = false;
            (Pop::Eof, false)
        } else {
            (lane.pop(seen_seek, &demux_cv, woken, &mut starved, report), false)
        };
        let QueuedPacket { packet, metadata } = match popped {
            Pop::Packet(p) => p,
            Pop::Wake => continue,
            Pop::Eof => {
                // Drain the decoder's tail into the sink. The last packet's
                // span ends first: drained frames take that packet's trims
                // frame by frame, as libavcodec's do (audio_trim::Trimmer::
                // drain). What the trimmer still holds after that is the
                // stream's end padding.
                trimmer.drain(&mut kept);
                let _ = decoder.flush();
                let mut packet_pts = None;
                while !quit() {
                    let recv = std::panic::catch_unwind(AssertUnwindSafe(|| decoder.receive_frame()));
                    let af = match recv {
                        Ok(Ok(Frame::StreamParams(params))) => {
                            output_watch.observe(decoder.as_ref(), &mut output_stream.params);
                            output_stream.params.merge_output_params(&params);
                            continue;
                        }
                        Ok(Ok(Frame::Audio(af))) => af,
                        Ok(Ok(_)) => continue,
                        _ => break,
                    };
                    // An empty frame ends the tail: a decoder may return
                    // them forever.
                    if af.samples == 0 {
                        break;
                    }
                    output_watch.observe(decoder.as_ref(), &mut output_stream.params);
                    let chunk = decoded_chunk(decoder.as_ref(), &output_stream, &af, &mut packet_pts, &mut decoded_end);
                    trimmer.frame(chunk, af.pts, &mut kept);
                    record_trim_fallbacks(&shared, &mut trimmer);
                    match present_kept(sink, &shared, &mut out, &mut kept, seen_seek, realtime, &retired) {
                        PcmOutcome::Written => {}
                        PcmOutcome::Stale => break,
                        PcmOutcome::SinkFailed => {
                            audio_sink_failed(&shared);
                            return;
                        }
                    }
                }
                // A tail the trimmer held as padding but finds too short for
                // it plays (FFmpeg ignores such padding).
                trimmer.finish(&mut kept);
                record_trim_fallbacks(&shared, &mut trimmer);
                // A retired or stopped consumer must not reopen or write its
                // sink with the tail: present only while the lane is wanted.
                if !quit() {
                    let tail = present_kept(sink, &shared, &mut out, &mut kept, seen_seek, realtime, &retired);
                    if matches!(tail, PcmOutcome::SinkFailed) {
                        audio_sink_failed(&shared);
                        return;
                    }
                    if matches!(tail, PcmOutcome::Written) {
                        // Squeeze every last coalesced drop into the renderer before waiting on the clock.
                        while !quit() && shared.seek_gen.load(Ordering::SeqCst) == seen_seek {
                            sync_audio_sink(sink, &shared, &mut out.written.running);
                            if realtime && let Some(at) = sink.take_recovery_position() {
                                let _ = shared.request_audio_recovery_seek(at, seen_seek);
                                break;
                            }
                            match sink.drain() {
                                Ok(true) | Err(_) => break,
                                Ok(false) => {
                                    if realtime && let Some(at) = sink.take_recovery_position() {
                                        let _ = shared.request_audio_recovery_seek(at, seen_seek);
                                        break;
                                    }
                                    if !shared.wait_output(seen_seek, &retired) {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
                // The output plays what it holds before the pipeline ends:
                // the audio leads the clock up to its last sample, and the
                // playback ends after that sample is heard.
                if let (true, Some(end), Some(leads)) = (realtime, out.written.end, out.written.leads) {
                    if leads == seen_seek {
                        shared.wait_heard(end, seen_seek, &retired, |running| {
                            if out.written.running != Some(running) {
                                if running { sink.play(); } else { sink.pause(); }
                                out.written.running = Some(running);
                            }
                            if let Some(at) = sink.take_recovery_position() {
                                let _ = shared.request_audio_recovery_seek(at, seen_seek);
                            }
                        });
                    }
                }
                if shared.seek_gen.load(Ordering::SeqCst) != seen_seek { continue; }
                break;
            }
        };

        // After a seek into a long video GOP, TrueHD/MLP carries ~1,200 access units per
        // second, with self-contained Major Sync headers (`0xF872_6FBA`/`0xF872_6FBB`) every
        // ~33-100 ms. Keep only the access units since the latest Major Sync prior to the
        // seek target so pre-seek audio fast-forwards in microseconds while still decoding
        // bit-exact lossless samples from the last Major Sync before `target`.
        if is_mlp_family
            && !from_pending
            && preseek_replay.is_empty()
            && (out.start_at.is_some() || out.seen_seek_target != seen_seek)
        {
            let seek_target = out.start_at.map(|at| at.as_secs_f64()).or_else(|| {
                shared
                    .active_seek
                    .lock()
                    .as_ref()
                    .filter(|seek| seek.generation > out.seen_seek_target)
                    .map(|seek| seek.target)
            });
            if let Some(target) = seek_target {
                let pkt_secs = packet
                    .pts
                    .or(packet.dts)
                    .filter(|_| stream.time_base.is_valid())
                    .map(|ts| stream.time_base.seconds_of(ts).max(0.0));
                if let Some(ps) = pkt_secs {
                    if ps + 0.005 < target && preseek_mlp_gop.len() < 160 {
                        let d = &packet.data;
                        if d.len() >= 32
                            && (u32::from_be_bytes([d[4], d[5], d[6], d[7]]) & 0xffff_fffe)
                                == 0xf872_6fba
                        {
                            preseek_mlp_gop.clear();
                        }
                        preseek_mlp_gop.push(QueuedPacket { packet, metadata });
                        continue;
                    }
                }
                if !preseek_mlp_gop.is_empty() {
                    preseek_replay.extend(preseek_mlp_gop.drain(..));
                    preseek_replay.push_back(QueuedPacket { packet, metadata });
                    continue;
                }
            }
        }

        // Decode one packet under catch_unwind. A decoder that panics or
        // errors 3 times in a row on this stream disables it: the track goes
        // silent but playback continues.
        let send_res = std::panic::catch_unwind(AssertUnwindSafe(|| decoder.send_packet(&packet)));
        match send_res {
            Ok(Ok(())) => {
                consecutive_errors = 0;
                trimmer.packet(&packet, metadata.audio_trim);
                record_trim_fallbacks(&shared, &mut trimmer);
            }
            Ok(Err(_)) | Err(_) => {
                consecutive_errors += 1;
                if consecutive_errors >= 3 {
                    audio_failed(&shared, format!("audio decoder failed 3 times on stream {}", stream.index));
                    return;
                }
                continue;
            }
        }

        // A decoder that does not stamp its frames gets the packet's time
        // for the first one; the rest continue where the previous ended.
        let mut packet_pts = packet.pts;
        loop {
            if quit() {
                return;
            }
            let recv_res =
                std::panic::catch_unwind(AssertUnwindSafe(|| decoder.receive_frame()));
            let frame = match recv_res {
                Ok(Ok(Frame::StreamParams(params))) => {
                    output_watch.observe(decoder.as_ref(), &mut output_stream.params);
                    output_stream.params.merge_output_params(&params);
                    continue;
                }
                Ok(Ok(f)) => {
                    consecutive_errors = 0;
                    f
                }
                Ok(Err(oxideav_core::Error::NeedMore))
                | Ok(Err(oxideav_core::Error::Eof)) => break,
                Ok(Err(_)) | Err(_) => {
                    consecutive_errors += 1;
                    if consecutive_errors >= 3 {
                        audio_failed(&shared, format!("audio decoder failed 3 times on stream {}", stream.index));
                        return;
                    }
                    break;
                }
            };
            let Frame::Audio(af) = frame else { continue };
            output_watch.observe(decoder.as_ref(), &mut output_stream.params);
            // Chunks retain their own rate/layout through trimming. The existing
            // present_audio path reopens only when the first new-shape PCM plays.
            let chunk = decoded_chunk(decoder.as_ref(), &output_stream, &af, &mut packet_pts, &mut decoded_end);
            trimmer.frame(chunk, af.pts, &mut kept);
            record_trim_fallbacks(&shared, &mut trimmer);
            match present_kept(sink, &shared, &mut out, &mut kept, seen_seek, realtime, &retired) {
                PcmOutcome::Written => {}
                PcmOutcome::Stale => {
                    // Stopped, retired or a seek: the rest of this packet is stale.
                    break;
                }
                PcmOutcome::SinkFailed => {
                    audio_sink_failed(&shared);
                    return;
                }
            }
        }
    }
}

enum Passthrough {
    /// The stream played through to its end, a stop, or a retirement.
    Played,
    /// The output plays PCM: decode `pending` packets in order, and if `at_eof`
    /// is set, synthesize EOF after draining `pending` because `play_compressed`
    /// already consumed the lane's single EOF sentinel for `seek_gen`.
    /// When `present_from` is `Some(at)`, leading packets in `pending` before `at`
    /// are decode-only preroll (such as a TrueHD/MLP Major Sync group) whose
    /// already-presented samples before `at` are trimmed during PCM presentation.
    Declined {
        pending: VecDeque<QueuedPacket>,
        at_eof: bool,
        seek_gen: u64,
        present_from: Option<Duration>,
    },
}

struct InFlightPacket {
    packet: QueuedPacket,
    /// Presentation start time (`at`) of this compressed packet.
    start: Duration,
    /// Presentation end time (`at + span`) of this compressed packet.
    end: Duration,
}

/// Bounds unplayed compressed packet retention when a sink reports no confirmed
/// presentation progress. Covers a full 6-slot Dolby MAT ring (~144 TrueHD AUs)
/// plus hardware DMA tail.
const MAX_IN_FLIGHT_PACKETS: usize = 256;
/// Bounds retained TrueHD/MLP decode-only preroll packets since the latest Major Sync.
const MAX_MLP_PREROLL_PACKETS: usize = 256;

#[inline]
fn is_mlp_major_sync(data: &[u8]) -> bool {
    data.len() >= 8
        && (u32::from_be_bytes([data[4], data[5], data[6], data[7]]) & 0xffff_fffe) == 0xf872_6fba
}

fn record_mlp_preroll(mlp_preroll: &mut Vec<InFlightPacket>, pruned: InFlightPacket) {
    if is_mlp_major_sync(&pruned.packet.packet.data) {
        mlp_preroll.clear();
        mlp_preroll.push(pruned);
    } else if !mlp_preroll.is_empty() && mlp_preroll.len() < MAX_MLP_PREROLL_PACKETS {
        mlp_preroll.push(pruned);
    }
}

/// Prunes in-flight packets strictly against the sink's hardware-confirmed
/// presentation watermark (never wall-clock extrapolation) so a stalled sink
/// cannot drop unplayed audio. For TrueHD/MLP, retains pruned packets since the
/// latest Major Sync as decode-only preroll for dependent minor-sync tail frames.
/// Returns the confirmed watermark so fallback can trim mid-AU already-heard samples.
fn prune_confirmed_in_flight(
    in_flight: &mut VecDeque<InFlightPacket>,
    mlp_preroll: &mut Vec<InFlightPacket>,
    is_mlp_family: bool,
    sink: &mut dyn AudioSink,
) -> Option<Duration> {
    let confirmed = sink.confirmed_presentation()?;
    while in_flight.front().is_some_and(|p| p.end <= confirmed) {
        let Some(pruned) = in_flight.pop_front() else {
            break;
        };
        if is_mlp_family {
            record_mlp_preroll(mlp_preroll, pruned);
        }
    }
    Some(confirmed)
}

fn build_fallback_pending(
    in_flight: VecDeque<InFlightPacket>,
    mlp_preroll: Vec<InFlightPacket>,
    triggering: Option<(QueuedPacket, Duration)>,
    confirmed: Option<Duration>,
    is_mlp_family: bool,
) -> (VecDeque<QueuedPacket>, Option<Duration>) {
    let first_unplayed_start = in_flight
        .front()
        .map(|p| p.start)
        .or_else(|| triggering.as_ref().map(|&(_, start)| start));
    let first_unplayed_is_major_sync = in_flight
        .front()
        .map(|p| is_mlp_major_sync(&p.packet.packet.data))
        .or_else(|| triggering.as_ref().map(|(q, _)| is_mlp_major_sync(&q.packet.data)))
        .unwrap_or(true);

    let mut pending = VecDeque::new();
    // Trim fallback PCM at the actual confirmed presentation watermark whenever
    // confirmation landed mid-packet/mid-AU past `first_unplayed_start`, so zero
    // already-presented samples replay.
    let mut present_from = confirmed.filter(|&c| {
        first_unplayed_start.is_some_and(|start| c > start)
    });
    if is_mlp_family && !first_unplayed_is_major_sync && !mlp_preroll.is_empty() {
        let preroll_floor = match (first_unplayed_start, mlp_preroll.last().map(|p| p.end)) {
            (Some(start), Some(end)) => Some(start.max(end)),
            (a, b) => a.or(b),
        };
        present_from = match (present_from, preroll_floor) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        pending.extend(mlp_preroll.into_iter().map(|p| p.packet));
    }
    pending.extend(in_flight.into_iter().map(|p| p.packet));
    if let Some((q, _)) = triggering {
        pending.push_back(q);
    }
    (pending, present_from)
}

/// Plays `stream` compressed through `sink`, packet by packet, with the
/// bookkeeping `write_pcm` keeps for PCM: the clock's run state, seeks, the
/// pre-target drop (whole packets: the one holding the target plays), the
/// realtime preroll, and where the written audio ends.
fn play_compressed(
    stream: &StreamInfo,
    sink: &mut dyn AudioSink,
    lane: &Lane,
    demux_cv: &Condvar,
    shared: &SharedState,
    realtime: bool,
    retired: &AtomicBool,
    mut start_at: Option<Duration>,
) -> Passthrough {
    let quit = || shared.stopped.load(Ordering::SeqCst) || retired.load(Ordering::SeqCst);
    let rate = f64::from(stream.params.sample_rate.unwrap_or(48000).max(1));
    let mut written = Written::default();
    let mut seen_seek = shared.seek_gen.load(Ordering::SeqCst);
    let mut seen_seek_target = 0;
    let mut starved = false;
    let mut opened = false;
    let is_mlp_family = matches!(stream.params.codec_id.as_str(), "truehd" | "mlp");
    let mut in_flight: VecDeque<InFlightPacket> = VecDeque::new();
    let mut mlp_preroll: Vec<InFlightPacket> = Vec::new();
    sink.flush();
    'packets: while !quit() {
        if !realtime {
            shared.wait_while_paused(retired);
            if quit() {
                break;
            }
        }
        sync_audio_sink(sink, shared, &mut written.running);
        if realtime && let Some(at) = sink.take_recovery_position() {
            if shared.request_audio_recovery_seek(at, seen_seek) {
                continue;
            }
        }
        let gen_now = shared.seek_gen.load(Ordering::SeqCst);
        if gen_now != seen_seek {
            seen_seek = gen_now;
            in_flight.clear();
            mlp_preroll.clear();
            sink.flush();
            written.running = None;
            written.end = None;
            start_at = None;
        }
        let applied = written.running;
        let woken = || quit() || Some(shared.running()) != applied;
        let report = |dry| shared.pipe_starved(Pipe::Audio, dry);
        let queued = match lane.pop(seen_seek, demux_cv, woken, &mut starved, report) {
            Pop::Packet(p) => p,
            Pop::Wake => continue,
            Pop::Eof => {
                while !quit() && shared.seek_gen.load(Ordering::SeqCst) == seen_seek {
                    sync_audio_sink(sink, shared, &mut written.running);
                    if realtime && let Some(at) = sink.take_recovery_position() {
                        let _ = shared.request_audio_recovery_seek(at, seen_seek);
                        break;
                    }
                    match sink.drain() {
                        Ok(true) => break,
                        Err(SinkError::Fallback(_)) => {
                            let confirmed = prune_confirmed_in_flight(
                                &mut in_flight,
                                &mut mlp_preroll,
                                is_mlp_family,
                                sink,
                            );
                            written.reopen(shared);
                            if in_flight.is_empty() {
                                // Every packet was confirmed presented before EOF drain fell back:
                                // finish cleanly without replaying already-heard audio to PCM.
                                if shared.seek_gen.load(Ordering::SeqCst) != seen_seek {
                                    return Passthrough::Declined {
                                        pending: VecDeque::new(),
                                        at_eof: false,
                                        seek_gen: seen_seek,
                                        present_from: None,
                                    };
                                }
                                return Passthrough::Played;
                            }
                            let (pending, present_from) = build_fallback_pending(
                                in_flight,
                                mlp_preroll,
                                None,
                                confirmed,
                                is_mlp_family,
                            );
                            return Passthrough::Declined {
                                pending,
                                at_eof: true,
                                seek_gen: seen_seek,
                                present_from,
                            };
                        }
                        Err(_) => {
                            written.reopen(shared);
                            break;
                        }
                        Ok(false) => {
                            if realtime && let Some(at) = sink.take_recovery_position() {
                                let _ = shared.request_audio_recovery_seek(at, seen_seek);
                                break;
                            }
                            if !shared.wait_output(seen_seek, retired) {
                                break;
                            }
                        }
                    }
                }
                // The output plays what it holds before the pipeline ends.
                if let (true, Some(end), Some(leads)) = (realtime, written.end, written.leads) {
                    if leads == seen_seek {
                        shared.wait_heard(end, seen_seek, retired, |running| {
                            if written.running != Some(running) {
                                if running { sink.play(); } else { sink.pause(); }
                                written.running = Some(running);
                            }
                            if let Some(at) = sink.take_recovery_position() {
                                let _ = shared.request_audio_recovery_seek(at, seen_seek);
                            }
                        });
                    }
                }
                if shared.seek_gen.load(Ordering::SeqCst) != seen_seek {
                    continue;
                }
                break;
            }
        };
        if !opened {
            match sink.open_compressed_with_mode(
                &stream.params,
                &queued.packet.data,
                shared.audio_mode,
            ) {
                Ok(true) => {
                    opened = true;
                    let sr_khz = f64::from(stream.params.sample_rate.unwrap_or(48_000)) / 1000.0;
                    let desc = format!(
                        "Passthrough · {} ({sr_khz:.1} kHz)",
                        stream.params.codec_id.as_str().to_uppercase()
                    );
                    if shared.state.lock().audio_output.replace(desc.clone()) != Some(desc) {
                        notify_changed(shared);
                    }
                }
                _ => {
                    let mut pending = VecDeque::with_capacity(1);
                    pending.push_back(queued);
                    return Passthrough::Declined {
                        pending,
                        at_eof: false,
                        seek_gen: seen_seek,
                        present_from: None,
                    };
                }
            }
        }
        let packet = &queued.packet;
        let frames = crate::iec61937::packet_frame_samples(
            stream.params.codec_id.as_str(),
            &packet.data,
            stream.params.sample_rate.unwrap_or(48_000),
        );
        let span = f64::from(frames) / rate;
        let start = match packet.pts {
            Some(pts) => packet.time_base.seconds_of(pts),
            None => written.end.map_or(0.0, |end| end.as_secs_f64()),
        };
        if start + span <= 0.0 {
            continue;
        }
        let target = start_at.map(|t| t.as_secs_f64()).or_else(|| {
            shared.active_seek.lock().as_ref()
                .filter(|seek| seek.generation > seen_seek_target)
                .map(|seek| seek.target)
        });
        if let Some(target) = target {
            if start + span <= target {
                continue;
            }
            seen_seek_target = seen_seek;
        }
        let Some(at) = nonneg_secs_to_duration(start) else {
            continue;
        };
        loop {
            if quit() {
                break 'packets;
            }
            sync_audio_sink(sink, shared, &mut written.running);
            if realtime && let Some(at) = sink.take_recovery_position() {
                let _ = shared.request_audio_recovery_seek(at, seen_seek);
                continue 'packets;
            }
            if realtime {
                let ahead = (written.leads != Some(seen_seek)).then_some(Duration::ZERO);
                match shared.preroll(at, written.running, ahead, seen_seek, retired) {
                    Preroll::Go => {}
                    Preroll::Resync => continue,
                    Preroll::Abort => continue 'packets,
                }
            }
            match sink.write_packet(&packet.data, at, frames) {
                Ok(true) => {
                    let end = at.saturating_add(nonneg_secs_to_duration(span).unwrap_or(Duration::ZERO));
                    written.end = Some(end);
                    start_at = None;
                    if written.leads != Some(seen_seek) {
                        written.leads = Some(seen_seek);
                        shared.master.follow_audio(sink.clock(), seen_seek);
                        shared.pipe_primed(Pipe::Audio, seen_seek);
                    }
                    if in_flight.len() >= MAX_IN_FLIGHT_PACKETS {
                        if let Some(dropped) = in_flight.pop_front() {
                            if is_mlp_family {
                                record_mlp_preroll(&mut mlp_preroll, dropped);
                            }
                        }
                    }
                    in_flight.push_back(InFlightPacket {
                        packet: queued,
                        start: at,
                        end,
                    });
                    let _ = prune_confirmed_in_flight(
                        &mut in_flight,
                        &mut mlp_preroll,
                        is_mlp_family,
                        sink,
                    );
                    break;
                }
                Ok(false) => {
                    if realtime && let Some(at) = sink.take_recovery_position() {
                        let _ = shared.request_audio_recovery_seek(at, seen_seek);
                        continue 'packets;
                    }
                    if !shared.wait_output(seen_seek, retired) {
                        continue 'packets;
                    }
                }
                Err(SinkError::Unavailable) => {
                    if written.leads.is_some() {
                        written.reopen(shared);
                    }
                    if !shared.wait_resumed(seen_seek, retired) {
                        continue 'packets;
                    }
                }
                Err(SinkError::Fallback(_)) => {
                    // Passthrough route declined or lost: preserve any still-unplayed
                    // sink-buffered packets (in realtime mode), TrueHD/MLP Major Sync
                    // preroll if needed, plus the triggering packet so software PCM
                    // decoding resumes cleanly without dropping buffered tail audio.
                    let confirmed = prune_confirmed_in_flight(
                        &mut in_flight,
                        &mut mlp_preroll,
                        is_mlp_family,
                        sink,
                    );
                    let unplayed = if realtime { in_flight } else { VecDeque::new() };
                    let (pending, present_from) = build_fallback_pending(
                        unplayed,
                        mlp_preroll,
                        Some((queued, at)),
                        confirmed,
                        is_mlp_family,
                    );
                    written.reopen(shared);
                    return Passthrough::Declined {
                        pending,
                        at_eof: false,
                        seek_gen: seen_seek,
                        present_from,
                    };
                }
                Err(_) => {
                    // The output stopped taking packets: decode from the next one.
                    written.reopen(shared);
                    return Passthrough::Declined {
                        pending: VecDeque::new(),
                        at_eof: false,
                        seek_gen: seen_seek,
                        present_from: None,
                    };
                }
            }
        }
    }
    Passthrough::Played
}

/// Decoded audio on its way to the sink: exact little-endian interleaved bytes
/// in its native [`PcmFormat`] so 24/32-bit integer and 64-bit float masters
/// never lose their bottom bits before touching the sink.
struct Chunk {
    bytes: Vec<u8>,
    format: PcmFormat,
    channels: usize,
    layout: ChannelLayout,
    rate: u32,
    pts: f64,
    /// The first sample after a declared start skip (`Pcm::begins_presentation`).
    begins: bool,
}

impl Chunk {
    #[inline]
    fn frame_stride(&self) -> usize {
        self.channels.max(1) * self.format.bytes_per_sample()
    }
}

impl Pcm for Chunk {
    fn samples(&self) -> usize {
        self.bytes.len() / self.frame_stride()
    }

    fn rate(&self) -> u32 {
        self.rate
    }

    fn retained_bytes(&self) -> usize {
        self.bytes.capacity()
    }

    fn drop_front(&mut self, n: usize) {
        let cut = n.saturating_mul(self.frame_stride()).min(self.bytes.len());
        self.bytes.drain(..cut);
        self.pts += n as f64 / f64::from(self.rate.max(1));
    }

    fn split_off(&mut self, n: usize) -> Self {
        let at = n.saturating_mul(self.frame_stride()).min(self.bytes.len());
        let rest = self.bytes.split_off(at);
        let pts = self.pts + n as f64 / f64::from(self.rate.max(1));
        Chunk {
            bytes: rest,
            format: self.format,
            channels: self.channels,
            layout: self.layout,
            rate: self.rate,
            pts,
            begins: false,
        }
    }

    fn begins_presentation(&mut self) {
        self.begins = true;
    }
}

/// A decoded frame as a `Chunk`, stamped where it starts: its own pts, else
/// the packet's for the first frame after a send, else where the decoder's
/// previous frame ended.
fn decoded_chunk(
    decoder: &dyn Decoder,
    stream: &StreamInfo,
    af: &oxideav_core::AudioFrame,
    packet_pts: &mut Option<i64>,
    decoded_end: &mut Option<f64>,
) -> Chunk {
    let layout = audio_trim::frame_layout(decoder.output_audio_format(), &stream.params, af);
    let (raw_format, rate, channels) = (
        layout.sample_format,
        layout.sample_rate,
        layout.channels as usize,
    );
    let (format, mut bytes) = pack_audio_interleaved(af, raw_format, channels);
    let pts = match (af.pts.or(packet_pts.take()), *decoded_end) {
        (Some(ticks), _) => stream.time_base.seconds_of(ticks),
        (None, Some(end)) => end,
        (None, None) => 0.0,
    };
    let stride = channels.max(1) * format.bytes_per_sample();
    let frames = bytes.len() / stride;
    *decoded_end = Some(pts + frames as f64 / f64::from(rate.max(1)));
    let layout = stream
        .params
        .resolved_layout()
        .filter(|layout| usize::from(layout.channel_count()) == channels)
        .unwrap_or_else(|| ChannelLayout::from_count(channels as u16));
    // Decoders write FFmpeg's channel order; the chunk carries the core layout's.
    if let Some(order) = crate::channel_order::from_ffmpeg_order(layout) {
        crate::channel_order::reorder_interleaved(&mut bytes, format.bytes_per_sample(), order);
    }
    Chunk {
        bytes,
        format,
        channels,
        layout,
        rate,
        pts,
        begins: false,
    }
}

/// What an audio pipeline's output is set up for and has taken.
struct AudioOut {
    /// The layout and sample format the sink was last opened with, and whether that worked.
    rate: u32,
    layout: ChannelLayout,
    format: PcmFormat,
    open: bool,
    written: Written,
    /// The newest seek generation whose target the output has reached.
    seen_seek_target: u64,
    start_at: Option<Duration>,
    /// The seek generation a failed output last let the playback go for.
    primed: Option<u64>,
    fade_in: crate::declick::PcmFadeIn,
}

/// How a decoded chunk to the sink ended.
enum PcmOutcome {
    /// Every sample was written, or the chunk was legitimately skipped
    /// (trimmed empty, an unopenable sink that only primes the pipe, or an
    /// unrepresentable PTS).
    Written,
    /// The player stopped, the pipeline was retired, or a seek superseded
    /// this audio: the rest of the packet is stale and is dropped.
    Stale,
    /// The sink refused the write and reopening failed: terminal audio-device
    /// loss. The lane owner reports it and ends the audio pipeline.
    SinkFailed,
}

/// Hands what the trimmer released to the sink, in order, in
/// [`PcmOutcome`].
fn present_kept(
    sink: &mut dyn AudioSink,
    shared: &SharedState,
    out: &mut AudioOut,
    kept: &mut Vec<Chunk>,
    seen_seek: u64,
    realtime: bool,
    retired: &AtomicBool,
) -> PcmOutcome {
    for chunk in kept.drain(..) {
        match present_audio(sink, shared, out, chunk, seen_seek, realtime, retired) {
            PcmOutcome::Written => {}
            other => return other,
        }
    }
    PcmOutcome::Written
}

/// One chunk of decoded audio to the sink, which is (re)opened for its
/// layout and sample format. Samples stamped before zero precede the
/// presentation (codec priming no container trim covered), unless a declared
/// start skip just came off: those begin the presentation at zero, as FFmpeg
/// plays them. After a seek, those before its target never play.
fn present_audio(
    sink: &mut dyn AudioSink,
    shared: &SharedState,
    out: &mut AudioOut,
    chunk: Chunk,
    seen_seek: u64,
    realtime: bool,
    retired: &AtomicBool,
) -> PcmOutcome {
    let stride = chunk.frame_stride();
    let Chunk {
        mut bytes,
        format,
        channels,
        layout,
        rate: sample_rate,
        pts,
        begins,
    } = chunk;
    if !out.open || sample_rate != out.rate || layout != out.layout || format != out.format {
        out.rate = sample_rate;
        out.layout = layout;
        out.format = format;
        out.written.reopen(shared);
        out.open = sink
            .open_pcm(out.rate, out.layout, out.format, shared.audio_mode)
            .is_ok();
        if out.open {
            audio_output_opened(shared);
            let desc = describe_pcm_output(out.format, out.rate, out.layout, shared.audio_mode, sink.output_channels());
            if shared.state.lock().audio_output.replace(desc.clone()) != Some(desc) {
                notify_changed(shared);
            }
        }
    }
    let sink_failed = !out.open;

    let mut pts_secs = pts;
    if pts_secs < 0.0 {
        if !begins {
            let before = (-pts_secs * f64::from(sample_rate)).round() as usize;
            bytes.drain(..(before.saturating_mul(stride)).min(bytes.len()));
        }
        pts_secs = 0.0;
    }

    let target = out.start_at.map(|at| at.as_secs_f64()).or_else(|| {
        shared.active_seek.lock().as_ref()
            .filter(|seek| seek.generation > out.seen_seek_target)
            .map(|seek| seek.target)
    });
    if let Some(target) = target {
        if pts_secs < target {
            let frames = bytes.len() / stride;
            let before = ((target - pts_secs) * f64::from(sample_rate)).round() as usize;
            if before < frames {
                bytes.drain(..before * stride);
                pts_secs = target;
            } else {
                bytes.clear();
            }
        }
        if !bytes.is_empty() {
            out.seen_seek_target = seen_seek;
            out.start_at = None;
        }
    }
    if bytes.is_empty() {
        return PcmOutcome::Written;
    }

    if sink_failed {
        if out.primed != Some(seen_seek) {
            out.primed = Some(seen_seek);
            shared.pipe_primed(Pipe::Audio, seen_seek);
        }
        return PcmOutcome::Written;
    }
    out.fade_in.apply(&mut bytes, format, channels.max(1), sample_rate);
    let Some(chunk_pts) = nonneg_secs_to_duration(pts_secs) else {
        return PcmOutcome::Written;
    };
    let pts = match out.written.end {
        Some(end) if (pts_secs - end.as_secs_f64()).abs() < AUDIO_ALIGN_SECS => end,
        _ => chunk_pts,
    };
    let slice = PcmSlice {
        format,
        channels: channels.max(1) as u16,
        data: &bytes,
    };
    write_pcm(
        sink,
        shared,
        slice,
        layout,
        sample_rate,
        pts,
        seen_seek,
        realtime,
        &mut out.written,
        retired,
    )
}

/// What an audio pipeline knows about its output across writes.
#[derive(Default)]
struct Written {
    /// The clock run state last applied to the sink (`play`/`pause`).
    running: Option<bool>,
    /// The seek generation whose audio the output has taken: from its first
    /// samples on, the output's clock leads the playback.
    leads: Option<u64>,
    /// Where the audio written since the last flush ends.
    end: Option<Duration>,
}

impl Written {
    /// The sink is about to be (re)opened, which restarts its clock: the
    /// free clock carries on from where the output was until it plays the
    /// next write.
    fn reopen(&mut self, shared: &SharedState) {
        shared.master.release_audio();
        self.leads = None;
        self.end = None;
        self.running = None;
    }
}

/// Applies the clock's run state to an audio sink when it changed.
fn sync_audio_sink(sink: &mut dyn AudioSink, shared: &SharedState, applied: &mut Option<bool>) {
    let running = shared.running();
    if *applied != Some(running) {
        if running {
            sink.play();
        } else {
            sink.pause();
        }
        *applied = Some(running);
    }
}

/// Hands interleaved `pcm`, whose first frame plays at `pts`, to the sink,
/// in writes of at most 20 ms so the output follows a change of the clock's
/// run state within one of them. While the clock stands still (buffering or
/// paused), audio goes out only up to `PREROLL` past it, so a paused output
/// never fills up and blocks; what a paused sink did not take is written
/// again once the clock runs, so no audio is skipped across a hold. The
/// first samples the output takes after a seek put its clock in the lead.
#[allow(clippy::too_many_arguments)]
fn write_pcm(
    sink: &mut dyn AudioSink,
    shared: &SharedState,
    pcm: PcmSlice<'_>,
    layout: ChannelLayout,
    rate: u32,
    pts: Duration,
    seen_seek: u64,
    realtime: bool,
    written: &mut Written,
    retired: &AtomicBool,
) -> PcmOutcome {
    let rate = rate.max(1);
    let chunk = (rate as usize / 50).max(1);
    let frames = pcm.frames();
    let mut done = 0;
    let mut retried_after_reopen = false;
    while done < frames {
        let at = pts.saturating_add(
            nonneg_secs_to_duration(done as f64 / f64::from(rate)).unwrap_or(Duration::ZERO),
        );
        sync_audio_sink(sink, shared, &mut written.running);
        if realtime && let Some(recovery_at) = sink.take_recovery_position() {
            let _ = shared.request_audio_recovery_seek(recovery_at, seen_seek);
            return PcmOutcome::Stale;
        }
        let until = frames.min(done + chunk);
        let result = {
            if realtime {
                let ahead = (written.leads != Some(seen_seek)).then_some(Duration::ZERO);
                match shared.preroll(at, written.running, ahead, seen_seek, retired) {
                    Preroll::Go => {}
                    Preroll::Resync => continue,
                    Preroll::Abort => return PcmOutcome::Stale,
                }
            }
            sink.write_pcm(pcm.subslice_frames(done, until), at)
        };
        match result {
            Ok(0) => {
                if realtime && let Some(recovery_at) = sink.take_recovery_position() {
                    let _ = shared.request_audio_recovery_seek(recovery_at, seen_seek);
                    return PcmOutcome::Stale;
                }
                // Full (or paused): retain these samples and retry once the
                // output can drain.
                if !shared.wait_output(seen_seek, retired) {
                    return PcmOutcome::Stale;
                }
            }
            Ok(n) => {
                done += n.min(until - done);
                written.end = Some(pts.saturating_add(
                    nonneg_secs_to_duration(done as f64 / f64::from(rate)).unwrap_or(Duration::ZERO),
                ));
                if written.leads != Some(seen_seek) {
                    written.leads = Some(seen_seek);
                    shared.master.follow_audio(sink.clock(), seen_seek);
                    shared.pipe_primed(Pipe::Audio, seen_seek);
                }
            }
            Err(SinkError::Unavailable) => {
                // Suspended: the platform's resume recreates the output.
                if written.leads.is_some() {
                    written.reopen(shared);
                }
                if !shared.wait_resumed(seen_seek, retired) {
                    return PcmOutcome::Stale;
                }
            }
            Err(_) => {
                // Sink refused (device lost / AudioFlinger standby): reopen
                // and retry the remaining slice once so resume has no audible
                // gap; report a terminal device loss if reopen or the retry
                // also fails.
                written.reopen(shared);
                let mut reopened = sink.open_pcm(rate, layout, pcm.format, shared.audio_mode).is_ok();
                if !reopened && realtime && !retried_after_reopen {
                    // Route transitions (Bluetooth/AudioFlinger) can reject an immediate
                    // open for a few milliseconds; wait briefly once before giving up.
                    if !shared.wait_reopen(seen_seek, retired) {
                        return PcmOutcome::Stale;
                    }
                    reopened = sink.open_pcm(rate, layout, pcm.format, shared.audio_mode).is_ok();
                }
                if reopened && !retried_after_reopen {
                    retried_after_reopen = true;
                    continue;
                }
                return PcmOutcome::SinkFailed;
            }
        }
    }
    PcmOutcome::Written
}

/// Packs an [`oxideav_core::AudioFrame`] (planar or interleaved) into
/// interleaved little-endian bytes of its lossless [`PcmFormat`] without
/// narrowing 32-bit integers or 64-bit floats through `f32`.
fn pack_audio_interleaved(
    af: &oxideav_core::AudioFrame,
    format: SampleFormat,
    channels: usize,
) -> (PcmFormat, Vec<u8>) {
    let n = af.samples as usize;
    let ch = channels.max(1);
    let dst_fmt = PcmFormat::from_sample_format(format);
    let dst_w = dst_fmt.bytes_per_sample();
    if n == 0 || af.data.is_empty() {
        return (dst_fmt, Vec::new());
    }

    // Fast path: already packed interleaved in the exact wire representation.
    if !format.is_planar() && format != SampleFormat::S8 {
        let src_w = format.bytes_per_sample();
        if src_w == dst_w {
            let needed = n.saturating_mul(ch).saturating_mul(dst_w);
            let plane = &af.data[0];
            if plane.len() >= needed {
                return (dst_fmt, plane[..needed].to_vec());
            }
        }
    }

    let src_w = format.bytes_per_sample();
    let mut out = Vec::with_capacity(n.saturating_mul(ch).saturating_mul(dst_w));
    for i in 0..n {
        for c in 0..ch {
            let (plane, index) = if format.is_planar() {
                let p = if c < af.data.len() { &af.data[c] } else { &af.data[0] };
                (p, i)
            } else {
                (&af.data[0], i * ch + c)
            };
            let start = index.saturating_mul(src_w);
            if start + src_w > plane.len() {
                match dst_fmt {
                    PcmFormat::U8 => out.push(128),
                    _ => out.extend(std::iter::repeat_n(0u8, dst_w)),
                }
                continue;
            }
            let b = &plane[start..start + src_w];
            match format {
                SampleFormat::S8 => {
                    let widened = (b[0] as i8 as i16) << 8;
                    out.extend_from_slice(&widened.to_le_bytes());
                }
                SampleFormat::U8
                | SampleFormat::U8P
                | SampleFormat::S16
                | SampleFormat::S16P
                | SampleFormat::S24
                | SampleFormat::S32
                | SampleFormat::S32P
                | SampleFormat::F32
                | SampleFormat::F32P
                | SampleFormat::F64
                | SampleFormat::F64P => out.extend_from_slice(b),
                _ => out.extend(std::iter::repeat_n(0u8, dst_w)),
            }
        }
    }
    (dst_fmt, out)
}

struct PipelineVideoControl {
    shared: Weak<SharedState>,
    retired: Arc<AtomicBool>,
    active_producer: AtomicU64,
}

impl PipelineVideoControl {
    fn new(shared: &Arc<SharedState>, retired: &Arc<AtomicBool>, initial_producer: ProducerId) -> Arc<Self> {
        Arc::new(Self {
            shared: Arc::downgrade(shared),
            retired: Arc::clone(retired),
            active_producer: AtomicU64::new(initial_producer.0),
        })
    }

    fn set_active_producer(&self, producer: ProducerId) {
        self.active_producer.store(producer.0, Ordering::SeqCst);
    }

    fn invalidate_producer(&self) {
        self.active_producer.store(0, Ordering::SeqCst);
    }
}

impl VideoControl for PipelineVideoControl {
    fn cancelled(&self, producer: ProducerId, seek_generation: u64) -> bool {
        if self.active_producer.load(Ordering::SeqCst) != producer.0 {
            return true;
        }
        let Some(shared) = self.shared.upgrade() else { return true };
        shared.stopped.load(Ordering::SeqCst)
            || shared.failed.load(Ordering::SeqCst)
            || self.retired.load(Ordering::SeqCst)
            || shared.seek_gen.load(Ordering::SeqCst) != seek_generation
    }

    fn active_now(&self) -> Instant {
        self.shared.upgrade().map(|s| s.active_now()).unwrap_or_else(Instant::now)
    }

    fn wake(&self) {
        if let Some(shared) = self.shared.upgrade() {
            shared.video_wake.store(true, Ordering::SeqCst);
            shared.wake_lanes();
            shared.wake_clock_waiters();
            shared.condvar.notify_all();
        }
    }

    fn frame_dropped(&self) {
        if let Some(shared) = self.shared.upgrade() {
            shared.state.lock().dropped_frames += 1;
        }
    }
}

static NEXT_PRODUCER_ID: AtomicU64 = AtomicU64::new(1);
fn next_producer_id() -> ProducerId {
    ProducerId(NEXT_PRODUCER_ID.fetch_add(1, Ordering::Relaxed))
}

enum RetainedFramePayload {
    Frame(VideoFrame),
    Prepared {
        token: PreparedFrameId,
        latched_discard: bool,
    },
}

struct RetainedFrame {
    payload: RetainedFramePayload,
    pts: Duration,
}

enum PresentOutcome {
    Admitted,
    NeedsPump,
    Aborted,
}

mod video_eof {
    use std::task::Poll;

    use oxideav_core::Decoder;

    use super::FelSoftwareComposer;
    use crate::backend::{ProducerId, VideoError, VideoSink};

    /// Private non-`Copy` token for active packet and frame feeding before EOF.
    #[derive(Debug)]
    pub(super) struct Feeding(());

    /// Private non-`Copy` token proving demux EOF arrived and the single
    /// decoder/FEL flush has not yet been issued for this EOF episode.
    #[derive(Debug)]
    pub(super) struct FlushPending(());

    /// Private non-`Copy` token constructible only by consuming [`FlushPending`]
    /// after issuing the one flush attempt.
    #[derive(Debug)]
    pub(super) struct Draining(());

    /// Private non-`Copy` token proving decoder drain finished and sink finish
    /// has not yet completed.
    #[derive(Debug)]
    pub(super) struct SinkFinish(());

    /// Private non-`Copy` token constructible only by consuming [`SinkFinish`]
    /// once `VideoSink::poll_finish` returns `Poll::Ready(Ok(()))`.
    #[derive(Debug)]
    pub(super) struct PresentationTail(());

    /// Result of polling sink finish while in [`SinkFinish`].
    pub(super) enum FinishPoll {
        Pending(SinkFinish),
        Ready(PresentationTail),
        Err(SinkFinish, VideoError),
    }

    impl Feeding {
        pub(super) fn into_eof(self) -> FlushPending {
            FlushPending(())
        }
    }

    impl FlushPending {
        /// Consumes the flush-pending token, issues the single flush attempt
        /// (including FEL when present), and returns the draining token.
        pub(super) fn flush(
            self,
            sw_decoder: Option<&mut Box<dyn Decoder>>,
            fel_composer: Option<&mut FelSoftwareComposer>,
        ) -> Draining {
            if let Some(dec) = sw_decoder {
                let _ = dec.flush();
            }
            if let Some(fel) = fel_composer {
                fel.flush_el();
            }
            Draining(())
        }
    }

    impl Draining {
        pub(super) fn into_sink_finish(self) -> SinkFinish {
            SinkFinish(())
        }
    }

    impl SinkFinish {
        /// Advances to [`PresentationTail`] only on `Poll::Ready(Ok(()))`;
        /// `Poll::Pending` retains `self`.
        pub(super) fn poll_finish(
            self,
            sink: &mut dyn VideoSink,
            producer: ProducerId,
        ) -> FinishPoll {
            match sink.poll_finish(producer) {
                Poll::Ready(Ok(())) => FinishPoll::Ready(PresentationTail(())),
                Poll::Ready(Err(e)) => FinishPoll::Err(self, e),
                Poll::Pending => FinishPoll::Pending(self),
            }
        }
    }

    /// One video session phase. The outer pump services control before every step.
    ///
    /// Non-`Copy` phase tokens enforce `Feeding -> FlushPending -> Draining ->
    /// SinkFinish -> PresentationTail`, making draining-but-unflushed states and
    /// reused flush tokens unrepresentable.
    #[derive(Debug)]
    pub(super) enum VideoPhase {
        /// Accept packets from the lane / retained packet.
        Feeding(Feeding),
        /// After EOF: issue the single decoder/FEL flush before draining.
        FlushPending(FlushPending),
        /// After flush: drain remaining software decoder frames and retained frames.
        Draining(Draining),
        /// Decoder drained: poll sink finish until `Poll::Ready(Ok(()))`.
        SinkFinish(SinkFinish),
        /// Sink finish completed: wait for first-picture readiness and presentation tail, then retire.
        PresentationTail(PresentationTail),
    }

    impl VideoPhase {
        pub(super) fn feeding() -> Self {
            Self::Feeding(Feeding(()))
        }
    }
}

use video_eof::{FinishPoll, VideoPhase};

enum PhaseStep {
    Continue(VideoPhase),
    Break,
    Return,
}

const GOP_CACHE_MAX_PACKETS: usize = 600;
const GOP_CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;

/// Bounded active-GOP packet cache.
///
/// Retains the current GOP starting at its random-access keyframe so a surface
/// recreation during active playback (for example Android System PiP entry/exit
/// or screen unlock) can immediately re-prime a replacement decoder without
/// issuing a stream recovery seek or waiting seconds for the next keyframe.
enum GopCacheState {
    Empty,
    Active {
        packets: Vec<QueuedPacket>,
        bytes: usize,
        last_pts: Option<Duration>,
    },
}

struct ActiveGopCache {
    state: GopCacheState,
}

impl ActiveGopCache {
    fn new() -> Self {
        Self { state: GopCacheState::Empty }
    }

    fn clear(&mut self) {
        self.state = GopCacheState::Empty;
    }

    fn last_pts(&self) -> Option<Duration> {
        match &self.state {
            GopCacheState::Active { last_pts, .. } => *last_pts,
            GopCacheState::Empty => None,
        }
    }

    fn record(&mut self, queued: &QueuedPacket, time_base: TimeBase) {
        let random_access = queued.packet.flags.keyframe || queued.metadata.container_keyframe;
        let charge = packet_charge(&queued.packet, &queued.metadata);
        let pts = queued
            .packet
            .pts
            .or(queued.packet.dts)
            .and_then(|ticks| ticks_to_duration(time_base, ticks.max(0)));
        if random_access {
            if charge <= GOP_CACHE_MAX_BYTES {
                self.state = GopCacheState::Active {
                    packets: vec![queued.clone()],
                    bytes: charge,
                    last_pts: pts,
                };
            } else {
                self.state = GopCacheState::Empty;
            }
            return;
        }
        if let GopCacheState::Active { packets, bytes, last_pts } = &mut self.state {
            if packets.len() < GOP_CACHE_MAX_PACKETS && *bytes + charge <= GOP_CACHE_MAX_BYTES {
                packets.push(queued.clone());
                *bytes += charge;
                if let Some(p) = pts {
                    *last_pts = Some(last_pts.map_or(p, |prev| prev.max(p)));
                }
            } else {
                self.state = GopCacheState::Empty;
            }
        }
    }

    fn drain_into_replay(&self, out: &mut VecDeque<QueuedPacket>) -> bool {
        out.clear();
        if let GopCacheState::Active { packets, .. } = &self.state {
            if !packets.is_empty() {
                out.extend(packets.iter().cloned());
                return true;
            }
        }
        false
    }
}

/// Surface detachment state owned by `video_pump`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DetachState {
    /// Normal attached playback.
    Attached,
    /// Explicit background audio-only mode (`set_background_audio(true)`).
    BackgroundAudio,
    /// Active realtime playback transiently without a surface (e.g. Android PiP
    /// `SurfaceView` recreation). Keeps audio unbuffered until the surface
    /// returns or `deadline` expires.
    TransientRebind { deadline: Instant, drained_any: bool },
}

/// The least active time between two previews of one seek.
const PREVIEW_INTERVAL: Duration = Duration::from_millis(500);

/// The previews of a user seek that is still decoding towards its target
/// (`VideoSink::push_preview`): the first picture decoded shows at once,
/// then at most one later picture per `PREVIEW_INTERVAL`. Each is nearer
/// the target than the picture on screen, so previews never go back.
#[derive(Default)]
struct SeekPreview {
    /// Whether the decode started at a picture every later one decodes
    /// whole from; `None` before its first packet.
    clean: Option<bool>,
    /// The picture to show next, held until the sink is set up for it.
    held: Option<(VideoFrame, Duration)>,
    /// When a picture was last held for the sink, in active time.
    offered: Option<Instant>,
    /// The time of the picture on screen: the last one played or previewed.
    on_screen: Option<Duration>,
    /// The sink shows no previews.
    unsupported: bool,
}

impl SeekPreview {
    /// A seek starts over. The picture on screen stays.
    fn new_seek(&mut self) {
        self.clean = None;
        self.held = None;
        self.offered = None;
    }

    /// The output or the decoder was replaced: what is on screen is unknown.
    fn new_output(&mut self) {
        self.new_seek();
        self.on_screen = None;
    }

    /// Whether the picture at `pts`, decoded at `now` on the way to
    /// `target` (seconds), is the next preview.
    fn wants(&self, pts: Duration, target: f64, now: Instant) -> bool {
        !self.unsupported
            && self.clean == Some(true)
            && self.offered.is_none_or(|at| now.saturating_duration_since(at) >= PREVIEW_INTERVAL)
            && self
                .on_screen
                .is_none_or(|shown| target - pts.as_secs_f64() < (shown.as_secs_f64() - target).abs())
    }
}

struct VideoSession {
    producer: ProducerId,
    seek_generation: u64,
    output_revision: u64,
    mode: Option<VideoMode>,
    target_compressed: bool,
    params: Arc<CodecParameters>,
    request: VideoRequest,
    first_picture_observed: Arc<AtomicBool>,
    first_picture_reported: bool,
    /// Startup or seek deadline. Only advancing software preroll can move it.
    deadline: Instant,
    /// Highest timed picture decoded before this user seek's presentation floor.
    preroll_pts: Option<i64>,
    /// When set, an outage/recovery episode is pending and retains this allowance.
    recovery_deadline: Option<Instant>,
    control: Arc<PipelineVideoControl>,
    sw_decoder: Option<Box<dyn Decoder>>,
    fel_composer: Option<FelSoftwareComposer>,
    frame_format: Option<CodecParameters>,
    decoded_params: CodecParameters,
    output_watch: OutputParamsWatch,
    need_keyframe: bool,
    /// A compressed decoder failed after a picture. Wait for actual
    /// restart input before asking for any replacement decoder.
    deferred_fallback: Option<VideoError>,
    need_present_from_sync: bool,
    sink_running: Option<bool>,
    shown_seek: u64,
    /// Tells the pictures before a seek's target that need no decoding.
    non_reference: entry::NonReference,
    last_end: Duration,
    frame_clock: FrameClock,
    /// Packet PTS carried across receive/drain/backpressure for untimed frames.
    packet_pts_seed: Option<i64>,
    presenting: PresentFrom,
    presenting_for: Option<u64>,
    entered: Option<u64>,
    recovering: Option<entry::Recovery>,
    retained_packet: Option<QueuedPacket>,
    gop_cache: ActiveGopCache,
    replay_queue: VecDeque<QueuedPacket>,
    /// Floor PTS for silent software-decode GOP replay; cleared once reached.
    replay_present_from: Option<Duration>,
    /// True once `lane.pop` has consumed the EOF sentinel for `seek_generation`.
    lane_eof: bool,
    retained_frame: Option<RetainedFrame>,
    seek_preview: SeekPreview,
    pending_format_change: Option<Arc<CodecParameters>>,
    phase: VideoPhase,
    /// A platform decoder that never showed a picture already got its one
    /// software rescue; a second silent deadline is a real failure.
    software_rescue_used: bool,
    /// A platform hardware decoder that failed or stalled already got its one
    /// retry via the platform software decoder (`c2.android.*`).
    platform_sw_rescue_used: bool,
    /// Packets the software decoder refused in a row (damaged input).
    refused_packets: u32,
    /// Tracks the first 12 output frame timestamps to populate `video_fps` when neither container
    /// nor sequence header carried it, letting TV displays lock HDMI VSYNC (e.g. 23.976 Hz).
    fps_probe: Option<(Duration, u32)>,
    fps_resolved: bool,
}

impl VideoSession {
    fn new(
        stream: &StreamInfo,
        shared: &Arc<SharedState>,
        retired: &Arc<AtomicBool>,
        seen_seek: u64,
        output_revision: u64,
        deadline: Instant,
        target_compressed: bool,
    ) -> Self {
        let producer = next_producer_id();
        let control = PipelineVideoControl::new(shared, retired, producer);
        let params = Arc::new(stream.params.clone());
        let observation = Arc::new(AtomicBool::new(false));
        let obs = Arc::clone(&observation);
        let ctrl = Arc::clone(&control);
        let ready = PictureReady::new(move |_| {
            obs.store(true, Ordering::SeqCst);
            ctrl.wake();
        });
        let target = if target_compressed {
            VideoTarget::Compressed {
                params: Arc::clone(&params),
                ready,
                present_from: Duration::ZERO,
            }
        } else {
            VideoTarget::Frames {
                params: Arc::clone(&params),
                ready,
                reset: true,
            }
        };
        let request = VideoRequest {
            producer,
            seek_generation: seen_seek,
            output_revision,
            target,
            deadline,
            control: Arc::clone(&control) as Arc<dyn VideoControl>,
        };
        VideoSession {
            producer,
            seek_generation: seen_seek,
            output_revision,
            mode: None,
            target_compressed,
            params,
            request,
            first_picture_observed: observation,
            first_picture_reported: false,
            deadline,
            preroll_pts: None,
            recovery_deadline: None,
            control,
            sw_decoder: None,
            fel_composer: None,
            frame_format: None,
            decoded_params: stream.params.clone(),
            output_watch: OutputParamsWatch::new(),
            need_keyframe: false,
            deferred_fallback: None,
            need_present_from_sync: false,
            sink_running: None,
            shown_seek: 0,
            non_reference: entry::NonReference::default(),
            last_end: Duration::ZERO,
            frame_clock: FrameClock::default(),
            packet_pts_seed: None,
            presenting: PresentFrom::At(Duration::ZERO),
            presenting_for: None,
            entered: None,
            recovering: None,
            retained_packet: None,
            gop_cache: ActiveGopCache::new(),
            replay_queue: VecDeque::new(),
            replay_present_from: None,
            lane_eof: false,
            retained_frame: None,
            seek_preview: SeekPreview::default(),
            pending_format_change: None,
            phase: VideoPhase::feeding(),
            software_rescue_used: false,
            platform_sw_rescue_used: false,
            refused_packets: 0,
            fps_probe: None,
            fps_resolved: shared.state.lock().video_fps.is_some(),
        }
    }

    fn effective_deadline(&self) -> Instant {
        self.recovery_deadline.unwrap_or(self.deadline)
    }

    fn readiness_expired(&self) -> bool {
        self.control.active_now() >= self.effective_deadline()
            && !self.control.cancelled(self.producer, self.seek_generation)
    }

    /// A long GOP can take many active seconds to decode. Bound the time
    /// without forward progress, not the time spent decoding the whole GOP.
    fn note_preroll_progress(&mut self, pts: i64, now: Instant) {
        if self.first_picture_reported
            || self.preroll_pts.is_some_and(|high| pts <= high)
            || now >= self.effective_deadline()
            || self.control.cancelled(self.producer, self.seek_generation)
        {
            return;
        }
        if self.preroll_pts.replace(pts).is_some() {
            self.deadline = now + READY_TIMEOUT;
            // Software fallback and format changes can mark the same pending
            // user seek as a recovery episode. Keep its allowance in sync.
            if self.recovery_deadline.is_some() {
                self.recovery_deadline = Some(self.deadline);
            }
        }
    }

    /// Fresh outage/format after healthy playback: new five-active-second episode.
    /// Replacements during an already-pending episode keep the original deadline.
    fn start_recovery_episode(&mut self) -> Instant {
        if let Some(dl) = self.recovery_deadline {
            return dl;
        }
        if !self.first_picture_reported {
            // Startup/recovery still pending: retain the original allowance.
            self.recovery_deadline = Some(self.deadline);
            return self.deadline;
        }
        // Healthy playback hit a fresh outage/format: new five-active-second episode.
        let dl = self.control.active_now() + READY_TIMEOUT;
        self.recovery_deadline = Some(dl);
        self.deadline = dl;
        dl
    }

    fn make_ready_callback(&self) -> (Arc<AtomicBool>, PictureReady) {
        let observation = Arc::new(AtomicBool::new(false));
        let obs = Arc::clone(&observation);
        let ctrl = Arc::clone(&self.control);
        let ready = PictureReady::new(move |_| {
            obs.store(true, Ordering::SeqCst);
            ctrl.wake();
        });
        (observation, ready)
    }

    fn rebuild_request(&mut self, target: VideoTarget, deadline: Instant) {
        self.request = VideoRequest {
            producer: self.producer,
            seek_generation: self.seek_generation,
            output_revision: self.output_revision,
            target,
            deadline,
            control: Arc::clone(&self.control) as Arc<dyn VideoControl>,
        };
    }

    fn deadline_for_generation(shared: &SharedState, generation: u64) -> (Instant, bool) {
        // Never hold seek_target/active_seek across active_now (transport lock):
        // seek_clock orders transport → seek_target.
        let active_origin = {
            let active = shared.active_seek.lock();
            active.as_ref().filter(|s| s.generation == generation).map(|s| s.origin)
        };
        if let Some(origin) = active_origin {
            return match origin {
                SeekOrigin::InternalRecovery { deadline } => (deadline, true),
                SeekOrigin::User => (shared.active_now() + READY_TIMEOUT, false),
            };
        }

        // Snapshot generation + pending target under seek_target together, then
        // drop before any transport lock. Reject mismatched gen so a concurrent
        // publish cannot pair this caller's gen with a newer target.
        let pending_origin = {
            let target = shared.seek_target.lock();
            let current_gen = shared.seek_gen.load(Ordering::SeqCst);
            if current_gen == generation {
                target.as_ref().map(|t| t.origin)
            } else {
                None
            }
        };
        if let Some(origin) = pending_origin {
            return match origin {
                SeekOrigin::InternalRecovery { deadline } => (deadline, true),
                SeekOrigin::User => (shared.active_now() + READY_TIMEOUT, false),
            };
        }
        (shared.active_now() + READY_TIMEOUT, false)
    }

    fn new_producer_for_seek(
        &mut self,
        new_seek: u64,
        new_deadline: Instant,
        is_recovery: bool,
        shared: &SharedState,
    ) {
        self.seek_generation = new_seek;
        self.deadline = new_deadline;
        self.preroll_pts = None;
        if is_recovery {
            self.recovery_deadline = Some(new_deadline);
        } else {
            self.recovery_deadline = None;
        }
        self.producer = next_producer_id();
        self.control.set_active_producer(self.producer);
        self.mode = None;
        let (obs, ready) = self.make_ready_callback();
        self.first_picture_observed = obs;
        self.first_picture_reported = false;
        // Explicit seek/reset supersedes retained media.
        self.seek_preview.new_seek();
        self.retained_packet = None;
        self.gop_cache.clear();
        self.replay_queue.clear();
        self.replay_present_from = None;
        self.lane_eof = false;
        self.retained_frame = None;
        self.pending_format_change = None;
        self.output_watch.reset();
        self.presenting_for = None;
        self.entered = None;
        self.recovering = None;
        self.last_end = Duration::ZERO;
        self.frame_clock = FrameClock::default();
        self.packet_pts_seed = None;
        self.need_keyframe = true;
        self.deferred_fallback = None;
        self.need_present_from_sync = false;
        self.refused_packets = 0;
        self.phase = VideoPhase::feeding();
        self.fps_probe = None;
        self.sink_running = None;
        shared.pipe_pending(Pipe::Video, new_seek);

        let target = if self.target_compressed {
            VideoTarget::Compressed {
                params: Arc::clone(&self.params),
                ready,
                present_from: self.presenting.for_sink(),
            }
        } else {
            VideoTarget::Frames {
                params: Arc::clone(&self.params),
                ready,
                reset: true,
            }
        };
        self.rebuild_request(target, self.effective_deadline());
    }

    /// A decoder switch must not inherit the allowance the failed decoder
    /// already spent, or the replacement is declared dead on the very next
    /// poll. Measured on LineageOS Android TV (Pi 4): the platform decoder
    /// gave up inside the startup window, the software handoff inherited the
    /// expired deadline, and the film ended before software could draw.
    fn renew_after_decoder_switch(&mut self) {
        self.recovering = None;
        self.recovery_deadline = None;
        self.deadline = self.control.active_now() + READY_TIMEOUT;
    }

    /// Retries `VideoTarget::Compressed` once with `prefer_software_decoder(true)`
    /// (e.g. `c2.android.*.decoder`) before falling back to Rust software decode.
    fn try_platform_software_fallback(
        &mut self,
        sink: &mut dyn VideoSink,
        shared: &SharedState,
    ) -> bool {
        if !self.target_compressed || self.platform_sw_rescue_used {
            return false;
        }
        if !sink.prefer_software_decoder(true) {
            return false;
        }
        self.platform_sw_rescue_used = true;
        self.renew_after_decoder_switch();
        self.new_producer_for_platform_software_fallback(shared);
        true
    }

    /// A fallback asks for another decoder at the next keyframe. Once
    /// this lane has ended, retire the failed decoder instead of opening
    /// one with no input. Synthetic priming during a surface change does
    /// not count as a picture.
    fn finished_before_fallback(&self) -> bool {
        self.target_compressed
            && self.lane_eof
            && self.retained_packet.is_none()
            && self.replay_queue.is_empty()
            && self.first_picture_observed.load(Ordering::SeqCst)
    }

    fn finish_after_fallback(&self, shared: &SharedState, retired: &AtomicBool) -> PhaseStep {
        if shared.wait_after_video_fallback(self.seek_generation, retired) {
            PhaseStep::Continue(VideoPhase::feeding())
        } else {
            PhaseStep::Break
        }
    }

    fn new_producer_for_platform_software_fallback(&mut self, shared: &SharedState) {
        self.target_compressed = true;
        self.sw_decoder = None;
        self.seek_preview.new_output();
        self.producer = next_producer_id();
        self.control.set_active_producer(self.producer);
        self.output_watch.reset();
        self.need_keyframe = true;
        self.need_present_from_sync = false;
        self.replay_queue.clear();
        self.replay_present_from = None;
        self.mode = None;
        let (obs, ready) = self.make_ready_callback();
        self.first_picture_observed = obs;
        let _ = self.start_recovery_episode();
        self.first_picture_reported = false;
        self.sink_running = None;
        self.retained_frame = None;
        self.refused_packets = 0;
        self.phase = VideoPhase::feeding();
        shared.pipe_pending(Pipe::Video, self.seek_generation);
        let target = VideoTarget::Compressed {
            params: Arc::clone(&self.params),
            ready,
            present_from: self.presenting.for_sink(),
        };
        self.rebuild_request(target, self.effective_deadline());
    }

    /// A platform decoder that accepted the stream and then showed nothing is
    /// a device fault, not a reason to end the film: measured on LineageOS
    /// Android TV (Pi 4), MediaCodec configured H.264, delivered no picture,
    /// failed its own stop(), and sometimes answered NULL input buffers until
    /// the `ndk` crate panicked. The software decoder played the same clip to
    /// the end with zero dropped frames. Returns true when the rescue was
    /// armed and the caller should continue; one rescue per session.
    fn rescue_silent_platform_decoder(
        &mut self,
        sink: &mut dyn VideoSink,
        shared: &SharedState,
        stream: &StreamInfo,
    ) -> bool {
        if !self.target_compressed || self.mode.is_none() {
            return false;
        }
        if self.try_platform_software_fallback(sink, shared) {
            return true;
        }
        if self.software_rescue_used {
            return false;
        }
        self.software_rescue_used = true;
        match make_decoder(&shared.ctx, &stream.params) {
            Ok(d) => {
                self.sw_decoder = Some(d);
                self.renew_after_decoder_switch();
                self.new_producer_for_software_fallback(shared);
                true
            }
            Err(e) => {
                video_decoder_failed(shared, &stream.params, e);
                true
            }
        }
    }

    /// Arms a fallback decoder during `SinkFinish` (after `Pop::Eof`) by issuing
    /// an internal recovery seek back to `self.presenting` so the demuxer re-feeds
    /// packets rather than jumping directly to `VideoPhase::feeding()` at EOF.
    ///
    /// Returns `Some(true)` if a fallback was armed, `Some(false)` if no fallback
    /// is applicable, or `None` if Rust `make_decoder` failed (`video_decoder_failed`
    /// already handled retirement/error and the caller should return).
    fn arm_eof_fallback(
        &mut self,
        sink: &mut dyn VideoSink,
        shared: &SharedState,
        stream: &StreamInfo,
    ) -> Option<bool> {
        if !self.target_compressed || self.first_picture_reported {
            return Some(false);
        }
        if self.try_platform_software_fallback(sink, shared) {
            let recovery_pos = self
                .presenting
                .or_master(shared.master.now().unwrap_or(Duration::ZERO));
            let _ = shared.request_recovery_seek(
                recovery_pos,
                self.effective_deadline(),
                self.seek_generation,
            );
            return Some(true);
        }
        if self.software_rescue_used {
            return Some(false);
        }
        self.software_rescue_used = true;
        match make_decoder(&shared.ctx, &stream.params) {
            Ok(d) => {
                self.sw_decoder = Some(d);
                self.target_compressed = false;
                self.renew_after_decoder_switch();
                let recovery_pos = self
                    .presenting
                    .or_master(shared.master.now().unwrap_or(Duration::ZERO));
                let _ = shared.request_recovery_seek(
                    recovery_pos,
                    self.effective_deadline(),
                    self.seek_generation,
                );
                Some(true)
            }
            Err(e) => {
                video_decoder_failed(shared, &stream.params, e);
                None
            }
        }
    }

    fn new_producer_for_software_fallback(&mut self, shared: &SharedState) {
        self.producer = next_producer_id();
        self.control.set_active_producer(self.producer);
        self.target_compressed = false;
        self.seek_preview.new_output();
        self.output_watch.reset();
        self.need_keyframe = true;
        self.need_present_from_sync = false;
        self.replay_queue.clear();
        self.replay_present_from = None;
        self.mode = None;
        let (obs, ready) = self.make_ready_callback();
        self.first_picture_observed = obs;
        // Healthy fallback renews; pending startup/recovery retains allowance.
        let _ = self.start_recovery_episode();
        self.first_picture_reported = false;
        shared.pipe_pending(Pipe::Video, self.seek_generation);
        self.phase = VideoPhase::feeding();
        self.sink_running = None;
        let target = VideoTarget::Frames {
            params: Arc::clone(&self.params),
            ready,
            reset: true,
        };
        self.rebuild_request(target, self.effective_deadline());
    }

    fn new_producer_for_format_change(
        &mut self,
        new_params: Arc<CodecParameters>,
        shared: &SharedState,
    ) {
        let preserve_ready = self.first_picture_reported;
        self.producer = next_producer_id();
        self.control.set_active_producer(self.producer);
        self.mode = None;
        let (obs, ready) = self.make_ready_callback();
        self.first_picture_observed = obs;
        // A healthy format change gets a new transition allowance without
        // rearming transport readiness or reusing an expired startup deadline.
        if preserve_ready {
            self.deadline = self.control.active_now() + READY_TIMEOUT;
        } else {
            let _ = self.start_recovery_episode();
            self.first_picture_reported = false;
            shared.pipe_pending(Pipe::Video, self.seek_generation);
        }
        self.sink_running = None;
        let target = VideoTarget::Frames {
            params: Arc::clone(&new_params),
            ready,
            reset: false,
        };
        self.params = new_params;
        self.rebuild_request(target, self.effective_deadline());
    }

    /// Rebinds video output to a replacement surface revision during active
    /// playback or background-audio resume without setting `Pipe::Video`
    /// pending or triggering a stream recovery seek.
    ///
    /// When `replay_gop` is true, arms `replay_queue` from `gop_cache` with
    /// `present_from = now` so the replacement decoder reconstructs reference
    /// frames immediately instead of displaying black until the next keyframe.
    fn new_producer_for_surface_rebind(
        &mut self,
        output_revision: u64,
        shared: &SharedState,
        replay_gop: bool,
    ) {
        self.output_revision = output_revision;
        self.seek_preview.new_output();
        self.producer = next_producer_id();
        self.control.set_active_producer(self.producer);
        self.mode = None;
        let (obs, ready) = self.make_ready_callback();
        self.first_picture_observed = obs;
        // Keep transport unblocked while the decoder rebinds/catches up so
        // PiP surface recreation and foreground unlock produce zero audio
        // interruption or rebuffering.
        self.first_picture_reported = true;
        self.recovery_deadline = None;
        self.deadline = self.control.active_now() + READY_TIMEOUT;
        self.retained_frame = None;
        self.pending_format_change = None;
        self.output_watch.reset();
        let now = shared.master.now().unwrap_or(self.last_end);
        let present_from = if self.lane_eof {
            self.gop_cache.last_pts().map_or(now, |last| now.min(last))
        } else {
            now
        };
        self.presenting = PresentFrom::At(present_from);
        self.presenting_for = Some(self.seek_generation);
        self.entered = Some(self.seek_generation);
        self.deferred_fallback = None;
        self.recovering = None;
        self.refused_packets = 0;
        self.phase = VideoPhase::feeding();
        self.sink_running = None;
        self.need_present_from_sync = self.target_compressed;

        if replay_gop {
            let has_gop = self.gop_cache.drain_into_replay(&mut self.replay_queue);
            if has_gop {
                // Any retained packet was already recorded in `gop_cache` when first
                // popped from `lane`; clearing it prevents duplicating it ahead of
                // the replayed GOP.
                self.retained_packet = None;
                self.replay_present_from =
                    if self.target_compressed { None } else { Some(present_from) };
            } else {
                self.replay_present_from = None;
            }
            self.need_keyframe = true;
        } else {
            // Software decoder retained live DPB state (no packets were dropped).
            self.replay_queue.clear();
            self.replay_present_from = None;
            self.need_keyframe = false;
        }

        shared.pipe_primed(Pipe::Video, self.seek_generation);
        shared.video_caught_up(self.seek_generation);

        let target = if self.target_compressed {
            VideoTarget::Compressed {
                params: Arc::clone(&self.params),
                ready,
                present_from: self.presenting.for_sink(),
            }
        } else {
            VideoTarget::Frames {
                params: Arc::clone(&self.params),
                ready,
                reset: true,
            }
        };
        self.rebuild_request(target, self.effective_deadline());
    }

    fn map_control_error(shared: &SharedState, what: &str, e: VideoError) -> PresentOutcome {
        match e {
            VideoError::Superseded | VideoError::Sink(SinkError::Unavailable) => PresentOutcome::NeedsPump,
            VideoError::Sink(SinkError::WouldBlock) => {
                shared.video_wait_brief();
                PresentOutcome::NeedsPump
            }
            other => {
                set_error(shared, format!("{what}: {other}"));
                PresentOutcome::Aborted
            }
        }
    }

    fn sync_playing(&mut self, sink: &mut dyn VideoSink, shared: &SharedState) -> Result<(), VideoError> {
        let running = shared.running();
        if self.sink_running != Some(running) {
            sink.set_playing(self.producer, running)?;
            self.sink_running = Some(running);
        }
        Ok(())
    }

    fn observe_readiness(&mut self, shared: &SharedState) {
        if self.first_picture_reported {
            return;
        }
        if !self.first_picture_observed.load(Ordering::SeqCst) {
            return;
        }
        if self.control.active_producer.load(Ordering::SeqCst) != self.producer.0 {
            return;
        }
        if shared.seek_gen.load(Ordering::SeqCst) != self.seek_generation {
            return;
        }
        self.first_picture_reported = true;
        shared.pipe_primed(Pipe::Video, self.seek_generation);
        self.recovery_deadline = None;
    }

    fn try_present_retained_frame(
        &mut self,
        sink: &mut dyn VideoSink,
        shared: &SharedState,
        realtime: bool,
        retired: &AtomicBool,
    ) -> PresentOutcome {
        let Some(retained) = self.retained_frame.as_ref() else {
            return PresentOutcome::Admitted;
        };
        let pts = retained.pts;
        let paced = realtime && self.first_picture_reported;
        let unprepared = matches!(retained.payload, RetainedFramePayload::Frame(_));
        // An expired raw frame owns no sink credit. Never wait for one
        // just to discard it. Prepared frames still require a decision.
        let expired = unprepared && paced && shared.expired_before_prepare(
            pts, self.sink_running, self.seek_generation, retired,
        );

        if unprepared && !expired {
            let mut retained_val = self.retained_frame.take().unwrap();
            let RetainedFramePayload::Frame(frame) = retained_val.payload else { unreachable!() };
            let mut frame_opt = Some(frame);
            match sink.prepare_frame(self.producer, &mut frame_opt, pts) {
                Ok(token) => {
                    retained_val.payload = RetainedFramePayload::Prepared {
                        token,
                        latched_discard: false,
                    };
                    self.retained_frame = Some(retained_val);
                }
                Err(VideoError::Unsupported) => {
                    retained_val.payload = RetainedFramePayload::Frame(frame_opt.unwrap());
                    self.retained_frame = Some(retained_val);
                }
                Err(VideoError::Sink(SinkError::WouldBlock))
                | Err(VideoError::Sink(SinkError::Unavailable)) => {
                    retained_val.payload = RetainedFramePayload::Frame(frame_opt.unwrap());
                    self.retained_frame = Some(retained_val);
                    shared.video_wait_retry(self.seek_generation, retired);
                    return PresentOutcome::NeedsPump;
                }
                Err(VideoError::Superseded) => {
                    retained_val.payload = RetainedFramePayload::Frame(frame_opt.unwrap());
                    self.retained_frame = Some(retained_val);
                    shared.video_wait_brief();
                    return PresentOutcome::NeedsPump;
                }
                Err(e) => {
                    set_error(shared, format!("prepare_frame error: {e}"));
                    return PresentOutcome::Aborted;
                }
            }
        }

        let is_prepared = matches!(
            self.retained_frame.as_ref().unwrap().payload,
            RetainedFramePayload::Prepared { .. }
        );
        let already_discarding = match &self.retained_frame.as_ref().unwrap().payload {
            RetainedFramePayload::Prepared { latched_discard, .. } => *latched_discard,
            _ => false,
        };

        #[cfg(target_os = "macos")]
        let timing = if realtime { crate::clock::timing::Guard::enter() } else { None };

        let mut due_late = expired || already_discarding;

        if !due_late && paced {
            let lead = if is_prepared { Duration::ZERO } else { sink.frame_lead() };
            let running = self.sink_running;
            match shared.wait_due(pts, lead, running, self.seek_generation, retired) {
                Due::Now => {}
                Due::Resync => {
                    #[cfg(target_os = "macos")]
                    drop(timing);
                    return PresentOutcome::NeedsPump;
                }
                Due::CaughtUp => {
                    #[cfg(target_os = "macos")]
                    drop(timing);
                    shared.video_caught_up(self.seek_generation);
                    return PresentOutcome::NeedsPump;
                }
                Due::Late => {
                    due_late = true;
                }
                Due::Abort => {
                    #[cfg(target_os = "macos")]
                    drop(timing);
                    return PresentOutcome::Aborted;
                }
            }
        }

        if due_late {
            #[cfg(target_os = "macos")]
            drop(timing);
            let mut retained_val = self.retained_frame.take().unwrap();
            return match retained_val.payload {
                RetainedFramePayload::Prepared { token, latched_discard } => {
                    if !latched_discard {
                        shared.state.lock().dropped_frames += 1;
                        shared.video_late(pts, self.seek_generation);
                    }
                    match sink.decide_frame(self.producer, token, FrameDecision::Discard) {
                        Ok(()) => {
                            self.retained_frame = None;
                            PresentOutcome::Admitted
                        }
                        Err(VideoError::Sink(SinkError::WouldBlock))
                        | Err(VideoError::Sink(SinkError::Unavailable)) => {
                            retained_val.payload = RetainedFramePayload::Prepared {
                                token,
                                latched_discard: true,
                            };
                            self.retained_frame = Some(retained_val);
                            shared.video_wait_retry(self.seek_generation, retired);
                            PresentOutcome::NeedsPump
                        }
                        Err(VideoError::Superseded) => {
                            self.retained_frame = None;
                            shared.video_wait_brief();
                            PresentOutcome::NeedsPump
                        }
                        Err(e) => {
                            set_error(shared, format!("decide_frame discard error: {e}"));
                            PresentOutcome::Aborted
                        }
                    }
                }
                RetainedFramePayload::Frame(_) => {
                    shared.state.lock().dropped_frames += 1;
                    shared.video_late(pts, self.seek_generation);
                    self.retained_frame = None;
                    PresentOutcome::Admitted
                }
            };
        }

        if let Err(e) = self.sync_playing(sink, shared) {
            #[cfg(target_os = "macos")]
            drop(timing);
            return Self::map_control_error(shared, "set_playing failed", e);
        }

        let mut retained_val = self.retained_frame.take().unwrap();
        match retained_val.payload {
            RetainedFramePayload::Prepared { token, latched_discard } => {
                let result = sink.decide_frame(self.producer, token, FrameDecision::Present);
                #[cfg(target_os = "macos")]
                drop(timing);
                match result {
                    Ok(()) => {
                        self.seek_preview.on_screen = Some(pts);
                        self.retained_frame = None;
                        PresentOutcome::Admitted
                    }
                    Err(VideoError::Sink(SinkError::WouldBlock))
                    | Err(VideoError::Sink(SinkError::Unavailable)) => {
                        retained_val.payload = RetainedFramePayload::Prepared { token, latched_discard };
                        self.retained_frame = Some(retained_val);
                        shared.video_wait_retry(self.seek_generation, retired);
                        PresentOutcome::NeedsPump
                    }
                    Err(VideoError::Superseded) => {
                        self.retained_frame = None;
                        shared.video_wait_brief();
                        PresentOutcome::NeedsPump
                    }
                    Err(e) => {
                        set_error(shared, format!("decide_frame present error: {e}"));
                        PresentOutcome::Aborted
                    }
                }
            }
            RetainedFramePayload::Frame(frame) => {
                let mut frame_opt = Some(frame);
                let result = sink.push_frame(self.producer, &mut frame_opt, pts);
                #[cfg(target_os = "macos")]
                drop(timing);
                match result {
                    Ok(()) => {
                        self.seek_preview.on_screen = Some(pts);
                        self.retained_frame = None;
                        PresentOutcome::Admitted
                    }
                    Err(error @ (VideoError::Sink(SinkError::WouldBlock)
                    | VideoError::Superseded
                    | VideoError::Sink(SinkError::Unavailable))) => {
                        if let Some(frame) = frame_opt {
                            retained_val.payload = RetainedFramePayload::Frame(frame);
                            self.retained_frame = Some(retained_val);
                        }
                        if matches!(error, VideoError::Superseded) {
                            shared.video_wait_brief();
                        } else {
                            shared.video_wait_retry(self.seek_generation, retired);
                        }
                        PresentOutcome::NeedsPump
                    }
                    Err(e) => {
                        set_error(shared, format!("push_frame error: {e}"));
                        PresentOutcome::Aborted
                    }
                }
            }
        }
    }

    /// Hands the held preview of the seek in progress to the sink. A
    /// preview is lost rather than waited for, and losing one is never an
    /// error: the seek goes on to its target either way.
    fn show_seek_preview(&mut self, sink: &mut dyn VideoSink) {
        if self.seek_preview.held.is_none()
            || self.mode != Some(VideoMode::Frames)
            || self.pending_format_change.is_some()
        {
            // Nothing to show, or the sink is not set up for the picture yet.
            return;
        }
        let Some((frame, pts)) = self.seek_preview.held.take() else { return };
        // The seek's own picture came first, or a newer seek or producer
        // took over: this picture is from before what the screen is due.
        if self.shown_seek >= self.seek_generation
            || self.control.cancelled(self.producer, self.seek_generation)
        {
            return;
        }
        let mut frame = Some(frame);
        match sink.push_preview(self.producer, &mut frame, pts) {
            Ok(()) => self.seek_preview.on_screen = Some(pts),
            Err(VideoError::Unsupported) => self.seek_preview.unsupported = true,
            // Busy, replaced or failed: only this preview is lost. A sink
            // that is broken says so again for the seek's own picture.
            Err(VideoError::Superseded | VideoError::Sink(_)) => {}
        }
    }

    fn drain_one_decoder_frame(
        &mut self,
        shared: &SharedState,
        stream: &StreamInfo,
    ) -> Result<bool, String> {
        if self.retained_frame.is_some() || self.pending_format_change.is_some() {
            return Ok(true);
        }
        let Some(decoder) = self.sw_decoder.as_mut() else { return Ok(false) };
        let recv = std::panic::catch_unwind(AssertUnwindSafe(|| decoder.receive_frame()));
        match recv {
            Ok(Ok(Frame::StreamParams(params))) => {
                let mut changed = self.output_watch.observe(decoder.as_ref(), &mut self.decoded_params);
                changed |= self.decoded_params.merge_output_params(&params);
                if changed {
                    self.pending_format_change = Some(Arc::new(self.decoded_params.clone()));
                }
                // No picture: preserve packet PTS, seek credit and frame counts.
                Ok(true)
            }
            Ok(Ok(Frame::Video(vf))) => {
                let mut format_changed = self.output_watch.observe(decoder.as_ref(), &mut self.decoded_params);
                // Older fork decoders still override only the narrow hooks and
                // leave generation at zero. Their emitted-frame reports remain
                // authoritative until those implementations migrate too.
                if let Some((w, h)) = decoder.output_video_dimensions() {
                    format_changed |= self.decoded_params.width != Some(w)
                        || self.decoded_params.height != Some(h);
                    self.decoded_params.width = Some(w);
                    self.decoded_params.height = Some(h);
                }
                if let Some(format) = decoder.output_pixel_format() {
                    format_changed |= self.decoded_params.pixel_format != Some(format);
                    self.decoded_params.pixel_format = Some(format);
                }
                let mut vf = vf;
                if let Some(fel) = self.fel_composer.as_mut() {
                    let (bw, bh) = (
                        self.decoded_params.width.unwrap_or(0),
                        self.decoded_params.height.unwrap_or(0),
                    );
                    if let Some(composed) = fel.compose_if_ready(&vf, bw, bh) {
                        vf = composed;
                        format_changed |=
                            self.decoded_params.pixel_format != Some(oxideav_core::PixelFormat::Yuv420P16Le);
                        self.decoded_params.pixel_format = Some(oxideav_core::PixelFormat::Yuv420P16Le);
                    }
                }
                format_changed |= self.frame_format.is_none();

                let seed = self.packet_pts_seed.take();
                let ticks = self.frame_clock.time(vf.pts, seed);
                let frame_pts_secs = stream.time_base.seconds_of(ticks).max(0.0);
                let Some(pts) = nonneg_secs_to_duration(frame_pts_secs) else {
                    return Ok(true);
                };
                if format_changed {
                    // the retained picture, including rate, colour and layers.
                    self.pending_format_change = Some(Arc::new(self.decoded_params.clone()));
                }

                if let Some(seek) =
                    preroll_seek(shared, frame_pts_secs, self.seek_generation, &mut self.shown_seek)
                {
                    if seek.origin == SeekOrigin::User {
                        let now = shared.active_now();
                        // Neither inferred timestamps nor internal recovery can buy more time.
                        if vf.pts.is_some() {
                            self.note_preroll_progress(ticks, now);
                        }
                        // A replayed GOP only rebuilds what a new surface lost.
                        if self.replay_present_from.is_none()
                            && self.seek_preview.wants(pts, seek.show_from, now)
                        {
                            // Moved, not copied: the picture is dropped otherwise.
                            self.seek_preview.held = Some((vf, pts));
                            self.seek_preview.offered = Some(now);
                        }
                    }
                    return Ok(true);
                }
                if let Some(floor) = self.replay_present_from {
                    if pts < floor {
                        return Ok(true);
                    }
                    self.replay_present_from = None;
                }
                if !self.fps_resolved {
                    match self.fps_probe {
                        None => self.fps_probe = Some((pts, 0)),
                        Some((start_pts, n)) if pts > start_pts => {
                            let n = n + 1;
                            if n >= 12 {
                                self.fps_resolved = true;
                                let dt = (pts - start_pts).as_secs_f64();
                                if dt > 0.04 {
                                    let fps = snap_standard_fps((n as f64) / dt);
                                    if (1.0..=240.0).contains(&fps) {
                                        let mut should_notify = false;
                                        {
                                            let mut st = shared.state.lock();
                                            if st.video_fps.is_none() {
                                                st.video_fps = Some(fps);
                                                should_notify = true;
                                            }
                                        }
                                        if should_notify {
                                            notify_changed(shared);
                                        }
                                    }
                                }
                            } else {
                                self.fps_probe = Some((start_pts, n));
                            }
                        }
                        _ => {}
                    }
                }

                self.retained_frame = Some(RetainedFrame {
                    payload: RetainedFramePayload::Frame(vf),
                    pts,
                });
                Ok(true)
            }
            Ok(Ok(_)) => Ok(true),
            Ok(Err(oxideav_core::Error::NeedMore)) => Ok(false),
            Ok(Err(oxideav_core::Error::Eof)) => Ok(false),
            Ok(Err(e)) => Err(format!("video decoder error: {e}")),
            Err(_) => Err("video decoder panicked".into()),
        }
    }

    fn handle_present_from(
        &mut self,
        sink: &mut dyn VideoSink,
        shared: &SharedState,
        start: Duration,
    ) -> PresentOutcome {
        match sink.present_from(self.producer, start) {
            Ok(()) => PresentOutcome::Admitted,
            Err(e) => Self::map_control_error(shared, "present_from failed", e),
        }
    }
}

/// Video lane -> platform decoder or registry software decoder -> sink, paced
/// against the clock in realtime, pushed immediately otherwise. The sink
/// follows the clock's run state (`set_playing`).
fn run_video_thread(
    stream: StreamInfo,
    mut sink: Box<dyn VideoSink>,
    lane: Arc<Lane>,
    demux_cv: Arc<Condvar>,
    shared: Arc<SharedState>,
    realtime: bool,
    retired: Arc<AtomicBool>,
) {
    let seen_seek = shared.seek_gen.load(Ordering::SeqCst);
    let (deadline, is_recovery) = VideoSession::deadline_for_generation(&shared, seen_seek);
    let output = sink.output();
    let want_fel_12bit = shared.prefer_fel_12bit && is_dovi_profile7_hevc(&stream.params);
    let mut session = VideoSession::new(
        &stream,
        &shared,
        &retired,
        seen_seek,
        output.revision,
        deadline,
        !want_fel_12bit,
    );
    if want_fel_12bit {
        match open_fel_software_pair(&shared.ctx, &stream.params) {
            Ok((bl_dec, fel)) => {
                session.sw_decoder = Some(bl_dec);
                session.fel_composer = Some(fel);
                let mut st = shared.state.lock();
                st.video_dynamic_range = Some("Dolby Vision P7 FEL (12-bit)".into());
                st.video_bit_depth = Some(12);
            }
            Err(_) => {
                // Fall back cleanly to standard compressed hardware decode if software HEVC unavailable.
                session = VideoSession::new(
                    &stream,
                    &shared,
                    &retired,
                    seen_seek,
                    output.revision,
                    deadline,
                    true,
                );
            }
        }
    }
    if is_recovery {
        session.recovery_deadline = Some(deadline);
    }

    shared.pipe_pending(Pipe::Video, seen_seek);

    let quit = || {
        shared.stopped.load(Ordering::SeqCst)
            || shared.failed.load(Ordering::SeqCst)
            || retired.load(Ordering::SeqCst)
    };
    let mut starved = false;
    let mut detach_state = DetachState::Attached;
    let mut seen_bg_epoch = shared.background_audio_epoch.load(Ordering::SeqCst);
    const BG_VIDEO_DRAIN_AHEAD: Duration = Duration::from_millis(500);
    const TRANSIENT_REBIND_DRAIN_AHEAD: Duration = Duration::from_millis(20);

    let restart_sw_decoder = |session: &mut VideoSession| -> bool {
        if session.sw_decoder.is_none() {
            return true;
        }
        if session.fel_composer.is_some() {
            if let Ok((bl_dec, fel)) = open_fel_software_pair(&shared.ctx, &stream.params) {
                session.sw_decoder = Some(bl_dec);
                session.fel_composer = Some(fel);
            }
            return true;
        }
        match make_decoder(&shared.ctx, &stream.params) {
            Ok(d) => {
                session.sw_decoder = Some(d);
                true
            }
            Err(e) => {
                let mut st = shared.state.lock();
                let _ = st.error.get_or_insert_with(|| format!("video decoder failed to restart: {e}"));
                st.video = None;
                drop(st);
                notify_changed(&shared);
                false
            }
        }
    };

    'pump: while !quit() {
        shared.video_wake.store(false, Ordering::SeqCst);

        // --- background audio-only & transient active-playback surface detach ---
        let bg_requested = shared.background_audio.load(Ordering::SeqCst);
        let bg_epoch = shared.background_audio_epoch.load(Ordering::SeqCst);
        let bg_toggled = bg_epoch != seen_bg_epoch;
        if bg_toggled {
            seen_bg_epoch = bg_epoch;
        }

        if bg_requested {
            if detach_state != DetachState::BackgroundAudio {
                detach_state = DetachState::BackgroundAudio;
                session.control.invalidate_producer();
                session.mode = None;
                session.sink_running = None;
                session.retained_frame = None;
                session.pending_format_change = None;
                session.replay_queue.clear();
                session.replay_present_from = None;
                session.recovery_deadline = None;
                session.first_picture_reported = true;
                shared.pipe_primed(Pipe::Video, session.seek_generation);
                shared.video_caught_up(session.seek_generation);
            }
        } else if bg_toggled && detach_state == DetachState::Attached {
            // A rapid `set_background_audio(true) -> retire -> register -> set_background_audio(false)`
            // completed before `video_pump` observed `background_audio == true`. Rebind seamlessly
            // on the new surface revision instead of falling into a recovery seek.
            let bg_output = sink.output();
            if !bg_output.available {
                detach_state = DetachState::BackgroundAudio;
                session.control.invalidate_producer();
                session.mode = None;
                session.sink_running = None;
                session.retained_frame = None;
                session.pending_format_change = None;
                session.replay_queue.clear();
                session.replay_present_from = None;
                session.recovery_deadline = None;
                session.first_picture_reported = true;
                shared.pipe_primed(Pipe::Video, session.seek_generation);
                shared.video_caught_up(session.seek_generation);
            } else if bg_output.revision != session.output_revision || session.mode.is_none() {
                if shared.seek_gen.load(Ordering::SeqCst) != session.seek_generation {
                    session.output_revision = bg_output.revision;
                    continue;
                }
                let replay_gop = session.target_compressed;
                session.new_producer_for_surface_rebind(bg_output.revision, &shared, replay_gop);
                continue;
            }
        }

        if detach_state != DetachState::Attached {
            let detach_output = sink.output();
            let stay_detached = match detach_state {
                DetachState::BackgroundAudio => bg_requested || !detach_output.available,
                DetachState::TransientRebind { deadline, .. } => {
                    if !shared.running() {
                        // Paused or suspended while surface is missing: exit transient
                        // rebind and let the normal paused recovery handler take over.
                        detach_state = DetachState::Attached;
                        continue;
                    }
                    if !detach_output.available {
                        if session.control.active_now() >= deadline {
                            set_error(&shared, "platform video output recovery timed out".into());
                            return;
                        }
                        true
                    } else {
                        false
                    }
                }
                DetachState::Attached => false,
            };

            if stay_detached {
                let gen_now = shared.seek_gen.load(Ordering::SeqCst);
                if gen_now != session.seek_generation {
                    session.seek_generation = gen_now;
                    session.retained_packet = None;
                    session.gop_cache.clear();
                    session.replay_queue.clear();
                    session.replay_present_from = None;
                    session.lane_eof = false;
                    session.retained_frame = None;
                    session.pending_format_change = None;
                    session.last_end = Duration::ZERO;
                    session.phase = VideoPhase::feeding();
                    session.first_picture_reported = true;
                    session.recovery_deadline = None;
                    shared.pipe_primed(Pipe::Video, gen_now);
                    shared.video_caught_up(gen_now);
                    continue;
                }

                if !realtime {
                    shared.video_wait_while_paused(&retired);
                    if quit() {
                        break;
                    }
                    if shared.seek_gen.load(Ordering::SeqCst) != session.seek_generation
                        || shared.video_wake.load(Ordering::SeqCst)
                    {
                        continue;
                    }
                }

                if session.lane_eof {
                    if matches!(detach_state, DetachState::BackgroundAudio) {
                        if realtime && session.last_end > Duration::ZERO {
                            match shared.preroll_video(
                                session.last_end,
                                Some(shared.running()),
                                Some(Duration::ZERO),
                                session.seek_generation,
                                &retired,
                            ) {
                                Preroll::Resync => continue,
                                Preroll::Go | Preroll::Abort => break 'pump,
                            }
                        }
                        break 'pump;
                    }
                    if realtime
                        && session.last_end > Duration::ZERO
                        && shared.master.now().is_some_and(|n| n >= session.last_end)
                    {
                        break 'pump;
                    }
                    shared.video_wait_brief();
                    continue;
                }

                let QueuedPacket { packet, metadata } =
                    if let Some(queued) = session.retained_packet.take() {
                        queued
                    } else {
                        let seen_seek = session.seek_generation;
                        let transient_deadline = match detach_state {
                            DetachState::TransientRebind { deadline, .. } => Some(deadline),
                            _ => None,
                        };
                        let woken = || {
                            quit()
                                || shared.video_wake.load(Ordering::SeqCst)
                                || shared.seek_gen.load(Ordering::SeqCst) != seen_seek
                                || (bg_requested && !shared.background_audio.load(Ordering::SeqCst))
                                || transient_deadline.is_some_and(|dl| {
                                    !shared.running()
                                        || sink.output().available
                                        || session.control.active_now() >= dl
                                })
                        };
                        let report = |dry| shared.pipe_starved(Pipe::Video, dry);
                        match lane.pop(seen_seek, &demux_cv, woken, &mut starved, report) {
                            Pop::Packet(p) => {
                                session.gop_cache.record(&p, stream.time_base);
                                p
                            }
                            Pop::Wake => continue,
                            Pop::Eof => {
                                session.lane_eof = true;
                                continue;
                            }
                        }
                    };

                let pts = packet
                    .pts
                    .or(packet.dts)
                    .and_then(|ticks| ticks_to_duration(stream.time_base, ticks.max(0)))
                    .unwrap_or(session.last_end);

                let drain_ahead = match detach_state {
                    DetachState::BackgroundAudio => BG_VIDEO_DRAIN_AHEAD,
                    DetachState::TransientRebind { .. } => TRANSIENT_REBIND_DRAIN_AHEAD,
                    DetachState::Attached => BG_VIDEO_DRAIN_AHEAD,
                };

                if realtime {
                    match shared.preroll_video(
                        pts,
                        Some(shared.running()),
                        Some(drain_ahead),
                        session.seek_generation,
                        &retired,
                    ) {
                        Preroll::Go => {}
                        Preroll::Resync => {
                            session.retained_packet = Some(QueuedPacket { packet, metadata });
                            continue;
                        }
                        Preroll::Abort => return,
                    }
                }

                if let DetachState::TransientRebind { drained_any, .. } = &mut detach_state {
                    *drained_any = true;
                }
                if let Some(end) = packet_end_secs(&packet).and_then(nonneg_secs_to_duration) {
                    session.last_end = session.last_end.max(end);
                }
                continue;
            }

            let sw_needs_reopen = match detach_state {
                DetachState::BackgroundAudio => true,
                DetachState::TransientRebind { drained_any, .. } => drained_any,
                DetachState::Attached => false,
            };
            detach_state = DetachState::Attached;
            if shared.seek_gen.load(Ordering::SeqCst) != session.seek_generation {
                session.output_revision = detach_output.revision;
                continue;
            }
            let replay_gop = session.target_compressed || sw_needs_reopen;
            session.new_producer_for_surface_rebind(detach_output.revision, &shared, replay_gop);
            if sw_needs_reopen && !restart_sw_decoder(&mut session) {
                return;
            }
            continue;
        }

        // --- control plane: seek / output / format / transition / ready / deadline ---

        let gen_now = shared.seek_gen.load(Ordering::SeqCst);
        if gen_now != session.seek_generation {
            let (new_deadline, is_recovery) = VideoSession::deadline_for_generation(&shared, gen_now);
            session.new_producer_for_seek(gen_now, new_deadline, is_recovery, &shared);
            if !restart_sw_decoder(&mut session) {
                return;
            }
            continue;
        }

        let output = sink.output();
        if !output.available || output.revision != session.output_revision {
            let active_foreground = realtime && shared.running() && session.first_picture_reported;
            if active_foreground {
                if output.available {
                    // Active foreground/PiP surface swap: rebind in place without
                    // buffering or seeking the stream.
                    let replay_gop = session.target_compressed;
                    session.new_producer_for_surface_rebind(output.revision, &shared, replay_gop);
                    continue;
                }
                // Active foreground/PiP surface temporarily destroyed: release the
                // old surface lease immediately and keep audio running smoothly while
                // waiting (up to READY_TIMEOUT) for the replacement surface.
                let had_replay_pending = !session.replay_queue.is_empty();
                session.control.invalidate_producer();
                session.mode = None;
                session.sink_running = None;
                session.retained_frame = None;
                session.pending_format_change = None;
                session.replay_queue.clear();
                session.replay_present_from = None;
                let deadline = session.control.active_now() + READY_TIMEOUT;
                detach_state = DetachState::TransientRebind {
                    deadline,
                    drained_any: had_replay_pending,
                };
                continue;
            }

            session.control.invalidate_producer();
            session.mode = None;
            session.sink_running = None;
            // Fresh healthy outage renews; pending startup/recovery retains allowance.
            let _ = session.start_recovery_episode();
            session.first_picture_reported = false;
            let (obs, _) = session.make_ready_callback();
            session.first_picture_observed = obs;
            shared.pipe_pending(Pipe::Video, session.seek_generation);

            let held = session
                .presenting
                .recovery_position(shared.master.now().unwrap_or(Duration::ZERO));
            let recovery_dl = session.effective_deadline();
            if session.control.active_now() >= recovery_dl {
                set_error(&shared, "platform video output recovery timed out".into());
                return;
            }
            if output.available && output.revision != session.output_revision {
                session.output_revision = output.revision;
                // Publish recovery origin/deadline atomically with the new generation.
                let _ = shared.request_recovery_seek(held, recovery_dl, session.seek_generation);
            } else {
                shared.video_wait_retry(session.seek_generation, &retired);
            }
            continue;
        }

        // Format must install before transferring a retained frame.
        if let Some(new_params) = session.pending_format_change.take() {
            session.new_producer_for_format_change(new_params, &shared);
            continue;
        }

        let transition = match session.deferred_fallback.take() {
            Some(error) => Poll::Ready(Err(error)),
            None => sink.poll_transition(&session.request),
        };
        let transition_ready = match transition {
            Poll::Ready(Ok(mode)) => {
                let first_config = session.mode.is_none();
                session.mode = Some(mode);
                session.output_revision = output.revision;
                if first_config && matches!(mode, VideoMode::Frames) {
                    if let (Some(w), Some(h)) = (session.params.width, session.params.height) {
                        if w > 0 && h > 0 {
                            let changed = shared.state.lock().video_size.replace((w, h)) != Some((w, h));
                            if changed {
                                notify_changed(&shared);
                            }
                        }
                    }
                    session.frame_format = Some((*session.params).clone());
                    if let Some(rate) = session.params.frame_rate.filter(|r| r.num > 0 && r.den > 0) {
                        let fps = rate.num as f64 / rate.den as f64;
                        session.fps_resolved = true;
                        let changed = shared.state.lock().video_fps.replace(fps) != Some(fps);
                        if changed { notify_changed(&shared); }
                    }
                }
                // Cached playing state reapplies only to a newly configured producer.
                if first_config {
                    session.sink_running = None;
                    let decoder = match mode {
                        VideoMode::Compressed => Some(sink.platform_decoder()),
                        VideoMode::Frames => Some("software"),
                        VideoMode::Retired => None,
                    };
                    if let Some(decoder) = decoder {
                        let label = if session.fel_composer.is_some() {
                            "hevc · Dolby Vision FEL 12-bit (Dual HEVC)".to_string()
                        } else {
                            format!("{} · {decoder}", session.params.codec_id.as_str())
                        };
                        let (dr, bd, chr) = describe_video_signal(
                            &session.decoded_params,
                            session.fel_composer.is_some(),
                        );
                        let changed = {
                            let mut st = shared.state.lock();
                            let mut c = st.video_decoder.replace(label.clone()) != Some(label);
                            c |= st.video_dynamic_range.replace(dr.clone()) != Some(dr);
                            c |= st.video_bit_depth != bd;
                            st.video_bit_depth = bd;
                            c |= st.video_chroma != chr;
                            st.video_chroma = chr;
                            c
                        };
                        if changed {
                            notify_changed(&shared);
                        }
                    }
                }
                true
            }
            Poll::Ready(Err(error @ VideoError::Sink(SinkError::Fallback(_)))) => {
                if session.target_compressed && !session.lane_eof && session.replay_queue.is_empty()
                    && session.first_picture_observed.load(Ordering::SeqCst)
                {
                    // A late failure can arrive just before the EOF marker.
                    // Don't retire video for a missing software decoder until
                    // there is a sync sample it could actually decode.
                    session.observe_readiness(&shared);
                    let generation = session.seek_generation;
                    let input = if let Some(q) = session.retained_packet.take() {
                        Pop::Packet(q)
                    } else {
                        let wake = || quit() || shared.video_wake.load(Ordering::SeqCst)
                            || shared.seek_gen.load(Ordering::SeqCst) != generation;
                        let report = |dry| shared.pipe_starved(Pipe::Video, dry);
                        let next = lane.pop(generation, &demux_cv, wake, &mut starved, report);
                        if let Pop::Packet(q) = &next {
                            session.gop_cache.record(q, stream.time_base);
                        }
                        next
                    };
                    match input {
                        Pop::Eof => session.lane_eof = true,
                        Pop::Packet(q) if q.packet.flags.keyframe || q.metadata.container_keyframe => {
                            session.retained_packet = Some(q);
                        }
                        Pop::Packet(_) | Pop::Wake => {
                            session.deferred_fallback = Some(error);
                            continue;
                        }
                    }
                }
                if session.finished_before_fallback() {
                    if shared.wait_after_video_fallback(session.seek_generation, &retired) {
                        continue;
                    }
                    break 'pump;
                }
                if session.try_platform_software_fallback(&mut *sink, &shared) {
                    continue;
                }
                if session.target_compressed {
                    match make_decoder(&shared.ctx, &stream.params) {
                        Ok(d) => {
                            session.sw_decoder = Some(d);
                            session.renew_after_decoder_switch();
                            session.new_producer_for_software_fallback(&shared);
                            continue;
                        }
                        Err(e) => {
                            video_decoder_failed(&shared, &stream.params, e);
                            return;
                        }
                    }
                } else {
                    set_error(&shared, "video frame sink unsupported".into());
                    return;
                }
            }
            Poll::Ready(Err(VideoError::Unsupported)) => {
                if session.target_compressed {
                    match make_decoder(&shared.ctx, &stream.params) {
                        Ok(d) => {
                            session.sw_decoder = Some(d);
                            session.renew_after_decoder_switch();
                            session.new_producer_for_software_fallback(&shared);
                            continue;
                        }
                        Err(e) => {
                            video_decoder_failed(&shared, &stream.params, e);
                            return;
                        }
                    }
                } else {
                    set_error(&shared, "video frame sink unsupported".into());
                    return;
                }
            }
            Poll::Ready(Err(VideoError::Superseded))
            | Poll::Ready(Err(VideoError::Sink(SinkError::Unavailable)))
            | Poll::Ready(Err(VideoError::Sink(SinkError::WouldBlock))) => false,
            Poll::Ready(Err(VideoError::Sink(SinkError::Fatal(e)))) => {
                set_error(&shared, format!("video sink fatal error: {e}"));
                return;
            }
            Poll::Pending => session.mode.is_some(),
        };

        session.observe_readiness(&shared);

        if (session.mode.is_none() || !session.first_picture_reported) && session.readiness_expired() {
            if session.rescue_silent_platform_decoder(&mut *sink, &shared, &stream) {
                if shared.state.lock().video.is_none() || shared.failed.load(Ordering::SeqCst) {
                    return;
                }
                continue;
            }
            set_error(
                &shared,
                "platform video decoder produced no presentable picture before the seek deadline".into(),
            );
            return;
        }
        if shared.video_catchup_expired(session.seek_generation) {
            set_error(&shared, "software video decoder could not catch up while buffering".into());
            return;
        }

        // Every transient result still services readiness and the active budget.
        // In particular, unavailable output must not turn into an unbounded spin.
        if !transition_ready {
            shared.video_wait_retry(session.seek_generation, &retired);
            continue;
        }

        if !realtime {
            shared.video_wait_while_paused(&retired);
            if quit() {
                break;
            }
            if shared.seek_gen.load(Ordering::SeqCst) != session.seek_generation
                || shared.video_wake.load(Ordering::SeqCst)
            {
                continue;
            }
        }

        if session.mode.is_some() {
            if let Err(e) = session.sync_playing(&mut *sink, &shared) {
                match VideoSession::map_control_error(&shared, "sync_video_sink failed", e) {
                    PresentOutcome::Aborted => return,
                    PresentOutcome::NeedsPump => continue,
                    PresentOutcome::Admitted => {}
                }
            }
        }

        // Mode must be configured before admitting media (except retained during format install).
        if session.mode.is_none() {
            shared.video_wait_retry(session.seek_generation, &retired);
            continue;
        }

        // --- one phase step ---
        let phase = std::mem::replace(&mut session.phase, VideoPhase::feeding());
        match step_video_phase(
            phase,
            &mut session,
            &mut *sink,
            &lane,
            &demux_cv,
            &stream,
            &shared,
            realtime,
            &retired,
            &mut starved,
        ) {
            PhaseStep::Continue(next) => {
                session.phase = next;
                continue;
            }
            PhaseStep::Break => break 'pump,
            PhaseStep::Return => return,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn step_video_phase(
    phase: VideoPhase,
    session: &mut VideoSession,
    sink: &mut dyn VideoSink,
    lane: &Lane,
    demux_cv: &Condvar,
    stream: &StreamInfo,
    shared: &Arc<SharedState>,
    realtime: bool,
    retired: &Arc<AtomicBool>,
    starved: &mut bool,
) -> PhaseStep {
    let quit = || {
        shared.stopped.load(Ordering::SeqCst)
            || shared.failed.load(Ordering::SeqCst)
            || retired.load(Ordering::SeqCst)
    };
    // A preview held for a format change shows before more is decoded.
    session.show_seek_preview(sink);
    match phase {
        VideoPhase::Feeding(feeding) => {
            if session.retained_frame.is_some() {
                match session.try_present_retained_frame(sink, shared, realtime, retired) {
                    PresentOutcome::Admitted => {}
                    PresentOutcome::NeedsPump => return PhaseStep::Continue(VideoPhase::Feeding(feeding)),
                    PresentOutcome::Aborted => return PhaseStep::Return,
                }
            }

            if session.sw_decoder.is_some()
                && session.retained_frame.is_none()
                && session.pending_format_change.is_none()
            {
                match session.drain_one_decoder_frame(shared, stream) {
                    Ok(true) => return PhaseStep::Continue(VideoPhase::Feeding(feeding)),
                    Ok(false) => {}
                    Err(e) => {
                        set_error(shared, e);
                        return PhaseStep::Return;
                    }
                }
            }

            let QueuedPacket { packet, metadata } =
                if let Some(queued) = session.retained_packet.take() {
                    queued
                } else if let Some(replayed) = session.replay_queue.pop_front() {
                    replayed
                } else if session.lane_eof {
                    return PhaseStep::Continue(VideoPhase::FlushPending(feeding.into_eof()));
                } else {
                    let seen_seek = session.seek_generation;
                    let ready_by = session.effective_deadline();
                    let waiting = !session.first_picture_reported;
                    let woken = || {
                        quit()
                            || Some(shared.running()) != session.sink_running
                            || shared.video_wake.load(Ordering::SeqCst)
                            || shared.seek_gen.load(Ordering::SeqCst) != seen_seek
                            || shared.video_catchup_expired(seen_seek)
                            // SOFTWARE and compressed: readiness deadline wakes the empty wait.
                            || (waiting && session.control.active_now() >= ready_by)
                    };
                    let report = |dry| shared.pipe_starved(Pipe::Video, dry);
                    match lane.pop(seen_seek, demux_cv, woken, starved, report) {
                        Pop::Packet(p) => {
                            session.gop_cache.record(&p, stream.time_base);
                            p
                        }
                        Pop::Wake => return PhaseStep::Continue(VideoPhase::Feeding(feeding)),
                        Pop::Eof => {
                            session.lane_eof = true;
                            return PhaseStep::Continue(VideoPhase::FlushPending(feeding.into_eof()));
                        }
                    }
                };

            if let Some(end) = packet_end_secs(&packet).and_then(nonneg_secs_to_duration) {
                session.last_end = session.last_end.max(end);
            }
            session.frame_clock.note_duration(packet.duration);

            shared.software_video.store(!session.target_compressed && session.sw_decoder.is_some(), Ordering::SeqCst);
            let random_access = packet.flags.keyframe || metadata.container_keyframe;
            if session.need_keyframe && !random_access {
                // Drop dependents until a restart keyframe is accepted.
                return PhaseStep::Continue(VideoPhase::Feeding(feeding));
            }

            if session.target_compressed && packet.pts.is_none() {
                match make_decoder(&shared.ctx, &stream.params) {
                    Ok(d) => {
                        session.sw_decoder = Some(d);
                        // Retain the packet through software handoff; never clone.
                        session.retained_packet = Some(QueuedPacket { packet, metadata });
                        session.renew_after_decoder_switch();
                        session.new_producer_for_software_fallback(shared);
                        return PhaseStep::Continue(VideoPhase::feeding());
                    }
                    Err(e) => {
                        video_decoder_failed(shared, &stream.params, e);
                        return PhaseStep::Return;
                    }
                }
            }

            if session.target_compressed {
                let ticks = packet.pts.unwrap_or(0).max(0);
                let Some(pts) = ticks_to_duration(stream.time_base, ticks) else {
                    return PhaseStep::Continue(VideoPhase::Feeding(feeding));
                };
                let seen_seek = session.seek_generation;
                if session.presenting_for != Some(seen_seek) {
                    session.presenting_for = Some(seen_seek);
                    session.recovering = None;
                    session.presenting = PresentFrom::At(show_from(shared, seen_seek).unwrap_or(pts));
                    session.need_present_from_sync = false;
                    match session.handle_present_from(sink, shared, session.presenting.for_sink()) {
                        PresentOutcome::Admitted => {}
                        PresentOutcome::NeedsPump => {
                            session.retained_packet = Some(QueuedPacket { packet, metadata });
                            return PhaseStep::Continue(VideoPhase::Feeding(feeding));
                        }
                        PresentOutcome::Aborted => return PhaseStep::Return,
                    }
                } else if session.need_present_from_sync {
                    match session.handle_present_from(sink, shared, session.presenting.for_sink()) {
                        PresentOutcome::Admitted => {
                            session.need_present_from_sync = false;
                        }
                        PresentOutcome::NeedsPump => {
                            session.retained_packet = Some(QueuedPacket { packet, metadata });
                            return PhaseStep::Continue(VideoPhase::Feeding(feeding));
                        }
                        PresentOutcome::Aborted => return PhaseStep::Return,
                    }
                }
                if session.entered != Some(seen_seek) && random_access {
                    session.entered = Some(seen_seek);
                    if show_from(shared, seen_seek).is_none()
                        && matches!(
                            entry::entry(&stream.params, &packet.data),
                            entry::Entry::Recovery { .. }
                        )
                    {
                        session.recovering = Some(entry::Recovery::new());
                        session.presenting = PresentFrom::HiddenUntilRecovery;
                        match session.handle_present_from(sink, shared, session.presenting.for_sink()) {
                            PresentOutcome::Admitted => {}
                            PresentOutcome::NeedsPump => {
                                session.retained_packet = Some(QueuedPacket { packet, metadata });
                                return PhaseStep::Continue(VideoPhase::Feeding(feeding));
                            }
                            PresentOutcome::Aborted => return PhaseStep::Return,
                        }
                    }
                }
                if let Some(recovery) = session.recovering.as_mut() {
                    if recovery.recovered(&stream.params, &packet.data) {
                        session.recovering = None;
                        session.presenting = PresentFrom::At(pts);
                        match session.handle_present_from(sink, shared, session.presenting.for_sink()) {
                            PresentOutcome::Admitted => {}
                            PresentOutcome::NeedsPump => {
                                session.retained_packet = Some(QueuedPacket { packet, metadata });
                                return PhaseStep::Continue(VideoPhase::Feeding(feeding));
                            }
                            PresentOutcome::Aborted => return PhaseStep::Return,
                        }
                    }
                }

                let waiting = !session.first_picture_reported;
                if waiting && session.readiness_expired() {
                    if session.rescue_silent_platform_decoder(sink, shared, stream) {
                        if shared.state.lock().video.is_none() || shared.failed.load(Ordering::SeqCst) {
                            return PhaseStep::Return;
                        }
                        return PhaseStep::Continue(VideoPhase::feeding());
                    }
                    set_error(
                        shared,
                        "platform video decoder produced no presentable picture before the seek deadline"
                            .into(),
                    );
                    return PhaseStep::Return;
                }

                if realtime && !waiting {
                    if let Err(e) = session.sync_playing(sink, shared) {
                        match VideoSession::map_control_error(shared, "sync_video_sink failed", e) {
                            PresentOutcome::Aborted => return PhaseStep::Return,
                            PresentOutcome::NeedsPump => {
                                session.retained_packet = Some(QueuedPacket { packet, metadata });
                                return PhaseStep::Continue(VideoPhase::Feeding(feeding));
                            }
                            PresentOutcome::Admitted => {}
                        }
                    }
                    match shared.preroll_video(
                        pts,
                        session.sink_running,
                        None,
                        seen_seek,
                        retired,
                    ) {
                        Preroll::Go => {}
                        Preroll::Resync => {
                            session.retained_packet = Some(QueuedPacket { packet, metadata });
                            return PhaseStep::Continue(VideoPhase::Feeding(feeding));
                        }
                        Preroll::Abort => return PhaseStep::Return,
                    }
                }

                if let Err(e) = session.sync_playing(sink, shared) {
                    match VideoSession::map_control_error(shared, "sync_video_sink failed", e) {
                        PresentOutcome::Aborted => return PhaseStep::Return,
                        PresentOutcome::NeedsPump => {
                            session.retained_packet = Some(QueuedPacket { packet, metadata });
                            return PhaseStep::Continue(VideoPhase::Feeding(feeding));
                        }
                        PresentOutcome::Admitted => {}
                    }
                }
                let mut pkt_opt = Some(packet);
                match sink.push_packet(session.producer, &mut pkt_opt, pts, random_access) {
                    Ok(()) => {
                        // Accepted: keyframe requirement satisfied.
                        session.need_keyframe = false;
                    }
                    Err(VideoError::Sink(SinkError::WouldBlock)) => {
                        if let Some(pkt) = pkt_opt {
                            session.retained_packet = Some(QueuedPacket { packet: pkt, metadata });
                        }
                        if waiting && session.readiness_expired() {
                            set_error(
                                shared,
                                "platform video decoder stalled before its first presentable picture"
                                    .into(),
                            );
                            return PhaseStep::Return;
                        }
                        shared.video_wait_retry(session.seek_generation, retired);
                        return PhaseStep::Continue(VideoPhase::Feeding(feeding));
                    }
                    Err(error @ VideoError::Sink(SinkError::Fallback(_))) => {
                        // Use the same restart/EOF decision as a failed transition.
                        session.retained_packet = pkt_opt.map(|packet| QueuedPacket { packet, metadata });
                        session.deferred_fallback = Some(error);
                        return PhaseStep::Continue(VideoPhase::Feeding(feeding));
                    }
                    Err(VideoError::Unsupported) => {
                        // Retain owned input through software handoff; never clone.
                        if let Some(pkt) = pkt_opt {
                            session.retained_packet =
                                Some(QueuedPacket { packet: pkt, metadata });
                        }
                        match make_decoder(&shared.ctx, &stream.params) {
                            Ok(d) => {
                                session.sw_decoder = Some(d);
                                session.renew_after_decoder_switch();
                                session.new_producer_for_software_fallback(shared);
                                return PhaseStep::Continue(VideoPhase::feeding());
                            }
                            Err(e) => {
                                video_decoder_failed(shared, &stream.params, e);
                                return PhaseStep::Return;
                            }
                        }
                    }
                    Err(VideoError::Superseded) => {
                        if let Some(pkt) = pkt_opt {
                            session.retained_packet =
                                Some(QueuedPacket { packet: pkt, metadata });
                        }
                        return PhaseStep::Continue(VideoPhase::Feeding(feeding));
                    }
                    Err(VideoError::Sink(SinkError::Unavailable)) => {
                        if let Some(pkt) = pkt_opt {
                            session.retained_packet =
                                Some(QueuedPacket { packet: pkt, metadata });
                        }
                        return PhaseStep::Continue(VideoPhase::Feeding(feeding));
                    }
                    Err(VideoError::Sink(SinkError::Fatal(f))) => {
                        set_error(shared, format!("video fatal error: {f}"));
                        return PhaseStep::Return;
                    }
                }
            } else if session.sw_decoder.is_some() {
                if skips_before_target(shared, stream, &packet, session.shown_seek, &mut session.non_reference) {
                    return PhaseStep::Continue(VideoPhase::Feeding(feeding));
                }
                if session.seek_preview.clean.is_none() {
                    // Only a decode that starts at a whole picture previews:
                    // after a dependent picture or a recovery point the
                    // pictures before the target may be damaged.
                    session.seek_preview.clean = Some(
                        !session.seek_preview.unsupported
                            && random_access
                            && matches!(
                                entry::entry(&stream.params, &packet.data),
                                entry::Entry::Refresh
                            ),
                    );
                }
                // Carry packet PTS for untimed decoded pictures.
                session.packet_pts_seed = packet.pts;
                let send_res = if let Some(fel) = session.fel_composer.as_mut() {
                    let bl_pkt = fel.feed_stdl_packet(&packet);
                    let decoder = session.sw_decoder.as_mut().unwrap();
                    std::panic::catch_unwind(AssertUnwindSafe(|| decoder.send_packet(&bl_pkt)))
                } else {
                    let decoder = session.sw_decoder.as_mut().unwrap();
                    std::panic::catch_unwind(AssertUnwindSafe(|| decoder.send_packet(&packet)))
                };
                match send_res {
                    Ok(Ok(())) => {
                        session.need_keyframe = false;
                        session.refused_packets = 0;
                        match session.drain_one_decoder_frame(shared, stream) {
                            // A picture before the target shows at once.
                            Ok(_) => session.show_seek_preview(sink),
                            Err(e) => {
                                set_error(shared, e);
                                return PhaseStep::Return;
                            }
                        }
                    }
                    // A damaged packet is dropped, as FFmpeg drops one it
                    // cannot decode; need_keyframe stays until a packet is
                    // accepted. Three in a row retire the video stream.
                    Ok(Err(e)) => {
                        session.refused_packets += 1;
                        if session.refused_packets >= 3 {
                            retire_video(shared, format!("video decoder refused 3 packets in a row: {e}"));
                            return PhaseStep::Return;
                        }
                    }
                    Err(_) => {
                        set_error(shared, "video decoder send_packet panicked".into());
                        return PhaseStep::Return;
                    }
                }
            }
            PhaseStep::Continue(VideoPhase::Feeding(feeding))
        }

        VideoPhase::FlushPending(pending) => {
            let draining = pending.flush(session.sw_decoder.as_mut(), session.fel_composer.as_mut());
            PhaseStep::Continue(VideoPhase::Draining(draining))
        }

        VideoPhase::Draining(draining) => {
            if session.retained_frame.is_some() {
                match session.try_present_retained_frame(sink, shared, realtime, retired) {
                    PresentOutcome::Admitted => {}
                    PresentOutcome::NeedsPump => {
                        return PhaseStep::Continue(VideoPhase::Draining(draining));
                    }
                    PresentOutcome::Aborted => return PhaseStep::Return,
                }
            }
            if session.pending_format_change.is_some() {
                return PhaseStep::Continue(VideoPhase::Draining(draining));
            }
            if session.sw_decoder.is_some() && session.retained_frame.is_none() {
                match session.drain_one_decoder_frame(shared, stream) {
                    Ok(true) => PhaseStep::Continue(VideoPhase::Draining(draining)),
                    Ok(false) => {
                        shared.video_caught_up(session.seek_generation);
                        PhaseStep::Continue(VideoPhase::SinkFinish(draining.into_sink_finish()))
                    }
                    Err(e) => {
                        set_error(shared, e);
                        PhaseStep::Return
                    }
                }
            } else if session.retained_frame.is_none() {
                shared.video_caught_up(session.seek_generation);
                PhaseStep::Continue(VideoPhase::SinkFinish(draining.into_sink_finish()))
            } else {
                PhaseStep::Continue(VideoPhase::Draining(draining))
            }
        }

        VideoPhase::SinkFinish(finish) => {
            if session.retained_frame.is_some() {
                match session.try_present_retained_frame(sink, shared, realtime, retired) {
                    PresentOutcome::Admitted => {}
                    PresentOutcome::NeedsPump => {
                        return PhaseStep::Continue(VideoPhase::SinkFinish(finish));
                    }
                    PresentOutcome::Aborted => return PhaseStep::Return,
                }
                if session.retained_frame.is_some() {
                    return PhaseStep::Continue(VideoPhase::SinkFinish(finish));
                }
            }
            match sink.poll_transition(&session.request) {
                Poll::Ready(Err(VideoError::Sink(SinkError::Fallback(e)))) => {
                    if session.finished_before_fallback() {
                        return session.finish_after_fallback(shared, retired);
                    }
                    match session.arm_eof_fallback(sink, shared, stream) {
                        Some(true) => return PhaseStep::Continue(VideoPhase::SinkFinish(finish)),
                        Some(false) => {
                            set_error(shared, format!("video sink error during finish: {e}"));
                            return PhaseStep::Return;
                        }
                        None => return PhaseStep::Return,
                    }
                }
                Poll::Ready(Err(e)) => {
                    set_error(shared, format!("video sink error during finish: {e}"));
                    return PhaseStep::Return;
                }
                _ => {}
            }
            if let Err(e) = session.sync_playing(sink, shared) {
                match VideoSession::map_control_error(shared, "sync_video_sink fatal", e) {
                    PresentOutcome::Aborted => return PhaseStep::Return,
                    PresentOutcome::NeedsPump => {
                        return PhaseStep::Continue(VideoPhase::SinkFinish(finish));
                    }
                    PresentOutcome::Admitted => {}
                }
            }
            match finish.poll_finish(sink, session.producer) {
                FinishPoll::Ready(tail) => PhaseStep::Continue(VideoPhase::PresentationTail(tail)),
                FinishPoll::Err(finish, VideoError::Sink(SinkError::Fallback(e))) => {
                    if session.finished_before_fallback() {
                        return session.finish_after_fallback(shared, retired);
                    }
                    match session.arm_eof_fallback(sink, shared, stream) {
                        Some(true) => PhaseStep::Continue(VideoPhase::SinkFinish(finish)),
                        Some(false) => {
                            set_error(shared, format!("video sink poll_finish failed: {e}"));
                            PhaseStep::Return
                        }
                        None => PhaseStep::Return,
                    }
                }
                FinishPoll::Err(_, e) => {
                    set_error(shared, format!("video sink poll_finish failed: {e}"));
                    PhaseStep::Return
                }
                FinishPoll::Pending(finish) => {
                    if !session.first_picture_reported && session.readiness_expired() {
                        if session.rescue_silent_platform_decoder(sink, shared, stream) {
                            if shared.state.lock().video.is_none()
                                || shared.failed.load(Ordering::SeqCst)
                            {
                                return PhaseStep::Return;
                            }
                            let recovery_pos = session
                                .presenting
                                .or_master(shared.master.now().unwrap_or(Duration::ZERO));
                            let _ = shared.request_recovery_seek(
                                recovery_pos,
                                session.effective_deadline(),
                                session.seek_generation,
                            );
                            return PhaseStep::Continue(VideoPhase::SinkFinish(finish));
                        }
                        set_error(shared, "platform video decoder stalled while draining".into());
                        return PhaseStep::Return;
                    }
                    shared.video_wait_retry(session.seek_generation, retired);
                    PhaseStep::Continue(VideoPhase::SinkFinish(finish))
                }
            }
        }

        VideoPhase::PresentationTail(tail) => {
            // Pending finish must consume readiness so playback may start.
            if session.presenting_for == Some(session.seek_generation)
                && matches!(session.presenting, PresentFrom::At(at) if session.last_end > at)
                && !session.first_picture_reported
            {
                session.observe_readiness(shared);
                if !session.first_picture_reported {
                    if session.readiness_expired() {
                        if session.rescue_silent_platform_decoder(sink, shared, stream) {
                            if shared.state.lock().video.is_none()
                                || shared.failed.load(Ordering::SeqCst)
                            {
                                return PhaseStep::Return;
                            }
                            let recovery_pos = session
                                .presenting
                                .or_master(shared.master.now().unwrap_or(Duration::ZERO));
                            let _ = shared.request_recovery_seek(
                                recovery_pos,
                                session.effective_deadline(),
                                session.seek_generation,
                            );
                            return PhaseStep::Continue(VideoPhase::PresentationTail(tail));
                        }
                        set_error(
                            shared,
                            "platform video decoder produced no presentable picture before the seek deadline"
                                .into(),
                        );
                        return PhaseStep::Return;
                    }
                    shared.video_wait_retry(session.seek_generation, retired);
                    return PhaseStep::Continue(VideoPhase::PresentationTail(tail));
                }
            }

            if !session.first_picture_reported {
                // Empty-video EOF: retire without error when nothing was presentable.
                return PhaseStep::Break;
            }

            if realtime {
                if let Err(e) = session.sync_playing(sink, shared) {
                    match VideoSession::map_control_error(shared, "sync_video_sink failed", e) {
                        PresentOutcome::Aborted => return PhaseStep::Return,
                        PresentOutcome::NeedsPump => {
                            return PhaseStep::Continue(VideoPhase::PresentationTail(tail));
                        }
                        PresentOutcome::Admitted => {}
                    }
                }
                match shared.preroll_video(
                    session.last_end,
                    session.sink_running,
                    Some(Duration::ZERO),
                    session.seek_generation,
                    retired,
                ) {
                    Preroll::Resync => return PhaseStep::Continue(VideoPhase::PresentationTail(tail)),
                    Preroll::Go | Preroll::Abort => return PhaseStep::Break,
                }
            }
            PhaseStep::Break
        }
    }
}

/// Timestamps for decoded pictures that carry none. FFmpeg leaves many
/// pictures untimed (raw and MPEG-PS H.264 time only some access units);
/// its consumers continue the timeline from the previous picture's time
/// plus its duration (fftools `ffmpeg_dec.c` video_frame_process). A
/// timed picture always keeps its own time.
#[derive(Default)]
struct FrameClock {
    /// Where the next untimed picture goes: the last picture plus `duration`.
    next: Option<i64>,
    /// The latest positive packet duration, in stream ticks.
    duration: Option<i64>,
}

impl FrameClock {
    fn note_duration(&mut self, duration: Option<i64>) {
        if let Some(d) = duration.filter(|&d| d > 0) {
            self.duration = Some(d);
        }
    }

    /// The picture's time in stream ticks: its own, else the continued
    /// timeline, else (first picture) the packet's, else zero.
    fn time(&mut self, frame_pts: Option<i64>, packet_pts: Option<i64>) -> i64 {
        let ticks = frame_pts.or(self.next).or(packet_pts).unwrap_or(0).max(0);
        self.next = self.duration.map(|d| ticks.saturating_add(d));
        ticks
    }
}

/// Drop pictures before this seek's presentation floor (target or later
/// recovery point): returns the seek such a picture belongs to. The first
/// picture at or after the floor closes the window.
fn preroll_seek(
    shared: &SharedState,
    pts_secs: f64,
    seen_seek: u64,
    shown_seek: &mut u64,
) -> Option<Seek> {
    let seek = (*shared.active_seek.lock())?;
    if seek.generation == seen_seek && seen_seek > *shown_seek && pts_secs < seek.show_from {
        return Some(seek);
    }
    *shown_seek = seen_seek;
    None
}

/// Whether `packet` holds a picture `preroll_seek` would drop once
/// decoded and that no picture shown predicts from (`SeekSkips`, else
/// `entry::NonReference`): such a picture is not decoded at all, so the
/// pictures a seek decodes before its target cost less.
fn skips_before_target(
    shared: &SharedState,
    stream: &StreamInfo,
    packet: &Packet,
    shown_seek: u64,
    non_reference: &mut entry::NonReference,
) -> bool {
    let Some(pts) = packet.pts else { return false };
    let Some(seek) = *shared.active_seek.lock() else { return false };
    seek.generation > shown_seek
        && stream.time_base.seconds_of(pts) < seek.show_from
        && (shared.seek_skips.lock().skips(seek.generation, pts) || non_reference.check(&stream.params, &packet.data))
}

/// Where the video of seek generation `generation` shows from: the latest
/// seek's `show_from` when that is the generation, else the start.
fn show_from(shared: &SharedState, generation: u64) -> Option<Duration> {
    let seek = (*shared.active_seek.lock())?;
    (seek.generation == generation)
        .then(|| nonneg_secs_to_duration(seek.show_from))
        .flatten()
}

/// Snaps a measured PTS-delta framerate onto an exact broadcast/cinema cadence when within 0.25%.
fn snap_standard_fps(raw: f64) -> f64 {
    const STANDARD: &[f64] = &[
        24_000.0 / 1_001.0,
        24.0,
        25.0,
        30_000.0 / 1_001.0,
        30.0,
        50.0,
        60_000.0 / 1_001.0,
        60.0,
    ];
    let mut nearest = raw;
    let mut nearest_error = f64::INFINITY;
    for &cand in STANDARD {
        let error = ((raw - cand) / cand).abs();
        if error <= 0.0025 && error < nearest_error {
            nearest = cand;
            nearest_error = error;
        }
    }
    nearest
}

/// Parses SMPTE 421M `SEQHDR` (`00 00 01 0F`) display-extension framerate (`frameratenr`/`dr` or
/// `framerateexp`) from VC-1 extradata (supporting raw start codes and Matroska `V_MS/VFW/FOURCC`).
fn vc1_extradata_fps(params: &CodecParameters) -> Option<f64> {
    if params.codec_id.as_str() != "vc1" || params.extradata.len() < 8 {
        return None;
    }
    let ext = &params.extradata;
    let seq_start = (0..ext.len().saturating_sub(4))
        .find(|&i| ext[i] == 0 && ext[i + 1] == 0 && ext[i + 2] == 1 && ext[i + 3] == 0x0F)?;
    let body = &ext[seq_start + 4..];
    let body_end = (0..body.len().saturating_sub(3))
        .find(|&i| body[i] == 0 && body[i + 1] == 0 && body[i + 2] == 1)
        .unwrap_or(body.len());
    let raw = &body[..body_end];
    let mut rbsp = [0u8; 64];
    let mut n = 0usize;
    let mut i = 0usize;
    while i < raw.len() && n < rbsp.len() {
        if raw[i] == 3
            && i >= 2
            && raw[i - 1] == 0
            && raw[i - 2] == 0
            && i + 1 < raw.len()
            && raw[i + 1] < 4
        {
            rbsp[n] = raw[i + 1];
            n += 1;
            i += 2;
        } else {
            rbsp[n] = raw[i];
            n += 1;
            i += 1;
        }
    }
    struct Bits<'a> {
        buf: &'a [u8],
        pos: usize,
    }
    impl Bits<'_> {
        fn read(&mut self, count: usize) -> Option<u32> {
            if self.pos + count > self.buf.len() * 8 {
                return None;
            }
            let mut v = 0u32;
            for _ in 0..count {
                let b = (self.buf[self.pos >> 3] >> (7 - (self.pos & 7))) & 1;
                v = (v << 1) | u32::from(b);
                self.pos += 1;
            }
            Some(v)
        }
    }
    let mut gb = Bits { buf: &rbsp[..n], pos: 0 };
    let profile = gb.read(2)?;
    if profile != 3 {
        return None;
    }
    // level(3), chroma(2), frmrtq(3), bitrtq(5), postproc(1), max_w(12), max_h(12),
    // broadcast(1), interlace(1), tfcntr(1), finterp(1), reserved(1), psf(1) = 44 bits.
    gb.read(24)?;
    gb.read(20)?;
    if gb.read(1)? == 0 {
        return None;
    }
    // disp_horiz_size(14) + disp_vert_size(14)
    gb.read(28)?;
    if gb.read(1)? != 0 {
        let ar = gb.read(4)?;
        if ar == 15 {
            gb.read(16)?;
        }
    }
    if gb.read(1)? == 0 {
        return None;
    }
    if gb.read(1)? != 0 {
        let exp = gb.read(16)?;
        Some(f64::from(exp + 1) / 32.0)
    } else {
        let nr = match gb.read(8)? {
            1 => 24_000.0,
            2 => 25_000.0,
            3 => 30_000.0,
            4 => 50_000.0,
            5 => 60_000.0,
            6 => 48_000.0,
            7 => 72_000.0,
            _ => return None,
        };
        let dr = match gb.read(4)? {
            1 => 1_000.0,
            2 => 1_001.0,
            _ => return None,
        };
        Some(nr / dr)
    }
}

#[cfg(test)]
mod vc1_fps_tests {
    use super::*;

    #[test]
    fn measured_fps_uses_the_nearest_standard_cadence() {
        for (measured, expected) in [
            (24.0, 24.0),
            (30.0, 30.0),
            (60.0, 60.0),
            (24_000.0 / 1_001.0, 24_000.0 / 1_001.0),
            (30_000.0 / 1_001.0, 30_000.0 / 1_001.0),
            (60_000.0 / 1_001.0, 60_000.0 / 1_001.0),
            (23.98, 24_000.0 / 1_001.0),
            (29.98, 30_000.0 / 1_001.0),
            (59.95, 60_000.0 / 1_001.0),
            (24.01, 24.0),
            (30.01, 30.0),
            (60.01, 60.0),
            (27.0, 27.0),
            (72.0, 72.0),
        ] {
            assert_eq!(snap_standard_fps(measured), expected, "measured {measured}");
        }
    }

    #[test]
    fn parses_23_976_fps_from_vc1_vfw_extradata() {
        let mut bits = Vec::<u8>::new();
        let mut push = |val: u32, n: usize| {
            for i in (0..n).rev() {
                bits.push(((val >> i) & 1) as u8);
            }
        };
        push(3, 2); // PROFILE_ADVANCED
        push(3, 3); // level
        push(1, 2); // chromaformat 4:2:0
        push(0, 8); // frmrtq + bitrtq
        push(0, 1); // postproc
        push(959, 12); // max_w = 1920
        push(539, 12); // max_h = 1080
        push(1, 1); // broadcast
        push(0, 1); // interlace
        push(0, 1); // tfcntr
        push(0, 1); // finterp
        push(1, 1); // reserved
        push(0, 1); // psf
        push(1, 1); // display_ext
        push(1919, 14); // disp_w
        push(1079, 14); // disp_h
        push(1, 1); // aspect_ratio_flag
        push(1, 4); // 1:1 square
        push(1, 1); // framerate_flag
        push(0, 1); // framerateind = nr/dr
        push(1, 8); // nr = 24000
        push(2, 4); // dr = 1001
        while !bits.len().is_multiple_of(8) {
            bits.push(0);
        }
        // Prepend 41-byte Matroska V_MS/VFW/FOURCC BITMAPINFOHEADER + 00 00 01 0F start code
        let mut ext = vec![0u8; 41];
        ext.extend_from_slice(&[0x00, 0x00, 0x01, 0x0F]);
        for chunk in bits.chunks_exact(8) {
            let b = chunk.iter().fold(0u8, |acc, &bit| (acc << 1) | bit);
            ext.push(b);
        }
        let mut params = CodecParameters::video(oxideav_core::CodecId::new("vc1"));
        params.extradata = ext;
        let fps = vc1_extradata_fps(&params).expect("vc1 fps");
        assert!((fps - 24_000.0 / 1_001.0).abs() < 1e-6, "got {fps}");
    }
}

/// Maximum queued FEL EL frames or RPUs kept across HEVC B-frame reordering.
const MAX_FEL_PENDING: usize = 32;

/// Dual-HEVC software composer for Dolby Vision Profile 7 FEL (`BL` + `NAL_UNSPEC63` `EL` + RPU).
struct FelSoftwareComposer {
    el_decoder: Box<dyn Decoder>,
    framing: crate::headers::codec::Framing,
    pending_el: VecDeque<VideoFrame>,
    pending_rpu: VecDeque<(Option<i64>, crate::headers::dovi_rpu::ParsedRpu)>,
    el_dims: Option<(u32, u32)>,
}

impl FelSoftwareComposer {
    fn feed_stdl_packet(&mut self, packet: &Packet) -> Packet {
        use crate::headers::dovi_rpu::{
            DoviElType, rewrite_p7_packet_to_p81, split_stdl_fel_access_unit,
        };
        let (_bl_annexb, el_opt, rpu_opt) = split_stdl_fel_access_unit(&packet.data, self.framing);
        if let Some(rpu) = rpu_opt
            && rpu.el_type == Some(DoviElType::Fel)
        {
            while self.pending_rpu.len() >= MAX_FEL_PENDING {
                self.pending_rpu.pop_front();
            }
            self.pending_rpu.push_back((packet.pts, rpu));
            if let Some(el_au) = el_opt {
                let mut el_pkt = Packet::new(packet.stream_index, packet.time_base, el_au);
                el_pkt.pts = packet.pts;
                el_pkt.dts = packet.dts;
                el_pkt.duration = packet.duration;
                el_pkt.flags = packet.flags;
                if matches!(
                    std::panic::catch_unwind(AssertUnwindSafe(|| self.el_decoder.send_packet(&el_pkt))),
                    Ok(Ok(()))
                ) {
                    self.drain_el();
                }
            }
        }
        let clean_bl = rewrite_p7_packet_to_p81(&packet.data, self.framing)
            .unwrap_or_else(|| packet.data.clone());
        let mut bl_pkt = Packet::new(packet.stream_index, packet.time_base, clean_bl);
        bl_pkt.pts = packet.pts;
        bl_pkt.dts = packet.dts;
        bl_pkt.duration = packet.duration;
        bl_pkt.flags = packet.flags;
        bl_pkt
    }

    fn drain_el(&mut self) {
        loop {
            match std::panic::catch_unwind(AssertUnwindSafe(|| self.el_decoder.receive_frame())) {
                Ok(Ok(Frame::Video(evf))) => {
                    if let Some((w, h)) = self.el_decoder.output_video_dimensions() {
                        self.el_dims = Some((w, h));
                    }
                    while self.pending_el.len() >= MAX_FEL_PENDING {
                        self.pending_el.pop_front();
                    }
                    self.pending_el.push_back(evf);
                }
                Ok(Ok(Frame::StreamParams(_))) => continue,
                _ => break,
            }
        }
    }

    fn flush_el(&mut self) {
        if let Err(payload) =
            std::panic::catch_unwind(AssertUnwindSafe(|| self.el_decoder.flush()))
        {
            eprintln!("FEL EL decoder panicked on flush: {}", panic_message(payload));
        }
        self.drain_el();
    }

    fn compose_if_ready(&mut self, bl_vf: &VideoFrame, bl_w: u32, bl_h: u32) -> Option<VideoFrame> {
        if bl_w == 0 || bl_h == 0 {
            return None;
        }
        let rpu = match bl_vf.pts {
            Some(bpts) => {
                let rpu_pos = self.pending_rpu.iter().position(|(p, _)| *p == Some(bpts));
                rpu_pos.and_then(|pos| self.pending_rpu.remove(pos)).map(|(_, rpu)| rpu)
            }
            None => self.pending_rpu.pop_front().map(|(_, rpu)| rpu),
        };
        let el_vf = match bl_vf.pts {
            Some(bpts) => {
                // Evict decoded EL frames strictly behind the current presentation PTS.
                while self
                    .pending_el
                    .front()
                    .and_then(|e| e.pts)
                    .is_some_and(|epts| epts < bpts)
                {
                    self.pending_el.pop_front();
                }
                let el_pos = self.pending_el.iter().position(|e| e.pts == Some(bpts))?;
                self.pending_el.remove(el_pos)?
            }
            None => self.pending_el.pop_front()?,
        };
        let rpu = rpu?;
        let (ew, eh) = self.el_dims.unwrap_or(((bl_w / 2).max(1), (bl_h / 2).max(1)));
        crate::headers::dovi_rpu::reconstruct_fel_frame(bl_vf, &el_vf, &rpu, bl_w, bl_h, ew, eh)
    }
}

fn is_dovi_profile7_hevc(params: &CodecParameters) -> bool {
    if !matches!(params.codec_id.as_str(), "hevc" | "h265") {
        return false;
    }
    crate::headers::codec::container_dovi_record(params)
        .or_else(|| crate::headers::codec::find_dovi_box(&params.extradata).map(|b| b.to_vec()))
        .is_some_and(|rec| rec.len() >= 4 && ((rec[2] >> 1) & 0x7F) == 7)
}

fn open_fel_software_pair(
    ctx: &RuntimeContext,
    params: &CodecParameters,
) -> std::result::Result<(Box<dyn Decoder>, FelSoftwareComposer), oxideav_core::Error> {
    let bl_dec = make_decoder(ctx, params)?;
    let el_params = CodecParameters::video(oxideav_core::CodecId::new("hevc"));
    let el_dec = make_decoder(ctx, &el_params)?;
    let framing = crate::headers::codec::video_framing(params);
    Ok((
        bl_dec,
        FelSoftwareComposer {
            el_decoder: el_dec,
            framing,
            pending_el: VecDeque::new(),
            pending_rpu: VecDeque::new(),
            el_dims: None,
        },
    ))
}

fn describe_video_signal(
    params: &CodecParameters,
    fel_active: bool,
) -> (String, Option<u8>, Option<String>) {
    use oxideav_core::{PixelFormat, TransferCharacteristics};
    let dovi = crate::headers::codec::container_dovi_record(params)
        .or_else(|| crate::headers::codec::find_dovi_box(&params.extradata).map(|b| b.to_vec()))
        .filter(|rec| rec.len() >= 4)
        .map(|rec| ((rec[2] >> 1) & 0x7F, (rec[3] >> 4) & 0x0F));
    let dr = if fel_active {
        "Dolby Vision P7 FEL (12-bit)".to_string()
    } else if let Some((profile, compat_id)) = dovi {
        match profile {
            7 => "Dolby Vision P7 -> P8.1".to_string(),
            8 if compat_id == 4 => "Dolby Vision P8.4 (HLG)".to_string(),
            8 => "Dolby Vision P8.1".to_string(),
            5 => "Dolby Vision P5".to_string(),
            p => format!("Dolby Vision P{p}"),
        }
    } else if matches!(params.color_signal.transfer, TransferCharacteristics::SMPTE_ST2084)
        || crate::headers::codec::container_mdcv(params).is_some()
    {
        "HDR10".to_string()
    } else if matches!(params.color_signal.transfer, TransferCharacteristics::ARIB_STD_B67) {
        "HLG".to_string()
    } else {
        "SDR".to_string()
    };
    let (mut bd, chr) = match params.pixel_format {
        Some(PixelFormat::Yuv420P | PixelFormat::YuvJ420P | PixelFormat::Nv12) => (Some(8), Some("4:2:0".into())),
        Some(PixelFormat::Yuv422P | PixelFormat::YuvJ422P | PixelFormat::Yuyv422 | PixelFormat::Uyvy422) => (Some(8), Some("4:2:2".into())),
        Some(PixelFormat::Yuv444P | PixelFormat::YuvJ444P | PixelFormat::Gbrp8) => (Some(8), Some("4:4:4".into())),
        Some(PixelFormat::Yuv420P10Le) => (Some(10), Some("4:2:0".into())),
        Some(PixelFormat::Yuv422P10Le) => (Some(10), Some("4:2:2".into())),
        Some(PixelFormat::Yuv444P10Le) => (Some(10), Some("4:4:4".into())),
        Some(PixelFormat::Yuv420P12Le) => (Some(12), Some("4:2:0".into())),
        Some(PixelFormat::Yuv422P12Le) => (Some(12), Some("4:2:2".into())),
        Some(PixelFormat::Yuv444P12Le) => (Some(12), Some("4:4:4".into())),
        Some(PixelFormat::Yuv420P16Le) => (Some(if fel_active { 12 } else { 16 }), Some("4:2:0".into())),
        Some(PixelFormat::Yuv422P16Le) => (Some(16), Some("4:2:2".into())),
        Some(PixelFormat::Yuv444P16Le) => (Some(16), Some("4:4:4".into())),
        _ => (None, None),
    };
    if fel_active {
        bd = Some(12);
    } else if bd.is_none() && dovi.is_some() {
        bd = Some(10);
    }
    (dr, bd, chr)
}

fn describe_pcm_output(
    fmt: PcmFormat,
    rate: u32,
    layout: ChannelLayout,
    mode: AudioOutputMode,
    output_channels: Option<u16>,
) -> String {
    let folded = layout.channel_count() > 2
        && (mode == AudioOutputMode::Stereo || output_channels.is_some_and(|n| n < layout.channel_count()));
    let fmt_str = match fmt {
        PcmFormat::U8 => "8-bit PCM",
        PcmFormat::S16 => "16-bit PCM",
        PcmFormat::S24 => "24-bit PCM",
        PcmFormat::S32 => "32-bit PCM",
        PcmFormat::F32 => "32-bit float",
        PcmFormat::F64 => "64-bit float",
    };
    let source = match layout {
        ChannelLayout::Mono => "1.0".into(),
        ChannelLayout::Stereo => "2.0".into(),
        ChannelLayout::Surround51 => "5.1".into(),
        ChannelLayout::Surround71 => "7.1".into(),
        other => format!("{}ch", other.channel_count()),
    };
    let ch_str = if folded { format!("{source} → 2.0 downmix") } else { source };
    let khz = f64::from(rate) / 1000.0;
    let prefix = match mode {
        _ if folded => "PCM",
        AudioOutputMode::BitPerfectPcm => "Bit-Perfect",
        _ => "Lossless",
    };
    format!("{prefix} · {fmt_str} {khz:.1} kHz · {ch_str}")
}

#[cfg(test)]
mod smoothness_tests {
    use super::*;
    use crate::backend::{AudioOutputMode, AudioSink, Clock, PcmFormat, PcmSlice, SinkError};
    use crate::clock::FreeRunningClock;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn lanes_full_allows_audio_past_time_cap_when_video_starved() {
        // Video starved (0 bytes queued) while audio holds a 10 s Opus cluster
        // well below AUDIO_MAX_BYTES: demuxer must NOT park.
        assert!(!lanes_full_queues(
            false,
            true,
            (0.0, 0),
            true,
            (10.0, 160_000),
            (0.0, 0),
        ));
        // Subtitle lane past QUEUE_MAX_SECS also does not park while video or audio starves.
        assert!(!lanes_full_queues(
            false,
            true,
            (0.0, 0),
            true,
            (10.0, 160_000),
            (12.0, 4_096),
        ));
        // Hard memory cap AUDIO_MAX_BYTES still applies even when video is starved.
        assert!(lanes_full_queues(
            false,
            true,
            (0.0, 0),
            true,
            (10.0, AUDIO_MAX_BYTES),
            (0.0, 0),
        ));
        // When video is NOT starved, audio is paced at QUEUE_MAX_SECS.
        assert!(lanes_full_queues(
            false,
            true,
            (1.0, 50_000),
            true,
            (QUEUE_MAX_SECS, 160_000),
            (0.0, 0),
        ));
        // Audio-only playback (no video thread) still paces audio at QUEUE_MAX_SECS.
        assert!(lanes_full_queues(
            false,
            false,
            (0.0, 0),
            true,
            (QUEUE_MAX_SECS, 160_000),
            (0.0, 0),
        ));
    }

    struct ReopenOnceSink {
        clock: Arc<FreeRunningClock>,
        fail_remaining: usize,
        reopen_fails: bool,
        opens: usize,
        plays: usize,
        received_frames: AtomicUsize,
    }

    impl AudioSink for ReopenOnceSink {
        fn open(&mut self, _: u32, _: ChannelLayout) -> Result<(), SinkError> {
            self.opens += 1;
            if self.reopen_fails { Err(SinkError::Fatal("reopen failed".into())) } else { Ok(()) }
        }
        fn open_pcm(
            &mut self,
            _: u32,
            _: ChannelLayout,
            _: PcmFormat,
            _: AudioOutputMode,
        ) -> Result<(), SinkError> {
            self.opens += 1;
            if self.reopen_fails { Err(SinkError::Fatal("reopen failed".into())) } else { Ok(()) }
        }
        fn write(&mut self, pcm: &[f32], _: Duration) -> Result<usize, SinkError> {
            self.received_frames.fetch_add(pcm.len() / 2, Ordering::SeqCst);
            Ok(pcm.len() / 2)
        }
        fn write_pcm(&mut self, pcm: PcmSlice<'_>, _: Duration) -> Result<usize, SinkError> {
            if self.fail_remaining > 0 {
                self.fail_remaining -= 1;
                return Err(SinkError::Fatal("AAudio write: Disconnected".into()));
            }
            let frames = pcm.frames();
            self.received_frames.fetch_add(frames, Ordering::SeqCst);
            Ok(frames)
        }
        fn play(&mut self) {
            self.plays += 1;
            self.clock.play();
        }
        fn pause(&mut self) {
            self.clock.pause();
        }
        fn flush(&mut self) {}
        fn clock(&self) -> Arc<dyn Clock> {
            Arc::clone(&self.clock) as Arc<dyn Clock>
        }
    }

    #[cfg(test)]
    pub(super) fn test_shared() -> Arc<SharedState> {
        Arc::new(SharedState {
            state: Mutex::new(State {
                playing: true,
                buffering: true,
                ..State::default()
            }),
            stopped: Arc::new(AtomicBool::new(false)),
            failed: AtomicBool::new(false),
            audio_failure_deferred: AtomicBool::new(false),
            condvar: Condvar::new(),
            on_event: Arc::new(|_| {}),
            last_changed: Mutex::new(Instant::now() - Duration::from_secs(1)),
            source: Mutex::new(None),
            seek_gen: AtomicU64::new(0),
            seek_target: Mutex::new(None),
            active_seek: Mutex::new(None),
            seek_skips: Mutex::default(),
            software_video: AtomicBool::new(false),
            video_wake: AtomicBool::new(false),
            background_audio: AtomicBool::new(false),
            background_audio_epoch: AtomicU64::new(0),
            wanted_audio: Mutex::new(AudioChoice::Default),
            wanted_video: Mutex::new(None),
            wanted_subtitle: Mutex::new(None),
            select_gen: AtomicU64::new(1),
            beside_media: AtomicBool::new(false),
            backend: crate::Headless::new(),
            master: Arc::new(MasterClock::new()),
            audio_sink: Mutex::new(None),
            transport: Mutex::new(Transport::new()),
            transport_cv: Condvar::new(),
            running: AtomicBool::new(false),
            lanes: Mutex::new(Vec::new()),
            ctx: Arc::new(RuntimeContext::new()),
            soundfont: None,
            audio_mode: AudioOutputMode::Auto,
            frame_rate_mode: FrameRateMode::default(),
            prefer_fel_12bit: false,
            steep_dsd_filter: false,
        })
    }

    fn test_shared_running() -> Arc<SharedState> {
        let shared = test_shared();
        shared.running.store(true, Ordering::SeqCst);
        shared.master.set_running(true);
        shared
    }

    #[test]
    fn write_pcm_retries_slice_once_after_reopen_without_dropping_audio() {
        let shared = test_shared_running();
        let retired = AtomicBool::new(false);
        let rate = 48_000u32;
        let frames = 960usize; // 20 ms stereo S16
        let data = vec![0u8; frames * 2 * 2];
        let slice = PcmSlice {
            format: PcmFormat::S16,
            channels: 2,
            data: &data,
        };
        let mut sink = ReopenOnceSink {
            clock: Arc::new(FreeRunningClock::new()),
            fail_remaining: 1,
            reopen_fails: false,
            opens: 0,
            plays: 0,
            received_frames: AtomicUsize::new(0),
        };
        let mut written = Written::default();
        assert!(matches!(write_pcm(
            &mut sink,
            &shared,
            slice,
            ChannelLayout::Stereo,
            rate,
            Duration::ZERO,
            0,
            false,
            &mut written,
            &retired,
        ), PcmOutcome::Written), "single-disconnect reopen must write the remaining slice");
        assert_eq!(sink.opens, 1, "should reopen once after disconnect");
        assert_eq!(
            sink.received_frames.load(Ordering::SeqCst),
            frames,
            "remaining PCM chunk must be written after reopen with zero gap"
        );

        // If the retry also fails, write_pcm must stop retrying (bounded to once) and not hang.
        let mut always_fail = ReopenOnceSink {
            clock: Arc::new(FreeRunningClock::new()),
            fail_remaining: 10,
            reopen_fails: false,
            opens: 0,
            plays: 0,
            received_frames: AtomicUsize::new(0),
        };
        let mut written2 = Written::default();
        assert!(matches!(write_pcm(
            &mut always_fail,
            &shared,
            slice,
            ChannelLayout::Stereo,
            rate,
            Duration::ZERO,
            0,
            false,
            &mut written2,
            &retired,
        ), PcmOutcome::SinkFailed), "a reopen that keeps failing is a terminal device loss");
        assert_eq!(always_fail.opens, 2, "must bound retry to once per chunk");
        assert_eq!(always_fail.received_frames.load(Ordering::SeqCst), 0);
    }

    /// An audio sink whose `open_pcm` fails `open_fail_remaining` times before
    /// succeeding, and whose `write_pcm` fails `write_fail_remaining` times.
    struct RealtimeRecoverSink {
        clock: Arc<FreeRunningClock>,
        write_fail_remaining: usize,
        open_fail_remaining: usize,
        opens: usize,
        received_frames: AtomicUsize,
    }

    impl AudioSink for RealtimeRecoverSink {
        fn open(&mut self, _: u32, _: ChannelLayout) -> Result<(), SinkError> {
            Ok(())
        }
        fn open_pcm(
            &mut self,
            _: u32,
            _: ChannelLayout,
            _: PcmFormat,
            _: AudioOutputMode,
        ) -> Result<(), SinkError> {
            self.opens += 1;
            if self.open_fail_remaining > 0 {
                self.open_fail_remaining -= 1;
                Err(SinkError::Fatal("open failed".into()))
            } else {
                Ok(())
            }
        }
        fn write(&mut self, pcm: &[f32], _: Duration) -> Result<usize, SinkError> {
            let frames = pcm.len() / 2;
            self.received_frames.fetch_add(frames, Ordering::SeqCst);
            Ok(frames)
        }
        fn write_pcm(&mut self, pcm: PcmSlice<'_>, _: Duration) -> Result<usize, SinkError> {
            if self.write_fail_remaining > 0 {
                self.write_fail_remaining -= 1;
                return Err(SinkError::Fatal("AAudio write: Disconnected".into()));
            }
            let frames = pcm.frames();
            self.received_frames.fetch_add(frames, Ordering::SeqCst);
            Ok(frames)
        }
        fn play(&mut self) {
            self.clock.play();
        }
        fn pause(&mut self) {
            self.clock.pause();
        }
        fn flush(&mut self) {}
        fn clock(&self) -> Arc<dyn Clock> {
            Arc::clone(&self.clock) as Arc<dyn Clock>
        }
    }

    #[test]
    fn write_pcm_reopen_retries_once_then_writes_while_clock_is_held() {
        // Realtime reopen while the clock is held (buffering): the first open
        // fails and the bounded `wait_reopen` retry succeeds, so the same PCM
        // chunk is written with no gap. Replacing the bounded wait with the
        // unbounded `wait_output` would hang here (the held clock never runs).
        let shared = test_shared();
        let retired = AtomicBool::new(false);
        let rate = 48_000u32;
        let frames = 960usize; // 20 ms stereo S16
        let data = vec![0u8; frames * 2 * 2];
        let slice = PcmSlice {
            format: PcmFormat::S16,
            channels: 2,
            data: &data,
        };
        let mut sink = RealtimeRecoverSink {
            clock: Arc::new(FreeRunningClock::new()),
            write_fail_remaining: 1,
            open_fail_remaining: 1,
            opens: 0,
            received_frames: AtomicUsize::new(0),
        };
        let mut written = Written::default();
        assert!(matches!(write_pcm(
            &mut sink,
            &shared,
            slice,
            ChannelLayout::Stereo,
            rate,
            Duration::ZERO,
            0,
            true,
            &mut written,
            &retired,
        ), PcmOutcome::Written), "the reopen retry must write the remaining PCM while the clock is held");
        assert_eq!(sink.opens, 2, "must retry the open exactly once");
        assert_eq!(
            sink.received_frames.load(Ordering::SeqCst),
            frames,
            "the same PCM chunk must be written after the reopen"
        );
    }

    #[test]
    fn write_pcm_persistent_reopen_failure_is_terminal_while_clock_is_held() {
        // A reopen that keeps failing must stop after one bounded retry and
        // report a terminal sink failure, even while the clock is held.
        let shared = test_shared();
        let retired = AtomicBool::new(false);
        let rate = 48_000u32;
        let frames = 960usize; // 20 ms stereo S16
        let data = vec![0u8; frames * 2 * 2];
        let slice = PcmSlice {
            format: PcmFormat::S16,
            channels: 2,
            data: &data,
        };
        let mut sink = RealtimeRecoverSink {
            clock: Arc::new(FreeRunningClock::new()),
            write_fail_remaining: 1,
            open_fail_remaining: usize::MAX,
            opens: 0,
            received_frames: AtomicUsize::new(0),
        };
        let mut written = Written::default();
        assert!(matches!(write_pcm(
            &mut sink,
            &shared,
            slice,
            ChannelLayout::Stereo,
            rate,
            Duration::ZERO,
            0,
            true,
            &mut written,
            &retired,
        ), PcmOutcome::SinkFailed), "a reopen that keeps failing must be terminal");
        assert_eq!(sink.opens, 2, "must bound the reopen retry to once");
        assert_eq!(
            sink.received_frames.load(Ordering::SeqCst),
            0,
            "nothing must be written when the reopen never succeeds"
        );
    }

    #[test]
    fn audio_sink_failure_is_terminal_without_a_video_lane() {
        // Audio-only playback: no video lane to keep playing, so a permanent
        // sink failure must set `failed` so the demux loop stops and `wait`
        // returns an error instead of pulling a live source forever.
        let shared = test_shared();
        shared.state.lock().audio = Some(1);
        audio_sink_failed(&shared);
        assert!(
            shared.failed.load(Ordering::SeqCst),
            "audio-only sink failure must set failed"
        );
        {
            let st = shared.state.lock();
            assert!(st.error.is_some(), "audio-only sink failure must report an error");
            assert!(!st.playing, "audio-only sink failure must stop the clock");
        }

        // Video present: retire only the audio lane and keep playing video.
        let shared = test_shared();
        shared.state.lock().audio = Some(1);
        shared.state.lock().video = Some(0);
        audio_sink_failed(&shared);
        assert!(
            !shared.failed.load(Ordering::SeqCst),
            "a present video lane must survive an audio sink failure"
        );
        {
            let st = shared.state.lock();
            assert!(st.error.is_some(), "sink failure must still warn via error");
            assert_eq!(st.audio, None, "audio lane must retire");
            assert_eq!(st.video, Some(0), "video lane must stay active");
        }
    }

    #[test]
    fn set_error_publishes_terminal_error_over_nonfatal_warning() {
        // A nonfatal lane retirement left a warning in `error` without setting
        // `failed`. A parked `wait` must wake with the terminal error, not the
        // earlier warning and not a cleared error: `failed` publishes only
        // after the terminal `State` is stored under one lock.
        let shared = test_shared();
        shared.state.lock().error = Some("unsupported audio track".to_string());

        let waiter = Arc::clone(&shared);
        let (enrolled_tx, enrolled_rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let mut st = waiter.state.lock();
            // Signal enrollment while holding the lock, so `set_error` below
            // cannot run until this waiter has parked (it needs the same lock).
            let _ = enrolled_tx.send(());
            while !st.ended
                && !waiter.failed.load(Ordering::SeqCst)
                && !waiter.stopped.load(Ordering::SeqCst)
            {
                waiter.condvar.wait(&mut st);
            }
            st.clone()
        });
        enrolled_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("waiter must enroll before the failure");

        set_error(&shared, "terminal failure".to_string());
        let state = handle.join().expect("waiter thread must not panic");
        assert_eq!(
            state.error.as_deref(),
            Some("terminal failure"),
            "wait must return the terminal error, not the prior nonfatal warning"
        );
        assert!(!state.playing, "the terminal failure must stop the clock");
        assert!(
            shared.failed.load(Ordering::SeqCst),
            "the terminal failure must publish failed"
        );

        // A second report must not overwrite the first terminal error.
        set_error(&shared, "second failure".to_string());
        {
            let st = shared.state.lock();
            assert_eq!(
                st.error.as_deref(),
                Some("terminal failure"),
                "the first terminal error must win"
            );
        }
    }

    #[test]
    fn retire_video_surfaces_a_deferred_audio_sink_failure_when_last() {
        // Device loss with a video lane still playing defers the terminal
        // failure; retiring that last video lane must surface it so the demux
        // loop stops and `wait` returns, instead of leaving no consumer and
        // pulling a live source forever.
        let shared = test_shared();
        shared.state.lock().audio = Some(1);
        shared.state.lock().video = Some(0);
        audio_sink_failed(&shared);
        assert!(
            !shared.failed.load(Ordering::SeqCst),
            "a present video lane must keep playback alive"
        );
        retire_video(&shared, "no video decoder found".to_string());
        assert!(
            shared.failed.load(Ordering::SeqCst),
            "retiring the last video lane must surface the deferred device loss"
        );
        {
            let st = shared.state.lock();
            assert_eq!(
                st.error.as_deref(),
                Some("audio output failed: device lost"),
                "the deferred device loss must be the terminal error"
            );
            assert!(!st.playing, "the terminal failure must stop the clock");
            assert_eq!(st.video, None, "video lane must retire");
            assert_eq!(st.audio, None, "audio lane must stay retired");
        }

        // Video-only retirement with no deferred failure stays clean: the
        // warning reports the missing decoder without ending playback.
        let shared = test_shared();
        shared.state.lock().video = Some(0);
        retire_video(&shared, "no video decoder found".to_string());
        assert!(
            !shared.failed.load(Ordering::SeqCst),
            "a clean video-only retirement must not fail playback"
        );
        {
            let st = shared.state.lock();
            assert_eq!(st.video, None, "video lane must retire");
            assert_eq!(
                st.error.as_deref(),
                Some("no video decoder found"),
                "the retirement warning must stay in error"
            );
        }

        // Audio present: retire only the video lane and keep playing audio.
        let shared = test_shared();
        shared.state.lock().video = Some(0);
        shared.state.lock().audio = Some(1);
        retire_video(&shared, "no video decoder found".to_string());
        assert!(
            !shared.failed.load(Ordering::SeqCst),
            "a present audio lane must survive video retirement"
        );
        {
            let st = shared.state.lock();
            assert_eq!(st.video, None, "video lane must retire");
            assert_eq!(st.audio, Some(1), "audio lane must stay active");
        }
    }

    #[test]
    fn subtitle_selection_preserves_a_deferred_audio_sink_failure() {
        // Device loss with video still playing defers the terminal failure.
        let shared = test_shared();
        shared.state.lock().audio = Some(1);
        shared.state.lock().video = Some(0);
        audio_sink_failed(&shared);
        assert!(
            !shared.failed.load(Ordering::SeqCst),
            "a present video lane must keep playback alive"
        );

        // A subtitle-only selection must not resurrect the dead audio track
        // nor discard the deferred device loss.
        apply_selection_state(&shared, false, Some(1), Some(2));
        {
            let st = shared.state.lock();
            assert_eq!(
                st.audio,
                None,
                "a subtitle-only selection must not restore the retired audio lane"
            );
            assert_eq!(st.subtitle, Some(2), "the subtitle selection must apply");
        }
        assert!(
            shared.audio_failure_deferred.load(Ordering::SeqCst),
            "a subtitle-only selection must not discard the deferred device loss"
        );

        // Retiring the surviving video lane surfaces the deferred failure.
        retire_video(&shared, "no video decoder found".to_string());
        assert!(
            shared.failed.load(Ordering::SeqCst),
            "the deferred device loss must be terminal after the video retires"
        );
        {
            let st = shared.state.lock();
            assert_eq!(
                st.error.as_deref(),
                Some("audio output failed: device lost"),
                "the deferred device loss must be the terminal error"
            );
            assert!(!st.playing, "the terminal failure must stop the clock");
        }
    }

    #[test]
    fn video_retirement_during_failed_audio_replacement_surfaces_deferred_loss() {
        // A device loss with a video lane still playing defers the terminal
        // failure. A replacement audio selection is then made but fails before
        // its output opens; whichever lane clears last must still surface the
        // deferred terminal error, in both orders.
        //
        // Order 1: the video lane retires while the replacement is still
        // starting (its index is named in `State.audio`), then the replacement
        // fails to open — clearing the last media lane must publish the loss.
        let shared = test_shared();
        shared.state.lock().audio = Some(1);
        shared.state.lock().video = Some(0);
        audio_sink_failed(&shared);
        assert!(
            !shared.failed.load(Ordering::SeqCst),
            "a present video lane must keep playback alive"
        );
        assert!(
            shared.audio_failure_deferred.load(Ordering::SeqCst),
            "the device loss must be deferred onto the video retirement"
        );

        // The demux thread names the replacement in `State.audio` before its
        // output has opened.
        apply_selection_state(&shared, true, Some(2), None);
        assert_eq!(
            shared.state.lock().audio,
            Some(2),
            "the replacement must be selected before it opens"
        );

        // The video lane retires while the replacement is still starting: the
        // pending replacement keeps the deferred loss pending.
        retire_video(&shared, "no video decoder found".to_string());
        assert!(
            !shared.failed.load(Ordering::SeqCst),
            "a pending replacement must keep the deferred loss pending"
        );

        // The replacement then fails (no audio decoder): clearing the last
        // media lane must surface the deferred device loss.
        audio_failed(&shared, "no audio decoder found: x".to_string());
        assert!(
            shared.failed.load(Ordering::SeqCst),
            "a failed replacement that removes the last lane must surface the deferred device loss"
        );
        {
            let st = shared.state.lock();
            assert_eq!(
                st.error.as_deref(),
                Some("audio output failed: device lost"),
                "the deferred device loss must be the terminal error"
            );
            assert!(!st.playing, "the terminal failure must stop the clock");
            assert_eq!(st.video, None, "video lane must retire");
            assert_eq!(st.audio, None, "the failed replacement must retire the audio lane");
        }

        // Order 2: the replacement fails first, then the video lane retires.
        // Both lanes are cleared and the deferred loss must still be terminal.
        let shared = test_shared();
        shared.state.lock().audio = Some(1);
        shared.state.lock().video = Some(0);
        audio_sink_failed(&shared);
        apply_selection_state(&shared, true, Some(2), None);
        audio_failed(&shared, "no audio decoder found: x".to_string());
        assert!(
            !shared.failed.load(Ordering::SeqCst),
            "a failed replacement with video still playing must not yet be terminal"
        );
        retire_video(&shared, "no video decoder found".to_string());
        assert!(
            shared.failed.load(Ordering::SeqCst),
            "retiring the last lane after a failed replacement must surface the deferred loss"
        );
        {
            let st = shared.state.lock();
            assert_eq!(
                st.error.as_deref(),
                Some("audio output failed: device lost"),
                "the deferred device loss must be the terminal error"
            );
            assert!(!st.playing, "the terminal failure must stop the clock");
        }
    }

    struct FlushRecoverySink {
        clock: Arc<FreeRunningClock>,
        recover_at: Mutex<Option<Duration>>,
        writes: AtomicUsize,
    }

    impl AudioSink for FlushRecoverySink {
        fn open(&mut self, _: u32, _: ChannelLayout) -> Result<(), SinkError> { Ok(()) }
        fn write(&mut self, pcm: &[f32], _: Duration) -> Result<usize, SinkError> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            Ok(pcm.len() / 2)
        }
        fn write_pcm(&mut self, pcm: PcmSlice<'_>, _: Duration) -> Result<usize, SinkError> {
            if self.recover_at.lock().is_some() {
                return Ok(0);
            }
            self.writes.fetch_add(1, Ordering::SeqCst);
            Ok(pcm.frames())
        }
        fn play(&mut self) { self.clock.play(); }
        fn pause(&mut self) { self.clock.pause(); }
        fn flush(&mut self) {}
        fn clock(&self) -> Arc<dyn Clock> {
            Arc::clone(&self.clock) as Arc<dyn Clock>
        }
        fn take_recovery_position(&mut self) -> Option<Duration> {
            self.recover_at.lock().take()
        }
    }

    #[test]
    fn write_pcm_triggers_audio_recovery_seek_when_sink_flushes() {
        let shared = test_shared_running();
        let retired = AtomicBool::new(false);
        let rate = 48_000u32;
        let frames = 960usize; // 20 ms stereo S16
        let data = vec![0u8; frames * 2 * 2];
        let slice = PcmSlice {
            format: PcmFormat::S16,
            channels: 2,
            data: &data,
        };
        let mut sink = FlushRecoverySink {
            clock: Arc::new(FreeRunningClock::new()),
            recover_at: Mutex::new(Some(Duration::from_secs(12))),
            writes: AtomicUsize::new(0),
        };
        let mut written = Written::default();
        let kept_going = write_pcm(
            &mut sink,
            &shared,
            slice,
            ChannelLayout::Stereo,
            rate,
            Duration::from_secs(20),
            0,
            true,
            &mut written,
            &retired,
        );
        assert!(matches!(kept_going, PcmOutcome::Stale), "write_pcm must abort stale post-flush PCM and let the outer loop seek");
        assert_eq!(sink.writes.load(Ordering::SeqCst), 0, "stale future PCM must not be enqueued");
        assert_eq!(shared.seek_gen.load(Ordering::SeqCst), 1, "recovery must bump seek_gen");
        let target = shared.seek_target.lock().expect("recovery must publish seek target");
        assert_eq!(target.target, Duration::from_secs(12));
        assert_eq!(shared.master.now(), Some(Duration::from_secs(12)));
    }

    #[test]
    fn wait_heard_triggers_audio_recovery_seek_during_eof_tail() {
        let shared = test_shared_running();
        let retired = AtomicBool::new(false);
        let mut sink = FlushRecoverySink {
            clock: Arc::new(FreeRunningClock::new()),
            recover_at: Mutex::new(Some(Duration::from_secs(5))),
            writes: AtomicUsize::new(0),
        };
        sink.clock.set_position(Duration::from_secs(5));
        sink.clock.play();
        shared.master.follow_audio(sink.clock(), 0);
        let mut applied = None;
        let finished = shared.wait_heard(Duration::from_secs(10), 0, &retired, |running| {
            if applied != Some(running) {
                if running { sink.play(); } else { sink.pause(); }
                applied = Some(running);
            }
            if let Some(at) = sink.take_recovery_position() {
                let _ = shared.request_audio_recovery_seek(at, 0);
            }
        });
        assert!(!finished, "wait_heard must exit early when audio recovery seek fires");
        assert_eq!(shared.seek_gen.load(Ordering::SeqCst), 1);
        assert_eq!(shared.seek_target.lock().unwrap().target, Duration::from_secs(5));
    }

    #[test]
    fn chapters_from_demuxer_converts_sorts_and_sanitizes() {
        use oxideav_core::{Chapter as CoreChapter, Timestamp};

        let tb_ms = TimeBase::new(1, 1_000);
        let tb_90k = TimeBase::new(1, 90_000);
        let raw = vec![
            CoreChapter {
                id: 2,
                start: Timestamp::new(90_000 * 3, tb_90k),
                // end == start signals no explicit end time (e.g. marker-only containers).
                end: Timestamp::new(90_000 * 3, tb_90k),
                title: Some("  Outro\0 ".into()),
                language: Some("en".into()),
            },
            CoreChapter {
                id: 1,
                start: Timestamp::new(-500, tb_ms),
                end: Timestamp::new(1_500, tb_ms),
                title: Some("Intro".into()),
                language: None,
            },
            CoreChapter {
                id: 3,
                start: Timestamp::new(1_500, tb_ms),
                end: Timestamp::new(1_000, tb_ms), // corrupt end < start -> None
                title: Some("  \0 ".into()),       // whitespace/NUL-only -> None
                language: None,
            },
            CoreChapter {
                id: 4,
                start: Timestamp::new(500, TimeBase::new(1, 0)), // invalid base -> skipped
                end: Timestamp::new(1_000, TimeBase::new(1, 0)),
                title: Some("Bad".into()),
                language: None,
            },
        ];

        let chapters = chapters_from_demuxer(&raw, Some(Duration::from_secs(5)));

        assert_eq!(
            chapters,
            vec![
                crate::cue::Chapter {
                    title: Some("Intro".into()),
                    performer: None,
                    start: Duration::ZERO,
                    end: Some(Duration::from_millis(1_500)),
                },
                crate::cue::Chapter {
                    title: None,
                    performer: None,
                    start: Duration::from_millis(1_500),
                    end: Some(Duration::from_secs(3)),
                },
                crate::cue::Chapter {
                    title: Some("Outro".into()),
                    performer: None,
                    start: Duration::from_secs(3),
                    end: Some(Duration::from_secs(5)),
                },
            ]
        );
        assert!(chapters_from_demuxer(&[], Some(Duration::from_secs(5))).is_empty());
    }

    #[test]
    fn chapters_from_demuxer_preserves_explicit_ends_across_gaps() {
        use oxideav_core::{Chapter as CoreChapter, Timestamp};

        let tb_ms = TimeBase::new(1, 1_000);
        let raw = vec![
            CoreChapter {
                id: 1,
                start: Timestamp::new(0, tb_ms),
                end: Timestamp::new(1_000, tb_ms),
                title: Some("Act I".into()),
                language: None,
            },
            CoreChapter {
                id: 2,
                start: Timestamp::new(2_000, tb_ms),
                // Missing end (end == start) -> should infer next chapter's start (4 s).
                end: Timestamp::new(2_000, tb_ms),
                title: Some("Act II".into()),
                language: None,
            },
            CoreChapter {
                id: 3,
                start: Timestamp::new(4_000, tb_ms),
                // Explicit final end before total duration -> must stay 4.5 s, not 6 s.
                end: Timestamp::new(4_500, tb_ms),
                title: Some("Epilogue".into()),
                language: None,
            },
        ];

        let chapters = chapters_from_demuxer(&raw, Some(Duration::from_secs(6)));

        assert_eq!(
            chapters,
            vec![
                crate::cue::Chapter {
                    title: Some("Act I".into()),
                    performer: None,
                    start: Duration::ZERO,
                    end: Some(Duration::from_secs(1)),
                },
                crate::cue::Chapter {
                    title: Some("Act II".into()),
                    performer: None,
                    start: Duration::from_secs(2),
                    end: Some(Duration::from_secs(4)),
                },
                crate::cue::Chapter {
                    title: Some("Epilogue".into()),
                    performer: None,
                    start: Duration::from_secs(4),
                    end: Some(Duration::from_millis(4_500)),
                },
            ]
        );
    }
}

#[cfg(test)]
mod passthrough_fallback_tests {
    use super::*;
    use crate::backend::{AudioOutputMode, AudioSink, Clock, PcmFormat, PcmSlice, SinkError};
    use crate::clock::FreeRunningClock;
    use oxideav_core::{
        AudioFormat, AudioFrame, CodecCapabilities, CodecId, CodecInfo, CodecParameters, Decoder,
        Frame, Packet, SampleFormat, StreamInfo, TimeBase,
    };

    /// Deterministic test decoder that turns each 1-byte-tagged packet into one stereo S16 frame
    /// whose sample value equals the packet's tag byte, proving which packets reached PCM decode.
    struct TaggedEac3Decoder {
        id: CodecId,
        pending: Option<AudioFrame>,
    }

    impl Decoder for TaggedEac3Decoder {
        fn codec_id(&self) -> &CodecId {
            &self.id
        }

        fn send_packet(&mut self, packet: &Packet) -> oxideav_core::Result<()> {
            let tag = i16::from(*packet.data.first().unwrap_or(&0));
            let bytes = tag.to_le_bytes();
            let data = vec![vec![bytes[0], bytes[1], bytes[0], bytes[1]]];
            self.pending = Some(AudioFrame {
                samples: 1,
                pts: packet.pts,
                data,
            });
            Ok(())
        }

        fn receive_frame(&mut self) -> oxideav_core::Result<Frame> {
            self.pending
                .take()
                .map(Frame::Audio)
                .ok_or(oxideav_core::Error::NeedMore)
        }

        fn output_audio_format(&self) -> Option<AudioFormat> {
            Some(AudioFormat {
                sample_format: SampleFormat::S16,
                sample_rate: 48_000,
                channels: 2,
            })
        }

        fn flush(&mut self) -> oxideav_core::Result<()> {
            self.pending = None;
            Ok(())
        }
    }

    struct FallbackAudioSink {
        clock: Arc<FreeRunningClock>,
        fallback_on_packet_index: Option<usize>,
        fallback_on_drain: bool,
        compressed_tags: Vec<u8>,
        pcm_tags: Vec<i16>,
        pcm_opens: usize,
        write_calls: usize,
    }

    impl AudioSink for FallbackAudioSink {
        fn open(&mut self, _: u32, _: ChannelLayout) -> Result<(), SinkError> {
            self.pcm_opens += 1;
            Ok(())
        }

        fn open_pcm(
            &mut self,
            _: u32,
            _: ChannelLayout,
            _: PcmFormat,
            _: AudioOutputMode,
        ) -> Result<(), SinkError> {
            self.pcm_opens += 1;
            Ok(())
        }

        fn write(&mut self, pcm: &[f32], _: Duration) -> Result<usize, SinkError> {
            Ok(pcm.len() / 2)
        }

        fn write_pcm(&mut self, pcm: PcmSlice<'_>, _: Duration) -> Result<usize, SinkError> {
            if pcm.format == PcmFormat::S16 && pcm.data.len() >= 2 {
                self.pcm_tags.push(i16::from_le_bytes([pcm.data[0], pcm.data[1]]));
            }
            Ok(pcm.frames())
        }

        fn open_compressed_with_mode(
            &mut self,
            _: &CodecParameters,
            _: &[u8],
            _: AudioOutputMode,
        ) -> Result<bool, SinkError> {
            Ok(true)
        }

        fn write_packet(
            &mut self,
            packet: &[u8],
            _: Duration,
            _: u32,
        ) -> Result<bool, SinkError> {
            let idx = self.write_calls;
            self.write_calls += 1;
            if self.fallback_on_packet_index == Some(idx) {
                return Err(SinkError::Fallback("route changed mid-stream".into()));
            }
            self.compressed_tags.push(*packet.first().unwrap_or(&0));
            Ok(true)
        }

        fn drain(&mut self) -> Result<bool, SinkError> {
            if self.fallback_on_drain {
                return Err(SinkError::Fallback("route lost on drain".into()));
            }
            Ok(true)
        }

        fn play(&mut self) {
            self.clock.play();
        }

        fn pause(&mut self) {
            self.clock.pause();
        }

        fn flush(&mut self) {}

        fn clock(&self) -> Arc<dyn Clock> {
            Arc::clone(&self.clock) as Arc<dyn Clock>
        }
    }

    fn make_eac3_stream_and_shared() -> (StreamInfo, Arc<SharedState>) {
        let mut ctx = RuntimeContext::new();
        let id = CodecId::new("eac3");
        ctx.codecs.register(
            CodecInfo::new(id.clone())
                .capabilities(CodecCapabilities::audio("test_eac3"))
                .decoder(|_| {
                    Ok(Box::new(TaggedEac3Decoder {
                        id: CodecId::new("eac3"),
                        pending: None,
                    }))
                }),
        );

        let mut params = CodecParameters::audio(id);
        params.sample_rate = Some(48_000);
        params.channels = Some(2);
        params.sample_format = Some(SampleFormat::S16);
        let stream = StreamInfo {
            index: 0,
            time_base: TimeBase::new(1, 1_000),
            duration: None,
            start_time: None,
            params,
        };

        let shared = Arc::new(SharedState {
            state: Mutex::new(State {
                playing: true,
                buffering: false,
                ..State::default()
            }),
            stopped: Arc::new(AtomicBool::new(false)),
            failed: AtomicBool::new(false),
            audio_failure_deferred: AtomicBool::new(false),
            condvar: Condvar::new(),
            on_event: Arc::new(|_| {}),
            last_changed: Mutex::new(Instant::now() - Duration::from_secs(1)),
            source: Mutex::new(None),
            seek_gen: AtomicU64::new(0),
            seek_target: Mutex::new(None),
            active_seek: Mutex::new(None),
            seek_skips: Mutex::default(),
            software_video: AtomicBool::new(false),
            video_wake: AtomicBool::new(false),
            background_audio: AtomicBool::new(false),
            background_audio_epoch: AtomicU64::new(0),
            wanted_audio: Mutex::new(AudioChoice::Default),
            wanted_video: Mutex::new(None),
            wanted_subtitle: Mutex::new(None),
            select_gen: AtomicU64::new(1),
            beside_media: AtomicBool::new(false),
            backend: crate::Headless::new(),
            master: Arc::new(MasterClock::new()),
            audio_sink: Mutex::new(None),
            transport: Mutex::new(Transport::new()),
            transport_cv: Condvar::new(),
            running: AtomicBool::new(false),
            lanes: Mutex::new(Vec::new()),
            ctx: Arc::new(ctx),
            soundfont: None,
            audio_mode: AudioOutputMode::Auto,
            frame_rate_mode: FrameRateMode::default(),
            prefer_fel_12bit: false,
            steep_dsd_filter: false,
        });
        shared.pipelines_started();
        (stream, shared)
    }

    fn make_tagged_packet(tag: u8, pts_ms: i64) -> QueuedPacket {
        QueuedPacket {
            packet: Packet {
                stream_index: 0,
                data: vec![tag, 0, 0, 0, 0, 0],
                pts: Some(pts_ms),
                dts: Some(pts_ms),
                duration: Some(32),
                time_base: TimeBase::new(1, 1_000),
                flags: Default::default(),
            },
            metadata: Default::default(),
        }
    }

    #[test]
    fn passthrough_fallback_preserves_triggering_packet_into_pcm_decode() {
        let (stream, shared) = make_eac3_stream_and_shared();
        let lane = Lane::new();
        let demux_cv = Arc::new(Condvar::new());
        let _consumer = Consumer::new(&lane, &demux_cv);
        lane.push(make_tagged_packet(10, 0));
        lane.push(make_tagged_packet(20, 32));
        lane.push(make_tagged_packet(30, 64));
        lane.push_eof();

        let mut sink = FallbackAudioSink {
            clock: Arc::new(FreeRunningClock::new()),
            fallback_on_packet_index: Some(1), // Trigger SinkError::Fallback on tag 20
            fallback_on_drain: false,
            compressed_tags: Vec::new(),
            pcm_tags: Vec::new(),
            pcm_opens: 0,
            write_calls: 0,
        };
        let retired = Arc::new(AtomicBool::new(false));

        run_audio_thread(
            stream,
            &mut sink,
            lane,
            demux_cv,
            shared,
            false,
            retired,
            None,
        );

        assert_eq!(
            sink.compressed_tags,
            vec![10],
            "first packet played through compressed passthrough"
        );
        assert!(
            sink.pcm_opens >= 1,
            "PCM sink must be opened after SinkError::Fallback"
        );
        assert_eq!(
            sink.pcm_tags,
            vec![20, 30],
            "triggering packet (tag 20) and subsequent packet (tag 30) must both decode to PCM without loss"
        );
    }

    /// Clock that reports a configurable compressed sync clock position (which may
    /// extrapolate ahead when the output stalls) while compressed passthrough is active,
    /// then switches to a live FreeRunningClock once PCM opens.
    struct SwitchableClock {
        compressed_active: AtomicBool,
        compressed_clock_ns: AtomicU64,
        live: FreeRunningClock,
    }

    impl Clock for SwitchableClock {
        fn now(&self) -> Option<Duration> {
            if self.compressed_active.load(Ordering::SeqCst) {
                Some(Duration::from_nanos(self.compressed_clock_ns.load(Ordering::SeqCst)))
            } else {
                self.live.now()
            }
        }
        fn monotonic_ns_at(&self, at: Duration) -> Option<i64> {
            if self.compressed_active.load(Ordering::SeqCst) {
                None
            } else {
                self.live.monotonic_ns_at(at)
            }
        }
    }

    struct EofDrainFallbackSink {
        clock: Arc<SwitchableClock>,
        /// Separate hardware-confirmed presentation watermark (may lag behind the
        /// extrapolated `clock.now()` when the output stalls).
        compressed_confirmed_ns: Option<u64>,
        compressed_drain_calls: usize,
        pcm_opens: usize,
        pcm_tags: Vec<i16>,
        pcm_frames: usize,
    }

    impl AudioSink for EofDrainFallbackSink {
        fn open(&mut self, _: u32, _: ChannelLayout) -> Result<(), SinkError> {
            self.pcm_opens += 1;
            self.clock.compressed_active.store(false, Ordering::SeqCst);
            Ok(())
        }
        fn open_pcm(
            &mut self,
            _: u32,
            _: ChannelLayout,
            _: PcmFormat,
            _: AudioOutputMode,
        ) -> Result<(), SinkError> {
            self.pcm_opens += 1;
            self.clock.compressed_active.store(false, Ordering::SeqCst);
            Ok(())
        }
        fn write(&mut self, pcm: &[f32], _: Duration) -> Result<usize, SinkError> {
            Ok(pcm.len() / 2)
        }
        fn write_pcm(&mut self, pcm: PcmSlice<'_>, _: Duration) -> Result<usize, SinkError> {
            if pcm.format == PcmFormat::S16 && pcm.data.len() >= 2 {
                self.pcm_tags
                    .push(i16::from_le_bytes([pcm.data[0], pcm.data[1]]));
            }
            let frames = pcm.frames();
            self.pcm_frames += frames;
            Ok(frames)
        }
        fn open_compressed_with_mode(
            &mut self,
            _: &CodecParameters,
            _: &[u8],
            _: AudioOutputMode,
        ) -> Result<bool, SinkError> {
            Ok(true)
        }
        fn write_packet(&mut self, _: &[u8], _: Duration, _: u32) -> Result<bool, SinkError> {
            Ok(true)
        }
        fn drain(&mut self) -> Result<bool, SinkError> {
            if self.pcm_opens == 0 {
                self.compressed_drain_calls += 1;
                return Err(SinkError::Fallback("route lost on EOF drain".into()));
            }
            Ok(true)
        }
        fn play(&mut self) {
            self.clock.live.play();
        }
        fn pause(&mut self) {
            self.clock.live.pause();
        }
        fn flush(&mut self) {}
        fn clock(&self) -> Arc<dyn Clock> {
            Arc::clone(&self.clock) as Arc<dyn Clock>
        }
        fn confirmed_presentation(&mut self) -> Option<Duration> {
            self.compressed_confirmed_ns.map(Duration::from_nanos)
        }
    }

    #[test]
    fn passthrough_fallback_on_eof_drain_preserves_multi_packet_unplayed_tail_without_wedging() {
        // Case A: 3 packets buffered before EOF (none confirmed yet: confirmed = 0 ms).
        // All 3 packets must decode to PCM in order before clean synthesized EOF exit.
        let (stream, shared) = make_eac3_stream_and_shared();
        let lane = Lane::new();
        let demux_cv = Arc::new(Condvar::new());
        let _consumer = Consumer::new(&lane, &demux_cv);
        lane.push(make_tagged_packet(10, 0));
        lane.push(make_tagged_packet(20, 32));
        lane.push(make_tagged_packet(30, 64));
        lane.push_eof();

        let mut sink = EofDrainFallbackSink {
            clock: Arc::new(SwitchableClock {
                compressed_active: AtomicBool::new(true),
                compressed_clock_ns: AtomicU64::new(0),
                live: FreeRunningClock::new(),
            }),
            compressed_confirmed_ns: Some(0),
            compressed_drain_calls: 0,
            pcm_opens: 0,
            pcm_tags: Vec::new(),
            pcm_frames: 0,
        };
        let retired = Arc::new(AtomicBool::new(false));
        let started = Instant::now();
        run_audio_thread(stream, &mut sink, lane, demux_cv, shared, true, retired, None);
        assert_eq!(sink.compressed_drain_calls, 1);
        assert!(sink.pcm_opens >= 1);
        assert_eq!(
            sink.pcm_tags,
            vec![10, 20, 30],
            "all unplayed buffered tail packets must decode to PCM in order without dropping earlier packets"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "multi-packet EOF fallback must finish promptly via PCM without wedging on the emptied lane"
        );

        // Case B: packet 10 (0..32 ms) confirmed presented (32 ms), while packets 20 (32..64 ms)
        // and 30 (64..96 ms) are still buffered/unplayed when EOF drain falls back.
        // Only [20, 30] must replay to PCM (packet 10 must not duplicate).
        let (stream, shared) = make_eac3_stream_and_shared();
        let lane = Lane::new();
        let demux_cv = Arc::new(Condvar::new());
        let _consumer = Consumer::new(&lane, &demux_cv);
        lane.push(make_tagged_packet(10, 0));
        lane.push(make_tagged_packet(20, 32));
        lane.push(make_tagged_packet(30, 64));
        lane.push_eof();

        let mut sink = EofDrainFallbackSink {
            clock: Arc::new(SwitchableClock {
                compressed_active: AtomicBool::new(true),
                compressed_clock_ns: AtomicU64::new(32_000_000),
                live: FreeRunningClock::new(),
            }),
            compressed_confirmed_ns: Some(32_000_000),
            compressed_drain_calls: 0,
            pcm_opens: 0,
            pcm_tags: Vec::new(),
            pcm_frames: 0,
        };
        let retired = Arc::new(AtomicBool::new(false));
        let started = Instant::now();
        run_audio_thread(stream, &mut sink, lane, demux_cv, shared, true, retired, None);
        assert_eq!(sink.compressed_drain_calls, 1);
        assert!(sink.pcm_opens >= 1);
        assert_eq!(
            sink.pcm_tags,
            vec![20, 30],
            "only unplayed tail packets (20, 30) must decode to PCM; already-heard packet 10 must not replay"
        );
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn passthrough_fallback_on_eof_drain_after_final_packet_heard_does_not_replay_to_pcm() {
        let (stream, shared) = make_eac3_stream_and_shared();
        let lane = Lane::new();
        let demux_cv = Arc::new(Condvar::new());
        let _consumer = Consumer::new(&lane, &demux_cv);
        lane.push(make_tagged_packet(10, 0));
        lane.push(make_tagged_packet(20, 32));
        lane.push_eof();

        // Hardware confirmed presentation has already advanced past packet 20's end (64 ms -> 100 ms)
        // when EOF drain triggers SinkError::Fallback.
        let mut sink = EofDrainFallbackSink {
            clock: Arc::new(SwitchableClock {
                compressed_active: AtomicBool::new(true),
                compressed_clock_ns: AtomicU64::new(100_000_000),
                live: FreeRunningClock::new(),
            }),
            compressed_confirmed_ns: Some(100_000_000),
            compressed_drain_calls: 0,
            pcm_opens: 0,
            pcm_tags: Vec::new(),
            pcm_frames: 0,
        };
        let retired = Arc::new(AtomicBool::new(false));
        let started = Instant::now();
        run_audio_thread(stream, &mut sink, lane, demux_cv, shared, true, retired, None);

        assert_eq!(
            sink.compressed_drain_calls, 1,
            "compressed EOF path must invoke sink.drain() once"
        );
        assert_eq!(
            sink.pcm_opens, 0,
            "already-heard final packet must not open PCM just to replay duplicate audio"
        );
        assert!(
            sink.pcm_tags.is_empty(),
            "already-heard packets must not be replayed to PCM on EOF drain fallback"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "already-heard EOF drain fallback must terminate cleanly without wedging"
        );
    }

    #[test]
    fn passthrough_fallback_stalled_output_extrapolated_clock_does_not_drop_unplayed_tail() {
        let (stream, shared) = make_eac3_stream_and_shared();
        let lane = Lane::new();
        let demux_cv = Arc::new(Condvar::new());
        let _consumer = Consumer::new(&lane, &demux_cv);
        lane.push(make_tagged_packet(10, 0));
        lane.push(make_tagged_packet(20, 32));
        lane.push(make_tagged_packet(30, 64));
        lane.push_eof();

        // Simulate a stalled output whose extrapolated sync clock ran ahead to 150 ms
        // (past all 3 packets' 96 ms end), while hardware-confirmed presentation stayed
        // at 32 ms (only packet 10 confirmed; packets 20 and 30 were never presented).
        let mut sink = EofDrainFallbackSink {
            clock: Arc::new(SwitchableClock {
                compressed_active: AtomicBool::new(true),
                compressed_clock_ns: AtomicU64::new(150_000_000),
                live: FreeRunningClock::new(),
            }),
            compressed_confirmed_ns: Some(32_000_000),
            compressed_drain_calls: 0,
            pcm_opens: 0,
            pcm_tags: Vec::new(),
            pcm_frames: 0,
        };
        let retired = Arc::new(AtomicBool::new(false));
        let started = Instant::now();
        run_audio_thread(stream, &mut sink, lane, demux_cv, shared, true, retired, None);

        assert_eq!(sink.compressed_drain_calls, 1);
        assert!(sink.pcm_opens >= 1);
        assert_eq!(
            sink.pcm_tags,
            vec![20, 30],
            "extrapolated sync clock must never prune unconfirmed packets 20 and 30 on a stalled output"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "stalled-output fallback must finish cleanly via PCM without wedging"
        );
    }

    #[test]
    fn passthrough_fallback_truehd_retains_major_sync_preroll_for_dependent_minor_sync_tail() {
        static FED_TAGS: Mutex<Vec<u8>> = Mutex::new(Vec::new());
        FED_TAGS.lock().clear();

        /// Stateful TrueHD test decoder mirroring real TrueHD/MLP dependency:
        /// refuses minor-sync packets until a Major Sync (`0xF872_6FBA`) initializes
        /// decoder state, records every packet fed in order, and emits 40 stereo S16
        /// samples per AU stamped with the packet's tag.
        struct StatefulTrueHdDecoder {
            id: CodecId,
            synced: bool,
            pending: Option<AudioFrame>,
        }

        impl Decoder for StatefulTrueHdDecoder {
            fn codec_id(&self) -> &CodecId {
                &self.id
            }

            fn send_packet(&mut self, packet: &Packet) -> oxideav_core::Result<()> {
                let d = &packet.data;
                let is_major = d.len() >= 8
                    && (u32::from_be_bytes([d[4], d[5], d[6], d[7]]) & 0xffff_fffe) == 0xf872_6fba;
                if is_major {
                    self.synced = true;
                }
                if !self.synced {
                    return Err(oxideav_core::Error::InvalidData(
                        "TrueHD minor-sync packet received without Major Sync".into(),
                    ));
                }
                let tag = *d.get(8).unwrap_or(&0);
                FED_TAGS.lock().push(tag);
                let sample = i16::from(tag).to_le_bytes();
                let mut pcm = Vec::with_capacity(40 * 4);
                for _ in 0..40 {
                    pcm.extend_from_slice(&[sample[0], sample[1], sample[0], sample[1]]);
                }
                self.pending = Some(AudioFrame {
                    samples: 40,
                    pts: packet.pts,
                    data: vec![pcm],
                });
                Ok(())
            }

            fn receive_frame(&mut self) -> oxideav_core::Result<Frame> {
                self.pending
                    .take()
                    .map(Frame::Audio)
                    .ok_or(oxideav_core::Error::NeedMore)
            }

            fn output_audio_format(&self) -> Option<AudioFormat> {
                Some(AudioFormat {
                    sample_format: SampleFormat::S16,
                    sample_rate: 48_000,
                    channels: 2,
                })
            }

            fn flush(&mut self) -> oxideav_core::Result<()> {
                self.synced = false;
                self.pending = None;
                Ok(())
            }
        }

        let mut ctx = RuntimeContext::new();
        let id = CodecId::new("truehd");
        ctx.codecs.register(
            CodecInfo::new(id.clone())
                .capabilities(CodecCapabilities::audio("test_truehd"))
                .decoder(|_| {
                    Ok(Box::new(StatefulTrueHdDecoder {
                        id: CodecId::new("truehd"),
                        synced: false,
                        pending: None,
                    }))
                }),
        );

        let mut params = CodecParameters::audio(id);
        params.sample_rate = Some(48_000);
        params.channels = Some(2);
        params.sample_format = Some(SampleFormat::S16);
        let stream = StreamInfo {
            index: 0,
            time_base: TimeBase::new(1, 48_000),
            duration: None,
            start_time: None,
            params,
        };
        let shared = Arc::new(SharedState {
            state: Mutex::new(State {
                playing: true,
                buffering: false,
                ..State::default()
            }),
            stopped: Arc::new(AtomicBool::new(false)),
            failed: AtomicBool::new(false),
            audio_failure_deferred: AtomicBool::new(false),
            condvar: Condvar::new(),
            on_event: Arc::new(|_| {}),
            last_changed: Mutex::new(Instant::now() - Duration::from_secs(1)),
            source: Mutex::new(None),
            seek_gen: AtomicU64::new(0),
            seek_target: Mutex::new(None),
            active_seek: Mutex::new(None),
            seek_skips: Mutex::default(),
            software_video: AtomicBool::new(false),
            video_wake: AtomicBool::new(false),
            background_audio: AtomicBool::new(false),
            background_audio_epoch: AtomicU64::new(0),
            wanted_audio: Mutex::new(AudioChoice::Default),
            wanted_video: Mutex::new(None),
            wanted_subtitle: Mutex::new(None),
            select_gen: AtomicU64::new(1),
            beside_media: AtomicBool::new(false),
            backend: crate::Headless::new(),
            master: Arc::new(MasterClock::new()),
            audio_sink: Mutex::new(None),
            transport: Mutex::new(Transport::new()),
            transport_cv: Condvar::new(),
            running: AtomicBool::new(false),
            lanes: Mutex::new(Vec::new()),
            ctx: Arc::new(ctx),
            soundfont: None,
            audio_mode: AudioOutputMode::Auto,
            frame_rate_mode: FrameRateMode::default(),
            prefer_fel_12bit: false,
            steep_dsd_filter: false,
        });
        shared.pipelines_started();

        let make_truehd_pkt = |major: bool, tag: u8, pts_samples: i64| -> QueuedPacket {
            let mut data = vec![0u8; 12];
            if major {
                data[4..8].copy_from_slice(&0xf872_6fbau32.to_be_bytes());
            }
            data[8] = tag;
            QueuedPacket {
                packet: Packet {
                    stream_index: 0,
                    data,
                    pts: Some(pts_samples),
                    dts: Some(pts_samples),
                    duration: Some(40),
                    time_base: TimeBase::new(1, 48_000),
                    flags: Default::default(),
                },
                metadata: Default::default(),
            }
        };

        let lane = Lane::new();
        let demux_cv = Arc::new(Condvar::new());
        let _consumer = Consumer::new(&lane, &demux_cv);
        // Packet 0: Major Sync (0..40 samples), Packet 1: Minor Sync (40..80),
        // Packet 2: Minor Sync (80..120), Packet 3: Minor Sync (120..160).
        lane.push(make_truehd_pkt(true, 10, 0));
        lane.push(make_truehd_pkt(false, 20, 40));
        lane.push(make_truehd_pkt(false, 30, 80));
        lane.push(make_truehd_pkt(false, 40, 120));
        lane.push_eof();

        // Confirm presentation at exactly 80 samples (1_666_667 ns) so BOTH the Major Sync
        // (packet 0) and Minor Sync (packet 1) are pruned as already presented before EOF
        // drain falls back, leaving dependent Minor Sync packets [30, 40] unplayed.
        let confirmed_80_samples_ns = Duration::from_secs_f64(80.0 / 48_000.0).as_nanos() as u64;
        let mut sink = EofDrainFallbackSink {
            clock: Arc::new(SwitchableClock {
                compressed_active: AtomicBool::new(true),
                compressed_clock_ns: AtomicU64::new(confirmed_80_samples_ns),
                live: FreeRunningClock::new(),
            }),
            compressed_confirmed_ns: Some(confirmed_80_samples_ns),
            compressed_drain_calls: 0,
            pcm_opens: 0,
            pcm_tags: Vec::new(),
            pcm_frames: 0,
        };
        let retired = Arc::new(AtomicBool::new(false));
        let started = Instant::now();
        run_audio_thread(
            stream,
            &mut sink,
            lane,
            demux_cv,
            Arc::clone(&shared),
            true,
            retired,
            None,
        );

        assert!(
            !shared.failed.load(Ordering::SeqCst),
            "fresh TrueHD decoder must not fail on dependent minor-sync tail"
        );
        assert_eq!(sink.compressed_drain_calls, 1);
        assert!(sink.pcm_opens >= 1);
        assert_eq!(
            *FED_TAGS.lock(),
            vec![10, 20, 30, 40],
            "fresh TrueHD decoder must receive Major Sync group preroll [10, 20] before dependent tail [30, 40]"
        );
        assert_eq!(
            sink.pcm_tags,
            vec![30, 40],
            "already-presented Major Sync preroll samples must be trimmed so only unplayed tail [30, 40] plays to PCM"
        );
        assert_eq!(
            sink.pcm_frames, 80,
            "exactly 80 unplayed samples (40 for tag 30 + 40 for tag 40) must reach PCM with zero duplicate output"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "TrueHD EOF fallback with Major Sync preroll must terminate promptly without wedging"
        );
    }

    #[test]
    fn passthrough_fallback_truehd_mid_au_watermark_trims_already_heard_samples() {
        static FED_TAGS: Mutex<Vec<u8>> = Mutex::new(Vec::new());
        FED_TAGS.lock().clear();

        /// Stateful TrueHD decoder that requires a Major Sync (`0xF872_6FBA`) first and
        /// stamps each sample `i` in a 40-sample AU with its exact global sample index
        /// `pts + i` so the test can assert sample-exact mid-AU trimming.
        struct IndexedTrueHdDecoder {
            id: CodecId,
            synced: bool,
            pending: Option<AudioFrame>,
        }

        impl Decoder for IndexedTrueHdDecoder {
            fn codec_id(&self) -> &CodecId {
                &self.id
            }

            fn send_packet(&mut self, packet: &Packet) -> oxideav_core::Result<()> {
                let d = &packet.data;
                let is_major = d.len() >= 8
                    && (u32::from_be_bytes([d[4], d[5], d[6], d[7]]) & 0xffff_fffe) == 0xf872_6fba;
                if is_major {
                    self.synced = true;
                }
                if !self.synced {
                    return Err(oxideav_core::Error::InvalidData(
                        "TrueHD minor-sync packet received without Major Sync".into(),
                    ));
                }
                FED_TAGS.lock().push(*d.get(8).unwrap_or(&0));
                let base_sample = packet.pts.unwrap_or(0) as i16;
                let mut pcm = Vec::with_capacity(40 * 4);
                for i in 0..40i16 {
                    let s = (base_sample + i).to_le_bytes();
                    pcm.extend_from_slice(&[s[0], s[1], s[0], s[1]]);
                }
                self.pending = Some(AudioFrame {
                    samples: 40,
                    pts: packet.pts,
                    data: vec![pcm],
                });
                Ok(())
            }

            fn receive_frame(&mut self) -> oxideav_core::Result<Frame> {
                self.pending
                    .take()
                    .map(Frame::Audio)
                    .ok_or(oxideav_core::Error::NeedMore)
            }

            fn output_audio_format(&self) -> Option<AudioFormat> {
                Some(AudioFormat {
                    sample_format: SampleFormat::S16,
                    sample_rate: 48_000,
                    channels: 2,
                })
            }

            fn flush(&mut self) -> oxideav_core::Result<()> {
                self.synced = false;
                self.pending = None;
                Ok(())
            }
        }

        struct SampleCapturingEofSink {
            clock: Arc<SwitchableClock>,
            compressed_confirmed_ns: Option<u64>,
            compressed_drain_calls: usize,
            pcm_opens: usize,
            pcm_left_samples: Vec<i16>,
        }

        impl AudioSink for SampleCapturingEofSink {
            fn open(&mut self, _: u32, _: ChannelLayout) -> Result<(), SinkError> {
                self.pcm_opens += 1;
                self.clock.compressed_active.store(false, Ordering::SeqCst);
                Ok(())
            }
            fn open_pcm(
                &mut self,
                _: u32,
                _: ChannelLayout,
                _: PcmFormat,
                _: AudioOutputMode,
            ) -> Result<(), SinkError> {
                self.pcm_opens += 1;
                self.clock.compressed_active.store(false, Ordering::SeqCst);
                Ok(())
            }
            fn write(&mut self, pcm: &[f32], _: Duration) -> Result<usize, SinkError> {
                Ok(pcm.len() / 2)
            }
            fn write_pcm(&mut self, pcm: PcmSlice<'_>, _: Duration) -> Result<usize, SinkError> {
                if pcm.format == PcmFormat::S16 {
                    for frame in pcm.data.chunks_exact(4) {
                        self.pcm_left_samples
                            .push(i16::from_le_bytes([frame[0], frame[1]]));
                    }
                }
                Ok(pcm.frames())
            }
            fn open_compressed_with_mode(
                &mut self,
                _: &CodecParameters,
                _: &[u8],
                _: AudioOutputMode,
            ) -> Result<bool, SinkError> {
                Ok(true)
            }
            fn write_packet(&mut self, _: &[u8], _: Duration, _: u32) -> Result<bool, SinkError> {
                Ok(true)
            }
            fn drain(&mut self) -> Result<bool, SinkError> {
                if self.pcm_opens == 0 {
                    self.compressed_drain_calls += 1;
                    return Err(SinkError::Fallback("route lost on EOF drain".into()));
                }
                Ok(true)
            }
            fn play(&mut self) {
                self.clock.live.play();
            }
            fn pause(&mut self) {
                self.clock.live.pause();
            }
            fn flush(&mut self) {}
            fn clock(&self) -> Arc<dyn Clock> {
                Arc::clone(&self.clock) as Arc<dyn Clock>
            }
            fn confirmed_presentation(&mut self) -> Option<Duration> {
                self.compressed_confirmed_ns.map(Duration::from_nanos)
            }
        }

        let mut ctx = RuntimeContext::new();
        let id = CodecId::new("truehd");
        ctx.codecs.register(
            CodecInfo::new(id.clone())
                .capabilities(CodecCapabilities::audio("test_truehd_indexed"))
                .decoder(|_| {
                    Ok(Box::new(IndexedTrueHdDecoder {
                        id: CodecId::new("truehd"),
                        synced: false,
                        pending: None,
                    }))
                }),
        );

        let mut params = CodecParameters::audio(id);
        params.sample_rate = Some(48_000);
        params.channels = Some(2);
        params.sample_format = Some(SampleFormat::S16);
        let stream = StreamInfo {
            index: 0,
            time_base: TimeBase::new(1, 48_000),
            duration: None,
            start_time: None,
            params,
        };
        let shared = Arc::new(SharedState {
            state: Mutex::new(State {
                playing: true,
                buffering: false,
                ..State::default()
            }),
            stopped: Arc::new(AtomicBool::new(false)),
            failed: AtomicBool::new(false),
            audio_failure_deferred: AtomicBool::new(false),
            condvar: Condvar::new(),
            on_event: Arc::new(|_| {}),
            last_changed: Mutex::new(Instant::now() - Duration::from_secs(1)),
            source: Mutex::new(None),
            seek_gen: AtomicU64::new(0),
            seek_target: Mutex::new(None),
            active_seek: Mutex::new(None),
            seek_skips: Mutex::default(),
            software_video: AtomicBool::new(false),
            video_wake: AtomicBool::new(false),
            background_audio: AtomicBool::new(false),
            background_audio_epoch: AtomicU64::new(0),
            wanted_audio: Mutex::new(AudioChoice::Default),
            wanted_video: Mutex::new(None),
            wanted_subtitle: Mutex::new(None),
            select_gen: AtomicU64::new(1),
            beside_media: AtomicBool::new(false),
            backend: crate::Headless::new(),
            master: Arc::new(MasterClock::new()),
            audio_sink: Mutex::new(None),
            transport: Mutex::new(Transport::new()),
            transport_cv: Condvar::new(),
            running: AtomicBool::new(false),
            lanes: Mutex::new(Vec::new()),
            ctx: Arc::new(ctx),
            soundfont: None,
            audio_mode: AudioOutputMode::Auto,
            frame_rate_mode: FrameRateMode::default(),
            prefer_fel_12bit: false,
            steep_dsd_filter: false,
        });
        shared.pipelines_started();

        let make_truehd_pkt = |major: bool, tag: u8, pts_samples: i64| -> QueuedPacket {
            let mut data = vec![0u8; 12];
            if major {
                data[4..8].copy_from_slice(&0xf872_6fbau32.to_be_bytes());
            }
            data[8] = tag;
            QueuedPacket {
                packet: Packet {
                    stream_index: 0,
                    data,
                    pts: Some(pts_samples),
                    dts: Some(pts_samples),
                    duration: Some(40),
                    time_base: TimeBase::new(1, 48_000),
                    flags: Default::default(),
                },
                metadata: Default::default(),
            }
        };

        let lane = Lane::new();
        let demux_cv = Arc::new(Condvar::new());
        let _consumer = Consumer::new(&lane, &demux_cv);
        // AU 0 (0..40, Major Sync), AU 1 (40..80), AU 2 (80..120), AU 3 (120..160).
        lane.push(make_truehd_pkt(true, 10, 0));
        lane.push(make_truehd_pkt(false, 20, 40));
        lane.push(make_truehd_pkt(false, 30, 80));
        lane.push(make_truehd_pkt(false, 40, 120));
        lane.push_eof();

        // Hardware confirmed presentation landed mid-AU at sample 100 (inside AU 2: 80..120).
        // AU 0 and AU 1 are pruned into Major Sync preroll; AU 2 and AU 3 remain in_flight;
        // fallback PCM must trim samples 80..99 and emit strictly samples 100..159.
        let confirmed_100_samples_ns = Duration::from_secs_f64(100.0 / 48_000.0).as_nanos() as u64;
        let mut sink = SampleCapturingEofSink {
            clock: Arc::new(SwitchableClock {
                compressed_active: AtomicBool::new(true),
                compressed_clock_ns: AtomicU64::new(confirmed_100_samples_ns),
                live: FreeRunningClock::new(),
            }),
            compressed_confirmed_ns: Some(confirmed_100_samples_ns),
            compressed_drain_calls: 0,
            pcm_opens: 0,
            pcm_left_samples: Vec::new(),
        };
        let retired = Arc::new(AtomicBool::new(false));
        let started = Instant::now();
        run_audio_thread(
            stream,
            &mut sink,
            lane,
            demux_cv,
            Arc::clone(&shared),
            true,
            retired,
            None,
        );

        assert!(!shared.failed.load(Ordering::SeqCst));
        assert_eq!(sink.compressed_drain_calls, 1);
        assert!(sink.pcm_opens >= 1);
        assert_eq!(*FED_TAGS.lock(), vec![10, 20, 30, 40]);
        let expected: Vec<i16> = (100i16..160i16).collect();
        assert_eq!(
            sink.pcm_left_samples, expected,
            "mid-AU confirmation at sample 100 of an 80..120 AU must trim 80..99 and emit strictly 100..159"
        );
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}

#[cfg(test)]
mod platform_sw_fallback_tests {
    use super::*;
    use crate::backend::{
        ProducerId, SinkError, VideoError, VideoMode, VideoOutput, VideoRequest, VideoSink,
        VideoTarget,
    };
    use oxideav_core::{
        CodecCapabilities, CodecId, CodecInfo, CodecParameters, Decoder, Frame, Packet,
        PixelFormat, StreamInfo, TimeBase, VideoFrame, VideoPlane,
    };
    use std::sync::atomic::AtomicUsize;

    struct DummySwVideoDecoder {
        id: CodecId,
        pending: Option<VideoFrame>,
    }

    impl Decoder for DummySwVideoDecoder {
        fn codec_id(&self) -> &CodecId {
            &self.id
        }

        fn send_packet(&mut self, packet: &Packet) -> oxideav_core::Result<()> {
            self.pending = Some(VideoFrame {
                pts: packet.pts,
                planes: vec![
                    VideoPlane { stride: 2, data: vec![0; 4] },
                    VideoPlane { stride: 1, data: vec![0; 1] },
                    VideoPlane { stride: 1, data: vec![0; 1] },
                ],
            });
            Ok(())
        }

        fn receive_frame(&mut self) -> oxideav_core::Result<Frame> {
            self.pending
                .take()
                .map(Frame::Video)
                .ok_or(oxideav_core::Error::NeedMore)
        }

        fn output_video_dimensions(&self) -> Option<(u32, u32)> {
            Some((2, 2))
        }

        fn output_pixel_format(&self) -> Option<PixelFormat> {
            Some(PixelFormat::Yuv420P)
        }

        fn flush(&mut self) -> oxideav_core::Result<()> {
            self.pending = None;
            Ok(())
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum FailurePoint {
        TransitionFallback,
        TransitionUnsupported,
        PushFallback,
        PushUnsupported,
        SilentTimeout,
        AfterInput,
        Healthy,
        OnFinish,
        OnSecondTransition,
        WhileFinishing,
        AfterFinish,
        FatalAfterFinish,
    }

    struct MockPlatformSink {
        supports_prefer_sw: bool,
        prefer_sw: bool,
        prefer_sw_calls: Arc<AtomicUsize>,
        compressed_transitions: Arc<Mutex<Vec<(ProducerId, u64, bool)>>>,
        frames_transitions: Arc<Mutex<Vec<ProducerId>>>,
        pushed_packets: Arc<AtomicUsize>,
        pushed_frames: Arc<AtomicUsize>,
        blocked_prepares: Option<usize>,
        decisions: Vec<(PreparedFrameId, FrameDecision)>,
        hw_behavior: FailurePoint,
        sw_also_fails: bool,
        finishing: bool,
        ready_cb: Option<PictureReady>,
        active_producer: Option<ProducerId>,
    }

    impl MockPlatformSink {
        fn new(hw_behavior: FailurePoint, sw_also_fails: bool) -> Self {
            Self {
                supports_prefer_sw: true,
                prefer_sw: false,
                prefer_sw_calls: Arc::new(AtomicUsize::new(0)),
                compressed_transitions: Arc::new(Mutex::new(Vec::new())),
                frames_transitions: Arc::new(Mutex::new(Vec::new())),
                pushed_packets: Arc::new(AtomicUsize::new(0)),
                pushed_frames: Arc::new(AtomicUsize::new(0)),
                blocked_prepares: None,
                decisions: Vec::new(),
                hw_behavior,
                sw_also_fails,
                finishing: false,
                ready_cb: None,
                active_producer: None,
            }
        }
    }

    impl VideoSink for MockPlatformSink {
        fn output(&self) -> VideoOutput {
            VideoOutput {
                revision: 1,
                available: true,
            }
        }

        fn platform_decoder(&self) -> &'static str {
            if self.prefer_sw {
                "MediaCodec (c2.android)"
            } else {
                "MediaCodec (HW)"
            }
        }

        fn prefer_software_decoder(&mut self, prefer: bool) -> bool {
            if !self.supports_prefer_sw {
                return false;
            }
            self.prefer_sw_calls.fetch_add(1, Ordering::SeqCst);
            self.prefer_sw = prefer;
            true
        }

        fn poll_transition(
            &mut self,
            request: &VideoRequest,
        ) -> Poll<Result<VideoMode, VideoError>> {
            match &request.target {
                VideoTarget::Compressed { ready, .. } => {
                    self.active_producer = Some(request.producer);
                    self.ready_cb = Some(ready.clone());
                    {
                        let mut list = self.compressed_transitions.lock();
                        if list.last().is_none_or(|(p, _, _)| *p != request.producer) {
                            list.push((request.producer, request.seek_generation, self.prefer_sw));
                        }
                    }
                    if !self.prefer_sw {
                        match self.hw_behavior {
                            FailurePoint::OnSecondTransition if self.finishing => {
                                // Allow the outer transition. Fail only inside SinkFinish.
                                self.hw_behavior = FailurePoint::WhileFinishing;
                            }
                            FailurePoint::AfterInput if self.pushed_packets.load(Ordering::SeqCst) > 0 => {
                                self.hw_behavior = FailurePoint::Healthy;
                                return Poll::Ready(Err(VideoError::Sink(SinkError::Fallback(
                                    "last input failed".into(),
                                ))));
                            }
                            FailurePoint::WhileFinishing | FailurePoint::AfterFinish if self.finishing => {
                                return Poll::Ready(Err(VideoError::Sink(SinkError::Fallback(
                                    "asynchronous drain failure".into(),
                                ))));
                            }
                            FailurePoint::FatalAfterFinish if self.finishing => {
                                return Poll::Ready(Err(VideoError::Sink(SinkError::Fatal(
                                    "fatal after drain".into(),
                                ))));
                            }
                            FailurePoint::TransitionFallback => {
                                return Poll::Ready(Err(VideoError::Sink(SinkError::Fallback(
                                    "hw configure failed".into(),
                                ))));
                            }
                            FailurePoint::TransitionUnsupported => {
                                return Poll::Ready(Err(VideoError::Unsupported));
                            }
                            _ => {}
                        }
                    } else if self.sw_also_fails {
                        return Poll::Ready(Err(VideoError::Sink(SinkError::Fallback(
                            "platform sw configure failed".into(),
                        ))));
                    }
                    Poll::Ready(Ok(VideoMode::Compressed))
                }
                VideoTarget::Frames { ready, .. } => {
                    self.active_producer = Some(request.producer);
                    self.ready_cb = Some(ready.clone());
                    let mut list = self.frames_transitions.lock();
                    if list.last().is_none_or(|p| *p != request.producer) {
                        list.push(request.producer);
                    }
                    Poll::Ready(Ok(VideoMode::Frames))
                }
                VideoTarget::Retired => Poll::Ready(Ok(VideoMode::Retired)),
            }
        }

        fn push_packet(
            &mut self,
            producer: ProducerId,
            packet: &mut Option<Packet>,
            pts: Duration,
            _random_access: bool,
        ) -> Result<(), VideoError> {
            if self.active_producer != Some(producer) {
                return Err(VideoError::Superseded);
            }
            if !self.prefer_sw {
                match self.hw_behavior {
                    FailurePoint::PushFallback => {
                        return Err(VideoError::Sink(SinkError::Fallback(
                            "hw enqueue failed".into(),
                        )));
                    }
                    FailurePoint::PushUnsupported => {
                        return Err(VideoError::Unsupported);
                    }
                    FailurePoint::SilentTimeout => {
                        // Accept packet silently without ever calling ready.
                        let _ = packet.take();
                        self.pushed_packets.fetch_add(1, Ordering::SeqCst);
                        return Ok(());
                    }
                    _ => {}
                }
            } else if self.sw_also_fails {
                return Err(VideoError::Sink(SinkError::Fallback(
                    "platform sw enqueue failed".into(),
                )));
            }
            let _ = packet.take();
            self.pushed_packets.fetch_add(1, Ordering::SeqCst);
            if let Some(ready) = &self.ready_cb {
                ready.ready(pts);
            }
            Ok(())
        }

        fn prepare_frame(
            &mut self,
            producer: ProducerId,
            _: &mut Option<VideoFrame>,
            _: Duration,
        ) -> Result<PreparedFrameId, VideoError> {
            let Some(count) = &mut self.blocked_prepares else {
                return Err(VideoError::Unsupported);
            };
            assert_eq!(self.active_producer, Some(producer));
            *count += 1;
            Err(VideoError::Sink(SinkError::WouldBlock))
        }

        fn decide_frame(
            &mut self,
            producer: ProducerId,
            token: PreparedFrameId,
            decision: FrameDecision,
        ) -> Result<(), VideoError> {
            assert_eq!(self.active_producer, Some(producer));
            self.decisions.push((token, decision));
            Ok(())
        }

        fn push_frame(
            &mut self,
            producer: ProducerId,
            frame: &mut Option<VideoFrame>,
            pts: Duration,
        ) -> Result<(), VideoError> {
            if self.active_producer != Some(producer) {
                return Err(VideoError::Superseded);
            }
            let _ = frame.take();
            self.pushed_frames.fetch_add(1, Ordering::SeqCst);
            if let Some(ready) = &self.ready_cb {
                ready.ready(pts);
            }
            Ok(())
        }

        fn present_from(&mut self, _: ProducerId, _: Duration) -> Result<(), VideoError> {
            Ok(())
        }

        fn set_playing(&mut self, _: ProducerId, _: bool) -> Result<(), VideoError> {
            Ok(())
        }

        fn frame_lead(&self) -> Duration {
            Duration::ZERO
        }

        fn poll_finish(&mut self, producer: ProducerId) -> Poll<Result<(), VideoError>> {
            if self.active_producer != Some(producer) {
                return Poll::Ready(Err(VideoError::Superseded));
            }
            self.finishing = true;
            match self.hw_behavior {
                FailurePoint::OnFinish => Poll::Ready(Err(VideoError::Sink(SinkError::Fallback(
                    "decoder failed during drain".into(),
                )))),
                FailurePoint::WhileFinishing | FailurePoint::OnSecondTransition => Poll::Pending,
                _ => Poll::Ready(Ok(())),
            }
        }
    }

    thread_local! {
        static RUST_OPENS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    fn reset_rust_opens() {
        RUST_OPENS.with(|c| c.set(0));
    }

    fn rust_opens() -> usize {
        RUST_OPENS.with(|c| c.get())
    }

    fn open_dummy_sw_decoder(_: &CodecParameters) -> oxideav_core::Result<Box<dyn Decoder>> {
        RUST_OPENS.with(|c| c.set(c.get() + 1));
        Ok(Box::new(DummySwVideoDecoder {
            id: CodecId::new("h265"),
            pending: None,
        }))
    }

    pub(super) fn make_video_stream_and_shared(with_rust_decoder: bool) -> (StreamInfo, Arc<SharedState>) {
        reset_rust_opens();
        let mut ctx = RuntimeContext::new();
        let id = CodecId::new("h265");
        if with_rust_decoder {
            ctx.codecs.register(
                CodecInfo::new(id.clone())
                    .capabilities(CodecCapabilities::video("test_h265"))
                    .decoder(open_dummy_sw_decoder),
            );
        }
        let mut params = CodecParameters::video(id);
        params.width = Some(2);
        params.height = Some(2);
        params.pixel_format = Some(PixelFormat::Yuv420P);
        let stream = StreamInfo {
            index: 0,
            time_base: TimeBase::new(1, 1_000),
            duration: None,
            start_time: None,
            params,
        };
        let shared = smoothness_tests::test_shared();
        let shared = Arc::new(SharedState {
            state: Mutex::new(State {
                playing: true,
                buffering: false,
                video: Some(0),
                ..State::default()
            }),
            stopped: Arc::clone(&shared.stopped),
            failed: AtomicBool::new(false),
            audio_failure_deferred: AtomicBool::new(false),
            condvar: Condvar::new(),
            on_event: Arc::new(|_| {}),
            last_changed: Mutex::new(Instant::now() - Duration::from_secs(1)),
            source: Mutex::new(None),
            seek_gen: AtomicU64::new(0),
            seek_target: Mutex::new(None),
            active_seek: Mutex::new(None),
            seek_skips: Mutex::default(),
            software_video: AtomicBool::new(false),
            video_wake: AtomicBool::new(false),
            background_audio: AtomicBool::new(false),
            background_audio_epoch: AtomicU64::new(0),
            wanted_audio: Mutex::new(AudioChoice::Default),
            wanted_video: Mutex::new(None),
            wanted_subtitle: Mutex::new(None),
            select_gen: AtomicU64::new(1),
            beside_media: AtomicBool::new(false),
            backend: crate::Headless::new(),
            master: Arc::new(MasterClock::new()),
            audio_sink: Mutex::new(None),
            transport: Mutex::new(Transport::new()),
            transport_cv: Condvar::new(),
            running: AtomicBool::new(false),
            lanes: Mutex::new(Vec::new()),
            ctx: Arc::new(ctx),
            soundfont: None,
            audio_mode: AudioOutputMode::Auto,
            frame_rate_mode: FrameRateMode::default(),
            prefer_fel_12bit: false,
            steep_dsd_filter: false,
        });
        shared.pipelines_started();
        (stream, shared)
    }

    #[test]
    fn full_output_releases_expired_input_without_waiting_for_preparation() {
        let (stream, shared) = make_video_stream_and_shared(false);
        shared.master.set_running(false);
        let retired = Arc::new(AtomicBool::new(false));
        let mut session = VideoSession::new(
            &stream, &shared, &retired, 0, 1, Instant::now() + READY_TIMEOUT, false,
        );
        session.sink_running = Some(shared.running());
        let mut sink = MockPlatformSink::new(FailurePoint::Healthy, false);
        sink.active_producer = Some(session.producer);
        sink.blocked_prepares = Some(0);
        let pts = Duration::from_secs(1);
        session.retained_frame = Some(RetainedFrame {
            payload: RetainedFramePayload::Frame(VideoFrame { pts: Some(1000), planes: Vec::new() }),
            pts,
        });

        // The first picture, unpaced output, and exactly 100 ms late
        // all still need credit. No sleep or moving clock in this test.
        for (ready, realtime, late_ms) in [(false, true, 101), (true, false, 101), (true, true, 100)] {
            session.first_picture_reported = ready;
            shared.master.seek(pts + Duration::from_millis(late_ms), 0);
            assert!(matches!(
                session.try_present_retained_frame(&mut sink, &shared, realtime, &retired),
                PresentOutcome::NeedsPump
            ));
            assert!(session.retained_frame.is_some());
            assert_eq!(shared.state.lock().dropped_frames, 0);
        }
        assert_eq!(sink.blocked_prepares, Some(3));

        shared.master.seek(pts + Duration::from_millis(101), 0);
        assert!(matches!(
            session.try_present_retained_frame(&mut sink, &shared, true, &retired),
            PresentOutcome::Admitted
        ), "expired input stalled behind full preparation queue");
        assert_eq!(sink.blocked_prepares, Some(3));
        assert!(session.retained_frame.is_none());
        assert_eq!(shared.state.lock().dropped_frames, 1);
        assert_eq!(sink.pushed_frames.load(Ordering::SeqCst), 0);
        assert!(sink.decisions.is_empty());

        // A prepared input still owns a credit at the same timestamp.
        let token = PreparedFrameId(83);
        session.retained_frame = Some(RetainedFrame {
            payload: RetainedFramePayload::Prepared { token, latched_discard: false },
            pts,
        });
        assert!(matches!(
            session.try_present_retained_frame(&mut sink, &shared, true, &retired),
            PresentOutcome::Admitted
        ));
        assert_eq!(sink.decisions, [(token, FrameDecision::Discard)]);
        assert_eq!(shared.state.lock().dropped_frames, 2);
        assert!(session.retained_frame.is_none());
    }

    /// The app reads `State::dropped_frames`; the platform decoder reports to
    /// it through the control of its request.
    #[test]
    fn late_platform_decoder_pictures_reach_the_drop_count() {
        let (_, shared) = make_video_stream_and_shared(false);
        let control = PipelineVideoControl::new(
            &shared,
            &Arc::new(AtomicBool::new(false)),
            ProducerId(1),
        );
        shared.state.lock().dropped_frames = 1;
        for _ in 0..3 {
            control.frame_dropped();
        }
        assert_eq!(shared.state.lock().dropped_frames, 4);
    }

    fn make_keyframe_packet(pts_ms: i64) -> QueuedPacket {
        let mut pkt = Packet::new(0, TimeBase::new(1, 1_000), vec![0x01, 0x02, 0x03]);
        pkt.pts = Some(pts_ms);
        pkt.dts = Some(pts_ms);
        pkt.duration = Some(33);
        pkt.flags.keyframe = true;
        QueuedPacket {
            packet: pkt,
            metadata: PacketMetadata::default(),
        }
    }

    #[test]
    fn fallback_retries_compressed_with_prefer_software_before_rust_decoder() {
        for hw_behavior in [FailurePoint::TransitionFallback, FailurePoint::PushFallback] {
            let (stream, shared) = make_video_stream_and_shared(true);
            let lane = Lane::new();
            let demux_cv = Arc::new(Condvar::new());
            let _consumer = Consumer::new(&lane, &demux_cv);
            lane.push(make_keyframe_packet(0));
            lane.push_eof();

            let sink = MockPlatformSink::new(hw_behavior, false);
            let prefer_sw_calls = Arc::clone(&sink.prefer_sw_calls);
            let compressed = Arc::clone(&sink.compressed_transitions);
            let frames = Arc::clone(&sink.frames_transitions);
            let pushed_packets = Arc::clone(&sink.pushed_packets);

            let retired = Arc::new(AtomicBool::new(false));
            run_video_thread(stream, Box::new(sink), lane, demux_cv, Arc::clone(&shared), false, retired);

            assert!(!shared.failed.load(Ordering::SeqCst));
            assert_eq!(prefer_sw_calls.load(Ordering::SeqCst), 1);
            assert_eq!(rust_opens(), 0, "must not open Rust SW decoder when c2.android.* succeeds");
            assert_eq!(frames.lock().len(), 0);
            assert_eq!(pushed_packets.load(Ordering::SeqCst), 1, "retained packet must reach platform SW decoder");
            let list = compressed.lock();
            assert_eq!(list.len(), 2, "must try HW then platform SW compressed transition");
            assert!(!list[0].2);
            assert!(list[1].2);
            assert_ne!(list[0].0, list[1].0);
            assert_eq!(list[0].1, list[1].1);
        }
    }

    #[test]
    fn fallback_proceeds_to_rust_or_clean_retire_when_both_hw_and_platform_sw_fail() {
        // Case 1: Rust decoder present (e.g. H.264 / MPEG-4) -> falls back to Rust Frames.
        let (stream, shared) = make_video_stream_and_shared(true);
        let lane = Lane::new();
        let demux_cv = Arc::new(Condvar::new());
        let _consumer = Consumer::new(&lane, &demux_cv);
        lane.push(make_keyframe_packet(0));
        lane.push_eof();

        let sink = MockPlatformSink::new(FailurePoint::TransitionFallback, true);
        let prefer_sw_calls = Arc::clone(&sink.prefer_sw_calls);
        let compressed = Arc::clone(&sink.compressed_transitions);
        let frames = Arc::clone(&sink.frames_transitions);
        let pushed_frames = Arc::clone(&sink.pushed_frames);

        let retired = Arc::new(AtomicBool::new(false));
        run_video_thread(stream, Box::new(sink), lane, demux_cv, Arc::clone(&shared), false, retired);

        assert!(!shared.failed.load(Ordering::SeqCst));
        assert_eq!(prefer_sw_calls.load(Ordering::SeqCst), 1);
        assert_eq!(compressed.lock().len(), 2);
        assert_eq!(rust_opens(), 1);
        assert_eq!(frames.lock().len(), 1);
        assert_eq!(pushed_frames.load(Ordering::SeqCst), 1);

        // Case 2: Rust decoder pruned (e.g. Android HEVC/AV1) -> clean retire_video without fatal crash.
        // An 8K film a Pi 4 TV's decoders refuse; the error names what it can't play.
        let (mut stream_pruned, shared_pruned) = make_video_stream_and_shared(false);
        stream_pruned.params.width = Some(7680);
        stream_pruned.params.height = Some(4320);
        let lane2 = Lane::new();
        let demux_cv2 = Arc::new(Condvar::new());
        let _consumer2 = Consumer::new(&lane2, &demux_cv2);
        lane2.push(make_keyframe_packet(0));
        lane2.push_eof();

        let sink2 = MockPlatformSink::new(FailurePoint::PushFallback, true);
        let prefer_sw_calls2 = Arc::clone(&sink2.prefer_sw_calls);
        let compressed2 = Arc::clone(&sink2.compressed_transitions);

        let retired2 = Arc::new(AtomicBool::new(false));
        run_video_thread(
            stream_pruned,
            Box::new(sink2),
            lane2,
            demux_cv2,
            Arc::clone(&shared_pruned),
            false,
            retired2,
        );

        assert!(!shared_pruned.failed.load(Ordering::SeqCst));
        assert_eq!(prefer_sw_calls2.load(Ordering::SeqCst), 1);
        assert_eq!(compressed2.lock().len(), 2);
        let st = shared_pruned.state.lock();
        assert!(st.video.is_none(), "pruned video stream must retire cleanly");
        let error = st.error.as_deref().unwrap_or_default();
        assert!(
            error.starts_with("this device can't decode h265 video at 7680x4320 (no video decoder found:"),
            "{error}"
        );
    }

    #[test]
    fn unsupported_skips_platform_software_fallback_and_uses_rust_decoder() {
        for hw_behavior in [FailurePoint::TransitionUnsupported, FailurePoint::PushUnsupported] {
            let (stream, shared) = make_video_stream_and_shared(true);
            let lane = Lane::new();
            let demux_cv = Arc::new(Condvar::new());
            let _consumer = Consumer::new(&lane, &demux_cv);
            lane.push(make_keyframe_packet(0));
            lane.push_eof();

            let sink = MockPlatformSink::new(hw_behavior, false);
            let prefer_sw_calls = Arc::clone(&sink.prefer_sw_calls);
            let compressed = Arc::clone(&sink.compressed_transitions);
            let frames = Arc::clone(&sink.frames_transitions);
            let pushed_frames = Arc::clone(&sink.pushed_frames);

            let retired = Arc::new(AtomicBool::new(false));
            run_video_thread(stream, Box::new(sink), lane, demux_cv, Arc::clone(&shared), false, retired);

            assert!(!shared.failed.load(Ordering::SeqCst));
            assert_eq!(prefer_sw_calls.load(Ordering::SeqCst), 0, "Unsupported must skip prefer_software_decoder");
            assert_eq!(compressed.lock().len(), 1);
            assert_eq!(rust_opens(), 1);
            assert_eq!(frames.lock().len(), 1);
            assert_eq!(pushed_frames.load(Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn software_seek_deadline_tracks_progress_then_expires_on_stall() {
        let (stream, shared) = make_video_stream_and_shared(true);
        shared.set_paused(true); // Freeze the active clock at the end of the simulated seek.
        shared.seek_gen.store(1, Ordering::SeqCst);
        let retired = Arc::new(AtomicBool::new(false));
        let end = shared.active_now();
        let start = end - Duration::from_secs(13);
        let mut session = VideoSession::new(&stream, &shared, &retired, 1, 1, start + READY_TIMEOUT, false);
        session.note_preroll_progress(100, start + Duration::from_secs(1));
        assert_eq!(session.effective_deadline(), start + READY_TIMEOUT);
        session.note_preroll_progress(200, start + Duration::from_secs(4));
        session.note_preroll_progress(300, start + Duration::from_secs(8));
        assert_eq!(session.effective_deadline(), end, "long GOP outlives the original budget");

        for pts in [300, 100, 200] {
            session.note_preroll_progress(pts, end - Duration::from_secs(1));
        }
        session.note_preroll_progress(400, end);
        assert!(session.readiness_expired(), "reordered, duplicate or late pictures cannot revive a stall");

        shared.seek_gen.store(2, Ordering::SeqCst);
        assert!(!session.readiness_expired(), "a superseded timeout must not fail the new seek");
        session.new_producer_for_seek(2, end + Duration::from_secs(1), false, &shared);
        session.note_preroll_progress(0, end);
        session.note_preroll_progress(1, end);
        assert_eq!(session.effective_deadline(), end + READY_TIMEOUT, "backwards seek starts fresh");
    }

    #[test]
    fn software_seek_only_credits_timed_user_preroll_before_the_target() {
        let (stream, shared) = make_video_stream_and_shared(true);
        shared.set_paused(true);
        shared.seek_gen.store(1, Ordering::SeqCst);
        let now = shared.active_now();
        let deadline = now + Duration::from_secs(1);
        for (origin, cancelled) in [
            (SeekOrigin::User, false),
            (SeekOrigin::User, true),
            (SeekOrigin::InternalRecovery { deadline }, false),
        ] {
            *shared.active_seek.lock() = Some(Seek { generation: 1, target: 1.0, show_from: 1.0, origin });
            let retired = Arc::new(AtomicBool::new(false));
            let mut session = VideoSession::new(&stream, &shared, &retired, 1, 1, deadline, false);
            session.sw_decoder = Some(open_dummy_sw_decoder(&stream.params).unwrap());
            session.new_producer_for_software_fallback(&shared);
            session.mode = Some(VideoMode::Frames);
            session.frame_format = Some(stream.params.clone());
            let decode = |session: &mut VideoSession, pts| {
                let mut packet = make_keyframe_packet(0).packet;
                packet.pts = pts;
                session.frame_clock.note_duration(packet.duration);
                session.sw_decoder.as_mut().unwrap().send_packet(&packet).unwrap();
                assert!(session.drain_one_decoder_frame(&shared, &stream).unwrap());
            };
            decode(&mut session, Some(100));
            decode(&mut session, None);
            assert_eq!(session.effective_deadline(), deadline, "inferred time is not progress");
            retired.store(cancelled, Ordering::SeqCst);
            decode(&mut session, Some(500));
            assert!(session.retained_frame.is_none());
            let expected = if origin == SeekOrigin::User && !cancelled { now + READY_TIMEOUT } else { deadline };
            assert_eq!(session.effective_deadline(), expected);
            if !cancelled {
                decode(&mut session, Some(1000));
                assert_eq!(session.retained_frame.as_ref().unwrap().pts, Duration::from_secs(1));
                assert_eq!(session.effective_deadline(), expected);
                assert!(!session.first_picture_reported, "only the sink can signal readiness");
            }
        }
    }

    #[test]
    fn silent_deadline_rescue_tries_platform_software_before_rust_decoder() {
        let (stream, shared) = make_video_stream_and_shared(true);
        // Arm an already-expired recovery deadline for generation 0 so HW times out immediately.
        *shared.active_seek.lock() = Some(Seek {
            generation: 0,
            target: 0.0,
            show_from: 0.0,
            origin: SeekOrigin::InternalRecovery {
                deadline: Instant::now() - Duration::from_millis(20),
            },
        });

        let lane = Lane::new();
        let demux_cv = Arc::new(Condvar::new());
        let _consumer = Consumer::new(&lane, &demux_cv);
        lane.push(make_keyframe_packet(0));
        lane.push(make_keyframe_packet(33));
        lane.push_eof();

        let sink = MockPlatformSink::new(FailurePoint::SilentTimeout, false);
        let prefer_sw_calls = Arc::clone(&sink.prefer_sw_calls);
        let compressed = Arc::clone(&sink.compressed_transitions);
        let frames = Arc::clone(&sink.frames_transitions);

        let retired = Arc::new(AtomicBool::new(false));
        run_video_thread(stream, Box::new(sink), lane, demux_cv, Arc::clone(&shared), false, retired);

        assert!(!shared.failed.load(Ordering::SeqCst));
        assert_eq!(prefer_sw_calls.load(Ordering::SeqCst), 1);
        assert_eq!(rust_opens(), 0, "silent HW rescue must try platform SW before Rust decoder");
        assert_eq!(frames.lock().len(), 0);
        let list = compressed.lock();
        assert_eq!(list.len(), 2);
        assert!(!list[0].2);
        assert!(list[1].2);

        // Also verify a second silent rescue on the same session falls back to Rust `make_decoder`.
        let (stream2, shared2) = make_video_stream_and_shared(true);
        let retired2 = Arc::new(AtomicBool::new(false));
        let mut sink2 = MockPlatformSink::new(FailurePoint::SilentTimeout, false);
        let mut session = VideoSession::new(
            &stream2,
            &shared2,
            &retired2,
            0,
            1,
            Instant::now() + READY_TIMEOUT,
            true,
        );
        session.mode = Some(VideoMode::Compressed);
        assert!(session.rescue_silent_platform_decoder(&mut sink2, &shared2, &stream2));
        assert!(session.target_compressed);
        assert!(session.platform_sw_rescue_used);
        assert!(!session.software_rescue_used);
        assert!(session.sw_decoder.is_none());
        assert_eq!(rust_opens(), 0);

        session.mode = Some(VideoMode::Compressed);
        assert!(session.rescue_silent_platform_decoder(&mut sink2, &shared2, &stream2));
        assert!(!session.target_compressed);
        assert!(session.software_rescue_used);
        assert!(session.sw_decoder.is_some());
        assert_eq!(rust_opens(), 1);
    }

    /// Observe the public event that drives the desktop queue. Only the
    /// platform output is simulated; the player reads and drains an MP4.
    fn terminal_event(failure: FailurePoint) -> Event {
        struct BackendWithFault(Mutex<Option<MockPlatformSink>>);
        impl Backend for BackendWithFault {
            fn audio(&self) -> Box<dyn AudioSink> {
                crate::Headless::new().audio()
            }
            fn subtitles(&self) -> Box<dyn crate::backend::SubtitleSink> {
                crate::Headless::new().subtitles()
            }
            fn video(&self, _: Arc<dyn Clock>) -> Box<dyn VideoSink> {
                Box::new(self.0.lock().take().unwrap())
            }
        }

        let (mut stream, _) = make_video_stream_and_shared(false);
        // Length-prefixed HEVC input, one sync sample. The sink reports
        // an actual picture before it publishes the late failure.
        stream.params.extradata = vec![
            1, 1, 0x60, 0, 0, 0, 0, 0, 0, 0, 0, 0, 90, 0xf0, 0, 0xfc, 0xfd, 0xf8, 0xf8, 0, 0, 0x0f, 0,
        ];
        let path = std::env::temp_dir().join(format!("video-eof-{}-{failure:?}.mp4", std::process::id()));
        let file = std::fs::File::create_new(&path).unwrap();
        let mut mux = oxideav_mp4::muxer::open(Box::new(file), &[stream]).unwrap();
        mux.write_header().unwrap();
        let mut packet = make_keyframe_packet(0).packet;
        packet.data = vec![0, 0, 0, 3, 0x26, 0x01, 0xaf];
        mux.write_packet(&packet).unwrap();
        mux.write_trailer().unwrap();
        drop(mux);

        let mut ctx = RuntimeContext::new();
        oxideav_mp4::register(&mut ctx);
        let mut sink = MockPlatformSink::new(failure, false);
        sink.supports_prefer_sw = false;
        let packets = Arc::clone(&sink.pushed_packets);
        let frames = Arc::clone(&sink.frames_transitions);
        let (tx, rx) = std::sync::mpsc::channel();
        let player = Player::open(
            path.to_str().unwrap(),
            Arc::new(BackendWithFault(Mutex::new(Some(sink)))),
            Arc::new(ctx),
            PlayerOptions::default(),
            move |event| {
                if !matches!(event, Event::Changed) {
                    let _ = tx.send(event);
                }
            },
        );
        let result = rx.recv_timeout(READY_TIMEOUT + Duration::from_secs(5));
        let state = player.state();
        drop(player);
        std::fs::remove_file(path).unwrap();
        assert_eq!(packets.load(Ordering::SeqCst), 1, "{failure:?}: {state:?}");
        let event = result.expect("no terminal event");
        if matches!(event, Event::Ended) {
            assert!(state.ended && state.error.is_none() && !state.playing);
            assert!(frames.lock().is_empty(), "opened a decoder after EOF");
        }
        assert!(rx.try_recv().is_err(), "duplicate terminal event");
        event
    }

    #[test]
    fn decoder_fallback_at_eof_emits_ended() {
        for point in [
            FailurePoint::WhileFinishing,
            FailurePoint::OnFinish,
            FailurePoint::AfterFinish,
            FailurePoint::AfterInput,
        ] {
            match terminal_event(point) {
                Event::Ended => {}
                Event::Error(e) => panic!("{point:?}: {e}"),
                Event::Changed => unreachable!(),
            }
        }
    }

    #[test]
    fn fallback_on_inner_finish_transition_emits_ended() {
        match terminal_event(FailurePoint::OnSecondTransition) {
            Event::Ended => {}
            Event::Error(e) => panic!("{e}"),
            Event::Changed => unreachable!(),
        }
    }

    #[test]
    fn seek_during_audio_tail_gets_video_after_a_drain_failure() {
        for point in [FailurePoint::OnFinish, FailurePoint::AfterInput] {
            let (stream, shared) = make_video_stream_and_shared(false);
            let lane = Lane::new();
            let cv = Arc::new(Condvar::new());
            let _consumer = Consumer::new(&lane, &cv);
            let _video = Live::new(&shared, Pipe::Video);
            let audio = Live::new(&shared, Pipe::Audio);
            let mut sink = MockPlatformSink::new(point, false);
            sink.supports_prefer_sw = false;
            let packets = Arc::clone(&sink.pushed_packets);
            let (tx, parked) = std::sync::mpsc::channel();
            shared.transport.lock().tail_waiter = Some(tx);
            lane.push(make_keyframe_packet(0));
            let mut dependent = make_keyframe_packet(33);
            dependent.packet.flags.keyframe = false;
            lane.push(dependent);
            lane.push_eof();
            let video = Arc::clone(&shared);
            let input = Arc::clone(&lane);
            let worker = std::thread::spawn(move || {
                run_video_thread(stream, Box::new(sink), input, cv, video, false, Arc::new(AtomicBool::new(false)));
            });
            parked.recv_timeout(READY_TIMEOUT).expect("video retired before the seek");
            shared.request_seek(Duration::ZERO);
            lane.clear_for_seek(1);
            shared.demux_seeked(1);
            lane.push(make_keyframe_packet(0));
            lane.push_eof();
            drop(audio);
            worker.join().unwrap();
            assert!(!shared.failed.load(Ordering::SeqCst));
            assert!(shared.state.lock().error.is_none());
            let expected = if matches!(point, FailurePoint::AfterInput) { 2 } else { 3 };
            assert_eq!(packets.load(Ordering::SeqCst), expected, "{point:?}");
        }
    }

    #[test]
    fn replacing_audio_keeps_video_available_for_the_new_tracks_seek() {
        // set_active_streams runs after retirement and before the new audio
        // worker starts. Hold that gap until video either parks or exits.
        struct Selection {
            streams: Vec<StreamInfo>,
            begin: std::sync::mpsc::Sender<()>,
            settled: std::sync::mpsc::Receiver<()>,
        }
        impl Demuxer for Selection {
            fn format_name(&self) -> &str { "selection" }
            fn streams(&self) -> &[StreamInfo] { &self.streams }
            fn next_packet(&mut self) -> oxideav_core::Result<Packet> { unreachable!() }
            fn set_active_streams(&mut self, indices: &[u32]) {
                assert_eq!(indices, &[0, 2]);
                self.begin.send(()).unwrap();
                self.settled.recv_timeout(READY_TIMEOUT).unwrap();
            }
        }

        let (stream, shared) = make_video_stream_and_shared(false);
        let tb = stream.time_base;
        let audio = |index| StreamInfo {
            index, time_base: tb, duration: None, start_time: None,
            params: CodecParameters::audio(CodecId::new("ac3")),
        };
        let (begin, gap) = std::sync::mpsc::channel();
        let (tx, settled) = std::sync::mpsc::channel();
        let mut demuxer = Selection { streams: vec![stream, audio(1), audio(2)], begin, settled };
        let streams = demuxer.streams.clone();
        let lane = Lane::new();
        let cv = Arc::new(Condvar::new());
        let old = spawn_audio(&shared, audio(1), &lane, &cv, false, None);
        let mut run = Run {
            shared: &shared, demuxer: &mut demuxer, streams: &streams,
            options: &PlayerOptions::default(), video_lane: &Lane::new(),
            audio_lane: &lane, sub_lane: &Lane::new(), demux_cv: &cv,
            video_tb: tb, audio_tb: tb, sub_tb: tb, select_gen: 1,
            current_video: Some(0), current_audio: Some(1), current_subtitle: None,
            video_thread: None, audio_thread: old, sub_thread: None,
            replay: VecDeque::new(), subtitle_read_ahead: Vec::new(),
            last_non_audio: None, refresh_until: None,
        };
        let video = Arc::clone(&shared);
        let worker = std::thread::spawn(move || {
            gap.recv_timeout(READY_TIMEOUT).unwrap();
            video.transport.lock().tail_waiter = Some(tx.clone());
            let seek = video.wait_after_video_fallback(0, &AtomicBool::new(false));
            if !seek {
                tx.send(()).unwrap();
            }
            seek
        });
        *shared.wanted_audio.lock() = AudioChoice::Chosen(Some(2));
        apply_selection_switch(&mut run, &mut Vec::new());
        run.audio_thread.take().unwrap().retire(&shared, &lane);
        assert!(worker.join().unwrap(), "video exited between audio tracks");
        assert_eq!(shared.seek_gen.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn final_audio_drop_wakes_video_without_changing_the_clock() {
        let (_, shared) = make_video_stream_and_shared(false);
        let audio = Live::new(&shared, Pipe::Audio);
        shared.pipe_primed(Pipe::Audio, 0);
        let (tx, parked) = std::sync::mpsc::channel();
        shared.transport.lock().tail_waiter = Some(tx);
        let (done, ended) = std::sync::mpsc::channel();
        let video = Arc::clone(&shared);
        let worker = std::thread::spawn(move || {
            done.send(video.wait_after_video_fallback(0, &AtomicBool::new(false))).unwrap();
        });
        parked.recv_timeout(READY_TIMEOUT).unwrap();
        let running = shared.running();
        drop(audio);
        let result = ended.recv_timeout(Duration::from_secs(2));
        shared.wake_clock_waiters();
        worker.join().unwrap();
        assert_eq!(shared.running(), running);
        assert_eq!(result, Ok(false), "video missed the end of audio");
    }

    #[test]
    fn recovery_does_not_inherit_a_picture_from_a_previous_seek_or_partial_replay() {
        let (stream, shared) = make_video_stream_and_shared(true);
        let retired = Arc::new(AtomicBool::new(false));
        let mut session = VideoSession::new(
            &stream, &shared, &retired, 0, 1, Instant::now() + READY_TIMEOUT, true,
        );
        let mut sink = MockPlatformSink::new(FailurePoint::OnFinish, false);
        let lane = Lane::new();
        let cv = Condvar::new();
        let mut step = |phase, session: &mut VideoSession| {
            step_video_phase(
                phase, session, &mut sink, &lane, &cv, &stream, &shared, false, &retired, &mut false,
            )
        };
        session.first_picture_observed.store(true, Ordering::SeqCst);
        session.lane_eof = true;
        session.replay_queue.push_back(make_keyframe_packet(33));
        session.new_producer_for_platform_software_fallback(&shared);
        let VideoPhase::Feeding(f) = VideoPhase::feeding() else { unreachable!() };
        let next = step(VideoPhase::FlushPending(f.into_eof()), &mut session);
        assert!(matches!(next, PhaseStep::Continue(VideoPhase::Draining(_))));

        session.first_picture_observed.store(true, Ordering::SeqCst);
        shared.request_seek(Duration::ZERO);
        session.new_producer_for_seek(1, Instant::now() + READY_TIMEOUT, false, &shared);
        session.lane_eof = true;
        session.first_picture_reported = true; // Synthetic rebind priming, not a picture.
        let VideoPhase::Feeding(f) = VideoPhase::feeding() else { unreachable!() };
        let finish = VideoPhase::SinkFinish(f.into_eof().flush(None, None).into_sink_finish());
        assert!(matches!(step(finish, &mut session), PhaseStep::Return));
        assert!(shared.failed.load(Ordering::SeqCst));
    }

    #[test]
    fn fallback_before_a_new_keyframe_still_decodes_it() {
        let (stream, shared) = make_video_stream_and_shared(true);
        let lane = Lane::new();
        let cv = Arc::new(Condvar::new());
        let _consumer = Consumer::new(&lane, &cv);
        let sink = MockPlatformSink::new(FailurePoint::AfterInput, false);
        let packets = Arc::clone(&sink.pushed_packets);
        let transitions = Arc::clone(&sink.compressed_transitions);
        lane.push(make_keyframe_packet(0));
        lane.push(make_keyframe_packet(33));
        lane.push_eof();
        run_video_thread(stream, Box::new(sink), lane, cv, Arc::clone(&shared), false, Arc::new(AtomicBool::new(false)));
        assert!(!shared.failed.load(Ordering::SeqCst));
        assert_eq!(packets.load(Ordering::SeqCst), 2);
        assert_eq!(transitions.lock().len(), 2);
    }

    #[test]
    fn fatal_error_after_finish_still_stops_playback() {
        assert!(matches!(
            terminal_event(FailurePoint::FatalAfterFinish),
            Event::Error(e) if e.contains("fatal after drain")
        ));
    }

    #[test]
    fn sink_finish_fallback_triggers_recovery_seek_instead_of_feeding_at_eof() {
        struct EofFallbackSink {
            prefer_sw: bool,
            prefer_sw_calls: usize,
        }
        impl VideoSink for EofFallbackSink {
            fn output(&self) -> VideoOutput {
                VideoOutput { revision: 1, available: true }
            }
            fn prefer_software_decoder(&mut self, prefer: bool) -> bool {
                self.prefer_sw_calls += 1;
                self.prefer_sw = prefer;
                true
            }
            fn poll_transition(&mut self, _: &VideoRequest) -> Poll<Result<VideoMode, VideoError>> {
                Poll::Ready(Ok(VideoMode::Compressed))
            }
            fn push_packet(&mut self, _: ProducerId, _: &mut Option<Packet>, _: Duration, _: bool) -> Result<(), VideoError> {
                Ok(())
            }
            fn push_frame(&mut self, _: ProducerId, _: &mut Option<VideoFrame>, _: Duration) -> Result<(), VideoError> {
                Ok(())
            }
            fn present_from(&mut self, _: ProducerId, _: Duration) -> Result<(), VideoError> {
                Ok(())
            }
            fn set_playing(&mut self, _: ProducerId, _: bool) -> Result<(), VideoError> {
                Ok(())
            }
            fn frame_lead(&self) -> Duration {
                Duration::ZERO
            }
            fn poll_finish(&mut self, _: ProducerId) -> Poll<Result<(), VideoError>> {
                Poll::Ready(Err(VideoError::Sink(SinkError::Fallback("late EOF codec error".into()))))
            }
        }

        let (stream, shared) = make_video_stream_and_shared(true);
        let retired = Arc::new(AtomicBool::new(false));
        let lane = Lane::new();
        let demux_cv = Condvar::new();
        let mut starved = false;

        let mut sink = EofFallbackSink {
            prefer_sw: false,
            prefer_sw_calls: 0,
        };
        let mut session = VideoSession::new(
            &stream,
            &shared,
            &retired,
            0,
            1,
            Instant::now() + READY_TIMEOUT,
            true,
        );
        session.mode = Some(VideoMode::Compressed);
        session.presenting = PresentFrom::At(Duration::from_secs(12));

        let sink_finish = VideoPhase::feeding();
        let VideoPhase::Feeding(f) = sink_finish else { unreachable!() };
        let finish_phase = VideoPhase::SinkFinish(f.into_eof().flush(None, None).into_sink_finish());

        let step = step_video_phase(
            finish_phase,
            &mut session,
            &mut sink,
            &lane,
            &demux_cv,
            &stream,
            &shared,
            false,
            &retired,
            &mut starved,
        );

        assert!(
            matches!(step, PhaseStep::Continue(VideoPhase::SinkFinish(_))),
            "SinkFinish fallback must keep SinkFinish until pump services the recovery seek (never jump to Feeding at EOF)"
        );
        assert_eq!(sink.prefer_sw_calls, 1);
        assert!(sink.prefer_sw);
        assert!(session.platform_sw_rescue_used);
        assert!(session.target_compressed);
        assert_eq!(rust_opens(), 0);
        assert_eq!(shared.seek_gen.load(Ordering::SeqCst), 1);
        let seek_target = shared.seek_target.lock().expect("recovery seek must be scheduled");
        assert_eq!(seek_target.target, Duration::from_secs(12));
        assert!(matches!(seek_target.origin, SeekOrigin::InternalRecovery { .. }));
    }

    #[test]
    fn gop_cache_records_resets_and_clears_on_overflow() {
        let tb = TimeBase::new(1, 1_000);
        let mut cache = ActiveGopCache::new();
        let mut replay = VecDeque::new();
        assert!(!cache.drain_into_replay(&mut replay));

        // Non-keyframe before first keyframe is ignored.
        let mut p0 = make_keyframe_packet(0);
        p0.packet.flags.keyframe = false;
        cache.record(&p0, tb);
        assert!(!cache.drain_into_replay(&mut replay));

        // Keyframe + dependent frames are retained in decode order.
        let k1 = make_keyframe_packet(100);
        let mut p1 = make_keyframe_packet(133);
        p1.packet.flags.keyframe = false;
        let mut p2 = make_keyframe_packet(166);
        p2.packet.flags.keyframe = false;
        cache.record(&k1, tb);
        cache.record(&p1, tb);
        cache.record(&p2, tb);
        assert_eq!(cache.last_pts(), Some(Duration::from_millis(166)));
        assert!(cache.drain_into_replay(&mut replay));
        assert_eq!(replay.len(), 3);
        assert!(replay[0].packet.flags.keyframe);
        assert_eq!(replay[0].packet.pts, Some(100));
        assert_eq!(replay[2].packet.pts, Some(166));

        // Next keyframe starts a fresh GOP.
        let k2 = make_keyframe_packet(200);
        cache.record(&k2, tb);
        assert!(cache.drain_into_replay(&mut replay));
        assert_eq!(replay.len(), 1);
        assert_eq!(replay[0].packet.pts, Some(200));

        // Exceeding GOP_CACHE_MAX_PACKETS invalidates the cache until the next keyframe.
        for i in 1..=GOP_CACHE_MAX_PACKETS {
            let mut dep = make_keyframe_packet(200 + i as i64);
            dep.packet.flags.keyframe = false;
            cache.record(&dep, tb);
        }
        assert!(!cache.drain_into_replay(&mut replay));

        // Subsequent keyframe restores active caching.
        let k3 = make_keyframe_packet(5_000);
        cache.record(&k3, tb);
        assert!(cache.drain_into_replay(&mut replay));
        assert_eq!(replay.len(), 1);
        assert_eq!(replay[0].packet.pts, Some(5_000));
    }

    #[test]
    fn pip_surface_swap_replays_active_gop_without_recovery_seek_or_buffering() {
        struct PipSwapSink {
            available: Arc<AtomicBool>,
            revision: Arc<AtomicU64>,
            active_producer: Option<ProducerId>,
            bound_rev: u64,
            ready_cb: Option<PictureReady>,
            pushed: Arc<Mutex<Vec<(u64, Duration, bool)>>>,
            present_from_by_rev: Arc<Mutex<Vec<(u64, Duration)>>>,
            swapped: bool,
            shared: Arc<SharedState>,
        }

        impl VideoSink for PipSwapSink {
            fn output(&self) -> VideoOutput {
                VideoOutput {
                    available: self.available.load(Ordering::SeqCst),
                    revision: self.revision.load(Ordering::SeqCst),
                }
            }

            fn poll_transition(
                &mut self,
                request: &VideoRequest,
            ) -> Poll<Result<VideoMode, VideoError>> {
                if self.active_producer != Some(request.producer) {
                    self.active_producer = Some(request.producer);
                    self.bound_rev = request.output_revision;
                    if let VideoTarget::Compressed { ready, present_from, .. } = &request.target {
                        self.ready_cb = Some(ready.clone());
                        self.present_from_by_rev
                            .lock()
                            .push((request.output_revision, *present_from));
                    }
                }
                Poll::Ready(Ok(VideoMode::Compressed))
            }

            fn push_packet(
                &mut self,
                producer: ProducerId,
                packet: &mut Option<Packet>,
                pts: Duration,
                random_access: bool,
            ) -> Result<(), VideoError> {
                if self.active_producer != Some(producer) {
                    return Err(VideoError::Superseded);
                }
                let _ = packet.take();
                self.pushed.lock().push((self.bound_rev, pts, random_access));
                if let Some(ready) = &self.ready_cb {
                    ready.ready(pts);
                }
                // After two frames on rev 1, simulate an in-flight PiP surface swap (rev 1 -> 2)
                // while playback is actively running and mid-GOP (no future keyframes exist).
                if !self.swapped && self.bound_rev == 1 && pts >= Duration::from_millis(66) {
                    self.swapped = true;
                    self.shared.master.seek(Duration::from_millis(66), 0);
                    self.shared.master.set_running(true);
                    self.revision.store(2, Ordering::SeqCst);
                    self.shared.video_wake.store(true, Ordering::SeqCst);
                }
                Ok(())
            }

            fn push_frame(
                &mut self,
                _: ProducerId,
                frame: &mut Option<VideoFrame>,
                _: Duration,
            ) -> Result<(), VideoError> {
                let _ = frame.take();
                Ok(())
            }

            fn present_from(&mut self, _: ProducerId, start: Duration) -> Result<(), VideoError> {
                self.present_from_by_rev.lock().push((self.bound_rev, start));
                Ok(())
            }

            fn set_playing(&mut self, _: ProducerId, _: bool) -> Result<(), VideoError> {
                Ok(())
            }

            fn frame_lead(&self) -> Duration {
                Duration::ZERO
            }

            fn poll_finish(&mut self, producer: ProducerId) -> Poll<Result<(), VideoError>> {
                if self.active_producer == Some(producer) {
                    Poll::Ready(Ok(()))
                } else {
                    Poll::Ready(Err(VideoError::Superseded))
                }
            }
        }

        let (stream, shared) = make_video_stream_and_shared(false);
        // Drive the real transport state machine into active realtime playback
        // once the first picture reports ready (not paused, not buffering).
        let _live_video = Live::new(&shared, Pipe::Video);
        shared.master.seek(Duration::ZERO, 0);
        shared.demux_eof(true);
        shared.pipelines_started();

        let lane = Lane::new();
        let demux_cv = Arc::new(Condvar::new());
        let _consumer = Consumer::new(&lane, &demux_cv);
        // Single long GOP: keyframe at 0ms, then ONLY dependent P-frames through 166ms.
        lane.push(make_keyframe_packet(0));
        for ms in [33, 66, 100, 133, 166] {
            let mut dep = make_keyframe_packet(ms);
            dep.packet.flags.keyframe = false;
            lane.push(dep);
        }
        lane.push_eof();

        let pushed = Arc::new(Mutex::new(Vec::new()));
        let present_from_by_rev = Arc::new(Mutex::new(Vec::new()));
        let sink = PipSwapSink {
            available: Arc::new(AtomicBool::new(true)),
            revision: Arc::new(AtomicU64::new(1)),
            active_producer: None,
            bound_rev: 0,
            ready_cb: None,
            pushed: Arc::clone(&pushed),
            present_from_by_rev: Arc::clone(&present_from_by_rev),
            swapped: false,
            shared: Arc::clone(&shared),
        };

        let retired = Arc::new(AtomicBool::new(false));
        run_video_thread(
            stream,
            Box::new(sink),
            lane,
            demux_cv,
            Arc::clone(&shared),
            true,
            retired,
        );

        assert!(!shared.failed.load(Ordering::SeqCst));
        assert_eq!(
            shared.seek_gen.load(Ordering::SeqCst),
            0,
            "active PiP surface swap must not trigger a recovery seek"
        );
        assert!(
            shared.seek_target.lock().is_none(),
            "active PiP surface swap must not schedule seek_target"
        );
        assert!(
            !shared.state.lock().buffering,
            "active PiP surface swap must not set buffering=true"
        );

        let rev2_packets: Vec<(Duration, bool)> = pushed
            .lock()
            .iter()
            .filter(|(rev, _, _)| *rev == 2)
            .map(|(_, pts, rap)| (*pts, *rap))
            .collect();
        assert!(
            rev2_packets.len() >= 6,
            "replacement surface must replay active GOP and decode remaining P-frames: {rev2_packets:?}"
        );
        assert_eq!(
            rev2_packets[0],
            (Duration::ZERO, true),
            "first packet on replacement surface must be replayed GOP keyframe"
        );
        assert_eq!(
            rev2_packets.last(),
            Some(&(Duration::from_millis(166), false)),
            "replacement surface must continue decoding through stream end"
        );
        assert!(
            present_from_by_rev
                .lock()
                .iter()
                .any(|(rev, pf)| *rev == 2 && *pf >= Duration::from_millis(66)),
            "replacement surface must receive present_from >= playback position"
        );
    }

    #[test]
    fn pip_rapid_background_audio_pulse_rebinds_without_recovery_seek() {
        struct PulseSink {
            available: Arc<AtomicBool>,
            revision: Arc<AtomicU64>,
            active_producer: Option<ProducerId>,
            bound_rev: u64,
            ready_cb: Option<PictureReady>,
            pushed: Arc<Mutex<Vec<(u64, Duration, bool)>>>,
            pulsed: bool,
            shared: Arc<SharedState>,
        }

        impl VideoSink for PulseSink {
            fn output(&self) -> VideoOutput {
                VideoOutput {
                    available: self.available.load(Ordering::SeqCst),
                    revision: self.revision.load(Ordering::SeqCst),
                }
            }

            fn poll_transition(
                &mut self,
                request: &VideoRequest,
            ) -> Poll<Result<VideoMode, VideoError>> {
                if self.active_producer != Some(request.producer) {
                    self.active_producer = Some(request.producer);
                    self.bound_rev = request.output_revision;
                    if let VideoTarget::Compressed { ready, .. } = &request.target {
                        self.ready_cb = Some(ready.clone());
                    }
                }
                Poll::Ready(Ok(VideoMode::Compressed))
            }

            fn push_packet(
                &mut self,
                producer: ProducerId,
                packet: &mut Option<Packet>,
                pts: Duration,
                random_access: bool,
            ) -> Result<(), VideoError> {
                if self.active_producer != Some(producer) {
                    return Err(VideoError::Superseded);
                }
                let _ = packet.take();
                self.pushed.lock().push((self.bound_rev, pts, random_access));
                if let Some(ready) = &self.ready_cb {
                    ready.ready(pts);
                }
                // Simulate the exact Android SurfaceView PiP race: `set_background_audio(true)` ->
                // `retireSurface` -> `registerSurface` -> `set_background_audio(false)` all completing
                // before `video_pump` reaches the top of its loop!
                if !self.pulsed && self.bound_rev == 1 && pts >= Duration::from_millis(33) {
                    self.pulsed = true;
                    self.shared.background_audio.store(true, Ordering::SeqCst);
                    self.shared.background_audio_epoch.fetch_add(1, Ordering::SeqCst);
                    self.available.store(false, Ordering::SeqCst);
                    self.revision.store(2, Ordering::SeqCst);
                    self.revision.store(3, Ordering::SeqCst);
                    self.available.store(true, Ordering::SeqCst);
                    self.shared.background_audio.store(false, Ordering::SeqCst);
                    self.shared.video_wake.store(true, Ordering::SeqCst);
                }
                Ok(())
            }

            fn push_frame(
                &mut self,
                _: ProducerId,
                frame: &mut Option<VideoFrame>,
                _: Duration,
            ) -> Result<(), VideoError> {
                let _ = frame.take();
                Ok(())
            }

            fn present_from(&mut self, _: ProducerId, _: Duration) -> Result<(), VideoError> {
                Ok(())
            }

            fn set_playing(&mut self, _: ProducerId, _: bool) -> Result<(), VideoError> {
                Ok(())
            }

            fn frame_lead(&self) -> Duration {
                Duration::ZERO
            }

            fn poll_finish(&mut self, producer: ProducerId) -> Poll<Result<(), VideoError>> {
                if self.active_producer == Some(producer) {
                    Poll::Ready(Ok(()))
                } else {
                    Poll::Ready(Err(VideoError::Superseded))
                }
            }
        }

        let (stream, shared) = make_video_stream_and_shared(false);
        let lane = Lane::new();
        let demux_cv = Arc::new(Condvar::new());
        let _consumer = Consumer::new(&lane, &demux_cv);
        lane.push(make_keyframe_packet(0));
        for ms in [33, 66, 100] {
            let mut dep = make_keyframe_packet(ms);
            dep.packet.flags.keyframe = false;
            lane.push(dep);
        }
        lane.push_eof();

        let pushed = Arc::new(Mutex::new(Vec::new()));
        let sink = PulseSink {
            available: Arc::new(AtomicBool::new(true)),
            revision: Arc::new(AtomicU64::new(1)),
            active_producer: None,
            bound_rev: 0,
            ready_cb: None,
            pushed: Arc::clone(&pushed),
            pulsed: false,
            shared: Arc::clone(&shared),
        };

        let retired = Arc::new(AtomicBool::new(false));
        run_video_thread(
            stream,
            Box::new(sink),
            lane,
            demux_cv,
            Arc::clone(&shared),
            false,
            retired,
        );

        assert!(!shared.failed.load(Ordering::SeqCst));
        assert_eq!(
            shared.seek_gen.load(Ordering::SeqCst),
            0,
            "rapid background_audio true->false pulse must not trigger a recovery seek"
        );
        assert!(shared.seek_target.lock().is_none());

        let rev3_packets: Vec<(Duration, bool)> = pushed
            .lock()
            .iter()
            .filter(|(rev, _, _)| *rev == 3)
            .map(|(_, pts, rap)| (*pts, *rap))
            .collect();
        assert_eq!(
            rev3_packets.first(),
            Some(&(Duration::ZERO, true)),
            "replacement surface after pulse must replay cached GOP from keyframe: {rev3_packets:?}"
        );
        assert_eq!(
            rev3_packets.last(),
            Some(&(Duration::from_millis(100), false)),
            "replacement surface must finish decoding remaining frames in GOP: {rev3_packets:?}"
        );
    }

    // --- Seek previews: the pictures a user seek shows on its way to the target. ---

    /// The least time between two previews of one seek.
    const SEEK_PREVIEW_REFRESH: Duration = Duration::from_millis(500);

    /// A picture whose bytes are its time, so every picture has its own MD5.
    fn timed_picture(pts: Option<i64>, (width, height): (u32, u32)) -> VideoFrame {
        let tag = (pts.unwrap_or(0) / 10) as u8;
        let luma = (width * height) as usize;
        let chroma = luma / 4;
        VideoFrame {
            pts,
            planes: vec![
                VideoPlane { stride: width as usize, data: vec![tag; luma] },
                VideoPlane { stride: (width / 2) as usize, data: vec![tag; chroma] },
                VideoPlane { stride: (width / 2) as usize, data: vec![tag; chroma] },
            ],
        }
    }

    /// One picture per packet, in the order fed.
    struct TimedPictureDecoder {
        id: CodecId,
        size: (u32, u32),
        pending: Option<VideoFrame>,
    }

    impl Decoder for TimedPictureDecoder {
        fn codec_id(&self) -> &CodecId {
            &self.id
        }

        fn send_packet(&mut self, packet: &Packet) -> oxideav_core::Result<()> {
            self.pending = Some(timed_picture(packet.pts, self.size));
            Ok(())
        }

        fn receive_frame(&mut self) -> oxideav_core::Result<Frame> {
            self.pending.take().map(Frame::Video).ok_or(oxideav_core::Error::NeedMore)
        }

        fn output_video_dimensions(&self) -> Option<(u32, u32)> {
            Some(self.size)
        }

        fn output_pixel_format(&self) -> Option<PixelFormat> {
            Some(PixelFormat::Yuv420P)
        }

        fn flush(&mut self) -> oxideav_core::Result<()> {
            self.pending = None;
            Ok(())
        }
    }

    /// What a sink put on screen, in order.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Shown {
        Preview(ProducerId, Duration),
        Picture(ProducerId, Duration),
    }

    #[derive(Default)]
    struct SeekPreviewLog {
        shown: Vec<Shown>,
        present_from: Vec<Duration>,
        /// What `push_preview` answers instead of showing the picture.
        refuse: Option<fn() -> VideoError>,
        refused: usize,
    }

    impl SeekPreviewLog {
        fn previews(&self) -> Vec<Duration> {
            self.shown
                .iter()
                .filter_map(|shown| match shown {
                    Shown::Preview(_, pts) => Some(*pts),
                    Shown::Picture(..) => None,
                })
                .collect()
        }

        fn pictures(&self) -> Vec<Duration> {
            self.shown
                .iter()
                .filter_map(|shown| match shown {
                    Shown::Picture(_, pts) => Some(*pts),
                    Shown::Preview(..) => None,
                })
                .collect()
        }
    }

    /// A frame sink that shows every picture at once and logs it.
    struct SeekPreviewSink {
        log: Arc<Mutex<SeekPreviewLog>>,
        producer: Option<ProducerId>,
        ready: Option<PictureReady>,
    }

    impl VideoSink for SeekPreviewSink {
        fn output(&self) -> VideoOutput {
            VideoOutput { revision: 1, available: true }
        }

        fn poll_transition(&mut self, request: &VideoRequest) -> Poll<Result<VideoMode, VideoError>> {
            let VideoTarget::Frames { ready, .. } = &request.target else {
                return Poll::Ready(Err(VideoError::Unsupported));
            };
            self.producer = Some(request.producer);
            self.ready = Some(ready.clone());
            Poll::Ready(Ok(VideoMode::Frames))
        }

        fn push_packet(&mut self, _: ProducerId, _: &mut Option<Packet>, _: Duration, _: bool) -> Result<(), VideoError> {
            Err(VideoError::Unsupported)
        }

        fn push_frame(&mut self, producer: ProducerId, frame: &mut Option<VideoFrame>, pts: Duration) -> Result<(), VideoError> {
            if self.producer != Some(producer) {
                return Err(VideoError::Superseded);
            }
            assert!(frame.take().is_some(), "a picture comes with its frame");
            self.log.lock().shown.push(Shown::Picture(producer, pts));
            if let Some(ready) = &self.ready {
                ready.ready(pts);
            }
            Ok(())
        }

        fn push_preview(&mut self, producer: ProducerId, frame: &mut Option<VideoFrame>, pts: Duration) -> Result<(), VideoError> {
            if self.producer != Some(producer) {
                return Err(VideoError::Superseded);
            }
            let mut log = self.log.lock();
            if let Some(refuse) = log.refuse {
                log.refused += 1;
                return Err(refuse());
            }
            assert!(frame.take().is_some(), "a preview comes with its frame");
            log.shown.push(Shown::Preview(producer, pts));
            Ok(())
        }

        fn present_from(&mut self, _: ProducerId, start: Duration) -> Result<(), VideoError> {
            self.log.lock().present_from.push(start);
            Ok(())
        }

        fn set_playing(&mut self, _: ProducerId, _: bool) -> Result<(), VideoError> {
            Ok(())
        }

        fn frame_lead(&self) -> Duration {
            Duration::ZERO
        }

        fn poll_finish(&mut self, _: ProducerId) -> Poll<Result<(), VideoError>> {
            Poll::Ready(Ok(()))
        }
    }

    fn seek_preview_packet(pts_ms: i64, keyframe: bool) -> QueuedPacket {
        let mut queued = make_keyframe_packet(pts_ms);
        queued.packet.flags.keyframe = keyframe;
        queued
    }

    /// The time the engine gives a picture of `pts_ms`.
    fn picture_time(pts_ms: i64) -> Duration {
        Duration::from_secs_f64(TimeBase::new(1, 1_000).seconds_of(pts_ms))
    }

    /// A software video session and a sink, driven one pump round at a
    /// time the way `run_video_thread` drives them.
    struct SeekPreviewRig {
        stream: StreamInfo,
        shared: Arc<SharedState>,
        retired: Arc<AtomicBool>,
        session: VideoSession,
        sink: Box<dyn VideoSink>,
        lane: Arc<Lane>,
        demux_cv: Condvar,
        /// The size of the decoder's pictures; the stream announces 2x2.
        picture_size: (u32, u32),
        _live: Live,
    }

    impl SeekPreviewRig {
        fn new(sink: Box<dyn VideoSink>, output_revision: u64) -> SeekPreviewRig {
            let (stream, shared) = make_video_stream_and_shared(false);
            let live = Live::new(&shared, Pipe::Video);
            let retired = Arc::new(AtomicBool::new(false));
            let deadline = shared.active_now() + READY_TIMEOUT;
            let session = VideoSession::new(&stream, &shared, &retired, 0, output_revision, deadline, false);
            SeekPreviewRig {
                stream,
                shared,
                retired,
                session,
                sink,
                lane: Lane::new(),
                demux_cv: Condvar::new(),
                picture_size: (2, 2),
                _live: live,
            }
        }

        fn recording() -> (SeekPreviewRig, Arc<Mutex<SeekPreviewLog>>) {
            let log = Arc::new(Mutex::new(SeekPreviewLog::default()));
            let sink = SeekPreviewSink { log: Arc::clone(&log), producer: None, ready: None };
            (SeekPreviewRig::new(Box::new(sink), 1), log)
        }

        fn decoder(&self) -> Box<dyn Decoder> {
            Box::new(TimedPictureDecoder { id: CodecId::new("h265"), size: self.picture_size, pending: None })
        }

        /// The pump's control plane: a format change, the sink's
        /// transition, the picture the sink reported.
        fn service(&mut self) {
            if let Some(params) = self.session.pending_format_change.take() {
                self.session.new_producer_for_format_change(params, &self.shared);
            }
            if self.session.mode.is_none() {
                match self.sink.poll_transition(&self.session.request) {
                    Poll::Ready(Ok(mode)) => {
                        self.session.mode = Some(mode);
                        self.session.frame_format = Some((*self.session.params).clone());
                    }
                    _ => panic!("the sink refused the transition"),
                }
            }
            self.session.observe_readiness(&self.shared);
        }

        /// Playback from the start, without a seek.
        fn start(&mut self) {
            self.session.sw_decoder = Some(self.decoder());
            self.service();
        }

        /// The demuxer applies the newest seek request.
        fn demux_seek(&mut self, to_ms: u64, origin: SeekOrigin) {
            let to = Duration::from_millis(to_ms).as_secs_f64();
            let generation = self.shared.seek_gen.load(Ordering::SeqCst);
            *self.shared.active_seek.lock() = Some(Seek { generation, target: to, show_from: to, origin });
            self.shared.demux_seeked(generation);
            self.shared.demux_eof(true);
        }

        /// The pump sees the newest seek: a new producer and a new decoder.
        fn accept_seek(&mut self) {
            let generation = self.shared.seek_gen.load(Ordering::SeqCst);
            let deadline = self.shared.active_now() + READY_TIMEOUT;
            self.session.new_producer_for_seek(generation, deadline, false, &self.shared);
            self.session.sw_decoder = Some(self.decoder());
            self.service();
        }

        /// A seek, as the player, the demuxer and the pump apply it.
        fn seek(&mut self, to_ms: u64, origin: SeekOrigin) {
            self.shared.request_seek(Duration::from_millis(to_ms));
            self.demux_seek(to_ms, origin);
            self.accept_seek();
        }

        /// Decodes one packet. A picture to play stays in the session.
        fn feed(&mut self, packet: QueuedPacket) {
            self.session.retained_packet = Some(packet);
            let mut starved = false;
            let phase = std::mem::replace(&mut self.session.phase, VideoPhase::feeding());
            match step_video_phase(
                phase,
                &mut self.session,
                &mut *self.sink,
                &self.lane,
                &self.demux_cv,
                &self.stream,
                &self.shared,
                false,
                &self.retired,
                &mut starved,
            ) {
                PhaseStep::Continue(next) => self.session.phase = next,
                _ => panic!("the video pipeline stopped"),
            }
        }

        /// One pump round for one packet: decodes it and plays its picture.
        fn step(&mut self, packet: QueuedPacket) {
            self.feed(packet);
            self.service();
            if self.session.retained_frame.is_some() {
                let played =
                    self.session.try_present_retained_frame(&mut *self.sink, &self.shared, false, &self.retired);
                assert!(matches!(played, PresentOutcome::Admitted));
                assert!(self.session.retained_frame.is_none());
            }
            self.service();
        }
    }

    #[test]
    fn seek_preview_shows_the_first_picture_and_keeps_the_asked_position() {
        let (mut rig, log) = SeekPreviewRig::recording();
        let target = Duration::from_secs(1);
        rig.seek(1_000, SeekOrigin::User);
        let producer = rig.session.producer;

        rig.step(seek_preview_packet(0, true));
        assert_eq!(log.lock().shown, [Shown::Preview(producer, Duration::ZERO)], "the keyframe shows at once");

        for ms in [100, 200, 300] {
            rig.step(seek_preview_packet(ms, false));
            let log = log.lock();
            assert!(log.pictures().is_empty(), "nothing before the target is played");
            assert!(log.present_from.is_empty(), "a preview never moves where the video shows from");
            assert_eq!(rig.shared.state.lock().position, target, "the app still reads the asked position");
            assert_eq!(rig.shared.master.now(), Some(target), "the clock holds the target");
            assert!(!rig.shared.running(), "a preview never starts the clock");
        }
    }

    #[test]
    fn seek_preview_does_not_start_sound_or_close_the_seek() {
        let (mut rig, log) = SeekPreviewRig::recording();
        rig.seek(1_000, SeekOrigin::User);
        let producer = rig.session.producer;
        let generation = rig.session.seek_generation;

        rig.step(seek_preview_packet(0, true));
        rig.step(seek_preview_packet(500, false));
        assert_eq!(log.lock().shown.first(), Some(&Shown::Preview(producer, Duration::ZERO)));
        assert!(
            !rig.session.first_picture_observed.load(Ordering::SeqCst),
            "a preview is not the seek's picture"
        );
        assert!(!rig.session.first_picture_reported);
        assert!(rig.session.shown_seek < generation, "a preview does not close the seek");
        assert!(!rig.shared.running(), "the hold waits for the target's picture");

        rig.step(seek_preview_packet(1_000, false));
        assert_eq!(log.lock().shown.last(), Some(&Shown::Picture(producer, picture_time(1_000))));
        assert_eq!(log.lock().pictures(), [picture_time(1_000)], "the target's picture goes the usual way, once");
        assert!(rig.session.first_picture_reported);
        assert_eq!(rig.session.shown_seek, generation);
        assert!(rig.shared.running(), "sound and the clock start with the exact picture");

        rig.step(seek_preview_packet(1_033, false));
        let log = log.lock();
        assert_eq!(log.pictures(), [picture_time(1_000), picture_time(1_033)]);
        let played = log.shown.iter().position(|shown| matches!(shown, Shown::Picture(..))).unwrap();
        assert!(
            log.shown[played..].iter().all(|shown| matches!(shown, Shown::Picture(..))),
            "no preview after the seek's picture: {:?}",
            log.shown
        );
    }

    #[test]
    fn seek_preview_stays_out_of_the_headless_capture_of_played_pictures() {
        let headless = crate::Headless::new();
        let sink = headless.video(Arc::new(MasterClock::new()));
        let mut rig = SeekPreviewRig::new(sink, 0);
        rig.seek(1_000, SeekOrigin::User);
        for (ms, keyframe) in [(0, true), (500, false), (1_000, false), (1_033, false)] {
            rig.step(seek_preview_packet(ms, keyframe));
        }

        let capture = headless.capture();
        let video = &capture.video[0];
        let md5_of = |ms: i64| {
            let packed = crate::headless::pack_frame(&timed_picture(Some(ms), (2, 2)), PixelFormat::Yuv420P, 2, 2);
            format!("{:x}", md5::compute(packed))
        };
        assert_eq!(video.pts, [picture_time(1_000), picture_time(1_033)], "a preview is not a played picture");
        assert_eq!(video.frame_md5, [md5_of(1_000), md5_of(1_033)], "the seek's picture is the exact one");
        assert_eq!(video.shown_at.len(), 2);
        assert_eq!(
            video.previews.first().map(|preview| preview.0),
            Some(Duration::ZERO),
            "the keyframe was previewed"
        );
        assert!(video.previews.iter().all(|preview| preview.0 < picture_time(1_000)));
        assert!(
            video.previews.iter().all(|preview| preview.1 <= video.shown_at[0]),
            "previews come before the seek's picture"
        );
    }

    #[test]
    fn seek_preview_follows_the_newest_seek_and_its_producer() {
        let (mut rig, log) = SeekPreviewRig::recording();
        rig.seek(1_000, SeekOrigin::User);
        let first = rig.session.producer;
        rig.step(seek_preview_packet(0, true));
        assert_eq!(log.lock().shown, [Shown::Preview(first, Duration::ZERO)]);

        // The user seeks again. Until the pipeline starts over, pictures of
        // the first seek still decode; none of them may show, however much
        // time has passed since the last preview.
        rig.shared.request_seek(Duration::from_secs(3));
        std::thread::sleep(SEEK_PREVIEW_REFRESH + Duration::from_millis(20));
        rig.step(seek_preview_packet(500, false));
        assert_eq!(log.lock().shown.len(), 1, "the older seek shows nothing more");

        rig.demux_seek(3_000, SeekOrigin::User);
        rig.accept_seek();
        let second = rig.session.producer;
        assert_ne!(first, second);
        rig.step(seek_preview_packet(2_000, true));
        assert_eq!(
            log.lock().shown,
            [Shown::Preview(first, Duration::ZERO), Shown::Preview(second, picture_time(2_000))],
            "the new seek shows its own first picture at once"
        );
    }

    #[test]
    fn seek_preview_held_for_an_older_seek_is_dropped_by_a_newer_seek() {
        let (mut rig, log) = SeekPreviewRig::recording();
        // The first picture has a new format: its preview waits for the sink.
        rig.picture_size = (4, 4);
        rig.seek(1_000, SeekOrigin::User);
        rig.feed(seek_preview_packet(0, true));
        assert!(rig.session.pending_format_change.is_some());
        assert!(log.lock().shown.is_empty());

        rig.seek(3_000, SeekOrigin::User);
        let second = rig.session.producer;
        rig.step(seek_preview_packet(2_000, true));
        rig.step(seek_preview_packet(2_100, false));
        let log = log.lock();
        assert_eq!(log.previews().first(), Some(&picture_time(2_000)), "the newer seek shows its own picture");
        assert!(
            log.shown.iter().all(
                |shown| matches!(shown, Shown::Preview(producer, pts) if producer.0 >= second.0 && *pts >= picture_time(2_000))
            ),
            "nothing of the older seek shows: {:?}",
            log.shown
        );
    }

    #[test]
    fn seek_preview_is_never_farther_from_the_target_than_the_picture_on_screen() {
        let (mut rig, log) = SeekPreviewRig::recording();
        rig.start();
        let old = rig.session.producer;
        rig.step(seek_preview_packet(2_000, true));

        // A seek to just past the picture on screen decodes from a keyframe
        // far before it: going back there first would be a step away.
        rig.seek(2_500, SeekOrigin::User);
        let new = rig.session.producer;
        rig.step(seek_preview_packet(0, true));
        rig.step(seek_preview_packet(1_900, false));
        assert_eq!(
            log.lock().shown,
            [Shown::Picture(old, picture_time(2_000))],
            "the picture on screen is nearer the target"
        );

        rig.step(seek_preview_packet(2_200, false));
        rig.step(seek_preview_packet(2_500, false));
        assert_eq!(
            log.lock().shown[1..],
            [Shown::Preview(new, picture_time(2_200)), Shown::Picture(new, picture_time(2_500))],
            "the first picture nearer the target shows at once"
        );
    }

    #[test]
    fn seek_preview_waits_for_the_sink_to_take_a_new_picture_format() {
        let (mut rig, log) = SeekPreviewRig::recording();
        rig.picture_size = (4, 4);
        rig.seek(1_000, SeekOrigin::User);
        let before = rig.session.producer;
        rig.step(seek_preview_packet(0, true));
        assert!(log.lock().shown.is_empty(), "the sink is not set up for this picture yet");
        let after = rig.session.producer;
        assert_ne!(before, after, "the new format has its own producer");

        rig.step(seek_preview_packet(100, false));
        assert_eq!(log.lock().shown.first(), Some(&Shown::Preview(after, Duration::ZERO)));
        assert!(log.lock().pictures().is_empty());
        assert!(!rig.session.first_picture_reported);
    }

    #[test]
    fn seek_preview_is_only_for_a_user_seek_that_decodes_towards_its_target() {
        let played = |pictures: &[i64], producer: ProducerId| -> Vec<Shown> {
            pictures.iter().map(|&ms| Shown::Picture(producer, picture_time(ms))).collect()
        };

        // An internal recovery seek.
        let (mut rig, log) = SeekPreviewRig::recording();
        let deadline = rig.shared.active_now() + READY_TIMEOUT;
        rig.seek(1_000, SeekOrigin::InternalRecovery { deadline });
        for (ms, keyframe) in [(0, true), (500, false), (1_000, false)] {
            rig.step(seek_preview_packet(ms, keyframe));
        }
        assert_eq!(log.lock().shown, played(&[1_000], rig.session.producer), "internal recovery");

        // The first decoded picture is the seek's own.
        let (mut rig, log) = SeekPreviewRig::recording();
        rig.seek(1_000, SeekOrigin::User);
        for (ms, keyframe) in [(1_000, true), (1_033, false)] {
            rig.step(seek_preview_packet(ms, keyframe));
        }
        assert_eq!(log.lock().shown, played(&[1_000, 1_033], rig.session.producer), "a seek to a keyframe");

        // The pictures replay the cached GOP on a new surface.
        let (mut rig, log) = SeekPreviewRig::recording();
        rig.seek(1_000, SeekOrigin::User);
        rig.session.replay_present_from = Some(Duration::from_millis(900));
        for (ms, keyframe) in [(0, true), (500, false), (1_000, false)] {
            rig.step(seek_preview_packet(ms, keyframe));
        }
        assert_eq!(log.lock().shown, played(&[1_000], rig.session.producer), "GOP replay");

        // The decode starts at a picture that predicts from pictures before
        // it (an HEVC trailing picture, marked as a keyframe): what follows
        // may be damaged until the target.
        let (mut rig, log) = SeekPreviewRig::recording();
        rig.seek(1_000, SeekOrigin::User);
        let mut dependent = seek_preview_packet(0, true);
        dependent.packet.data = vec![0, 0, 1, 0x02, 0x01, 0x00];
        rig.step(dependent);
        for ms in [500, 1_000] {
            rig.step(seek_preview_packet(ms, false));
        }
        assert_eq!(log.lock().shown, played(&[1_000], rig.session.producer), "a dependent start");

        // Startup: no seek at all. A user seek on the same playback then
        // does show its first picture.
        let (mut rig, log) = SeekPreviewRig::recording();
        rig.start();
        let startup = rig.session.producer;
        for (ms, keyframe) in [(0, true), (33, false)] {
            rig.step(seek_preview_packet(ms, keyframe));
        }
        assert_eq!(log.lock().shown, played(&[0, 33], startup), "startup");
        rig.seek(5_000, SeekOrigin::User);
        rig.step(seek_preview_packet(4_000, true));
        assert_eq!(log.lock().shown.last(), Some(&Shown::Preview(rig.session.producer, picture_time(4_000))));
    }

    #[test]
    fn seek_preview_the_sink_refuses_costs_only_the_preview() {
        let refusals: [fn() -> VideoError; 5] = [
            || VideoError::Sink(SinkError::WouldBlock),
            || VideoError::Sink(SinkError::Unavailable),
            || VideoError::Sink(SinkError::Fatal("preview failed".into())),
            || VideoError::Superseded,
            || VideoError::Unsupported,
        ];
        for refuse in refusals {
            let (mut rig, log) = SeekPreviewRig::recording();
            log.lock().refuse = Some(refuse);
            rig.seek(1_000, SeekOrigin::User);
            let producer = rig.session.producer;

            rig.step(seek_preview_packet(0, true));
            assert_eq!(log.lock().refused, 1, "the first picture is offered once: {}", refuse());
            assert!(log.lock().shown.is_empty());
            assert!(
                rig.session.retained_frame.is_none() && rig.session.retained_packet.is_none(),
                "the decode does not wait for the sink"
            );

            rig.step(seek_preview_packet(500, false));
            rig.step(seek_preview_packet(1_000, false));
            assert!(!rig.shared.failed.load(Ordering::SeqCst), "a preview's error is not the playback's");
            assert_eq!(log.lock().shown, [Shown::Picture(producer, picture_time(1_000))]);
            assert!(rig.shared.running(), "the seek ends with its own picture");
        }
    }

    #[test]
    fn seek_preview_refreshes_slowly_and_never_goes_back() {
        let (mut rig, log) = SeekPreviewRig::recording();
        let began = Instant::now();
        rig.seek(10_000, SeekOrigin::User);
        let producer = rig.session.producer;
        rig.step(seek_preview_packet(1_000, true));
        for ms in (1_033..1_700).step_by(33) {
            rig.step(seek_preview_packet(ms, false));
        }
        let quick = log.lock().previews();
        assert_eq!(quick.first(), Some(&picture_time(1_000)));
        assert!(
            SEEK_PREVIEW_REFRESH * (quick.len() as u32 - 1) <= began.elapsed(),
            "at most one more preview per interval: {quick:?}"
        );

        std::thread::sleep(SEEK_PREVIEW_REFRESH + Duration::from_millis(20));
        // A picture that shows before one already previewed, then a later one.
        rig.step(seek_preview_packet(900, false));
        rig.step(seek_preview_packet(2_000, false));
        let log = log.lock();
        let previews = log.previews();
        assert_eq!(
            previews.last(),
            Some(&picture_time(2_000)),
            "a later picture replaces the preview once the interval has passed"
        );
        assert!(previews.windows(2).all(|pair| pair[0] < pair[1]), "previews never go back: {previews:?}");
        assert!(log.shown.iter().all(|shown| matches!(shown, Shown::Preview(p, _) if *p == producer)));
        assert!(!rig.session.first_picture_reported);
    }

    #[test]
    fn seek_preview_is_never_followed_by_a_picture_from_before_the_seek() {
        let (mut rig, log) = SeekPreviewRig::recording();
        rig.start();
        let old = rig.session.producer;
        rig.step(seek_preview_packet(0, true));
        rig.step(seek_preview_packet(33, false));
        // Decoded at the old position, not played yet.
        rig.feed(seek_preview_packet(66, false));
        assert!(rig.session.retained_frame.is_some());

        rig.seek(5_000, SeekOrigin::User);
        let new = rig.session.producer;
        for (ms, keyframe) in [(4_000, true), (4_500, false), (5_000, false), (5_033, false)] {
            rig.step(seek_preview_packet(ms, keyframe));
        }
        let log = log.lock();
        let preview = log
            .shown
            .iter()
            .position(|shown| matches!(shown, Shown::Preview(..)))
            .expect("the seek shows a preview");
        assert_eq!(
            log.shown[..preview],
            [Shown::Picture(old, Duration::ZERO), Shown::Picture(old, picture_time(33))]
        );
        assert_eq!(log.shown[preview], Shown::Preview(new, picture_time(4_000)));
        assert!(
            log.shown[preview..].iter().all(|shown| match shown {
                Shown::Preview(producer, pts) | Shown::Picture(producer, pts) =>
                    *producer == new && *pts >= picture_time(4_000),
            }),
            "only the new position shows after its preview: {:?}",
            log.shown
        );
        assert_eq!(log.pictures()[2..], [picture_time(5_000), picture_time(5_033)]);
    }

    #[test]
    fn fel_software_composer_bounds_pending_rpu_and_el_queues() {
        struct SilentElDecoder(CodecId);
        impl Decoder for SilentElDecoder {
            fn codec_id(&self) -> &CodecId {
                &self.0
            }
            fn send_packet(&mut self, _packet: &Packet) -> oxideav_core::Result<()> {
                Ok(())
            }
            fn receive_frame(&mut self) -> oxideav_core::Result<Frame> {
                Err(oxideav_core::Error::NeedMore)
            }
            fn flush(&mut self) -> oxideav_core::Result<()> {
                Ok(())
            }
        }

        struct BurstElDecoder {
            id: CodecId,
            next_pts: i64,
        }
        impl Decoder for BurstElDecoder {
            fn codec_id(&self) -> &CodecId {
                &self.id
            }
            fn send_packet(&mut self, _packet: &Packet) -> oxideav_core::Result<()> {
                Ok(())
            }
            fn receive_frame(&mut self) -> oxideav_core::Result<Frame> {
                if self.next_pts >= 200 {
                    return Err(oxideav_core::Error::NeedMore);
                }
                let pts = self.next_pts;
                self.next_pts += 1;
                let vf = VideoFrame {
                    pts: Some(pts),
                    planes: vec![
                        VideoPlane { stride: 4, data: vec![0; 8] },
                        VideoPlane { stride: 2, data: vec![0; 2] },
                        VideoPlane { stride: 2, data: vec![0; 2] },
                    ],
                };
                Ok(Frame::Video(vf))
            }
            fn flush(&mut self) -> oxideav_core::Result<()> {
                Ok(())
            }
        }

        let rpu = crate::headers::dovi_rpu::tests::synthetic_p7_fel_rpu();
        let rpu_nal = rpu.encode_hevc_unspec62_nal();
        let bl_nal = [0x26u8, 0x01, 0xAF, 0x12, 0x34];
        let mut payload = Vec::new();
        for nal in [bl_nal.as_slice(), rpu_nal.as_slice()] {
            payload.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            payload.extend_from_slice(nal);
        }

        // Case 1: RPU keeps arriving while EL produces zero frames.
        let mut composer = FelSoftwareComposer {
            el_decoder: Box::new(SilentElDecoder(CodecId::new("h265"))),
            framing: crate::headers::codec::Framing::LengthPrefixed(4),
            pending_el: VecDeque::new(),
            pending_rpu: VecDeque::new(),
            el_dims: None,
        };
        for i in 0..200i64 {
            let mut pkt = Packet::new(0, TimeBase::new(1, 24), payload.clone());
            pkt.pts = Some(i);
            let _ = composer.feed_stdl_packet(&pkt);
            let bl = VideoFrame {
                pts: Some(i),
                planes: vec![
                    VideoPlane { stride: 8, data: vec![0; 32] },
                    VideoPlane { stride: 4, data: vec![0; 8] },
                    VideoPlane { stride: 4, data: vec![0; 8] },
                ],
            };
            assert!(composer.compose_if_ready(&bl, 4, 4).is_none());
        }
        assert!(
            composer.pending_rpu.len() <= 32,
            "pending_rpu grew unbounded to {}",
            composer.pending_rpu.len()
        );

        // Case 2: EL emits frames without BL consuming them.
        let mut composer_el = FelSoftwareComposer {
            el_decoder: Box::new(BurstElDecoder {
                id: CodecId::new("h265"),
                next_pts: 0,
            }),
            framing: crate::headers::codec::Framing::LengthPrefixed(4),
            pending_el: VecDeque::new(),
            pending_rpu: VecDeque::new(),
            el_dims: None,
        };
        composer_el.drain_el();
        assert!(
            composer_el.pending_el.len() <= 32,
            "pending_el grew unbounded to {}",
            composer_el.pending_el.len()
        );
    }

    #[test]
    fn fel_software_composer_rpu_cap_evicts_and_composes_12bit() {
        struct SilentElDecoder(CodecId);
        impl Decoder for SilentElDecoder {
            fn codec_id(&self) -> &CodecId {
                &self.0
            }
            fn send_packet(&mut self, _packet: &Packet) -> oxideav_core::Result<()> {
                Ok(())
            }
            fn receive_frame(&mut self) -> oxideav_core::Result<Frame> {
                Err(oxideav_core::Error::NeedMore)
            }
            fn flush(&mut self) -> oxideav_core::Result<()> {
                Ok(())
            }
        }

        // `vdr_bit_depth_minus8 = 4` -> 12-bit reconstruction output.
        let rpu = crate::headers::dovi_rpu::tests::synthetic_p7_fel_rpu();
        let rpu_nal = rpu.encode_hevc_unspec62_nal();
        let bl_nal = [0x26u8, 0x01, 0xAF, 0x12, 0x34];
        let mut payload = Vec::new();
        for nal in [bl_nal.as_slice(), rpu_nal.as_slice()] {
            payload.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            payload.extend_from_slice(nal);
        }

        let mut composer = FelSoftwareComposer {
            el_decoder: Box::new(SilentElDecoder(CodecId::new("h265"))),
            framing: crate::headers::codec::Framing::LengthPrefixed(4),
            pending_el: VecDeque::new(),
            pending_rpu: VecDeque::new(),
            el_dims: None,
        };

        // A burst of RPUs WITHOUT a matching BL must cap `pending_rpu` and
        // evict the oldest: with the cap removed this would hold all 40.
        for i in 0..40i64 {
            let mut pkt = Packet::new(0, TimeBase::new(1, 24), payload.clone());
            pkt.pts = Some(i);
            let _ = composer.feed_stdl_packet(&pkt);
        }
        assert_eq!(
            composer.pending_rpu.len(),
            MAX_FEL_PENDING,
            "RPU queue must cap at {}",
            MAX_FEL_PENDING
        );
        assert_eq!(
            composer.pending_rpu.front().and_then(|(p, _)| *p),
            Some(8),
            "oldest RPUs must be evicted"
        );
        assert_eq!(
            composer.pending_rpu.back().and_then(|(p, _)| *p),
            Some(39),
            "newest RPU must be retained"
        );

        // The newest retained RPU composes with a matching BL + EL to 12-bit
        // output (samples MSB-aligned into 16 bits).
        let bl_sample = 512u16; // 10-bit mid-gray, non-zero so the 12-bit check is not vacuous.
        let bl_luma: Vec<u8> = (0..16).flat_map(|_| bl_sample.to_le_bytes()).collect();
        let bl_chroma: Vec<u8> = (0..4).flat_map(|_| bl_sample.to_le_bytes()).collect();
        let bl = VideoFrame {
            pts: Some(39),
            planes: vec![
                VideoPlane { stride: 8, data: bl_luma },
                VideoPlane { stride: 4, data: bl_chroma.clone() },
                VideoPlane { stride: 4, data: bl_chroma },
            ],
        };
        composer.pending_el.push_back(VideoFrame {
            pts: Some(39),
            planes: vec![
                VideoPlane { stride: 4, data: vec![0; 8] },
                VideoPlane { stride: 2, data: vec![0; 2] },
                VideoPlane { stride: 2, data: vec![0; 2] },
            ],
        });
        let out = composer.compose_if_ready(&bl, 4, 4).expect("newest matching pair must compose");
        let mut nonzero = false;
        for plane in &out.planes {
            for chunk in plane.data.chunks_exact(2) {
                let v = u16::from_le_bytes([chunk[0], chunk[1]]);
                assert!(
                    v & 0xF == 0 && v <= 0xFFF0,
                    "12-bit MSB-aligned output expected, got {v:#06x}"
                );
                nonzero |= v != 0;
            }
        }
        assert!(nonzero, "reconstruction must produce non-zero samples");

        // A BL with a matching EL but no RPU at its PTS must not compose: the
        // RPU is looked up by PTS, so a mismatched RPU must reject even when
        // the EL matches (proving the `rpu?` step, not a missing EL).
        composer.pending_el.push_back(VideoFrame {
            pts: Some(7),
            planes: vec![
                VideoPlane { stride: 4, data: vec![0; 8] },
                VideoPlane { stride: 2, data: vec![0; 2] },
                VideoPlane { stride: 2, data: vec![0; 2] },
            ],
        });
        let mismatched = VideoFrame { pts: Some(7), ..bl };
        assert!(
            composer.compose_if_ready(&mismatched, 4, 4).is_none(),
            "a matching EL with a mismatched RPU must not compose"
        );
    }

    #[test]
    fn write_pcm_reopens_and_recovers_when_active_sink_reports_missing_stream() {
        struct MissingStreamOnceSink {
            clock: Arc<dyn Clock>,
            reopened: usize,
            written_frames: usize,
            stream_missing: bool,
        }
        impl AudioSink for MissingStreamOnceSink {
            fn open(&mut self, _: u32, _: ChannelLayout) -> Result<(), SinkError> {
                self.reopened += 1;
                self.stream_missing = false;
                Ok(())
            }
            fn open_pcm(
                &mut self,
                _: u32,
                _: ChannelLayout,
                _: PcmFormat,
                _: AudioOutputMode,
            ) -> Result<(), SinkError> {
                self.reopened += 1;
                self.stream_missing = false;
                Ok(())
            }
            fn write(&mut self, _: &[f32], _: Duration) -> Result<usize, SinkError> {
                Ok(0)
            }
            fn write_pcm(&mut self, pcm: PcmSlice<'_>, _: Duration) -> Result<usize, SinkError> {
                if self.stream_missing {
                    return Err(crate::android_audio_policy::missing_pcm_stream_error(false));
                }
                let frames = pcm.frames();
                self.written_frames += frames;
                Ok(frames)
            }
            fn play(&mut self) {}
            fn pause(&mut self) {}
            fn flush(&mut self) {}
            fn clock(&self) -> Arc<dyn Clock> {
                Arc::clone(&self.clock)
            }
        }

        let shared = smoothness_tests::test_shared();
        let retired = AtomicBool::new(false);
        let mut written = Written::default();
        let mut sink = MissingStreamOnceSink {
            clock: Arc::new(MasterClock::new()),
            reopened: 0,
            written_frames: 0,
            stream_missing: true,
        };
        let bytes = vec![0u8; 480 * 2 * 4];
        let slice = PcmSlice {
            format: PcmFormat::F32,
            channels: 2,
            data: &bytes,
        };
        let ok = write_pcm(
            &mut sink,
            &shared,
            slice,
            ChannelLayout::Stereo,
            48_000,
            Duration::ZERO,
            0,
            false,
            &mut written,
            &retired,
        );
        assert!(matches!(ok, PcmOutcome::Written), "write_pcm must recover after reopening missing active stream");
        assert_eq!(sink.reopened, 1, "engine must invoke open_pcm instead of spinning");
        assert_eq!(sink.written_frames, 480, "full PCM slice must be written after reopen");
    }
}

/// Seeks through `do_seek` and `skips_before_target` on real encodes
/// (FFmpeg encodes the fixtures, as for `entry`'s tests).
#[cfg(test)]
mod entry_seek_tests {
    use super::platform_sw_fallback_tests::make_video_stream_and_shared;
    use super::*;
    use oxideav_core::{Decoder, Frame, MediaType, Packet, StreamInfo};
    use std::sync::atomic::AtomicUsize;

    /// A demuxer over a file that counts its reads, takes as long over each
    /// packet as a source delivering `kbps` would, and requests a newer
    /// seek or a stop at a given read.
    struct SeekSource {
        inner: Box<dyn Demuxer>,
        reads: Arc<AtomicUsize>,
        kbps: Option<u64>,
        newer_seek_at: Option<usize>,
        stop_at: Option<usize>,
        shared: Arc<SharedState>,
    }

    impl Demuxer for SeekSource {
        fn format_name(&self) -> &str {
            self.inner.format_name()
        }
        fn streams(&self) -> &[StreamInfo] {
            self.inner.streams()
        }
        fn next_packet(&mut self) -> oxideav_core::Result<Packet> {
            let read = self.reads.fetch_add(1, Ordering::SeqCst) + 1;
            if self.newer_seek_at == Some(read) {
                self.shared.request_seek(Duration::from_millis(100));
            }
            if self.stop_at == Some(read) {
                self.shared.stopped.store(true, Ordering::SeqCst);
            }
            let packet = self.inner.next_packet();
            if let (Some(kbps), Ok(packet)) = (self.kbps, &packet) {
                std::thread::sleep(Duration::from_micros(packet.data.len() as u64 * 8_000 / kbps));
            }
            packet
        }
        fn set_active_streams(&mut self, indices: &[u32]) {
            self.inner.set_active_streams(indices)
        }
        fn seek_to(&mut self, stream_index: u32, pts: i64) -> oxideav_core::Result<i64> {
            self.inner.seek_to(stream_index, pts)
        }
        fn packet_metadata(&self) -> PacketMetadata {
            self.inner.packet_metadata()
        }
    }

    fn open_file(path: &std::path::Path) -> Box<dyn Demuxer> {
        let ctx = codecs::context();
        let format = refcheck::probe_container(&ctx, path).unwrap();
        let file = Box::new(std::fs::File::open(path).unwrap());
        ctx.containers.open_demuxer(&format, file, &ctx.codecs).unwrap()
    }

    fn video_stream(demuxer: &dyn Demuxer) -> StreamInfo {
        demuxer.streams().iter().find(|s| s.params.media_type == MediaType::Video).unwrap().clone()
    }

    /// Runs `do_seek` to `millis` on `source` with the video decoded in
    /// software or not, then hands `rest` the run (its replay holding what
    /// the seek read): the seek's generation and the reads inside
    /// `do_seek`, and what `rest` returns.
    fn seek_file<R>(
        source: &mut SeekSource,
        software: bool,
        millis: u64,
        rest: impl FnOnce(&mut Run<'_>, u64, usize) -> R,
    ) -> R {
        let shared = Arc::clone(&source.shared);
        shared.software_video.store(software, Ordering::SeqCst);
        let streams = source.inner.streams().to_vec();
        let stream = video_stream(source.inner.as_ref());
        let cv = Arc::new(Condvar::new());
        let (video_lane, audio_lane, sub_lane) = (Lane::new(), Lane::new(), Lane::new());
        let options = PlayerOptions::default();
        shared.request_seek(Duration::from_millis(millis));
        let generation = shared.seek_gen.load(Ordering::SeqCst);
        let reads = Arc::clone(&source.reads);
        let mut run = Run {
            shared: &shared,
            demuxer: source,
            streams: &streams,
            options: &options,
            video_lane: &video_lane,
            audio_lane: &audio_lane,
            sub_lane: &sub_lane,
            demux_cv: &cv,
            video_tb: stream.time_base,
            audio_tb: stream.time_base,
            sub_tb: stream.time_base,
            select_gen: 1,
            current_video: Some(stream.index),
            current_audio: None,
            current_subtitle: None,
            video_thread: None,
            audio_thread: None,
            sub_thread: None,
            replay: VecDeque::new(),
            subtitle_read_ahead: Vec::new(),
            last_non_audio: None,
            refresh_until: None,
        };
        let mut eof = false;
        do_seek(&mut run, SeekTarget { target: Duration::from_millis(millis), origin: SeekOrigin::User }, generation, &mut eof);
        let read = reads.load(Ordering::SeqCst);
        rest(&mut run, generation, read)
    }

    /// The video packets the video lane gets after a seek, from its first
    /// random-access one: the replay, then the rest of the file.
    fn video_from_landing(run: &mut Run<'_>, video: u32) -> Vec<Packet> {
        let mut packets = Vec::new();
        let mut landed = false;
        let mut take = |packet: Packet, keyframe: bool| {
            landed |= packet.stream_index == video && keyframe;
            if landed && packet.stream_index == video {
                packets.push(packet);
            }
        };
        for read in run.replay.drain(..) {
            if let Ok(Ok(q)) = read {
                let keyframe = q.packet.flags.keyframe || q.metadata.container_keyframe;
                take(q.packet, keyframe);
            }
        }
        while let Ok(packet) = run.demuxer.next_packet() {
            let keyframe = packet.flags.keyframe || run.demuxer.packet_metadata().container_keyframe;
            take(packet, keyframe);
        }
        packets
    }

    /// The pictures a decode of `packets` that leaves out the ones
    /// `skip` names shows, by pts, as MD5.
    fn shown_md5(stream: &StreamInfo, packets: &[Packet], mut skip: impl FnMut(&Packet) -> bool) -> std::collections::HashMap<Option<i64>, String> {
        let ctx = codecs::context();
        let mut decoder = ctx.codecs.first_decoder(&stream.params).unwrap();
        let mut pictures = std::collections::HashMap::new();
        let mut drain = |decoder: &mut dyn Decoder| loop {
            match decoder.receive_frame() {
                Ok(Frame::Video(f)) => {
                    pictures.insert(f.pts, refcheck::md5_hex(&refcheck::pack(&f, &[(320, 240), (160, 120), (160, 120)])));
                }
                Ok(_) => {}
                Err(oxideav_core::Error::NeedMore | oxideav_core::Error::Eof) => break,
                Err(e) => panic!("receive: {e}"),
            }
        };
        for packet in packets {
            if !skip(packet) {
                decoder.send_packet(packet).unwrap();
                drain(decoder.as_mut());
            }
        }
        decoder.flush().unwrap();
        drain(decoder.as_mut());
        pictures
    }

    /// A seek the video pipeline decodes in software leaves undecoded the
    /// packets before its target that the pictures it shows do not predict
    /// from (`skips_before_target`), more than the non-reference rule
    /// alone, and shows every picture from its target on bit-exact. With a
    /// platform decoder the seek reads nothing ahead, and a newer seek or a
    /// stop ends the read-ahead at once.
    #[test]
    fn a_software_seek_decodes_only_what_its_pictures_predict_from() {
        let path = std::env::temp_dir().join(format!("peartube_engine_seek_{}.mkv", std::process::id()));
        let status = std::process::Command::new(refcheck::system_ffmpeg())
            .args(["-nostdin", "-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=size=320x240:rate=25:duration=12",
                "-pix_fmt", "yuv420p", "-c:v", "libx265", "-preset", "medium", "-x265-params",
                "log-level=error:keyint=300:min-keyint=300:scenecut=0:bframes=4:b-pyramid=1:ref=1"])
            .arg(&path)
            .status()
            .unwrap();
        assert!(status.success(), "encode");
        let source = |shared: &Arc<SharedState>, newer_seek_at, stop_at| SeekSource {
            inner: open_file(&path),
            reads: Arc::new(AtomicUsize::new(0)),
            kbps: None,
            newer_seek_at,
            stop_at,
            shared: Arc::clone(shared),
        };
        let mut file = open_file(&path);
        let stream = video_stream(file.as_ref());
        let mut all = Vec::new();
        while let Ok(packet) = file.next_packet() {
            if packet.stream_index == stream.index {
                all.push(packet);
            }
        }
        let reference = shown_md5(&stream, &all, |_| false);
        assert_eq!(reference.len(), 300, "complete decode");

        let (_, shared) = make_video_stream_and_shared(false);
        let (generation, read, packets) =
            seek_file(&mut source(&shared, None, None), true, 10_000, |run, generation, read| {
                (generation, read, video_from_landing(run, stream.index))
            });
        let show_from = shared.active_seek.lock().unwrap().show_from;
        let before = |p: &Packet| p.pts.is_some_and(|pts| stream.time_base.seconds_of(pts) < show_from);
        let mut non_reference = entry::NonReference::default();
        let mut skipped = 0;
        let shown = shown_md5(&stream, &packets, |p| {
            let skip = skips_before_target(&shared, &stream, p, generation - 1, &mut non_reference);
            skipped += usize::from(skip);
            skip
        });
        let mut non_reference = entry::NonReference::default();
        let rule = packets.iter().filter(|p| before(p) && non_reference.check(&stream.params, &p.data)).count();
        assert!(read > 1, "the seek read ahead: {read} reads");
        assert!(skipped > rule, "{skipped} packets skipped, the non-reference rule {rule}");
        let mut wanted = 0;
        for (pts, md5) in &reference {
            if pts.is_some_and(|pts| stream.time_base.seconds_of(pts) >= show_from) {
                wanted += 1;
                assert_eq!(shown.get(pts), Some(md5), "picture at pts {pts:?}");
            }
        }
        assert_eq!(wanted, 50, "pictures from the target on");

        let (_, shared) = make_video_stream_and_shared(false);
        let read = seek_file(&mut source(&shared, None, None), false, 10_000, |_, _, read| read);
        assert!(read <= 1, "platform decode: {read} reads");
        for (newer_seek_at, stop_at) in [(Some(8), None), (None, Some(8))] {
            let (_, shared) = make_video_stream_and_shared(false);
            let read = seek_file(&mut source(&shared, newer_seek_at, stop_at), true, 10_000, |_, _, read| read);
            assert_eq!(read, 8, "newer seek at {newer_seek_at:?}, stop at {stop_at:?}");
        }
        std::fs::remove_file(&path).expect("remove temp fixture");
    }

    /// Time from a seek's request to its first picture out of the software
    /// decoder (the preview) and to its target picture, the source
    /// delivering `$SEEK_LATENCY_KBPS` (default 8000) kbit/s and the
    /// decoder on its own thread as the video pipeline's. Fixtures
    /// `av1.mkv`, `hevc.mkv` and `hevc_ref1.mkv`, those present, in
    /// `$SEEK_LATENCY_FIXTURES`, targets at 25, 50 and 100 % of a
    /// `$SEEK_LATENCY_GOP` (default 240) picture GOP at 25 fps; run with
    /// `--release --ignored`.
    #[test]
    #[ignore]
    fn seek_latency_on_a_throttled_source() {
        let dir = std::path::PathBuf::from(std::env::var("SEEK_LATENCY_FIXTURES").unwrap());
        let kbps: u64 = std::env::var("SEEK_LATENCY_KBPS").map_or(8000, |k| k.parse().unwrap());
        let gop: u64 = std::env::var("SEEK_LATENCY_GOP").map_or(240, |g| g.parse().unwrap());
        for name in ["av1.mkv", "hevc.mkv", "hevc_ref1.mkv"] {
            let path = dir.join(name);
            if !path.exists() {
                continue;
            }
            for percent in [25, 50, 100] {
                let millis = (gop * percent / 100 - 1) * 40;
                let (_, shared) = make_video_stream_and_shared(false);
                let mut source = SeekSource {
                    inner: open_file(&path),
                    reads: Arc::new(AtomicUsize::new(0)),
                    kbps: Some(kbps),
                    newer_seek_at: None,
                    stop_at: None,
                    shared: Arc::clone(&shared),
                };
                let stream = video_stream(source.inner.as_ref());
                let start = Instant::now();
                let (in_seek, seek_ms, preview, target, decoded) = seek_file(&mut source, true, millis, |run, generation, read| {
                    let seek_ms = start.elapsed().as_secs_f64() * 1000.0;
                    let (tx, rx) = std::sync::mpsc::channel::<Packet>();
                    let done = Arc::new(AtomicBool::new(false));
                    let decoder = {
                        let (shared, stream, done) = (Arc::clone(run.shared), stream.clone(), Arc::clone(&done));
                        std::thread::spawn(move || {
                            let ctx = codecs::context();
                            let mut decoder = ctx.codecs.first_decoder(&stream.params).unwrap();
                            let mut non_reference = entry::NonReference::default();
                            let show_from = shared.active_seek.lock().unwrap().show_from;
                            let (mut preview, mut decoded) = (None, 0);
                            for packet in rx {
                                if skips_before_target(&shared, &stream, &packet, generation - 1, &mut non_reference) {
                                    continue;
                                }
                                decoder.send_packet(&packet).unwrap();
                                decoded += 1;
                                while let Ok(frame) = decoder.receive_frame() {
                                    let Frame::Video(f) = frame else { continue };
                                    let at = start.elapsed().as_secs_f64() * 1000.0;
                                    preview.get_or_insert(at);
                                    if f.pts.is_some_and(|pts| stream.time_base.seconds_of(pts) >= show_from) {
                                        done.store(true, Ordering::SeqCst);
                                        return (preview, Some(at), decoded);
                                    }
                                }
                            }
                            (preview, None, decoded)
                        })
                    };
                    let mut landed = false;
                    let mut send = |packet: Packet, keyframe: bool| {
                        landed |= packet.stream_index == stream.index && keyframe;
                        if !landed || packet.stream_index != stream.index {
                            return true;
                        }
                        tx.send(packet).is_ok()
                    };
                    for read in run.replay.drain(..) {
                        if let Ok(Ok(q)) = read {
                            let keyframe = q.packet.flags.keyframe || q.metadata.container_keyframe;
                            if !send(q.packet, keyframe) {
                                break;
                            }
                        }
                    }
                    while !done.load(Ordering::SeqCst) {
                        let Ok(packet) = run.demuxer.next_packet() else { break };
                        let keyframe = packet.flags.keyframe || run.demuxer.packet_metadata().container_keyframe;
                        if !send(packet, keyframe) {
                            break;
                        }
                    }
                    drop(send);
                    drop(tx);
                    let (preview, target, decoded) = decoder.join().unwrap();
                    (read, seek_ms, preview, target, decoded)
                });
                let ms = |t: Option<f64>| t.map_or("none".to_string(), |t| format!("{t:.0}"));
                println!(
                    "{name} target {percent}% of GOP at {kbps} kbit/s: reads in do_seek {in_seek}, do_seek {seek_ms:.0} ms, preview {} ms, target {} ms, packets decoded {decoded}",
                    ms(preview),
                    ms(target)
                );
            }
        }
    }
}
