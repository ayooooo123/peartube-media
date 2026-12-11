//! Sample-accurate raised-cosine PCM de-clicking and callback ring buffer.
//!
//! Eliminates step-discontinuity clicks across seeks, rapid scrubs, pause/resume,
//! underruns, and stream teardown without altering offline or bit-perfect paths.

use crate::backend::PcmFormat;
use parking_lot::{Condvar, Mutex};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::Duration;

/// Ramp length in milliseconds for engine-level post-seek fade-in.
pub(crate) const FADE_IN_MS: usize = 10;

/// Callback sink de-click timing constants (milliseconds).
pub(crate) const CALLBACK_FADE_IN_MS: usize = 12;
pub(crate) const CALLBACK_FADE_OUT_MS: usize = 12;
pub(crate) const CALLBACK_DECAY_MS: usize = 8;
pub(crate) const CALLBACK_PREFILL_MS: usize = 10;
pub(crate) const CALLBACK_RING_MS: usize = 140;
pub(crate) const CALLBACK_CLOSE_ZERO_MS: usize = 30;

/// Sentinel for `effective_base_frame` before the first media frame of the
/// current open/seek has been emitted by the audio callback.
pub(crate) const UNANCHORED_BASE_FRAME: i64 = i64::MIN;

#[inline]
fn ms_to_frames(rate: u32, ms: usize) -> usize {
    ((rate as usize).saturating_mul(ms) / 1000).max(1)
}

#[inline]
fn raised_cosine_in(pos: usize, total: usize) -> f64 {
    if total == 0 || pos >= total {
        return 1.0;
    }
    let t = pos as f64 / total as f64;
    0.5 * (1.0 - (std::f64::consts::PI * t).cos())
}

#[inline]
fn raised_cosine_out(pos: usize, total: usize) -> f64 {
    if total == 0 {
        return 0.0;
    }
    let next = (pos + 1).min(total);
    let t = next as f64 / total as f64;
    0.5 * (1.0 + (std::f64::consts::PI * t).cos())
}

#[inline]
fn fill_silence(dst: &mut [u8], format: PcmFormat) {
    let byte = if matches!(format, PcmFormat::U8) { 0x80 } else { 0x00 };
    dst.fill(byte);
}

