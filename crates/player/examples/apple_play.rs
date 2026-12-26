//! Actual Player/AppleBackend timing smoke; no screen-capture permission.
//! `sh crates/player/examples/apple_play.sh clip.mkv [--software] [--transport] [--switch-audio] [--bit-perfect] [--audio-only]`
//! Requires the flash/beep clip with the 8-bit frame identifier stripe.
//! Once per second pause and read the actual displayed pixel buffer
//! (AVFoundation disallows that read while running), decode its frame
//! number, and compare its PTS with the audio timebase. Loss of the probe
//! window's visibility invalidates the whole run, even if it later returns.
//! These are sampled offsets, not continuous presentation timing.
//!
//! `APPLE_ENGINE_DUMP=<path>` records the PCM the engine hands the sink;
//! `PEARTUBE_AUDIO_DUMP=<path>` records the buffers the sink hands CoreAudio,
//! after its own fold, and prints `APPLE_SINK_OUT` with the real output rate,
//! channel count and sample format. That second file is the only audio
//! boundary worth comparing with a reference decode. `--audio-only` skips the
//! picture gate so surround/high-resolution fixtures with no video can run.

#[cfg(target_os = "macos")]
mod macos_example {
use std::sync::Arc;
use parking_lot::Mutex;
use std::time::{Duration, Instant};
use player::backend::{AudioSink, Backend, Clock, SinkError, SubtitleSink, VideoSink};
use player::{AppleBackend, AudioOutputMode, Player, PlayerOptions};
use oxideav_core::{ChannelLayout, CodecParameters};
use objc2_core_foundation::{CFRetained, CFType};
use objc2_core_video::CVPixelBuffer;

struct Measured {
    native: Arc<AppleBackend>,
    audio_clock: Mutex<Option<Arc<dyn Clock>>>,
    software: bool,
}
impl Backend for Measured {
    fn audio(&self) -> Box<dyn AudioSink> {
        let sink = self.native.audio();
        *self.audio_clock.lock() = Some(sink.clock());
        Box::new(MeasuredAudio::new(sink))
    }
    fn video(&self, clock: Arc<dyn Clock>) -> Box<dyn VideoSink> {
        let sink = self.native.video(clock);
        Box::new(MeasuredVideo::new(sink, self.software))
    }
    fn subtitles(&self) -> Box<dyn SubtitleSink> { self.native.subtitles() }
}
/// Records the PCM the engine hands to CoreAudio, so the device boundary can
/// be compared with FFmpeg's decode instead of with the engine's own copy.
struct MeasuredAudio {
    sink: Box<dyn AudioSink>,
    dump: Option<std::fs::File>,
    opened: Option<(u32, u16, player::backend::PcmFormat)>,
}

impl MeasuredAudio {
    fn new(sink: Box<dyn AudioSink>) -> Self {
        let dump = std::env::var_os("APPLE_ENGINE_DUMP")
            .and_then(|path| std::fs::File::create(path).ok());
        Self { sink, dump, opened: None }
    }
}

impl AudioSink for MeasuredAudio {
    fn open(&mut self, sample_rate: u32, layout: ChannelLayout) -> Result<(), SinkError> {
        self.sink.open(sample_rate, layout)
    }

    fn open_pcm(
        &mut self,
        sample_rate: u32,
        layout: ChannelLayout,
        format: player::backend::PcmFormat,
        mode: AudioOutputMode,
    ) -> Result<(), SinkError> {
        let result = self.sink.open_pcm(sample_rate, layout, format, mode);
        if result.is_ok() {
            let opened = (sample_rate, layout.channel_count(), format);
            if self.opened != Some(opened) {
                self.opened = Some(opened);
                eprintln!(
                    "APPLE_AUDIO_FORMAT rate={sample_rate} channels={} format={format:?} mode={mode:?}",
                    layout.channel_count()
                );
            }
        }
        result
    }

    fn write(&mut self, pcm: &[f32], pts: Duration) -> Result<usize, SinkError> {
        self.sink.write(pcm, pts)
    }

    fn write_pcm(
        &mut self,
        pcm: player::backend::PcmSlice<'_>,
        pts: Duration,
    ) -> Result<usize, SinkError> {
        let taken = self.sink.write_pcm(pcm, pts)?;
        if taken > 0 {
            // The sink owns a partial-frame count; only the frames it took
            // left for the device, so only those bytes are evidence.
            let stride = usize::from(pcm.channels.max(1)) * pcm.format.bytes_per_sample();
            let end = (taken * stride).min(pcm.data.len());
            if let Some(file) = self.dump.as_mut() {
                use std::io::Write as _;
                let _ = file.write_all(&pcm.data[..end]);
            }
        }
        Ok(taken)
    }

    fn play(&mut self) {
        self.sink.play();
    }

    fn pause(&mut self) {
        self.sink.pause();
    }

    fn flush(&mut self) {
        self.sink.flush();
    }

    fn drain(&mut self) -> Result<bool, SinkError> {
        self.sink.drain()
    }

    fn open_compressed(
        &mut self,
        params: &CodecParameters,
        first_packet: &[u8],
    ) -> Result<bool, SinkError> {
        self.sink.open_compressed(params, first_packet)
    }

    fn open_compressed_with_mode(
        &mut self,
        params: &CodecParameters,
        first_packet: &[u8],
        mode: AudioOutputMode,
    ) -> Result<bool, SinkError> {
        self.sink.open_compressed_with_mode(params, first_packet, mode)
    }

    fn write_packet(
        &mut self,
        packet: &[u8],
        pts: Duration,
        frames: u32,
    ) -> Result<bool, SinkError> {
        self.sink.write_packet(packet, pts, frames)
    }

