//! When the playback clock runs: the user's play/pause intent plus the
//! buffering hold. The clock stands still at the start until the first
//! frames are ready, after a seek, and whenever a pipeline runs dry while
//! the source has no bytes to give, until about a second of media is
//! buffered past it (or the input ends). Play/pause stay the user's intent:
//! the hold never changes them.
//!
//! The clock itself is the playback's `MasterClock`: the audio output's
//! clock while audio plays (the audio pipeline pauses its output while the
//! clock is held), the free-running clock otherwise. Everything that waits
//! for a media time here re-reads it on every wake, so it follows an audio
//! output that runs fast or slow, and stops with it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{notify_changed_now, SeekOrigin, SeekTarget, SharedState};
use crate::backend::Clock;
use crate::clock::current_monotonic_ns;

/// Media demuxed past the clock before an initial/seek hold lets go, plus a
/// wider mid-stream rebuffer band so trickle networks don't chatter AAudio on every packet.
const BUFFER_AHEAD_SECS: f64 = 1.0;
const REBUFFER_AHEAD_SECS: f64 = 2.5;
/// The most a decoded video frame goes to its sink before it is due (see
/// `VideoSink::frame_lead`); frames later than this past due are dropped
/// (CPU starvation, never data starvation: the clock holds before it passes
/// media that has not arrived).
const VIDEO_LEAD: Duration = Duration::from_millis(100);
/// Isolated late pictures are dropped; sustained lateness holds both tracks.
const VIDEO_LATE_GRACE: Duration = Duration::from_millis(250);
/// While the clock stands still, audio is handed to its sink at most this far
/// past it: enough to have the output primed without blocking a paused sink.
const PREROLL: Duration = Duration::from_millis(100);
/// Compressed video needs enough lookahead while priming to admit a full HEVC/H.264
/// B-frame reference pyramid into MediaCodec before the first due picture emerges.
const VIDEO_PREROLL: Duration = Duration::from_millis(450);
/// The longest timed wait for a media time: it is re-evaluated at least
/// this often, whatever the clock's mapping said.
const MAX_WAIT: Duration = Duration::from_millis(100);
/// The audio's end counts as heard this close to it (the stamps are
/// rounded to the container's time base, the clock counts samples).
const END_SLACK: Duration = Duration::from_millis(5);
/// A running clock that stands still this long has played all its output.
const DRAINED: Duration = Duration::from_millis(100);
/// Slack past the end of what was delivered before a tail wait gives up.
const TAIL_SLACK: Duration = Duration::from_secs(1);
/// A packet more than this past the delivered timeline is a discontinuity
/// (corrupt or hostile stamp), not the stream's end.
const MAX_JUMP_SECS: f64 = 10.0;
/// How often the video pipeline re-polls a sink that has never woken it, and
/// conditions nothing announces (a superseded request, the clock reaching a
/// time).
const VIDEO_RETRY_POLL: Duration = Duration::from_millis(5);
/// The longest retry wait once the video sink has shown it wakes the
/// pipeline (`VideoControl::wake`) when it can make progress: only a guard
/// against a wake it misses.
const VIDEO_RETRY_MAX: Duration = Duration::from_millis(50);

/// The pipelines whose data the clock waits for (subtitles never hold it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Pipe {
    Video = 0,
    Audio = 1,
}

#[derive(Debug, Default)]
struct PipeState {
    /// Running pipeline threads (at most one: a selection switch retires
    /// the old thread before it starts the new one).
    live: u32,
    /// Waiting on an empty lane that has not reached its end.
    starved: bool,
    /// Seek generation for which the pipeline has had output ready.
    primed: Option<u64>,
    /// Once this pipeline takes compressed input, each seek needs a picture.
    requires_picture: bool,
    /// End (seconds) of the newest packet demuxed for the pipeline since the
    /// demuxer last seeked.
    horizon: Option<f64>,
    /// The same, ignoring packets that jump more than `MAX_JUMP_SECS` past
    /// it: where the stream's continuous timeline ends.
    trusted_end: Option<f64>,
}

/// The clock's run state; `SharedState::transport` guards it.
#[derive(Debug)]
pub(super) struct Transport {
    /// The user's intent: between `pause()` and the next `play()`.
    paused: bool,
    /// Since when decoder progress deadlines stand still: the user paused,
    /// or the demuxer waits for bytes that peers have not sent yet.
    idle_since: Option<Instant>,
    /// Completed such stretches, excluded from decoder progress deadlines.
    idle_for: Duration,
    /// Holding the clock for data. Mirrored in `State::buffering`.
    buffering: bool,
    rebuffer_until: Option<f64>,
    video_late_since: Option<Instant>,
    video_catchup_until: Option<Instant>,
    /// The pipelines exist; until then the source is being probed/opened.
    started: bool,
    /// Between retiring one audio consumer and publishing its replacement.
    switching_audio: bool,
    #[cfg(test)]
    pub(super) tail_waiter: Option<std::sync::mpsc::Sender<()>>,
    #[cfg(test)]
    pub(super) hold: Hold,
    /// Playback ended or failed: the clock stops. Only a user's seek after
    /// the end starts it again.
    done: bool,
    /// The clock runs (not paused, not buffering, not done): the free clock
    /// plays, and the audio pipeline plays its output.
    running: bool,
    /// Latest seek generation, and the one the demuxer has applied.
    seek_gen: u64,
    demux_gen: u64,
    /// The demuxer is blocked in a read that waits for bytes.
    source_starved: bool,
    /// The demuxer reached the end of the input.
    demux_eof: bool,
    /// When the demuxer reached the end: the latest media time any tail
    /// wait still waits for.
    tail_limit: Option<Duration>,
    /// The demuxer waits because a lane is full: it cannot buffer more.
    demux_full: bool,
    /// A video retry wait ended on the sink's wake: the sink announces when
    /// it can make progress, so retries wait for that instead of polling.
    video_sink_wakes: bool,
    pipes: [PipeState; 2],
}

impl Transport {
    pub(super) fn new() -> Self {
        Self {
            paused: false,
            idle_since: None,
            idle_for: Duration::ZERO,
            buffering: true,
            rebuffer_until: None,
            video_late_since: None,
            video_catchup_until: None,
            started: false,
            switching_audio: false,
            #[cfg(test)]
            tail_waiter: None,
            #[cfg(test)]
            hold: NEXT_HOLD.take(),
            done: false,
            running: false,
            seek_gen: 0,
            demux_gen: 0,
            source_starved: false,
            demux_eof: false,
            tail_limit: None,
            demux_full: false,
            video_sink_wakes: false,
            pipes: Default::default(),
        }
    }

    fn pipe(&mut self, pipe: Pipe) -> &mut PipeState {
        &mut self.pipes[pipe as usize]
    }

    fn clear_video_lateness(&mut self) {
        self.video_late_since = None;
        self.video_catchup_until = None;
    }

    /// Monotonic deadline time. User pauses and waits for network bytes
    /// stop it; other buffering does not, so a decoder that produces no
    /// picture from data it has still fails.
    fn active_now(&self) -> Instant {
        self.idle_since.unwrap_or_else(Instant::now) - self.idle_for
    }
}

/// When a decoded video frame may go to the sink.
pub(super) enum Due {
    Now,
    /// More than `VIDEO_LEAD` past due: drop it.
    Late,
    /// Resume the recovery hold outside the paced scheduling region.
    CaughtUp,
    /// Apply a transport run-state change, honor a video wake, or service a
    /// newer seek at the outer pump before waiting again. Retained media stays.
    Resync,
    /// The player stopped, failed, or the pipeline was retired.
    Abort,
}

/// Whether media may go to a sink while the clock stands still.
pub(super) enum Preroll {
    Go,
    /// The clock's run state changed: apply it to the sink, then ask again.
    /// Video also uses this for wake/seek so the outer pump can service them.
    Resync,
    /// The player stopped, failed, or the pipeline was retired.
    Abort,
}


/// Counts a pipeline thread as live from spawn until the thread ends,
/// however it ends.
pub(super) struct Live {
    shared: Arc<SharedState>,
    pipe: Pipe,
}

