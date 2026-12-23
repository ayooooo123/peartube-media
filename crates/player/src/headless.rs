//! The headless backend, for tests. Every sink records what it got
//! ([`Capture`]). Audio plays into a simulated sound card whose clock leads
//! the playback like a real device's; video frames are shown when the
//! engine hands them over, which it does when they are due on that clock.

use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::task::Poll;
use std::time::Duration;

use parking_lot::{Mutex, MutexGuard};

use oxideav_core::{Packet, PixelFormat, VideoFrame};

use crate::backend::{
    AudioOutputMode, AudioSink, Backend, Clock, PcmFormat, PcmSlice, ProducerId, SinkError,
    SubtitleImage, SubtitleSink, VideoControl, VideoError, VideoMode, VideoOutput, VideoRequest,
    VideoSink, VideoTarget,
};
use crate::clock::current_monotonic_ns;

pub struct Headless {
    inner: Arc<CaptureStore>,
    /// The clock of the playback being captured; subtitle shows are stamped
    /// with it.
    clock: Arc<Mutex<Option<Arc<dyn Clock>>>>,
}

pub struct Capture {
    pub video: Vec<VideoCapture>,
    pub audio: Vec<AudioCapture>,
    pub subtitles: Vec<SubtitleCapture>,
}

#[derive(Clone, Debug)]
pub struct VideoCapture {
    pub stream: u32,
    pub codec: String,
    pub pixel_format: PixelFormat,
    pub width: u32,
    pub height: u32,
    pub frame_md5: Vec<String>,
    pub pts: Vec<Duration>,
    /// When each frame was shown: CLOCK_MONOTONIC nanoseconds, one per entry
    /// of `pts`. The engine hands a frame over when it is due on the clock,
    /// and this sink shows it at once.
    pub shown_at: Vec<i64>,
    /// One entry per `VideoSink::flush` (the engine flushes on a seek): how
    /// many frames had been captured by then.
    pub flushes: Vec<usize>,
    /// One entry per seek preview (`VideoSink::push_preview`): its pts and
    /// when it was shown (CLOCK_MONOTONIC nanoseconds). A preview is not a
    /// frame of the playback: `frame_md5`, `pts` and `shown_at` hold none.
    pub previews: Vec<(Duration, i64)>,
}

#[derive(Clone, Debug)]
pub struct AudioCapture {
    pub stream: u32,
    pub codec: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub pcm: Vec<f32>,
    /// Bit-exact interleaved little-endian PCM bytes in [`Self::sample_format`],
    /// untouched by any `f32` conversion.
    pub exact_pcm: Vec<u8>,
    pub sample_format: Option<PcmFormat>,
    pub channel_layout: Option<oxideav_core::ChannelLayout>,
    /// Compressed packets captured when `Headless::set_passthrough_capture(true)` is enabled.
    pub compressed_packets: Vec<Vec<u8>>,
    /// One entry per accepted `AudioSink::write`: the pts the engine gave
    /// it and where its samples start in `pcm` (interleaved sample index).
    pub writes: Vec<(Duration, usize)>,
    /// One entry per `AudioSink::flush` (the engine flushes on a seek): how
    /// many writes had been captured by then.
    pub flushes: Vec<usize>,
    /// When the samples were heard (realtime playback): runs of continuous
    /// playback, each `(start, end, at)`: the device played `pcm[start..end]`
    /// (interleaved sample indices) from CLOCK_MONOTONIC `at` nanoseconds on,
    /// `device_rate` frames a second. Samples in no run were never heard
    /// (flushed by a seek, or still queued when the playback ended).
    pub played: Vec<(usize, usize, i64)>,
    /// Frames a second the simulated device plays: the sample rate times its
    /// speed (`Headless::set_audio_speed`).
    pub device_rate: f64,
}

#[derive(Clone, Debug)]
pub struct SubtitleCapture {
    pub stream: u32,
    pub codec: String,
    pub shows: Vec<(Duration, usize)>,
}

struct HeadlessInner {
    realtime: bool,
    /// How fast the simulated audio device plays, relative to its sample
    /// rate.
    audio_speed: f64,
    passthrough_capture: bool,
    /// Frames hashed after each video start or flush; later ones record an
    /// empty `frame_md5`. `None` hashes every frame.
    md5_limit: Option<usize>,
    video: Vec<VideoCapture>,
    audio: Vec<AudioCapture>,
    subtitles: Vec<SubtitleCapture>,
    active_video_stream: Option<u32>,
    active_video_codec: Option<String>,
    active_audio_stream: Option<u32>,
    active_audio_codec: Option<String>,
    active_subtitle_stream: Option<u32>,
    active_subtitle_codec: Option<String>,
}

impl HeadlessInner {
    fn active_audio(&mut self) -> Option<&mut AudioCapture> {
        let stream = self.active_audio_stream.unwrap_or(0);
        self.audio.iter_mut().find(|a| a.stream == stream)
    }
}

/// Capture readers may copy substantial histories. Video polling never waits
/// for that copy; releasing any capture guard wakes registered video waiters.
struct CaptureStore {
    data: Mutex<HeadlessInner>,
    waiters: Mutex<Vec<Weak<dyn VideoControl>>>,
}