    fn clock(&self) -> Arc<dyn Clock> {
        self.sink.clock()
    }
}

impl Drop for MeasuredAudio {
    fn drop(&mut self) {
        if let Some(mut file) = self.dump.take() {
            use std::io::Write as _;
            let _ = file.flush();
            eprintln!(
                "APPLE_ENGINE_CAPTURED bytes={}",
                std::env::var_os("APPLE_ENGINE_DUMP")
                    .and_then(|path| std::fs::metadata(path).ok())
                    .map_or(0, |m| m.len())
            );
        }
    }
}

struct MeasuredVideo {
    sink: Box<dyn VideoSink>,
    software: bool,
    last_logged_mode: Option<(player::backend::ProducerId, player::backend::VideoMode)>,
    finish_logged: Option<player::backend::ProducerId>,
    cached_request: Option<(player::backend::ProducerId, player::backend::VideoRequest)>,
}

impl MeasuredVideo {
    fn new(sink: Box<dyn VideoSink>, software: bool) -> Self {
        Self {
            sink,
            software,
            last_logged_mode: None,
            finish_logged: None,
            cached_request: None,
        }
    }
}

impl VideoSink for MeasuredVideo {
    fn output(&self) -> player::backend::VideoOutput {
        self.sink.output()
    }

    fn poll_transition(
        &mut self,
        request: &player::backend::VideoRequest,
    ) -> std::task::Poll<Result<player::backend::VideoMode, player::backend::VideoError>> {
        if self.software && matches!(request.target, player::backend::VideoTarget::Compressed { .. }) {
            return std::task::Poll::Ready(Err(player::backend::VideoError::Unsupported));
        }

        let producer = request.producer;
        if self.cached_request.as_ref().map(|(p, _)| *p) != Some(producer) {
            let wrapped = match &request.target {
                player::backend::VideoTarget::Compressed { params, ready, present_from } => {
                    let ready_inner = ready.clone();
                    let report = player::backend::PictureReady::new(move |pts| {
                        let mono_ns = player::clock::current_monotonic_ns();
                        ready_inner.ready(pts);
                        eprintln!("APPLE_OUTPUT producer={} mono_ns={mono_ns} pts_s={:.9}", producer.0, pts.as_secs_f64());
                    });
                    player::backend::VideoRequest {
                        producer: request.producer,
                        seek_generation: request.seek_generation,
                        output_revision: request.output_revision,
                        target: player::backend::VideoTarget::Compressed {
                            params: Arc::clone(params),
                            ready: report,
                            present_from: *present_from,
                        },
                        deadline: request.deadline,
                        control: Arc::clone(&request.control),
                    }
                }
                player::backend::VideoTarget::Frames { params, ready, reset } => {
                    let ready_inner = ready.clone();
                    let report = player::backend::PictureReady::new(move |pts| {
                        let mono_ns = player::clock::current_monotonic_ns();
                        ready_inner.ready(pts);
                        eprintln!("APPLE_OUTPUT producer={} mono_ns={mono_ns} pts_s={:.9}", producer.0, pts.as_secs_f64());
                    });
                    player::backend::VideoRequest {
                        producer: request.producer,
                        seek_generation: request.seek_generation,
                        output_revision: request.output_revision,
                        target: player::backend::VideoTarget::Frames {
                            params: Arc::clone(params),
                            ready: report,
                            reset: *reset,
                        },
                        deadline: request.deadline,
                        control: Arc::clone(&request.control),
                    }
                }
                player::backend::VideoTarget::Retired => request.clone(),
            };
            self.cached_request = Some((producer, wrapped));
        }

        let poll = self.sink.poll_transition(&self.cached_request.as_ref().unwrap().1);
        if let std::task::Poll::Ready(Ok(mode)) = &poll {
            if self.last_logged_mode != Some((producer, *mode)) {
                self.last_logged_mode = Some((producer, *mode));
                eprintln!("APPLE_VIDEO mode={mode:?} mono_ns={}", player::clock::current_monotonic_ns());
            }
        }
        if let std::task::Poll::Ready(Err(error)) = &poll {
            eprintln!("APPLE_TRANSITION_ERROR {error:?}");
        }
        poll
    }

    fn push_packet(
        &mut self,
        producer: player::backend::ProducerId,
        packet: &mut Option<oxideav_core::Packet>,
        pts: Duration,
        random_access: bool,
    ) -> Result<(), player::backend::VideoError> {
        let entered_ns = player::clock::current_monotonic_ns();
        if pts >= Duration::from_secs(1779) && pts < Duration::from_millis(1780800) {
            if let Some(p) = packet.as_ref() {
                eprintln!("APPLE_INPUT pts={:.3} key={random_access} bytes={} prefix={:02x?}",
                    pts.as_secs_f64(), p.data.len(), &p.data[..p.data.len().min(24)]);
            }
        }
        let result = self.sink.push_packet(producer, packet, pts, random_access);
        if result.is_ok() {
            eprintln!(
                "APPLE_PACKET entered_ns={entered_ns} accepted_ns={} pts_s={:.9} random_access={random_access}",
                player::clock::current_monotonic_ns(),
                pts.as_secs_f64()
            );
        }
        if let Err(error) = &result {
            eprintln!("APPLE_PACKET_ERROR {error:?}");
        }
        result
    }

    fn push_frame(
        &mut self,
        producer: player::backend::ProducerId,
        frame: &mut Option<oxideav_core::VideoFrame>,
        pts: Duration,
    ) -> Result<(), player::backend::VideoError> {
        self.sink.push_frame(producer, frame, pts)
    }

    fn present_from(
        &mut self,
        producer: player::backend::ProducerId,
        start: Duration,
    ) -> Result<(), player::backend::VideoError> {
        let result = self.sink.present_from(producer, start);
        if result.is_ok() {
            eprintln!(
                "APPLE_PRESENT_FROM mono_ns={} pts_s={:.9}",
                player::clock::current_monotonic_ns(),
                start.as_secs_f64()
            );
        }
        result
    }

    fn set_playing(
        &mut self,
        producer: player::backend::ProducerId,
        playing: bool,
    ) -> Result<(), player::backend::VideoError> {
        let result = self.sink.set_playing(producer, playing);
        if result.is_ok() {
            eprintln!(
                "APPLE_VIDEO_PLAYING mono_ns={} playing={playing}",
                player::clock::current_monotonic_ns()
            );
        }
        result
    }

