//! Background audio-only video drain behavioral tests.
//!
//! Verifies that `Player::set_background_audio(true)` lets audio keep playing
//! with zero buffering when the video surface disappears (e.g. mobile screen
//! lock), pushes zero packets to the video sink while backgrounded, and
//! resumes video smoothly at a keyframe on surface return without triggering
//! a recovery seek or buffering hold.

#[path = "support/seek_preroll.rs"]
mod fixture;

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::Poll;
use std::time::{Duration, Instant};

use oxideav_core::{Packet, VideoFrame};
use parking_lot::Mutex;
use player::backend::{
    AudioSink, Backend, Clock, PictureReady, ProducerId, SubtitleSink, VideoError, VideoMode,
    VideoOutput, VideoRequest, VideoSink, VideoTarget,
};
use player::{Event, Headless, Player, PlayerOptions};

#[derive(Default)]
struct SinkStats {
    transitions: Vec<(u64, ProducerId)>,
    pushed_by_revision: Vec<(u64, Duration, bool)>,
    packets_while_bg: usize,
}

struct LockableBackend {
    audio: Arc<Headless>,
    available: Arc<AtomicBool>,
    revision: Arc<AtomicU64>,
    in_bg: Arc<AtomicBool>,
    stats: Arc<Mutex<SinkStats>>,
}

impl LockableBackend {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            audio: Headless::new(),
            available: Arc::new(AtomicBool::new(true)),
            revision: Arc::new(AtomicU64::new(1)),
            in_bg: Arc::new(AtomicBool::new(false)),
            stats: Arc::new(Mutex::new(SinkStats::default())),
        })
    }

    fn lock_screen(&self) {
        self.in_bg.store(true, Ordering::SeqCst);
        self.available.store(false, Ordering::SeqCst);
        self.revision.fetch_add(1, Ordering::SeqCst);
    }

    fn unlock_screen(&self) -> u64 {
        let rev = self.revision.fetch_add(1, Ordering::SeqCst) + 1;
        self.available.store(true, Ordering::SeqCst);
        self.in_bg.store(false, Ordering::SeqCst);
        rev
    }
}

impl Backend for LockableBackend {
    fn audio(&self) -> Box<dyn AudioSink> {
        self.audio.audio()
    }

    fn subtitles(&self) -> Box<dyn SubtitleSink> {
        self.audio.subtitles()
    }

    fn video(&self, clock: Arc<dyn Clock>) -> Box<dyn VideoSink> {
        Box::new(LockableVideoSink {
            clock,
            available: self.available.clone(),
            revision: self.revision.clone(),
            in_bg: self.in_bg.clone(),
            stats: self.stats.clone(),
            producer: None,
            bound_revision: 0,
            ready: None,
        })
    }
}

struct LockableVideoSink {
    clock: Arc<dyn Clock>,
    available: Arc<AtomicBool>,
    revision: Arc<AtomicU64>,
    in_bg: Arc<AtomicBool>,
    stats: Arc<Mutex<SinkStats>>,
    producer: Option<ProducerId>,
    bound_revision: u64,
    ready: Option<PictureReady>,
}

impl VideoSink for LockableVideoSink {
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
            self.ready = match &request.target {
                VideoTarget::Compressed { ready, .. } => Some(ready.clone()),
                VideoTarget::Frames { ready, .. } => Some(ready.clone()),
                VideoTarget::Retired => None,
            };
            self.stats
                .lock()
                .transitions
                .push((request.output_revision, request.producer));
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
        // Simulate a real platform MediaCodec's bounded buffer window (~200 ms ahead of clock).
        let now = self.clock.now().unwrap_or_default();
        if pts > now + Duration::from_millis(200) {
            return Err(VideoError::Sink(player::backend::SinkError::WouldBlock));
        }
        let _ = packet.take();
        {
            let mut s = self.stats.lock();
            if self.in_bg.load(Ordering::SeqCst) {
                s.packets_while_bg += 1;
            }
            s.pushed_by_revision
                .push((self.bound_revision, pts, random_access));
        }
        if let Some(ready) = &self.ready {
            ready.ready(pts);
        }
        Ok(())
    }

    fn push_frame(
        &mut self,
        _producer: ProducerId,
        frame: &mut Option<VideoFrame>,
        _pts: Duration,
    ) -> Result<(), VideoError> {
        let _ = frame.take();
        Ok(())
    }

    fn present_from(&mut self, _producer: ProducerId, _start: Duration) -> Result<(), VideoError> {
        Ok(())
    }

    fn set_playing(&mut self, _producer: ProducerId, _playing: bool) -> Result<(), VideoError> {
        Ok(())
    }

    fn frame_lead(&self) -> Duration {
        Duration::from_millis(16)
    }

    fn poll_finish(&mut self, _producer: ProducerId) -> Poll<Result<(), VideoError>> {
        Poll::Ready(Ok(()))
    }
}