impl Live {
    pub(super) fn new(shared: &Arc<SharedState>, pipe: Pipe) -> Live {
        shared.update(|t| t.pipe(pipe).live += 1);
        Live {
            shared: Arc::clone(shared),
            pipe,
        }
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        let pipe = self.pipe;
        self.shared.update(|t| {
            let p = t.pipe(pipe);
            p.live = p.live.saturating_sub(1);
            if p.live == 0 {
                p.starved = false;
                p.requires_picture = false;
            }
        });
        // The last audio sample need not change the clock's run state.
        if pipe == Pipe::Audio {
            self.shared.transport_cv.notify_all();
        }
    }
}

/// Where a test can hold an engine thread.
#[cfg(test)]
pub(super) enum At<'a> {
    /// The video thread has played its lane and is about to leave.
    VideoLeaves,
    /// The demux loop is about to ask whether every pipeline has left.
    Drained {
        video_left: &'a dyn Fn() -> bool,
        subtitles_left: bool,
    },
}

#[cfg(test)]
#[derive(Clone, Default)]
pub(super) struct Hold(pub(super) Option<Arc<dyn Fn(&SharedState, At<'_>) + Send + Sync>>);

#[cfg(test)]
thread_local! {
    /// The hold of the next player that this thread opens: in place before
    /// the player's own threads start.
    pub(super) static NEXT_HOLD: std::cell::RefCell<Hold> = const { std::cell::RefCell::new(Hold(None)) };
}

#[cfg(test)]
impl std::fmt::Debug for Hold {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Hold")
    }
}

#[cfg(test)]
impl SharedState {
    pub(super) fn hold(&self, at: At<'_>) {
        let hold = self.transport.lock().hold.clone();
        if let Some(hold) = hold.0 {
            hold(self, at);
        }
    }
}

impl SharedState {
    /// A failed final GOP has no more video to present. Release any
    /// decoder hold, but keep the consumer for a seek during the audio tail.
    pub(super) fn wait_after_video_fallback(&self, generation: u64, retired: &AtomicBool) -> bool {
        self.pipe_primed(Pipe::Video, generation);
        self.video_caught_up(generation);
        let mut t = self.transport.lock();
        while !self.superseded(generation, retired)
            && (t.switching_audio || t.pipe(Pipe::Audio).live != 0)
        {
            // Signal under the same lock the track change, seek or final
            // audio drop must take. No test can race ahead of the wait.
            #[cfg(test)]
            if let Some(parked) = t.tail_waiter.take() {
                parked.send(()).unwrap();
            }
            self.transport_cv.wait(&mut t);
        }
        self.seek_changed(generation)
    }

    pub(super) fn switching_audio(&self, switching: bool) {
        self.transport.lock().switching_audio = switching;
        if !switching {
            self.transport_cv.notify_all();
        }
    }

    /// The clock runs: neither paused, buffering nor done.
    pub(super) fn running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    /// Decoder progress deadlines use this clock, not the held media clock.
    pub(super) fn active_now(&self) -> Instant {
        self.transport.lock().active_now()
    }

    /// Applies `f`, re-derives the hold and the clock's run state, and wakes
    /// everything that waits on them. `State::buffering` follows the hold;
    /// each change of it is reported as `Event::Changed`.
    fn update(&self, f: impl FnOnce(&mut Transport)) {
        let (changed, run_changed, buffering_changed) = {
            let mut t = self.transport.lock();
            let before = (t.paused, t.buffering, t.seek_gen);
            f(&mut t);
            let idle = t.paused || t.source_starved;
            match (idle, t.idle_since) {
                (true, None) => t.idle_since = Some(Instant::now()),
                (false, Some(since)) => {
                    t.idle_for += since.elapsed();
                    t.idle_since = None;
                }
                _ => {}
            }
            self.rebuffer(&mut t);
            let run = !t.paused && !t.buffering && !t.done && !self.stopped.load(Ordering::SeqCst);
            let run_changed = run != t.running;
            if run_changed {
                t.running = run;
                self.master.set_running(run);
                self.running.store(run, Ordering::SeqCst);
            }
            let buffering_changed = before.1 != t.buffering;
            if buffering_changed {
                self.state.lock().buffering = t.buffering;
            }
            let changed = run_changed || before != (t.paused, t.buffering, t.seek_gen);
            (changed, run_changed, buffering_changed)
        };
        if changed {
            self.transport_cv.notify_all();
        }
        if run_changed {
            // Pipelines idle on an empty lane still have to pause or resume
            // their sinks.
            self.wake_lanes();
        }
        if buffering_changed {
            notify_changed_now(self);
        }
    }

    pub(super) fn wake_lanes(&self) {
        for lane in self.lanes.lock().iter() {
            drop(lane.queue.lock());
            lane.cv.notify_all();
        }
    }

    /// Enters or leaves the buffering hold.
    fn rebuffer(&self, t: &mut Transport) {
        if t.done || t.pipes[Pipe::Video as usize].live == 0 {
            t.clear_video_lateness();
        }
        if t.done {
            t.buffering = false;
            return;
        }
        if !t.started || self.stopped.load(Ordering::SeqCst) {
            return;
        }
        if t.video_catchup_until.is_some() {
            t.buffering = true;
            return;
        }
        let live = |p: &&PipeState| p.live > 0;
        let was_buffering = t.buffering;
        if !t.buffering {
            // Underrun: a pipeline ran dry and the source has no bytes for
            // the demuxer. Stop before the clock passes media that has not
            // arrived (released again below if enough is in fact buffered).
            let dry = t.pipes.iter().filter(live).any(|p| p.starved);
            if !(dry && t.source_starved && !t.demux_eof) {
                return;
            }
            t.buffering = true;
        }
        if t.demux_gen != t.seek_gen {
            // The demuxer has not seeked yet: whatever is queued is stale.
            return;
        }
        let generation = t.seek_gen;
        let ready = |p: &&PipeState| p.primed == Some(generation);
        if t.demux_full {
            // Empty lanes can let other tracks move. Once compressed input
            // arrived in this generation, only a decoded picture is ready:
            // keep that rule across seeks, before the worker reads a packet.
            if t.pipes.iter().filter(live).all(|p| ready(&p)
                || (p.starved && !(p.requires_picture && p.horizon.is_some())))
            {
                t.buffering = false;
                t.rebuffer_until = None;
            }
            return;
        }
        let now = self.master.now().unwrap_or_default().as_secs_f64();
        let primed = t.pipes.iter().filter(live).all(|p| ready(&p));
        let target = t.rebuffer_until.map_or(now + BUFFER_AHEAD_SECS, |floor| floor.max(now + REBUFFER_AHEAD_SECS));
        let enough = t.demux_eof
            || t.pipes
                .iter()
                .filter(live)
                .all(|p| p.horizon.is_some_and(|h| h >= target));
        if primed && enough {
            t.buffering = false;
            t.rebuffer_until = None;
        } else if !was_buffering && t.buffering {
            t.rebuffer_until = Some(now + REBUFFER_AHEAD_SECS);
        }
    }

    /// `play()` / `pause()`: the user's intent.
    pub(super) fn set_paused(&self, paused: bool) {
        self.update(|t| t.paused = paused);
    }

    /// `seek()`: the clock jumps to `to` and holds until the pipelines have
    /// output from there and enough is buffered. The free clock leads until
    /// the audio plays from `to`.
    pub(super) fn seek_clock(&self, to: Duration) {
        self.update(|t| {
            if t.done && !self.failed.load(Ordering::SeqCst) {
                t.done = false;
                let mut state = self.state.lock();
                state.ended = false;
                state.playing = !t.paused;
            }
            let mut target = self.seek_target.lock();
            t.seek_gen = t.seek_gen.wrapping_add(1);
            self.master.seek(to, t.seek_gen);
            t.clear_video_lateness();
            for p in &mut t.pipes {
                p.horizon = None;
                p.trusted_end = None;
                p.primed = None;
            }
            t.demux_eof = false;
            t.tail_limit = None;
            t.demux_full = false;
            t.buffering = true;
            t.rebuffer_until = None;
            // Publish the target and generation only after the clock holds.
            // The demuxer reads the pair under the same target lock.
            *target = Some(SeekTarget {
                target: to,
                origin: SeekOrigin::User,
            });
            self.seek_gen.store(t.seek_gen, Ordering::SeqCst);
        });
    }

    /// Internal output recovery seek: preserves origin and original deadline,
    /// checks expected generation under the transport/target lock order to avoid
    /// overwriting a newer user seek.
    pub(super) fn request_recovery_seek(
        &self,
        to: Duration,
        deadline: Instant,
        expected_gen: u64,
    ) -> bool {
        let mut published = false;
        self.update(|t| {
            let mut target = self.seek_target.lock();
            if t.seek_gen != expected_gen {
                return;
            }
            t.seek_gen = t.seek_gen.wrapping_add(1);
            self.master.seek(to, t.seek_gen);
            t.clear_video_lateness();
            for p in &mut t.pipes {
                p.horizon = None;
                p.trusted_end = None;
                p.primed = None;
            }
            t.demux_eof = false;
            t.tail_limit = None;
            t.demux_full = false;
            t.buffering = true;
            t.rebuffer_until = None;
            *target = Some(SeekTarget {
                target: to,
                origin: SeekOrigin::InternalRecovery { deadline },
            });
            self.seek_gen.store(t.seek_gen, Ordering::SeqCst);
            published = true;
        });
        published
    }

    /// Audio output flushed or failed and lost already-queued samples from
    /// `to`: seek back to `to` so the demuxer and pipelines re-feed cleanly,
    /// without overwriting a newer user seek or failing non-seekable streams.
    pub(super) fn request_audio_recovery_seek(&self, to: Duration, expected_gen: u64) -> bool {
        let mut published = false;
        self.update(|t| {
            let mut target = self.seek_target.lock();
            if t.seek_gen != expected_gen || t.done || self.stopped.load(Ordering::SeqCst) {
                return;
            }
            t.seek_gen = t.seek_gen.wrapping_add(1);
            self.master.seek(to, t.seek_gen);
            t.clear_video_lateness();
            for p in &mut t.pipes {
                p.horizon = None;
                p.trusted_end = None;
                p.primed = None;
            }
            t.demux_eof = false;
            t.tail_limit = None;
            t.demux_full = false;
            t.buffering = true;
            t.rebuffer_until = None;
            *target = Some(SeekTarget {
                target: to,
                origin: SeekOrigin::User,
            });
            self.seek_gen.store(t.seek_gen, Ordering::SeqCst);
            published = true;
        });
        if published {
            self.state.lock().position = to;
            self.wake_lanes();
        }
        published
    }

    /// The pipelines are running: from now on the hold follows their data.
    pub(super) fn pipelines_started(&self) {
        self.update(|t| t.started = true);
    }

    /// Playback ended or failed: the clock stops where it is.
    pub(super) fn finish(&self) {
        self.update(|t| t.done = true);
    }

    /// Everything has played: the clock stops and `State` says so. False
    /// when a newer seek waits for the demuxer, or the playback failed.
    pub(super) fn end(&self) -> bool {
        let mut ended = false;
        self.update(|t| {
            if t.done || t.seek_gen != t.demux_gen {
                return;
            }
            t.done = true;
            let mut state = self.state.lock();
            state.ended = true;
            state.playing = false;
            ended = true;
        });
        ended
    }

    /// Waits after `end` for a seek, or for the player to be dropped.
    pub(super) fn wait_after_end(&self) {
        let mut t = self.transport.lock();
        while t.done && !self.stopped.load(Ordering::SeqCst) {
            self.transport_cv.wait(&mut t);
        }
    }

    /// The player is being dropped (`stopped` is set): wake every waiter.
    pub(super) fn stop(&self) {
        self.update(|_| {});
        self.wake_clock_waiters();
        self.wake_lanes();
    }

    /// Wakes every thread waiting on the clock, e.g. a retired pipeline.
    pub(super) fn wake_clock_waiters(&self) {
        drop(self.transport.lock());
        self.transport_cv.notify_all();
    }

    pub(super) fn pipe_starved(&self, pipe: Pipe, starved: bool) {
        self.update(|t| t.pipe(pipe).starved = starved);
    }

    pub(super) fn pipe_pending(&self, pipe: Pipe, generation: u64) {
        self.update(|t| {
            if t.seek_gen == generation {
                if pipe == Pipe::Video {
                    t.clear_video_lateness();
                }
                let p = t.pipe(pipe);
                p.requires_picture = true;
                p.primed = None;
                t.buffering = true;
            }
        });
        self.wake_clock_waiters();
    }

    /// The pipeline has output ready (decoded and past the seek target) for
    /// seek generation `generation`; clock waiters wake even when the hold
    /// stays.
    pub(super) fn pipe_primed(&self, pipe: Pipe, generation: u64) {
        self.update(|t| {
            if t.seek_gen == generation {
                t.pipe(pipe).primed = Some(generation);
            }
        });
        self.wake_clock_waiters();
    }

    /// Compressed video still needs input before it can release the clock.
    /// Nonvideo lanes may exceed their duration bound during this hold, but
    /// never their byte bounds: audio is retained until it can play.
    pub(super) fn video_priming(&self) -> bool {
        let t = self.transport.lock();
        let video = &t.pipes[Pipe::Video as usize];
        video.live > 0 && video.requires_picture && video.primed != Some(t.seek_gen)
    }


    /// Keep the existing late-picture cutoff, but stop audio from continually
    /// outrunning a software decoder. User pause time never spends this budget.
    pub(super) fn video_late(&self, pts: Duration, generation: u64) {
        self.update(|t| {
            if t.seek_gen != generation || t.paused || t.done {
                return;
            }
            if self.master.now().unwrap_or_default() <= pts.saturating_add(VIDEO_LEAD) {
                return; // A bogus timestamp beyond the tail is not CPU lateness.
            }
            let now = t.active_now();
            let since = *t.video_late_since.get_or_insert(now);
            if t.video_catchup_until.is_none() && now.duration_since(since) >= VIDEO_LATE_GRACE {
                t.video_catchup_until = Some(now + super::READY_TIMEOUT);
                t.buffering = true;
            }
        });
    }

    pub(super) fn video_catchup_expired(&self, generation: u64) -> bool {
        let t = self.transport.lock();
        t.seek_gen == generation
            && t.video_catchup_until.is_some_and(|until| t.active_now() >= until)
    }

    pub(super) fn video_caught_up(&self, generation: u64) {
        self.update(|t| {
            if t.seek_gen == generation {
                t.clear_video_lateness();
            }
        });
    }
    pub(super) fn source_starved(&self, starved: bool) {
        self.update(|t| t.source_starved = starved);
    }

    /// The demuxer queued media for `pipe` up to `end` seconds.
    pub(super) fn demuxed(&self, pipe: Pipe, end: f64) {
        self.update(|t| {
            let p = t.pipe(pipe);
            p.horizon = Some(p.horizon.map_or(end, |h| h.max(end)));
            match p.trusted_end {
                None => p.trusted_end = Some(end),
                Some(e) if end <= e + MAX_JUMP_SECS => p.trusted_end = Some(e.max(end)),
                Some(_) => {}
            }
        });
    }

    /// The demuxer applied seek `generation`: the lanes are empty.
    pub(super) fn demux_seeked(&self, generation: u64) {
        self.update(|t| {
            t.demux_gen = generation;
            for p in &mut t.pipes {
                p.horizon = None;
                p.trusted_end = None;
            }
            t.demux_eof = false;
            t.tail_limit = None;
            t.demux_full = false;
            t.rebuffer_until = None;
        });
    }

    pub(super) fn demux_eof(&self, eof: bool) {
        // Whatever is still queued or held in a decoder ends no later than
        // the continuous timeline the demuxer delivered; a hostile stamp
        // that jumped away from it is not trusted.
        let now = self.master.now().unwrap_or_default();
        let queued = now + Duration::from_secs_f64(super::QUEUE_MAX_SECS);
        self.update(|t| {
            t.demux_eof = eof;
            t.tail_limit = eof.then(|| {
                let delivered = t.pipes.iter().filter_map(|p| p.trusted_end).fold(0.0, f64::max);
                queued.max(Duration::from_secs_f64(delivered.max(0.0))) + TAIL_SLACK
            });
        });
    }

    pub(super) fn demux_full(&self, full: bool) {
        self.update(|t| t.demux_full = full);
    }

    pub(super) fn expired_before_prepare(
        &self,
        pts: Duration,
        applied: Option<bool>,
        seen_seek: u64,
        retired: &AtomicBool,
    ) -> bool {
        let t = self.transport.lock();
        matches!(self.video_time(&t, pts, applied, seen_seek, retired), Err(Due::Late))
    }

    // Use the same clock, generation and grace interval before and after
    // preparation. A wake or a producer change takes priority over lateness.
    fn video_time(
        &self,
        t: &Transport,
        pts: Duration,
        applied: Option<bool>,
        seen_seek: u64,
        retired: &AtomicBool,
    ) -> Result<Duration, Due> {
        if self.terminal(retired) {
            return Err(Due::Abort);
        }
        if self.seek_changed(seen_seek)
            || applied != Some(t.running)
            || self.video_wake.load(Ordering::SeqCst)
        {
            return Err(Due::Resync);
        }
        let now = self.master.now().unwrap_or_default();
        if now > pts.saturating_add(VIDEO_LEAD) || t.tail_limit.is_some_and(|limit| pts > limit) {
            return Err(Due::Late);
        }
        Ok(now)
    }

    /// Waits until a decoded video frame at `pts` should go to its sink:
    /// `lead` before `pts` on the clock (at most `VIDEO_LEAD`); more than
    /// `VIDEO_LEAD` past `pts` it is late. Re-reads the clock on every wake:
    /// its run state changing, or the time its mapping gives for the frame.
    pub(super) fn wait_due(
        &self,
        pts: Duration,
        lead: Duration,
        applied: Option<bool>,
        seen_seek: u64,
        retired: &AtomicBool,
    ) -> Due {
        let due = pts.saturating_sub(lead.min(VIDEO_LEAD));
        let mut t = self.transport.lock();
        loop {
            let now = match self.video_time(&t, pts, applied, seen_seek, retired) {
                Ok(now) => now,
                Err(reason) => return reason,
            };
            if t.video_catchup_until.is_some() && pts >= now {
                // The caller retains this picture and clears the hold after
                // restoring scheduling, before notifying the application.
                return Due::CaughtUp;
            }
            if due <= now {
                t.video_late_since = None;
                return Due::Now;
            }
            if t.running {
                let wait = self.until(due, now);
                self.transport_cv.wait_for(&mut t, wait);
            } else {
                self.transport_cv.wait(&mut t);
            }
        }
    }

    /// How long until the clock reaches `at` (it reads `now`), for a timed
    /// wait: from the clock's own mapping when it has one (an audio output's
    /// timestamps follow a device that runs fast or slow), else the media
    /// time between. Between 1 ms and `MAX_WAIT`: the caller re-reads the
    /// clock when it wakes.
    fn until(&self, at: Duration, now: Duration) -> Duration {
        let wait = match self.master.monotonic_ns_at(at) {
            Some(ns) => Duration::from_nanos((ns - current_monotonic_ns()).max(0) as u64),
            None => at.saturating_sub(now),
        };
        wait.clamp(Duration::from_millis(1), MAX_WAIT)
    }

    /// While the clock stands still, waits until media at `pts` is within
    /// `PREROLL` of it. `Resync` as soon as the clock's run state differs
    /// from `applied`, the one the caller's sink follows: an audio output
    /// left playing while the clock is held would run the clock on.
    pub(super) fn preroll(
        &self,
        pts: Duration,
        applied: Option<bool>,
        ahead: Option<Duration>,
        seen_seek: u64,
        retired: &AtomicBool,
    ) -> Preroll {
        let mut t = self.transport.lock();
        loop {
            // Audio keeps seek-as-Abort: the audio consumer restarts on seek.
            if self.superseded(seen_seek, retired) || self.failed.load(Ordering::SeqCst) {
                return Preroll::Abort;
            }
            if applied != Some(t.running) {
                return Preroll::Resync;
            }
            let now = self.master.now().unwrap_or_default();
            // Nothing waits for a stamp past the end's horizon.
            let pts = t.tail_limit.map_or(pts, |limit| pts.min(limit));
            if t.running {
                if let Some(ahead) = ahead {
                    if pts > now + ahead {
                        let wait = self.until(pts - ahead, now);
                        self.transport_cv.wait_for(&mut t, wait);
                        continue;
                    }
                }
                return Preroll::Go;
            }
            if !t.paused && pts <= now + PREROLL {
                return Preroll::Go;
            }
            // Audio whose first sample after start or seek lies past `PREROLL`,
            // or that arrived while user-paused (so we do not write into a
            // pausing/paused sink): mark the lane primed so buffering clears or
            // the free clock can advance up to `pts`, then wait.
            if t.seek_gen == seen_seek && t.pipe(Pipe::Audio).primed != Some(seen_seek) {
                drop(t);
                self.pipe_primed(Pipe::Audio, seen_seek);
                t = self.transport.lock();
                continue;
            }
            self.transport_cv.wait(&mut t);
        }
    }

    pub(super) fn preroll_video(
        &self,
        pts: Duration,
        applied: Option<bool>,
        ahead: Option<Duration>,
        seen_seek: u64,
        retired: &AtomicBool,
    ) -> Preroll {
        let mut t = self.transport.lock();
        loop {
            if self.terminal(retired) {
                return Preroll::Abort;
            }
            if self.seek_changed(seen_seek)
                || applied != Some(t.running)
                || self.video_wake.load(Ordering::SeqCst)
            {
                return Preroll::Resync;
            }
            let now = self.master.now().unwrap_or_default();
            // Nothing waits for a stamp past the end's horizon.
            let pts = t.tail_limit.map_or(pts, |limit| pts.min(limit));
            if t.running {
                if let Some(ahead) = ahead {
                    if pts > now + ahead {
                        let wait = self.until(pts - ahead, now);
                        self.transport_cv.wait_for(&mut t, wait);
                        continue;
                    }
                }
                return Preroll::Go;
            }
            if pts <= now + VIDEO_PREROLL {
                return Preroll::Go;
            }
            self.transport_cv.wait(&mut t);
        }
    }

    /// Waits until the clock reaches `at`, the end of the audio written: its
    /// last samples have been heard. False when stopped, retired or
    /// superseded by a seek. A clock that stands still while running has
    /// played everything it was given, which ends the wait too (its sample
    /// count falls short of the stamps where they have a gap).
    pub(super) fn wait_heard(
        &self, at: Duration, seen_seek: u64, retired: &AtomicBool,
        mut apply_running: impl FnMut(bool),
    ) -> bool {
        #[cfg(target_os = "macos")]
        let _timing = crate::clock::timing::Guard::enter();
        let mut t = self.transport.lock();
        let mut still: Option<(Duration, Instant)> = None;
        loop {
            if self.superseded(seen_seek, retired) {
                return false;
            }
            // Sink play/pause are platform calls: never under the lock.
            let running = t.running;
            parking_lot::MutexGuard::unlocked(&mut t, || apply_running(running));
            if self.superseded(seen_seek, retired) {
                return false;
            }
            if t.running != running {
                continue;
            }
            let now = self.master.now().unwrap_or_default();
            if now + END_SLACK >= at.min(t.tail_limit.unwrap_or(at)) {
                return true;
            }
            if !t.running {
                still = None;
                self.transport_cv.wait(&mut t);
                continue;
            }
            match still {
                Some((position, since)) if position == now => {
                    if since.elapsed() >= DRAINED {
                        return true;
                    }
                }
                _ => still = Some((now, Instant::now())),
            }
            let wait = self.until(at, now).min(DRAINED);
            self.transport_cv.wait_for(&mut t, wait);
        }
    }


    /// A sink made no room in its bounded write, or is unavailable until the
    /// platform resumes. While the clock stands still nothing drains the
    /// output, so wait for it to run instead of polling the device; a
    /// running output gets a short wait. Pause/seek/drop interrupt both,
    /// and the caller retries the same PCM. False when that PCM is stale.
    pub(super) fn wait_output(&self, seen_seek: u64, retired: &AtomicBool) -> bool {
        let mut t = self.transport.lock();
        if t.running {
            self.transport_cv.wait_for(&mut t, Duration::from_millis(5));
        }
        while !t.running && !self.superseded(seen_seek, retired) {
            self.transport_cv.wait(&mut t);
        }
        !self.superseded(seen_seek, retired)
    }

    /// The output is unavailable until the platform resumes it, and resuming
    /// plays the player. Waits for that rather than reopening the output in
    /// the background. An output still missing after `play` is retried
    /// after a short wait. False when the caller's PCM is stale.
    pub(super) fn wait_resumed(&self, seen_seek: u64, retired: &AtomicBool) -> bool {
        let mut t = self.transport.lock();
        if !t.paused {
            self.transport_cv.wait_for(&mut t, Duration::from_millis(5));
        }
        while t.paused && !self.superseded(seen_seek, retired) {
            self.transport_cv.wait(&mut t);
        }
        !self.superseded(seen_seek, retired)
    }

    /// The video sink refused input, or has a transition, finish or first
    /// picture still pending: the caller retries. Waits for the sink's wake
    /// (`video_wake`), a seek past `seen_seek`, a change of the clock's run
    /// state, or the end of the pipeline. A sink that has never woken the
    /// pipeline is re-polled every `VIDEO_RETRY_POLL`; once one has, the
    /// timed wait is only a guard against a missed wake.
    pub(super) fn video_wait_retry(&self, seen_seek: u64, retired: &AtomicBool) {
        let mut t = self.transport.lock();
        let running = t.running;
        let cap = if t.video_sink_wakes { VIDEO_RETRY_MAX } else { VIDEO_RETRY_POLL };
        let deadline = Instant::now() + cap;
        let mut waited = false;
        loop {
            // Checked under the lock `wake_clock_waiters` takes before it
            // notifies: a wake after this check ends the wait below.
            if self.video_wake.load(Ordering::SeqCst) {
                // A wake that ended a wait: the sink announces progress.
                t.video_sink_wakes |= waited;
                return;
            }
            if t.running != running || self.superseded(seen_seek, retired) {
                return;
            }
            if self.transport_cv.wait_until(&mut t, deadline).timed_out() {
                return;
            }
            waited = true;
        }
    }

    /// A short fixed wait for what nothing announces: a superseded request,
    /// or the clock reaching a time. Ends early on a video wake.
    pub(super) fn video_wait_brief(&self) {
        let mut t = self.transport.lock();
        if !self.video_wake.load(Ordering::SeqCst) {
            self.transport_cv.wait_for(&mut t, VIDEO_RETRY_POLL);
        }
    }

    /// Without realtime pacing nothing waits on the clock: a paused player
    /// parks its pipelines here instead.
    pub(super) fn wait_while_paused(&self, retired: &AtomicBool) {
        let mut t = self.transport.lock();
        while t.paused && !self.stopped.load(Ordering::SeqCst) && !retired.load(Ordering::SeqCst) {
            self.transport_cv.wait(&mut t);
        }
    }

    pub(super) fn video_wait_while_paused(&self, retired: &AtomicBool) {
        let mut t = self.transport.lock();
        while t.paused && !self.stopped.load(Ordering::SeqCst) && !retired.load(Ordering::SeqCst) {
            if self.video_wake.load(Ordering::SeqCst) {
                break;
            }
            self.transport_cv.wait(&mut t);
        }
    }

    /// Stopped, failed, or the caller's pipeline thread was retired.
    fn terminal(&self, retired: &AtomicBool) -> bool {
        self.stopped.load(Ordering::SeqCst)
            || self.failed.load(Ordering::SeqCst)
            || retired.load(Ordering::SeqCst)
    }

    fn seek_changed(&self, seen_seek: u64) -> bool {
        self.seek_gen.load(Ordering::SeqCst) != seen_seek
    }

    /// True when the player stopped, failed, retired the caller's pipeline
    /// thread, or a newer seek arrived.
    fn superseded(&self, seen_seek: u64, retired: &AtomicBool) -> bool {
        self.terminal(retired) || self.seek_changed(seen_seek)
    }
}

#[cfg(test)]
mod preroll_tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn expired_picture_never_overrides_a_transport_change() {
        let shared = super::super::smoothness_tests::test_shared();
        shared.pipelines_started();
        shared.master.set_running(false);
        shared.master.seek(Duration::from_secs(2), 0);
        let retired = AtomicBool::new(false);
        let running = shared.running();
        let expired = |at, applied, generation| {
            shared.expired_before_prepare(at, Some(applied), generation, &retired)
        };
        let late = Duration::from_secs(1);
        assert!(expired(late, running, 0));
        assert!(!expired(Duration::MAX, running, 0));
        assert!(!expired(late, !running, 0));
        assert!(!expired(late, running, 1));
        shared.video_wake.store(true, Ordering::SeqCst);
        assert!(!expired(late, running, 0));
        shared.video_wake.store(false, Ordering::SeqCst);
        retired.store(true, Ordering::SeqCst);
        assert!(!expired(late, running, 0));
        retired.store(false, Ordering::SeqCst);
        shared.transport.lock().tail_limit = Some(Duration::from_secs(3));
        assert!(!expired(Duration::from_secs(3), running, 0));
        assert!(expired(Duration::from_secs(4), running, 0));
    }

    #[test]
    fn preroll_does_not_return_go_when_paused() {
        let shared = super::super::smoothness_tests::test_shared();
        let _audio_live = Live::new(&shared, Pipe::Audio);
        shared.pipelines_started();
        let retired = AtomicBool::new(false);

        // During unpaused startup buffering, audio within PREROLL may prime.
        assert!(matches!(
            shared.preroll(Duration::from_millis(20), Some(false), None, 0, &retired),
            Preroll::Go
        ));

        // Once user-paused, preroll must NOT return Go even for pts <= now + PREROLL.
        shared.set_paused(true);
        let shared_thread = Arc::clone(&shared);
        let retired_thread = Arc::new(AtomicBool::new(false));
        let retired_flag = Arc::clone(&retired_thread);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let res = shared_thread.preroll(
                Duration::from_millis(20),
                Some(false),
                None,
                0,
                &retired_flag,
            );
            let _ = done_tx.send(matches!(res, Preroll::Go));
        });

        // Spurious wakes while paused must keep preroll parked, never returning Go.
        std::thread::sleep(Duration::from_millis(30));
        shared.wake_clock_waiters();
        assert!(
            matches!(
                done_rx.recv_timeout(Duration::from_millis(100)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ),
            "preroll returned while paused"
        );

        // Unpausing releases preroll (Go because buffering still holds and !paused).
        shared.set_paused(false);
        let got_go = done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("preroll did not wake on unpause");
        handle.join().unwrap();
        assert!(got_go, "unpaused buffering preroll should return Go");
    }
}