impl CaptureStore {
    fn new(data: HeadlessInner) -> Self {
        Self { data: Mutex::new(data), waiters: Mutex::new(Vec::new()) }
    }

    fn lock(&self) -> CaptureGuard<'_> {
        CaptureGuard { store: self, guard: Some(self.data.lock()) }
    }

    fn try_video(&self, control: &Arc<dyn VideoControl>) -> Option<CaptureGuard<'_>> {
        if let Some(guard) = self.data.try_lock() {
            return Some(CaptureGuard { store: self, guard: Some(guard) });
        }
        let weak = Arc::downgrade(control);
        let mut waiters = self.waiters.lock();
        waiters.retain(|waiter| waiter.strong_count() != 0);
        if !waiters.iter().any(|waiter| Weak::ptr_eq(waiter, &weak)) {
            waiters.push(weak);
        }
        // Register before retrying so release between the first attempt and
        // registration cannot leave a Pending operation without a wake.
        let guard = self.data.try_lock();
        drop(waiters);
        guard.map(|guard| CaptureGuard { store: self, guard: Some(guard) })
    }
}

struct CaptureGuard<'a> {
    store: &'a CaptureStore,
    guard: Option<MutexGuard<'a, HeadlessInner>>,
}

impl std::ops::Deref for CaptureGuard<'_> {
    type Target = HeadlessInner;
    fn deref(&self) -> &HeadlessInner { self.guard.as_ref().unwrap() }
}

impl std::ops::DerefMut for CaptureGuard<'_> {
    fn deref_mut(&mut self) -> &mut HeadlessInner { self.guard.as_mut().unwrap() }
}

impl Drop for CaptureGuard<'_> {
    fn drop(&mut self) {
        drop(self.guard.take());
        let pending = std::mem::take(&mut *self.store.waiters.lock());
        for waiter in pending {
            if let Some(control) = waiter.upgrade() { control.wake(); }
        }
    }
}

/// How much audio the simulated device holds.
const DEVICE_BUFFER: Duration = Duration::from_millis(100);

/// The simulated sound card behind a headless audio sink. In realtime it
/// holds up to `DEVICE_BUFFER` of audio and, while it plays, plays it
/// `speed` times as fast as its sample rate (a device whose crystal is off);
/// its clock is the media time of the sample being heard, and stands still
/// while paused or when it has played everything it was given. Without
/// realtime it takes everything at once and its clock is the end of the
/// audio written.
struct Device {
    realtime: bool,
    rate: u32,
    channels: u16,
    speed: f64,
    playing: bool,
    /// Media time of the first frame written since the last open/flush.
    base: Option<Duration>,
    /// Frames taken since the last open/flush.
    written: u64,
    /// Frames played when playback last stopped.
    played: f64,
    /// Playback in progress: from frame `.0` on, since CLOCK_MONOTONIC `.1`.
    run: Option<(f64, i64)>,
    /// Where frame 0 since the last open/flush sits in the capture's `pcm`.
    pcm_base: usize,
}

impl Device {
    fn new(realtime: bool, speed: f64) -> Self {
        Self {
            realtime,
            rate: 0,
            channels: 0,
            speed,
            playing: false,
            base: None,
            written: 0,
            played: 0.0,
            run: None,
            pcm_base: 0,
        }
    }

    fn frames_per_sec(&self) -> f64 {
        f64::from(self.rate) * self.speed
    }

    fn capacity(&self) -> f64 {
        (DEVICE_BUFFER.as_secs_f64() * f64::from(self.rate)).floor()
    }

    /// Frames played by `now`.
    fn played_at(&self, now: i64) -> f64 {
        match self.run {
            Some((from, since)) => {
                let played = from + (now - since) as f64 * self.frames_per_sec() / 1e9;
                played.min(self.written as f64)
            }
            None => self.played,
        }
    }

    /// Ends the playback in progress at `now`, or where it ran out of audio
    /// before that: `(first frame, end frame, start time)`.
    fn stop(&mut self, now: i64) -> Option<(f64, f64, i64)> {
        let played = self.played_at(now);
        let (from, since) = self.run.take()?;
        self.played = played;
        Some((from, played, since))
    }

    /// Forgets everything written (open, flush): the clock restarts at the
    /// next write.
    fn restart(&mut self) {
        self.base = None;
        self.written = 0;
        self.played = 0.0;
        self.run = None;
    }

    fn now(&self) -> Option<Duration> {
        let base = self.base?;
        let frames = if self.realtime {
            self.played_at(current_monotonic_ns())
        } else {
            self.written as f64
        };
        Some(base + Duration::from_secs_f64(frames / f64::from(self.rate.max(1))))
    }

    /// When media time `at` plays: known while the device plays and `at` is
    /// within the audio it holds.
    fn monotonic_ns_at(&self, at: Duration) -> Option<i64> {
        if !self.realtime {
            return None;
        }
        let base = self.base?;
        let (from, since) = self.run?;
        let frame = (at.as_secs_f64() - base.as_secs_f64()) * f64::from(self.rate);
        if frame > self.written as f64 {
            return None;
        }
        Some(since + ((frame - from) / self.frames_per_sec() * 1e9).round() as i64)
    }
}

