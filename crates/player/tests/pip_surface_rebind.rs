//! Active-playback PiP surface recreation & GOP-replay behavioral tests.
//!
//! Verifies that when Android recreates or swaps the `SurfaceView` surface during
//! active playback (entering/exiting system PiP) on a long-GOP stream with NO
//! upcoming keyframes:
//! 1. Direct surface swap (`available=true`, `revision` bump) does NOT trigger a
//!    recovery seek or `buffering=true`, and immediately replays the cached active
//!    GOP starting from its keyframe.
//! 2. Rapid `set_background_audio(true) -> surfaceDestroyed -> surfaceCreated ->
//!    set_background_audio(false)` pulse does NOT fall through into a recovery seek.
//! 3. Transient surface loss (`available=false` -> `available=true`) during active
//!    playback without `set_background_audio` keeps audio unbuffered and replays the
//!    cached GOP immediately on surface return.

#[path = "support/seek_preroll.rs"]
mod fixture;

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::Poll;
use std::time::{Duration, Instant};

use oxideav_core::{Packet, VideoFrame};
use parking_lot::Mutex;
use player::backend::{
    AudioSink, Backend, Clock, PictureReady, ProducerId, SinkError, SubtitleSink, VideoControl,
    VideoError, VideoMode, VideoOutput, VideoRequest, VideoSink, VideoTarget,
};
use player::{Headless, Player, PlayerOptions};

#[derive(Default)]
struct PipStats {
    transitions: Vec<(u64, ProducerId, u64)>, // (output_revision, producer, seek_generation)
    pushed_by_revision: Vec<(u64, Duration, bool)>,
    present_from_by_revision: Vec<(u64, Duration)>,
    control: Option<Arc<dyn VideoControl>>,
}

struct PipSurfaceBackend {
    audio: Arc<Headless>,
    available: Arc<AtomicBool>,
    revision: Arc<AtomicU64>,
    stats: Arc<Mutex<PipStats>>,
}

impl PipSurfaceBackend {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            audio: Headless::new(),
            available: Arc::new(AtomicBool::new(true)),
            revision: Arc::new(AtomicU64::new(1)),
            stats: Arc::new(Mutex::new(PipStats::default())),
        })
    }

    fn wake(&self) {
        let ctrl = self.stats.lock().control.clone();
        if let Some(c) = ctrl {
            c.wake();
        }
    }

    fn swap_surface_in_place(&self) -> u64 {
        let rev = self.revision.fetch_add(1, Ordering::SeqCst) + 1;
        self.available.store(true, Ordering::SeqCst);
        self.wake();
        rev
    }

    fn destroy_surface(&self) -> u64 {
        self.available.store(false, Ordering::SeqCst);
        let rev = self.revision.fetch_add(1, Ordering::SeqCst) + 1;
        self.wake();
        rev
    }

    fn recreate_surface(&self) -> u64 {
        let rev = self.revision.fetch_add(1, Ordering::SeqCst) + 1;
        self.available.store(true, Ordering::SeqCst);
        self.wake();
        rev
    }
}

impl Backend for PipSurfaceBackend {
    fn audio(&self) -> Box<dyn AudioSink> {
        self.audio.audio()
    }

    fn subtitles(&self) -> Box<dyn SubtitleSink> {
        self.audio.subtitles()
    }

    fn video(&self, clock: Arc<dyn Clock>) -> Box<dyn VideoSink> {
        Box::new(PipVideoSink {
            clock,
            available: Arc::clone(&self.available),
            revision: Arc::clone(&self.revision),
            stats: Arc::clone(&self.stats),
            producer: None,
            bound_revision: 0,
            ready: None,
        })
    }
}

struct PipVideoSink {
    clock: Arc<dyn Clock>,
    available: Arc<AtomicBool>,
    revision: Arc<AtomicU64>,
    stats: Arc<Mutex<PipStats>>,
    producer: Option<ProducerId>,
    bound_revision: u64,
    ready: Option<PictureReady>,
}

impl VideoSink for PipVideoSink {
    fn output(&self) -> VideoOutput {
        VideoOutput {
            available: self.available.load(Ordering::SeqCst),
            revision: self.revision.load(Ordering::SeqCst),
        }
    }

