//! Regression tests for PearTube Media Stabilization Wave 1 audit must-fixes.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak, mpsc};
use std::task::Poll;
use std::time::Duration;

use oxideav_core::{Packet, VideoFrame};
use player::backend::{
    AudioSink, Backend, Clock, PictureReady, ProducerId, SubtitleSink, VideoError, VideoMode,
    VideoOutput, VideoRequest, VideoSink, VideoTarget,
};
use player::{ByteSource, Event, Headless, Player, PlayerOptions};
use player::clock::FreeRunningClock;

fn make_pcm_wav(sample_rate: u32, channels: u16, num_frames: u32) -> Vec<u8> {
    let bits_per_sample: u16 = 16;
    let block_align = channels * (bits_per_sample / 8);
    let byte_rate = sample_rate * u32::from(block_align);
    let data_bytes = num_frames * u32::from(block_align);
    let riff_size = 36 + data_bytes;

    let mut out = Vec::with_capacity((44 + data_bytes) as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits_per_sample.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    out.resize(44 + data_bytes as usize, 0);
    out
}

fn make_ivf(pts: &[i64]) -> Vec<u8> {
    // rate=1, scale=3 -> time_base = 3/1s per tick. A pts of i64::MAX maps to
    // 2.76e19 s, beyond the media cap; such a frame's end must be rejected.
    let mut out = Vec::new();
    out.extend_from_slice(b"DKIF");
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(b"VP80");
    out.extend_from_slice(&64u16.to_le_bytes());
    out.extend_from_slice(&64u16.to_le_bytes());
    out.extend_from_slice(&1u32.to_le_bytes()); // rate
    out.extend_from_slice(&3u32.to_le_bytes()); // scale
    out.extend_from_slice(&(pts.len() as u32).to_le_bytes()); // nb_frames
    out.extend_from_slice(&0u32.to_le_bytes());
    let payload = [0x00u8, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x00, 0x40, 0x00];
    for &pts in pts {
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&pts.to_le_bytes());
        out.extend_from_slice(&payload);
    }
    out
}

/// A video+audio FLV clip (H.264 + AAC) built with system FFmpeg. FLV carries
/// its codec config in sequence headers (no `find_stream_info` read-ahead), so
/// a live, non-seekable source can serve it, and it is large enough to fill
/// the 256 KiB probe window so `probe_container` sees both streams.
fn make_av_clip() -> Vec<u8> {
    let path = std::env::temp_dir().join(format!(
        "peartube_stab_av_{}_{}.flv",
        std::process::id(),
        std::thread::current().name().unwrap_or("clip"),
    ));
    let status = std::process::Command::new(refcheck::system_ffmpeg())
        .args(["-nostdin", "-v", "error", "-y"])
        .args(["-f", "lavfi", "-i", "testsrc2=size=320x240:rate=30:duration=5"])
        .args(["-f", "lavfi", "-i", "sine=sample_rate=48000:duration=5"])
        .args(["-c:v", "libx264", "-preset", "ultrafast", "-crf", "28"])
        .args(["-c:a", "aac", "-b:a", "128k", "-f", "flv"])
        .arg(&path)
        .status()
        .expect("failed to run system ffmpeg");
    assert!(status.success(), "ffmpeg clip generation failed");
    let bytes = std::fs::read(&path).expect("failed to read generated clip");
    std::fs::remove_file(&path).expect("remove temp clip");
    bytes
}

struct VecByteSource {
    bytes: Vec<u8>,
    ext: Option<String>,
}

impl ByteSource for VecByteSource {
    fn size(&self) -> Option<u64> {
        Some(self.bytes.len() as u64)
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        let start = usize::try_from(offset).unwrap_or(self.bytes.len());
        if start >= self.bytes.len() {
            return Ok(0);
        }
        let take = buf.len().min(self.bytes.len() - start);
        buf[..take].copy_from_slice(&self.bytes[start..start + take]);
        Ok(take)
    }

    fn extension_hint(&self) -> Option<&str> {
        self.ext.as_deref()
    }
}

