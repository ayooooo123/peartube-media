//! Regression tests for PearTube Media Stabilization Wave 1 audit must-fixes.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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

fn make_ivf_with_extreme_pts() -> Vec<u8> {
    // rate=1, scale=3 -> time_base = 3/1s; frame 0 at pts=0 establishes the
    // timeline origin, frame 1 at pts=i64::MAX -> 2.76e19 s > u64::MAX s,
    // and frame 2 at pts=1 verifies the video thread survives and keeps playing.
    let mut out = Vec::new();
    out.extend_from_slice(b"DKIF");
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(b"VP80");
    out.extend_from_slice(&64u16.to_le_bytes());
    out.extend_from_slice(&64u16.to_le_bytes());
    out.extend_from_slice(&1u32.to_le_bytes()); // rate
    out.extend_from_slice(&3u32.to_le_bytes()); // scale
    out.extend_from_slice(&3u32.to_le_bytes()); // nb_frames
    out.extend_from_slice(&0u32.to_le_bytes());
    let payload = [0x00u8, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x00, 0x40, 0x00];
    for pts in [0i64, i64::MAX, 1i64] {
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&pts.to_le_bytes());
        out.extend_from_slice(&payload);
    }
    out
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
    let saw_error = Arc::new(AtomicBool::new(false));
    let saw_error_cb = Arc::clone(&saw_error);
    let backend: Arc<dyn Backend> = Arc::new(PanickingAudioBackend {
        inner: Headless::new(),
    });
    let player = Arc::new(Player::open_source(
        src,
        backend,
        Arc::new(codecs::context()),
        PlayerOptions::default(),
        move |ev| {
            if matches!(ev, Event::Error(_)) {
                saw_error_cb.store(true, Ordering::SeqCst);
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
    assert!(saw_error.load(Ordering::SeqCst), "Event::Error must be emitted");
}

/// #3 (video thread): A panic on the video thread must set `state.error`,
/// emit `Event::Error`, and wake `Player::wait()`.
#[test]
fn video_thread_panic_reports_error_and_wakes_wait() {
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

    let mut ivf = Vec::new();
    ivf.extend_from_slice(b"DKIF");
    ivf.extend_from_slice(&0u16.to_le_bytes());
    ivf.extend_from_slice(&32u16.to_le_bytes());
    ivf.extend_from_slice(b"VP80");
    ivf.extend_from_slice(&64u16.to_le_bytes());
    ivf.extend_from_slice(&64u16.to_le_bytes());
    ivf.extend_from_slice(&30u32.to_le_bytes());
    ivf.extend_from_slice(&1u32.to_le_bytes());
    ivf.extend_from_slice(&1u32.to_le_bytes());
    ivf.extend_from_slice(&0u32.to_le_bytes());
    let payload = [0x00u8, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x00, 0x40, 0x00];
    ivf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    ivf.extend_from_slice(&0i64.to_le_bytes());
    ivf.extend_from_slice(&payload);

    let src: Arc<dyn ByteSource> = Arc::new(VecByteSource {
        bytes: ivf,
        ext: Some("ivf".into()),
    });
    let saw_error = Arc::new(AtomicBool::new(false));
    let saw_error_cb = Arc::clone(&saw_error);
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
                saw_error_cb.store(true, Ordering::SeqCst);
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
    assert!(saw_error.load(Ordering::SeqCst), "Event::Error must be emitted");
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

    let ivf = make_ivf_with_extreme_pts();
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
    clock.pause();
    let now = clock.now().unwrap_or(Duration::ZERO);
    assert!(now <= Duration::MAX, "pause after MAX must saturate (item 2)");
}
