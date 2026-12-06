use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex, MutexGuard};

pub const RING_CAPACITY: usize = 64 * 1024 * 1024; // 64 MiB
const CHUNK_SIZE: usize = 512 * 1024; // 512 KiB per read (matches Hyperblobs block quantum)
/// Refill hysteresis once the forward read-ahead window (`capacity - keep`) is
/// full: resume reading as soon as the consumer advances by 1 MiB instead of
/// idling until `keep + CHUNK_SIZE` (8.5 MiB, ~34 s at 2 Mbps) is consumed.
const REFILL_HYSTERESIS: usize = 1024 * 1024; // 1 MiB (2 chunks)
/// Maximum forward distance past `head_pos` that `ReadAheadSource::seek` will
/// wait to drain on the active read-ahead stream instead of wiping the ring and
/// tearing down/re-handshaking the underlying HTTP/HTTPS connection.
const FORWARD_DRAIN_MAX: u64 = 2 * 1024 * 1024; // 2 MiB
/// Maximum idle time without forward `head_pos` progress during a forward-drain
/// seek before falling back to an explicit underlying `seek()`.
const FORWARD_DRAIN_IDLE_TIMEOUT: Duration = Duration::from_millis(250);
/// Hard cap on total time spent draining forward before falling back to an
/// explicit underlying `seek()`.
const FORWARD_DRAIN_TOTAL_TIMEOUT: Duration = Duration::from_millis(750);
/// Grace period a seek waits for an in-flight worker read to finish before
/// detaching the stalled worker and reopening a fresh HTTP reader.
const SEEK_PREEMPT_GRACE: Duration = Duration::from_millis(100);
/// TCP/TLS connect timeout for HTTP sources so dead hosts fail fast instead of
/// blocking `open_source` or reconnects indefinitely.
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Per-read idle timeout for open-ended HTTP range reads (restarts on every
/// received chunk) so half-open/stalled CDN sockets reconnect transparently
/// instead of wedging the read-ahead worker indefinitely.
const HTTP_PER_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// Per-read idle timeout for unbounded live HTTP streams (long enough to span
/// 5 s YouTube/Rumble HLS segment boundaries plus transient network jitter).
const LIVE_HTTP_PER_READ_TIMEOUT: Duration = Duration::from_secs(20);
/// Timeout for sending HTTP request headers and receiving response headers.
const HTTP_HEADER_TIMEOUT: Duration = Duration::from_secs(10);

pub trait ReadSeekSend: Read + Seek + Send + 'static {}
impl<T: Read + Seek + Send + 'static> ReadSeekSend for T {}

/// A random-access (or unbounded live) byte stream supplied directly by the
/// embedding host (for example over `bare-rpc` IPC or an in-process P2P store),
/// bypassing loopback HTTP.
pub trait ByteSource: Send + Sync + 'static {
    /// Total byte length when known, or `None` for unbounded/live streams.
    fn size(&self) -> Option<u64>;

    /// Reads up to `buf.len()` bytes starting at `offset`. Returns `Ok(0)` at
    /// EOF. Blocking calls must return promptly once [`ByteSource::cancel`] is
    /// called from another thread.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize>;

    /// Unblocks any in-flight [`ByteSource::read_at`] call immediately.
    /// Invoked from [`SourceMonitor::stop`] and [`ReadAheadSource::drop`].
    fn cancel(&self) {}

    /// Optional file extension hint (without leading dot, e.g. `"flac"`, `"mkv"`)
    /// used when magic-byte container probing falls back to extension matching.
    fn extension_hint(&self) -> Option<&str> {
        None
    }
}

struct ByteSourceReader {
    source: Arc<dyn ByteSource>,
    pos: u64,
}

impl Read for ByteSourceReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if let Some(size) = self.source.size() {
            if self.pos >= size {
                return Ok(0);
            }
        }
        let n = self.source.read_at(self.pos, buf)?;
        self.pos = self.pos.saturating_add(n as u64);
        Ok(n)
    }
}

impl Seek for ByteSourceReader {
    fn seek(&mut self, from: SeekFrom) -> std::io::Result<u64> {
        let next: i128 = match from {
            SeekFrom::Start(offset) => i128::from(offset),
            SeekFrom::Current(delta) => i128::from(self.pos) + i128::from(delta),
            SeekFrom::End(delta) => {
                let Some(total) = self.source.size() else {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Unsupported,
                        "cannot seek from end of unbounded ByteSource",
                    ));
                };
                i128::from(total) + i128::from(delta)
            }
        };
        if next < 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "seek before start of ByteSource",
            ));
        }
        self.pos = next as u64;
        Ok(self.pos)
    }
}

struct RingState {
    buffer: Vec<u8>,
    capacity: usize,
    tail_pos: u64,
    head_pos: u64,
    cur_pos: u64,
    ring_start: usize,
    eof: bool,
    fatal_error: Option<String>,
    seek_req: Option<(u64, SeekFrom)>,
    seek_req_id: u64,
    seek_res: Option<std::io::Result<u64>>,
    /// Consumer is waiting for the active stream to read forward to this offset
    /// without resetting the ring or re-seeking the underlying reader.
    forward_target: Option<u64>,
    /// Incremented whenever the worker encounters a read error so a waiting
    /// forward-drain seek immediately falls back to an explicit seek.
    read_error_gen: u64,
    /// Latest seek generation published by the player (`SourceMonitor::notify_seek`).
    seek_gen: u64,
    /// Seek generation currently being executed by the demuxer
    /// (`SourceMonitor::begin_seek`). `None` during initial container probing so
    /// an early startup seek never aborts header reads.
    active_seek_gen: Option<u64>,
    /// Generation of the active read-ahead worker thread; bumped when a stalled
    /// worker is detached and replaced on seek.
    worker_gen: u64,
    suspended: bool,
    stop: bool,
    /// `false` for unbounded/live HTTP streams: in-ring rewinds still succeed
    /// in RAM, while out-of-ring seeks and `SeekFrom::End` fail immediately
    /// with `Unsupported` without waiting behind a blocked live `read()`.
    seekable: bool,
    /// The worker is inside a read or seek of the underlying source, with
    /// the ring unlocked. Over a stalled network that call blocks for as long
    /// as the peer withholds bytes.
    io: bool,
    /// The consumer is blocked in `read` or `seek` waiting for bytes that
    /// have not arrived: the ring is empty and the source is not at its end.
    starved: bool,
}

type StarveHook = Arc<dyn Fn(bool) + Send + Sync>;
type StopHook = Arc<dyn Fn() + Send + Sync>;
type ReopenFactory = Arc<dyn Fn() -> std::io::Result<Box<dyn ReadSeekSend>> + Send + Sync>;

struct SharedRing {
    state: Mutex<RingState>,
    consumer_cv: Condvar,
    worker_cv: Condvar,
    on_starved: Mutex<Option<StarveHook>>,
    on_stop: Mutex<Option<StopHook>>,
}

impl SharedRing {
    /// Records whether the consumer waits for bytes and reports a change to
    /// the hook, which runs with the ring unlocked.
    fn set_starved(&self, state: &mut MutexGuard<'_, RingState>, starved: bool) {
        if state.starved == starved {
            return;
        }
        state.starved = starved;
        let hook = self.on_starved.lock().clone();
        if let Some(hook) = hook {
            MutexGuard::unlocked(state, || hook(starved));
        }
    }

    /// Ends the read-ahead for good: the worker exits at its next look at
    /// the ring, and reads and seeks fail instead of waiting for bytes.
    fn stop(&self) -> MutexGuard<'_, RingState> {
        let mut state = self.state.lock();
        state.stop = true;
        self.worker_cv.notify_all();
        self.consumer_cv.notify_all();
        let hook = self.on_stop.lock().take();
        if let Some(hook) = hook {
            MutexGuard::unlocked(&mut state, || hook());
        }
        state
    }
}

/// What reads and seeks return once the ring is stopped. Not `Interrupted`:
/// `read_exact` and the demuxers' read loops retry that kind, and would spin.
fn stopped_error() -> std::io::Error {
    std::io::Error::other("source stopped")
}

/// What a starved read or in-progress seek returns when superseded by a newer
/// seek generation. Not `Interrupted`, so `read_exact` unwinds immediately.
fn seek_superseded_error() -> std::io::Error {
    std::io::Error::other("seek superseded")
}

fn is_seek_superseded(state: &RingState, start_gen: u64) -> bool {
    state.seek_gen != start_gen
        || state
            .active_seek_gen
            .is_some_and(|active| state.seek_gen > active)
}

/// The engine's handle on a source it handed to a demuxer: starvation
/// reports, suspend/resume of the read-ahead, seek generation notification,
/// and stopping it.
#[derive(Clone)]
pub struct SourceMonitor {
    shared: Arc<SharedRing>,
}

impl SourceMonitor {
    /// Calls `hook(true)` when a read or seek starts waiting for bytes that
    /// have not arrived (the ring is empty and the source is not at its
    /// end), and `hook(false)` when it returns. Install it before reading.
    pub fn on_starved(&self, hook: impl Fn(bool) + Send + Sync + 'static) {
        *self.shared.on_starved.lock() = Some(Arc::new(hook));
    }

    /// Publishes a newer seek generation so any stale forward-drain, pending
    /// seek wait, or starved read wakes and unwinds immediately without
    /// permanently stopping the source.
    pub fn notify_seek(&self, generation: u64) {
        let mut state = self.shared.state.lock();
        if generation > state.seek_gen {
            state.seek_gen = generation;
            state.forward_target = None;
            self.shared.consumer_cv.notify_all();
            self.shared.worker_cv.notify_all();
        }
    }

    /// Marks `generation` as the active demuxer generation so only seeks with
    /// `seek_gen > generation` preempt subsequent reads and seeks.
    pub fn begin_seek(&self, generation: u64) {
        let mut state = self.shared.state.lock();
        state.active_seek_gen = Some(generation);
    }

    pub fn suspend(&self) {
        let mut state = self.shared.state.lock();
        state.suspended = true;
        self.shared.worker_cv.notify_all();
        self.shared.consumer_cv.notify_all();
    }

    pub fn resume(&self) {
        let mut state = self.shared.state.lock();
        state.suspended = false;
        self.shared.worker_cv.notify_all();
    }