/// A video sink that panics on its first `output()` probe: a terminal failure
/// on the video thread.
struct PanickingVideoSink;
impl VideoSink for PanickingVideoSink {
    fn output(&self) -> VideoOutput {
        panic!("injected video thread panic");
    }
    fn poll_transition(&mut self, _: &VideoRequest) -> Poll<Result<VideoMode, VideoError>> {
        Poll::Pending
    }
    fn push_packet(
        &mut self,
        _: ProducerId,
        _: &mut Option<Packet>,
        _: Duration,
        _: bool,
    ) -> Result<(), VideoError> {
        Ok(())
    }
    fn push_frame(
        &mut self,
        _: ProducerId,
        _: &mut Option<VideoFrame>,
        _: Duration,
    ) -> Result<(), VideoError> {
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
        Poll::Ready(Ok(()))
    }
}

struct PanickingVideoBackend {
    inner: Arc<Headless>,
}
impl Backend for PanickingVideoBackend {
    fn audio(&self) -> Box<dyn AudioSink> {
        self.inner.audio()
    }
    fn video(&self, _clock: Arc<dyn Clock>) -> Box<dyn VideoSink> {
        Box::new(PanickingVideoSink)
    }
    fn subtitles(&self) -> Box<dyn SubtitleSink> {
        self.inner.subtitles()
    }
}

/// A compressed-video sink that accepts every pushed packet and counts them,
/// so a fake VP8 payload plays without a real decoder.
struct AcceptingCompressedVideoSink {
    ready: Option<PictureReady>,
    pushed: Arc<AtomicUsize>,
}
impl VideoSink for AcceptingCompressedVideoSink {
    fn output(&self) -> VideoOutput {
        VideoOutput {
            available: true,
            revision: 1,
        }
    }
    fn poll_transition(&mut self, req: &VideoRequest) -> Poll<Result<VideoMode, VideoError>> {
        if let VideoTarget::Compressed { ready, .. } = &req.target {
            self.ready = Some(ready.clone());
            return Poll::Ready(Ok(VideoMode::Compressed));
        }
        Poll::Ready(Ok(VideoMode::Frames))
    }
    fn push_packet(
        &mut self,
        _: ProducerId,
        packet: &mut Option<Packet>,
        pts: Duration,
        _: bool,
    ) -> Result<(), VideoError> {
        let _ = packet.take();
        self.pushed.fetch_add(1, Ordering::SeqCst);
        if let Some(ready) = self.ready.take() {
            ready.ready(pts);
        }
        Ok(())
    }
    fn push_frame(
        &mut self,
        _: ProducerId,
        frame: &mut Option<VideoFrame>,
        pts: Duration,
    ) -> Result<(), VideoError> {
        let _ = frame.take();
        if let Some(ready) = self.ready.take() {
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
    fn poll_finish(&mut self, _: ProducerId) -> Poll<Result<(), VideoError>> {
        Poll::Ready(Ok(()))
    }
}

struct CompressedBackend {
    headless: Arc<Headless>,
    pushed: Arc<AtomicUsize>,
}
impl Backend for CompressedBackend {
    fn audio(&self) -> Box<dyn AudioSink> {
        self.headless.audio()
    }
    fn video(&self, _: Arc<dyn Clock>) -> Box<dyn VideoSink> {
        Box::new(AcceptingCompressedVideoSink {
            ready: None,
            pushed: Arc::clone(&self.pushed),
        })
    }
    fn subtitles(&self) -> Box<dyn SubtitleSink> {
        self.headless.subtitles()
    }
}

fn wait_with_timeout(player: Arc<Player>, timeout: Duration) -> Result<player::State, &'static str> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let state = player.wait();
        let _ = tx.send(state);
    });
    rx.recv_timeout(timeout).map_err(|_| "Player::wait timed out")
}