    fn frame_lead(&self) -> Duration {
        self.sink.frame_lead()
    }

    fn poll_finish(
        &mut self,
        producer: player::backend::ProducerId,
    ) -> std::task::Poll<Result<(), player::backend::VideoError>> {
        let poll = self.sink.poll_finish(producer);
        if matches!(&poll, std::task::Poll::Ready(Ok(()))) {
            if self.finish_logged != Some(producer) {
                self.finish_logged = Some(producer);
                eprintln!(
                    "APPLE_VIDEO_DRAINED mono_ns={}",
                    player::clock::current_monotonic_ns()
                );
            }
        }
        poll
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SurfaceSnapshot {
    mono_ns: i64,
    window: isize,
    level: objc2_app_kit::NSWindowLevel,
    active: bool,
    visible: bool,
    occlusion: objc2_app_kit::NSWindowOcclusionState,
    on_active_space: bool,
    screen: bool,
}

impl SurfaceSnapshot {
    fn available(self) -> bool {
        self.visible && self.screen && self.on_active_space
            && self.occlusion.contains(objc2_app_kit::NSWindowOcclusionState::Visible)
    }
}

#[derive(Default)]
struct SurfaceGuard {
    armed: bool,
    first_loss: Option<SurfaceSnapshot>,
}

impl SurfaceGuard {
    fn arm(&mut self, current: SurfaceSnapshot) -> Result<(), SurfaceSnapshot> {
        self.armed = true;
        self.observe(current)
    }

    fn observe(&mut self, current: SurfaceSnapshot) -> Result<(), SurfaceSnapshot> {
        if self.armed && !current.available() && self.first_loss.is_none() {
            self.first_loss = Some(current);
        }
        self.first_loss.map_or(Ok(()), Err)
    }
}

struct ProbeSurface {
    window: objc2::rc::Retained<objc2_app_kit::NSPanel>,
    guard: SurfaceGuard,
}

#[derive(Debug)]
struct SurfaceBlocked {
    phase: &'static str,
    first_loss: SurfaceSnapshot,
    current: SurfaceSnapshot,
}

thread_local! {
    static SURFACE: std::cell::RefCell<Option<ProbeSurface>> = const { std::cell::RefCell::new(None) };
}

// Always samples the actual hosting panel, not another window in NSApp.
// Only the worker may turn this result into an unwind; never a Cocoa callback.
fn observe_surface(mtm: objc2::MainThreadMarker, phase: &'static str, arm: bool)
    -> (SurfaceSnapshot, Result<(), SurfaceBlocked>)
{
    SURFACE.with(|slot| {
        let mut slot = slot.borrow_mut();
        let surface = slot.as_mut().expect("probe surface");
        let window = &surface.window;
        let current = SurfaceSnapshot {
            mono_ns: player::clock::current_monotonic_ns(),
            window: window.windowNumber(),
            level: window.level(),
            active: objc2_app_kit::NSApplication::sharedApplication(mtm).isActive(),
            visible: window.isVisible(),
            occlusion: window.occlusionState(),
            on_active_space: window.isOnActiveSpace(),
            screen: window.screen().is_some(),
        };
        let result = if arm { surface.guard.arm(current) } else { surface.guard.observe(current) };
        if phase != "poll" || result.is_err() {
            eprintln!("APPLE_SURFACE phase={phase} mono_ns={} window={} level={} active={} visible={} occlusion={:?} on_active_space={} screen={} armed={} first_loss_ns={:?}",
                current.mono_ns, current.window, current.level, current.active, current.visible,
                current.occlusion, current.on_active_space, current.screen, surface.guard.armed,
                surface.guard.first_loss.map(|lost| lost.mono_ns));
        }
        (current, result.map_err(|first_loss| SurfaceBlocked { phase, first_loss, current }))
    })
}

fn require_surface(result: Result<(), SurfaceBlocked>) {
    if let Err(blocked) = result {
        eprintln!("APPLE_BLOCKED phase={} first_loss={:?} current={:?}; entire run invalid, no samples accepted",
            blocked.phase, blocked.first_loss, blocked.current);
        std::panic::panic_any(blocked);
    }
}

fn check_surface(phase: &'static str) {
    require_surface(dispatch2::run_on_main(move |mtm| observe_surface(mtm, phase, false).1));
}

pub(super) fn main() {
    use objc2::{MainThreadMarker, MainThreadOnly};
    use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSPanel, NSWindowStyleMask};
    use objc2_core_foundation::{CGPoint, CGRect, CGSize};
    let path = std::env::args().nth(1).expect("apple_play clip.mkv [--software] [--transport]");
    let software = std::env::args().any(|a| a == "--software");
    let transport = std::env::args().any(|a| a == "--transport");
    let bit_perfect = std::env::args().any(|a| a == "--bit-perfect");
    let audio_only = std::env::args().any(|a| a == "--audio-only");
    let audio_tail = std::env::args().any(|a| a == "--audio-tail-seek");
    let switch_audio = std::env::args().any(|a| a == "--switch-audio");
    let observe_source = std::env::args().any(|a| a == "--observe-source");
    let mtm = MainThreadMarker::new().unwrap();
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    app.finishLaunching();
    let frame = CGRect { origin: CGPoint { x: 40.0, y: 40.0 }, size: CGSize { width: 320.0, height: 192.0 } };
    let window = NSPanel::initWithContentRect_styleMask_backing_defer(
        NSPanel::alloc(mtm), frame, NSWindowStyleMask::Titled | NSWindowStyleMask::NonactivatingPanel,
        NSBackingStoreType::Buffered, false);
    window.setTitle(&objc2_foundation::NSString::from_str("EngineSync timing"));
    // An occluded layer can retain a stale readback. Keep this short
    // display probe visible while other applications have focus.
    window.setFloatingPanel(true);
    window.setHidesOnDeactivate(false);
    window.setCollectionBehavior(objc2_app_kit::NSWindowCollectionBehavior::CanJoinAllSpaces
        | objc2_app_kit::NSWindowCollectionBehavior::FullScreenAuxiliary
        | objc2_app_kit::NSWindowCollectionBehavior::CanJoinAllApplications);
    SURFACE.with(|slot| {
        *slot.borrow_mut() = Some(ProbeSurface { window: window.clone(), guard: SurfaceGuard::default() });
    });
    let view = window.contentView().unwrap();
    let native = AppleBackend::new();
    native.set_muted(true);
    unsafe { native.attach(std::ptr::from_ref(&*view).cast_mut().cast()); }
    native.set_frame([0.0, 0.0, 320.0, 192.0]);
    native.video_layer().setFrame(CGRect { origin: CGPoint { x: 0.0, y: 0.0 }, size: frame.size });
    let (surface_tx, surface_rx) = std::sync::mpsc::sync_channel(1);
    let surface_changed = block2::RcBlock::new(move |_: std::ptr::NonNull<objc2_foundation::NSNotification>| {
        let mtm = MainThreadMarker::new().expect("window notification off main thread");
        let (current, _) = observe_surface(mtm, "notification", false);
        if current.available() { let _ = surface_tx.try_send(()); }
    });
    // The callback captures only a Send channel; the panel stays on main.
    let _surface_observer = unsafe {
        objc2_foundation::NSNotificationCenter::defaultCenter()
            .addObserverForName_object_queue_usingBlock(
                Some(objc2_app_kit::NSWindowDidChangeOcclusionStateNotification),
                Some(&window), None, &surface_changed)
    };
    dispatch2::DispatchQueue::main().exec_async(|| {
        let mtm = MainThreadMarker::new().unwrap();
        let app = NSApplication::sharedApplication(mtm);
        for window in app.windows().iter() {
            window.orderFrontRegardless();
        }
    });
    let backend = Arc::new(Measured { native, audio_clock: Mutex::new(None), software });
    std::thread::spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if audio_only {
                measure_audio_only(path, backend, bit_perfect);
                return;
            }
            surface_rx.recv_timeout(Duration::from_secs(5))
                .expect("no visible AppKit surface; launch with apple_play.sh in a graphical session");
            require_surface(dispatch2::run_on_main(|mtm| observe_surface(mtm, "arm", true).1));
            if std::env::args().any(|a| a == "--check-surface-loss") {
                // A separate negative check: hide this actual panel, not a
                // mocked visibility value or a substitute video readback.
                dispatch2::run_on_main(|_| {
                    let window = SURFACE.with(|slot| slot.borrow().as_ref().expect("probe surface").window.clone());
                    window.orderOut(None);
                });
                check_surface("intentional_loss");
                panic!("surface-loss check did not block the invalid run");
            }
            if observe_source {
                observe_source_stalls(path, backend);
                return;
            }
            if audio_tail { measure_audio_tail(path, backend) }
            else { measure(path, backend, transport, bit_perfect, switch_audio) }
        }));
        if let Err(e) = &result { eprintln!("Apple timing smoke failed: {e:?}"); }
        dispatch2::run_on_main(|_| READBACK.with(|slot| { slot.borrow_mut().take(); }));
        let code = match &result {
            Ok(()) => 0,
            Err(error) if error.is::<SurfaceBlocked>() => 2,
            Err(_) => 1,
        };
        // LaunchServices' `open -W` status is not the application's exit code.
        if let Some(path) = std::env::var_os("APPLE_PLAY_EXIT_STATUS") {
            if let Err(error) = std::fs::write(path, code.to_string()) {
                eprintln!("Cannot write native probe exit status: {error}");
                std::process::exit(1);
            }
        }
        std::process::exit(code);
    });
    app.run();
}

