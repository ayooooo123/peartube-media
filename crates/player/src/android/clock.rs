use super::position::{ClockTracker, FallbackKind};
use crate::backend::Clock;
use crate::clock::current_monotonic_ns;
use crate::declick::PcmCallbackShared;
use ndk::audio::Clockid;
use parking_lot::Mutex;
use std::sync::Arc;
use std::time::Duration;

pub struct SendAudioStream(pub ndk::audio::AudioStream);
// AAudio permits timestamp queries alongside writes and state requests.
unsafe impl Send for SendAudioStream {}
unsafe impl Sync for SendAudioStream {}

pub(super) struct AudioClockState {
    pub stream: Option<Arc<SendAudioStream>>,
    pub stream_generation: Option<u64>,
    pub pcm_callback: Option<Arc<PcmCallbackShared>>,
    pub base_frame: i64,
    pub base_read_frame: i64,
    pub tracker: ClockTracker,
    pub logged_fallback: bool,
}

impl AudioClockState {
    pub fn new() -> Self {
        Self {
            stream: None,
            stream_generation: None,
            pcm_callback: None,
            base_frame: 0,
            base_read_frame: 0,
            tracker: ClockTracker::new(),
            logged_fallback: false,
        }
    }

    /// Observe presented frame count and its device-time anchor. On initial
    /// startup, waits for a fresh hardware timestamp (or `frames_read` / write
    /// pacing fallback). Across pause/resume, `tracker.resume_anchor` keeps
    /// `monotonic_ns_at` smooth until the first fresh hardware timestamp or
    /// `frames_read` advance takes over.
    pub fn observe(&mut self) -> (f64, Option<(f64, i64)>) {
        if !self.tracker.playing || self.tracker.base.is_none() {
            return (self.tracker.held_frames, None);
        }
        let now_ns = current_monotonic_ns();
        let eff_base = if let Some(cb) = &self.pcm_callback {
            let Some(base) = cb.effective_base_frame() else {
                return (self.tracker.held_frames, None);
            };
            Some(base)
        } else {
            None
        };
        let ts_res = self
            .stream
            .as_ref()
            .map(|stream| stream.0.timestamp(Clockid::Monotonic));
        let timestamp = ts_res
            .as_ref()
            .and_then(|res| res.as_ref().ok())
            .and_then(|ts| {
                let pos = match eff_base {
                    Some(base) => (ts.frame_position - base) as f64,
                    None => (ts.frame_position - self.base_frame) as f64,
                };
                if eff_base.is_some() && pos < 0.0 {
                    None
                } else {
                    Some((pos, ts.time_nanoseconds))
                }
            });
        let read_frames = if timestamp.is_some_and(|(_, ns)| ns >= self.tracker.started_ns) {
            self.tracker.held_frames
        } else {
            self.stream.as_ref().map_or(self.tracker.held_frames, |stream| {
                match eff_base {
                    Some(base) => (stream.0.frames_read() - base).max(0) as f64,
                    None => (stream.0.frames_read() - self.base_read_frame) as f64,
                }
            })
        };
        let (frames, anchor, fallback) = self.tracker.observe_at(now_ns, timestamp, read_frames);
        if let (Some(kind), Some(anc)) = (fallback, anchor) {
            if !self.logged_fallback {
                self.logged_fallback = true;
                match kind {
                    FallbackKind::Read => super::audio::log_info(
                        c"peartube-audio",
                        &format!(
                            "clock fallback=frames_read frame={:.0} written={} ts={:?}",
                            anc.0,
                            self.tracker.written,
                            ts_res.as_ref().map(|r| r.as_ref().err())
                        ),
                    ),
                    FallbackKind::Write => super::audio::log_info(
                        c"peartube-audio",
                        &format!(
                            "clock fallback=write_pace frame={:.0} written={} read={:.0} ts={:?}",
                            anc.0,
                            self.tracker.written,
                            read_frames,
                            ts_res.as_ref().map(|r| r.as_ref().err())
                        ),
                    ),
                }
            }
        }
        (frames, anchor)
    }

    /// Returns the hardware-confirmed presented media time without wall-clock
    /// extrapolation, observing the active stream first while playing.
    pub fn confirmed_presented(&mut self) -> Option<Duration> {
        if self.tracker.playing {
            self.observe();
        }
        self.tracker.confirmed_presented()
    }
}

#[derive(Clone)]
pub struct AudioClock {
    pub(super) inner: Arc<Mutex<AudioClockState>>,
}

impl Clock for AudioClock {
    fn now(&self) -> Option<Duration> {
        let mut state = self.inner.lock();
        Some(
            state.tracker.base?
                + Duration::from_secs_f64(state.observe().0 / f64::from(state.tracker.rate)),
        )
    }

    fn monotonic_ns_at(&self, at: Duration) -> Option<i64> {
        let mut state = self.inner.lock();
        let base = state.tracker.base?;
        if !state.tracker.playing {
            return None;
        }
        let (frames, anchor) = state.observe();
        let (anc_frame, anc_ns) = anchor?;
        let desired = (at.as_secs_f64() - base.as_secs_f64()) * f64::from(state.tracker.rate);
        if desired > state.tracker.written as f64 && frames >= state.tracker.written as f64 {
            return None;
        }
        Some(anc_ns + ((desired - anc_frame) / f64::from(state.tracker.rate) * 1e9).round() as i64)
    }
}

/// Opt-in debug-only trace. Release builds contain neither environment
/// lookup nor formatting/output. Stamps are AAudio's, not enqueue times.
#[cfg(debug_assertions)]
pub(super) fn tracing() -> bool {
    static ENABLED: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var_os("PEARTUBE_SYNC_TRACE").is_some());
    *ENABLED
}