/// A headless audio sink's clock: its device's.
struct HeadlessAudioClock(Arc<Mutex<Device>>);

impl Clock for HeadlessAudioClock {
    fn now(&self) -> Option<Duration> {
        self.0.lock().now()
    }

    fn monotonic_ns_at(&self, at: Duration) -> Option<i64> {
        self.0.lock().monotonic_ns_at(at)
    }
}

static HEADLESS_REGISTRY: Mutex<Option<HashMap<usize, Weak<Headless>>>> = Mutex::new(None);

pub fn find_headless(backend_ptr: usize) -> Option<Arc<Headless>> {
    let mut reg = HEADLESS_REGISTRY.lock();
    if let Some(map) = reg.as_mut() {
        map.get(&backend_ptr).and_then(|w| w.upgrade())
    } else {
        None
    }
}

impl Headless {
    pub fn new() -> Arc<Headless> {
        let this = Arc::new(Headless {
            inner: Arc::new(CaptureStore::new(HeadlessInner {
                realtime: true,
                audio_speed: 1.0,
                passthrough_capture: false,
                md5_limit: None,
                video: Vec::new(),
                audio: Vec::new(),
                subtitles: Vec::new(),
                active_video_stream: None,
                active_video_codec: None,
                active_audio_stream: None,
                active_audio_codec: None,
                active_subtitle_stream: None,
                active_subtitle_codec: None,
            })),
            clock: Arc::new(Mutex::new(None)),
        });

        let ptr = Arc::as_ptr(&this) as *const () as usize;
        let mut reg = HEADLESS_REGISTRY.lock();
        let map = reg.get_or_insert_with(HashMap::new);
        map.insert(ptr, Arc::downgrade(&this));

        this
    }

    pub fn set_active_streams(
        &self,
        video: Option<(u32, String)>,
        audio: Option<(u32, String)>,
        subtitle: Option<(u32, String)>,
        realtime: bool,
    ) {
        let mut inner = self.inner.lock();
        inner.realtime = realtime;
        if let Some((idx, codec)) = video {
            inner.active_video_stream = Some(idx);
            inner.active_video_codec = Some(codec);
        }
        if let Some((idx, codec)) = audio {
            inner.active_audio_stream = Some(idx);
            inner.active_audio_codec = Some(codec);
        }
        if let Some((idx, codec)) = subtitle {
            inner.active_subtitle_stream = Some(idx);
            inner.active_subtitle_codec = Some(codec);
        }
    }

    /// The clock of the playback being captured: subtitle shows are stamped
    /// with it.
    pub fn set_clock(&self, clock: Arc<dyn Clock>) {
        *self.clock.lock() = Some(clock);
    }

    /// Makes the simulated audio device of the next playbacks play `speed`
    /// times as fast as its sample rate: 0.98 is a device running 2% slow.
    pub fn set_audio_speed(&self, speed: f64) {
        assert!(speed.is_finite() && speed > 0.0, "audio speed {speed}");
        self.inner.lock().audio_speed = speed;
    }

    /// Enables or disables compressed bitstream packet capture on the headless
    /// audio sink when `PlayerOptions.audio_mode == AudioOutputMode::Passthrough`.
    pub fn set_passthrough_capture(&self, enabled: bool) {
        self.inner.lock().passthrough_capture = enabled;
    }

    /// Hashes only the first `limit` frames after each video start or flush
    /// (`None`: every frame), so a throughput measurement does not time MD5.
    pub fn set_frame_md5_limit(&self, limit: Option<usize>) {
        self.inner.lock().md5_limit = limit;
    }

    /// The first video capture's frames shown, flushes, and frames shown
    /// before the last flush, without copying the capture: cheap enough to
    /// poll while the playback runs.
    pub fn video_progress(&self) -> (usize, usize, usize) {
        let inner = self.inner.lock();
        inner.video.first().map_or((0, 0, 0), |v| {
            (v.pts.len(), v.flushes.len(), v.flushes.last().copied().unwrap_or(0))
        })
    }

    pub fn capture(&self) -> Capture {
        let inner = self.inner.lock();
        Capture {
            video: inner.video.clone(),
            audio: inner.audio.clone(),
            subtitles: inner.subtitles.clone(),
        }
    }
}

impl Drop for Headless {
    fn drop(&mut self) {
        let ptr = self as *const Headless as *const () as usize;
        let mut reg = HEADLESS_REGISTRY.lock();
        if let Some(map) = reg.as_mut() {
            map.remove(&ptr);
        }
    }
}

impl Backend for Headless {
    fn audio(&self) -> Box<dyn AudioSink> {
        let device = {
            let inner = self.inner.lock();
            Device::new(inner.realtime, inner.audio_speed)
        };
        Box::new(HeadlessAudioSink {
            inner: Arc::clone(&self.inner),
            device: Arc::new(Mutex::new(device)),
        })
    }