    /// Stops the source (the player is going away): a demuxer blocked in a
    /// read or seek gets an error instead of waiting for bytes that may never
    /// come, and every later read or seek fails.
    pub fn stop(&self) {
        drop(self.shared.stop());
    }
}

pub struct ReadAheadSource {
    shared: Arc<SharedRing>,
    worker_thread: Option<JoinHandle<()>>,
    /// True when the underlying source has a prompt cancel hook (such as
    /// [`ByteSource::cancel`]), so [`Drop`] joins the worker cleanly even if it
    /// was in I/O.
    join_on_stop: bool,
    /// Optional factory to open a fresh underlying reader if the current worker
    /// is stalled in an old-offset read when a seek arrives.
    reopen: Option<ReopenFactory>,
}

impl ReadAheadSource {
    pub fn new(reader: Box<dyn ReadSeekSend>) -> Self {
        Self::new_inner(reader, true, None, false, None)
    }

    fn with_reopen(reader: Box<dyn ReadSeekSend>, reopen: ReopenFactory) -> Self {
        Self::new_inner(reader, true, None, false, Some(reopen))
    }

    /// Wraps a host-provided [`ByteSource`] with read-ahead buffering and wires
    /// [`ByteSource::cancel`] into [`SourceMonitor::stop`] and [`Drop`].
    pub fn from_byte_source(source: Arc<dyn ByteSource>) -> Self {
        let seekable = source.size().is_some();
        let cancel_target = Arc::clone(&source);
        let on_stop: StopHook = Arc::new(move || cancel_target.cancel());
        let reader: Box<dyn ReadSeekSend> = Box::new(ByteSourceReader { source, pos: 0 });
        Self::new_inner(reader, seekable, Some(on_stop), true, None)
    }

    fn new_live(reader: Box<dyn ReadSeekSend>, on_stop: StopHook) -> Self {
        Self::new_inner(reader, false, Some(on_stop), false, None)
    }

    fn spawn_worker(
        reader: Box<dyn ReadSeekSend>,
        shared: Arc<SharedRing>,
        worker_gen: u64,
    ) -> JoinHandle<()> {
        std::thread::Builder::new()
            .name("peartube-source-readahead".into())
            .spawn(move || {
                #[cfg(target_os = "macos")]
                crate::clock::pin_ecore();
                worker_loop(reader, shared, worker_gen);
            })
            .expect("failed to spawn source read-ahead thread")
    }

    fn new_inner(
        reader: Box<dyn ReadSeekSend>,
        seekable: bool,
        on_stop: Option<StopHook>,
        join_on_stop: bool,
        reopen: Option<ReopenFactory>,
    ) -> Self {
        let shared = Arc::new(SharedRing {
            state: Mutex::new(RingState {
                buffer: vec![0u8; RING_CAPACITY],
                capacity: RING_CAPACITY,
                tail_pos: 0,
                head_pos: 0,
                cur_pos: 0,
                ring_start: 0,
                eof: false,
                fatal_error: None,
                seek_req: None,
                seek_req_id: 0,
                seek_res: None,
                forward_target: None,
                read_error_gen: 0,
                seek_gen: 0,
                active_seek_gen: None,
                worker_gen: 0,
                suspended: false,
                stop: false,
                seekable,
                io: false,
                starved: false,
            }),
            consumer_cv: Condvar::new(),
            worker_cv: Condvar::new(),
            on_starved: Mutex::new(None),
            on_stop: Mutex::new(on_stop),
        });

        let worker_thread = Self::spawn_worker(reader, Arc::clone(&shared), 0);

        Self {
            shared,
            worker_thread: Some(worker_thread),
            join_on_stop,
            reopen,
        }
    }

    /// A handle that stays with the engine after the source itself moves
    /// into a demuxer.
    pub fn monitor(&self) -> SourceMonitor {
        SourceMonitor {
            shared: Arc::clone(&self.shared),
        }
    }
}

impl Drop for ReadAheadSource {
    fn drop(&mut self) {
        let join_worker = {
            let mut state = self.shared.stop();
            let should_join = !state.io || self.join_on_stop;
            if !should_join {
                // The worker sits in a read or seek of the underlying source,
                // which over a stalled network returns only when the peer
                // sends or gives up: leave it (it exits as soon as the call
                // returns, without touching the ring) and free the ring now.
                state.buffer = Vec::new();
            }
            should_join
        };
        if let Some(thread) = self.worker_thread.take() {
            if join_worker {
                let _ = thread.join();
            }
        }
    }
}

impl Read for ReadAheadSource {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }

        let mut state = self.shared.state.lock();
        let result = loop {
            // Stopped: a dropped player must not leave a demuxer blocked here.
            if state.stop {
                break Err(stopped_error());
            }

            if state.cur_pos < state.head_pos {
                let available = (state.head_pos - state.cur_pos) as usize;
                let to_read = buf.len().min(available);
                let offset = ((state.ring_start as u64 + (state.cur_pos - state.tail_pos))
                    % state.capacity as u64) as usize;

                let first_chunk = to_read.min(state.capacity - offset);
                buf[..first_chunk].copy_from_slice(&state.buffer[offset..offset + first_chunk]);
                if to_read > first_chunk {
                    let second_chunk = to_read - first_chunk;
                    buf[first_chunk..to_read].copy_from_slice(&state.buffer[..second_chunk]);
                }
                state.cur_pos += to_read as u64;
                // Wake the read-ahead worker once the forward window drops by
                // `REFILL_HYSTERESIS` (1 MiB) so we neither ping-pong the ring
                // mutex on tiny header reads nor sit idle for 8.5 MiB (~34 s)
                // waiting for `keep` behind `cur_pos` to fill first.
                let keep = (state.capacity / 8) as u64;
                let max_ahead = (state.capacity as u64).saturating_sub(keep);
                let refill = (REFILL_HYSTERESIS as u64).min(max_ahead);
                let ahead = state.head_pos.saturating_sub(state.cur_pos);
                if max_ahead.saturating_sub(ahead) >= refill {
                    self.shared.worker_cv.notify_one();
                }
                break Ok(to_read);
            }

            if state
                .active_seek_gen
                .is_some_and(|active| state.seek_gen > active)
            {
                break Err(seek_superseded_error());
            }

            if let Some(err) = &state.fatal_error {
                break Err(std::io::Error::new(std::io::ErrorKind::Other, err.clone()));
            }

            if state.eof {
                break Ok(0);
            }

            // Nothing buffered and more to come: the reader is starved. The
            // hook runs unlocked, so look again before waiting.
            if !state.starved {
                self.shared.set_starved(&mut state, true);
                continue;
            }
            self.shared.consumer_cv.wait_for(&mut state, Duration::from_millis(100));
        };
        self.shared.set_starved(&mut state, false);
        result
    }
}

impl Seek for ReadAheadSource {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        let mut state = self.shared.state.lock();
        if state.stop {
            return Err(stopped_error());
        }
        let start_gen = state.seek_gen;
        if is_seek_superseded(&state, start_gen) {
            return Err(seek_superseded_error());
        }

        let target = match pos {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::Current(d) => Some(state.cur_pos.checked_add_signed(d).ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "relative seek out of range")
            })?),
            SeekFrom::End(_) => None,
        };

        if let Some(target_pos) = target {
            if target_pos >= state.tail_pos && target_pos <= state.head_pos {
                // Free in-buffer seek!
                state.cur_pos = target_pos;
                self.shared.worker_cv.notify_one();
                return Ok(target_pos);
            }
        }

        if !state.seekable {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "unbounded HTTP stream is not seekable",
            ));
        }

        // For a modest forward jump ahead of `head_pos` that still fits inside
        // the ring without evicting past `cur_pos`, wait briefly for the active
        // read-ahead stream to deliver those bytes rather than resetting the
        // ring and forcing a fresh HTTP/TLS reconnect.
        if let Some(target_pos) = target
            && target_pos > state.head_pos
            && target_pos - state.head_pos <= FORWARD_DRAIN_MAX
            && target_pos.saturating_sub(state.tail_pos) <= state.capacity as u64
            && !state.eof
            && !state.suspended
            && state.fatal_error.is_none()
        {
            state.forward_target = Some(target_pos);
            self.shared.worker_cv.notify_one();
            let start = Instant::now();
            let mut last_progress = start;
            let mut last_head = state.head_pos;
            let err_gen = state.read_error_gen;
            let drained = loop {
                if state.stop || is_seek_superseded(&state, start_gen) {
                    break false;
                }
                if target_pos >= state.tail_pos && target_pos <= state.head_pos {
                    state.cur_pos = target_pos;
                    break true;
                }
                if state.eof
                    || state.suspended
                    || state.fatal_error.is_some()
                    || state.read_error_gen != err_gen
                {
                    break false;
                }
                if state.head_pos > last_head {
                    last_head = state.head_pos;
                    last_progress = Instant::now();
                }
                let now = Instant::now();
                let deadline = (last_progress + FORWARD_DRAIN_IDLE_TIMEOUT)
                    .min(start + FORWARD_DRAIN_TOTAL_TIMEOUT);
                if now >= deadline {
                    break false;
                }
                if !state.starved {
                    self.shared.set_starved(&mut state, true);
                    continue;
                }
                self.shared.consumer_cv.wait_until(&mut state, deadline);
            };
            state.forward_target = None;
            self.shared.set_starved(&mut state, false);
            if drained {
                self.shared.worker_cv.notify_one();
                return Ok(target_pos);
            }
            if state.stop {
                return Err(stopped_error());
            }
            if is_seek_superseded(&state, start_gen) {
                return Err(seek_superseded_error());
            }
        }

        // Relative seeks use the consumer cursor, not the worker's read-ahead
        // cursor. Only end-relative seeks depend on the underlying source.
        state.seek_req_id = state.seek_req_id.wrapping_add(1);
        let req_id = state.seek_req_id;
        state.seek_req = Some((req_id, target.map(SeekFrom::Start).unwrap_or(pos)));
        state.seek_res = None;
        self.shared.worker_cv.notify_one();

        // The worker may sit in a stalled old-offset network read (up to 10 s
        // HTTP idle timeout). Wait a short grace window for an active read to
        // finish cleanly; if it stays blocked in I/O and a reopen factory is
        // available, detach the stalled worker and spawn a fresh reader so the
        // seek does not wait behind the old socket. A superseding seek wakes
        // and aborts immediately.
        let preempt_at = Instant::now() + SEEK_PREEMPT_GRACE;
        let mut tried_reopen = false;
        while state.seek_req.is_some_and(|(id, _)| id == req_id)
            && !state.stop
            && !is_seek_superseded(&state, start_gen)
        {
            if !state.starved {
                self.shared.set_starved(&mut state, true);
                continue;
            }
            if !tried_reopen
                && state.io
                && let Some(reopen) = self.reopen.clone()
            {
                let now = Instant::now();
                if now < preempt_at {
                    self.shared.consumer_cv.wait_until(&mut state, preempt_at);
                    continue;
                }
                tried_reopen = true;
                let reopened = MutexGuard::unlocked(&mut state, || reopen());
                if state.stop
                    || is_seek_superseded(&state, start_gen)
                    || state.seek_req.is_none_or(|(id, _)| id != req_id)
                {
                    break;
                }
                if let Ok(new_reader) = reopened {
                    let next_worker_gen = state.worker_gen.wrapping_add(1);
                    state.worker_gen = next_worker_gen;
                    state.io = false;
                    // Detach the stalled worker; it checks `worker_gen` when
                    // its old read returns and exits without touching the ring.
                    let _ = self.worker_thread.take();
                    self.worker_thread = Some(Self::spawn_worker(
                        new_reader,
                        Arc::clone(&self.shared),
                        next_worker_gen,
                    ));
                    self.shared.worker_cv.notify_one();
                }
                continue;
            }
            self.shared.consumer_cv.wait(&mut state);
        }
        self.shared.set_starved(&mut state, false);

        if state.stop {
            if state.seek_req.is_some_and(|(id, _)| id == req_id) {
                state.seek_req = None;
            }
            return Err(stopped_error());
        }
        if is_seek_superseded(&state, start_gen) {
            if state.seek_req.is_some_and(|(id, _)| id == req_id) {
                state.seek_req = None;
            }
            state.seek_res = None;
            return Err(seek_superseded_error());
        }

        match state.seek_res.take() {
            Some(Ok(new_pos)) => Ok(new_pos),
            Some(Err(e)) => Err(e),
            // Stopped before the worker got to it.
            None => Err(stopped_error()),
        }
    }
}