/// #4: Non-ASCII paths where `len - 4` falls inside a multi-byte UTF-8 character
/// must not panic on the pipeline thread or hang `Player::wait()`.
#[test]
fn non_ascii_path_cue_check_does_not_panic_or_hang() {
    for bad_path in ["/nonexistent/Pokémon", "/nonexistent/音楽", "/nonexistent/曲12"] {
        let backend = Headless::new();
        let ctx = Arc::new(codecs::context());
        let player = Arc::new(Player::open(
            bad_path,
            backend,
            ctx,
            PlayerOptions::default(),
            |_| {},
        ));
        let state = wait_with_timeout(Arc::clone(&player), Duration::from_secs(5))
            .expect("non-ASCII path must report open error instead of panicking/hanging");
        assert!(
            state.error.is_some(),
            "nonexistent path {bad_path:?} should fail cleanly, got {state:?}"
        );
    }
}

/// #3 (pipeline thread): A panic on the pipeline thread must set `state.error`,
/// deliver `Event::Error`, and wake `Player::wait()`.
#[test]
fn pipeline_thread_panic_reports_error_and_wakes_wait() {
    struct PanickingAudioBackend {
        inner: Arc<Headless>,
    }
    impl Backend for PanickingAudioBackend {
        fn audio(&self) -> Box<dyn AudioSink> {
            panic!("injected pipeline panic in Backend::audio");
        }
        fn video(&self, clock: Arc<dyn Clock>) -> Box<dyn VideoSink> {
            self.inner.video(clock)
        }
        fn subtitles(&self) -> Box<dyn SubtitleSink> {
            self.inner.subtitles()
        }
    }

    let wav = make_pcm_wav(44_100, 2, 4_410);
    let src: Arc<dyn ByteSource> = Arc::new(VecByteSource {
        bytes: wav,
        ext: Some("wav".into()),
    });
    let (err_tx, err_rx) = mpsc::channel();
    let backend: Arc<dyn Backend> = Arc::new(PanickingAudioBackend {
        inner: Headless::new(),
    });
    let player = Arc::new(Player::open_source(
        src,
        backend,
        Arc::new(codecs::context()),
        PlayerOptions::default(),
        move |ev| {
            if let Event::Error(e) = ev {
                let _ = err_tx.send(e);
            }
        },
    ));
    let state = wait_with_timeout(Arc::clone(&player), Duration::from_secs(5))
        .expect("pipeline panic must wake Player::wait()");
    assert!(
        state
            .error
            .as_deref()
            .is_some_and(|e| e.contains("injected pipeline panic")),
        "expected pipeline panic error, got {:?}",
        state.error
    );
    // A terminal failure wakes `wait` before dispatching the error callback,
    // so observe the event on its own channel instead of requiring an
    // ordering opposite to the fix.
    let err = err_rx.recv_timeout(Duration::from_secs(5)).expect("Event::Error must be emitted");
    assert!(err.contains("injected pipeline panic"), "expected panic error, got {err:?}");
}

/// #3 (video thread): A panic on the video thread must set `state.error`,
/// emit `Event::Error`, and wake `Player::wait()`.
#[test]
fn video_thread_panic_reports_error_and_wakes_wait() {
    let ivf = make_ivf(&[0]);
    let src: Arc<dyn ByteSource> = Arc::new(VecByteSource {
        bytes: ivf,
        ext: Some("ivf".into()),
    });
    let (err_tx, err_rx) = mpsc::channel();
    let backend: Arc<dyn Backend> = Arc::new(PanickingVideoBackend {
        inner: Headless::new(),
    });
    let player = Arc::new(Player::open_source(
        src,
        backend,
        Arc::new(codecs::context()),
        PlayerOptions::default(),
        move |ev| {
            if let Event::Error(e) = ev {
                let _ = err_tx.send(e);
            }
        },
    ));
    let state = wait_with_timeout(Arc::clone(&player), Duration::from_secs(5))
        .expect("video thread panic must wake Player::wait()");
    assert!(
        state
            .error
            .as_deref()
            .is_some_and(|e| e.contains("injected video thread panic")),
        "expected video thread panic error, got {:?}",
        state.error
    );
    // A terminal failure wakes `wait` before dispatching the error callback,
    // so observe the event on its own channel instead of requiring an
    // ordering opposite to the fix.
    let err = err_rx.recv_timeout(Duration::from_secs(5)).expect("Event::Error must be emitted");
    assert!(err.contains("injected video thread panic"), "expected panic error, got {err:?}");
}