    fn video(&self, _clock: Arc<dyn Clock>) -> Box<dyn VideoSink> {
        Box::new(HeadlessVideoSink {
            inner: Arc::clone(&self.inner),
            stream_index: 0,
            codec: String::new(),
            pixel_format: PixelFormat::Yuv420P,
            width: 0,
            height: 0,
            request: None,
            mode: None,
            configured: false,
            sealed: false,
        })
    }

    fn subtitles(&self) -> Box<dyn SubtitleSink> {
        Box::new(HeadlessSubtitleSink {
            inner: Arc::clone(&self.inner),
            clock: Arc::clone(&self.clock),
        })
    }
}

struct HeadlessAudioSink {
    inner: Arc<CaptureStore>,
    device: Arc<Mutex<Device>>,
}

/// Records a run of playback that ended in the active stream's capture.
fn record_run(inner: &mut HeadlessInner, device: &Device, (from, to, since): (f64, f64, i64)) {
    if to <= from {
        return;
    }
    // Whole frames: the run starts at the frame nearest `from`, played when
    // the device got to it.
    let start = from.round();
    let at = since + ((start - from) / device.frames_per_sec() * 1e9).round() as i64;
    let channels = usize::from(device.channels);
    let base = device.pcm_base;
    if let Some(capture) = inner.active_audio() {
        capture.played.push((
            base + start as usize * channels,
            base + to.round() as usize * channels,
            at,
        ));
    }
}

impl HeadlessAudioSink {
    /// Ends the device's playback in progress at `now` and records it.
    fn stop(&self, inner: &mut HeadlessInner, device: &mut Device, now: i64) {
        if let Some(run) = device.stop(now) {
            record_run(inner, device, run);
        }
    }
}

impl AudioSink for HeadlessAudioSink {
    fn open(&mut self, sample_rate: u32, layout: oxideav_core::ChannelLayout) -> Result<(), SinkError> {
        self.open_pcm(sample_rate, layout, PcmFormat::F32, AudioOutputMode::Auto)
    }

    fn open_pcm(
        &mut self,
        sample_rate: u32,
        layout: oxideav_core::ChannelLayout,
        format: PcmFormat,
        _mode: AudioOutputMode,
    ) -> Result<(), SinkError> {
        let channels = layout.channel_count();
        let mut inner = self.inner.lock();
        let mut device = self.device.lock();
        self.stop(&mut inner, &mut device, current_monotonic_ns());
        device.realtime = inner.realtime;
        device.speed = inner.audio_speed;
        device.rate = sample_rate;
        device.channels = channels;
        device.restart();
        let device_rate = device.frames_per_sec();

        let stream = inner.active_audio_stream.unwrap_or(0);
        let codec = inner
            .active_audio_codec
            .clone()
            .unwrap_or_else(|| "audio".into());
        if let Some(ac) = inner.audio.iter_mut().find(|a| a.stream == stream) {
            ac.sample_rate = sample_rate;
            ac.channels = channels;
            ac.channel_layout = Some(layout);
            if ac.sample_format.is_some_and(|prev| prev != format) && !ac.exact_pcm.is_empty() {
                // Mid-stream sample-format change: normalize previous exact bytes to F32 only if mixed.
                ac.sample_format = None;
            } else if ac.exact_pcm.is_empty() {
                ac.sample_format = Some(format);
            }
            ac.device_rate = device_rate;
        } else {
            inner.audio.push(AudioCapture {
                stream,
                codec,
                sample_rate,
                channels,
                pcm: Vec::new(),
                exact_pcm: Vec::new(),
                sample_format: Some(format),
                channel_layout: Some(layout),
                compressed_packets: Vec::new(),
                writes: Vec::new(),
                flushes: Vec::new(),
                played: Vec::new(),
                device_rate,
            });
        }
        Ok(())
    }