#[cfg(test)]
mod video_retry_tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    /// Runs one `video_wait_retry` on its own thread while `act` runs under
    /// the transport lock until the wait returns or `act` reports done.
    /// Under that lock the waiter is either before its first check or
    /// parked on `transport_cv`, never between the two.
    fn retry_while(shared: &Arc<SharedState>, mut act: impl FnMut(&SharedState) -> bool) {
        let done = Arc::new(AtomicBool::new(false));
        let waiter = {
            let (shared, done) = (Arc::clone(shared), Arc::clone(&done));
            std::thread::spawn(move || {
                shared.video_wait_retry(0, &AtomicBool::new(false));
                done.store(true, Ordering::SeqCst);
            })
        };
        while !done.load(Ordering::SeqCst) {
            let t = shared.transport.lock();
            let finished = act(shared);
            drop(t);
            if finished {
                break;
            }
            std::thread::yield_now();
        }
        waiter.join().unwrap();
    }

    #[test]
    fn a_sink_wake_ends_a_parked_video_retry_and_is_remembered() {
        let shared = super::super::smoothness_tests::test_shared();
        // A round misses only when the 5 ms poll expires before this thread
        // sees the parked waiter; the wake itself is never timed.
        for _ in 0..100 {
            shared.video_wake.store(false, Ordering::SeqCst);
            retry_while(&shared, |shared| {
                // Wake the way a sink does, but only once the waiter is parked.
                shared.video_wake.store(true, Ordering::SeqCst);
                if shared.transport_cv.notify_all() > 0 {
                    return true;
                }
                shared.video_wake.store(false, Ordering::SeqCst);
                false
            });
            if shared.transport.lock().video_sink_wakes {
                return;
            }
        }
        panic!("a sink wake never ended a parked video retry wait");
    }

    #[test]
    fn a_pending_sink_wake_skips_the_video_retry_wait_without_latching() {
        let shared = super::super::smoothness_tests::test_shared();
        shared.video_wake.store(true, Ordering::SeqCst);
        retry_while(&shared, |shared| {
            assert_eq!(shared.transport_cv.notify_all(), 0, "parked despite a pending sink wake");
            false
        });
        assert!(!shared.transport.lock().video_sink_wakes, "a wake that ended no wait latched the sink");
    }
}