/// #1: Seeking to `Duration::MAX` must clamp safely and never panic on `Duration` addition overflow.
#[test]
fn seek_duration_max_does_not_overflow_or_hang() {
    let wav = make_pcm_wav(44_100, 2, 22_050); // 0.5 s
    let src: Arc<dyn ByteSource> = Arc::new(VecByteSource {
        bytes: wav,
        ext: Some("wav".into()),
    });
    let backend = Headless::new();
    let player = Arc::new(Player::open_source(
        src,
        backend,
        Arc::new(codecs::context()),
        PlayerOptions::default(),
        |_| {},
    ));
    player.seek(Duration::MAX);
    let state = wait_with_timeout(Arc::clone(&player), Duration::from_secs(5))
        .expect("seek(Duration::MAX) must not panic/hang");
    assert!(state.error.is_none(), "seek(Duration::MAX) should not fail: {:?}", state.error);
    assert!(state.ended);
}

/// #2: Container-derived seconds exceeding `u64::MAX` (IVF scale=3, rate=1, pts=i64::MAX)
/// must not panic in `Duration::from_secs_f64`.
#[test]
fn extreme_ivf_pts_does_not_panic_in_duration_conversion() {
    let ivf = make_ivf(&[0, i64::MAX, 1]);
    let src: Arc<dyn ByteSource> = Arc::new(VecByteSource {
        bytes: ivf,
        ext: Some("ivf".into()),
    });
    let pushed = Arc::new(AtomicUsize::new(0));
    let backend: Arc<dyn Backend> = Arc::new(CompressedBackend {
        headless: Headless::new(),
        pushed: Arc::clone(&pushed),
    });
    let player = Arc::new(Player::open_source(
        src,
        backend,
        Arc::new(codecs::context()),
        PlayerOptions::default(),
        |_| {},
    ));
    let state = wait_with_timeout(Arc::clone(&player), Duration::from_secs(5))
        .expect("extreme IVF PTS must not panic or hang");
    assert!(
        state.error.is_none(),
        "extreme IVF PTS should drop bad timestamp without panicking, got {:?}",
        state.error
    );
    assert!(state.ended);
    assert_eq!(
        pushed.load(Ordering::SeqCst),
        2,
        "video thread must survive extreme PTS frame and still push both valid frames"
    );
}

/// #2b: The bad end FIRST (before any good data establishes a trusted end)
/// must be rejected so the good frames still play out to a finite tail.
#[test]
fn bad_packet_end_first_does_not_poison_trusted_end() {
    // `i64::MAX` * 3 s far exceeds the media cap and must be dropped. The
    // late frame (pts 20 -> 60 s) is representable but jumps away from the
    // good frames (0 s, 3 s) by more than MAX_JUMP_SECS, so the trusted end
    // must stay on the continuous 3 s timeline. If the invalid first end
    // seeded `trusted_end`, the EOF tail would run to the outlier's 60 s
    // (or past it) instead of being bounded to the good tail.
    let ivf = make_ivf(&[i64::MAX, 0, 1, 20]);
    let src: Arc<dyn ByteSource> = Arc::new(VecByteSource {
        bytes: ivf,
        ext: Some("ivf".into()),
    });
    let pushed = Arc::new(AtomicUsize::new(0));
    let backend: Arc<dyn Backend> = Arc::new(CompressedBackend {
        headless: Headless::new(),
        pushed: Arc::clone(&pushed),
    });
    let player = Arc::new(Player::open_source(
        src,
        backend,
        Arc::new(codecs::context()),
        PlayerOptions::default(),
        |_| {},
    ));
    let state = wait_with_timeout(Arc::clone(&player), Duration::from_secs(8))
        .expect("bad first end must not panic or hang");
    assert!(
        state.error.is_none(),
        "bad first end should be dropped without panicking, got {:?}",
        state.error
    );
    assert!(state.ended, "bad first end must still reach EOF");
    assert!(
        state.position < Duration::from_secs(15),
        "EOF tail must stay on the continuous timeline, not the 60 s outlier, got {:?}",
        state.position
    );
    assert!(
        pushed.load(Ordering::SeqCst) >= 3,
        "the good frames and the representable late frame must still reach the sink"
    );
}