    fn write(&mut self, pcm: &[f32], pts: Duration) -> Result<usize, SinkError> {
        let channels = self.device.lock().channels.max(1);
        let mut bytes = Vec::with_capacity(pcm.len() * 4);
        for &s in pcm {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        self.write_pcm(
            PcmSlice {
                format: PcmFormat::F32,
                channels,
                data: &bytes,
            },
            pts,
        )
    }

    fn write_pcm(&mut self, pcm: PcmSlice<'_>, pts: Duration) -> Result<usize, SinkError> {
        loop {
            let mut inner = self.inner.lock();
            let mut device = self.device.lock();
            let channels = usize::from(device.channels);
            if channels == 0 || device.rate == 0 {
                return Ok(0);
            }
            let frames = pcm.frames();
            let now = current_monotonic_ns();
            if device.run.is_some() && device.played_at(now) >= device.written as f64 {
                self.stop(&mut inner, &mut device, now);
            }
            let take = if device.realtime {
                let room = device.capacity() - (device.written as f64 - device.played_at(now));
                (room.max(0.0) as usize).min(frames)
            } else {
                frames
            };
            if take == 0 && frames > 0 {
                if !device.playing {
                    return Ok(0);
                }
                let room = device.capacity() - (device.written as f64 - device.played_at(now));
                let want = (frames as f64).min(device.capacity() / 4.0).max(1.0);
                let wait = Duration::from_secs_f64((want - room).max(1.0) / device.frames_per_sec());
                drop(device);
                drop(inner);
                std::thread::sleep(wait);
                continue;
            }

            if device.base.is_none() {
                device.base = Some(pts);
                device.pcm_base = inner.active_audio().map_or(0, |ac| ac.pcm.len());
            }
            let taken = pcm.subslice_frames(0, take);
            if let Some(ac) = inner.active_audio() {
                let offset = ac.pcm.len();
                let w = taken.format.bytes_per_sample();
                ac.pcm.reserve(taken.data.len() / w);
                for b in taken.data.chunks_exact(w) {
                    ac.pcm.push(PcmSlice::sample_to_f64(taken.format, b) as f32);
                }
                if ac.sample_format == Some(taken.format) {
                    ac.exact_pcm.extend_from_slice(taken.data);
                } else {
                    ac.sample_format = None;
                }
                ac.writes.push((pts, offset));
            }
            device.written += take as u64;
            if device.realtime && device.playing && device.run.is_none() {
                device.run = Some((device.played, now));
            }
            return Ok(take);
        }
    }

    fn open_compressed_with_mode(
        &mut self,
        params: &oxideav_core::CodecParameters,
        _first_packet: &[u8],
        mode: AudioOutputMode,
    ) -> Result<bool, SinkError> {
        let mut inner = self.inner.lock();
        if !inner.passthrough_capture || mode != AudioOutputMode::Passthrough {
            return Ok(false);
        }
        let rate = params.sample_rate.unwrap_or(48_000).max(1);
        let layout = params.resolved_layout().unwrap_or(oxideav_core::ChannelLayout::Stereo);
        let channels = layout.channel_count();
        let mut device = self.device.lock();
        self.stop(&mut inner, &mut device, current_monotonic_ns());
        device.realtime = inner.realtime;
        device.speed = inner.audio_speed;
        device.rate = rate;
        device.channels = channels;
        device.restart();
        let device_rate = device.frames_per_sec();
        let stream = inner.active_audio_stream.unwrap_or(0);
        let codec = params.codec_id.as_str().to_string();
        if let Some(ac) = inner.audio.iter_mut().find(|a| a.stream == stream) {
            ac.sample_rate = rate;
            ac.channels = channels;
            ac.channel_layout = Some(layout);
            ac.device_rate = device_rate;
        } else {
            inner.audio.push(AudioCapture {
                stream,
                codec,
                sample_rate: rate,
                channels,
                pcm: Vec::new(),
                exact_pcm: Vec::new(),
                sample_format: None,
                channel_layout: Some(layout),
                compressed_packets: Vec::new(),
                writes: Vec::new(),
                flushes: Vec::new(),
                played: Vec::new(),
                device_rate,
            });
        }
        Ok(true)
    }

    fn write_packet(&mut self, packet: &[u8], pts: Duration, frames: u32) -> Result<bool, SinkError> {
        let mut inner = self.inner.lock();
        let mut device = self.device.lock();
        if device.base.is_none() {
            device.base = Some(pts);
        }
        if let Some(ac) = inner.active_audio() {
            ac.compressed_packets.push(packet.to_vec());
        }
        device.written += u64::from(frames);
        if device.realtime && device.playing && device.run.is_none() {
            device.run = Some((device.played, current_monotonic_ns()));
        }
        Ok(true)
    }

    fn play(&mut self) {
        let mut device = self.device.lock();
        if device.playing {
            return;
        }
        device.playing = true;
        if device.realtime && device.base.is_some() && device.played < device.written as f64 {
            device.run = Some((device.played, current_monotonic_ns()));
        }
    }

    fn pause(&mut self) {
        let mut inner = self.inner.lock();
        let mut device = self.device.lock();
        if !device.playing {
            return;
        }
        device.playing = false;
        self.stop(&mut inner, &mut device, current_monotonic_ns());
    }

    fn flush(&mut self) {
        let mut inner = self.inner.lock();
        if let Some(ac) = inner.active_audio() {
            let writes = ac.writes.len();
            ac.flushes.push(writes);
        }
        let mut device = self.device.lock();
        self.stop(&mut inner, &mut device, current_monotonic_ns());
        device.restart();
    }

    fn clock(&self) -> Arc<dyn Clock> {
        Arc::new(HeadlessAudioClock(Arc::clone(&self.device)))
    }
}

impl Drop for HeadlessAudioSink {
    fn drop(&mut self) {
        let mut inner = self.inner.lock();
        let mut device = self.device.lock();
        self.stop(&mut inner, &mut device, current_monotonic_ns());
    }
}

struct HeadlessVideoSink {
    inner: Arc<CaptureStore>,
    stream_index: u32,
    codec: String,
    pixel_format: PixelFormat,
    width: u32,
    height: u32,
    request: Option<VideoRequest>,
    mode: Option<VideoMode>,
    configured: bool,
    sealed: bool,
}

impl HeadlessVideoSink {
    fn active(&self, producer: ProducerId) -> Result<&VideoRequest, VideoError> {
        self.request.as_ref().filter(|request| request.producer == producer
            && !request.control.cancelled(producer, request.seek_generation)
            && self.mode != Some(VideoMode::Retired))
            .ok_or(VideoError::Superseded)
    }
}

impl VideoSink for HeadlessVideoSink {
    fn output(&self) -> VideoOutput { VideoOutput { revision: 0, available: true } }