#[test]
fn background_audio_lock_and_unlock_cause_zero_buffering() {
    let media = fixture::tmp("bg_audio_zero_buffer.mp4");
    fixture::encode(
        &[
            "-f", "lavfi", "-i", "testsrc2=size=160x120:rate=25:duration=4",
            "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:duration=4",
            "-c:v", "libx264", "-preset", "ultrafast", "-g", "15", "-keyint_min", "15",
            "-c:a", "aac", "-b:a", "96k",
            "-movflags", "+faststart",
        ],
        &media,
    );

    let backend = LockableBackend::new();
    let watch_buffering = Arc::new(AtomicBool::new(false));
    let buffering_during_lock_unlock = Arc::new(AtomicUsize::new(0));
    let watch_cb = watch_buffering.clone();
    let rebuffer_cb = buffering_during_lock_unlock.clone();

    let player = Player::open(
        media.to_str().unwrap(),
        backend.clone(),
        Arc::new(codecs::context()),
        PlayerOptions::default(),
        move |ev| {
            if matches!(ev, Event::Changed) && watch_cb.load(Ordering::SeqCst) {
                // Rebuffer count is also checked via state snapshots in the test thread;
                // increment here only as a wake signal if needed.
                let _ = &rebuffer_cb;
            }
        },
    );

    // Wait for initial playback to start (buffering -> false and at least one packet pushed).
    let start_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let st = player.state();
        assert!(st.error.is_none(), "unexpected startup error: {:?}", st.error);
        if !st.buffering && !backend.stats.lock().pushed_by_revision.is_empty() {
            break;
        }
        assert!(Instant::now() < start_deadline, "timed out waiting for playback start");
        std::thread::sleep(Duration::from_millis(10));
    }

    // Arm buffering watcher and lock the screen: enable background audio BEFORE retiring surface.
    watch_buffering.store(true, Ordering::SeqCst);
    player.set_background_audio(true);
    backend.lock_screen();
    // Allow any already-in-flight push to settle, then verify zero packets are pushed while locked.
    std::thread::sleep(Duration::from_millis(80));
    let bg_packets_before = backend.stats.lock().packets_while_bg;

    let pos_at_lock = player.state().position;
    let lock_until = Instant::now() + Duration::from_millis(900);
    while Instant::now() < lock_until {
        let st = player.state();
        assert!(st.error.is_none(), "error while screen locked: {:?}", st.error);
        if st.buffering {
            buffering_during_lock_unlock.fetch_add(1, Ordering::SeqCst);
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    let bg_packets_after = backend.stats.lock().packets_while_bg;
    assert_eq!(
        bg_packets_after, bg_packets_before,
        "video sink must not receive packets while screen is locked"
    );
    let pos_before_unlock = player.state().position;
    assert!(
        pos_before_unlock > pos_at_lock + Duration::from_millis(400),
        "audio clock did not advance smoothly while screen locked: lock={pos_at_lock:?}, before_unlock={pos_before_unlock:?}"
    );

    // Unlock the screen: register new surface (new revision) BEFORE disabling background audio.
    let unlocked_rev = backend.unlock_screen();
    player.set_background_audio(false);

    // Wait for video to resume on the new surface revision without any buffering.
    let resume_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let st = player.state();
        assert!(st.error.is_none(), "error after unlock: {:?}", st.error);
        if st.buffering {
            buffering_during_lock_unlock.fetch_add(1, Ordering::SeqCst);
        }
        let resumed = backend
            .stats
            .lock()
            .pushed_by_revision
            .iter()
            .any(|(rev, _, _)| *rev == unlocked_rev);
        if resumed {
            break;
        }
        assert!(Instant::now() < resume_deadline, "video did not resume on new surface revision");
        std::thread::sleep(Duration::from_millis(15));
    }

    assert_eq!(
        buffering_during_lock_unlock.load(Ordering::SeqCst),
        0,
        "expected zero buffering transitions across lock and unlock"
    );

    // First packet pushed after unlock must be a keyframe (random_access == true).
    let stats = backend.stats.lock();
    let first_after_unlock = stats
        .pushed_by_revision
        .iter()
        .find(|(rev, _, _)| *rev == unlocked_rev)
        .copied()
        .expect("expected resumed packets on unlocked surface revision");
    assert!(
        first_after_unlock.2,
        "first packet pushed after background resume must be a keyframe, got {first_after_unlock:?}"
    );
    drop(stats);

    // Wait for playback to finish cleanly.
    let final_state = player.wait();
    assert!(final_state.error.is_none(), "unexpected playback error: {:?}", final_state.error);
    assert!(final_state.ended, "expected playback to reach ended=true");
}