fn worker_loop(mut reader: Box<dyn ReadSeekSend>, shared: Arc<SharedRing>, my_worker_gen: u64) {
    let mut failure_start: Option<std::time::Instant> = None;
    let mut backoff = Duration::from_millis(50);
    let mut temp_buf = vec![0u8; CHUNK_SIZE];
    let mut refilling = true;

    let mut state = shared.state.lock();
    loop {
        if state.stop || state.worker_gen != my_worker_gen {
            break;
        }

        if let Some((req_id, seek_from)) = state.seek_req {
            // Seek with the ring unlocked so stop or superseding seek never
            // waits behind it. The request stays posted until its result is in.
            let res = source_io(&mut state, my_worker_gen, || reader.seek(seek_from));
            if state.stop || state.worker_gen != my_worker_gen {
                break;
            }
            // If the consumer cancelled or replaced this seek because a newer
            // generation superseded it, keep the ring cursor aligned with the
            // underlying reader (if the seek moved it) without completing any
            // newer request.
            if state.seek_req.is_none_or(|(id, _)| id != req_id) {
                if let Ok(new_pos) = res {
                    state.tail_pos = new_pos;
                    state.head_pos = new_pos;
                    state.cur_pos = new_pos;
                    state.ring_start = 0;
                    state.eof = false;
                    refilling = true;
                }
                continue;
            }
            match res {
                Ok(new_pos) => {
                    state.tail_pos = new_pos;
                    state.head_pos = new_pos;
                    state.cur_pos = new_pos;
                    state.ring_start = 0;
                    state.eof = false;
                    state.fatal_error = None;
                    failure_start = None;
                    backoff = Duration::from_millis(50);
                    refilling = true;
                    state.seek_res = Some(Ok(new_pos));
                }
                Err(e) => {
                    state.seek_res = Some(Err(e));
                }
            }
            state.seek_req = None;
            shared.consumer_cv.notify_all();
            continue;
        }

        if state.suspended {
            shared.worker_cv.wait_for(&mut state, Duration::from_millis(100));
            continue;
        }

        if state.eof {
            // EOF stands until a seek or a reset; nothing to read.
            shared.worker_cv.wait_for(&mut state, Duration::from_millis(100));
            continue;
        }

        // Keep 1/8 of the ring (~8 MiB) warm behind the consumer's tongue so
        // Cluster CRC probes and MP4 chunk interleaves never fall off the tail,
        // and reserve that 1/8 ahead-cap (`max_ahead = capacity - keep`) so the
        // worker resumes reading after only `REFILL_HYSTERESIS` (1 MiB) of
        // consumer advance instead of sitting idle for 8.5 MiB (~34 s).
        let keep = (state.capacity / 8) as u64;
        let max_ahead = (state.capacity as u64).saturating_sub(keep);
        let refill = (REFILL_HYSTERESIS as u64).min(max_ahead);
        let ahead = state.head_pos.saturating_sub(state.cur_pos);
        let forward_need = state
            .forward_target
            .and_then(|t| t.checked_sub(state.head_pos))
            .unwrap_or(0);
        if forward_need > 0 {
            refilling = true;
        } else if ahead >= max_ahead {
            refilling = false;
        } else if !refilling && max_ahead.saturating_sub(ahead) >= refill {
            refilling = true;
        }
        if !refilling {
            shared.worker_cv.wait_for(&mut state, Duration::from_millis(100));
            continue;
        }
        if state.cur_pos > state.tail_pos.saturating_add(keep) {
            let evict = (state.cur_pos - state.tail_pos - keep) as usize;
            state.tail_pos += evict as u64;
            state.ring_start = (state.ring_start + evict) % state.capacity;
        }
        let buffered = (state.head_pos - state.tail_pos) as usize;
        if buffered >= state.capacity {
            shared.worker_cv.wait_for(&mut state, Duration::from_millis(100));
            continue;
        }

        let ahead_room = (max_ahead.saturating_sub(ahead) as usize).max(forward_need as usize);
        let write_room = (state.capacity - buffered).min(ahead_room);
        let read_amount = temp_buf.len().min(write_room);
        let ring_write_offset = ((state.ring_start as u64 + (state.head_pos - state.tail_pos))
            % state.capacity as u64) as usize;
        if read_amount == 0 {
            continue;
        }

        let read_result = source_io(&mut state, my_worker_gen, || {
            reader.read(&mut temp_buf[..read_amount])
        });
        if state.stop || state.worker_gen != my_worker_gen {
            break;
        }
        if state.seek_req.is_some() {
            continue;
        }

        match read_result {
            Ok(0) => {
                state.eof = true;
                failure_start = None;
                shared.consumer_cv.notify_all();
            }
            Ok(n) => {
                let first_chunk = n.min(state.capacity - ring_write_offset);
                state.buffer[ring_write_offset..ring_write_offset + first_chunk]
                    .copy_from_slice(&temp_buf[..first_chunk]);
                if n > first_chunk {
                    let second_chunk = n - first_chunk;
                    state.buffer[..second_chunk].copy_from_slice(&temp_buf[first_chunk..n]);
                }
                state.head_pos += n as u64;
                failure_start = None;
                backoff = Duration::from_millis(50);
                shared.consumer_cv.notify_all();
            }
            Err(e) => {
                state.read_error_gen = state.read_error_gen.wrapping_add(1);
                shared.consumer_cv.notify_all();
                let is_suspended = state.suspended;
                if failure_start.is_none() {
                    failure_start = Some(std::time::Instant::now());
                }
                let elapsed = failure_start.unwrap().elapsed();
                if !is_suspended && elapsed > Duration::from_secs(30) {
                    state.fatal_error = Some(e.to_string());
                    shared.consumer_cv.notify_all();
                } else {
                    let retry_in = backoff;
                    backoff = (backoff * 2).min(Duration::from_millis(1000));
                    let resume_pos = state.head_pos;
                    // Back off before reconnecting; a stop or a seek ends the
                    // wait early.
                    shared.worker_cv.wait_for(&mut state, retry_in);
                    if state.stop || state.worker_gen != my_worker_gen {
                        break;
                    }
                    if state.seek_req.is_none() {
                        let _ = source_io(&mut state, my_worker_gen, || {
                            reader.seek(SeekFrom::Start(resume_pos))
                        });
                    }
                }
            }
        }
    }
}

/// Runs `call` on the underlying source with the ring unlocked, flagged as
/// in I/O so a dropping source or preempting seek knows whether it is blocked.
fn source_io<T>(
    state: &mut MutexGuard<'_, RingState>,
    my_worker_gen: u64,
    call: impl FnOnce() -> T,
) -> T {
    state.io = true;
    let out = MutexGuard::unlocked(state, call);
    if state.worker_gen == my_worker_gen {
        state.io = false;
    }
    out
}

/// The program stream (`.sub`) of a VobSub index (`.idx`): the same URL,
/// its extension swapped as FFmpeg's vobsub demuxer swaps it (`IDX`
/// becomes `SUB`, any other case `sub`). An HTTP URL keeps its query and
/// fragment. `None` when `url` names no `.idx`.
pub fn vobsub_stream_url(url: &str) -> Option<String> {
    let http = url.starts_with("http://") || url.starts_with("https://");
    let end = if http { url.find(['?', '#']).unwrap_or(url.len()) } else { url.len() };
    let (path, rest) = url.split_at(end);
    let at = path.len().checked_sub(4)?;
    let ext = path.get(at..)?;
    if !ext.eq_ignore_ascii_case(".idx") {
        return None;
    }
    let sub = if ext == ".IDX" { ".SUB" } else { ".sub" };
    Some(format!("{}{sub}{rest}", &path[..at]))
}

/// Unbounded, non-seekable HTTP/1.1 streaming reader for live `200 OK` chunked
/// or EOF-delimited streams (such as live HLS-TS relays) where the server does
/// not support `206 Partial Content` byte ranges.
///
/// Paired with [`ReadAheadSource`], container probe rewinds (`SeekFrom::Start(0)`)
/// are satisfied out of the 64 MiB ring buffer in RAM, while `SeekFrom::End(_)`
/// returns `Unsupported` so MPEG-TS demuxes sequentially with live/unknown duration.
enum StreamBodyMode {
    Chunked { remaining_in_chunk: usize, done: bool },
    Fixed { remaining: u64 },
    UntilEof,
}