/// N2: Calling player controls synchronously inside an `Event::Changed` callback
/// must not deadlock on `last_changed`.
#[test]
fn changed_callback_calling_player_controls_does_not_deadlock() {
    let wav = make_pcm_wav(44_100, 2, 22_050);
    let src: Arc<dyn ByteSource> = Arc::new(VecByteSource {
        bytes: wav,
        ext: Some("wav".into()),
    });
    let player_slot: Arc<OnceLock<Weak<Player>>> = Arc::new(OnceLock::new());
    let slot_cb = Arc::clone(&player_slot);
    let reentered = Arc::new(AtomicUsize::new(0));
    let reentered_cb = Arc::clone(&reentered);

    let player = Arc::new(Player::open_source(
        src,
        Headless::new(),
        Arc::new(codecs::context()),
        PlayerOptions::default(),
        move |ev| {
            if matches!(ev, Event::Changed)
                && let Some(p) = slot_cb.get().and_then(|w| w.upgrade())
                && reentered_cb.fetch_add(1, Ordering::SeqCst) == 0
            {
                p.pause();
                p.select_subtitle(None);
                p.play();
            }
        },
    ));
    let _ = player_slot.set(Arc::downgrade(&player));

    let p_trigger = Arc::clone(&player);
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(120));
        p_trigger.select_subtitle(None);
        let _ = tx.send(());
    });
    rx.recv_timeout(Duration::from_secs(5))
        .expect("Event::Changed callback calling player controls deadlocked");

    let state = wait_with_timeout(Arc::clone(&player), Duration::from_secs(5))
        .expect("player must finish after re-entrant Changed callback");
    assert!(reentered.load(Ordering::SeqCst) >= 1, "callback must have re-entered");
    assert!(state.error.is_none(), "unexpected error: {:?}", state.error);
}

/// N1: Dropping `Player` on the thread that owns the main-queue gate while the
/// pipeline is blocked inside `Backend::try_audio()` must cancel setup and
/// finish `Player::drop` promptly instead of deadlocking.
#[test]
fn drop_while_audio_setup_waits_on_caller_queue_cancels_without_deadlock() {
    use parking_lot::{Condvar, Mutex};

    struct BlockingAudioBackend {
        inner: Arc<Headless>,
        in_audio: Arc<(Mutex<bool>, Condvar)>,
        cancelled: Arc<(Mutex<bool>, Condvar)>,
    }

    impl Backend for BlockingAudioBackend {
        fn audio(&self) -> Box<dyn AudioSink> {
            self.inner.audio()
        }

        fn try_audio(&self) -> Option<Box<dyn AudioSink>> {
            {
                let mut entered = self.in_audio.0.lock();
                *entered = true;
                self.in_audio.1.notify_all();
            }
            let mut cancelled = self.cancelled.0.lock();
            while !*cancelled {
                self.cancelled.1.wait(&mut cancelled);
            }
            None
        }

        fn cancel(&self) {
            let mut cancelled = self.cancelled.0.lock();
            *cancelled = true;
            self.cancelled.1.notify_all();
        }

        fn video(&self, clock: Arc<dyn Clock>) -> Box<dyn VideoSink> {
            self.inner.video(clock)
        }

        fn subtitles(&self) -> Box<dyn SubtitleSink> {
            self.inner.subtitles()
        }
    }

    let wav = make_pcm_wav(44_100, 2, 4_410);
    let src: Arc<dyn ByteSource> = Arc::new(VecByteSource {
        bytes: wav,
        ext: Some("wav".into()),
    });
    let in_audio = Arc::new((Mutex::new(false), Condvar::new()));
    let cancelled = Arc::new((Mutex::new(false), Condvar::new()));
    let backend: Arc<dyn Backend> = Arc::new(BlockingAudioBackend {
        inner: Headless::new(),
        in_audio: Arc::clone(&in_audio),
        cancelled: Arc::clone(&cancelled),
    });

    let player = Player::open_source(
        src,
        backend,
        Arc::new(codecs::context()),
        PlayerOptions::default(),
        |_| {},
    );

    // Wait until the pipeline thread is parked inside `try_audio()`.
    {
        let mut entered = in_audio.0.lock();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !*entered {
            assert!(
                !in_audio.1.wait_until(&mut entered, deadline).timed_out(),
                "pipeline never reached try_audio"
            );
        }
    }

    // Drop on a bounded timer thread so a regression fails cleanly instead of hanging CI.
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        drop(player);
        let _ = tx.send(());
    });
    rx.recv_timeout(Duration::from_secs(5))
        .expect("Player::drop deadlocked waiting on blocked Backend::try_audio");
}