    fn poll_transition(&mut self, request: &VideoRequest) -> Poll<Result<VideoMode, VideoError>> {
        if request.output_revision != 0
            || request.control.cancelled(request.producer, request.seek_generation)
            || self.request.as_ref().is_some_and(|current| current.producer.0 > request.producer.0)
            || (self.mode == Some(VideoMode::Retired)
                && self.request.as_ref().is_some_and(|current| current.producer != request.producer))
        {
            return Poll::Ready(Err(VideoError::Superseded));
        }
        if self.request.as_ref().is_none_or(|current| current.producer != request.producer) {
            self.request = Some(request.clone());
            self.mode = None;
            self.sealed = false;
        }
        if let Some(mode) = self.mode { return Poll::Ready(Ok(mode)); }
        let current = self.request.as_ref().unwrap();
        if !matches!(current.target, VideoTarget::Retired)
            && current.control.active_now() >= current.deadline
        {
            return Poll::Ready(Err(SinkError::Fatal("headless video transition deadline".into()).into()));
        }
        match &current.target {
            VideoTarget::Compressed { .. } => Poll::Ready(Err(VideoError::Unsupported)),
            VideoTarget::Retired => {
                self.mode = Some(VideoMode::Retired);
                self.sealed = true;
                Poll::Ready(Ok(VideoMode::Retired))
            }
            VideoTarget::Frames { params, reset, .. } => {
                let Some(mut inner) = self.inner.try_video(&current.control) else { return Poll::Pending };
                self.stream_index = inner.active_video_stream.unwrap_or(0);
                self.codec = inner.active_video_codec.clone()
                    .unwrap_or_else(|| params.codec_id.as_str().to_string());
                self.pixel_format = params.pixel_format.unwrap_or(PixelFormat::Yuv420P);
                self.width = params.width.unwrap_or(0);
                self.height = params.height.unwrap_or(0);
                if let Some(vc) = inner.video.iter_mut().find(|v| v.stream == self.stream_index) {
                    if self.configured && *reset { vc.flushes.push(vc.frame_md5.len()); }
                    vc.codec = self.codec.clone();
                    vc.pixel_format = self.pixel_format;
                    vc.width = self.width;
                    vc.height = self.height;
                } else {
                    inner.video.push(VideoCapture {
                        stream: self.stream_index, codec: self.codec.clone(), pixel_format: self.pixel_format,
                        width: self.width, height: self.height, frame_md5: Vec::new(), pts: Vec::new(),
                        shown_at: Vec::new(), flushes: Vec::new(), previews: Vec::new(),
                    });
                }
                self.configured = true;
                self.mode = Some(VideoMode::Frames);
                Poll::Ready(Ok(VideoMode::Frames))
            }
        }
    }

    fn push_packet(&mut self, producer: ProducerId, _: &mut Option<Packet>,
        _: Duration, _: bool) -> Result<(), VideoError>
    {
        self.active(producer)?;
        Err(VideoError::Unsupported)
    }

    fn push_frame(&mut self, producer: ProducerId, input: &mut Option<VideoFrame>,
        pts: Duration) -> Result<(), VideoError>
    {
        let current = self.active(producer)?;
        if self.sealed {
            return Err(SinkError::Fatal("video input already sealed".into()).into());
        }
        if self.mode != Some(VideoMode::Frames) { return Err(SinkError::WouldBlock.into()); }
        let VideoTarget::Frames { ready, .. } = &current.target else { return Err(VideoError::Unsupported) };
        let frame = input.as_ref().ok_or_else(|| SinkError::Fatal("missing video frame".into()))?;
        let Some(mut inner) = self.inner.try_video(&current.control) else {
            return Err(SinkError::WouldBlock.into());
        };
        let md5_limit = inner.md5_limit;
        let vc = inner.video.iter_mut().find(|v| v.stream == self.stream_index)
            .ok_or_else(|| SinkError::Fatal("video capture not configured".into()))?;
        let shown_at = current_monotonic_ns();
        let since_flush = vc.frame_md5.len() - vc.flushes.last().copied().unwrap_or(0);
        vc.frame_md5.push(if md5_limit.is_none_or(|limit| since_flush < limit) {
            format!("{:x}", md5::compute(&pack_frame(frame, self.pixel_format, self.width, self.height)))
        } else {
            String::new()
        });
        vc.pts.push(pts);
        vc.shown_at.push(shown_at);
        drop(inner);
        drop(input.take());
        ready.ready(pts);
        Ok(())
    }