#[inline]
fn scale_frame(src: &[u8], dst: &mut [u8], format: PcmFormat, channels: usize, gain: f64) {
    debug_assert_eq!(src.len(), dst.len());
    if gain <= 0.0 {
        fill_silence(dst, format);
        return;
    }
    match format {
        PcmFormat::F32 => {
            let g = gain as f32;
            for c in 0..channels {
                let o = c * 4;
                let s = f32::from_le_bytes([src[o], src[o + 1], src[o + 2], src[o + 3]]);
                dst[o..o + 4].copy_from_slice(&(s * g).to_le_bytes());
            }
        }
        PcmFormat::F64 => {
            for c in 0..channels {
                let o = c * 8;
                let s = f64::from_le_bytes([
                    src[o], src[o + 1], src[o + 2], src[o + 3],
                    src[o + 4], src[o + 5], src[o + 6], src[o + 7],
                ]);
                dst[o..o + 8].copy_from_slice(&(s * gain).to_le_bytes());
            }
        }
        PcmFormat::S16 => {
            for c in 0..channels {
                let o = c * 2;
                let s = i16::from_le_bytes([src[o], src[o + 1]]);
                let scaled = (f64::from(s) * gain)
                    .round()
                    .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
                dst[o..o + 2].copy_from_slice(&scaled.to_le_bytes());
            }
        }
        PcmFormat::S24 => {
            for c in 0..channels {
                let o = c * 3;
                let raw = i32::from_le_bytes([src[o], src[o + 1], src[o + 2], 0]) << 8 >> 8;
                let scaled = (f64::from(raw) * gain)
                    .round()
                    .clamp(-8_388_608.0, 8_388_607.0) as i32;
                let le = scaled.to_le_bytes();
                dst[o] = le[0];
                dst[o + 1] = le[1];
                dst[o + 2] = le[2];
            }
        }
        PcmFormat::S32 => {
            for c in 0..channels {
                let o = c * 4;
                let s = i32::from_le_bytes([src[o], src[o + 1], src[o + 2], src[o + 3]]);
                let scaled = (f64::from(s) * gain)
                    .round()
                    .clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32;
                dst[o..o + 4].copy_from_slice(&scaled.to_le_bytes());
            }
        }
        PcmFormat::U8 => {
            for c in 0..channels {
                let centered = f64::from(src[c]) - 128.0;
                dst[c] = (centered * gain + 128.0).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
}

/// Fixed-capacity byte ring buffer storing interleaved PCM frames with zero
/// allocations after construction.
#[derive(Debug)]
struct PcmRing {
    buf: Vec<u8>,
    cap_frames: usize,
    read_frame: usize,
    len_frames: usize,
    frame_bytes: usize,
}

impl PcmRing {
    fn new(cap_frames: usize, frame_bytes: usize) -> Self {
        let cap = cap_frames.max(1);
        Self {
            buf: vec![0u8; cap.saturating_mul(frame_bytes)],
            cap_frames: cap,
            read_frame: 0,
            len_frames: 0,
            frame_bytes,
        }
    }

    #[inline]
    fn len_frames(&self) -> usize {
        self.len_frames
    }

    #[inline]
    fn free_frames(&self) -> usize {
        self.cap_frames - self.len_frames
    }

    #[inline]
    fn clear(&mut self) {
        self.read_frame = 0;
        self.len_frames = 0;
    }

    fn push_bytes(&mut self, data: &[u8]) -> usize {
        if self.frame_bytes == 0 {
            return 0;
        }
        let avail = data.len() / self.frame_bytes;
        let count = avail.min(self.free_frames());
        if count == 0 {
            return 0;
        }
        let write_frame = (self.read_frame + self.len_frames) % self.cap_frames;
        let first = count.min(self.cap_frames - write_frame);
        let first_bytes = first * self.frame_bytes;
        let dst_off = write_frame * self.frame_bytes;
        self.buf[dst_off..dst_off + first_bytes].copy_from_slice(&data[..first_bytes]);
        let rem = count - first;
        if rem > 0 {
            let rem_bytes = rem * self.frame_bytes;
            self.buf[..rem_bytes].copy_from_slice(&data[first_bytes..first_bytes + rem_bytes]);
        }
        self.len_frames += count;
        count
    }

    #[inline]
    fn pop_frame(&mut self, dst: &mut [u8]) -> bool {
        if self.len_frames == 0 {
            return false;
        }
        let off = self.read_frame * self.frame_bytes;
        dst.copy_from_slice(&self.buf[off..off + self.frame_bytes]);
        self.read_frame += 1;
        if self.read_frame == self.cap_frames {
            self.read_frame = 0;
        }
        self.len_frames -= 1;
        true
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FadeOutTarget {
    Seek,
    Pause,
    Close { zero_frames: usize },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FadeSource {
    Active,
    Fading,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum PlayPhase {
    /// Emitting silence; transitions to `FadeIn` once `playing` and `active`
    /// has reached `min_start_frames` (or `draining` with any buffered frame).
    Idle,
    /// Raised-cosine fade-in from 0.0 -> 1.0 pulling from `active`.
    FadeIn { pos: usize, total: usize },
    /// Full-scale playback pulling from `active`.
    Playing,
    /// Raised-cosine fade-out from `start_gain` -> 0.0 pulling from `source`.
    FadeOut {
        pos: usize,
        total: usize,
        start_gain: f64,
        source: FadeSource,
        after: FadeOutTarget,
    },
    /// Smoothly decays `decay_frame` (the last emitted scaled frame) to 0.0
    /// when a ring runs dry mid-waveform, preventing underrun/EOF/short-fade steps.
    DecayingLastFrame {
        pos: usize,
        total: usize,
        after: FadeOutTarget,
    },
    /// Holding silence after `Pause` fade-out finished.
    PausedSilent,
    /// Emitting pure digital silence bursts before tearing down the hardware stream.
    ClosingZeros { left: usize },
    /// Close silence tail completed; emitting silence until stream stops.
    Closed,
}

/// Sample-accurate callback PCM ring buffer and de-click state machine.
///
/// Every seek, rapid scrub, pause, resume, underrun, EOF, and close transition
/// is $C^1$-continuous in amplitude via raised-cosine ramps, guaranteeing zero
/// single-sample steps on the hardware output bus.
#[allow(dead_code)]
#[derive(Debug)]
pub(crate) struct CallbackPcmQueue {
    format: PcmFormat,
    channels: usize,
    frame_bytes: usize,
    bit_perfect: bool,
    fade_in_frames: usize,
    fade_out_frames: usize,
    decay_frames: usize,
    min_start_frames: usize,
    close_zero_frames: usize,
    active: PcmRing,
    fading: PcmRing,
    scratch_frame: Vec<u8>,
    last_out_frame: Vec<u8>,
    decay_frame: Vec<u8>,
    phase: PlayPhase,
    playing: bool,
    draining: bool,
    consecutive_silent_frames: usize,
    /// Cumulative frames emitted by `render()` over the lifetime of this stream.
    total_stream_frames: u64,
    /// Stream frame index of the first media frame in the current open/seek timeline.
    media_base_stream_frame: Option<u64>,
    /// Media frames pulled from `active` in the current open/seek timeline.
    media_frames_emitted: u64,
    /// Non-media frames (silence, underrun decay, pause silence) emitted after
    /// `media_base_stream_frame` was anchored.
    non_media_frames_since_base: u64,
    underrun_count: u64,
    pause_settled: bool,
    close_settled: bool,
}

#[allow(dead_code)]
impl CallbackPcmQueue {
    pub(crate) fn new(format: PcmFormat, channels: u16, rate: u32, bit_perfect: bool) -> Self {
        let ch = usize::from(channels.max(1));
        let frame_bytes = ch.saturating_mul(format.bytes_per_sample());
        let r = rate.max(1);
        let cap_frames = ms_to_frames(r, CALLBACK_RING_MS).max(2048);
        let fade_in_frames = ms_to_frames(r, CALLBACK_FADE_IN_MS);
        let fade_out_frames = ms_to_frames(r, CALLBACK_FADE_OUT_MS);
        let decay_frames = ms_to_frames(r, CALLBACK_DECAY_MS);
        let min_start_frames = ms_to_frames(r, CALLBACK_PREFILL_MS).min(cap_frames / 4).max(1);
        let close_zero_frames = ms_to_frames(r, CALLBACK_CLOSE_ZERO_MS);
        let mut last_out_frame = vec![0u8; frame_bytes];
        fill_silence(&mut last_out_frame, format);
        let decay_frame = last_out_frame.clone();
        Self {
            format,
            channels: ch,
            frame_bytes,
            bit_perfect,
            fade_in_frames,
            fade_out_frames,
            decay_frames,
            min_start_frames,
            close_zero_frames,
            active: PcmRing::new(cap_frames, frame_bytes),
            fading: PcmRing::new(cap_frames, frame_bytes),
            scratch_frame: vec![0u8; frame_bytes],
            last_out_frame,
            decay_frame,
            phase: PlayPhase::Idle,
            playing: false,
            draining: false,
            consecutive_silent_frames: close_zero_frames,
            total_stream_frames: 0,
            media_base_stream_frame: None,
            media_frames_emitted: 0,
            non_media_frames_since_base: 0,
            underrun_count: 0,
            pause_settled: true,
            close_settled: false,
        }
    }

    #[inline]
    pub(crate) fn frame_bytes(&self) -> usize {
        self.frame_bytes
    }

    #[inline]
    pub(crate) fn queued_frames(&self) -> usize {
        self.active.len_frames()
    }

    #[inline]
    pub(crate) fn free_frames(&self) -> usize {
        self.active.free_frames()
    }

    #[inline]
    pub(crate) fn underrun_count(&self) -> u64 {
        self.underrun_count
    }

    #[inline]
    pub(crate) fn effective_base_frame(&self) -> i64 {
        match self.media_base_stream_frame {
            Some(base) => base.saturating_add(self.non_media_frames_since_base) as i64,
            None => UNANCHORED_BASE_FRAME,
        }
    }

    #[inline]
    pub(crate) fn media_frames_emitted(&self) -> u64 {
        self.media_frames_emitted
    }

    /// Enqueues interleaved PCM bytes into the active ring. Returns frames accepted.
    pub(crate) fn push_bytes(&mut self, data: &[u8]) -> usize {
        self.active.push_bytes(data)
    }

    pub(crate) fn set_draining(&mut self, draining: bool) {
        self.draining = draining;
    }

    /// Resumes or starts playback. Any silent state transitions into a smooth fade-in.
    pub(crate) fn set_playing(&mut self, playing: bool) {
        self.playing = playing;
        if playing {
            self.pause_settled = false;
            match self.phase {
                PlayPhase::PausedSilent => {
                    self.phase = PlayPhase::Idle;
                }
                PlayPhase::FadeOut { after: FadeOutTarget::Pause, .. } => {
                    // Interrupted a pause fade-out before silence completed: finish
                    // ramping down smoothly, then automatically re-enter playback.
                    if let PlayPhase::FadeOut { after, .. } = &mut self.phase {
                        *after = FadeOutTarget::Seek;
                    }
                }
                PlayPhase::DecayingLastFrame { after: FadeOutTarget::Pause, .. } => {
                    if let PlayPhase::DecayingLastFrame { after, .. } = &mut self.phase {
                        *after = FadeOutTarget::Seek;
                    }
                }
                _ => {}
            }
        }
    }

    /// Initiates a smooth fade-out to silence before pausing the hardware stream.
    /// Keeps unplayed frames in `active` intact so resume continues without dropping audio.
    pub(crate) fn begin_pause(&mut self) {
        self.playing = false;
        if self.bit_perfect {
            fill_silence(&mut self.last_out_frame, self.format);
            self.phase = PlayPhase::PausedSilent;
            self.pause_settled = true;
            return;
        }
        match self.phase {
            PlayPhase::Idle | PlayPhase::PausedSilent | PlayPhase::Closed => {
                self.phase = PlayPhase::PausedSilent;
                self.pause_settled = true;
            }
            PlayPhase::Playing => {
                self.pause_settled = false;
                self.phase = PlayPhase::FadeOut {
                    pos: 0,
                    total: self.fade_out_frames,
                    start_gain: 1.0,
                    source: FadeSource::Active,
                    after: FadeOutTarget::Pause,
                };
            }
            PlayPhase::FadeIn { pos, total } => {
                if pos == 0 {
                    self.phase = PlayPhase::PausedSilent;
                    self.pause_settled = true;
                } else {
                    self.pause_settled = false;
                    self.phase = PlayPhase::FadeOut {
                        pos: 0,
                        total: self.fade_out_frames,
                        start_gain: raised_cosine_in(pos, total),
                        source: FadeSource::Active,
                        after: FadeOutTarget::Pause,
                    };
                }
            }
            PlayPhase::FadeOut { ref mut after, .. } => {
                if !matches!(after, FadeOutTarget::Close { .. }) {
                    *after = FadeOutTarget::Pause;
                    self.pause_settled = false;
                }
            }
            PlayPhase::DecayingLastFrame { ref mut after, .. } => {
                if !matches!(after, FadeOutTarget::Close { .. }) {
                    *after = FadeOutTarget::Pause;
                    self.pause_settled = false;
                }
            }
            PlayPhase::ClosingZeros { .. } => {
                self.pause_settled = true;
            }
        }
    }

    /// Non-blocking seek flush: moves old buffered audio into `fading` so the
    /// callback smoothly ramps the old timeline down to 0 while the producer
    /// immediately fills `active` with the new post-seek audio.
    pub(crate) fn flush_seek(&mut self) {
        self.draining = false;
        self.media_base_stream_frame = None;
        self.media_frames_emitted = 0;
        self.non_media_frames_since_base = 0;
        if self.bit_perfect {
            self.active.clear();
            self.fading.clear();
            fill_silence(&mut self.last_out_frame, self.format);
            self.phase = PlayPhase::Idle;
            return;
        }
        match self.phase {
            PlayPhase::Idle | PlayPhase::PausedSilent => {
                self.active.clear();
                self.fading.clear();
                self.phase = if self.playing { PlayPhase::Idle } else { PlayPhase::PausedSilent };
            }
            PlayPhase::Playing => {
                std::mem::swap(&mut self.active, &mut self.fading);
                self.active.clear();
                self.phase = PlayPhase::FadeOut {
                    pos: 0,
                    total: self.fade_out_frames,
                    start_gain: 1.0,
                    source: FadeSource::Fading,
                    after: FadeOutTarget::Seek,
                };
            }
            PlayPhase::FadeIn { pos, total } => {
                if pos == 0 {
                    self.active.clear();
                    self.fading.clear();
                    self.phase = PlayPhase::Idle;
                } else {
                    std::mem::swap(&mut self.active, &mut self.fading);
                    self.active.clear();
                    self.phase = PlayPhase::FadeOut {
                        pos: 0,
                        total: self.fade_out_frames,
                        start_gain: raised_cosine_in(pos, total),
                        source: FadeSource::Fading,
                        after: FadeOutTarget::Seek,
                    };
                }
            }
            PlayPhase::FadeOut { source, ref mut after, .. } => {
                // Rapid back-to-back seek: keep the ongoing fade-out uninterrupted,
                // just replace any queued post-seek audio with the newest target.
                if source == FadeSource::Active {
                    std::mem::swap(&mut self.active, &mut self.fading);
                    self.active.clear();
                    if let PlayPhase::FadeOut { source: ref mut s, after: ref mut a, .. } = self.phase {
                        *s = FadeSource::Fading;
                        if !matches!(a, FadeOutTarget::Close { .. }) {
                            *a = FadeOutTarget::Seek;
                        }
                    }
                } else {
                    self.active.clear();
                    if !matches!(after, FadeOutTarget::Close { .. }) {
                        *after = FadeOutTarget::Seek;
                    }
                }
            }
            PlayPhase::DecayingLastFrame { ref mut after, .. } => {
                self.active.clear();
                if !matches!(after, FadeOutTarget::Close { .. }) {
                    *after = FadeOutTarget::Seek;
                }
            }
            PlayPhase::ClosingZeros { .. } | PlayPhase::Closed => {
                self.active.clear();
                self.fading.clear();
            }
        }
    }

    /// Initiates a graceful shutdown: ramps any playing waveform to 0 and emits
    /// `close_zero_frames` of pure digital silence so AudioFlinger mixes silence
    /// before the stream is stopped and closed.
    pub(crate) fn begin_close(&mut self) {
        self.playing = false;
        if self.bit_perfect {
            self.active.clear();
            self.fading.clear();
            self.phase = PlayPhase::Closed;
            self.close_settled = true;
            return;
        }
        match self.phase {
            PlayPhase::Closed => {
                self.close_settled = true;
            }
            PlayPhase::ClosingZeros { left } => {
                if left == 0 {
                    self.phase = PlayPhase::Closed;
                    self.close_settled = true;
                }
            }
            PlayPhase::Idle | PlayPhase::PausedSilent => {
                let remaining = self.close_zero_frames.saturating_sub(self.consecutive_silent_frames);
                if remaining == 0 {
                    self.phase = PlayPhase::Closed;
                    self.close_settled = true;
                } else {
                    self.phase = PlayPhase::ClosingZeros { left: remaining };
                    self.close_settled = false;
                }
            }
            PlayPhase::Playing => {
                self.close_settled = false;
                self.phase = PlayPhase::FadeOut {
                    pos: 0,
                    total: self.fade_out_frames,
                    start_gain: 1.0,
                    source: FadeSource::Active,
                    after: FadeOutTarget::Close { zero_frames: self.close_zero_frames },
                };
            }
            PlayPhase::FadeIn { pos, total } => {
                if pos == 0 {
                    let remaining = self.close_zero_frames.saturating_sub(self.consecutive_silent_frames);
                    if remaining == 0 {
                        self.phase = PlayPhase::Closed;
                        self.close_settled = true;
                    } else {
                        self.phase = PlayPhase::ClosingZeros { left: remaining };
                        self.close_settled = false;
                    }
                } else {
                    self.close_settled = false;
                    self.phase = PlayPhase::FadeOut {
                        pos: 0,
                        total: self.fade_out_frames,
                        start_gain: raised_cosine_in(pos, total),
                        source: FadeSource::Active,
                        after: FadeOutTarget::Close { zero_frames: self.close_zero_frames },
                    };
                }
            }
            PlayPhase::FadeOut { ref mut after, .. } => {
                self.close_settled = false;
                *after = FadeOutTarget::Close { zero_frames: self.close_zero_frames };
            }
            PlayPhase::DecayingLastFrame { ref mut after, .. } => {
                self.close_settled = false;
                *after = FadeOutTarget::Close { zero_frames: self.close_zero_frames };
            }
        }
    }

    fn finish_fade_target(&mut self, target: FadeOutTarget) {
        fill_silence(&mut self.last_out_frame, self.format);
        self.fading.clear();
        match target {
            FadeOutTarget::Seek => {
                self.phase = if self.playing { PlayPhase::Idle } else { PlayPhase::PausedSilent };
            }
            FadeOutTarget::Pause => {
                self.phase = PlayPhase::PausedSilent;
                self.pause_settled = true;
            }
            FadeOutTarget::Close { zero_frames } => {
                if zero_frames == 0 {
                    self.phase = PlayPhase::Closed;
                    self.close_settled = true;
                } else {
                    self.phase = PlayPhase::ClosingZeros { left: zero_frames };
                }
            }
        }
    }

    fn start_decay(&mut self, after: FadeOutTarget) {
        self.decay_frame.copy_from_slice(&self.last_out_frame);
        self.phase = PlayPhase::DecayingLastFrame {
            pos: 0,
            total: self.decay_frames,
            after,
        };
    }

    #[inline]
    fn record_media_frame(&mut self) {
        if self.media_base_stream_frame.is_none() {
            self.media_base_stream_frame = Some(self.total_stream_frames);
            self.non_media_frames_since_base = 0;
        }
        self.media_frames_emitted += 1;
        self.total_stream_frames += 1;
        self.consecutive_silent_frames = 0;
    }

    #[inline]
    fn record_non_media_frame(&mut self, silent: bool) {
        if self.media_base_stream_frame.is_some() {
            self.non_media_frames_since_base += 1;
        }
        self.total_stream_frames += 1;
        if silent {
            self.consecutive_silent_frames = self.consecutive_silent_frames.saturating_add(1);
        } else {
            self.consecutive_silent_frames = 0;
        }
    }

    /// Renders exactly `out.len() / frame_bytes` frames into `out`.
    /// Returns `(consumed_from_active, pause_or_close_settled)`.
    pub(crate) fn render(&mut self, out: &mut [u8]) -> (usize, bool) {
        if self.frame_bytes == 0 || out.len() < self.frame_bytes {
            return (0, false);
        }
        let num_frames = out.len() / self.frame_bytes;
        let mut active_consumed = 0usize;
        let prev_pause = self.pause_settled;
        let prev_close = self.close_settled;

        for f in 0..num_frames {
            let off = f * self.frame_bytes;
            let dst = &mut out[off..off + self.frame_bytes];

            // Fast path when idle and ready to start.
            if matches!(self.phase, PlayPhase::Idle) && self.playing {
                let ready = self.active.len_frames() >= self.min_start_frames
                    || (self.draining && self.active.len_frames() > 0);
                if ready {
                    self.phase = if self.bit_perfect {
                        PlayPhase::Playing
                    } else {
                        PlayPhase::FadeIn { pos: 0, total: self.fade_in_frames }
                    };
                }
            }

            match self.phase {
                PlayPhase::Idle | PlayPhase::PausedSilent | PlayPhase::Closed => {
                    fill_silence(dst, self.format);
                    fill_silence(&mut self.last_out_frame, self.format);
                    self.record_non_media_frame(true);
                }
                PlayPhase::ClosingZeros { left } => {
                    fill_silence(dst, self.format);
                    fill_silence(&mut self.last_out_frame, self.format);
                    self.record_non_media_frame(true);
                    if left <= 1 {
                        self.phase = PlayPhase::Closed;
                        self.close_settled = true;
                    } else {
                        self.phase = PlayPhase::ClosingZeros { left: left - 1 };
                    }
                }
                PlayPhase::FadeIn { pos, total } => {
                    if self.active.pop_frame(&mut self.scratch_frame) {
                        let gain = raised_cosine_in(pos, total);
                        scale_frame(&self.scratch_frame, dst, self.format, self.channels, gain);
                        self.last_out_frame.copy_from_slice(dst);
                        active_consumed += 1;
                        self.record_media_frame();
                        if pos + 1 >= total {
                            self.phase = PlayPhase::Playing;
                        } else {
                            self.phase = PlayPhase::FadeIn { pos: pos + 1, total };
                        }
                    } else {
                        if !self.draining {
                            self.underrun_count += 1;
                        }
                        if pos == 0 {
                            fill_silence(dst, self.format);
                            self.phase = PlayPhase::Idle;
                            self.record_non_media_frame(true);
                        } else {
                            self.start_decay(FadeOutTarget::Seek);
                            // Emit first decay sample right now on this frame.
                            let gain = raised_cosine_out(0, self.decay_frames);
                            scale_frame(&self.decay_frame, dst, self.format, self.channels, gain);
                            self.last_out_frame.copy_from_slice(dst);
                            self.record_non_media_frame(false);
                            if 1 >= self.decay_frames {
                                self.finish_fade_target(FadeOutTarget::Seek);
                            } else {
                                self.phase = PlayPhase::DecayingLastFrame {
                                    pos: 1,
                                    total: self.decay_frames,
                                    after: FadeOutTarget::Seek,
                                };
                            }
                        }
                    }
                }
                PlayPhase::Playing => {
                    if self.active.pop_frame(dst) {
                        self.last_out_frame.copy_from_slice(dst);
                        active_consumed += 1;
                        self.record_media_frame();
                    } else if self.bit_perfect {
                        if !self.draining {
                            self.underrun_count += 1;
                        }
                        fill_silence(dst, self.format);
                        fill_silence(&mut self.last_out_frame, self.format);
                        self.phase = PlayPhase::Idle;
                        self.record_non_media_frame(true);
                    } else {
                        if !self.draining {
                            self.underrun_count += 1;
                        }
                        self.start_decay(FadeOutTarget::Seek);
                        let gain = raised_cosine_out(0, self.decay_frames);
                        scale_frame(&self.decay_frame, dst, self.format, self.channels, gain);
                        self.last_out_frame.copy_from_slice(dst);
                        self.record_non_media_frame(false);
                        if 1 >= self.decay_frames {
                            self.finish_fade_target(FadeOutTarget::Seek);
                        } else {
                            self.phase = PlayPhase::DecayingLastFrame {
                                pos: 1,
                                total: self.decay_frames,
                                after: FadeOutTarget::Seek,
                            };
                        }
                    }
                }
                PlayPhase::FadeOut { pos, total, start_gain, source, after } => {
                    let popped = match source {
                        FadeSource::Active => self.active.pop_frame(&mut self.scratch_frame),
                        FadeSource::Fading => self.fading.pop_frame(&mut self.scratch_frame),
                    };
                    if popped {
                        let gain = start_gain * raised_cosine_out(pos, total);
                        scale_frame(&self.scratch_frame, dst, self.format, self.channels, gain);
                        self.last_out_frame.copy_from_slice(dst);
                        if source == FadeSource::Active {
                            active_consumed += 1;
                            self.record_media_frame();
                        } else {
                            self.record_non_media_frame(false);
                        }
                        if pos + 1 >= total {
                            self.finish_fade_target(after);
                        } else {
                            self.phase = PlayPhase::FadeOut {
                                pos: pos + 1,
                                total,
                                start_gain,
                                source,
                                after,
                            };
                        }
                    } else {
                        // Source ran dry mid-fade-out: smoothly decay `last_out_frame` to 0.
                        self.start_decay(after);
                        let gain = raised_cosine_out(0, self.decay_frames);
                        scale_frame(&self.decay_frame, dst, self.format, self.channels, gain);
                        self.last_out_frame.copy_from_slice(dst);
                        self.record_non_media_frame(false);
                        if 1 >= self.decay_frames {
                            self.finish_fade_target(after);
                        } else {
                            self.phase = PlayPhase::DecayingLastFrame {
                                pos: 1,
                                total: self.decay_frames,
                                after,
                            };
                        }
                    }
                }
                PlayPhase::DecayingLastFrame { pos, total, after } => {
                    let gain = raised_cosine_out(pos, total);
                    scale_frame(&self.decay_frame, dst, self.format, self.channels, gain);
                    self.last_out_frame.copy_from_slice(dst);
                    self.record_non_media_frame(false);
                    if pos + 1 >= total {
                        self.finish_fade_target(after);
                    } else {
                        self.phase = PlayPhase::DecayingLastFrame { pos: pos + 1, total, after };
                    }
                }
            }
        }

        let settled = (!prev_pause && self.pause_settled) || (!prev_close && self.close_settled);
        (active_consumed, settled)
    }
}

/// Thread-safe wrapper shared between `AndroidAudioSink`, `AudioClockState`, and
/// AAudio's `data_callback` / `error_callback`.
#[allow(dead_code)]
pub(crate) struct PcmCallbackShared {
    queue: Mutex<CallbackPcmQueue>,
    space_cv: Condvar,
    state_cv: Condvar,
    disconnected: AtomicBool,
    effective_base_frame: AtomicI64,
    media_frames_emitted: AtomicU64,
    queued_frames: AtomicU64,
    underrun_count: AtomicU64,
}

#[allow(dead_code)]
impl PcmCallbackShared {
    pub(crate) fn new(format: PcmFormat, channels: u16, rate: u32, bit_perfect: bool) -> Self {
        let q = CallbackPcmQueue::new(format, channels, rate, bit_perfect);
        Self {
            queue: Mutex::new(q),
            space_cv: Condvar::new(),
            state_cv: Condvar::new(),
            disconnected: AtomicBool::new(false),
            effective_base_frame: AtomicI64::new(UNANCHORED_BASE_FRAME),
            media_frames_emitted: AtomicU64::new(0),
            queued_frames: AtomicU64::new(0),
            underrun_count: AtomicU64::new(0),
        }
    }

    fn sync_atomics(&self, q: &CallbackPcmQueue) {
        self.effective_base_frame.store(q.effective_base_frame(), Ordering::Release);
        self.media_frames_emitted.store(q.media_frames_emitted(), Ordering::Release);
        self.queued_frames.store(q.queued_frames() as u64, Ordering::Release);
        self.underrun_count.store(q.underrun_count(), Ordering::Release);
    }

    #[inline]
    pub(crate) fn effective_base_frame(&self) -> Option<i64> {
        let v = self.effective_base_frame.load(Ordering::Acquire);
        (v != UNANCHORED_BASE_FRAME).then_some(v)
    }

    #[inline]
    pub(crate) fn queued_frames(&self) -> u64 {
        self.queued_frames.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn media_frames_emitted(&self) -> u64 {
        self.media_frames_emitted.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn underrun_count(&self) -> u64 {
        self.underrun_count.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn is_disconnected(&self) -> bool {
        self.disconnected.load(Ordering::Acquire)
    }

    pub(crate) fn mark_disconnected(&self) {
        self.disconnected.store(true, Ordering::Release);
        self.space_cv.notify_all();
        self.state_cv.notify_all();
    }

    /// Called from the real-time audio callback thread. Never allocates or sleeps.
    pub(crate) fn render_callback(&self, out: &mut [u8]) {
        let (consumed, settled) = {
            let mut q = self.queue.lock();
            let res = q.render(out);
            self.sync_atomics(&q);
            res
        };
        if consumed > 0 {
            self.space_cv.notify_one();
        }
        if settled {
            self.state_cv.notify_all();
        }
    }

    /// Producer push: writes as many frames as fit. If full and `wait_timeout`
    /// is non-zero (playing), waits up to `wait_timeout` for callback space.
    pub(crate) fn push_bytes(&self, data: &[u8], wait_timeout: Duration) -> usize {
        let mut q = self.queue.lock();
        let written = q.push_bytes(data);
        if written > 0 {
            self.sync_atomics(&q);
            return written;
        }
        if wait_timeout.is_zero() || self.is_disconnected() || q.frame_bytes() == 0 || data.len() < q.frame_bytes() {
            return 0;
        }
        if self.space_cv.wait_for(&mut q, wait_timeout).timed_out() && q.free_frames() == 0 {
            return 0;
        }
        if self.is_disconnected() {
            return 0;
        }
        let written = q.push_bytes(data);
        if written > 0 {
            self.sync_atomics(&q);
        }
        written
    }

    pub(crate) fn set_playing(&self, playing: bool) {
        let mut q = self.queue.lock();
        q.set_playing(playing);
        self.sync_atomics(&q);
    }

    pub(crate) fn set_draining(&self, draining: bool) {
        let mut q = self.queue.lock();
        q.set_draining(draining);
    }

    pub(crate) fn flush_seek(&self) {
        let mut q = self.queue.lock();
        q.flush_seek();
        self.sync_atomics(&q);
        self.space_cv.notify_all();
    }

    /// Ramps to silence before pausing hardware. Waits up to `max_wait` for
    /// the callback to finish the ramp when `stream_running` is true.
    pub(crate) fn pause_and_wait(&self, stream_running: bool, max_wait: Duration) {
        let mut q = self.queue.lock();
        q.begin_pause();
        self.sync_atomics(&q);
        if !stream_running || self.is_disconnected() {
            return;
        }
        let deadline = std::time::Instant::now() + max_wait;
        while !q.pause_settled && !self.is_disconnected() {
            let now = std::time::Instant::now();
            if now >= deadline {
                break;
            }
            if self.state_cv.wait_for(&mut q, deadline - now).timed_out() {
                break;
            }
        }
    }

    /// Ramps to silence and emits zero bursts before closing hardware.
    pub(crate) fn close_and_wait(&self, stream_running: bool, max_wait: Duration) {
        let mut q = self.queue.lock();
        q.begin_close();
        self.sync_atomics(&q);
        self.space_cv.notify_all();
        if !stream_running || self.is_disconnected() {
            return;
        }
        let deadline = std::time::Instant::now() + max_wait;
        while !q.close_settled && !self.is_disconnected() {
            let now = std::time::Instant::now();
            if now >= deadline {
                break;
            }
            if self.state_cv.wait_for(&mut q, deadline - now).timed_out() {
                break;
            }
        }
    }
}

/// Stateful in-place PCM fade-in across arbitrary chunk boundaries.
#[derive(Debug, Default)]
pub(crate) struct PcmFadeIn {
    pos: usize,
    total: usize,
    armed: bool,
}

impl PcmFadeIn {
    pub(crate) fn idle() -> Self {
        Self::default()
    }

    pub(crate) fn armed() -> Self {
        Self {
            pos: 0,
            total: 0,
            armed: true,
        }
    }

    /// Arms a fresh fade-in starting on the next non-empty PCM chunk.
    pub(crate) fn arm(&mut self) {
        self.pos = 0;
        self.total = 0;
        self.armed = true;
    }

    /// Applies the remaining fade-in curve in-place to interleaved little-endian
    /// PCM bytes. Once complete, this is a zero-cost no-op.
    pub(crate) fn apply(
        &mut self,
        bytes: &mut [u8],
        format: PcmFormat,
        channels: usize,
        sample_rate: u32,
    ) {
        if !self.armed && self.pos >= self.total {
            return;
        }
        let ch = channels.max(1);
        let width = format.bytes_per_sample();
        let stride = ch.saturating_mul(width);
        if stride == 0 || bytes.len() < stride {
            return;
        }
        if self.armed {
            self.total = ((sample_rate as usize).saturating_mul(FADE_IN_MS) / 1000).max(1);
            self.pos = 0;
            self.armed = false;
        }
        let total = self.total;
        if self.pos >= total {
            return;
        }
        let avail_frames = bytes.len() / stride;
        let frames = avail_frames.min(total - self.pos);
        let denom = total as f64;
        for f in 0..frames {
            let t = (self.pos + f) as f64 / denom;
            let gain = 0.5 * (1.0 - (std::f64::consts::PI * t).cos());
            let frame_off = f * stride;
            match format {
                PcmFormat::F32 => {
                    let g = gain as f32;
                    for c in 0..ch {
                        let o = frame_off + c * 4;
                        let s = f32::from_le_bytes([bytes[o], bytes[o + 1], bytes[o + 2], bytes[o + 3]]);
                        bytes[o..o + 4].copy_from_slice(&(s * g).to_le_bytes());
                    }
                }
                PcmFormat::F64 => {
                    for c in 0..ch {
                        let o = frame_off + c * 8;
                        let s = f64::from_le_bytes([
                            bytes[o],
                            bytes[o + 1],
                            bytes[o + 2],
                            bytes[o + 3],
                            bytes[o + 4],
                            bytes[o + 5],
                            bytes[o + 6],
                            bytes[o + 7],
                        ]);
                        bytes[o..o + 8].copy_from_slice(&(s * gain).to_le_bytes());
                    }
                }
                PcmFormat::S16 => {
                    for c in 0..ch {
                        let o = frame_off + c * 2;
                        let s = i16::from_le_bytes([bytes[o], bytes[o + 1]]);
                        let scaled = (f64::from(s) * gain)
                            .round()
                            .clamp(f64::from(i16::MIN), f64::from(i16::MAX))
                            as i16;
                        bytes[o..o + 2].copy_from_slice(&scaled.to_le_bytes());
                    }
                }
                PcmFormat::S24 => {
                    for c in 0..ch {
                        let o = frame_off + c * 3;
                        let raw = i32::from_le_bytes([bytes[o], bytes[o + 1], bytes[o + 2], 0]) << 8 >> 8;
                        let scaled = (f64::from(raw) * gain)
                            .round()
                            .clamp(-8_388_608.0, 8_388_607.0)
                            as i32;
                        let le = scaled.to_le_bytes();
                        bytes[o] = le[0];
                        bytes[o + 1] = le[1];
                        bytes[o + 2] = le[2];
                    }
                }
                PcmFormat::S32 => {
                    for c in 0..ch {
                        let o = frame_off + c * 4;
                        let s = i32::from_le_bytes([bytes[o], bytes[o + 1], bytes[o + 2], bytes[o + 3]]);
                        let scaled = (f64::from(s) * gain)
                            .round()
                            .clamp(f64::from(i32::MIN), f64::from(i32::MAX))
                            as i32;
                        bytes[o..o + 4].copy_from_slice(&scaled.to_le_bytes());
                    }
                }
                PcmFormat::U8 => {
                    for c in 0..ch {
                        let o = frame_off + c;
                        let centered = f64::from(bytes[o]) - 128.0;
                        let scaled = (centered * gain + 128.0).round().clamp(0.0, 255.0) as u8;
                        bytes[o] = scaled;
                    }
                }
            }
        }
        self.pos += frames;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn f32_fade_starts_at_zero_ramps_monotonically_and_leaves_tail_untouched() {
        let rate = 48_000;
        let ramp_frames = rate as usize * FADE_IN_MS / 1000;
        let total_frames = ramp_frames + 32;
        let mut bytes = Vec::with_capacity(total_frames * 2 * 4);
        for _ in 0..total_frames {
            bytes.extend_from_slice(&0.8f32.to_le_bytes());
            bytes.extend_from_slice(&(-0.5f32).to_le_bytes());
        }

        let mut fade = PcmFadeIn::armed();
        fade.apply(&mut bytes, PcmFormat::F32, 2, rate);

        let sample = |frame: usize, ch: usize| -> f32 {
            let o = (frame * 2 + ch) * 4;
            f32::from_le_bytes([bytes[o], bytes[o + 1], bytes[o + 2], bytes[o + 3]])
        };
        assert_eq!(sample(0, 0), 0.0, "first frame L must start at exact zero");
        assert_eq!(sample(0, 1), 0.0, "first frame R must start at exact zero");
        let mid = sample(ramp_frames / 2, 0);
        assert!((mid - 0.4).abs() < 0.02, "midpoint gain should be ~0.5, got {mid}");
        for f in 1..ramp_frames {
            assert!(sample(f, 0) >= sample(f - 1, 0), "L ramp must be monotonic at frame {f}");
            assert!(sample(f, 1) <= sample(f - 1, 1), "R ramp must be monotonic at frame {f}");
        }
        for f in ramp_frames..total_frames {
            assert_eq!(sample(f, 0), 0.8, "tail frame {f} L must be untouched");
            assert_eq!(sample(f, 1), -0.5, "tail frame {f} R must be untouched");
        }
    }

    #[test]
    fn chunked_application_matches_single_buffer() {
        let rate = 44_100;
        let total_frames = 600;
        let mut single = Vec::with_capacity(total_frames * 2 * 2);
        for i in 0..total_frames {
            let l = ((i % 7) as i16 - 3) * 4000 + 12_000;
            let r = -l;
            single.extend_from_slice(&l.to_le_bytes());
            single.extend_from_slice(&r.to_le_bytes());
        }
        let mut chunked = single.clone();

        let mut fade_a = PcmFadeIn::armed();
        fade_a.apply(&mut single, PcmFormat::S16, 2, rate);

        let mut fade_b = PcmFadeIn::armed();
        let stride = 4;
        let split1 = 100 * stride;
        let split2 = 350 * stride;
        fade_b.apply(&mut chunked[..split1], PcmFormat::S16, 2, rate);
        fade_b.apply(&mut chunked[split1..split2], PcmFormat::S16, 2, rate);
        fade_b.apply(&mut chunked[split2..], PcmFormat::S16, 2, rate);

        assert_eq!(single, chunked, "chunked fade-in must match single-buffer fade-in bit-for-bit");
    }

    #[test]
    fn all_pcm_formats_start_silent_and_preserve_tail() {
        let rate = 1_000; // 10 frames ramp
        // S24
        {
            let mut buf = Vec::new();
            let val: i32 = 4_000_000;
            let le = val.to_le_bytes();
            for _ in 0..15 {
                buf.extend_from_slice(&le[..3]);
            }
            let mut fade = PcmFadeIn::armed();
            fade.apply(&mut buf, PcmFormat::S24, 1, rate);
            assert_eq!(&buf[0..3], &[0, 0, 0]);
            assert_eq!(&buf[10 * 3..11 * 3], &le[..3]);
        }
        // S32
        {
            let mut buf = Vec::new();
            let val: i32 = -1_000_000_000;
            for _ in 0..15 {
                buf.extend_from_slice(&val.to_le_bytes());
            }
            let mut fade = PcmFadeIn::armed();
            fade.apply(&mut buf, PcmFormat::S32, 1, rate);
            assert_eq!(&buf[0..4], &0i32.to_le_bytes());
            assert_eq!(&buf[10 * 4..11 * 4], &val.to_le_bytes());
        }
        // F64
        {
            let mut buf = Vec::new();
            let val: f64 = 0.75;
            for _ in 0..15 {
                buf.extend_from_slice(&val.to_le_bytes());
            }
            let mut fade = PcmFadeIn::armed();
            fade.apply(&mut buf, PcmFormat::F64, 1, rate);
            assert_eq!(&buf[0..8], &0.0f64.to_le_bytes());
            assert_eq!(&buf[10 * 8..11 * 8], &val.to_le_bytes());
        }
        // U8 (centered at 128)
        {
            let mut buf = vec![240u8; 15];
            let mut fade = PcmFadeIn::armed();
            fade.apply(&mut buf, PcmFormat::U8, 1, rate);
            assert_eq!(buf[0], 128);
            assert_eq!(buf[10], 240);
        }
    }

    #[test]
    fn idle_fade_is_noop_and_rearm_restarts_ramp() {
        let mut buf: Vec<u8> = [0.6f32; 16].iter().flat_map(|s| s.to_le_bytes()).collect();
        let orig = buf.clone();

        let mut fade = PcmFadeIn::idle();
        fade.apply(&mut buf, PcmFormat::F32, 1, 1_000);
        assert_eq!(buf, orig, "idle fade must not touch samples");

        fade.arm();
        fade.apply(&mut buf, PcmFormat::F32, 1, 1_000);
        assert_eq!(&buf[0..4], &0.0f32.to_le_bytes(), "re-armed fade must start at 0");
        assert_eq!(&buf[10 * 4..11 * 4], &0.6f32.to_le_bytes(), "tail after re-armed fade untouched");
    }

    fn sine_f32_stereo(freq: f64, rate: u32, start_frame: usize, frames: usize, amp: f32) -> Vec<u8> {
        let mut out = Vec::with_capacity(frames * 2 * 4);
        for i in 0..frames {
            let t = (start_frame + i) as f64 / f64::from(rate);
            let v = amp * (2.0 * std::f64::consts::PI * freq * t).sin() as f32;
            out.extend_from_slice(&v.to_le_bytes());
            out.extend_from_slice(&(-v).to_le_bytes());
        }
        out
    }

    fn max_step_f32_stereo(bytes: &[u8]) -> (f32, usize) {
        let frames = bytes.len() / 8;
        let mut max_d = 0.0f32;
        let mut max_f = 0usize;
        let mut prev_l = 0.0f32;
        let mut prev_r = 0.0f32;
        for f in 0..frames {
            let o = f * 8;
            let l = f32::from_le_bytes([bytes[o], bytes[o + 1], bytes[o + 2], bytes[o + 3]]);
            let r = f32::from_le_bytes([bytes[o + 4], bytes[o + 5], bytes[o + 6], bytes[o + 7]]);
            let dl = (l - prev_l).abs();
            let dr = (r - prev_r).abs();
            let d = dl.max(dr);
            if d > max_d {
                max_d = d;
                max_f = f;
            }
            prev_l = l;
            prev_r = r;
        }
        (max_d, max_f)
    }

    #[test]
    fn callback_queue_seek_rapid_seek_pause_resume_underrun_close_have_zero_step_clicks() {
        let rate = 44_100u32;
        let burst = 886usize; // Pixel 9 legacy burst size at 44.1 kHz
        let mut q = CallbackPcmQueue::new(PcmFormat::F32, 2, rate, false);
        let mut all_out = Vec::new();
        let mut burst_buf = vec![0u8; burst * 8];

        // 1. Track start (440 Hz @ 0.8 amp; theoretical max natural step = 0.8 * 2pi * 440/44100 = 0.0502)
        // Even at full sine peak, raised-cosine de-click must keep max step < 0.065.
        let seg1 = sine_f32_stereo(440.0, rate, 25, 4410, 0.8); // start at non-zero peak!
        assert!(q.push_bytes(&seg1) > 0);
        q.set_playing(true);
        for _ in 0..3 {
            q.render(&mut burst_buf);
            all_out.extend_from_slice(&burst_buf);
        }
        assert!(q.effective_base_frame() != UNANCHORED_BASE_FRAME);

        // 2. Mid-waveform seek to completely out-of-phase 660 Hz sine
        q.flush_seek();
        assert_eq!(q.effective_base_frame(), UNANCHORED_BASE_FRAME);
        let seg2 = sine_f32_stereo(660.0, rate, 17, 4410, 0.8);
        assert!(q.push_bytes(&seg2) > 0);
        for _ in 0..3 {
            q.render(&mut burst_buf);
            all_out.extend_from_slice(&burst_buf);
        }
        assert!(q.effective_base_frame() != UNANCHORED_BASE_FRAME);

        // 3. Rapid back-to-back seeks (3 scrubs inside 1 burst window)
        q.flush_seek();
        let _ = q.push_bytes(&sine_f32_stereo(330.0, rate, 10, 2000, 0.8));
        q.render(&mut burst_buf[..200 * 8]); // partial fade-out
        all_out.extend_from_slice(&burst_buf[..200 * 8]);
        q.flush_seek();
        let _ = q.push_bytes(&sine_f32_stereo(550.0, rate, 10, 2000, 0.8));
        q.render(&mut burst_buf[..200 * 8]); // still fading out
        all_out.extend_from_slice(&burst_buf[..200 * 8]);
        q.flush_seek();
        let _ = q.push_bytes(&sine_f32_stereo(440.0, rate, 30, 4410, 0.8));
        for _ in 0..4 {
            q.render(&mut burst_buf);
            all_out.extend_from_slice(&burst_buf);
        }

        // 4. Pause -> silence -> resume
        q.begin_pause();
        for _ in 0..2 {
            q.render(&mut burst_buf);
            all_out.extend_from_slice(&burst_buf);
        }
        assert!(q.pause_settled, "pause must settle within 2 bursts");
        q.set_playing(true);
        let _ = q.push_bytes(&sine_f32_stereo(440.0, rate, 30 + 4410, 3000, 0.8));
        for _ in 0..2 {
            q.render(&mut burst_buf);
            all_out.extend_from_slice(&burst_buf);
        }

        // 5. Deliberate underrun (let ring run completely dry mid-waveform)
        for _ in 0..8 {
            q.render(&mut burst_buf);
            all_out.extend_from_slice(&burst_buf);
        }
        assert!(q.underrun_count() >= 1);

        // Recover from underrun cleanly
        let _ = q.push_bytes(&sine_f32_stereo(440.0, rate, 25, 4410, 0.8));
        for _ in 0..3 {
            q.render(&mut burst_buf);
            all_out.extend_from_slice(&burst_buf);
        }

        // 6. Graceful close (track skip): fade-out + 30ms pure zero tail
        q.begin_close();
        let mut close_bursts = 0;
        while !q.close_settled && close_bursts < 10 {
            q.render(&mut burst_buf);
            all_out.extend_from_slice(&burst_buf);
            close_bursts += 1;
        }
        assert!(q.close_settled, "close must settle with fade-out + zero tail");
        // Final 30ms of output must be exact digital zero.
        let tail_frames = ms_to_frames(rate, CALLBACK_CLOSE_ZERO_MS);
        let tail = &all_out[all_out.len() - tail_frames * 8..];
        assert!(tail.iter().all(|&b| b == 0), "final 30ms before stream close must be exact zero");

        // Verify derivative across the ENTIRE concatenated waveform!
        // Max natural 660 Hz step @ 0.8 amp = 0.8 * 2*pi*660/44100 = 0.0752.
        let (max_step, max_frame) = max_step_f32_stereo(&all_out);
        assert!(
            max_step < 0.085,
            "detected click/step discontinuity: max_step={max_step:.5} at frame {max_frame}"
        );
    }

    #[test]
    fn callback_queue_clock_accounting_stays_exact_across_silence_seek_and_pause() {
        let rate = 48_000u32;
        let mut q = CallbackPcmQueue::new(PcmFormat::S16, 2, rate, false);
        let mut buf = vec![0u8; 480 * 4]; // 10ms bursts

        // Render 20ms of startup silence before any audio arrives.
        q.set_playing(true);
        q.render(&mut buf);
        q.render(&mut buf);
        assert_eq!(q.effective_base_frame(), UNANCHORED_BASE_FRAME);

        // Push 50ms of audio and render 30ms.
        let pcm = vec![0x10u8; 2400 * 4];
        assert_eq!(q.push_bytes(&pcm), 2400);
        q.render(&mut buf);
        q.render(&mut buf);
        q.render(&mut buf);
        // First media frame entered at stream frame 960; 1440 media frames emitted.
        assert_eq!(q.effective_base_frame(), 960);
        assert_eq!(q.media_frames_emitted(), 1440);
        assert_eq!(q.total_stream_frames, 960 + 1440);

        // Pause -> fade out (~12ms = 576 frames from active) + remaining silence in 2nd burst (384 frames).
        q.begin_pause();
        q.render(&mut buf);
        q.render(&mut buf);
        assert!(q.pause_settled);
        // Invariant: total_stream_frames == effective_base_frame + media_frames_emitted!
        assert_eq!(
            q.total_stream_frames as i64,
            q.effective_base_frame() + q.media_frames_emitted() as i64,
            "clock frame invariant must hold across pause silence"
        );

        // Seek resets anchor cleanly until post-seek audio begins after fade-out.
        q.set_playing(true);
        q.flush_seek();
        assert_eq!(q.effective_base_frame(), UNANCHORED_BASE_FRAME);
        assert_eq!(q.push_bytes(&pcm), 2400);
        q.render(&mut buf);
        assert_ne!(q.effective_base_frame(), UNANCHORED_BASE_FRAME);
        assert_eq!(
            q.total_stream_frames as i64,
            q.effective_base_frame() + q.media_frames_emitted() as i64
        );
    }

    #[test]
    fn callback_queue_bit_perfect_preserves_samples_verbatim() {
        let rate = 48_000u32;
        let mut q = CallbackPcmQueue::new(PcmFormat::S24, 2, rate, true);
        let frames = 960usize;
        let mut input = Vec::with_capacity(frames * 6);
        for i in 0..frames {
            let v = ((i as i32) * 1234 - 500_000).to_le_bytes();
            input.extend_from_slice(&v[..3]);
            input.extend_from_slice(&v[..3]);
        }
        assert_eq!(q.push_bytes(&input), frames);
        q.set_playing(true);
        let mut out = vec![0u8; frames * 6];
        q.render(&mut out);
        assert_eq!(out, input, "BitPerfectPcm must pass every byte untouched");
    }

    #[test]
    fn callback_queue_all_formats_declick_cleanly() {
        let rate = 48_000u32;
        for fmt in [
            PcmFormat::U8,
            PcmFormat::S16,
            PcmFormat::S24,
            PcmFormat::S32,
            PcmFormat::F32,
            PcmFormat::F64,
        ] {
            let stride = 2 * fmt.bytes_per_sample();
            let mut q = CallbackPcmQueue::new(fmt, 2, rate, false);
            let mut input = vec![0u8; 2400 * stride];
            // Non-zero constant DC signal to expose any missing silence/fade handling.
            for f in 0..2400 {
                let o = f * stride;
                match fmt {
                    PcmFormat::U8 => { input[o] = 220; input[o + 1] = 40; }
                    PcmFormat::S16 => {
                        input[o..o + 2].copy_from_slice(&16000i16.to_le_bytes());
                        input[o + 2..o + 4].copy_from_slice(&(-16000i16).to_le_bytes());
                    }
                    PcmFormat::S24 => {
                        let a = 4_000_000i32.to_le_bytes();
                        let b = (-4_000_000i32).to_le_bytes();
                        input[o..o + 3].copy_from_slice(&a[..3]);
                        input[o + 3..o + 6].copy_from_slice(&b[..3]);
                    }
                    PcmFormat::S32 => {
                        input[o..o + 4].copy_from_slice(&1_000_000_000i32.to_le_bytes());
                        input[o + 4..o + 8].copy_from_slice(&(-1_000_000_000i32).to_le_bytes());
                    }
                    PcmFormat::F32 => {
                        input[o..o + 4].copy_from_slice(&0.5f32.to_le_bytes());
                        input[o + 4..o + 8].copy_from_slice(&(-0.5f32).to_le_bytes());
                    }
                    PcmFormat::F64 => {
                        input[o..o + 8].copy_from_slice(&0.5f64.to_le_bytes());
                        input[o + 8..o + 16].copy_from_slice(&(-0.5f64).to_le_bytes());
                    }
                }
            }
            assert_eq!(q.push_bytes(&input), 2400);
            q.set_playing(true);
            let mut out = vec![0u8; 960 * stride];
            q.render(&mut out);
            // Frame 0 must start at exact silence for every format.
            let mut silence = vec![0u8; stride];
            fill_silence(&mut silence, fmt);
            assert_eq!(&out[..stride], &silence[..], "format {fmt:?} must start at silence");
            // Close must settle cleanly.
            q.begin_close();
            for _ in 0..4 {
                q.render(&mut out);
            }
            assert!(q.close_settled, "format {fmt:?} close must settle");
            assert_eq!(&out[out.len() - stride..], &silence[..], "format {fmt:?} close must end at silence");
        }
    }

    #[test]
    fn pcm_callback_shared_concurrent_seek_pause_close_and_disconnect() {
        use std::sync::Arc;
        let shared = Arc::new(PcmCallbackShared::new(PcmFormat::F32, 2, 48_000, false));
        let cb_thread = Arc::clone(&shared);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_cb = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            let mut burst = vec![0u8; 480 * 8]; // 10ms bursts
            while !stop_cb.load(Ordering::Relaxed) {
                cb_thread.render_callback(&mut burst);
                std::thread::sleep(Duration::from_millis(2));
            }
        });
        let tone = sine_f32_stereo(440.0, 48_000, 12, 4800, 0.7);
        assert!(shared.push_bytes(&tone, Duration::from_millis(20)) > 0);
        shared.set_playing(true);
        std::thread::sleep(Duration::from_millis(10));
        shared.flush_seek();
        assert!(shared.push_bytes(&tone, Duration::from_millis(20)) > 0);
        std::thread::sleep(Duration::from_millis(10));
        shared.pause_and_wait(true, Duration::from_millis(100));
        shared.set_playing(true);
        std::thread::sleep(Duration::from_millis(10));
        shared.close_and_wait(true, Duration::from_millis(150));
        shared.mark_disconnected();
        assert!(shared.is_disconnected());
        stop.store(true, Ordering::Relaxed);
        handle.join().unwrap();
    }
}