#[cfg(all(test, target_os = "macos"))]
mod callback_tests {
    use super::*;
    use super::super::{Player, PlayerOptions};
    use crate::backend::{AudioSink, Backend, Clock, SinkError, SubtitleSink, VideoSink};
    use crate::Headless;
    use std::sync::mpsc;

    struct FullPausedOutput {
        enabled: AtomicBool,
        attempts: mpsc::Sender<()>,
    }

    #[derive(Default)]
    struct Suspension {
        active: AtomicBool,
        unavailable_writes: std::sync::atomic::AtomicUsize,
        opens_while_suspended: std::sync::atomic::AtomicUsize,
    }

    struct GatedAudio {
        sink: Box<dyn AudioSink>,
        gate: Option<mpsc::Receiver<()>>,
        entered: mpsc::Sender<()>,
        paused_full: Option<Arc<FullPausedOutput>>,
        playing: bool,
        suspension: Arc<Suspension>,
    }

    impl AudioSink for GatedAudio {
        fn open(&mut self, rate: u32, layout: oxideav_core::ChannelLayout) -> Result<(), SinkError> {
            if self.suspension.active.load(Ordering::SeqCst) {
                self.suspension.opens_while_suspended.fetch_add(1, Ordering::SeqCst);
            }
            self.sink.open(rate, layout)
        }
        fn open_pcm(
            &mut self,
            rate: u32,
            layout: oxideav_core::ChannelLayout,
            format: crate::backend::PcmFormat,
            mode: crate::backend::AudioOutputMode,
        ) -> Result<(), SinkError> {
            if self.suspension.active.load(Ordering::SeqCst) {
                self.suspension.opens_while_suspended.fetch_add(1, Ordering::SeqCst);
            }
            self.sink.open_pcm(rate, layout, format, mode)
        }
        fn write(&mut self, pcm: &[f32], pts: Duration) -> Result<usize, SinkError> {
            if let Some(gate) = self.gate.take() {
                self.entered.send(()).unwrap();
                gate.recv_timeout(Duration::from_secs(5)).expect("demux did not finish");
            }
            if self.suspension.active.load(Ordering::SeqCst) {
                self.suspension.unavailable_writes.fetch_add(1, Ordering::SeqCst);
                return Err(SinkError::Unavailable);
            }
            if !self.playing {
                if let Some(probe) = &self.paused_full {
                    if probe.enabled.load(Ordering::SeqCst) {
                        let _ = probe.attempts.send(());
                        return Ok(0);
                    }
                }
            }
            self.sink.write(pcm, pts)
        }
        fn write_pcm(
            &mut self,
            pcm: crate::backend::PcmSlice<'_>,
            pts: Duration,
        ) -> Result<usize, SinkError> {
            if let Some(gate) = self.gate.take() {
                self.entered.send(()).unwrap();
                gate.recv_timeout(Duration::from_secs(5)).expect("demux did not finish");
            }
            if self.suspension.active.load(Ordering::SeqCst) {
                self.suspension.unavailable_writes.fetch_add(1, Ordering::SeqCst);
                return Err(SinkError::Unavailable);
            }
            if !self.playing {
                if let Some(probe) = &self.paused_full {
                    if probe.enabled.load(Ordering::SeqCst) {
                        let _ = probe.attempts.send(());
                        return Ok(0);
                    }
                }
            }
            self.sink.write_pcm(pcm, pts)
        }
        fn play(&mut self) { self.playing = true; self.sink.play(); }
        fn pause(&mut self) { self.playing = false; self.sink.pause(); }
        fn flush(&mut self) { self.sink.flush(); }
        fn clock(&self) -> Arc<dyn Clock> { self.sink.clock() }
    }