struct StreamingHttpSource {
    reader: BufReader<TcpStream>,
    mode: StreamBodyMode,
    pos: u64,
}

impl StreamingHttpSource {
    fn open(raw_url: &str) -> std::io::Result<(Self, StopHook)> {
        let mut current = raw_url.to_owned();
        for _ in 0..=5 {
            let (host, host_hdr, port, target) = parse_plain_http_url(&current)?;
            let mut addrs = (host.as_str(), port).to_socket_addrs()?;
            let mut stream_opt = None;
            let mut last_err = None;
            for addr in addrs.by_ref() {
                match TcpStream::connect_timeout(&addr, HTTP_CONNECT_TIMEOUT) {
                    Ok(s) => {
                        stream_opt = Some(s);
                        break;
                    }
                    Err(e) => last_err = Some(e),
                }
            }
            let mut stream = stream_opt.ok_or_else(|| {
                last_err.unwrap_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::NotFound, "no addresses for HTTP host")
                })
            })?;
            let _ = stream.set_nodelay(true);
            stream.set_write_timeout(Some(HTTP_HEADER_TIMEOUT))?;
            stream.set_read_timeout(Some(HTTP_HEADER_TIMEOUT))?;

            let req = format!(
                "GET {target} HTTP/1.1\r\n\
                 Host: {host_hdr}\r\n\
                 Accept-Encoding: identity\r\n\
                 Connection: close\r\n\
                 \r\n"
            );
            stream.write_all(req.as_bytes())?;
            stream.flush()?;

            let mut reader = BufReader::with_capacity(64 * 1024, stream);
            let mut status_line = String::new();
            let n = reader.read_line(&mut status_line)?;
            if n == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "empty HTTP response",
                ));
            }
            let status: u16 = status_line
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("malformed HTTP status line: {}", status_line.trim()),
                    )
                })?;

            let mut chunked = false;
            let mut content_length: Option<u64> = None;
            let mut location: Option<String> = None;
            let mut header_count = 0usize;
            loop {
                let mut line = String::new();
                let hn = reader.read_line(&mut line)?;
                if hn == 0 || line == "\r\n" || line == "\n" {
                    break;
                }
                header_count += 1;
                if header_count > 128 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "too many HTTP response headers",
                    ));
                }
                if let Some((k, v)) = line.split_once(':') {
                    let key = k.trim();
                    let val = v.trim();
                    if key.eq_ignore_ascii_case("transfer-encoding")
                        && val.to_ascii_lowercase().contains("chunked")
                    {
                        chunked = true;
                    } else if key.eq_ignore_ascii_case("content-length") {
                        content_length = val.parse::<u64>().ok();
                    } else if key.eq_ignore_ascii_case("location") {
                        location = Some(val.to_owned());
                    }
                }
            }

            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                if let Some(loc) = location {
                    current = resolve_http_redirect(&current, &loc)?;
                    continue;
                }
            }
            if status != 200 && status != 206 {
                return Err(std::io::Error::other(format!(
                    "live HTTP stream returned status {status}"
                )));
            }

            reader.get_ref().set_read_timeout(Some(LIVE_HTTP_PER_READ_TIMEOUT))?;
            let shutdown_sock = reader.get_ref().try_clone()?;
            let stop_hook: StopHook = Arc::new(move || {
                let _ = shutdown_sock.shutdown(Shutdown::Both);
            });
            let mode = if chunked {
                StreamBodyMode::Chunked {
                    remaining_in_chunk: 0,
                    done: false,
                }
            } else if let Some(len) = content_length {
                StreamBodyMode::Fixed { remaining: len }
            } else {
                StreamBodyMode::UntilEof
            };
            return Ok((
                Self {
                    reader,
                    mode,
                    pos: 0,
                },
                stop_hook,
            ));
        }
        Err(std::io::Error::other("too many HTTP redirects"))
    }
}

impl Read for StreamingHttpSource {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let n = match &mut self.mode {
            StreamBodyMode::Chunked {
                remaining_in_chunk,
                done,
            } => {
                if *done {
                    return Ok(0);
                }
                while *remaining_in_chunk == 0 {
                    let mut line = String::new();
                    let read = self.reader.read_line(&mut line)?;
                    if read == 0 {
                        *done = true;
                        return Ok(0);
                    }
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let size_hex = trimmed.split(';').next().unwrap_or("").trim();
                    let chunk_size = usize::from_str_radix(size_hex, 16).map_err(|_| {
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!("invalid HTTP chunk size: {trimmed:?}"),
                        )
                    })?;
                    if chunk_size == 0 {
                        // Drain optional trailer headers through the blank terminator line.
                        loop {
                            let mut trailer = String::new();
                            let tn = self.reader.read_line(&mut trailer)?;
                            if tn == 0 || trailer == "\r\n" || trailer == "\n" {
                                break;
                            }
                        }
                        *done = true;
                        return Ok(0);
                    }
                    *remaining_in_chunk = chunk_size;
                }
                let want = buf.len().min(*remaining_in_chunk);
                let got = self.reader.read(&mut buf[..want])?;
                if got == 0 {
                    *done = true;
                    return Ok(0);
                }
                *remaining_in_chunk -= got;
                if *remaining_in_chunk == 0 {
                    // Consume trailing CRLF after the chunk payload.
                    let mut crlf = String::new();
                    let _ = self.reader.read_line(&mut crlf);
                }
                got
            }
            StreamBodyMode::Fixed { remaining } => {
                if *remaining == 0 {
                    return Ok(0);
                }
                let want = (buf.len() as u64).min(*remaining) as usize;
                let got = self.reader.read(&mut buf[..want])?;
                *remaining = remaining.saturating_sub(got as u64);
                got
            }
            StreamBodyMode::UntilEof => self.reader.read(buf)?,
        };
        self.pos = self.pos.saturating_add(n as u64);
        Ok(n)
    }
}

impl Seek for StreamingHttpSource {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        match pos {
            SeekFrom::Current(0) => Ok(self.pos),
            SeekFrom::Start(p) if p == self.pos => Ok(self.pos),
            _ => Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "unbounded HTTP stream is not seekable",
            )),
        }
    }
}

fn parse_plain_http_url(url: &str) -> std::io::Result<(String, String, u16, String)> {
    let rest = url.strip_prefix("http://").ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "expected http:// URL")
    })?;
    let without_frag = rest.split('#').next().unwrap_or(rest);
    let (authority, target) = match without_frag.find('/') {
        Some(idx) => (&without_frag[..idx], without_frag[idx..].to_owned()),
        None => match without_frag.find('?') {
            Some(idx) => (&without_frag[..idx], format!("/{}", &without_frag[idx..])),
            None => (without_frag, "/".to_owned()),
        },
    };
    if authority.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "missing HTTP host",
        ));
    }
    let (host, port) = if let Some(after_open) = authority.strip_prefix('[') {
        let close = after_open.find(']').ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "unterminated IPv6 host")
        })?;
        let host = after_open[..close].to_owned();
        let tail = &after_open[close + 1..];
        let port = if let Some(p) = tail.strip_prefix(':') {
            p.parse::<u16>().map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid HTTP port")
            })?
        } else {
            80
        };
        (host, port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        let port = p.parse::<u16>().map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid HTTP port")
        })?;
        (h.to_owned(), port)
    } else {
        (authority.to_owned(), 80)
    };
    Ok((host, authority.to_owned(), port, target))
}

fn resolve_http_redirect(base_url: &str, location: &str) -> std::io::Result<String> {
    if location.starts_with("http://") {
        return Ok(location.to_owned());
    }
    let (_, authority, _, _) = parse_plain_http_url(base_url)?;
    if location.starts_with("//") {
        return Ok(format!("http:{location}"));
    }
    if location.starts_with('/') {
        return Ok(format!("http://{authority}{location}"));
    }
    Ok(format!("http://{authority}/{location}"))
}

fn should_try_streaming_http_fallback(url: &str, err: &oxideav_core::error::Error) -> bool {
    if !url.starts_with("http://") {
        return false;
    }
    if matches!(err, oxideav_core::error::Error::Unsupported(_)) {
        return true;
    }
    let msg = err.to_string();
    msg.contains("answered 200")
        || msg.contains("missing Content-Length")
        || msg.contains("Accept-Ranges")
}

fn http_source_config() -> oxideav_http::HttpConfig {
    oxideav_http::HttpConfig::builder()
        .range_probe(true)
        // `ReadAheadSource::seek` owns the deadline-bounded, cancellable 2 MiB
        // forward drain. Setting `seek_drain_max(0)` ensures any fallback to
        // `HttpSource::seek` drops the slow body immediately and issues a fresh
        // `Range` GET instead of starting a second unbounded drain.
        .seek_drain_max(0)
        // `ReadAheadSource::worker_loop` owns reconnect backoff and checks
        // `seek_req` between attempts; disabling inner retries avoids stalling
        // a pending seek for 10-30 s behind old-offset retries.
        .read_retries(0)
        .timeout_connect(Some(HTTP_CONNECT_TIMEOUT))
        .timeout_send_request(Some(HTTP_HEADER_TIMEOUT))
        .timeout_recv_response(Some(HTTP_HEADER_TIMEOUT))
        .timeout_per_read(Some(HTTP_PER_READ_TIMEOUT))
        .build()
}