    fn push_preview(&mut self, producer: ProducerId, input: &mut Option<VideoFrame>,
        pts: Duration) -> Result<(), VideoError>
    {
        let current = self.active(producer)?;
        if self.sealed || self.mode != Some(VideoMode::Frames) || input.is_none() {
            return Err(SinkError::WouldBlock.into());
        }
        let Some(mut inner) = self.inner.try_video(&current.control) else {
            return Err(SinkError::WouldBlock.into());
        };
        let vc = inner.video.iter_mut().find(|v| v.stream == self.stream_index)
            .ok_or_else(|| SinkError::Fatal("video capture not configured".into()))?;
        vc.previews.push((pts, current_monotonic_ns()));
        drop(inner);
        drop(input.take());
        Ok(())
    }

    fn present_from(&mut self, producer: ProducerId, _: Duration) -> Result<(), VideoError> {
        self.active(producer).map(|_| ())
    }

    fn set_playing(&mut self, producer: ProducerId, _: bool) -> Result<(), VideoError> {
        self.active(producer).map(|_| ())
    }

    fn frame_lead(&self) -> Duration { Duration::ZERO }

    fn poll_finish(&mut self, producer: ProducerId) -> Poll<Result<(), VideoError>> {
        if let Err(error) = self.active(producer) { return Poll::Ready(Err(error)); }
        if self.mode != Some(VideoMode::Frames) { return Poll::Ready(Err(VideoError::Unsupported)); }
        self.sealed = true;
        Poll::Ready(Ok(()))
    }
}

/// The frame's image planes packed without stride padding, the layout
/// FFmpeg's framemd5 hashes (`av_image_copy_to_buffer`). A `Pal8` frame is
/// followed by its 256-entry palette, 4 bytes per entry: FFmpeg's ARGB word
/// in little-endian order (B, G, R, A). OxideAV palettes carry RGB only, so
/// present entries are opaque and missing ones zero, as in FFmpeg's zeroed
/// palette buffer.
pub fn pack_frame(frame: &VideoFrame, pix_fmt: PixelFormat, width: u32, height: u32) -> Vec<u8> {
    let plane_count = pix_fmt.plane_count();
    let planes = frame.image_planes();
    let mut out = Vec::new();
    for (i, plane) in planes.iter().take(plane_count).enumerate() {
        if let (Some((_pw, ph)), Some(row_bytes)) = (
            pix_fmt.plane_dimensions(i, width, height),
            pix_fmt.plane_row_bytes(i, width),
        ) {
            for row in 0..ph as usize {
                let start = row * plane.stride;
                let end = start + row_bytes;
                if end <= plane.data.len() {
                    out.extend_from_slice(&plane.data[start..end]);
                }
            }
        }
    }
    if pix_fmt.is_palette() {
        let palette = frame.palette().unwrap_or(&[]);
        for entry in 0..256 {
            match palette.get(entry * 3..entry * 3 + 3) {
                Some(rgb) => out.extend_from_slice(&[rgb[2], rgb[1], rgb[0], 0xFF]),
                None => out.extend_from_slice(&[0; 4]),
            }
        }
    }
    out
}

struct HeadlessSubtitleSink {
    inner: Arc<CaptureStore>,
    clock: Arc<Mutex<Option<Arc<dyn Clock>>>>,
}

impl SubtitleSink for HeadlessSubtitleSink {
    fn show(&mut self, images: &[SubtitleImage], _video_width: u32, _video_height: u32) {
        let time = self
            .clock
            .lock()
            .as_ref()
            .and_then(|clock| clock.now())
            .unwrap_or(Duration::ZERO);
        let mut inner = self.inner.lock();
        let stream = inner.active_subtitle_stream.unwrap_or(0);
        let codec = inner
            .active_subtitle_codec
            .clone()
            .unwrap_or_else(|| "subtitle".into());

        if let Some(sc) = inner.subtitles.iter_mut().find(|s| s.stream == stream) {
            sc.shows.push((time, images.len()));
        } else {
            inner.subtitles.push(SubtitleCapture {
                stream,
                codec,
                shows: vec![(time, images.len())],
            });
        }
    }
}

#[cfg(test)]
mod video_lifecycle_tests {
    use super::*;
    use crate::backend::PictureReady;
    use oxideav_core::{CodecId, CodecParameters, VideoPlane};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::Poll;
    use std::time::Instant;

    #[derive(Default)]
    struct Control { wakes: AtomicUsize }
    impl VideoControl for Control {
        fn cancelled(&self, _: ProducerId, _: u64) -> bool { false }
        fn active_now(&self) -> Instant { Instant::now() }
        fn wake(&self) { self.wakes.fetch_add(1, Ordering::SeqCst); }
    }
    fn request(id: u64, reset: bool, control: Arc<Control>, ready: PictureReady) -> VideoRequest {
        let mut params = CodecParameters::video(CodecId::new("rawvideo"));
        params.pixel_format = Some(PixelFormat::Yuv420P);
        params.width = Some(1);
        params.height = Some(1);
        VideoRequest { producer: ProducerId(id), seek_generation: 0, output_revision: 0,
            target: VideoTarget::Frames { params: Arc::new(params), ready, reset },
            deadline: Instant::now() + Duration::from_secs(5), control }
    }
    fn frame() -> VideoFrame {
        VideoFrame { pts: None, planes: [7, 11, 13].into_iter()
            .map(|sample| VideoPlane { stride: 1, data: vec![sample] }).collect() }
    }