    struct GatedBackend {
        inner: Arc<Headless>,
        gate: parking_lot::Mutex<Option<mpsc::Receiver<()>>>,
        entered: mpsc::Sender<()>,
        paused_full: Option<Arc<FullPausedOutput>>,
        suspension: Arc<Suspension>,
    }

    impl Backend for GatedBackend {
        fn audio(&self) -> Box<dyn AudioSink> {
            Box::new(GatedAudio {
                sink: self.inner.audio(),
                gate: self.gate.lock().take(),
                entered: self.entered.clone(),
                paused_full: self.paused_full.clone(),
                playing: false,
                suspension: self.suspension.clone(),
            })
        }
        fn video(&self, clock: Arc<dyn Clock>) -> Box<dyn VideoSink> {
            self.inner.video(clock)
        }
        fn subtitles(&self) -> Box<dyn SubtitleSink> { self.inner.subtitles() }
        fn suspend(&self) { self.suspension.active.store(true, Ordering::SeqCst); }
        fn resume(&self) { self.suspension.active.store(false, Ordering::SeqCst); }
    }

    #[test]
    fn application_callback_runs_after_audio_realtime_scope() {
        let path = std::env::temp_dir().join(format!("player-callback-policy-{}.mkv", std::process::id()));
        let output = std::process::Command::new(refcheck::system_ffmpeg())
            .args(["-nostdin", "-v", "error", "-y", "-f", "lavfi", "-i",
                "sine=sample_rate=48000:duration=0.25", "-c:a", "pcm_s16le"])
            .arg(&path).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let (release, gate) = mpsc::channel();
        let (entered, first_write) = mpsc::channel();
        let backend = Arc::new(GatedBackend {
            inner: Headless::new(), gate: parking_lot::Mutex::new(Some(gate)), entered,
            paused_full: None, suspension: Arc::default(),
        });
        let (policy, observed) = mpsc::channel();
        let player = Player::open(path.to_str().unwrap(), backend, Arc::new(codecs::context()),
            PlayerOptions::default(), move |_| {
                if std::thread::current().name() != Some("peartube-audio") { return; }
                let _ = policy.send(crate::clock::timing::current_thread_constraint_is_default());
            });
        first_write.recv_timeout(Duration::from_secs(5)).expect("no actual decoded audio");
        // Let the real demuxer reach EOF while the first device write waits.
        // Releasing that write must prime audio and release the startup hold
        // on the audio worker, rather than racing a demux-thread callback.
        let deadline = Instant::now() + Duration::from_secs(4);
        {
            let mut transport = player.shared.transport.lock();
            while !transport.demux_eof && Instant::now() < deadline {
                player.shared.transport_cv.wait_for(&mut transport, Duration::from_millis(10));
            }
            assert!(transport.demux_eof, "real demuxer did not reach EOF");
            assert!(transport.buffering, "audio was not held for the first write");
        }
        release.send(()).unwrap();
        let policy = observed.recv_timeout(Duration::from_secs(5))
            .expect("audio priming did not invoke the application callback");
        drop(player);
        std::fs::remove_file(path).unwrap();
        assert_eq!(policy, Ok(true), "application callback inherited realtime policy");
    }