/// Opens a URL (http, https with the `https` feature, or file) with
/// read-ahead ring buffering.
pub fn open_source(url: &str) -> std::io::Result<ReadAheadSource> {
    if url.starts_with("http://") || url.starts_with("https://") {
        let cfg = http_source_config();
        match oxideav_http::HttpSource::open_with_config(url, &cfg) {
            Ok(http) => {
                let reopen_url = http.request_uri().to_owned();
                let reopen: ReopenFactory = Arc::new(move || {
                    let cfg = http_source_config();
                    oxideav_http::HttpSource::open_with_config(&reopen_url, &cfg)
                        .map(|src| Box::new(src) as Box<dyn ReadSeekSend>)
                        .map_err(|e| std::io::Error::other(e.to_string()))
                });
                Ok(ReadAheadSource::with_reopen(Box::new(http), reopen))
            }
            Err(e) if should_try_streaming_http_fallback(url, &e) => {
                let (live, stop_hook) = StreamingHttpSource::open(url)?;
                Ok(ReadAheadSource::new_live(Box::new(live), stop_hook))
            }
            Err(e) => Err(std::io::Error::other(e.to_string())),
        }
    } else if let Some(path) = url.strip_prefix("file://") {
        let file = std::fs::File::open(path)?;
        Ok(ReadAheadSource::new(Box::new(file)))
    } else {
        let file = std::fs::File::open(url)?;
        Ok(ReadAheadSource::new(Box::new(file)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::sync::mpsc;
    use std::time::Instant;

    struct GatedReader {
        bytes: Cursor<Vec<u8>>,
        reads: usize,
        entered: mpsc::Sender<()>,
        release: mpsc::Receiver<()>,
    }

    impl Read for GatedReader {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            self.reads += 1;
            if self.reads == 2 {
                self.entered.send(()).unwrap();
                self.release.recv_timeout(Duration::from_secs(5))
                    .map_err(std::io::Error::other)?;
            }
            let count = out.len().min(16);
            self.bytes.read(&mut out[..count])
        }
    }

    impl Seek for GatedReader {
        fn seek(&mut self, from: SeekFrom) -> std::io::Result<u64> {
            self.bytes.seek(from)
        }
    }

    #[test]
    fn relative_seek_outside_read_ahead_uses_consumer_position() {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let mut source = ReadAheadSource::new(Box::new(GatedReader {
            bytes: Cursor::new((0..=255).collect()),
            reads: 0, entered: entered_tx, release: release_rx,
        }));
        source.read_exact(&mut [0]).unwrap();
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let shared = Arc::clone(&source.shared);
        let seeker = std::thread::spawn(move || {
            let position = source.seek(SeekFrom::Current(127)).unwrap();
            let mut bytes = [0; 4];
            source.read_exact(&mut bytes).unwrap();
            (position, bytes)
        });
        // Hold the second prefetch until the consumer's out-of-window seek
        // is queued. The worker then advances to 32 before servicing it.
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut state = shared.state.lock();
        while state.seek_req.is_none() {
            assert!(Instant::now() < deadline, "seek was not queued");
            shared.worker_cv.wait_until(&mut state, deadline);
        }
        drop(state);
        release_tx.send(()).unwrap();
        assert_eq!(seeker.join().unwrap(), (128, [128, 129, 130, 131]));
    }

    fn read_past_full_window(start: u64) {
        let length = start as usize + RING_CAPACITY + CHUNK_SIZE + 13;
        let bytes = (0..length).map(|offset| (offset % 251) as u8).collect::<Vec<_>>();
        let mut source = ReadAheadSource::new(Box::new(Cursor::new(bytes)));
        let monitor = source.monitor();
        let (finished_tx, finished_rx) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            let result = (|| -> std::io::Result<u64> {
                let mut position = source.seek(SeekFrom::Start(start))?;
                let mut buffer = [0; 4093];
                loop {
                    let count = source.read(&mut buffer)?;
                    if count == 0 {
                        return Ok(position);
                    }
                    for (offset, &byte) in buffer[..count].iter().enumerate() {
                        let at = position + offset as u64;
                        if byte != (at % 251) as u8 {
                            return Err(std::io::Error::other(format!("incorrect byte at {at}")));
                        }
                    }
                    position += count as u64;
                }
            })();
            let _ = finished_tx.send(result);
        });
        let result = finished_rx.recv_timeout(Duration::from_secs(5));
        // Stop the actual read before asserting: a regression must fail, not
        // leave a reader and its prefetch worker blocked after the watchdog.
        monitor.stop();
        reader.join().unwrap();
        assert_eq!(result.expect("read-ahead stalled at a full window").unwrap(), length as u64);
    }

    #[test]
    fn full_read_ahead_window_recycles_consumed_bytes() {
        read_past_full_window(0);
    }

    #[test]
    fn full_read_ahead_window_recycles_consumed_bytes_after_seek() {
        read_past_full_window(RING_CAPACITY as u64 + 8192);
    }

    #[test]
    fn invalid_relative_seeks_preserve_consumer_position() {
        let mut source = ReadAheadSource::new(Box::new(Cursor::new(vec![0, 1, 2, 3, 4, 5, 6, 7])));
        source.read_exact(&mut [0]).unwrap();
        for delta in [-2, i64::MIN] {
            let error = source.seek(SeekFrom::Current(delta)).unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
            assert_eq!(source.stream_position().unwrap(), 1);
        }
        let mut next = [0; 2];
        source.read_exact(&mut next).unwrap();
        assert_eq!(next, [1, 2]);
    }

    #[test]
    fn ring_resumes_reading_after_refill_hysteresis_while_preserving_tail_keep() {
        let keep = RING_CAPACITY / 8;
        let max_ahead = RING_CAPACITY - keep;
        let total = RING_CAPACITY + 4 * 1024 * 1024;
        let bytes: Vec<u8> = (0..total).map(|i| (i % 251) as u8).collect();
        let mut source = ReadAheadSource::new(Box::new(Cursor::new(bytes)));
        let shared = Arc::clone(&source.shared);

        // Wait for initial fill to reach max_ahead (56 MiB, reserving 8 MiB for tail keep).
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let state = shared.state.lock();
            if state.head_pos >= max_ahead as u64 {
                assert_eq!(state.head_pos, max_ahead as u64);
                assert_eq!(state.tail_pos, 0);
                break;
            }
            assert!(Instant::now() < deadline, "initial fill timed out at {}", state.head_pos);
            drop(state);
            std::thread::sleep(Duration::from_millis(5));
        }

        // Advance consumer by REFILL_HYSTERESIS (1 MiB) — far less than keep (8 MiB):
        // the worker must immediately resume reading instead of idling for 8.5 MiB!
        let mut sink = vec![0u8; 64 * 1024];
        let mut read_total = 0usize;
        while read_total < REFILL_HYSTERESIS {
            let n = source.read(&mut sink).unwrap();
            assert!(n > 0);
            read_total += n;
        }
        let expected_head = (max_ahead + REFILL_HYSTERESIS) as u64;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let state = shared.state.lock();
            if state.head_pos >= expected_head {
                // Tail history behind cur_pos is still completely intact for backward seeks!
                assert_eq!(state.tail_pos, 0);
                break;
            }
            assert!(
                Instant::now() < deadline,
                "worker did not refill after 1 MiB advance (head_pos={})",
                state.head_pos
            );
            drop(state);
            std::thread::sleep(Duration::from_millis(5));
        }

        // Backward seek to 0 is still an instant in-buffer hit.
        assert_eq!(source.seek(SeekFrom::Start(0)).unwrap(), 0);
    }

    #[test]
    fn read_ahead_recovers_across_stalled_http_socket() {
        use std::io::Write as _;
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (done_tx, done_rx) = mpsc::channel::<()>();

        let server = std::thread::spawn(move || {
            let mut stalled_sockets = Vec::new();
            for step in 0..3 {
                let (mut sock, _) = listener.accept().expect("accept");
                let mut req_buf = [0u8; 4096];
                let _ = sock.read(&mut req_buf);
                match step {
                    0 => {
                        let _ = sock.write_all(
                            b"HTTP/1.1 200 OK\r\n\
                              Content-Length: 16\r\n\
                              Accept-Ranges: bytes\r\n\
                              Connection: close\r\n\
                              \r\n",
                        );
                    }
                    1 => {
                        let _ = sock.write_all(
                            b"HTTP/1.1 206 Partial Content\r\n\
                              Content-Range: bytes 0-15/16\r\n\
                              Content-Length: 16\r\n\
                              Connection: close\r\n\
                              \r\n\
                              ABCDEFGH",
                        );
                        let _ = sock.flush();
                        stalled_sockets.push(sock);
                    }
                    _ => {
                        let _ = sock.write_all(
                            b"HTTP/1.1 206 Partial Content\r\n\
                              Content-Range: bytes 8-15/16\r\n\
                              Content-Length: 8\r\n\
                              Connection: close\r\n\
                              \r\n\
                              IJKLMNOP",
                        );
                        let _ = sock.flush();
                    }
                }
            }
            let _ = done_rx.recv_timeout(Duration::from_secs(5));
            drop(stalled_sockets);
        });

        let url = format!("http://{addr}/movie.mkv");
        let cfg = oxideav_http::HttpConfig::builder()
            .range_probe(true)
            .timeout_connect(Some(Duration::from_secs(2)))
            .timeout_send_request(Some(Duration::from_secs(2)))
            .timeout_recv_response(Some(Duration::from_secs(2)))
            .timeout_per_read(Some(Duration::from_millis(200)))
            .build();
        let http = oxideav_http::HttpSource::open_with_config(&url, &cfg).expect("open");
        let mut source = ReadAheadSource::new(Box::new(http));
        let mut out = [0u8; 16];
        source.read_exact(&mut out).expect("read_ahead must recover from stalled socket");
        assert_eq!(&out, b"ABCDEFGHIJKLMNOP");

        let _ = done_tx.send(());
        server.join().expect("server");
    }

    #[test]
    fn open_source_falls_back_to_chunked_200_live_http_stream() {
        use std::io::Write;
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (hold_tx, hold_rx) = mpsc::channel::<()>();

        let server = std::thread::spawn(move || {
            for step in 0..3 {
                let (mut sock, _) = listener.accept().expect("accept");
                let mut req_buf = [0u8; 4096];
                let n = sock.read(&mut req_buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&req_buf[..n]);
                if req.starts_with("HEAD ") {
                    let _ = sock.write_all(
                        b"HTTP/1.1 200 OK\r\n\
                          Content-Type: video/mp2t\r\n\
                          Connection: close\r\n\
                          \r\n",
                    );
                    let _ = sock.flush();
                } else if step == 1 {
                    // Range probe GET answered with 200 OK (ignored Range) — causes HttpSource
                    // to reject and open_source to fall back to StreamingHttpSource.
                    let _ = sock.write_all(
                        b"HTTP/1.1 200 OK\r\n\
                          Content-Type: video/mp2t\r\n\
                          Transfer-Encoding: chunked\r\n\
                          Connection: close\r\n\
                          \r\n\
                          4\r\nLIVE\r\n0\r\n\r\n",
                    );
                    let _ = sock.flush();
                } else {
                    let _ = sock.write_all(
                        b"HTTP/1.1 200 OK\r\n\
                          Content-Type: video/mp2t\r\n\
                          Transfer-Encoding: chunked\r\n\
                          Connection: close\r\n\
                          \r\n\
                          8\r\nPEARTUBE\r\n\
                          8\r\nLIVESTRM\r\n",
                    );
                    let _ = sock.flush();
                    // Hold open like a live broadcast until the client stops.
                    let _ = hold_rx.recv_timeout(Duration::from_secs(5));
                }
            }
        });

        let url = format!("http://{addr}/v1/discover/stream/live");
        let mut source = open_source(&url).expect("chunked 200 OK live stream must open");
        let monitor = source.monitor();

        let mut first = [0u8; 16];
        source.read_exact(&mut first).expect("read chunked payload");
        assert_eq!(&first, b"PEARTUBELIVESTRM");

        // In-ring rewind (used by probe_container and MpegTsDemuxer) works in RAM.
        assert_eq!(source.seek(SeekFrom::Start(0)).expect("in-ring rewind"), 0);
        let mut again = [0u8; 8];
        source.read_exact(&mut again).expect("re-read from ring");
        assert_eq!(&again, b"PEARTUBE");

        // SeekFrom::End(0) returns Unsupported cleanly (MpegTsDemuxer treats as unknown/live duration).
        let end_err = source.seek(SeekFrom::End(0)).unwrap_err();
        assert_eq!(end_err.kind(), std::io::ErrorKind::Unsupported);

        // Stopping wakes up the blocked live read immediately.
        let t0 = Instant::now();
        monitor.stop();
        drop(source);
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "dropping live source must not block on read timeout"
        );
        let _ = hold_tx.send(());
        server.join().expect("server");
    }

    struct MemByteSource {
        data: Vec<u8>,
        bounded: bool,
        ext: Option<String>,
    }

    impl ByteSource for MemByteSource {
        fn size(&self) -> Option<u64> {
            self.bounded.then_some(self.data.len() as u64)
        }

        fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
            let start = usize::try_from(offset).unwrap_or(self.data.len());
            if start >= self.data.len() {
                return Ok(0);
            }
            let take = buf.len().min(self.data.len() - start);
            buf[..take].copy_from_slice(&self.data[start..start + take]);
            Ok(take)
        }

        fn extension_hint(&self) -> Option<&str> {
            self.ext.as_deref()
        }
    }

    #[test]
    fn byte_source_read_seek_and_eof() {
        let payload: Vec<u8> = (0..(CHUNK_SIZE * 2 + 123))
            .map(|i| (i.wrapping_mul(31) & 0xff) as u8)
            .collect();
        let src = Arc::new(MemByteSource {
            data: payload.clone(),
            bounded: true,
            ext: Some("flac".into()),
        });
        assert_eq!(src.extension_hint(), Some("flac"));

        let mut ra = ReadAheadSource::from_byte_source(src);
        let mut head = vec![0u8; 4096];
        ra.read_exact(&mut head).expect("read head");
        assert_eq!(head, payload[..4096]);

        // Seek from end to last 100 bytes.
        let end_pos = ra.seek(SeekFrom::End(-100)).expect("seek from end");
        assert_eq!(end_pos, (payload.len() - 100) as u64);
        let mut tail = Vec::new();
        ra.read_to_end(&mut tail).expect("read tail to eof");
        assert_eq!(tail, payload[payload.len() - 100..]);

        // Negative seek must fail with InvalidInput.
        assert_eq!(
            ra.seek(SeekFrom::Start(0)).expect("seek start"),
            0
        );
        let err = ra.seek(SeekFrom::Current(-1)).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn byte_source_unbounded_rejects_seek_from_end() {
        let src = Arc::new(MemByteSource {
            data: b"UNBOUNDED-LIVE-STREAM-BYTES".to_vec(),
            bounded: false,
            ext: Some("ts".into()),
        });
        let mut ra = ReadAheadSource::from_byte_source(src);
        let mut buf = [0u8; 9];
        ra.read_exact(&mut buf).expect("read prefix");
        assert_eq!(&buf, b"UNBOUNDED");

        // In-ring rewind works even when unbounded.
        assert_eq!(ra.seek(SeekFrom::Start(0)).expect("in-ring rewind"), 0);
        let mut again = [0u8; 9];
        ra.read_exact(&mut again).expect("re-read");
        assert_eq!(&again, b"UNBOUNDED");

        // SeekFrom::End must fail with Unsupported.
        let err = ra.seek(SeekFrom::End(0)).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
    }

    struct BlockingByteSource {
        state: Mutex<(bool, bool, bool)>, // (entered, cancelled, exited)
        cv: Condvar,
        cancel_count: std::sync::atomic::AtomicUsize,
    }

    impl ByteSource for BlockingByteSource {
        fn size(&self) -> Option<u64> {
            Some(10 * 1024 * 1024)
        }

        fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> std::io::Result<usize> {
            let mut st = self.state.lock();
            st.0 = true;
            self.cv.notify_all();
            while !st.1 {
                self.cv.wait(&mut st);
            }
            st.2 = true;
            Err(std::io::Error::other("cancelled"))
        }

        fn cancel(&self) {
            self.cancel_count
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut st = self.state.lock();
            st.1 = true;
            self.cv.notify_all();
        }
    }

    #[test]
    fn byte_source_drop_cancels_blocked_read_and_joins_worker() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Instant;

        let src = Arc::new(BlockingByteSource {
            state: Mutex::new((false, false, false)),
            cv: Condvar::new(),
            cancel_count: AtomicUsize::new(0),
        });
        let ra = ReadAheadSource::from_byte_source(Arc::clone(&src) as Arc<dyn ByteSource>);

        // Wait until the background read-ahead worker is blocked inside `read_at`.
        {
            let mut st = src.state.lock();
            while !st.0 {
                src.cv.wait(&mut st);
            }
        }

        let t0 = Instant::now();
        drop(ra);
        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "dropping ReadAheadSource must cancel blocked read_at immediately"
        );
        assert_eq!(src.cancel_count.load(Ordering::SeqCst), 1);
        assert!(
            src.state.lock().2,
            "worker thread must have exited and been joined before Drop returned"
        );
    }

    #[test]
    fn http_source_config_disables_inner_drain_and_inner_retries() {
        let cfg = http_source_config();
        assert!(cfg.range_probe());
        assert_eq!(cfg.seek_drain_max(), 0);
        assert_eq!(cfg.read_retries(), 0);
        assert_eq!(cfg.timeout_connect(), Some(HTTP_CONNECT_TIMEOUT));
        assert_eq!(cfg.timeout_send_request(), Some(HTTP_HEADER_TIMEOUT));
        assert_eq!(cfg.timeout_recv_response(), Some(HTTP_HEADER_TIMEOUT));
        assert_eq!(cfg.timeout_per_read(), Some(HTTP_PER_READ_TIMEOUT));
    }

    #[test]
    fn modest_forward_seek_drains_active_stream_without_reseeking() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct GatedChunkReader {
            bytes: Cursor<Vec<u8>>,
            reads: usize,
            entered: Option<mpsc::Sender<()>>,
            release: Option<mpsc::Receiver<()>>,
            seeks: Arc<AtomicUsize>,
        }

        impl Read for GatedChunkReader {
            fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                self.reads += 1;
                if self.reads == 2 {
                    if let Some(tx) = self.entered.take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = self.release.take() {
                        rx.recv_timeout(Duration::from_secs(5))
                            .map_err(std::io::Error::other)?;
                    }
                }
                let take = out.len().min(16 * 1024);
                self.bytes.read(&mut out[..take])
            }
        }

        impl Seek for GatedChunkReader {
            fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
                self.seeks.fetch_add(1, Ordering::SeqCst);
                self.bytes.seek(pos)
            }
        }

        let total = 4 * 1024 * 1024;
        let payload: Vec<u8> = (0..total).map(|i| (i % 251) as u8).collect();
        let seeks = Arc::new(AtomicUsize::new(0));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let mut source = ReadAheadSource::new(Box::new(GatedChunkReader {
            bytes: Cursor::new(payload.clone()),
            reads: 0,
            entered: Some(entered_tx),
            release: Some(release_rx),
            seeks: Arc::clone(&seeks),
        }));
        let shared = Arc::clone(&source.shared);

        // Read 1 byte after the initial 16 KiB TLS-record-sized chunk arrives.
        let mut first = [0u8; 1];
        source.read_exact(&mut first).unwrap();
        assert_eq!(first[0], payload[0]);
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let target: u64 = 512 * 1024;
        let seeker = std::thread::spawn(move || {
            let pos = source.seek(SeekFrom::Start(target)).unwrap();
            let mut got = [0u8; 16];
            source.read_exact(&mut got).unwrap();
            // Tail was preserved during forward drain, so rewinding to 0 stays in RAM.
            let back = source.seek(SeekFrom::Start(0)).unwrap();
            (pos, got, back)
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        {
            let mut st = shared.state.lock();
            while st.forward_target != Some(target) {
                assert!(Instant::now() < deadline, "forward_target was not set");
                shared.worker_cv.wait_until(&mut st, deadline);
            }
        }
        // Release the active stream so it delivers up to `target` without seeking.
        release_tx.send(()).unwrap();

        let (pos, got, back) = seeker.join().unwrap();
        assert_eq!(pos, target);
        assert_eq!(&got, &payload[target as usize..target as usize + 16]);
        assert_eq!(back, 0);
        assert_eq!(
            seeks.load(Ordering::SeqCst),
            0,
            "modest forward seek must drain on the active stream without calling underlying seek()"
        );
    }

    #[test]
    fn large_forward_and_backward_out_of_ring_seeks_reseek_underlying_reader() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingCursor {
            bytes: Cursor<Vec<u8>>,
            seeks: Arc<AtomicUsize>,
        }

        impl Read for CountingCursor {
            fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                let take = out.len().min(64 * 1024);
                self.bytes.read(&mut out[..take])
            }
        }

        impl Seek for CountingCursor {
            fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
                self.seeks.fetch_add(1, Ordering::SeqCst);
                self.bytes.seek(pos)
            }
        }

        // Large enough to exceed FORWARD_DRAIN_MAX (2 MiB) plus initial read-ahead.
        let total = RING_CAPACITY + (FORWARD_DRAIN_MAX as usize) + 512 * 1024;
        let payload: Vec<u8> = (0..total).map(|i| (i % 251) as u8).collect();
        let seeks = Arc::new(AtomicUsize::new(0));
        let mut source = ReadAheadSource::new(Box::new(CountingCursor {
            bytes: Cursor::new(payload.clone()),
            seeks: Arc::clone(&seeks),
        }));

        let far_target = (total - 64 * 1024) as u64;
        assert_eq!(
            source.seek(SeekFrom::Start(far_target)).unwrap(),
            far_target
        );
        assert!(
            seeks.load(Ordering::SeqCst) >= 1,
            "large forward seek beyond FORWARD_DRAIN_MAX must issue an underlying seek"
        );
        let mut got = [0u8; 8];
        source.read_exact(&mut got).unwrap();
        assert_eq!(&got, &payload[far_target as usize..far_target as usize + 8]);

        let before_back = seeks.load(Ordering::SeqCst);
        assert_eq!(source.seek(SeekFrom::Start(128)).unwrap(), 128);
        assert!(
            seeks.load(Ordering::SeqCst) > before_back,
            "backward seek behind tail_pos must issue an underlying seek"
        );
        source.read_exact(&mut got).unwrap();
        assert_eq!(&got, &payload[128..136]);
    }

    #[test]
    fn forward_drain_exits_promptly_on_stop_and_eof() {
        // Case 1: stop() unblocks a pending forward-drain seek immediately.
        {
            struct BlockedReader {
                reads: usize,
                entered: Option<mpsc::Sender<()>>,
                release: mpsc::Receiver<()>,
            }
            impl Read for BlockedReader {
                fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                    self.reads += 1;
                    if self.reads == 1 {
                        let n = out.len().min(16);
                        out[..n].fill(1);
                        return Ok(n);
                    }
                    if let Some(tx) = self.entered.take() {
                        let _ = tx.send(());
                    }
                    let _ = self.release.recv_timeout(Duration::from_secs(5));
                    Ok(0)
                }
            }
            impl Seek for BlockedReader {
                fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
                    match pos {
                        SeekFrom::Start(n) => Ok(n),
                        _ => Ok(0),
                    }
                }
            }

            let (entered_tx, entered_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let mut source = ReadAheadSource::new(Box::new(BlockedReader {
                reads: 0,
                entered: Some(entered_tx),
                release: release_rx,
            }));
            let monitor = source.monitor();
            let shared = Arc::clone(&source.shared);
            let mut b = [0u8; 1];
            source.read_exact(&mut b).unwrap();
            entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

            let seeker = std::thread::spawn(move || source.seek(SeekFrom::Start(256 * 1024)));
            let deadline = Instant::now() + Duration::from_secs(5);
            {
                let mut st = shared.state.lock();
                while st.forward_target != Some(256 * 1024) {
                    assert!(Instant::now() < deadline, "forward_target was not set");
                    shared.worker_cv.wait_until(&mut st, deadline);
                }
            }
            let t0 = Instant::now();
            monitor.stop();
            let res = seeker.join().unwrap();
            assert!(res.is_err(), "stopped forward-drain seek must return Err");
            assert!(
                t0.elapsed() < Duration::from_millis(200),
                "stop() must wake forward-drain seek immediately"
            );
            let _ = release_tx.send(());
        }

        // Case 2: reaching EOF during forward drain falls back cleanly without hanging.
        {
            struct BoundedEofReader {
                bytes: Cursor<Vec<u8>>,
                reads: usize,
                entered: Option<mpsc::Sender<()>>,
                release: Option<mpsc::Receiver<()>>,
            }
            impl Read for BoundedEofReader {
                fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                    self.reads += 1;
                    if self.reads == 2 {
                        if let Some(tx) = self.entered.take() {
                            let _ = tx.send(());
                        }
                        if let Some(rx) = self.release.take() {
                            let _ = rx.recv_timeout(Duration::from_secs(5));
                        }
                    }
                    let n = out.len().min(16 * 1024);
                    self.bytes.read(&mut out[..n])
                }
            }
            impl Seek for BoundedEofReader {
                fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
                    let len = self.bytes.get_ref().len() as u64;
                    if let SeekFrom::Start(n) = pos
                        && n > len
                    {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "seek past end",
                        ));
                    }
                    self.bytes.seek(pos)
                }
            }

            let (entered_tx, entered_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let mut source = ReadAheadSource::new(Box::new(BoundedEofReader {
                bytes: Cursor::new(vec![7u8; 64 * 1024]),
                reads: 0,
                entered: Some(entered_tx),
                release: Some(release_rx),
            }));
            let shared = Arc::clone(&source.shared);
            let mut b = [0u8; 1];
            source.read_exact(&mut b).unwrap();
            entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

            let seeker = std::thread::spawn(move || source.seek(SeekFrom::Start(256 * 1024)));
            let deadline = Instant::now() + Duration::from_secs(5);
            {
                let mut st = shared.state.lock();
                while st.forward_target != Some(256 * 1024) {
                    assert!(Instant::now() < deadline, "forward_target was not set");
                    shared.worker_cv.wait_until(&mut st, deadline);
                }
            }
            let t0 = Instant::now();
            release_tx.send(()).unwrap();
            let err = seeker.join().unwrap().unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
            assert!(
                t0.elapsed() < FORWARD_DRAIN_IDLE_TIMEOUT,
                "EOF must exit forward drain immediately instead of waiting for timeout"
            );
        }
    }

    #[test]
    fn trickle_stream_forward_drain_aborts_at_deadline_and_issues_clean_range_seek() {
        use std::io::Write as _;
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicBool, Ordering};

        let total: usize = 3 * 1024 * 1024;
        let payload: Arc<Vec<u8>> = Arc::new((0..total).map(|i| (i % 251) as u8).collect());
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let stop_server = Arc::new(AtomicBool::new(false));
        let seen_ranges: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

        let server_payload = Arc::clone(&payload);
        let server_stop = Arc::clone(&stop_server);
        let server_ranges = Arc::clone(&seen_ranges);
        let server = std::thread::spawn(move || {
            let mut get_index = 0usize;
            while !server_stop.load(Ordering::Acquire) {
                let (mut sock, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(_) => break,
                };
                if server_stop.load(Ordering::Acquire) {
                    break;
                }
                let mut req_buf = [0u8; 4096];
                let n = sock.read(&mut req_buf).unwrap_or(0);
                if n == 0 {
                    continue;
                }
                let req = String::from_utf8_lossy(&req_buf[..n]).into_owned();
                if req.starts_with("HEAD ") {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\n\
                         Content-Length: {total}\r\n\
                         Accept-Ranges: bytes\r\n\
                         Connection: close\r\n\
                         \r\n"
                    );
                    let _ = sock.write_all(hdr.as_bytes());
                    let _ = sock.flush();
                    continue;
                }
                let range_hdr = req
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.eq_ignore_ascii_case("range").then(|| v.trim().to_owned())
                    })
                    .unwrap_or_default();
                server_ranges.lock().push(range_hdr.clone());
                let start: usize = range_hdr
                    .strip_prefix("bytes=")
                    .and_then(|s| s.split('-').next())
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let remaining = total.saturating_sub(start);
                let hdr = format!(
                    "HTTP/1.1 206 Partial Content\r\n\
                     Content-Range: bytes {start}-{}/{total}\r\n\
                     Content-Length: {remaining}\r\n\
                     Connection: close\r\n\
                     \r\n",
                    total - 1
                );
                if sock.write_all(hdr.as_bytes()).is_err() {
                    continue;
                }
                let this_get = get_index;
                get_index += 1;
                if this_get == 0 {
                    // Initial response trickles 4 KiB every 80 ms so the idle
                    // timer keeps resetting while total elapsed time exceeds
                    // FORWARD_DRAIN_TOTAL_TIMEOUT (750 ms). A second 2 MiB drain
                    // inside HttpSource would stall here for >10 s.
                    let payload_bg = Arc::clone(&server_payload);
                    let stop_bg = Arc::clone(&server_stop);
                    std::thread::spawn(move || {
                        let mut at = start;
                        let first = (16 * 1024).min(total - at);
                        if sock.write_all(&payload_bg[at..at + first]).is_err() {
                            return;
                        }
                        let _ = sock.flush();
                        at += first;
                        while at < total && !stop_bg.load(Ordering::Acquire) {
                            std::thread::sleep(Duration::from_millis(80));
                            let chunk = (4 * 1024).min(total - at);
                            if sock.write_all(&payload_bg[at..at + chunk]).is_err() {
                                break;
                            }
                            let _ = sock.flush();
                            at += chunk;
                        }
                    });
                } else {
                    // Post-seek Range responses stream immediately in a background
                    // thread so the server loop stays ready for the newer seek.
                    let payload_bg = Arc::clone(&server_payload);
                    let stop_bg = Arc::clone(&server_stop);
                    std::thread::spawn(move || {
                        let mut at = start;
                        while at < total && !stop_bg.load(Ordering::Acquire) {
                            let chunk = (64 * 1024).min(total - at);
                            if sock.write_all(&payload_bg[at..at + chunk]).is_err() {
                                break;
                            }
                            at += chunk;
                        }
                        let _ = sock.flush();
                    });
                }
            }
        });

        let url = format!("http://{addr}/movie.mkv");
        let http = oxideav_http::HttpSource::open_with_config(&url, &http_source_config())
            .expect("open http");
        let mut source = ReadAheadSource::new(Box::new(http));

        let mut first_byte = [0u8; 1];
        source
            .read_exact(&mut first_byte)
            .expect("read initial byte");
        assert_eq!(first_byte[0], payload[0]);

        // Modest 512 KiB forward seek on the trickle stream must hit
        // FORWARD_DRAIN_TOTAL_TIMEOUT (~750 ms), drop the trickle socket with
        // no second drain in HttpSource, and open a clean Range GET.
        let target1: u64 = 512 * 1024;
        let t0 = Instant::now();
        assert_eq!(
            source.seek(SeekFrom::Start(target1)).expect("seek 1"),
            target1
        );
        let mut got1 = [0u8; 16];
        source.read_exact(&mut got1).expect("read after seek 1");
        let elapsed1 = t0.elapsed();
        assert_eq!(&got1, &payload[target1 as usize..target1 as usize + 16]);
        assert!(
            elapsed1 < Duration::from_secs(2),
            "trickle seek must abort at drain deadline instead of double-draining (took {elapsed1:?})"
        );

        // A newer out-of-ring seek (backward behind tail_pos=512 KiB) must
        // complete promptly without blocking behind any leftover drain.
        let target2: u64 = 64 * 1024;
        let t1 = Instant::now();
        assert_eq!(
            source.seek(SeekFrom::Start(target2)).expect("seek 2"),
            target2
        );
        let mut got2 = [0u8; 16];
        source.read_exact(&mut got2).expect("read after seek 2");
        let elapsed2 = t1.elapsed();
        assert_eq!(&got2, &payload[target2 as usize..target2 as usize + 16]);
        assert!(
            elapsed2 < Duration::from_secs(1),
            "newer seek must not block behind previous trickle drain (took {elapsed2:?})"
        );

        stop_server.store(true, Ordering::Release);
        drop(source);
        // Unblock `listener.accept()` cleanly.
        let _ = TcpStream::connect(addr);
        server.join().expect("server");

        let ranges = seen_ranges.lock().clone();
        assert!(
            ranges.iter().any(|r| r == "bytes=524288-"),
            "expected clean Range GET at 512 KiB after drain deadline, got {ranges:?}"
        );
        assert!(
            ranges.iter().any(|r| r == "bytes=65536-"),
            "expected clean Range GET for newer seek at 64 KiB, got {ranges:?}"
        );
    }

    #[test]
    fn read_ahead_recovers_transient_error_with_zero_http_retries() {
        use std::io::Write as _;
        use std::net::TcpListener;

        let payload: Vec<u8> = (0..32u8).map(|i| b'A' + (i % 26)).collect();
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let seen_ranges: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

        let server_payload = payload.clone();
        let server_ranges = Arc::clone(&seen_ranges);
        let server = std::thread::spawn(move || {
            for step in 0..3 {
                let (mut sock, _) = listener.accept().expect("accept");
                let mut req_buf = [0u8; 4096];
                let n = sock.read(&mut req_buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&req_buf[..n]).into_owned();
                if step == 0 {
                    let _ = sock.write_all(
                        b"HTTP/1.1 200 OK\r\n\
                          Content-Length: 32\r\n\
                          Accept-Ranges: bytes\r\n\
                          Connection: close\r\n\
                          \r\n",
                    );
                    let _ = sock.flush();
                    continue;
                }
                if let Some(range_hdr) = req.lines().find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    k.eq_ignore_ascii_case("range").then(|| v.trim().to_owned())
                }) {
                    server_ranges.lock().push(range_hdr);
                }
                if step == 1 {
                    // Send only the first half of the promised 32-byte span and
                    // drop the socket immediately to simulate a mid-stream reset.
                    let _ = sock.write_all(
                        b"HTTP/1.1 206 Partial Content\r\n\
                          Content-Range: bytes 0-31/32\r\n\
                          Content-Length: 32\r\n\
                          Connection: close\r\n\
                          \r\n",
                    );
                    let _ = sock.write_all(&server_payload[..16]);
                    let _ = sock.flush();
                } else {
                    let _ = sock.write_all(
                        b"HTTP/1.1 206 Partial Content\r\n\
                          Content-Range: bytes 16-31/32\r\n\
                          Content-Length: 16\r\n\
                          Connection: close\r\n\
                          \r\n",
                    );
                    let _ = sock.write_all(&server_payload[16..]);
                    let _ = sock.flush();
                }
            }
        });

        let url = format!("http://{addr}/clip.mkv");
        let cfg = http_source_config();
        assert_eq!(cfg.read_retries(), 0);
        let http = oxideav_http::HttpSource::open_with_config(&url, &cfg).expect("open");
        let mut source = ReadAheadSource::new(Box::new(http));

        let mut out = [0u8; 32];
        source
            .read_exact(&mut out)
            .expect("worker_loop must recover mid-stream drop when HttpConfig read_retries == 0");
        assert_eq!(out, payload.as_slice());

        drop(source);
        server.join().expect("server");

        let ranges = seen_ranges.lock().clone();
        assert_eq!(ranges, vec!["bytes=0-".to_owned(), "bytes=16-".to_owned()]);
    }

    #[test]
    fn superseding_seek_preempts_stalled_old_offset_read_and_stale_seek() {
        use std::io::Write as _;
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicBool, Ordering};

        let total: usize = 3 * 1024 * 1024;
        let payload: Arc<Vec<u8>> = Arc::new((0..total).map(|i| (i % 251) as u8).collect());
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let stop_server = Arc::new(AtomicBool::new(false));
        let (stalled_tx, stalled_rx) = mpsc::channel::<()>();
        let seen_ranges: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

        let server_payload = Arc::clone(&payload);
        let server_stop = Arc::clone(&stop_server);
        let server_ranges = Arc::clone(&seen_ranges);
        let server = std::thread::spawn(move || {
            let mut stalled_tx = Some(stalled_tx);
            let mut stalled_sockets = Vec::new();
            let mut get_index = 0usize;
            while !server_stop.load(Ordering::Acquire) {
                let (mut sock, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(_) => break,
                };
                if server_stop.load(Ordering::Acquire) {
                    break;
                }
                let mut req_buf = [0u8; 4096];
                let n = sock.read(&mut req_buf).unwrap_or(0);
                if n == 0 {
                    continue;
                }
                let req = String::from_utf8_lossy(&req_buf[..n]).into_owned();
                if req.starts_with("HEAD ") {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\n\
                         Content-Length: {total}\r\n\
                         Accept-Ranges: bytes\r\n\
                         Connection: close\r\n\
                         \r\n"
                    );
                    let _ = sock.write_all(hdr.as_bytes());
                    let _ = sock.flush();
                    continue;
                }
                let range_hdr = req
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.eq_ignore_ascii_case("range").then(|| v.trim().to_owned())
                    })
                    .unwrap_or_default();
                server_ranges.lock().push(range_hdr.clone());
                let start: usize = range_hdr
                    .strip_prefix("bytes=")
                    .and_then(|s| s.split('-').next())
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let remaining = total.saturating_sub(start);
                let hdr = format!(
                    "HTTP/1.1 206 Partial Content\r\n\
                     Content-Range: bytes {start}-{}/{total}\r\n\
                     Content-Length: {remaining}\r\n\
                     Connection: close\r\n\
                     \r\n",
                    total - 1
                );
                if sock.write_all(hdr.as_bytes()).is_err() {
                    continue;
                }
                let this_get = get_index;
                get_index += 1;
                if this_get == 0 {
                    // Deliver initial 16 KiB then stall the socket indefinitely
                    // (would otherwise block HttpSource::read for 10 s).
                    let first = 16 * 1024;
                    let _ = sock.write_all(&server_payload[..first]);
                    let _ = sock.flush();
                    stalled_sockets.push(sock);
                    if let Some(tx) = stalled_tx.take() {
                        let _ = tx.send(());
                    }
                } else {
                    let payload_bg = Arc::clone(&server_payload);
                    let stop_bg = Arc::clone(&server_stop);
                    std::thread::spawn(move || {
                        let mut at = start;
                        while at < total && !stop_bg.load(Ordering::Acquire) {
                            let chunk = (64 * 1024).min(total - at);
                            if sock.write_all(&payload_bg[at..at + chunk]).is_err() {
                                break;
                            }
                            at += chunk;
                        }
                        let _ = sock.flush();
                    });
                }
            }
            drop(stalled_sockets);
        });

        let url = format!("http://{addr}/movie.mkv");
        let mut source = open_source(&url).expect("open_source");
        let monitor = source.monitor();
        let shared = Arc::clone(&source.shared);

        // Read 1 byte so the worker enters its second read on the stalled socket.
        let mut b = [0u8; 1];
        source.read_exact(&mut b).expect("initial byte");
        stalled_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // Wait until the worker is actively blocked in old-offset I/O.
        let io_deadline = Instant::now() + Duration::from_secs(5);
        while !shared.state.lock().io {
            assert!(Instant::now() < io_deadline, "worker did not enter stalled read");
            std::thread::sleep(Duration::from_millis(5));
        }

        // Start seek #1 (generation 1) on a background thread simulating the
        // demuxer; then immediately supersede it with generation 2.
        monitor.notify_seek(1);
        monitor.begin_seek(1);
        let stale_target: u64 = 512 * 1024;
        let newer_target: u64 = 2 * 1024 * 1024;

        let monitor_bg = monitor.clone();
        let shared_bg = Arc::clone(&shared);
        let preemptor = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            {
                let mut st = shared_bg.state.lock();
                while st.forward_target != Some(stale_target) && st.seek_req.is_none() {
                    assert!(Instant::now() < deadline, "stale seek did not enter wait");
                    shared_bg.worker_cv.wait_until(&mut st, deadline);
                }
            }
            monitor_bg.notify_seek(2);
        });

        let t0 = Instant::now();
        let stale_res = source.seek(SeekFrom::Start(stale_target));
        let stale_elapsed = t0.elapsed();
        preemptor.join().unwrap();
        assert!(
            stale_res.is_err(),
            "stale seek must unwind when superseded by generation 2"
        );
        assert!(
            stale_elapsed < Duration::from_millis(200),
            "superseded seek must abort immediately, not wait for drain or 10 s timeout (took {stale_elapsed:?})"
        );

        // Now execute superseding seek #2 (generation 2): worker #1 is STILL
        // wedged on the 10 s stalled socket, so `ReadAheadSource` must detach
        // and reopen cleanly within ~100 ms grace + loopback connect, far under
        // the 10 s HTTP idle timeout.
        monitor.begin_seek(2);
        let t1 = Instant::now();
        assert_eq!(
            source.seek(SeekFrom::Start(newer_target)).expect("newer seek"),
            newer_target
        );
        let mut got = [0u8; 16];
        source.read_exact(&mut got).expect("read after newer seek");
        let newer_elapsed = t1.elapsed();
        assert_eq!(&got, &payload[newer_target as usize..newer_target as usize + 16]);
        assert!(
            newer_elapsed < Duration::from_secs(2),
            "newer seek must preempt stalled old-offset HTTP read instead of waiting 10 s (took {newer_elapsed:?})"
        );

        stop_server.store(true, Ordering::Release);
        drop(source);
        let _ = TcpStream::connect(addr);
        server.join().expect("server");

        let ranges = seen_ranges.lock().clone();
        assert!(
            ranges.iter().any(|r| r == "bytes=2097152-"),
            "expected reopened Range GET at 2 MiB, got {ranges:?}"
        );
    }
}