    #[test]
    fn capture_contention_retains_input_and_wakes_the_pending_transition() {
        let backend = Headless::new();
        let mut sink = backend.video(backend.audio().clock());
        let control = Arc::new(Control::default());
        let observed = Arc::new(AtomicUsize::new(0));
        let count = observed.clone();
        let request = request(1, true, control.clone(), PictureReady::new(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
        }));
        let capture = backend.inner.lock();
        assert!(sink.poll_transition(&request).is_pending());
        assert!(sink.poll_transition(&request).is_pending());
        drop(capture);
        assert_eq!(control.wakes.load(Ordering::SeqCst), 1);
        assert!(matches!(sink.poll_transition(&request), Poll::Ready(Ok(VideoMode::Frames))));

        let capture = backend.inner.lock();
        let mut input = Some(frame());
        assert!(matches!(sink.push_frame(ProducerId(1), &mut input, Duration::from_secs(1)),
            Err(VideoError::Sink(SinkError::WouldBlock))));
        assert_eq!(input.as_ref().unwrap().planes[0].data, [7]);
        assert_eq!(observed.load(Ordering::SeqCst), 0);
        drop(capture);
        sink.push_frame(ProducerId(1), &mut input, Duration::from_secs(1)).unwrap();
        assert!(input.is_none());
        assert_eq!(observed.load(Ordering::SeqCst), 1);
        assert_eq!(backend.capture().video[0].pts, [Duration::from_secs(1)]);
    }

    #[test]
    fn reset_is_once_per_producer_and_old_or_sealed_input_is_retained() {
        let backend = Headless::new();
        let mut sink = backend.video(backend.audio().clock());
        let control = Arc::new(Control::default());
        let first = request(1, true, control.clone(), PictureReady::new(|_| {}));
        assert!(matches!(sink.poll_transition(&first), Poll::Ready(Ok(VideoMode::Frames))));
        let mut input = Some(frame());
        sink.push_frame(ProducerId(1), &mut input, Duration::ZERO).unwrap();
        let replacement = request(2, true, control.clone(), PictureReady::new(|_| {}));
        assert!(matches!(sink.poll_transition(&replacement), Poll::Ready(Ok(VideoMode::Frames))));
        assert!(matches!(sink.poll_transition(&replacement), Poll::Ready(Ok(VideoMode::Frames))));
        assert!(matches!(sink.poll_transition(&first), Poll::Ready(Err(VideoError::Superseded))));
        let mut stale = Some(frame());
        assert!(matches!(sink.push_frame(ProducerId(1), &mut stale, Duration::ZERO),
            Err(VideoError::Superseded)));
        assert!(stale.is_some());
        let format = request(3, false, control, PictureReady::new(|_| {}));
        assert!(matches!(sink.poll_transition(&format), Poll::Ready(Ok(VideoMode::Frames))));
        assert_eq!(backend.capture().video[0].flushes, [1]);
        assert!(matches!(sink.poll_finish(ProducerId(3)), Poll::Ready(Ok(()))));
        assert!(sink.push_frame(ProducerId(3), &mut stale, Duration::ZERO).is_err());
        assert!(stale.is_some());
    }

    #[test]
    fn md5_limit_hashes_only_the_first_frames_after_start_and_flush() {
        let backend = Headless::new();
        backend.set_frame_md5_limit(Some(2));
        let mut sink = backend.video(backend.audio().clock());
        let control = Arc::new(Control::default());
        let start = request(1, true, control.clone(), PictureReady::new(|_| {}));
        assert!(matches!(sink.poll_transition(&start), Poll::Ready(Ok(VideoMode::Frames))));
        for secs in 0..4 {
            let mut input = Some(frame());
            sink.push_frame(ProducerId(1), &mut input, Duration::from_secs(secs)).unwrap();
        }
        let capture = backend.capture();
        let video = &capture.video[0];
        assert_eq!(video.frame_md5.len(), 4);
        assert_eq!(video.frame_md5[0].len(), 32);
        assert_eq!(video.frame_md5[1].len(), 32);
        assert!(video.frame_md5[2].is_empty());
        assert!(video.frame_md5[3].is_empty());

        let replacement = request(2, true, control, PictureReady::new(|_| {}));
        assert!(matches!(sink.poll_transition(&replacement), Poll::Ready(Ok(VideoMode::Frames))));
        for secs in 4..7 {
            let mut input = Some(frame());
            sink.push_frame(ProducerId(2), &mut input, Duration::from_secs(secs)).unwrap();
        }
        let capture = backend.capture();
        let video = &capture.video[0];
        assert_eq!(video.flushes, [4]);
        assert_eq!(video.frame_md5.len(), 7);
        assert_eq!(video.frame_md5[4].len(), 32);
        assert_eq!(video.frame_md5[5].len(), 32);
        assert!(video.frame_md5[6].is_empty());
    }
}