    #[test]
    fn paused_full_output_does_not_retry_until_resumed() {
        let path = std::env::temp_dir().join(format!("player-paused-output-{}.mkv", std::process::id()));
        let output = std::process::Command::new(refcheck::system_ffmpeg())
            .args(["-nostdin", "-v", "error", "-y", "-f", "lavfi", "-i",
                "sine=sample_rate=48000:duration=1", "-c:a", "pcm_s16le"])
            .arg(&path).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let reference = std::process::Command::new(refcheck::pinned_ffmpeg())
            .args(["-nostdin", "-v", "error", "-i"]).arg(&path)
            .args(["-f", "f32le", "-"]).output().unwrap();
        assert!(reference.status.success(), "{}", String::from_utf8_lossy(&reference.stderr));
        let (release, gate) = mpsc::channel();
        let (entered, first_write) = mpsc::channel();
        let (attempts, retries) = mpsc::channel();
        let probe = Arc::new(FullPausedOutput { enabled: AtomicBool::new(false), attempts });
        let inner = Headless::new();
        inner.set_active_streams(None, Some((0, "pcm_s16le".into())), None, true);
        let backend = Arc::new(GatedBackend {
            inner: inner.clone(), gate: parking_lot::Mutex::new(Some(gate)), entered,
            paused_full: Some(probe.clone()), suspension: Arc::default(),
        });
        let owner = Arc::new(parking_lot::Mutex::new(None::<std::sync::Weak<Player>>));
        let callback_owner = owner.clone();
        let callback_probe = probe.clone();
        let player = Arc::new(Player::open(path.to_str().unwrap(), backend,
            Arc::new(codecs::context()), PlayerOptions::default(), move |_| {
                if std::thread::current().name() == Some("peartube-audio")
                    && !callback_probe.enabled.swap(true, Ordering::SeqCst)
                {
                    // Pause from the real audio-priming callback, before a
                    // second write can fill the simulated device.
                    let player = callback_owner.lock().as_ref().unwrap().upgrade().unwrap();
                    player.pause();
                }
            }));
        *owner.lock() = Some(Arc::downgrade(&player));
        first_write.recv_timeout(Duration::from_secs(5)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(4);
        {
            let mut transport = player.shared.transport.lock();
            while !transport.demux_eof && Instant::now() < deadline {
                player.shared.transport_cv.wait_for(&mut transport, Duration::from_millis(10));
            }
            assert!(transport.demux_eof);
        }
        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !probe.enabled.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(probe.enabled.load(Ordering::SeqCst), "audio priming callback did not pause player");
        // While user-paused, preroll must not write into the paused sink at all,
        // even after a spurious wake.
        player.shared.wake_clock_waiters();
        assert!(matches!(retries.recv_timeout(Duration::from_millis(250)),
            Err(mpsc::RecvTimeoutError::Timeout)), "paused output was written while paused");
        player.play();
        let deadline = Instant::now() + Duration::from_secs(5);
        {
            let mut state = player.shared.state.lock();
            while !state.ended && state.error.is_none() && Instant::now() < deadline {
                player.shared.condvar.wait_for(&mut state, Duration::from_millis(20));
            }
            assert!(state.ended && state.error.is_none(), "{state:?}");
        }
        drop(player);
        let captured = inner.capture();
        assert_eq!(captured.audio.len(), 1);
        let actual: Vec<u8> = captured.audio[0].pcm.iter().flat_map(|sample| sample.to_le_bytes()).collect();
        assert_eq!(actual, reference.stdout, "pause lost or duplicated pending PCM");
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn suspended_output_is_not_reopened_and_keeps_pcm() {
        let path = std::env::temp_dir().join(format!("player-suspended-output-{}.mkv", std::process::id()));
        let output = std::process::Command::new(refcheck::system_ffmpeg())
            .args(["-nostdin", "-v", "error", "-y", "-f", "lavfi", "-i",
                "sine=sample_rate=48000:duration=1", "-c:a", "pcm_s16le"])
            .arg(&path).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let reference = std::process::Command::new(refcheck::pinned_ffmpeg())
            .args(["-nostdin", "-v", "error", "-i"]).arg(&path)
            .args(["-f", "f32le", "-"]).output().unwrap();
        assert!(reference.status.success(), "{}", String::from_utf8_lossy(&reference.stderr));
        let (release, gate) = mpsc::channel();
        let (entered, first_write) = mpsc::channel();
        let suspension = Arc::new(Suspension::default());
        let inner = Headless::new();
        inner.set_active_streams(None, Some((0, "pcm_s16le".into())), None, true);
        let backend = Arc::new(GatedBackend {
            inner: inner.clone(), gate: parking_lot::Mutex::new(Some(gate)), entered,
            paused_full: None, suspension: suspension.clone(),
        });
        let player = Player::open(path.to_str().unwrap(), backend, Arc::new(codecs::context()),
            PlayerOptions::default(), |_| {});
        // Suspend while the first actual device write is in flight: its
        // samples meet an unavailable output.
        first_write.recv_timeout(Duration::from_secs(5)).unwrap();
        player.suspend();
        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while suspension.unavailable_writes.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(suspension.unavailable_writes.load(Ordering::SeqCst) > 0, "write never met suspension");
        // Stay suspended long enough for a background reopen to happen.
        std::thread::sleep(Duration::from_millis(250));
        assert_eq!(suspension.unavailable_writes.load(Ordering::SeqCst), 1,
            "suspended output was polled");
        assert_eq!(suspension.opens_while_suspended.load(Ordering::SeqCst), 0,
            "suspended output was reopened in the background");
        player.resume();
        let deadline = Instant::now() + Duration::from_secs(5);
        {
            let mut state = player.shared.state.lock();
            while !state.ended && state.error.is_none() && Instant::now() < deadline {
                player.shared.condvar.wait_for(&mut state, Duration::from_millis(20));
            }
            assert!(state.ended && state.error.is_none(), "{state:?}");
        }
        drop(player);
        let captured = inner.capture();
        assert_eq!(captured.audio.len(), 1);
        let actual: Vec<u8> = captured.audio[0].pcm.iter().flat_map(|sample| sample.to_le_bytes()).collect();
        assert_eq!(actual, reference.stdout, "suspension lost or duplicated pending PCM");
        std::fs::remove_file(path).unwrap();
    }
}

/// Target-agnostic player suspension tests (compile and run on Android, Linux,
/// and macOS without spawning an external ffmpeg binary).
#[cfg(test)]
mod suspend_scope_tests {
    use super::*;
    use super::super::{Player, PlayerOptions};
    use crate::backend::{AudioSink, Backend, Clock, SinkError, SubtitleSink, VideoSink};
    use crate::source::ByteSource;
    use crate::Headless;
    use parking_lot::Mutex;
    use std::sync::atomic::AtomicUsize;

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
        out.extend_from_slice(&1u16.to_le_bytes()); // PCM
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&byte_rate.to_le_bytes());
        out.extend_from_slice(&block_align.to_le_bytes());
        out.extend_from_slice(&bits_per_sample.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_bytes.to_le_bytes());
        for i in 0..num_frames {
            let phase = (i as f32) * 440.0 * std::f32::consts::TAU / (sample_rate as f32);
            let sample = (phase.sin() * 8000.0) as i16;
            for _ in 0..channels {
                out.extend_from_slice(&sample.to_le_bytes());
            }
        }
        out
    }

