use std::time::Duration;

/// Maximum time a soft temporary resume anchor bridges playback before a fresh
/// hardware timestamp, `frames_read` advance, or write-pacing anchor takes over.
pub(super) const RESUME_ANCHOR_MAX_NS: i64 = 500_000_000;

/// Presented frame count and its device-time anchor. Without a fresh timestamp,
/// only the endpoint's consumed-frame counter can advance position, not time.
pub(super) fn observe(
    held: f64,
    rate: u32,
    written: u64,
    started_ns: i64,
    now_ns: i64,
    timestamp: Option<(f64, i64)>,
    read_frames: f64,
) -> (f64, Option<(f64, i64)>) {
    let Some(anchor) = timestamp.filter(|&(_, ns)| ns >= started_ns) else {
        return (read_frames.clamp(held, written as f64), None);
    };
    let frames = (anchor.0 + (now_ns - anchor.1) as f64 * f64::from(rate) / 1e9)
        .clamp(held, written as f64);
    (frames, Some(anchor))
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FallbackKind {
    Read,
    Write,
}

/// Hardware-independent clock state machine shared by `AudioClockState` on
/// Android and host unit tests in `tests/android_clock.rs`.
#[allow(dead_code)]
pub(super) struct ClockTracker {
    pub rate: u32,
    pub base: Option<Duration>,
    pub written: u64,
    pub playing: bool,
    pub was_paused: bool,
    pub held_frames: f64,
    /// Strictly hardware-confirmed presented frames derived ONLY from verified
    /// `AAudioStream_getTimestamp` (`ns >= started_ns`), never from legacy
    /// `frames_read()` or wall-clock extrapolation (`write_anchor`, `resume_anchor`,
    /// or elapsed-time prediction).
    pub confirmed_frames: f64,
    /// True once at least one verified hardware timestamp has confirmed
    /// presentation on the current stream.
    pub has_confirmed_timestamp: bool,
    pub started_ns: i64,
    pub resume_read_frames: f64,
    pub last_read_frames: f64,
    pub resume_written: u64,
    pub resume_anchor: Option<(f64, i64)>,
    pub read_anchor: Option<(f64, i64)>,
    pub write_anchor: Option<(f64, i64)>,
}

#[allow(dead_code)]
impl ClockTracker {
    pub fn new() -> Self {
        Self {
            rate: 48000,
            base: None,
            written: 0,
            playing: false,
            was_paused: false,
            held_frames: 0.0,
            confirmed_frames: 0.0,
            has_confirmed_timestamp: false,
            started_ns: 0,
            resume_read_frames: 0.0,
            last_read_frames: 0.0,
            resume_written: 0,
            resume_anchor: None,
            read_anchor: None,
            write_anchor: None,
        }
    }

    pub fn on_play(&mut self, now_ns: i64, cur_read: f64) {
        self.started_ns = now_ns;
        self.read_anchor = None;
        self.write_anchor = None;
        // On resume from pause, seed a soft temporary anchor from the pause
        // snapshot so `monotonic_ns_at` stays continuous during the 100–350 ms
        // before AAudio emits a fresh timestamp or advances `frames_read()`.
        // Initial startup (never paused) keeps waiting for hardware start.
        self.resume_anchor = if self.was_paused && self.base.is_some() {
            Some((self.held_frames, now_ns))
        } else {
            None
        };
        self.was_paused = false;
        self.resume_read_frames = cur_read;
        self.last_read_frames = cur_read;
        self.resume_written = self.written;
        self.playing = true;
    }

    pub fn on_pause(&mut self) {
        self.was_paused = self.base.is_some();
        self.playing = false;
        self.read_anchor = None;
        self.write_anchor = None;
        self.resume_anchor = None;
    }

    pub fn clear_anchors(&mut self) {
        self.playing = false;
        self.was_paused = false;
        self.read_anchor = None;
        self.write_anchor = None;
        self.resume_anchor = None;
    }

    pub fn observe_at(
        &mut self,
        now_ns: i64,
        timestamp: Option<(f64, i64)>,
        read_frames: f64,
    ) -> (f64, Option<(f64, i64)>, Option<FallbackKind>) {
        if !self.playing || self.base.is_none() {
            return (self.held_frames, None, None);
        }
        if let Some((ts_frame, _)) = timestamp.filter(|&(_, ns)| ns >= self.started_ns) {
            self.confirmed_frames = ts_frame.clamp(self.confirmed_frames, self.written as f64);
            self.has_confirmed_timestamp = true;
        }
        let observed = observe(
            self.held_frames,
            self.rate,
            self.written,
            self.started_ns,
            now_ns,
            timestamp,
            read_frames,
        );
        if observed.1.is_some() {
            self.held_frames = observed.0;
            self.resume_anchor = None;
            return (observed.0, observed.1, None);
        }

        // Direct HDMI IEC61937 streams (AudioStreamLegacy on Android TV) often omit
        // `AAudioStream_getTimestamp`. Once playback genuinely advances past the
        // start/resume watermark, anchor to `frames_read()` with a gentle PLL (so
        // discrete 32–64 ms ALSA DMA bursts do not jerk video frame targets across
        // 23.976 Hz VSYNC boundaries), or fall back to blocking `write()` pacing.
        if read_frames > self.resume_read_frames {
            let raw_read = read_frames.min(self.written as f64);
            if raw_read > self.last_read_frames {
                self.last_read_frames = raw_read;
                match self.read_anchor {
                    None => {
                        let start = if let Some((res_frame, res_ns)) = self.resume_anchor.take() {
                            let predicted = (res_frame
                                + (now_ns - res_ns).max(0) as f64 * f64::from(self.rate) / 1e9)
                                .clamp(self.held_frames, self.written as f64);
                            let err = raw_read - predicted;
                            let max_snap = f64::from(self.rate) * 0.15;
                            if err.abs() > max_snap {
                                raw_read.max(self.held_frames)
                            } else {
                                (predicted + err * 0.15).clamp(self.held_frames, self.written as f64)
                            }
                        } else {
                            raw_read.max(self.held_frames)
                        };
                        self.read_anchor = Some((start, now_ns));
                    }
                    Some((anc_frame, anc_ns)) => {
                        let predicted = anc_frame
                            + (now_ns - anc_ns).max(0) as f64 * f64::from(self.rate) / 1e9;
                        let err = raw_read - predicted;
                        let max_snap = f64::from(self.rate) * 0.15;
                        let deadband = f64::from(self.rate) * 0.025;
                        if err.abs() > max_snap {
                            self.read_anchor = Some((raw_read, now_ns));
                        } else if err.abs() > deadband {
                            let smoothed = predicted + err * 0.03;
                            self.read_anchor = Some((smoothed, now_ns));
                        }
                    }
                }
            }
        }
        if let Some(anchor) = self.read_anchor {
            self.resume_anchor = None;
            let frames = (anchor.0 + (now_ns - anchor.1).max(0) as f64 * f64::from(self.rate) / 1e9)
                .clamp(self.held_frames, self.written as f64);
            self.held_frames = frames;
            return (frames, Some(anchor), Some(FallbackKind::Read));
        }
        if let Some(anchor) = self.write_anchor {
            self.resume_anchor = None;
            let frames = (anchor.0 + (now_ns - anchor.1).max(0) as f64 * f64::from(self.rate) / 1e9)
                .clamp(self.held_frames, self.written as f64);
            self.held_frames = frames;
            return (frames, Some(anchor), Some(FallbackKind::Write));
        }
        if let Some(anchor) = self.resume_anchor {
            let elapsed_ns = (now_ns - anchor.1).max(0);
            if elapsed_ns <= RESUME_ANCHOR_MAX_NS {
                let floor = self.held_frames.max(observed.0);
                let frames = (anchor.0 + elapsed_ns as f64 * f64::from(self.rate) / 1e9)
                    .clamp(floor, self.written as f64);
                self.held_frames = frames;
                return (frames, Some(anchor), None);
            }
            self.resume_anchor = None;
        }
        self.held_frames = observed.0;
        (observed.0, None, None)
    }

    /// Hardware-confirmed presented media time derived strictly from verified
    /// hardware timestamps (`AAudioStream_getTimestamp`), never from legacy
    /// `frames_read()` or wall-clock extrapolation. Returns `None` until at
    /// least one verified hardware timestamp confirms presentation.
    pub fn confirmed_presented(&self) -> Option<Duration> {
        if !self.has_confirmed_timestamp {
            return None;
        }
        let base = self.base?;
        Some(base + Duration::from_secs_f64(self.confirmed_frames / f64::from(self.rate.max(1))))
    }

    pub fn monotonic_ns_at(
        &mut self,
        at: Duration,
        now_ns: i64,
        timestamp: Option<(f64, i64)>,
        read_frames: f64,
    ) -> Option<i64> {
        let base = self.base?;
        if !self.playing {
            return None;
        }
        let (frames, anchor, _) = self.observe_at(now_ns, timestamp, read_frames);
        let (anc_frame, anc_ns) = anchor?;
        let desired = (at.as_secs_f64() - base.as_secs_f64()) * f64::from(self.rate);
        // On direct HDMI IEC61937 passthrough (e.g. 192 kHz E-AC-3), Android's
        // AudioTrack buffer can be as short as 64 ms (`written - frames` dips to
        // ~24-32 ms between ALSA cycles), which is shorter than SurfaceFlinger's
        // 33 ms latch deadline at 23.976 Hz. Extrapolate smoothly past `written`
        // while the audio buffer is actively flowing, and stop only once playback
        // drains dry (`frames >= written`).
        if desired > self.written as f64 && frames >= self.written as f64 {
            return None;
        }
        Some(anc_ns + ((desired - anc_frame) / f64::from(self.rate) * 1e9).round() as i64)
    }
}