fn observe_source_stalls(path: String, backend: Arc<Measured>) {
    let player = Player::open(&path, backend, Arc::new(codecs::context()), PlayerOptions::default(), |_| {});
    let open_until = Instant::now() + Duration::from_secs(20);
    while player.state().duration.is_none() && player.state().error.is_none() && Instant::now() < open_until {
        std::thread::sleep(Duration::from_millis(100));
    }
    let duration = player.state().duration.expect("movie duration");
    let seek_seconds = std::env::args().find_map(|arg| arg.strip_prefix("--seek-seconds=")?.parse::<u64>().ok()).unwrap_or(1780);
    let target = Duration::from_secs(seek_seconds).min(duration.saturating_sub(Duration::from_secs(2)));
    player.seek(target);
    let until = Instant::now() + Duration::from_secs(25);
    let start = Instant::now();
    let mut last = None;
    let mut last_report = Instant::now() - Duration::from_secs(2);
    while Instant::now() < until {
        let state = player.state();
        if last != Some(state.buffering) || last_report.elapsed() >= Duration::from_secs(2) {
            eprintln!("APPLE_SOURCE wall={:.3} position={:.3} buffering={} decoder={:?} signal={:?} audio={:?} dropped={} error={:?}",
                start.elapsed().as_secs_f64(), state.position.as_secs_f64(), state.buffering,
                state.video_decoder, state.video_dynamic_range, state.audio_output, state.dropped_frames, state.error);
            last = Some(state.buffering);
            last_report = Instant::now();
        }
        if state.error.is_some() || state.ended { break; }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Audio-only trial: no picture to read back, so the engine is run to the end
/// and the sink records what crossed into CoreAudio.
fn measure_audio_only(path: String, backend: Arc<Measured>, bit_perfect: bool) {
    let options = PlayerOptions {
        audio_mode: if bit_perfect { AudioOutputMode::BitPerfectPcm } else { AudioOutputMode::Auto },
        ..PlayerOptions::default()
    };
    let player = Player::open(&path, backend, Arc::new(codecs::context()), options, |_| {});
    let state = player.wait();
    eprintln!(
        "APPLE_AUDIO_ONLY ended={} error={:?} position={:?} duration={:?} output={:?}",
        state.ended, state.error, state.position, state.duration, state.audio_output
    );
    assert!(state.error.is_none(), "{state:?}");
}

fn measure(path: String, backend: Arc<Measured>, transport: bool, bit_perfect: bool, switch_audio: bool) {
    let options = PlayerOptions { audio_mode: if bit_perfect { AudioOutputMode::BitPerfectPcm } else { AudioOutputMode::Auto }, ..PlayerOptions::default() };
    let player = Player::open(&path, backend.clone(), Arc::new(codecs::context()), options, |_| {});
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut previous = (0isize, 0isize, 0.0f64);
    let mut offsets = Vec::new();
    let mut next_sample = Duration::from_millis(1008);
    let mut swapped = false;
    eprintln!("mono_ns,audio_s,engine_s,frames,dropped,delay_sum_ms,delta_frames,delta_delay_ms");
    loop {
        // Bracket the engine read so a descheduled probe cannot count
        // elapsed wall time between two snapshots as clock skew.
        let audio_before = backend.audio_clock.lock().as_ref().and_then(|c| c.now()).unwrap_or_default();
        let state = player.state();
        assert!(state.error.is_none(), "{state:?}");
        assert!(Instant::now() < deadline, "timing smoke timed out: {state:?}");
        let audio = backend.audio_clock.lock().as_ref().and_then(|c| c.now()).unwrap_or_default();
        if state.playing && !state.buffering && state.audio.is_some()
            && audio > Duration::from_secs(1) && state.duration.is_some_and(|end| state.position < end) {
            let margin = Duration::from_millis(40);
            assert!(state.position >= audio_before.saturating_sub(margin) && state.position <= audio + margin,
                "engine not on audio: {audio_before:?}..{audio:?}, {state:?}");
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let b = backend.clone();
        let surface = dispatch2::run_on_main(move |mtm| unsafe {
            observe_surface(mtm, "poll", false).1?;
            let renderer = b.native.video_layer().sampleBufferRenderer();
            let block = block2::RcBlock::new(move |metrics: *mut objc2_av_foundation::AVVideoPerformanceMetrics| {
                let snapshot = metrics.as_ref().map(|m| (m.totalNumberOfFrames(), m.numberOfDroppedFrames(), m.totalAccumulatedFrameDelay()));
                let _ = tx.send(snapshot);
            });
            renderer.loadVideoPerformanceMetricsWithCompletionHandler(&block);
            Ok(())
        });
        require_surface(surface);
        if let Some(metrics) = rx.recv_timeout(Duration::from_secs(2)).expect("renderer metrics timeout") {
            if metrics.0 != previous.0 || metrics.1 != previous.1 {
                let count = metrics.0 - previous.0;
                let delay = (metrics.2 - previous.2) * 1000.0;
                eprintln!("{},{:.9},{:.9},{},{},{:.6},{},{:.6}", player::clock::current_monotonic_ns(), audio.as_secs_f64(), state.position.as_secs_f64(), metrics.0, metrics.1, metrics.2 * 1000.0, count, delay);
                // The renderer may count queued frames and report no delay
                // data. These counters do not certify synchronization.
                previous = metrics;
            }
        }
        // There is no audio sample to compare after EOS. In particular,
        // the free-running tail clock must not schedule an 8.008 s sample
        // for the 8 s fixture after the native audio timebase has stopped.
        if !state.ended && !state.buffering && state.position >= next_sample
            && state.duration.is_none_or(|end| next_sample < end) {
            player.pause();
            let frozen = Instant::now() + Duration::from_secs(1);
            loop {
                let clock = backend.audio_clock.lock().clone().expect("audio clock");
                if clock.monotonic_ns_at(state.position).is_none() { break; }
                assert!(Instant::now() < frozen, "audio did not pause");
                std::thread::sleep(Duration::from_millis(1));
            }
            // Allow the renderer to finish its in-flight presentation at
            // the now-stationary timebase, then inspect its actual pixels.
            std::thread::sleep(Duration::from_millis(50));
            let audio_at = backend.audio_clock.lock().as_ref().and_then(|c| c.now()).unwrap();
            if offsets.is_empty() {
                eprintln!(
                    "APPLE_EDR wants_edr={} preferred_dynamic_range={:?} state_dynamic_range={:?}",
                    backend.native.wants_edr(),
                    backend.native.preferred_dynamic_range(),
                    state.video_dynamic_range,
                );
            }
            let frame = displayed_frame(backend.clone()).expect("renderer returned no readable displayed frame");
            let offset = frame as f64 * 40.0 - audio_at.as_secs_f64() * 1000.0;
            eprintln!("APPLE_FRAME audio_s={:.9} video_frame={frame} offset_ms={offset:.6} mono_ns={}",
                audio_at.as_secs_f64(), player::clock::current_monotonic_ns());
            offsets.push(offset);
            next_sample = Duration::from_secs(audio_at.as_secs() + 1) + Duration::from_millis(8);
            player.play();
        }
        if switch_audio && !swapped && state.position > Duration::from_millis(2200) {
            player.select_audio(Some(2));
            swapped = true;
        } else if transport && !swapped && state.position > Duration::from_millis(2200) {
            player.pause();
            let held = player.state().position;
            std::thread::sleep(Duration::from_millis(250));
            assert_eq!(player.state().position, held);
            // The next renderer sample (3.008 s) is already behind the 4.1 s
            // target, so the probe pauses and resumes within the synchronizer's
            // post-seek start window: that is what catches a resume which
            // leaves the timebase stopped ("engine not on audio").
            player.seek(Duration::from_millis(4100));
            player.play();
            swapped = true;
        }
        if state.ended { break; }
        std::thread::sleep(Duration::from_millis(5));
    }
    // The decoder's reordered tail must reach the screen at end of stream.
    let duration = player.state().duration.expect("duration");
    std::thread::sleep(Duration::from_millis(200));
    let last = ((duration.as_millis() / 40) as u32 - 1) % 256;
    let shown = displayed_frame(backend.clone());
    eprintln!("APPLE_EOS expected_frame={last} displayed={shown:?} mono_ns={}", player::clock::current_monotonic_ns());
    assert_eq!(shown, Some(last), "final reordered frame not displayed at end of stream");
    assert!(offsets.len() >= 4, "insufficient renderer readback samples: {offsets:?}");
    if switch_audio { assert_eq!(player.state().audio, Some(2), "soundtrack did not switch"); }
    eprintln!("Apple sampled offsets_ms={offsets:?} final_metrics={previous:?} transport={transport} switch_audio={switch_audio}");
    assert!(offsets.iter().all(|v| v.abs() <= 40.0), "displayed video/audio offset exceeds 40 ms: {offsets:?}");
    drop(player);
}

/// The fixture has eight seconds of barcode video and only three of audio.
/// This checks seek recovery, not continuous A/V presentation timing.
fn measure_audio_tail(path: String, backend: Arc<Measured>) {
    let player = Player::open(&path, backend.clone(), Arc::new(codecs::context()), PlayerOptions::default(), |_| {});
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let state = player.state();
        check_surface("poll");
        assert!(state.error.is_none(), "{state:?}");
        assert!(Instant::now() < deadline, "initial playback stalled: {state:?}");
        if !state.buffering && state.position >= Duration::from_secs(1) { break; }
        std::thread::sleep(Duration::from_millis(5));
    }
    player.seek(Duration::from_secs(6));
    loop {
        let state = player.state();
        check_surface("poll");
        assert!(state.error.is_none(), "{state:?}");
        assert!(Instant::now() < deadline, "audio-less seek stalled: {state:?}");
        assert!(!state.ended, "ended before the tail observation: {state:?}");
        if !state.buffering && state.position >= Duration::from_secs(7) { break; }
        std::thread::sleep(Duration::from_millis(5));
    }
    let native = backend.native.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    dispatch2::run_on_main(move |_| unsafe {
        use objc2_av_foundation::AVQueuedSampleBufferRendering;
        let renderer = native.video_layer().sampleBufferRenderer();
        eprintln!("APPLE_TAIL_RUNNING rate={} time={:?}", renderer.timebase().rate(), renderer.timebase().time());
        let block = block2::RcBlock::new(move |metrics: *mut objc2_av_foundation::AVVideoPerformanceMetrics| {
            let value = metrics.as_ref().map(|m| (m.totalNumberOfFrames(), m.numberOfDroppedFrames(), m.totalAccumulatedFrameDelay()));
            let _ = tx.send(value);
        });
        renderer.loadVideoPerformanceMetricsWithCompletionHandler(&block);
    });
    eprintln!("APPLE_TAIL_METRICS {:?} state={:?}", rx.recv_timeout(Duration::from_secs(2)).unwrap(), player.state());
    player.pause();
    let frozen = Instant::now() + Duration::from_secs(1);
    loop {
        let native = backend.native.clone();
        let stopped = dispatch2::run_on_main(move |_| unsafe {
            use objc2_av_foundation::AVQueuedSampleBufferRendering;
            native.video_layer().sampleBufferRenderer().timebase().rate() == 0.0
        });
        if stopped { break; }
        assert!(Instant::now() < frozen, "tail renderer did not pause");
        std::thread::sleep(Duration::from_millis(1));
    }
    std::thread::sleep(Duration::from_millis(50));
    let position = player.state().position;
    let frame = displayed_frame(backend).expect("no displayed video after seeking beyond audio");
    let offset_ms = f64::from(frame) * 40.0 - position.as_secs_f64() * 1000.0;
    eprintln!("APPLE_AUDIO_TAIL engine_s={:.9} frame={frame} offset_ms={offset_ms:.6}", position.as_secs_f64());
    assert!(offset_ms.abs() <= 40.0, "stale video timebase after audio-less seek: {offset_ms} ms");
    drop(player);
}

fn displayed_frame(backend: Arc<Measured>) -> Option<u32> {
    check_surface("before_readback");
    let frame = dispatch2::run_on_main(move |mtm| unsafe {
        use objc2_core_video::*;
        use objc2_av_foundation::AVQueuedSampleBufferRendering;
        let renderer = backend.native.video_layer().sampleBufferRenderer();
        let timebase = renderer.timebase();
        eprintln!("APPLE_READBACK ready={} status={:?} renderer_rate={} renderer_time={:?} mono_ns={} layer_frame={:?}",
            backend.native.video_layer().isReadyForDisplay(), renderer.status(), timebase.rate(), timebase.time(),
            player::clock::current_monotonic_ns(), backend.native.video_layer().frame());
        // Observe again in the same main-queue call as the pixel read.
        // A loss here is latched and rejected on the worker after readback.
        let _ = observe_surface(mtm, "readback", false);
        let pixel: Option<objc2::rc::Retained<CVPixelBuffer>> =
            objc2::msg_send![&*renderer, copyDisplayedPixelBuffer];
        let Some(pixel) = pixel else {
            return None;
        };
        let format = CVPixelBufferGetPixelFormatType(&pixel);
        let has_att = |name: &str| -> bool {
            #[link(name = "CoreVideo", kind = "framework")]
            unsafe extern "C" {
                fn CVBufferCopyAttachment(
                    buf: *const std::ffi::c_void,
                    key: *const objc2_core_foundation::CFString,
                    mode: *mut u32,
                ) -> *const CFType;
            }
            #[link(name = "CoreFoundation", kind = "framework")]
            unsafe extern "C" {
                fn CFRelease(cf: *const CFType);
            }
            let k = objc2_core_foundation::CFString::from_str(name);
            let p = CVBufferCopyAttachment(std::ptr::from_ref(&*pixel).cast(), &*k, std::ptr::null_mut());
            if p.is_null() {
                false
            } else {
                CFRelease(p);
                true
            }
        };
        let has_mdcv = has_att("MasteringDisplayColorVolume");
        let has_clli = has_att("ContentLightLevelInfo");
        let has_dovi = has_att("DolbyVisionRPUData");
        let att_text = |name: &str| -> Option<String> {
            #[link(name = "CoreVideo", kind = "framework")]
            unsafe extern "C" {
                fn CVBufferCopyAttachment(
                    buf: *const std::ffi::c_void,
                    key: *const objc2_core_foundation::CFString,
                    mode: *mut u32,
                ) -> *const CFType;
            }
            let key = objc2_core_foundation::CFString::from_str(name);
            let raw = CVBufferCopyAttachment(std::ptr::from_ref(&*pixel).cast(), &*key, std::ptr::null_mut());
            if raw.is_null() {
                return None;
            }
            // Copy rule: this reference releases the attachment on drop.
            let held = CFRetained::from_raw(std::ptr::NonNull::new_unchecked(raw.cast_mut()));
            held.downcast_ref::<objc2_core_foundation::CFString>().map(|text| text.to_string())
        };
        let (primaries, transfer, matrix) = (
            att_text("ColorPrimaries"),
            att_text("TransferFunction"),
            att_text("YCbCrMatrix"),
        );
        let compat = att_text("DolbyCompatibilityID");
        eprintln!(
            "APPLE_TAGS primaries={primaries:?} transfer={transfer:?} matrix={matrix:?} dovi_compat={compat:?}"
        );
        eprintln!(
            "APPLE_PIXEL format={format:#010x} width={} height={} planes={} mdcv={has_mdcv} clli={has_clli} dovi_rpu={has_dovi}",
            CVPixelBufferGetWidth(&pixel),
            CVPixelBufferGetHeight(&pixel),
            CVPixelBufferGetPlaneCount(&pixel)
        );
        let is_linear_10bit = matches!(
            format,
            t if t == kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange
                || t == kCVPixelFormatType_420YpCbCr10BiPlanarFullRange
                || t == u32::from_be_bytes(*b"ptv0")
                || t == u32::from_be_bytes(*b"ptf0")
                || t == u32::from_be_bytes(*b"x422")
                || t == u32::from_be_bytes(*b"xf22")
                || t == u32::from_be_bytes(*b"x444")
                || t == u32::from_be_bytes(*b"xf44")
        );
        let is_linear_8bit = matches!(
            format,
            t if t == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
                || t == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
                || t == u32::from_be_bytes(*b"422v")
                || t == u32::from_be_bytes(*b"422f")
                || t == u32::from_be_bytes(*b"444v")
                || t == u32::from_be_bytes(*b"444f")
                || t == kCVPixelFormatType_32BGRA
        );
        // Compressed Apple hardware formats like '&x42' (10-bit) or '&8v0' (8-bit):
        // keep 10-bit precision on transfer when the source is 10-bit or carries HDR/DV metadata!
        let want_10bit_transfer = ((format >> 16) & 0xFF) == u32::from(b'x') || has_mdcv || has_clli || has_dovi;
        let converted = if !is_linear_10bit && !is_linear_8bit {
            Some(READBACK.with(|slot| {
                let mut slot = slot.borrow_mut();
                let size = (CVPixelBufferGetWidth(&pixel), CVPixelBufferGetHeight(&pixel));
                if slot
                    .as_ref()
                    .is_none_or(|reader| reader.size != size || reader.ten_bit != want_10bit_transfer)
                {
                    *slot = Some(PixelReadback::new(size, want_10bit_transfer)?);
                }
                slot.as_ref()?.copy(&pixel)
            })?)
        } else {
            None
        };
        let pixel = converted.as_deref().unwrap_or(&pixel);
        let format = CVPixelBufferGetPixelFormatType(pixel);
        let ten_bit = matches!(
            format,
            t if t == kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange
                || t == kCVPixelFormatType_420YpCbCr10BiPlanarFullRange
                || t == u32::from_be_bytes(*b"x422")
                || t == u32::from_be_bytes(*b"xf22")
                || t == u32::from_be_bytes(*b"x444")
                || t == u32::from_be_bytes(*b"xf44")
        );
        if !ten_bit
            && format != kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
            && format != kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
            && format != u32::from_be_bytes(*b"422v")
            && format != u32::from_be_bytes(*b"422f")
            && format != u32::from_be_bytes(*b"444v")
            && format != u32::from_be_bytes(*b"444f")
            && format != kCVPixelFormatType_32BGRA
        {
            eprintln!("APPLE_READBACK unsupported_pixel_format={format:#010x}");
            return None;
        }
        let flags = CVPixelBufferLockFlags::ReadOnly;
        let status = CVPixelBufferLockBaseAddress(&pixel, flags);
        if status != 0 {
            eprintln!("APPLE_READBACK lock_failed={status} format={}", CVPixelBufferGetPixelFormatType(&pixel));
            return None;
        }
        let planar = CVPixelBufferGetPlaneCount(&pixel) > 0;
        let (base, stride) = if planar {
            (CVPixelBufferGetBaseAddressOfPlane(&pixel, 0), CVPixelBufferGetBytesPerRowOfPlane(&pixel, 0))
        } else {
            (CVPixelBufferGetBaseAddress(&pixel), CVPixelBufferGetBytesPerRow(&pixel))
        };
        let mut frame = 0;
        if !base.is_null() && CVPixelBufferGetWidth(&pixel) >= 128 && CVPixelBufferGetHeight(&pixel) >= 8 {
            for bit in 0..8 {
                let x = 8 + bit * 16;
                let address = base.cast::<u8>().add(4 * stride + x * if ten_bit { 2 } else if planar { 1 } else { 4 });
                let bright = if ten_bit {
                    address.cast::<u16>().read_unaligned() > 32768
                } else {
                    *address > 128
                };
                if bright { frame |= 1 << bit; }
            }
        }
        if let Some(path) = std::env::var_os("APPLE_FRAME_DUMP") {
            use std::io::Write as _;
            let width = CVPixelBufferGetWidth(&pixel) as usize;
            let height = CVPixelBufferGetHeight(&pixel) as usize;
            let bps = if ten_bit { 2 } else { 1 };
            let (base, stride) = if planar {
                (CVPixelBufferGetBaseAddressOfPlane(&pixel, 0), CVPixelBufferGetBytesPerRowOfPlane(&pixel, 0))
            } else {
                (CVPixelBufferGetBaseAddress(&pixel), CVPixelBufferGetBytesPerRow(&pixel))
            };
            if let Ok(mut file) = std::fs::File::create(&path) {
                if !base.is_null() {
                    for row in 0..height {
                        let start = base.cast::<u8>().add(row * stride);
                        let _ = file.write_all(std::slice::from_raw_parts(start, width * bps));
                    }
                    if planar && CVPixelBufferGetPlaneCount(&pixel) > 1 {
                        let (uv, uv_stride) = (
                            CVPixelBufferGetBaseAddressOfPlane(&pixel, 1),
                            CVPixelBufferGetBytesPerRowOfPlane(&pixel, 1),
                        );
                        if !uv.is_null() {
                            for row in 0..height.div_ceil(2) {
                                let start = uv.cast::<u8>().add(row * uv_stride);
                                let _ = file.write_all(std::slice::from_raw_parts(start, width * bps));
                            }
                        }
                    }
                }
            }
            eprintln!(
                "APPLE_FRAME_DUMP width={width} height={height} ten_bit={ten_bit} format={format:#010x} video_frame={frame}"
            );
        }
        CVPixelBufferUnlockBaseAddress(&pixel, flags);
        (!base.is_null()).then_some(frame)
    });
    eprintln!("APPLE_DISPLAYED mono_ns={} frame={frame:?}", player::clock::current_monotonic_ns());
    check_surface("after_readback");
    frame
}

// VideoToolbox's documented C API; no production dependency or source-frame
// access. All session use and destruction stay on AppKit's main thread.
#[link(name = "VideoToolbox", kind = "framework")]
unsafe extern "C" {
    fn VTPixelTransferSessionCreate(allocator: *const std::ffi::c_void, out: *mut *mut CFType) -> i32;
    fn VTPixelTransferSessionTransferImage(session: *const CFType, source: *const CVPixelBuffer, destination: *const CVPixelBuffer) -> i32;
    fn VTPixelTransferSessionInvalidate(session: *const CFType);
}

thread_local! {
    static READBACK: std::cell::RefCell<Option<PixelReadback>> = const { std::cell::RefCell::new(None) };
}

struct PixelReadback {
    session: CFRetained<CFType>,
    pixel: CFRetained<CVPixelBuffer>,
    size: (usize, usize),
    ten_bit: bool,
}

impl PixelReadback {
    fn new(size: (usize, usize), ten_bit: bool) -> Option<Self> {
        unsafe {
            let mut raw = std::ptr::null_mut();
            let status = VTPixelTransferSessionCreate(std::ptr::null(), &mut raw);
            if status != 0 {
                eprintln!("APPLE_READBACK transfer_create_failed={status}");
                return None;
            }
            let session = CFRetained::from_raw(std::ptr::NonNull::new(raw)?);
            let mut raw = std::ptr::null_mut();
            let dst_fmt = if ten_bit {
                objc2_core_video::kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange
            } else {
                objc2_core_video::kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
            };
            let status = objc2_core_video::CVPixelBufferCreate(
                None,
                size.0,
                size.1,
                dst_fmt,
                None,
                std::ptr::NonNull::from(&mut raw),
            );
            if status != 0 {
                eprintln!("APPLE_READBACK pixel_create_failed={status}");
                return None;
            }
            let pixel = CFRetained::from_raw(std::ptr::NonNull::new(raw)?);
            Some(Self {
                session,
                pixel,
                size,
                ten_bit,
            })
        }
    }

    fn copy(&self, source: &CVPixelBuffer) -> Option<CFRetained<CVPixelBuffer>> {
        let status = unsafe { VTPixelTransferSessionTransferImage(&*self.session, source, &*self.pixel) };
        if status != 0 { eprintln!("APPLE_READBACK transfer_failed={status}"); return None; }
        Some(self.pixel.clone())
    }
}

impl Drop for PixelReadback {
    fn drop(&mut self) {
        unsafe { VTPixelTransferSessionInvalidate(&*self.session); }
    }
}

#[cfg(test)]
mod surface_tests {
    use super::{SurfaceGuard, SurfaceSnapshot};
    use objc2_app_kit::NSWindowOcclusionState;

    fn snapshot(mono_ns: i64, active: bool, occlusion: usize) -> SurfaceSnapshot {
        SurfaceSnapshot { mono_ns, window: 7, level: 3, active, visible: true,
            occlusion: NSWindowOcclusionState(occlusion), on_active_space: true, screen: true }
    }

    #[test]
    fn stale_startup_visibility_does_not_admit_an_occluded_surface() {
        let mut guard = SurfaceGuard::default();
        assert!(guard.observe(snapshot(1, true, 8194)).is_ok());
        let unavailable = snapshot(2, true, 8192);
        assert_eq!(guard.arm(unavailable), Err(unavailable));
    }

    #[test]
    fn visibility_loss_invalidates_the_run_even_after_restoration() {
        let mut guard = SurfaceGuard::default();
        assert!(guard.arm(snapshot(1, true, 8194)).is_ok());
        let lost = snapshot(2, false, 8192);
        assert_eq!(guard.observe(lost), Err(lost));
        assert_eq!(guard.observe(snapshot(3, false, 8194)), Err(lost));
        assert_eq!(guard.arm(snapshot(4, true, 8194)), Err(lost));
    }

    #[test]
    fn inactive_but_visible_surface_remains_admissible() {
        let mut guard = SurfaceGuard::default();
        assert!(guard.arm(snapshot(1, true, 8194)).is_ok());
        assert!(guard.observe(snapshot(2, false, 8194)).is_ok());
    }
}
}

#[cfg(target_os = "macos")]
fn main() {
    macos_example::main();
}

#[cfg(not(target_os = "macos"))]
fn main() {}