    struct VecByteSource {
        bytes: Vec<u8>,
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
            Some("wav")
        }
    }

    struct ScopedSharedBackend {
        inner: Arc<Headless>,
        shared_suspended: Arc<AtomicBool>,
        last_scope_suspended: Mutex<Option<Arc<AtomicBool>>>,
        audio_play_calls: Arc<AtomicUsize>,
        audio_write_calls: Arc<AtomicUsize>,
    }

    impl ScopedSharedBackend {
        fn new(inner: Arc<Headless>) -> Arc<Self> {
            Arc::new(Self {
                inner,
                shared_suspended: Arc::new(AtomicBool::new(false)),
                last_scope_suspended: Mutex::new(None),
                audio_play_calls: Arc::new(AtomicUsize::new(0)),
                audio_write_calls: Arc::new(AtomicUsize::new(0)),
            })
        }
    }

    struct ScopedView {
        inner: Arc<Headless>,
        scope_suspended: Arc<AtomicBool>,
        audio_play_calls: Arc<AtomicUsize>,
        audio_write_calls: Arc<AtomicUsize>,
    }

    struct ScopedAudio {
        sink: Box<dyn AudioSink>,
        scope_suspended: Arc<AtomicBool>,
        audio_play_calls: Arc<AtomicUsize>,
        audio_write_calls: Arc<AtomicUsize>,
    }

    impl AudioSink for ScopedAudio {
        fn open(&mut self, rate: u32, layout: oxideav_core::ChannelLayout) -> Result<(), SinkError> {
            self.sink.open(rate, layout)
        }
        fn open_pcm(
            &mut self,
            rate: u32,
            layout: oxideav_core::ChannelLayout,
            format: crate::backend::PcmFormat,
            mode: crate::backend::AudioOutputMode,
        ) -> Result<(), SinkError> {
            self.sink.open_pcm(rate, layout, format, mode)
        }
        fn write(&mut self, pcm: &[f32], pts: Duration) -> Result<usize, SinkError> {
            if self.scope_suspended.load(Ordering::SeqCst) {
                return Err(SinkError::Unavailable);
            }
            self.audio_write_calls.fetch_add(1, Ordering::SeqCst);
            self.sink.write(pcm, pts)
        }
        fn write_pcm(
            &mut self,
            pcm: crate::backend::PcmSlice<'_>,
            pts: Duration,
        ) -> Result<usize, SinkError> {
            if self.scope_suspended.load(Ordering::SeqCst) {
                return Err(SinkError::Unavailable);
            }
            self.audio_write_calls.fetch_add(1, Ordering::SeqCst);
            self.sink.write_pcm(pcm, pts)
        }
        fn play(&mut self) {
            self.audio_play_calls.fetch_add(1, Ordering::SeqCst);
            self.sink.play();
        }
        fn pause(&mut self) { self.sink.pause(); }
        fn flush(&mut self) { self.sink.flush(); }
        fn clock(&self) -> Arc<dyn Clock> { self.sink.clock() }
    }

    impl Backend for ScopedView {
        fn audio(&self) -> Box<dyn AudioSink> {
            Box::new(ScopedAudio {
                sink: self.inner.audio(),
                scope_suspended: self.scope_suspended.clone(),
                audio_play_calls: self.audio_play_calls.clone(),
                audio_write_calls: self.audio_write_calls.clone(),
            })
        }
        fn video(&self, clock: Arc<dyn Clock>) -> Box<dyn VideoSink> {
            self.inner.video(clock)
        }
        fn subtitles(&self) -> Box<dyn SubtitleSink> {
            self.inner.subtitles()
        }
        fn suspend(&self) {
            self.scope_suspended.store(true, Ordering::SeqCst);
        }
        fn resume(&self) {
            self.scope_suspended.store(false, Ordering::SeqCst);
        }
    }

    impl Backend for ScopedSharedBackend {
        fn player_scope(&self) -> Option<Arc<dyn Backend>> {
            let flag = Arc::new(AtomicBool::new(false));
            *self.last_scope_suspended.lock() = Some(flag.clone());
            Some(Arc::new(ScopedView {
                inner: self.inner.clone(),
                scope_suspended: flag,
                audio_play_calls: self.audio_play_calls.clone(),
                audio_write_calls: self.audio_write_calls.clone(),
            }))
        }
        fn audio(&self) -> Box<dyn AudioSink> {
            Box::new(ScopedAudio {
                sink: self.inner.audio(),
                scope_suspended: self.shared_suspended.clone(),
                audio_play_calls: self.audio_play_calls.clone(),
                audio_write_calls: self.audio_write_calls.clone(),
            })
        }
        fn video(&self, clock: Arc<dyn Clock>) -> Box<dyn VideoSink> {
            self.inner.video(clock)
        }
        fn subtitles(&self) -> Box<dyn SubtitleSink> {
            self.inner.subtitles()
        }
        fn suspend(&self) {
            self.shared_suspended.store(true, Ordering::SeqCst);
        }
        fn resume(&self) {
            self.shared_suspended.store(false, Ordering::SeqCst);
        }
    }

    #[test]
    fn player_open_scopes_suspension_per_player_so_dropped_suspended_player_does_not_wedge_next() {
        let wav = make_pcm_wav(48_000, 2, 12_000); // 0.25 s stereo PCM
        let inner = Headless::new();
        let backend = ScopedSharedBackend::new(inner);

        // Repro: pause -> Home/sleep (suspend) -> Back (drop without resume) -> new stream.
        let src1: Arc<dyn ByteSource> = Arc::new(VecByteSource { bytes: wav.clone() });
        let player1 = Player::open_source(
            src1,
            backend.clone(),
            Arc::new(codecs::context()),
            PlayerOptions::default(),
            |_| {},
        );
        player1.pause();
        player1.suspend();
        drop(player1);

        assert!(
            !backend.shared_suspended.load(Ordering::SeqCst),
            "player 1 suspend must stay scoped to player 1 and never poison shared backend"
        );

        let src2: Arc<dyn ByteSource> = Arc::new(VecByteSource { bytes: wav });
        let player2 = Player::open_source(
            src2,
            backend,
            Arc::new(codecs::context()),
            PlayerOptions::default(),
            |_| {},
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        {
            let mut state = player2.shared.state.lock();
            while !state.ended && state.error.is_none() && Instant::now() < deadline {
                player2.shared.condvar.wait_for(&mut state, Duration::from_millis(20));
            }
            assert!(
                state.ended && state.error.is_none(),
                "player 2 wedged after player 1 dropped while suspended: {state:?}"
            );
        }
        drop(player2);
    }

    #[test]
    fn player_resume_paused_unsuspends_backend_without_unpausing_audio() {
        let wav = make_pcm_wav(48_000, 2, 24_000); // 0.5 s stereo PCM
        let inner = Headless::new();
        let backend = ScopedSharedBackend::new(inner);
        let src: Arc<dyn ByteSource> = Arc::new(VecByteSource { bytes: wav });
        let player = Player::open_source(
            src,
            backend.clone(),
            Arc::new(codecs::context()),
            PlayerOptions::default(),
            |_| {},
        );

        // Pause -> suspend (Home/sleep) -> resume_paused (wake while userPaused).
        player.pause();
        player.suspend();
        let scope_flag = backend
            .last_scope_suspended
            .lock()
            .clone()
            .expect("Player::open_source must acquire a player_scope");
        assert!(scope_flag.load(Ordering::SeqCst), "scope must be suspended");
        assert!(!player.state().playing, "player must be paused after suspend");

        // Let any startup pipeline step observe pause + suspend before snapshotting play count.
        std::thread::sleep(Duration::from_millis(30));
        let plays_before = backend.audio_play_calls.load(Ordering::SeqCst);
        player.resume_paused();

        assert!(
            !scope_flag.load(Ordering::SeqCst),
            "resume_paused must clear backend suspension"
        );
        assert!(
            !player.state().playing,
            "resume_paused must keep transport playback paused"
        );
        assert!(
            player.shared.video_wake.load(Ordering::SeqCst),
            "resume_paused must wake video pipeline to rebind foreground surface"
        );

        // Stay paused briefly and verify audio does not start playing.
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(
            backend.audio_play_calls.load(Ordering::SeqCst),
            plays_before,
            "resume_paused must not start audio playback while paused"
        );
        assert!(
            !player.state().ended,
            "stream must remain paused after resume_paused until play() is called"
        );

        // Now user presses Play: playback starts and finishes cleanly.
        player.play();
        assert!(player.state().playing, "play() after resume_paused must unpause");
        let deadline = Instant::now() + Duration::from_secs(5);
        {
            let mut state = player.shared.state.lock();
            while !state.ended && state.error.is_none() && Instant::now() < deadline {
                player.shared.condvar.wait_for(&mut state, Duration::from_millis(20));
            }
            assert!(
                state.ended && state.error.is_none(),
                "playback failed to complete after play() following resume_paused: {state:?}"
            );
        }
        assert!(
            backend.audio_play_calls.load(Ordering::SeqCst) > plays_before,
            "audio sink must actually play once play() is called after resume_paused"
        );
        drop(player);
    }
}