    fn poll_transition(&mut self, request: &VideoRequest) -> Poll<Result<VideoMode, VideoError>> {
        if self.producer != Some(request.producer) {
            self.producer = Some(request.producer);
            self.bound_revision = request.output_revision;
            let mut stats = self.stats.lock();
            stats.control = Some(Arc::clone(&request.control));
            if let VideoTarget::Compressed { ready, present_from, .. } = &request.target {
                self.ready = Some(ready.clone());
                stats
                    .present_from_by_revision
                    .push((request.output_revision, *present_from));
            }
            stats.transitions.push((
                request.output_revision,
                request.producer,
                request.seek_generation,
            ));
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
        if self.producer != Some(producer) {
            return Err(VideoError::Superseded);
        }
        let now = self.clock.now().unwrap_or_default();
        if pts > now + Duration::from_millis(200) {
            return Err(VideoError::Sink(SinkError::WouldBlock));
        }
        let _ = packet.take();
        self.stats
            .lock()
            .pushed_by_revision
            .push((self.bound_revision, pts, random_access));
        if let Some(ready) = &self.ready {
            ready.ready(pts);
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
        self.stats
            .lock()
            .present_from_by_revision
            .push((self.bound_revision, start));
        Ok(())
    }

    fn set_playing(&mut self, _: ProducerId, _: bool) -> Result<(), VideoError> {
        Ok(())
    }

    fn frame_lead(&self) -> Duration {
        Duration::from_millis(16)
    }

    fn poll_finish(&mut self, producer: ProducerId) -> Poll<Result<(), VideoError>> {
        if self.producer == Some(producer) {
            Poll::Ready(Ok(()))
        } else {
            Poll::Ready(Err(VideoError::Superseded))
        }
    }
}

fn encode_single_gop_clip(name: &str) -> std::path::PathBuf {
    let media = fixture::tmp(name);
    // 3-second clip with a 10-second keyframe interval -> ONLY ONE keyframe at t=0s.
    // Uses built-in `mpeg4` + `aac` so the test does not require GPL `libx264`.
    fixture::encode(
        &[
            "-f", "lavfi", "-i", "testsrc2=size=160x120:rate=25:duration=3",
            "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:duration=3",
            "-c:v", "mpeg4", "-g", "250", "-bf", "0", "-sc_threshold", "1000000000",
            "-c:a", "aac", "-b:a", "96k",
            "-movflags", "+faststart",
        ],
        &media,
    );
    media
}

fn wait_until_playing_past(player: &Player, backend: &PipSurfaceBackend, min_pos: Duration) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let st = player.state();
        assert!(st.error.is_none(), "unexpected startup error: {:?}", st.error);
        if !st.buffering
            && st.position >= min_pos
            && !backend.stats.lock().pushed_by_revision.is_empty()
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for playback past {min_pos:?}: {st:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn assert_rebound_without_seek_or_black_stall(
    player: &Player,
    backend: &PipSurfaceBackend,
    target_rev: u64,
    min_present_from: Duration,
    buffering_seen: &AtomicUsize,
) {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let st = player.state();
        assert!(st.error.is_none(), "error after surface rebind: {:?}", st.error);
        if st.buffering {
            buffering_seen.fetch_add(1, Ordering::SeqCst);
        }
        let has_catchup = {
            let stats = backend.stats.lock();
            stats
                .pushed_by_revision
                .iter()
                .any(|(rev, pts, _)| *rev == target_rev && *pts >= min_present_from)
        };
        if has_catchup {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "replacement surface rev {target_rev} stalled without GOP replay catch-up (st={st:?})"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    assert_eq!(
        buffering_seen.load(Ordering::SeqCst),
        0,
        "surface recreation during active playback must not trigger buffering"
    );

    let stats = backend.stats.lock();
    let max_seek_gen = stats
        .transitions
        .iter()
        .map(|(_, _, seek_gen)| *seek_gen)
        .max()
        .unwrap_or(0);
    assert_eq!(
        max_seek_gen, 0,
        "surface recreation during active playback must not trigger a recovery seek: {:?}",
        stats.transitions
    );
    let first_on_rev = stats
        .pushed_by_revision
        .iter()
        .find(|(rev, _, _)| *rev == target_rev)
        .copied()
        .expect("expected replayed packets on replacement surface");
    assert!(
        first_on_rev.2,
        "first packet on replacement surface must be replayed GOP keyframe, got {first_on_rev:?}"
    );
    assert!(
        stats
            .present_from_by_revision
            .iter()
            .any(|(rev, pf)| *rev == target_rev && *pf >= min_present_from),
        "replacement surface must receive present_from >= {min_present_from:?}, got {:?}",
        stats.present_from_by_revision
    );
}

#[test]
fn pip_active_surface_swap_replays_gop_with_zero_buffering_and_zero_seek() {
    let media = encode_single_gop_clip("pip_swap_single_gop.mp4");
    let backend = PipSurfaceBackend::new();
    let player = Player::open(
        media.to_str().unwrap(),
        Arc::clone(&backend) as Arc<dyn Backend>,
        Arc::new(codecs::context()),
        PlayerOptions::default(),
        |_| {},
    );

    wait_until_playing_past(&player, &backend, Duration::from_millis(450));
    let buffering_seen = AtomicUsize::new(0);
    let pos_before = player.state().position;

    // 1) Direct foreground/PiP surface swap without touching background_audio.
    let rev2 = backend.swap_surface_in_place();
    assert_rebound_without_seek_or_black_stall(
        &player,
        &backend,
        rev2,
        pos_before.saturating_sub(Duration::from_millis(50)),
        &buffering_seen,
    );

    // 2) Rapid SurfaceView destroy + background_audio pulse + recreate (< 15 ms).
    let pos_before_pulse = player.state().position;
    player.set_background_audio(true);
    let _ = backend.destroy_surface();
    std::thread::sleep(Duration::from_millis(10));
    let rev_pulse = backend.recreate_surface();
    player.set_background_audio(false);
    assert_rebound_without_seek_or_black_stall(
        &player,
        &backend,
        rev_pulse,
        pos_before_pulse.saturating_sub(Duration::from_millis(50)),
        &buffering_seen,
    );

    // 3) Transient surface destruction + recreation (~60 ms) WITHOUT set_background_audio.
    let pos_before_transient = player.state().position;
    let _ = backend.destroy_surface();
    std::thread::sleep(Duration::from_millis(60));
    let rev_transient = backend.recreate_surface();
    assert_rebound_without_seek_or_black_stall(
        &player,
        &backend,
        rev_transient,
        pos_before_transient.saturating_sub(Duration::from_millis(50)),
        &buffering_seen,
    );

    let final_state = player.wait();
    assert!(
        final_state.error.is_none(),
        "unexpected playback error: {:?}",
        final_state.error
    );
    assert!(final_state.ended, "expected playback to finish cleanly");
    std::fs::remove_file(&media).expect("remove temp clip");
}