/// N4: Standalone `.cue` files exceeding `MAX_CUE_BYTES` with UTF-8 straddling
/// the cap must fail with an explicit size error instead of panicking.
#[test]
fn oversized_standalone_cue_file_reports_error_without_panicking() {
    let dir = std::env::temp_dir().join(format!("peartube-cue-n4-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let cue_path = dir.join("oversized.cue");
    let mut content = String::from("FILE \"album.flac\" WAVE\nREM ");
    while content.len() < 256 * 1024 - 1 {
        content.push('a');
    }
    content.push('é');
    std::fs::write(&cue_path, &content).expect("write oversized cue");

    let player = Arc::new(Player::open(
        cue_path.to_str().expect("utf8 path"),
        Headless::new(),
        Arc::new(codecs::context()),
        PlayerOptions::default(),
        |_| {},
    ));
    let state = wait_with_timeout(Arc::clone(&player), Duration::from_secs(5))
        .expect("oversized CUE must not panic or hang");
    std::fs::remove_file(&cue_path).expect("remove temp cue");
    std::fs::remove_dir(&dir).expect("remove temp dir");

    assert!(
        state
            .error
            .as_deref()
            .is_some_and(|e| e.contains("CUE sheet exceeds")),
        "expected oversized CUE error, got {:?}",
        state.error
    );
}
#[test]
fn free_running_clock_max_position_pause_does_not_overflow() {
    let clock = FreeRunningClock::new();
    clock.set_position(Duration::MAX);
    clock.play();
    // The clock must advance while playing; pause then saturates the add.
    std::thread::sleep(Duration::from_millis(20));
    clock.pause();
    assert_eq!(clock.now(), Some(Duration::MAX), "pause after MAX must saturate (item 2)");
}

/// #3: A terminal failure wakes `Player::wait` before the error callback runs:
/// `wait` must return even while `on_event(Error)` is parked on the pipeline.
#[test]
fn wait_wakes_before_blocking_terminal_callback() {
    use parking_lot::{Condvar, Mutex};

    /// Releases the parked error callback on drop, so a failing assertion
    /// still lets the pipeline unwind instead of deadlocking `Player::drop`.
    struct ReleaseOnDrop(Arc<(Mutex<bool>, Condvar)>);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            let mut released = self.0.0.lock();
            *released = true;
            self.0.1.notify_all();
        }
    }

    /// A source that blocks on its first read until released, then serves the
    /// IVF. Holding the first read back keeps the pipeline in the probe so the
    /// test can park `wait` before the terminal failure fires.
    struct StartGatedSource {
        ivf: Vec<u8>,
        gate: Arc<(Mutex<bool>, Condvar)>,
    }
    impl ByteSource for StartGatedSource {
        fn size(&self) -> Option<u64> {
            Some(self.ivf.len() as u64)
        }
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
            let mut g = self.gate.0.lock();
            while !*g {
                self.gate.1.wait(&mut g);
            }
            drop(g);
            let start = usize::try_from(offset).unwrap_or(self.ivf.len());
            if start >= self.ivf.len() {
                return Ok(0);
            }
            let take = buf.len().min(self.ivf.len() - start);
            buf[..take].copy_from_slice(&self.ivf[start..start + take]);
            Ok(take)
        }
    }

    let (entered_tx, entered_rx) = mpsc::channel();
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let release_cb = Arc::clone(&release);
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let pts: Vec<i64> = (0..14_000).collect();
    let src: Arc<dyn ByteSource> = Arc::new(StartGatedSource {
        ivf: make_ivf(&pts),
        gate: Arc::clone(&gate),
    });
    let backend: Arc<dyn Backend> = Arc::new(PanickingVideoBackend {
        inner: Headless::new(),
    });
    let player = Arc::new(Player::open_source(
        src,
        backend,
        Arc::new(codecs::context()),
        PlayerOptions::default(),
        move |ev| {
            if matches!(ev, Event::Error(_)) {
                let _ = entered_tx.send(());
                // Park the callback until the test observes `wait` return.
                let mut released = release_cb.0.lock();
                while !*released {
                    release_cb.1.wait(&mut released);
                }
            }
        },
    ));
    // Released on every exit path (including an assertion failure) so the
    // parked callback never deadlocks `Player::drop`.
    let _release_guard = ReleaseOnDrop(Arc::clone(&release));

    // Park `wait` first: the source gate holds the pipeline in the probe, so
    // the terminal failure cannot fire yet and `wait` blocks on the condvar.
    let waiter = Arc::clone(&player);
    let (state_tx, state_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let state = waiter.wait();
        let _ = state_tx.send(state);
    });
    // Give the waiter time to reach `condvar.wait` before the failure fires.
    std::thread::sleep(Duration::from_millis(100));

    // Release the source: the probe completes, the video thread panics, and
    // `set_error` notifies the condvar before the (now blocking) error callback.
    {
        let mut g = gate.0.lock();
        *g = true;
        gate.1.notify_all();
    }

    // The terminal callback is now parked; `wait` must still have returned via
    // the notify that precedes the callback.
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("terminal callback must run");
    let state = state_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("wait must wake before the blocked terminal callback");
    assert!(state.error.is_some(), "terminal failure must be reported");
}

