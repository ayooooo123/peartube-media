//! Regression tests for PearTube Media Stabilization Wave 1 audit must-fixes.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak, mpsc};
use std::task::Poll;
use std::time::Duration;

use oxideav_core::{ChannelLayout, Packet, VideoFrame};
use parking_lot::{Condvar, Mutex};
use player::backend::{
    AudioSink, Backend, Clock, PictureReady, ProducerId, SinkError, SubtitleImage, SubtitleSink,
    VideoError, VideoMode, VideoOutput, VideoRequest, VideoSink, VideoTarget,
};
use player::{
    AudioOutputMode, ByteSource, Event, FrameRateMode, Headless, PcmFormat, PcmSlice, Player,
    PlayerOptions,
};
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

/// A seekable Matroska clip (H.264 + AAC + WebVTT) built with system FFmpeg,
/// served from a sized source. No live container in this tree carries a
/// subtitle track, so the subtitle-retirement test uses this seekable source;
/// the production teardown it exercises is the same for live and sized input.
fn make_avs_clip() -> Vec<u8> {
    let path = std::env::temp_dir().join(format!(
        "peartube_stab_avs_{}_{}.mkv",
        std::process::id(),
        std::thread::current().name().unwrap_or("clip"),
    ));
    let srt = std::env::temp_dir().join(format!(
        "peartube_stab_avs_{}_{}.srt",
        std::process::id(),
        std::thread::current().name().unwrap_or("clip"),
    ));
    std::fs::write(&srt, "1\n00:00:01,000 --> 00:00:02,000\nline one\n\n").expect("write temp srt");
    let status = std::process::Command::new(refcheck::system_ffmpeg())
        .args(["-nostdin", "-v", "error", "-y"])
        .args(["-f", "lavfi", "-i", "testsrc2=size=320x240:rate=30:duration=5"])
        .args(["-f", "lavfi", "-i", "sine=sample_rate=48000:duration=5"])
        .args(["-i"])
        .arg(&srt)
        .args(["-map", "0", "-map", "1", "-map", "2"])
        .args(["-c:v", "libx264", "-preset", "ultrafast", "-crf", "28"])
        .args(["-c:a", "aac", "-b:a", "128k"])
        .args(["-c:s", "webvtt"])
        .args(["-f", "matroska"])
        .arg(&path)
        .status()
        .expect("failed to run system ffmpeg");
    assert!(status.success(), "ffmpeg clip generation failed");
    let bytes = std::fs::read(&path).expect("failed to read generated clip");
    std::fs::remove_file(&path).expect("remove temp clip");
    std::fs::remove_file(&srt).expect("remove temp srt");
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

/// A video sink that panics on its first `output()` probe — or, when a gate
/// is given, only once the demux read has entered (`entered`) — producing a
/// terminal failure on the video thread.
struct PanickingVideoSink {
    entered: Option<Arc<(Mutex<bool>, Condvar)>>,
}
impl VideoSink for PanickingVideoSink {
    fn output(&self) -> VideoOutput {
        if let Some(entered) = &self.entered {
            let mut gate = entered.0.lock();
            while !*gate {
                entered.1.wait(&mut gate);
            }
        }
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

/// Where the video sink parks before its terminal panic: at its first
/// `output()` probe (the video pipe never primes, so the transport stays
/// buffering and the master clock holds), or once it has shown one decoded
/// frame (the pipe is primed and the clock runs).
#[derive(Clone, Copy)]
enum VideoParkStage {
    Output,
    Frame,
}

/// A frames video sink that shows one decoded frame — priming the video pipe
/// so the transport leaves its buffering hold and the clock runs — and then
/// parks in the next `push_frame` until the gate opens, where it panics. The
/// parked thread keeps the video pipe live, so the subtitle retirement test
/// can first observe a cue rendered and then retire the lane before joining.
struct FrameParkingVideoSink {
    gate: Arc<(Mutex<bool>, Condvar)>,
    ready: Option<PictureReady>,
    pushed: AtomicUsize,
}
impl VideoSink for FrameParkingVideoSink {
    fn output(&self) -> VideoOutput {
        VideoOutput {
            revision: 0,
            available: true,
        }
    }
    fn poll_transition(&mut self, req: &VideoRequest) -> Poll<Result<VideoMode, VideoError>> {
        match &req.target {
            VideoTarget::Frames { ready, .. } => {
                self.ready = Some(ready.clone());
                Poll::Ready(Ok(VideoMode::Frames))
            }
            VideoTarget::Retired => Poll::Ready(Ok(VideoMode::Retired)),
            VideoTarget::Compressed { .. } => Poll::Ready(Err(VideoError::Unsupported)),
        }
    }
    fn push_packet(
        &mut self,
        _: ProducerId,
        _: &mut Option<Packet>,
        _: Duration,
        _: bool,
    ) -> Result<(), VideoError> {
        Err(VideoError::Unsupported)
    }
    fn push_frame(
        &mut self,
        _: ProducerId,
        frame: &mut Option<VideoFrame>,
        pts: Duration,
    ) -> Result<(), VideoError> {
        // The first frame primes the pipe; every later one parks until the
        // gate opens and then panics, keeping the video worker live.
        if let Some(ready) = self.ready.take() {
            ready.ready(pts);
        }
        let _ = frame.take();
        if self.pushed.fetch_add(1, Ordering::SeqCst) == 0 {
            return Ok(());
        }
        let mut gate = self.gate.0.lock();
        while !*gate {
            self.gate.1.wait(&mut gate);
        }
        panic!("injected video thread panic");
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

/// Signals a subtitle lane's activity (a cue actually rendered) and its drop,
/// so a test can observe the lane both opening its decoder and producing a cue
/// (`shown`) and retiring (dropping its sink).
struct SubtitleProbe {
    shown: AtomicUsize,
    dropped: AtomicUsize,
}

/// Wraps a subtitle sink and signals each cue shown and its own drop, so a
/// test can observe the subtitle lane becoming active (a cue rendered) and
/// retiring (its sink dropped) while the video thread is parked in its error
/// callback.
struct SignalingSubtitleSink {
    inner: Box<dyn SubtitleSink>,
    probe: Arc<SubtitleProbe>,
}
impl SubtitleSink for SignalingSubtitleSink {
    fn show(&mut self, images: &[SubtitleImage], video_width: u32, video_height: u32) {
        self.probe.shown.fetch_add(1, Ordering::SeqCst);
        self.inner.show(images, video_width, video_height);
    }
}
impl Drop for SignalingSubtitleSink {
    fn drop(&mut self) {
        self.probe.dropped.fetch_add(1, Ordering::SeqCst);
    }
}

/// Backend whose video sink panics (on probe, or gated on the demux read
/// entry when a gate is given), and which captures the playback clock so a
/// test can observe the audio lane leading and therefore its later retirement.
/// When `subtitle_probe` is set, the subtitle sink signals each cue shown and
/// its drop so the test can observe the subtitle lane becoming active and then
/// retiring.
struct PanickingVideoBackend {
    inner: Arc<Headless>,
    clock: Arc<Mutex<Option<Arc<dyn Clock>>>>,
    entered: Option<Arc<(Mutex<bool>, Condvar)>>,
    subtitle_probe: Option<Arc<SubtitleProbe>>,
    park: VideoParkStage,
}
impl Backend for PanickingVideoBackend {
    fn audio(&self) -> Box<dyn AudioSink> {
        self.inner.audio()
    }
    fn video_with_frame_rate(
        &self,
        clock: Arc<dyn Clock>,
        _mode: FrameRateMode,
    ) -> Box<dyn VideoSink> {
        *self.clock.lock() = Some(Arc::clone(&clock));
        match self.park {
            VideoParkStage::Output => Box::new(PanickingVideoSink {
                entered: self.entered.clone(),
            }),
            VideoParkStage::Frame => Box::new(FrameParkingVideoSink {
                gate: self.entered.clone().expect("frame parking requires a gate"),
                ready: None,
                pushed: AtomicUsize::new(0),
            }),
        }
    }
    fn video(&self, clock: Arc<dyn Clock>) -> Box<dyn VideoSink> {
        self.video_with_frame_rate(clock, FrameRateMode::default())
    }
    fn subtitles(&self) -> Box<dyn SubtitleSink> {
        match &self.subtitle_probe {
            Some(probe) => Box::new(SignalingSubtitleSink {
                inner: self.inner.subtitles(),
                probe: Arc::clone(probe),
            }),
            None => self.inner.subtitles(),
        }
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
        clock: Arc::new(Mutex::new(None)),
        entered: None,
        subtitle_probe: None,
        park: VideoParkStage::Output,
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
    /// Releases a parked `(Mutex<bool>, Condvar)` gate on drop, so a failing
    /// assertion still lets the pipeline unwind instead of deadlocking
    /// `Player::drop`.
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
    /// test can park `wait` before the terminal failure fires. Its cancel hook
    /// signals and then parks, so the test can prove `wait` returned via the
    /// notify BEFORE `source.stop()` ran the hook.
    struct StartGatedSource {
        ivf: Vec<u8>,
        gate: Arc<(Mutex<bool>, Condvar)>,
        cancel_entered: Arc<(Mutex<bool>, Condvar)>,
        cancel_release: Arc<(Mutex<bool>, Condvar)>,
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
        fn cancel(&self) {
            // Runs inside `source.stop()`: signal and park until the test has
            // observed that `wait` already returned. If the engine stopped the
            // source before notifying, `wait` could not have returned yet and
            // the test would time out below.
            {
                let mut entered = self.cancel_entered.0.lock();
                *entered = true;
                self.cancel_entered.1.notify_all();
            }
            let mut release = self.cancel_release.0.lock();
            while !*release {
                self.cancel_release.1.wait(&mut release);
            }
        }
    }

    let (callback_tx, callback_rx) = mpsc::channel();
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let release_cb = Arc::clone(&release);
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let cancel_entered = Arc::new((Mutex::new(false), Condvar::new()));
    let cancel_release = Arc::new((Mutex::new(false), Condvar::new()));
    let pts: Vec<i64> = (0..14_000).collect();
    let src: Arc<dyn ByteSource> = Arc::new(StartGatedSource {
        ivf: make_ivf(&pts),
        gate: Arc::clone(&gate),
        cancel_entered: Arc::clone(&cancel_entered),
        cancel_release: Arc::clone(&cancel_release),
    });
    let backend: Arc<dyn Backend> = Arc::new(PanickingVideoBackend {
        inner: Headless::new(),
        clock: Arc::new(Mutex::new(None)),
        entered: None,
        subtitle_probe: None,
        park: VideoParkStage::Output,
    });
    let player = Arc::new(Player::open_source(
        src,
        backend,
        Arc::new(codecs::context()),
        PlayerOptions::default(),
        move |ev| {
            if matches!(ev, Event::Error(_)) {
                let _ = callback_tx.send(());
                // Park the callback until the test observes `wait` return.
                let mut released = release_cb.0.lock();
                while !*released {
                    release_cb.1.wait(&mut released);
                }
            }
        },
    ));
    // Released on every exit path (including an assertion failure) so the
    // parked callback never deadlocks `Player::drop`; the cancel hook is
    // released the same way.
    let _release_guard = ReleaseOnDrop(Arc::clone(&release));
    let _cancel_release_guard = ReleaseOnDrop(Arc::clone(&cancel_release));

    // Park `wait` deterministically: the waiter signals while holding the state
    // lock, so the test releases the source only after the waiter has acquired
    // that lock and is about to park on the condvar. `set_error` must wait for
    // the waiter to release the lock in `condvar.wait`, so the waiter is parked
    // (not merely started) when the failure fires.
    let waiter = Arc::clone(&player);
    let (enrolled_tx, enrolled_rx) = mpsc::channel();
    let (state_tx, state_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let state = waiter.wait_after_lock(|| {
            let _ = enrolled_tx.send(());
        });
        let _ = state_tx.send(state);
    });
    enrolled_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("waiter must enroll before the failure");

    // Release the source: the probe completes, the video thread panics, and
    // `set_error` notifies the condvar before it stops the source (whose
    // cancel hook now parks).
    {
        let mut g = gate.0.lock();
        *g = true;
        gate.1.notify_all();
    }

    // `wait` returned while the cancel hook was still parked: the notify
    // precedes `source.stop()`. If the stop came first, this recv would time
    // out because the parked hook would hold the engine back.
    let state = state_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("wait must wake via the notify that precedes source.stop");
    assert!(state.error.is_some(), "terminal failure must be reported");

    // The cancel hook was reached (`source.stop` ran), but only after the
    // waiter already returned.
    {
        let mut entered = cancel_entered.0.lock();
        if !*entered {
            cancel_entered
                .1
                .wait_for(&mut entered, Duration::from_secs(5));
        }
        assert!(*entered, "source.stop must reach the cancel hook");
    }

    // Release the cancel hook so `set_error` finishes and the error callback
    // runs (and then parks until the test releases it).
    {
        let mut release = cancel_release.0.lock();
        *release = true;
        cancel_release.1.notify_all();
    }
    callback_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("terminal callback must run");
}

/// #3: With a live source and a failed but not-yet-dropped Player, a terminal
/// failure must cancel the blocked source read (proved by explicit read_at
/// entry/exit signals) and retire a surviving audio lane before `Player::drop`.
#[test]
fn terminal_failure_stops_live_demux_read_before_drop() {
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
        /// Holds the demux read past the delivered bytes until the test has
        /// confirmed the audio output leads, so the panic (gated on `entered`)
        /// cannot fire before the audio pipeline is running.
        read_release: Arc<(Mutex<bool>, Condvar)>,
        entered: Arc<(Mutex<bool>, Condvar)>,
        cancelled: Arc<(Mutex<bool>, Condvar)>,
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
            // Past the delivered bytes: hold the read until the test confirms
            // the audio output leads, then signal entry and park like a live
            // stream until `cancel` unblocks us.
            {
                let mut release = self.read_release.0.lock();
                while !*release {
                    self.read_release.1.wait(&mut release);
                }
            }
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
    let read_release = Arc::new((Mutex::new(false), Condvar::new()));
    let entered = Arc::new((Mutex::new(false), Condvar::new()));
    let cancelled = Arc::new((Mutex::new(false), Condvar::new()));
    let exited = Arc::new((Mutex::new(false), Condvar::new()));
    let cancel_count = Arc::new(AtomicUsize::new(0));
    let src: Arc<dyn ByteSource> = Arc::new(GatedLiveSource {
        bytes: clip,
        read_release: Arc::clone(&read_release),
        entered: Arc::clone(&entered),
        cancelled: Arc::clone(&cancelled),
        exited: Arc::clone(&exited),
        cancel_count: Arc::clone(&cancel_count),
    });
    // The backend captures the playback clock (the video sink receives it) so
    // the test can observe the audio lane leading, and gates the panic on the
    // demux read entry.
    let clock_slot: Arc<Mutex<Option<Arc<dyn Clock>>>> = Arc::new(Mutex::new(None));
    let backend: Arc<dyn Backend> = Arc::new(PanickingVideoBackend {
        inner: Headless::new(),
        clock: Arc::clone(&clock_slot),
        entered: Some(Arc::clone(&entered)),
        subtitle_probe: None,
        park: VideoParkStage::Output,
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
    // and then holds the player (without dropping it) until the test releases
    // it, so no cancellation or retirement below can come from `Player::drop`.
    let (state_tx, state_rx) = mpsc::channel();
    let (drop_tx, drop_rx) = mpsc::channel();
    let (dropped_tx, dropped_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let state = player.wait();
        let _ = state_tx.send(state);
        let _ = drop_rx.recv();
        drop(player);
        let _ = dropped_tx.send(());
    });

    // Wait for the audio output to lead (PCM flowing) before releasing the
    // blocked live read: only then can the later `follows_audio` flip prove
    // the audio lane retired.
    let clock = {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let captured = clock_slot.lock();
            if let Some(clock) = captured.as_ref() {
                if clock.follows_audio() {
                    break clock.clone();
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "audio output must start leading before the failure fires"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    // Let the demux's read past the clip proceed: the video sink panics (gated
    // on `entered`), the terminal failure cancels the read, and the error
    // callback parks.
    {
        let mut release = read_release.0.lock();
        *release = true;
        read_release.1.notify_all();
    }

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
    // parked, and the failure canceled the read exactly once — all while the
    // last owner still holds the player, so `Player::drop` cannot be the
    // canceller.
    {
        let mut e = entered.0.lock();
        if !*e {
            entered.1.wait_for(&mut e, Duration::from_secs(5));
        }
        assert!(*e, "demux must enter the blocked read");
    }
    {
        let mut e = callback_entered.0.lock();
        if !*e {
            callback_entered.1.wait_for(&mut e, Duration::from_secs(5));
        }
        assert!(*e, "terminal callback must park");
    }
    assert_eq!(
        cancel_count.load(Ordering::SeqCst),
        1,
        "terminal failure must cancel the blocked live read exactly once before drop"
    );
    {
        let mut e = exited.0.lock();
        if !*e {
            exited.1.wait_for(&mut e, Duration::from_secs(5));
        }
        assert!(*e, "cancelled read must exit");
    }

    // While the video callback is still parked (the teardown's first join is
    // blocked on it), the surviving audio lane must already have retired: its
    // clock stops leading. This fails if the teardown retired the audio lane
    // only after joining the video (sequential retire/join).
    {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while clock.follows_audio() {
            assert!(
                std::time::Instant::now() < deadline,
                "audio lane must retire while the video callback is parked"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    // Release the parked callback so the video thread returns and the teardown
    // can finish its joins.
    {
        let mut released = release.0.lock();
        *released = true;
        release.1.notify_all();
    }

    // Now release the owner: its drop joins the surviving audio lane, which was
    // already retired, so the drop must complete instead of hanging.
    let _ = drop_tx.send(());
    dropped_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("surviving audio lane must be retired, not left blocked on the read");
}

/// #2b: On a terminal video failure the teardown retires the audio AND
/// subtitle lanes before joining the (parked) video thread. No live container
/// in this tree carries a subtitle track, so the source is a sized Matroska
/// clip; the teardown path under test is identical for live and sized input.
#[test]
fn terminal_failure_retires_subtitle_lane_before_video_join() {
    struct ReleaseOnDrop(Arc<(Mutex<bool>, Condvar)>);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            let mut released = self.0.0.lock();
            *released = true;
            self.0.1.notify_all();
        }
    }

    // A sized Matroska clip delivers video, audio and a WebVTT subtitle track.
    let clip = make_avs_clip();
    let src: Arc<dyn ByteSource> = Arc::new(VecByteSource {
        bytes: clip,
        ext: Some("mkv".into()),
    });
    // The video sink shows one decoded frame (priming the pipe so the clock
    // runs) and then parks in `push_frame` until the test has confirmed the
    // audio output leads and a subtitle cue has rendered (proving the subtitle
    // decoder opened), and then panics. The backend captures the clock and
    // signals the subtitle sink's cues and drop so the test can observe the
    // lane becoming active and then retiring.
    let trigger = Arc::new((Mutex::new(false), Condvar::new()));
    let clock_slot: Arc<Mutex<Option<Arc<dyn Clock>>>> = Arc::new(Mutex::new(None));
    let probe = Arc::new(SubtitleProbe {
        shown: AtomicUsize::new(0),
        dropped: AtomicUsize::new(0),
    });
    let backend: Arc<dyn Backend> = Arc::new(PanickingVideoBackend {
        inner: Headless::new(),
        clock: Arc::clone(&clock_slot),
        entered: Some(Arc::clone(&trigger)),
        subtitle_probe: Some(Arc::clone(&probe)),
        park: VideoParkStage::Frame,
    });
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let release_cb = Arc::clone(&release);
    let callback_entered = Arc::new((Mutex::new(false), Condvar::new()));
    let callback_entered_cb = Arc::clone(&callback_entered);
    // Held for the whole test: dropping it early would join the teardown while
    // the error callback is still parked (see the release guard below).
    let _player = Player::open_source(
        src,
        backend,
        Arc::new(codecs::context()),
        PlayerOptions {
            subtitle: Some(2),
            ..Default::default()
        },
        move |ev| {
            if matches!(ev, Event::Error(_)) {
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
    // Declared after `_player` so it drops before it on unwind: releasing the
    // video sink's gate keeps `Player::drop` from joining a still-gated video
    // thread if a prerequisite assertion below times out.
    let _trigger_guard = ReleaseOnDrop(Arc::clone(&trigger));

    // Wait for the audio output to lead before releasing the video sink: PCM
    // flowing means the demux loop is delivering packets, which happens only
    // after the video and subtitle threads have both been spawned.
    let clock = {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let captured = clock_slot.lock();
            if let Some(clock) = captured.as_ref() {
                if clock.follows_audio() {
                    break clock.clone();
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "audio output must start leading before the failure fires"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    // A cue must actually render before the panic: `show` is called only once
    // the subtitle decoder has opened and produced a cue, so this proves the
    // subtitle worker is genuinely active (not merely spawned), and that it
    // has not already dropped its sink.
    {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while probe.shown.load(Ordering::SeqCst) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "a subtitle cue must render before the video failure fires"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            probe.dropped.load(Ordering::SeqCst),
            0,
            "the subtitle lane must still be alive before the video failure fires"
        );
    }
    // Release the video sink: its `output()` panics, the terminal failure
    // fires, and the error callback parks.
    {
        let mut triggered = trigger.0.lock();
        *triggered = true;
        trigger.1.notify_all();
    }
    {
        let mut e = callback_entered.0.lock();
        if !*e {
            callback_entered.1.wait_for(&mut e, Duration::from_secs(5));
        }
        assert!(*e, "terminal callback must park");
    }

    // While the video callback is still parked (the teardown's first join is
    // blocked on it), the audio lane must have retired (its clock stops
    // leading) and the subtitle lane must have retired (its sink dropped).
    {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while clock.follows_audio() {
            assert!(
                std::time::Instant::now() < deadline,
                "audio lane must retire while the video callback is parked"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while probe.dropped.load(Ordering::SeqCst) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "subtitle lane must retire while the video callback is parked"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    // Release the parked callback so the teardown can finish its joins and the
    // player drops cleanly.
    {
        let mut released = release.0.lock();
        *released = true;
        release.1.notify_all();
    }
}

/// #3: A device loss armed in a new seek generation must reopen exactly once
/// and resume PCM on recovery, and fail terminally (no further PCM or opens)
/// on exhaustion — through the real seek flush/prime path, not just the
/// `write_pcm` helper return value.
#[test]
fn realtime_seek_device_loss_reopens_once_or_fails_terminally() {
    /// What the sink does on the next write: off, one injected device loss, or
    /// persistent loss.
    enum Arm {
        Off,
        FailOnce,
        FailAlways,
    }

    struct DeviceLossSink {
        clock: Arc<FreeRunningClock>,
        arm: Arc<Mutex<Arm>>,
        opens: Arc<AtomicUsize>,
        writes_by_gen: Arc<Mutex<Vec<usize>>>,
        /// Armed only by `flush` (the seek) once a loss mode is set, so the
        /// failure lands in the new generation, never on pre-seek writes.
        fail_next_write: bool,
        /// Reject the immediate reopen once (FailOnce), then allow the
        /// bounded retry that follows.
        reject_reopen: bool,
    }
    impl DeviceLossSink {
        fn fail_write(&mut self) -> bool {
            if !self.fail_next_write {
                return false;
            }
            match *self.arm.lock() {
                Arm::Off => {
                    self.fail_next_write = false;
                    false
                }
                Arm::FailOnce => {
                    self.fail_next_write = false;
                    self.reject_reopen = true;
                    true
                }
                Arm::FailAlways => true,
            }
        }
        fn open_allowed(&mut self) -> bool {
            match *self.arm.lock() {
                Arm::Off => true,
                Arm::FailAlways => !self.fail_next_write,
                Arm::FailOnce => {
                    if self.reject_reopen {
                        self.reject_reopen = false;
                        false
                    } else {
                        true
                    }
                }
            }
        }
        fn wrote(&self) {
            if let Some(last) = self.writes_by_gen.lock().last_mut() {
                *last += 1;
            }
        }
    }
    impl AudioSink for DeviceLossSink {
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
            self.opens.fetch_add(1, Ordering::SeqCst);
            if self.open_allowed() {
                Ok(())
            } else {
                Err(SinkError::Fatal("device lost".into()))
            }
        }
        fn write(&mut self, pcm: &[f32], _: Duration) -> Result<usize, SinkError> {
            if self.fail_write() {
                return Err(SinkError::Fatal("device lost".into()));
            }
            self.wrote();
            Ok(pcm.len() / 2)
        }
        fn write_pcm(&mut self, pcm: PcmSlice<'_>, _: Duration) -> Result<usize, SinkError> {
            if self.fail_write() {
                return Err(SinkError::Fatal("device lost".into()));
            }
            self.wrote();
            Ok(pcm.frames())
        }
        fn play(&mut self) {
            self.clock.play();
        }
        fn pause(&mut self) {
            self.clock.pause();
        }
        fn flush(&mut self) {
            self.writes_by_gen.lock().push(0);
            if !matches!(*self.arm.lock(), Arm::Off) {
                self.fail_next_write = true;
            }
        }
        fn clock(&self) -> Arc<dyn Clock> {
            Arc::clone(&self.clock) as Arc<dyn Clock>
        }
    }

    struct DeviceLossBackend {
        inner: Arc<Headless>,
        arm: Arc<Mutex<Arm>>,
        opens: Arc<AtomicUsize>,
        writes_by_gen: Arc<Mutex<Vec<usize>>>,
    }
    impl Backend for DeviceLossBackend {
        fn audio(&self) -> Box<dyn AudioSink> {
            Box::new(DeviceLossSink {
                clock: Arc::new(FreeRunningClock::new()),
                arm: Arc::clone(&self.arm),
                opens: Arc::clone(&self.opens),
                writes_by_gen: Arc::clone(&self.writes_by_gen),
                fail_next_write: false,
                reject_reopen: false,
            })
        }
        fn video(&self, clock: Arc<dyn Clock>) -> Box<dyn VideoSink> {
            self.inner.video(clock)
        }
        fn subtitles(&self) -> Box<dyn SubtitleSink> {
            self.inner.subtitles()
        }
    }

    // 4 s stereo 48 kHz WAV: enough PCM to observe a write before and a
    // resumed write after the seek.
    let wav = make_pcm_wav(48_000, 2, 48_000 * 4);

    // Recovery: the failing write rejects the immediate reopen once, then the
    // bounded retry reopens it, and PCM resumes in the post-seek generation
    // without a terminal failure.
    {
        let arm = Arc::new(Mutex::new(Arm::Off));
        let opens = Arc::new(AtomicUsize::new(0));
        let writes_by_gen = Arc::new(Mutex::new(Vec::new()));
        let backend: Arc<dyn Backend> = Arc::new(DeviceLossBackend {
            inner: Headless::new(),
            arm: Arc::clone(&arm),
            opens: Arc::clone(&opens),
            writes_by_gen: Arc::clone(&writes_by_gen),
        });
        let (err_tx, err_rx) = mpsc::channel();
        let src: Arc<dyn ByteSource> = Arc::new(VecByteSource {
            bytes: wav.clone(),
            ext: Some("wav".into()),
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
        // Baseline: the first generation (before any seek) accumulates PCM.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while writes_by_gen.lock().first().copied().unwrap_or(0) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "audio must write PCM before the loss is armed"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let baseline_opens = opens.load(Ordering::SeqCst);
        *arm.lock() = Arm::FailOnce;
        player.seek(Duration::from_secs(1));
        // Post-seek: the seek flush starts a new generation, and PCM must
        // resume there after the one rejected immediate reopen + one retry.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while {
            let gens = writes_by_gen.lock();
            gens.len() < 2 || gens[1] == 0
        } {
            assert!(
                std::time::Instant::now() < deadline,
                "PCM must resume in the post-seek generation after one reopen retry"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            opens.load(Ordering::SeqCst),
            baseline_opens + 2,
            "recovery must attempt exactly two reopens: one rejected immediate reopen and one bounded retry"
        );
        assert!(
            err_rx.try_recv().is_err(),
            "recovery must not report a terminal failure"
        );
    }

    // Exhaustion: the sink keeps losing the device, so `wait` returns the
    // terminal device-loss diagnostic and no further PCM or opens happen.
    {
        let arm = Arc::new(Mutex::new(Arm::Off));
        let opens = Arc::new(AtomicUsize::new(0));
        let writes_by_gen = Arc::new(Mutex::new(Vec::new()));
        let backend: Arc<dyn Backend> = Arc::new(DeviceLossBackend {
            inner: Headless::new(),
            arm: Arc::clone(&arm),
            opens: Arc::clone(&opens),
            writes_by_gen: Arc::clone(&writes_by_gen),
        });
        let src: Arc<dyn ByteSource> = Arc::new(VecByteSource {
            bytes: wav.clone(),
            ext: Some("wav".into()),
        });
        let player = Arc::new(Player::open_source(
            src,
            backend,
            Arc::new(codecs::context()),
            PlayerOptions::default(),
            |_| {},
        ));
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while writes_by_gen.lock().first().copied().unwrap_or(0) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "audio must write PCM before the loss is armed"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        *arm.lock() = Arm::FailAlways;
        player.seek(Duration::from_secs(1));
        let state = wait_with_timeout(Arc::clone(&player), Duration::from_secs(10))
            .expect("persistent device loss must wake Player::wait()");
        assert_eq!(
            state.error.as_deref(),
            Some("audio output failed: device lost"),
            "persistent device loss must report the terminal device-loss diagnostic"
        );
        // The failing write landed in the post-seek generation: zero PCM there.
        assert_eq!(
            writes_by_gen.lock().last().copied(),
            Some(0),
            "exhaustion must not write PCM in the post-seek generation"
        );
        // The audio lane has stopped: after the terminal error no further PCM
        // or opens may land.
        let opens_terminal = opens.load(Ordering::SeqCst);
        let writes_terminal: usize = writes_by_gen.lock().iter().sum();
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(
            opens.load(Ordering::SeqCst),
            opens_terminal,
            "exhaustion must not reopen the sink after the terminal error"
        );
        assert_eq!(
            writes_by_gen.lock().iter().sum::<usize>(),
            writes_terminal,
            "exhaustion must stop feeding PCM after the terminal error"
        );
    }
}