/// #3: With a live source and a failed but not-yet-dropped Player, a terminal
/// failure must cancel the blocked source read (proved by explicit read_at
/// entry/exit signals) and retire a surviving audio lane before `Player::drop`.
#[test]
fn terminal_failure_stops_live_demux_read_before_drop() {
    use parking_lot::{Condvar, Mutex};

    /// Releases the parked error callback on drop, so a failing assertion
    /// still lets the pipeline unwind instead of deadlocking `Player::drop`.
    struct ReleaseOnDrop(Arc<(Mutex<bool>, Condvar)>);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            let mut released = self.0.0.lock();
            *released = true;
            self.0.1.notify_all();
        }
    }

    struct GatedLiveSource {
        bytes: Vec<u8>,
        cancelled: Arc<(Mutex<bool>, Condvar)>,
        entered: Arc<(Mutex<bool>, Condvar)>,
        exited: Arc<(Mutex<bool>, Condvar)>,
        cancel_count: Arc<AtomicUsize>,
    }
    impl ByteSource for GatedLiveSource {
        fn size(&self) -> Option<u64> {
            None // live: unbounded
        }
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
            let start = usize::try_from(offset).unwrap_or(self.bytes.len());
            if start < self.bytes.len() {
                let take = buf.len().min(self.bytes.len() - start);
                buf[..take].copy_from_slice(&self.bytes[start..start + take]);
                return Ok(take);
            }
            // Past the delivered bytes: signal entry, then park like a live
            // stream until `cancel` unblocks us.
            {
                let mut entered = self.entered.0.lock();
                *entered = true;
                self.entered.1.notify_all();
            }
            let mut cancelled = self.cancelled.0.lock();
            while !*cancelled {
                self.cancelled.1.wait(&mut cancelled);
            }
            {
                let mut exited = self.exited.0.lock();
                *exited = true;
                self.exited.1.notify_all();
            }
            Err(std::io::Error::other("cancelled"))
        }
        fn cancel(&self) {
            self.cancel_count.fetch_add(1, Ordering::SeqCst);
            let mut cancelled = self.cancelled.0.lock();
            *cancelled = true;
            self.cancelled.1.notify_all();
        }
    }

    // A video+audio clip delivers both lanes: the audio lane survives the
    // video failure and must be retired (woken), not left blocked on the read.
    let clip = make_av_clip();
    assert!(
        clip.len() >= 256 * 1024,
        "clip must fill the probe window, got {} bytes",
        clip.len()
    );
    let cancelled = Arc::new((Mutex::new(false), Condvar::new()));
    let entered = Arc::new((Mutex::new(false), Condvar::new()));
    let exited = Arc::new((Mutex::new(false), Condvar::new()));
    let cancel_count = Arc::new(AtomicUsize::new(0));
    let src: Arc<dyn ByteSource> = Arc::new(GatedLiveSource {
        bytes: clip,
        cancelled,
        entered: Arc::clone(&entered),
        exited: Arc::clone(&exited),
        cancel_count: Arc::clone(&cancel_count),
    });
    let backend: Arc<dyn Backend> = Arc::new(PanickingVideoBackend {
        inner: Headless::new(),
    });
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let release_cb = Arc::clone(&release);
    let callback_entered = Arc::new((Mutex::new(false), Condvar::new()));
    let callback_entered_cb = Arc::clone(&callback_entered);
    let player = Player::open_source(
        src,
        backend,
        Arc::new(codecs::context()),
        PlayerOptions::default(),
        move |ev| {
            if matches!(ev, Event::Error(_)) {
                // Signal the callback entered, dropping the guard first so the
                // test can observe it (holding it while parked would deadlock),
                // then park the video thread so the teardown's first join would
                // block on it.
                {
                    let mut entered = callback_entered_cb.0.lock();
                    *entered = true;
                    callback_entered_cb.1.notify_all();
                }
                let mut released = release_cb.0.lock();
                while !*released {
                    release_cb.1.wait(&mut released);
                }
            }
        },
    );
    let _release_guard = ReleaseOnDrop(Arc::clone(&release));

    // One thread owns the player end-to-end: it waits for the terminal state
    // and then drops it (its last owner), so `Player::drop` runs there and we
    // can observe whether it completes instead of hanging on a survivor lane.
    let (state_tx, state_rx) = mpsc::channel();
    let (dropped_tx, dropped_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let state = player.wait();
        let _ = state_tx.send(state);
        drop(player);
        let _ = dropped_tx.send(());
    });

    let state = state_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("video panic on a live source must wake Player::wait()");
    assert!(
        state
            .error
            .as_deref()
            .is_some_and(|e| e.contains("injected video thread panic")),
        "expected video panic error, got {:?}",
        state.error
    );

    // The demux actually entered the blocked read, the terminal callback
    // parked, and the failure canceled the read BEFORE drop (the Player is
    // still alive here).
    {
        let mut e = entered.0.lock();
        while !*e {
            entered.1.wait(&mut e);
        }
    }
    {
        let mut e = callback_entered.0.lock();
        while !*e {
            callback_entered.1.wait(&mut e);
        }
    }
    assert_eq!(
        cancel_count.load(Ordering::SeqCst),
        1,
        "terminal failure must cancel the blocked live read exactly once before drop"
    );
    {
        let mut e = exited.0.lock();
        while !*e {
            exited.1.wait(&mut e);
        }
    }

    // Release the parked callback so the video thread returns and the pipeline
    // can finish its teardown.
    {
        let mut released = release.0.lock();
        *released = true;
        release.1.notify_all();
    }

    // The owner thread's drop joins the surviving audio lane, which is blocked
    // on the live read. It must have been retired (woken) by the terminal
    // teardown before the first join, not left blocked: a hang here means the
    // survivor was not retired.
    dropped_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("surviving audio lane must be retired, not left blocked on the read");
}
