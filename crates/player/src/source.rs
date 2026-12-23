use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex, MutexGuard};

pub const RING_CAPACITY: usize = 64 * 1024 * 1024; // 64 MiB
// Keep the same rewind range for interleaved tracks and cluster checks.
// Local files need less speculative I/O because a seek costs no handshake.
const HISTORY: usize = RING_CAPACITY / 8;
const FILE_AHEAD: usize = 24 * 1024 * 1024;
const FILE_PREFIX: usize = 32 * 1024;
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
/// Cumulative retry window across transient read/realign failures before
/// surfacing a fatal error and parking the worker until a new user seek or stop.
const READ_RETRY_BUDGET: Duration = Duration::from_secs(30);
/// Bytes per request to a [`ByteSource`] of known size, and the size and
/// alignment of the blocks its read-ahead keeps.
const BLOCK_SIZE: u64 = CHUNK_SIZE as u64;
/// Threads requesting blocks of a [`ByteSource`] of known size that allows
/// [`ByteSource::concurrent_reads`]; one that does not gets one thread. The
/// block the reader is in and the next go out at once, whatever else is in
/// flight; reading further ahead (and the last block, at open) keeps one
/// request in flight, so a seek finds at most one stale block ahead of its
/// own on the link.
const BLOCK_FETCHERS: usize = 4;
/// Blocks a [`ByteSource`] read-ahead keeps: the ring's 64 MiB.
const MAX_BLOCKS: usize = RING_CAPACITY / CHUNK_SIZE;
/// Blocks kept behind the reader (the ring's `keep`, 8 MiB) and read ahead
/// of it (the rest).
const KEEP_BLOCKS: u64 = (MAX_BLOCKS / 8) as u64;
const AHEAD_BLOCKS: u64 = MAX_BLOCKS as u64 - KEEP_BLOCKS;

/// Opt-in startup policy for a seekable HTTP stream. The host knows its
/// provider; loopback URLs alone say nothing about how a stream is served.
#[derive(Clone, Copy, Debug)]
pub struct FirstByteTimeouts {
    per_read: Duration,
    total: Duration,
}

impl FirstByteTimeouts {
    pub const BITTORRENT: Self = Self {
        per_read: Duration::from_secs(60),
        total: Duration::from_secs(5 * 60),
    };
}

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
    ///
    /// `Ok(0)` before [`ByteSource::size`] ends the stream there until the
    /// reader seeks; a seek asks again, so a source still receiving bytes is
    /// read on once it has them.
    ///
    /// Calls come one at a time from one thread, unless
    /// [`ByteSource::concurrent_reads`] returns `true`.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize>;

    /// Unblocks every in-flight [`ByteSource::read_at`] call immediately.
    /// Invoked from [`SourceMonitor::stop`] and [`ReadAheadSource::drop`].
    fn cancel(&self) {}

    /// Whether [`ByteSource::read_at`] may run on several threads at once,
    /// at different offsets. A source of known size that returns `true` is
    /// read with several requests in flight. It must then return the right
    /// bytes for each call whatever the others do, and [`ByteSource::cancel`]
    /// must unblock all of them.
    fn concurrent_reads(&self) -> bool {
        false
    }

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

enum ReadPolicy {
    Stream(Option<Instant>),
    File,
}

struct RingState {
    buffer: Vec<u8>,
    capacity: usize,
    // None for streams. During header probes a file waits for the
    // consumer to request bytes rather than reading after every seek.
    file_request: Option<usize>,
    tail_pos: u64,
    head_pos: u64,
    cur_pos: u64,
    ring_start: usize,
    eof: bool,
    fatal_error: Option<String>,
    first_byte_deadline: Option<Instant>,
    seek_req: Option<(u64, SeekFrom)>,
    seek_req_id: u64,
    seek_res: Option<std::io::Result<u64>>,
    /// Consumer is waiting for the active stream to read forward to this offset
    /// without resetting the ring or re-seeking the underlying reader.
    forward_target: Option<u64>,
    /// Incremented whenever the worker encounters a read error so a waiting
    /// forward-drain seek immediately falls back to an explicit seek.
    read_error_gen: u64,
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
    /// Set for a [`ByteSource`] of known size: its bytes live here instead
    /// of the ring, which stays empty.
    blocks: Option<Blocks>,
}

/// The read-ahead of a [`ByteSource`] of known size. Over a network every
/// request costs a round trip, so blocks are requested several at a time
/// and kept across seeks: a container's jump to its index at the end of the
/// file (MP4 `moov`, Matroska Cues) and back to its first frames costs no
/// request, and a seek elsewhere starts its request at once instead of
/// waiting behind the read-ahead.
struct Blocks {
    size: u64,
    map: HashMap<u64, Block>,
    /// Requests in flight for blocks other than the reader's and the next.
    speculative: usize,
    /// The last block was requested. It goes out with the first, as the
    /// index containers keep at the end is the first jump a demuxer makes.
    tail_requested: bool,
    /// Where the source returned no bytes short of `size`, until a seek.
    eof_at: Option<u64>,
    /// Ticks on every use of a block, to evict the least recently used.
    clock: u64,
    /// Blocks whose last request failed. Each has its own budget and
    /// backoff: a success elsewhere says nothing about them.
    failures: HashMap<u64, Failure>,
    /// Times a fetch thread woke from waiting for work.
    #[cfg(test)]
    wakeups: u64,
}

struct Failure {
    since: Instant,
    backoff: Duration,
    retry_at: Instant,
}

struct Block {
    /// The block's bytes from its start; fewer than its length until the
    /// requests for it have all returned.
    data: Vec<u8>,
    fetching: bool,
    /// The request in flight reads ahead (counts in `Blocks::speculative`).
    speculative: bool,
    used: u64,
}

impl Blocks {
    fn new(size: u64) -> Self {
        Blocks {
            size,
            map: HashMap::new(),
            speculative: 0,
            tail_requested: false,
            eof_at: None,
            clock: 0,
            failures: HashMap::new(),
            #[cfg(test)]
            wakeups: 0,
        }
    }

    fn end(&self) -> u64 {
        self.eof_at.map_or(self.size, |eof| eof.min(self.size))
    }

    fn block_len(&self, index: u64) -> usize {
        self.size
            .saturating_sub(index.saturating_mul(BLOCK_SIZE))
            .min(BLOCK_SIZE) as usize
    }

    /// Whether `index` has bytes left to request, no request in flight and
    /// no failure backing off.
    fn wants(&self, index: u64, now: Instant) -> bool {
        if self.failures.get(&index).is_some_and(|failure| now < failure.retry_at) {
            return false;
        }
        let start = index.saturating_mul(BLOCK_SIZE);
        match self.map.get(&index) {
            None => start < self.end(),
            Some(block) => {
                !block.fetching
                    && block.data.len() < self.block_len(index)
                    && start + (block.data.len() as u64) < self.end()
            }
        }
    }

    /// Picks the next request and marks it in flight: the block the reader
    /// is in and the next, then the last block, then the blocks further
    /// ahead. Returns its block, offset and length.
    fn start_fetch(&mut self, cur_pos: u64) -> Option<(u64, u64, usize)> {
        let now = Instant::now();
        let cur = cur_pos / BLOCK_SIZE;
        let near = [cur, cur.saturating_add(1)].into_iter().find(|&i| self.wants(i, now));
        let (index, speculative) = if let Some(index) = near {
            self.make_room(cur, true);
            (index, false)
        } else {
            if self.speculative > 0 {
                return None;
            }
            let tail = self.size.saturating_sub(1) / BLOCK_SIZE;
            let next = if !self.tail_requested && self.wants(tail, now) {
                tail
            } else {
                (cur + 1..=cur.saturating_add(AHEAD_BLOCKS))
                    .take_while(|i| i.saturating_mul(BLOCK_SIZE) < self.end())
                    .find(|&i| self.wants(i, now))?
            };
            if !self.make_room(cur, false) {
                return None;
            }
            self.tail_requested |= next == tail;
            (next, true)
        };
        let len = self.block_len(index);
        self.clock += 1;
        let used = self.clock;
        let block = self.map.entry(index).or_insert_with(|| Block {
            data: Vec::with_capacity(len),
            fetching: false,
            speculative: false,
            used,
        });
        block.fetching = true;
        block.speculative = speculative;
        block.used = used;
        let have = block.data.len();
        self.speculative += usize::from(speculative);
        Some((index, index * BLOCK_SIZE + have as u64, len - have))
    }

    /// Evicts least recently used blocks outside the window around the
    /// reader until a new one fits. Only a request for the block the reader
    /// is in or the next may go over the budget.
    fn make_room(&mut self, cur: u64, demand: bool) -> bool {
        let low = cur.saturating_sub(KEEP_BLOCKS);
        let high = cur.saturating_add(AHEAD_BLOCKS);
        while self.map.len() >= MAX_BLOCKS {
            let victim = self
                .map
                .iter()
                .filter(|&(&i, block)| !block.fetching && (i < low || i > high))
                .min_by_key(|(_, block)| block.used)
                .map(|(&i, _)| i);
            match victim {
                Some(i) => {
                    self.map.remove(&i);
                }
                None => return demand,
            }
        }
        true
    }

    /// Lands a request started at `from` for block `index`. Returns the
    /// error to surface once failures outlast the retry budget.
    fn finish_fetch(
        &mut self,
        index: u64,
        from: u64,
        got: std::io::Result<&[u8]>,
        suspended: bool,
        retry_budget: Duration,
    ) -> Option<String> {
        let block = self
            .map
            .get_mut(&index)
            .expect("a block in flight is never evicted");
        block.fetching = false;
        let speculative = std::mem::take(&mut block.speculative);
        self.speculative -= usize::from(speculative);
        match got {
            Ok([]) => {
                self.eof_at = Some(self.eof_at.map_or(from, |eof| eof.min(from)));
                self.failures.remove(&index);
                None
            }
            Ok(bytes) => {
                block.data.extend_from_slice(bytes);
                self.failures.remove(&index);
                None
            }
            Err(e) => {
                if block.data.is_empty() {
                    self.map.remove(&index);
                }
                let now = Instant::now();
                let failure = self.failures.entry(index).or_insert(Failure {
                    since: now,
                    backoff: Duration::from_millis(50),
                    retry_at: now,
                });
                if !suspended && now.duration_since(failure.since) >= retry_budget {
                    return Some(e.to_string());
                }
                failure.retry_at = now + failure.backoff;
                failure.backoff = (failure.backoff * 2).min(Duration::from_millis(1000));
                None
            }
        }
    }

    /// When the next failed block may be requested again, if one waits.
    fn next_retry(&self, now: Instant) -> Option<Instant> {
        self.failures.values().map(|failure| failure.retry_at).filter(|&at| now < at).min()
    }
}

type StarveHook = Arc<dyn Fn(bool) + Send + Sync>;
type StopHook = Arc<dyn Fn() + Send + Sync>;

impl RingState {
    fn probing_file(&self) -> bool {
        self.file_request.is_some() && self.head_pos - self.tail_pos < CHUNK_SIZE as u64
    }
}

struct SharedRing {
    state: Mutex<RingState>,
    consumer_cv: Condvar,
    worker_cv: Condvar,
    on_starved: Mutex<Option<StarveHook>>,
    on_stop: Mutex<Option<StopHook>>,
}

impl SharedRing {
    // A final socket read can outlast the remaining startup budget. Bound the
    // consumer wait too, including a seek queued behind that read.
    fn wait_for_io(&self, state: &mut MutexGuard<'_, RingState>) -> std::io::Result<()> {
        if let Some(deadline) = state.first_byte_deadline {
            if Instant::now() >= deadline {
                return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "first byte timed out"));
            }
            self.consumer_cv.wait_until(state, deadline);
        } else {
            self.consumer_cv.wait(state);
        }
        Ok(())
    }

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

/// The engine's handle on a source it handed to a demuxer: starvation
/// reports, suspend/resume of the read-ahead, and stopping it.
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
    workers: Vec<JoinHandle<()>>,
    /// The fixed length from the HTTP response. An EOF probe moves only the
    /// consumer; the worker must keep its current response and buffered bytes.
    http_len: Option<u64>,
    at_http_end: bool,
    /// True when the underlying source has a prompt cancel hook (such as
    /// [`ByteSource::cancel`]), so [`Drop`] joins the worker cleanly even if it
    /// was in I/O.
    join_on_stop: bool,
}

impl ReadAheadSource {
    pub fn new(reader: Box<dyn ReadSeekSend>) -> Self {
        Self::new_inner(reader, true, None, false, READ_RETRY_BUDGET, ReadPolicy::Stream(None))
    }

    fn new_file(reader: Box<dyn ReadSeekSend>) -> Self {
        Self::new_inner(reader, true, None, false, READ_RETRY_BUDGET, ReadPolicy::File)
    }

    #[cfg(test)]
    fn with_retry_budget(reader: Box<dyn ReadSeekSend>, retry_budget: Duration) -> Self {
        Self::new_inner(reader, true, None, false, retry_budget, ReadPolicy::Stream(None))
    }

    /// Wraps a host-provided [`ByteSource`] with read-ahead buffering and wires
    /// [`ByteSource::cancel`] into [`SourceMonitor::stop`] and [`Drop`]. One of
    /// known size is read as [`Blocks`], several requests at a time if it
    /// allows [`ByteSource::concurrent_reads`]; a live one in order through
    /// the ring, as it grows.
    pub fn from_byte_source(source: Arc<dyn ByteSource>) -> Self {
        Self::from_byte_source_inner(source, READ_RETRY_BUDGET)
    }

    fn from_byte_source_inner(source: Arc<dyn ByteSource>, retry_budget: Duration) -> Self {
        let cancel_target = Arc::clone(&source);
        let on_stop: StopHook = Arc::new(move || cancel_target.cancel());
        let Some(size) = source.size() else {
            let reader: Box<dyn ReadSeekSend> = Box::new(ByteSourceReader { source, pos: 0 });
            return Self::new_inner(reader, false, Some(on_stop), true, retry_budget, ReadPolicy::Stream(None));
        };
        let fetchers = if source.concurrent_reads() { BLOCK_FETCHERS } else { 1 };
        let shared = Arc::new(SharedRing {
            state: Mutex::new(RingState {
                buffer: Vec::new(),
                capacity: RING_CAPACITY,
                file_request: None,
                tail_pos: 0,
                head_pos: 0,
                cur_pos: 0,
                ring_start: 0,
                eof: false,
                fatal_error: None,
                first_byte_deadline: None,
                seek_req: None,
                seek_req_id: 0,
                seek_res: None,
                forward_target: None,
                read_error_gen: 0,
                suspended: false,
                stop: false,
                seekable: true,
                io: false,
                starved: false,
                blocks: Some(Blocks::new(size)),
            }),
            consumer_cv: Condvar::new(),
            worker_cv: Condvar::new(),
            on_starved: Mutex::new(None),
            on_stop: Mutex::new(Some(on_stop)),
        });
        let workers = (0..fetchers)
            .map(|_| {
                let source = Arc::clone(&source);
                let shared = Arc::clone(&shared);
                spawn_worker("peartube-source-fetch", move || {
                    fetch_loop(source, shared, retry_budget)
                })
            })
            .collect();
        Self {
            shared,
            workers,
            http_len: None,
            at_http_end: false,
            join_on_stop: true,
        }
    }

    fn new_live(reader: Box<dyn ReadSeekSend>, on_stop: StopHook) -> Self {
        Self::new_inner(reader, false, Some(on_stop), false, READ_RETRY_BUDGET, ReadPolicy::Stream(None))
    }

    fn new_inner(
        reader: Box<dyn ReadSeekSend>,
        seekable: bool,
        on_stop: Option<StopHook>,
        join_on_stop: bool,
        retry_budget: Duration,
        policy: ReadPolicy,
    ) -> Self {
        let (capacity, file_request, first_byte_deadline) = match policy {
            ReadPolicy::File => (HISTORY + FILE_AHEAD, Some(0), None),
            ReadPolicy::Stream(deadline) => (RING_CAPACITY, None, deadline),
        };
        let shared = Arc::new(SharedRing {
            state: Mutex::new(RingState {
                buffer: vec![0u8; capacity],
                capacity,
                file_request,
                tail_pos: 0,
                head_pos: 0,
                cur_pos: 0,
                ring_start: 0,
                eof: false,
                fatal_error: None,
                first_byte_deadline,
                seek_req: None,
                seek_req_id: 0,
                seek_res: None,
                forward_target: None,
                read_error_gen: 0,
                suspended: false,
                stop: false,
                seekable,
                io: false,
                starved: false,
                blocks: None,
            }),
            consumer_cv: Condvar::new(),
            worker_cv: Condvar::new(),
            on_starved: Mutex::new(None),
            on_stop: Mutex::new(on_stop),
        });

        let shared_clone = Arc::clone(&shared);
        let worker = spawn_worker("peartube-source-readahead", move || {
            worker_loop(reader, shared_clone, retry_budget)
        });
        Self {
            shared,
            workers: vec![worker],
            http_len: None,
            at_http_end: false,
            join_on_stop,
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
        for thread in self.workers.drain(..) {
            if join_worker {
                let _ = thread.join();
            }
        }
    }
}

fn spawn_worker(name: &str, work: impl FnOnce() + Send + 'static) -> JoinHandle<()> {
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            #[cfg(target_os = "macos")]
            crate::clock::pin_ecore();
            work();
        })
        .expect("failed to spawn source read-ahead thread")
}

impl Read for ReadAheadSource {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }

        let mut state = self.shared.state.lock();
        if state.blocks.is_some() {
            return read_blocks(&self.shared, &mut state, buf);
        }
        let result = loop {
            // Stopped: a dropped player must not leave a demuxer blocked here.
            if state.stop {
                break Err(stopped_error());
            }
            if self.at_http_end {
                break Ok(0);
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
                let max_ahead = (state.capacity - HISTORY) as u64;
                let refill = (REFILL_HYSTERESIS as u64).min(max_ahead);
                let ahead = state.head_pos.saturating_sub(state.cur_pos);
                if !state.probing_file() && max_ahead.saturating_sub(ahead) >= refill {
                    self.shared.worker_cv.notify_one();
                }
                break Ok(to_read);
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
                if state.probing_file() {
                    state.file_request = Some(buf.len().clamp(FILE_PREFIX, CHUNK_SIZE));
                    self.shared.worker_cv.notify_one();
                }
                self.shared.set_starved(&mut state, true);
                continue;
            }
            if state.first_byte_deadline.is_none() {
                self.shared.consumer_cv.wait_for(&mut state, Duration::from_millis(100));
            } else if let Err(e) = self.shared.wait_for_io(&mut state) {
                break Err(e);
            }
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
        if state.blocks.is_some() {
            return seek_blocks(&self.shared, &mut state, pos);
        }

        // A successful HEAD cannot stand in for a peer's first payload.
        let end = self.http_len.filter(|_| state.first_byte_deadline.is_none());
        let cursor = end.filter(|_| self.at_http_end).unwrap_or(state.cur_pos);
        let offset = |base: u64, d| base.checked_add_signed(d).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "relative seek out of range")
        });
        let target = match pos {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::Current(d) => Some(offset(cursor, d)?),
            SeekFrom::End(d) => end.map(|len| offset(len, d)).transpose()?,
        };

        let is_position_query = matches!(pos, SeekFrom::Current(0));
        if let (Some(at), Some(len)) = (target, end) {
            if at > len {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "seek past end"));
            }
            if at == len && (is_position_query || state.fatal_error.is_none()) {
                self.at_http_end = true;
                return Ok(len);
            }
        }
        if let Some(target_pos) = target
            && target_pos >= state.tail_pos
            && target_pos <= state.head_pos
            && (is_position_query || state.fatal_error.is_none() || !state.seekable)
        {
            // Free in-buffer seek (or pure `SeekFrom::Current(0)` position
            // query). When a seekable source is parked on `fatal_error`, route
            // real seeks through the worker so `fatal_error` clears and
            // reading resumes cleanly.
            self.at_http_end = false;
            state.cur_pos = target_pos;
            if !is_position_query {
                self.shared.worker_cv.notify_one();
            }
            return Ok(target_pos);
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
        // Resolving an end-relative offset here must not add a drain wait
        // to a seek that used to go straight to the worker. A jump back
        // from logical EOF can also look forward from the old buffer. Use
        // the worker path so we clear EOF only if the seek succeeds.
        if let Some(target_pos) = target
            && state.file_request.is_none()
            && !matches!(pos, SeekFrom::End(_))
            && !self.at_http_end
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
                if state.stop {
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
            if target_pos >= state.tail_pos && target_pos <= state.head_pos {
                state.cur_pos = target_pos;
                self.shared.worker_cv.notify_one();
                return Ok(target_pos);
            }
        }

        // Only ask the worker for the length when we do not already know it.
        state.seek_req_id = state.seek_req_id.wrapping_add(1);
        let req_id = state.seek_req_id;
        state.seek_req = Some((req_id, target.map(SeekFrom::Start).unwrap_or(pos)));
        state.seek_res = None;
        self.shared.worker_cv.notify_one();

        // The worker may sit in a network read that has not returned: the
        // seek waits for bytes like a read does.
        while state.seek_req.is_some_and(|(id, _)| id == req_id) && !state.stop {
            if !state.starved {
                self.shared.set_starved(&mut state, true);
                continue;
            }
            if let Err(e) = self.shared.wait_for_io(&mut state) {
                state.seek_req = None;
                self.shared.set_starved(&mut state, false);
                return Err(e);
            }
        }
        self.shared.set_starved(&mut state, false);

        if state.stop {
            if state.seek_req.is_some_and(|(id, _)| id == req_id) {
                state.seek_req = None;
            }
            return Err(stopped_error());
        }

        match state.seek_res.take() {
            Some(Ok(new_pos)) => {
                self.at_http_end = false;
                Ok(new_pos)
            }
            Some(Err(e)) => Err(e),
            // Stopped before the worker got to it.
            None => Err(stopped_error()),
        }
    }
}

fn worker_loop(
    mut reader: Box<dyn ReadSeekSend>,
    shared: Arc<SharedRing>,
    retry_budget: Duration,
) {
    let mut failure_start: Option<std::time::Instant> = None;
    let mut backoff = Duration::from_millis(50);
    let mut temp_buf = vec![0u8; CHUNK_SIZE];
    let mut refilling = true;
    let mut needs_realign = false;

    let mut state = shared.state.lock();
    loop {
        if state.stop {
            break;
        }

        if state.first_byte_deadline.is_some_and(|end| Instant::now() >= end) {
            state.fatal_error = Some("first byte timed out".into());
            shared.consumer_cv.notify_all();
            break;
        }

        if let Some((req_id, seek_from)) = state.seek_req {
            // Seek with the ring unlocked so a stop never waits behind it.
            // The request stays posted until its result is in.
            let res = source_io(&mut state, || reader.seek(seek_from));
            if state.stop {
                break;
            }
            if state.seek_req.is_none_or(|(id, _)| id != req_id) {
                needs_realign = true;
                continue;
            }
            match res {
                Ok(new_pos) => {
                    state.tail_pos = new_pos;
                    state.head_pos = new_pos;
                    state.cur_pos = new_pos;
                    state.ring_start = 0;
                    state.file_request = state.file_request.map(|_| 0);
                    state.eof = false;
                    state.fatal_error = None;
                    failure_start = None;
                    backoff = Duration::from_millis(50);
                    refilling = true;
                    needs_realign = false;
                    state.seek_res = Some(Ok(new_pos));
                }
                Err(e) => {
                    // Underlying reader position may have moved or reset on
                    // failure; preserve the existing ring/cursor and realign
                    // back to `state.head_pos` before appending new bytes.
                    needs_realign = true;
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

        if state.fatal_error.is_some() {
            // Fatal error stands until a new user seek or stop; park cleanly
            // instead of spinning on failing reads or realigns.
            shared.worker_cv.wait(&mut state);
            continue;
        }

        if state.probing_file() && state.file_request == Some(0) {
            shared.worker_cv.wait(&mut state);
            continue;
        }
        // Reserve history even on the initial fill so that the first
        // refill can start after REFILL_HYSTERESIS bytes of progress.
        let keep = HISTORY as u64;
        let max_ahead = (state.capacity - HISTORY) as u64;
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
        let chunk = if state.probing_file() { state.file_request.unwrap() } else { CHUNK_SIZE };
        let read_amount = chunk.min(write_room);
        let ring_write_offset = ((state.ring_start as u64 + (state.head_pos - state.tail_pos))
            % state.capacity as u64) as usize;
        if read_amount == 0 {
            continue;
        }

        if needs_realign && state.seekable {
            let resume_pos = state.head_pos;
            let realign_res = source_io(&mut state, || reader.seek(SeekFrom::Start(resume_pos)));
            if state.stop {
                break;
            }
            if state.seek_req.is_some() {
                continue;
            }
            let err_msg = match realign_res {
                Ok(pos) if pos == resume_pos => {
                    // Do not reset `failure_start` or `backoff` here:
                    // `HttpSource::seek` only updates the offset without
                    // delivering bytes, so retry budget resets only once
                    // bytes arrive or a new user seek succeeds.
                    needs_realign = false;
                    None
                }
                Ok(other_pos) => Some(format!(
                    "realign seek landed at {other_pos}, expected {resume_pos}"
                )),
                Err(e) => Some(e.to_string()),
            };
            if let Some(msg) = err_msg {
                state.read_error_gen = state.read_error_gen.wrapping_add(1);
                shared.consumer_cv.notify_all();
                let is_suspended = state.suspended;
                if failure_start.is_none() {
                    failure_start = Some(std::time::Instant::now());
                }
                if !is_suspended && state.first_byte_deadline.is_none()
                    && failure_start.unwrap().elapsed() >= retry_budget
                {
                    state.fatal_error = Some(msg);
                    shared.consumer_cv.notify_all();
                } else {
                    let retry_in = backoff;
                    backoff = (backoff * 2).min(Duration::from_millis(1000));
                    shared.worker_cv.wait_for(&mut state, retry_in);
                }
            }
            continue;
        }

        let read_result = source_io(&mut state, || reader.read(&mut temp_buf[..read_amount]));
        if state.stop {
            break;
        }
        if let Some(end) = state.first_byte_deadline {
            if Instant::now() >= end {
                continue;
            }
            if matches!(read_result, Ok(n) if n > 0) {
                state.first_byte_deadline = None;
            }
        }
        if state.seek_req.is_some() {
            if state.seekable {
                needs_realign = true;
            }
            continue;
        }

        match read_result {
            Ok(0) => {
                state.eof = true;
                failure_start = None;
                backoff = Duration::from_millis(50);
                shared.consumer_cv.notify_all();
            }
            Ok(n) => {
                if let Some(request) = &mut state.file_request {
                    *request = 0;
                }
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
                if state.first_byte_deadline.is_some() && !transient_peer_read(&e) {
                    // HEAD succeeded, but the first range request failed permanently.
                    // Park with the original error, not a later deadline error.
                    state.first_byte_deadline = None;
                    state.fatal_error = Some(e.to_string());
                    continue;
                }
                if state.seekable {
                    needs_realign = true;
                }
                let is_suspended = state.suspended;
                if failure_start.is_none() {
                    failure_start = Some(std::time::Instant::now());
                }
                let elapsed = failure_start.unwrap().elapsed();
                if !is_suspended && state.first_byte_deadline.is_none() && elapsed >= retry_budget {
                    state.fatal_error = Some(e.to_string());
                    shared.consumer_cv.notify_all();
                } else {
                    let retry_in = backoff;
                    backoff = (backoff * 2).min(Duration::from_millis(1000));
                    // Back off before reconnecting; a stop or a seek ends the
                    // wait early. Next iteration realigns to `state.head_pos`
                    // before reading again.
                    shared.worker_cv.wait_for(&mut state, retry_in);
                }
            }
        }
    }
}

/// [`Read::read`] of a [`ByteSource`] of known size: copies from the block
/// the reader is in, or waits for its request.
fn read_blocks(
    shared: &SharedRing,
    state: &mut MutexGuard<'_, RingState>,
    buf: &mut [u8],
) -> std::io::Result<usize> {
    let result = loop {
        if state.stop {
            break Err(stopped_error());
        }
        let pos = state.cur_pos;
        let blocks = state.blocks.as_mut().expect("a block source");
        let index = pos / BLOCK_SIZE;
        let at = (pos % BLOCK_SIZE) as usize;
        let copied = blocks.map.get_mut(&index).filter(|block| at < block.data.len()).map(|block| {
            let n = buf.len().min(block.data.len() - at);
            buf[..n].copy_from_slice(&block.data[at..at + n]);
            n
        });
        if let Some(n) = copied {
            blocks.clock += 1;
            let used = blocks.clock;
            if let Some(block) = blocks.map.get_mut(&index) {
                block.used = used;
            }
            state.cur_pos = pos + n as u64;
            if state.cur_pos / BLOCK_SIZE != index {
                // The window ahead moved: room for another request.
                shared.worker_cv.notify_all();
            }
            break Ok(n);
        }
        let at_end = pos >= blocks.end();
        if let Some(err) = &state.fatal_error {
            break Err(std::io::Error::other(err.clone()));
        }
        if at_end {
            break Ok(0);
        }
        if !state.starved {
            shared.worker_cv.notify_all();
            shared.set_starved(state, true);
            continue;
        }
        shared.consumer_cv.wait_for(state, Duration::from_millis(100));
    };
    shared.set_starved(state, false);
    result
}

/// [`Seek::seek`] of a [`ByteSource`] of known size: moves the reader and
/// lets the fetchers request its block, keeping every block already read.
fn seek_blocks(
    shared: &SharedRing,
    state: &mut MutexGuard<'_, RingState>,
    pos: SeekFrom,
) -> std::io::Result<u64> {
    let size = state.blocks.as_ref().expect("a block source").size;
    let target = match pos {
        SeekFrom::Start(n) => i128::from(n),
        SeekFrom::Current(0) => return Ok(state.cur_pos),
        SeekFrom::Current(d) => i128::from(state.cur_pos) + i128::from(d),
        SeekFrom::End(d) => i128::from(size) + i128::from(d),
    };
    let target = u64::try_from(target).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "seek out of range of ByteSource")
    })?;
    // A seek is the reader's retry: a parked error clears, failed requests
    // go out again at once, and an early end is asked again, as the ring's
    // worker clears its EOF on a seek.
    state.fatal_error = None;
    let blocks = state.blocks.as_mut().expect("a block source");
    blocks.failures.clear();
    blocks.eof_at = None;
    state.cur_pos = target;
    shared.worker_cv.notify_all();
    Ok(target)
}

/// One of the [`BLOCK_FETCHERS`] threads requesting blocks of a
/// [`ByteSource`] of known size.
fn fetch_loop(source: Arc<dyn ByteSource>, shared: Arc<SharedRing>, retry_budget: Duration) {
    let mut buf = vec![0u8; CHUNK_SIZE];
    let mut state = shared.state.lock();
    loop {
        if state.stop {
            break;
        }
        let job = if state.suspended || state.fatal_error.is_some() {
            None
        } else {
            let cur_pos = state.cur_pos;
            state.blocks.as_mut().expect("a block source").start_fetch(cur_pos)
        };
        let Some((index, from, len)) = job else {
            // Nothing to request until a seek, the reader leaving its block,
            // a resume, a failure or a stop, which all notify; or, backing
            // off, until the failed request may go out again. Suspended or
            // failed for good, only a notify.
            let parked = state.suspended || state.fatal_error.is_some();
            let blocks = state.blocks.as_ref().expect("a block source");
            let retry = if parked { None } else { blocks.next_retry(Instant::now()) };
            match retry {
                Some(at) => {
                    shared.worker_cv.wait_until(&mut state, at);
                }
                None => shared.worker_cv.wait(&mut state),
            }
            #[cfg(test)]
            {
                state.blocks.as_mut().expect("a block source").wakeups += 1;
            }
            continue;
        };
        let got = MutexGuard::unlocked(&mut state, || source.read_at(from, &mut buf[..len]));
        if state.stop {
            break;
        }
        let suspended = state.suspended;
        let blocks = state.blocks.as_mut().expect("a block source");
        let got = got.map(|n| &buf[..n.min(len)]);
        let failed = got.is_err();
        if let Some(err) = blocks.finish_fetch(index, from, got, suspended, retry_budget) {
            state.fatal_error = Some(err);
        }
        if failed {
            // The others wait for the retry time, or park on a fatal error.
            shared.worker_cv.notify_all();
        }
        shared.consumer_cv.notify_all();
    }
}

/// Runs `call` on the underlying source with the ring unlocked, flagged as
/// in I/O so a dropping source knows not to wait for it.
fn source_io<T>(state: &mut MutexGuard<'_, RingState>, call: impl FnOnce() -> T) -> T {
    state.io = true;
    let out = MutexGuard::unlocked(state, call);
    state.io = false;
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
    http_read_config(HTTP_PER_READ_TIMEOUT)
}

fn http_read_config(per_read: Duration) -> oxideav_http::HttpConfig {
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
        // Some peer proxies flush the range headers only with the first piece.
        .timeout_recv_response(Some(per_read))
        .timeout_per_read(Some(per_read))
        .build()
}

// oxideav-http fixes the socket timeout when it opens a response. After the
// first payload, resume the immutable torrent at the next unread byte with
// the normal agent. Never give a seek or a reconnect another startup window.
enum PeerPhase {
    Waiting,
    Resume,
    Playing,
}

struct PeerHttp {
    http: oxideav_http::HttpSource,
    phase: PeerPhase,
    steady_read: Duration,
}

impl Seek for PeerHttp {
    fn seek(&mut self, from: SeekFrom) -> std::io::Result<u64> {
        self.http.seek(from)
    }
}

impl Read for PeerHttp {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if matches!(self.phase, PeerPhase::Resume) {
            let pos = self.http.stream_position()?;
            if pos == self.http.len() {
                return Ok(0);
            }
            let mut next = oxideav_http::HttpSource::open_with_config(
                self.http.request_uri(), &http_read_config(self.steady_read),
            ).map_err(|e| std::io::Error::other(e.to_string()))?;
            if next.len() != self.http.len() {
                return Err(std::io::Error::other("torrent size changed during playback"));
            }
            next.seek(SeekFrom::Start(pos))?;
            self.http = next;
            self.phase = PeerPhase::Playing;
        }
        let n = self.http.read(buf)?;
        if n > 0 && matches!(self.phase, PeerPhase::Waiting) {
            self.phase = PeerPhase::Resume;
        }
        Ok(n)
    }
}

/// Opens a URL (http, https with the `https` feature, or file) with
/// read-ahead ring buffering.
pub fn open_source(url: &str) -> std::io::Result<ReadAheadSource> {
    open_source_with(url, None)
}

pub fn open_source_with(
    url: &str,
    first_byte: Option<FirstByteTimeouts>,
) -> std::io::Result<ReadAheadSource> {
    open_source_for_player(url, first_byte, None)
}

fn transient_peer_open(error: &oxideav_core::error::Error) -> bool {
    match error {
        oxideav_core::error::Error::Other(message) => transient_peer_http(message),
        oxideav_core::error::Error::Io(e) => transient_peer_read(e),
        _ => false,
    }
}

fn transient_peer_read(error: &std::io::Error) -> bool {
    use std::io::ErrorKind::*;
    match error.kind() {
        TimedOut | WouldBlock | Interrupted | UnexpectedEof | BrokenPipe
        | ConnectionReset | ConnectionAborted => true,
        Other => transient_peer_http(&error.to_string()),
        _ => false,
    }
}

// The driver flattens HTTP errors into Other for both open-time probes
// and GETs issued by read(). Only the final status describes the failure.
fn transient_peer_http(message: &str) -> bool {
    if let Some((_, status)) = message.rsplit_once(": status ") {
        return matches!(status.split_whitespace().next(), Some("408" | "502" | "503" | "504"));
    }
    message.contains(": timeout: ")
        || message.ends_with(": connection failed")
        || message.contains(": io: Connection reset")
        || message.contains(": io: Connection aborted")
        || message.contains(": io: Broken pipe")
}

fn open_peer_http(
    url: &str,
    per_read: Duration,
    deadline: Instant,
    stopped: Option<Arc<AtomicBool>>,
) -> std::io::Result<oxideav_core::Result<oxideav_http::HttpSource>> {
    use std::sync::mpsc;
    // HEAD can fall back to a synchronous Range GET. Each has its own
    // transport timeout, so bound the entire exchange independently too.
    let (tx, rx) = mpsc::sync_channel(1);
    let url = url.to_owned();
    std::thread::Builder::new()
        .name("peartube-peer-open".into())
        .spawn(move || {
            let cfg = http_read_config(per_read);
            let mut backoff = Duration::from_millis(50);
            while Instant::now() < deadline {
                if stopped.as_ref().is_some_and(|flag| flag.load(Ordering::SeqCst)) {
                    break;
                }
                let result = oxideav_http::HttpSource::open_with_config(&url, &cfg);
                if !result.as_ref().is_err_and(transient_peer_open) {
                    return tx.send(result);
                }
                std::thread::sleep(backoff.min(deadline.saturating_duration_since(Instant::now())));
                backoff = (backoff * 2).min(Duration::from_secs(1));
            }
            Ok(())
        })?;
    match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(result) if Instant::now() < deadline => Ok(result),
        Err(mpsc::RecvTimeoutError::Disconnected) if Instant::now() < deadline => Err(stopped_error()),
        _ => Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "first byte timed out")),
    }
}

pub(crate) fn open_source_for_player(
    url: &str,
    first_byte: Option<FirstByteTimeouts>,
    stopped: Option<&Arc<AtomicBool>>,
) -> std::io::Result<ReadAheadSource> {
    if url.starts_with("http://") || url.starts_with("https://") {
        let (opened, deadline) = if let Some(t) = first_byte {
            let end = Instant::now() + t.total;
            let result = open_peer_http(url, t.per_read, end, stopped.cloned())?;
            if stopped.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
                return Err(stopped_error());
            }
            (result, Some(end))
        } else {
            (oxideav_http::HttpSource::open_with_config(url, &http_source_config()), None)
        };
        match opened {
            Ok(http) => {
                let len = http.len();
                let reader: Box<dyn ReadSeekSend> = if first_byte.is_some() {
                    Box::new(PeerHttp {
                        http,
                        phase: PeerPhase::Waiting,
                        steady_read: HTTP_PER_READ_TIMEOUT,
                    })
                } else {
                    Box::new(http)
                };
                let mut source = ReadAheadSource::new_inner(
                    reader, true, None, false, READ_RETRY_BUDGET, ReadPolicy::Stream(deadline),
                );
                source.http_len = Some(len);
                Ok(source)
            }
            Err(e) if should_try_streaming_http_fallback(url, &e) => {
                let (live, stop_hook) = StreamingHttpSource::open(url)?;
                Ok(ReadAheadSource::new_live(Box::new(live), stop_hook))
            }
            Err(e) => Err(std::io::Error::other(e.to_string())),
        }
    } else {
        let file = std::fs::File::open(url.strip_prefix("file://").unwrap_or(url))?;
        Ok(ReadAheadSource::new_file(Box::new(file)))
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

    fn sparse_file() -> (std::path::PathBuf, std::fs::File) {
        use std::sync::atomic::AtomicUsize;
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("source-{}-{n}.bin", std::process::id()));
        let file = std::fs::File::create_new(&path).unwrap();
        file.set_len(64 * 1024 * 1024).unwrap();
        (path, file)
    }

    fn local_bytes(file_uri: bool) -> ReadAheadSource {
        let (path, mut file) = sparse_file();
        file.write_all(b"head").unwrap();
        file.seek(SeekFrom::Start(16 * 1024 * 1024)).unwrap();
        file.write_all(b"jump").unwrap();
        drop(file);
        let prefix = if file_uri { "file://" } else { "" };
        let reader = open_source(&format!("{prefix}{}", path.display()));
        std::fs::remove_file(path).unwrap();
        reader.unwrap()
    }

    // An idle file worker waits indefinitely for demand. Stop the actual
    // source if a wake is lost, and join the watchdog even on a test panic.
    fn check_file(mut source: ReadAheadSource, check: impl FnOnce(&mut ReadAheadSource)) {
        let monitor = source.monitor();
        std::thread::scope(|scope| {
            let (done, wait) = mpsc::channel::<()>();
            scope.spawn(move || {
                if let Err(mpsc::RecvTimeoutError::Timeout) =
                    wait.recv_timeout(Duration::from_secs(5))
                {
                    monitor.stop();
                    panic!("file read or seek stalled for 5 seconds");
                }
            });
            check(&mut source);
            drop(done);
        });
    }

    #[test]
    fn local_file_reads_only_the_requested_prefix_after_open_and_seek() {
        check_file(local_bytes(true), |source| {
            for (pos, size, marker) in [
                (0, 96 * 1024, b"head"),
                (16 * 1024 * 1024, 160 * 1024, b"jump"),
            ] {
                if pos != 0 {
                    assert_eq!(source.seek(SeekFrom::Start(pos)).unwrap(), pos);
                }
                let mut prefix = vec![0; size];
                source.read_exact(&mut prefix).unwrap();
                assert_eq!(&prefix[..4], marker);
                let head = source.shared.state.lock().head_pos;
                assert_eq!(head - pos, size as u64, "file read beyond the requested prefix");
            }
        });
    }

    fn parked_file_head(source: &ReadAheadSource, min_head: u64) -> u64 {
        const MIB: u64 = 1024 * 1024;
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut state = source.shared.state.lock();
        // While filling, the worker only unlocks the ring with `io` set.
        while state.io || state.head_pos < min_head {
            assert!(Instant::now() < deadline, "file refill stalled at {}", state.head_pos);
            source.shared.consumer_cv.wait_until(&mut state, deadline);
        }
        let ahead = state.head_pos - state.cur_pos;
        assert!(ahead <= 24 * MIB, "file prefetched {ahead} bytes ahead of the reader");
        assert!(ahead >= 23 * MIB, "refill left only {ahead} bytes ahead of the reader");
        state.head_pos
    }

    #[test]
    fn local_file_bounds_prefetch_and_refills_before_the_window_runs_dry() {
        const MIB: u64 = 1024 * 1024;
        check_file(local_bytes(false), |source| {
            let mut block = vec![0; MIB as usize];
            source.read_exact(&mut block).unwrap();
            assert_eq!(&block[..4], b"head");
            let head = parked_file_head(source, 24 * MIB);
            source.read_exact(&mut block).unwrap();
            parked_file_head(source, head + MIB);
        });
    }

    #[test]
    fn file_serves_a_prefix_before_full_reads_at_open_and_after_seek() {
        struct Requests {
            pos: u64,
            seen: mpsc::Sender<(u64, usize)>,
        }

        impl Read for Requests {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let _ = self.seen.send((self.pos, buf.len()));
                buf.fill((self.pos >> 15) as u8);
                self.pos += buf.len() as u64;
                Ok(buf.len())
            }
        }

        impl Seek for Requests {
            fn seek(&mut self, from: SeekFrom) -> std::io::Result<u64> {
                let SeekFrom::Start(pos) = from else { panic!("absolute seek expected") };
                self.pos = pos;
                Ok(pos)
            }
        }

        let (seen, requests) = mpsc::channel();
        let source = ReadAheadSource::new_file(Box::new(Requests { pos: 0, seen }));
        check_file(source, |source| {
            let next = || requests.recv_timeout(Duration::from_secs(5)).unwrap();
            let mut buf = [0; 4096];
            let mut header_wait = Duration::ZERO;
            for target in [0, FORWARD_DRAIN_MAX / 2, (RING_CAPACITY + 3 * 32768) as u64] {
                if target != 0 {
                    let ring = Arc::downgrade(&source.shared);
                    source.monitor().on_starved(move |waiting| {
                        if waiting {
                            let shared = ring.upgrade().unwrap();
                            assert!(
                                shared.state.lock().forward_target.is_none(),
                                "file seek tried to drain"
                            );
                        }
                    });
                    assert_eq!(source.seek(SeekFrom::Start(target)).unwrap(), target);
                    // Reading without a hook keeps the lock until the reader
                    // waits, so the worker cannot fill the prefix beforehand.
                    drop(source.shared.on_starved.lock().take());
                }
                let start = Instant::now();
                source.read_exact(&mut buf).unwrap();
                header_wait += start.elapsed();
                let (pos, prefix) = next();
                assert_eq!(pos, target);
                assert!(prefix > buf.len() && prefix < CHUNK_SIZE);
                assert_eq!(buf, [(target >> 15) as u8; 4096]);
                if target > RING_CAPACITY as u64 {
                    let mut rest = vec![0; prefix - buf.len()];
                    source.read_exact(&mut rest).unwrap();
                    let mut index = vec![0; 3 * FILE_PREFIX];
                    source.read_exact(&mut index).unwrap();
                    assert_eq!(next(), (target + prefix as u64, index.len()));
                    assert!(index.iter().all(|&v| v == ((target + prefix as u64) >> 15) as u8));
                    let mut body = vec![0; CHUNK_SIZE];
                    source.read_exact(&mut body).unwrap();
                    let at = target + (prefix + index.len()) as u64;
                    assert_eq!(next(), (at, CHUNK_SIZE));
                    assert_eq!(next(), (at + CHUNK_SIZE as u64, CHUNK_SIZE));
                }
            }
            // Allow a scheduling delay, but not three 100 ms polling waits.
            assert!(
                header_wait < Duration::from_millis(200),
                "header reads took {header_wait:?}"
            );
        });
    }

    #[test]
    fn file_prefetch_is_bounded_and_rewind_survives_wraparound() {
        use std::sync::atomic::AtomicUsize;

        struct CountedFile(std::fs::File, Arc<AtomicUsize>);
        impl Read for CountedFile {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.1.fetch_add(1, Ordering::Relaxed);
                self.0.read(buf)
            }
        }
        impl Seek for CountedFile {
            fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
                self.0.seek(pos)
            }
        }

        const MIB: u64 = 1024 * 1024;
        let pos = 36 * MIB + 13;
        let back = pos - 8 * MIB;
        let outside = pos - 10 * MIB;
        let seam = 32 * MIB - 2;
        let (path, mut file) = sparse_file();
        std::fs::remove_file(path).unwrap();
        for (at, word) in [(outside, b"gone"), (back, b"back"), (seam, b"wrap"), (pos, b"here")] {
            file.seek(SeekFrom::Start(at)).unwrap();
            file.write_all(word).unwrap();
        }
        file.rewind().unwrap();
        let reads = Arc::new(AtomicUsize::new(0));
        let file = CountedFile(file, Arc::clone(&reads));
        check_file(ReadAheadSource::new_file(Box::new(file)), |source| {
            let mut sink = std::io::sink();
            assert_eq!(std::io::copy(&mut source.by_ref().take(pos), &mut sink).unwrap(), pos);
            parked_file_head(source, pos + 23 * MIB);
            let before = reads.load(Ordering::Relaxed);
            assert!(before > 0);

            // Rewind the full history and read across the physical end of the ring.
            let mut word = [0; 4];
            assert_eq!(source.seek(SeekFrom::Current(-8 * MIB as i64)).unwrap(), back);
            source.read_exact(&mut word).unwrap();
            assert_eq!(&word, b"back");
            source.seek(SeekFrom::Start(seam)).unwrap();
            source.read_exact(&mut word).unwrap();
            assert_eq!(&word, b"wrap");
            assert_eq!(reads.load(Ordering::Relaxed), before, "reread retained bytes");
            source.seek(SeekFrom::Start(pos)).unwrap();
            source.read_exact(&mut word).unwrap();
            assert_eq!(&word, b"here");

            let before = reads.load(Ordering::Relaxed);
            source.seek(SeekFrom::Start(outside)).unwrap();
            source.read_exact(&mut word).unwrap();
            assert_eq!(&word, b"gone");
            assert!(reads.load(Ordering::Relaxed) > before, "did not reread evicted bytes");
        });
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

    fn peer_request(socket: &TcpStream) -> String {
        let mut request = String::new();
        let mut reader = BufReader::new(socket);
        while !request.ends_with("\r\n\r\n") {
            assert_ne!(reader.read_line(&mut request).unwrap(), 0);
        }
        request
    }

    fn first_range_after_head(status: u16) -> std::io::Result<u8> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/movie", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut head, _) = listener.accept().unwrap();
            assert!(peer_request(&head).starts_with("HEAD "));
            head.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n").unwrap();
            drop(head);
            let (mut first, _) = listener.accept().unwrap();
            assert!(peer_request(&first).to_ascii_lowercase().contains("range: bytes=0-"));
            write!(first, "HTTP/1.1 {status} Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            drop(first);
            if status == 503 {
                let (mut next, _) = listener.accept().unwrap();
                assert!(peer_request(&next).to_ascii_lowercase().contains("range: bytes=0-"));
                next.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/1\r\nContent-Length: 1\r\nConnection: close\r\n\r\nA").unwrap();
            }
            listener
        });
        let mut source = open_source_with(&url, Some(FirstByteTimeouts {
            per_read: Duration::from_millis(150),
            total: Duration::from_secs(1),
        })).unwrap();
        let mut byte = [0];
        let result = source.read_exact(&mut byte).map(|_| byte[0]);
        if status == 503 {
            assert!(result.is_ok(), "transient first GET did not recover: {result:?}");
        }
        let listener = server.join().unwrap();
        listener.set_nonblocking(true).unwrap();
        assert!(matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
            "unexpected extra GET after HTTP {status}: {result:?}");
        result
    }

    #[test]
    fn http_end_query_does_not_restart_a_failed_range() {
        struct BrokenRange(mpsc::Receiver<()>);
        impl Read for BrokenRange {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                let _ = self.0.recv_timeout(Duration::from_secs(2));
                Err(std::io::ErrorKind::ConnectionReset.into())
            }
        }
        impl Seek for BrokenRange {
            fn seek(&mut self, _: SeekFrom) -> std::io::Result<u64> {
                Err(std::io::Error::other("range restart refused"))
            }
        }
        let (gate, start) = mpsc::channel();
        let mut src = ReadAheadSource::with_retry_budget(Box::new(BrokenRange(start)), Duration::ZERO);
        src.http_len = Some(42);
        assert_eq!(src.seek(SeekFrom::End(0)).unwrap(), 42);
        drop(gate);
        wait_for_fatal_error(&src.shared, Duration::from_secs(2));
        assert_eq!(src.stream_position().unwrap(), 42);
        // A position query is local. Only a real seek tries to reconnect.
        for pos in [SeekFrom::End(0), SeekFrom::Start(42), SeekFrom::Start(1)] {
            assert_eq!(src.seek(pos).unwrap_err().to_string(), "range restart refused");
            assert_eq!(src.stream_position().unwrap(), 42);
        }
    }

    #[test]
    fn http_length_probe_preserves_buffered_bytes_without_starvation() {
        for timeouts in [None, Some(FirstByteTimeouts {
            per_read: Duration::from_secs(1),
            total: Duration::from_secs(3),
        })] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/bytes", listener.local_addr().unwrap());
            let server = std::thread::spawn(move || {
                let (mut head, _) = listener.accept().unwrap();
                assert!(peer_request(&head).starts_with("HEAD "));
                head.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n").unwrap();
                drop(head);
                let (mut get, _) = listener.accept().unwrap();
                assert!(peer_request(&get).to_ascii_lowercase().contains("range: bytes=0-"));
                get.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-9/10\r\nContent-Length: 10\r\nConnection: close\r\n\r\n0123456789").unwrap();
                listener
            });
            let mut src = open_source_with(&url, timeouts).unwrap();
            let mut bytes = [0; 10];
            src.read_exact(&mut bytes).unwrap();
            assert_eq!(&bytes, b"0123456789");
            let listener = server.join().unwrap();
            src.seek(SeekFrom::Start(3)).unwrap();
            let (tx, rx) = mpsc::channel();
            src.monitor().on_starved(move |waiting| tx.send(waiting).unwrap());
            assert_eq!(src.seek(SeekFrom::End(0)).unwrap(), 10);
            assert_eq!(src.read(&mut bytes).unwrap(), 0);
            assert!(src.seek(SeekFrom::End(1)).is_err());
            assert!(src.seek(SeekFrom::Current(-11)).is_err());
            assert_eq!(src.stream_position().unwrap(), 10);
            assert_eq!(src.seek(SeekFrom::Current(-3)).unwrap(), 7);
            assert!(rx.try_recv().is_err(), "length probe reported starvation despite buffered bytes");
            src.read_exact(&mut bytes[..3]).unwrap();
            assert_eq!(&bytes[..3], b"789");
            src.seek(SeekFrom::Start(10)).unwrap();
            src.seek(SeekFrom::Start(3)).unwrap();
            src.read_exact(&mut bytes[..3]).unwrap();
            assert_eq!(&bytes[..3], b"345");
            listener.set_nonblocking(true).unwrap();
            assert!(matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock));
            src.seek(SeekFrom::End(0)).unwrap();
            src.monitor().stop();
            assert!(src.read(&mut bytes).is_err());
            for pos in [SeekFrom::Current(0), SeekFrom::End(-11), SeekFrom::Start(0)] {
                assert_eq!(src.seek(pos).unwrap_err().to_string(), stopped_error().to_string());
            }
        }
    }

    fn read_after_http_length_probe(target: u64) {
        const PREFIX: usize = 1024 * 1024;
        let len = target + 4;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (release, hold) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut head, _) = listener.accept().unwrap();
            assert!(peer_request(&head).starts_with("HEAD "));
            write!(head, "HTTP/1.1 200 OK\r\nContent-Length: {len}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n").unwrap();
            drop(head);

            let (mut first, _) = listener.accept().unwrap();
            assert!(peer_request(&first).to_ascii_lowercase().contains("range: bytes=0-"));
            write!(first, "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-{}/{len}\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n", len - 1).unwrap();
            first.write_all(&vec![0; PREFIX]).unwrap();
            // Hold the body at the prefix until the seek is waiting. A short
            // forward drain can now get the marker from this response. A
            // worker seek can discard it and request the new range instead.
            hold.recv_timeout(Duration::from_secs(5)).unwrap();
            let mut next = vec![0; 32 * 1024];
            if target == (PREFIX + next.len()) as u64 {
                next.extend_from_slice(b"next");
            }
            // The worker can close the old response as soon as its blocked
            // read returns, before we finish writing the superseded range.
            if let Err(err) = first.write_all(&next) {
                use std::io::ErrorKind;
                assert!(
                    matches!(err.kind(), ErrorKind::BrokenPipe | ErrorKind::ConnectionReset),
                    "unexpected first response error: {err}"
                );
            }
            drop(first);

            let (mut range, _) = listener.accept().unwrap();
            if range.peek(&mut [0]).unwrap() != 0 {
                assert!(peer_request(&range).to_ascii_lowercase().contains(&format!("range: bytes={target}-")));
                write!(range, "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {target}-{}/{len}\r\nContent-Length: 4\r\nConnection: close\r\n\r\nnext", len - 1).unwrap();
            }
        });

        let mut src = open_source(&format!("http://{addr}/bytes")).unwrap();
        src.read_exact(&mut vec![0; PREFIX]).unwrap();
        assert_eq!(src.seek(SeekFrom::End(0)).unwrap(), len);
        assert_eq!(src.read(&mut [0]).unwrap(), 0);
        src.monitor().on_starved(move |waiting| {
            if waiting {
                let _ = release.send(());
            }
        });
        assert_eq!(src.seek(SeekFrom::Start(target)).unwrap(), target);
        let mut bytes = [0; 4];
        let read = src.read_exact(&mut bytes);
        // Wake accept if the first response was sufficient.
        drop(TcpStream::connect(addr));
        server.join().unwrap();
        assert!(read.is_ok(), "read at {target} after length probe: {read:?}");
        assert_eq!(&bytes, b"next");
    }

    #[test]
    fn http_length_probe_then_worker_seek_reads_new_range() {
        read_after_http_length_probe(95 * 1024 * 1024 + 77);
    }

    #[test]
    fn http_length_probe_then_short_forward_seek_reads_past_prefix() {
        read_after_http_length_probe(1024 * 1024 + 32 * 1024);
    }

    #[test]
    fn peer_wait_surfaces_first_get_forbidden_without_retry() {
        let err = first_range_after_head(403).unwrap_err();
        assert!(err.to_string().contains("bytes=0-: status 403"), "{err}");
    }

    #[test]
    fn peer_wait_surfaces_first_get_not_found_without_retry() {
        let err = first_range_after_head(404).unwrap_err();
        assert!(err.to_string().contains("bytes=0-: status 404"), "{err}");
    }

    #[test]
    fn peer_wait_retries_first_get_service_unavailable() {
        assert_eq!(first_range_after_head(503).unwrap(), b'A');
    }

    #[test]
    fn peer_wait_preserves_permanent_probe_errors() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/movie", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for status in [405, 404] {
                let (mut socket, _) = listener.accept().unwrap();
                let request = peer_request(&socket);
                assert!(request.starts_with(if status == 405 { "HEAD " } else { "GET " }));
                write!(socket, "HTTP/1.1 {status} Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            }
        });
        let result = open_source_with(&url, Some(FirstByteTimeouts {
            per_read: Duration::from_millis(150),
            total: Duration::from_secs(2),
        }));
        let err = result.err().expect("a missing torrent must fail at open");
        assert!(err.to_string().contains("status 404"), "{err}");
        server.join().unwrap();
    }

    #[test]
    fn peer_wait_bounds_stalled_probe_and_stops_before_retrying() {
        for cancel in [false, true] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/movie", listener.local_addr().unwrap());
            let stopped = Arc::new(AtomicBool::new(false));
            let flag = Arc::clone(&stopped);
            let (release, hold) = mpsc::channel::<()>();
            let server = std::thread::spawn(move || {
                let (mut head, _) = listener.accept().unwrap();
                assert!(peer_request(&head).starts_with("HEAD "));
                head.write_all(b"HTTP/1.1 501 Unsupported\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                drop(head);
                let (get, _) = listener.accept().unwrap();
                assert!(peer_request(&get).starts_with("GET "));
                if cancel {
                    flag.store(true, Ordering::SeqCst);
                }
                hold.recv_timeout(Duration::from_secs(3)).unwrap();
                listener.set_nonblocking(true).unwrap();
                assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
            });
            let policy = if cancel {
                FirstByteTimeouts { per_read: Duration::from_millis(150), total: Duration::from_secs(2) }
            } else {
                FirstByteTimeouts { per_read: Duration::from_secs(2), total: Duration::from_millis(250) }
            };
            let err = open_source_for_player(&url, Some(policy), Some(&stopped))
                .err().expect("an unanswered probe cannot yield a source");
            if cancel {
                assert!(err.to_string().contains("source stopped"), "{err}");
            } else {
                assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
            }
            release.send(()).unwrap();
            server.join().unwrap();
        }
    }

    #[test]
    fn peer_wait_retries_delayed_range_headers_after_unsupported_head() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/movie", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            // Hold each probe open without headers until the client retries.
            let mut stalled = Vec::new();
            for status in [405, 501, 405] {
                let (mut head, _) = listener.accept().unwrap();
                assert!(peer_request(&head).starts_with("HEAD "));
                write!(head, "HTTP/1.1 {status} Unsupported\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                drop(head);
                let (mut get, _) = listener.accept().unwrap();
                let request = peer_request(&get);
                assert!(request.starts_with("GET "));
                assert!(request.to_ascii_lowercase().contains("range: bytes=0-"));
                if stalled.len() < 2 {
                    stalled.push(get);
                } else {
                    get.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/1\r\nContent-Length: 1\r\nConnection: close\r\n\r\nA").unwrap();
                }
            }
        });
        let result = open_source_with(&url, Some(FirstByteTimeouts {
            per_read: Duration::from_millis(150),
            total: Duration::from_secs(3),
        }));
        assert!(result.is_ok(), "first late range probe ended the peer wait: {:?}", result.err());
        let mut byte = [0];
        result.unwrap().read_exact(&mut byte).unwrap();
        assert_eq!(byte, [b'A']);
        server.join().unwrap();
    }

    #[test]
    fn peer_wait_expires_during_a_blocked_first_read() {
        blocked_first_payload(|source| source.read(&mut [0]).unwrap_err());
    }

    #[test]
    fn peer_wait_length_check_cannot_replace_the_first_payload() {
        blocked_first_payload(|source| source.seek(SeekFrom::End(0)).unwrap_err());
    }

    fn blocked_first_payload(call: impl FnOnce(&mut ReadAheadSource) -> std::io::Error) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/movie", listener.local_addr().unwrap());
        let (request, pending) = mpsc::channel();
        let (release, hold) = mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().unwrap();
                if peer_request(&socket).starts_with("HEAD ") {
                    socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n").unwrap();
                } else {
                    socket.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-1/2\r\nContent-Length: 2\r\nConnection: close\r\n\r\n").unwrap();
                    request.send(()).unwrap();
                    hold.recv_timeout(Duration::from_secs(3)).unwrap();
                }
            }
        });
        let mut source = open_source_with(&url, Some(FirstByteTimeouts {
            per_read: Duration::from_secs(2),
            total: Duration::from_millis(250),
        })).unwrap();
        pending.recv_timeout(Duration::from_secs(2)).unwrap();
        let err = call(&mut source);
        assert!(err.to_string().contains("first byte timed out"));
        release.send(()).unwrap();
        server.join().unwrap();
    }

    #[test]
    fn peer_wait_retries_only_until_first_payload() {
        struct Flaky(u8);
        impl Seek for Flaky {
            fn seek(&mut self, from: SeekFrom) -> std::io::Result<u64> {
                let SeekFrom::Start(pos) = from else { unreachable!() };
                Ok(pos)
            }
        }
        impl Read for Flaky {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.0 += 1;
                match self.0 {
                    1 => Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "still looking for peers")),
                    2 => {
                        buf[0] = 42;
                        Ok(1)
                    }
                    3 => Err(std::io::Error::other("stalled after progress")),
                    _ => Ok(0),
                }
            }
        }
        let mut source = ReadAheadSource::new_inner(
            Box::new(Flaky(0)), true, None, false, Duration::ZERO,
            ReadPolicy::Stream(Some(Instant::now() + Duration::from_secs(5))),
        );
        let mut byte = [0];
        source.read_exact(&mut byte).unwrap();
        assert_eq!(byte, [42]);
        assert_eq!(source.read(&mut byte).unwrap_err().to_string(), "stalled after progress");
    }

    #[test]
    fn peer_wait_switches_socket_timeout_and_resumes_at_first_unread_byte() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/movie", listener.local_addr().unwrap());
        let (release, hold) = mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            for step in 0..4 {
                let (mut socket, _) = listener.accept().unwrap();
                let request = peer_request(&socket);
                if step % 2 == 0 {
                    assert!(request.starts_with("HEAD"));
                    socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n").unwrap();
                } else if step == 1 {
                    socket.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-1/2\r\nContent-Length: 2\r\nConnection: close\r\n\r\n").unwrap();
                    std::thread::sleep(Duration::from_millis(250));
                    socket.write_all(b"A").unwrap();
                } else {
                    assert!(request.to_ascii_lowercase().contains("range: bytes=1-"));
                    socket.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 1-1/2\r\nContent-Length: 1\r\nConnection: close\r\n\r\n").unwrap();
                    hold.recv_timeout(Duration::from_secs(3)).unwrap();
                }
            }
        });
        let policy = FirstByteTimeouts::BITTORRENT;
        let mut reader = PeerHttp {
            http: oxideav_http::HttpSource::open_with_config(&url, &http_read_config(policy.per_read)).unwrap(),
            phase: PeerPhase::Waiting,
            steady_read: Duration::from_millis(100),
        };
        let mut byte = [0];
        reader.read_exact(&mut byte).unwrap();
        assert_eq!(byte, [b'A']);
        let err = reader.read(&mut byte).unwrap_err();
        assert!(err.to_string().contains("timeout") || err.kind() == std::io::ErrorKind::TimedOut, "{err}");
        release.send(()).unwrap();
        server.join().unwrap();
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

    /// A file of known size whose every request waits `latency`, as one
    /// over a network does.
    struct LatencyByteSource {
        data: Vec<u8>,
        latency: Duration,
    }

    impl ByteSource for LatencyByteSource {
        fn size(&self) -> Option<u64> {
            Some(self.data.len() as u64)
        }

        fn concurrent_reads(&self) -> bool {
            true
        }

        fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
            std::thread::sleep(self.latency);
            let start = (offset as usize).min(self.data.len());
            let n = buf.len().min(self.data.len() - start);
            buf[..n].copy_from_slice(&self.data[start..start + n]);
            Ok(n)
        }
    }

    #[test]
    fn byte_source_open_at_end_index_and_seek_cost_two_round_trips() {
        const LATENCY: Duration = Duration::from_millis(100);
        let data: Vec<u8> = (0..8 * 1024 * 1024u32).map(|i| (i % 251) as u8).collect();
        let mut ra = ReadAheadSource::from_byte_source(Arc::new(LatencyByteSource {
            data: data.clone(),
            latency: LATENCY,
        }));
        let mut check = |from: SeekFrom, len: usize| {
            let at = ra.seek(from).unwrap() as usize;
            let mut got = vec![0u8; len];
            ra.read_exact(&mut got).unwrap();
            assert!(got == data[at..at + len], "wrong bytes at {at}");
        };
        let t0 = Instant::now();
        // Opening an MP4 with `moov` at the end: probe the head, rewind,
        // read the index at the end, go back to the first frames.
        check(SeekFrom::Start(0), 256 * 1024);
        check(SeekFrom::Start(0), 64);
        check(SeekFrom::End(-200 * 1024), 200 * 1024);
        check(SeekFrom::Start(64), 64 * 1024);
        // A seek elsewhere does not wait behind the read-ahead.
        check(SeekFrom::Start(5 * 1024 * 1024), 4096);
        let elapsed = t0.elapsed();
        // One round trip for the head (the tail comes with it), one for the
        // seek. Serial requests that drop the read-ahead on every jump take
        // five or more.
        assert!(
            elapsed < 4 * LATENCY,
            "took {elapsed:?}, {:.1} round trips",
            elapsed.as_secs_f64() / LATENCY.as_secs_f64()
        );
    }

    /// The byte at `offset` of a [`TestSource`].
    fn pattern(offset: u64) -> u8 {
        (offset.wrapping_mul(2_654_435_761) >> 7) as u8
    }

    /// A file of known size made of [`pattern`] bytes, without storing them,
    /// that counts and logs its requests.
    struct TestSource {
        size: u64,
        latency: Duration,
        /// Bytes from here on read as `Ok(0)`, as from a peer that has not
        /// received them yet.
        visible: std::sync::atomic::AtomicU64,
        /// The most bytes one request returns.
        max_read: usize,
        fail_block: Option<u64>,
        concurrent: bool,
        calls: std::sync::atomic::AtomicUsize,
        fail_calls: std::sync::atomic::AtomicUsize,
        inflight: std::sync::atomic::AtomicUsize,
        max_inflight: std::sync::atomic::AtomicUsize,
        offsets: Mutex<Vec<u64>>,
    }

    impl TestSource {
        fn new(size: u64) -> Self {
            TestSource {
                size,
                latency: Duration::ZERO,
                visible: size.into(),
                max_read: usize::MAX,
                fail_block: None,
                concurrent: false,
                calls: Default::default(),
                fail_calls: Default::default(),
                inflight: Default::default(),
                max_inflight: Default::default(),
                offsets: Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl ByteSource for TestSource {
        fn size(&self) -> Option<u64> {
            Some(self.size)
        }

        fn concurrent_reads(&self) -> bool {
            self.concurrent
        }

        fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
            use std::sync::atomic::Ordering::SeqCst;
            self.calls.fetch_add(1, SeqCst);
            self.offsets.lock().push(offset);
            let now = self.inflight.fetch_add(1, SeqCst) + 1;
            self.max_inflight.fetch_max(now, SeqCst);
            std::thread::sleep(self.latency);
            self.inflight.fetch_sub(1, SeqCst);
            if self.fail_block == Some(offset / BLOCK_SIZE) {
                self.fail_calls.fetch_add(1, SeqCst);
                return Err(std::io::Error::other("test source: block unavailable"));
            }
            let end = self.visible.load(SeqCst).min(self.size);
            let n = (buf.len() as u64).min(end.saturating_sub(offset)).min(self.max_read as u64) as usize;
            for (i, b) in buf[..n].iter_mut().enumerate() {
                *b = pattern(offset + i as u64);
            }
            Ok(n)
        }
    }

    fn assert_pattern(at: u64, got: &[u8]) {
        if let Some(i) = (0..got.len()).find(|&i| got[i] != pattern(at + i as u64)) {
            panic!("wrong byte at {}", at + i as u64);
        }
    }

    /// Runs `f` on its own thread and fails the test if it takes longer
    /// than `limit`, instead of hanging the suite.
    fn within<T: Send + 'static>(limit: Duration, f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(limit).expect("did not finish in time")
    }

    #[test]
    fn byte_source_seek_asks_again_past_an_early_end() {
        let size = 3 * BLOCK_SIZE + 1000;
        let early = BLOCK_SIZE + 123;
        let src = Arc::new(TestSource {
            visible: early.into(),
            ..TestSource::new(size)
        });
        let src2 = Arc::clone(&src);
        within(Duration::from_secs(20), move || {
            let mut ra = ReadAheadSource::from_byte_source(Arc::clone(&src2) as Arc<dyn ByteSource>);
            let mut got = Vec::new();
            ra.read_to_end(&mut got).unwrap();
            assert_eq!(got.len() as u64, early, "an early Ok(0) ends the stream");
            assert_pattern(0, &got);
            let calls = src2.calls();
            std::thread::sleep(Duration::from_millis(100));
            assert_eq!(src2.calls(), calls, "requests at an early end");
            assert_eq!(ra.read(&mut [0u8; 16]).unwrap(), 0);

            // The source receives the rest; a seek asks again.
            src2.visible.store(size, Ordering::SeqCst);
            assert_eq!(ra.seek(SeekFrom::Start(early)).unwrap(), early);
            let mut rest = Vec::new();
            ra.read_to_end(&mut rest).unwrap();
            assert_eq!(rest.len() as u64, size - early);
            assert_pattern(early, &rest);
        });
    }

    fn fetcher_wakeups(ra: &ReadAheadSource) -> u64 {
        ra.shared.state.lock().blocks.as_ref().expect("a block source").wakeups
    }

    #[test]
    fn byte_source_fetchers_sleep_while_backing_off_failed_or_suspended() {
        // One block, so every request after the first is a retry of it.
        let src = Arc::new(TestSource {
            fail_block: Some(0),
            concurrent: true,
            ..TestSource::new(BLOCK_SIZE)
        });
        let mut ra = ReadAheadSource::from_byte_source_inner(
            Arc::clone(&src) as Arc<dyn ByteSource>,
            Duration::from_millis(300),
        );
        // Backing off: a retry wakes each fetch thread about twice (its
        // timer, the failure's notify).
        std::thread::sleep(Duration::from_millis(250));
        let (wakeups, calls) = (fetcher_wakeups(&ra), src.calls());
        assert!(
            wakeups <= 8 * (calls as u64 + 1),
            "{wakeups} wakeups for {calls} requests while backing off"
        );

        // Failed for good: the fetch threads park until a seek.
        let err = ra.read(&mut [0u8; 16]).unwrap_err();
        assert!(err.to_string().contains("block unavailable"), "{err}");
        std::thread::sleep(Duration::from_millis(100));
        let (wakeups, calls) = (fetcher_wakeups(&ra), src.calls());
        std::thread::sleep(Duration::from_millis(500));
        assert!(fetcher_wakeups(&ra) - wakeups <= 2, "fetch threads woke after a fatal error");
        assert_eq!(src.calls(), calls, "requests after a fatal error");

        // Suspended: they park until resumed.
        let monitor = ra.monitor();
        ra.seek(SeekFrom::Start(0)).unwrap();
        monitor.suspend();
        std::thread::sleep(Duration::from_millis(100));
        let (wakeups, calls) = (fetcher_wakeups(&ra), src.calls());
        std::thread::sleep(Duration::from_millis(500));
        assert!(fetcher_wakeups(&ra) - wakeups <= 2, "fetch threads woke while suspended");
        assert_eq!(src.calls(), calls, "requests while suspended");
        monitor.resume();
    }

    #[test]
    fn byte_source_failing_block_surfaces_within_its_budget_while_others_arrive() {
        const BUDGET: Duration = Duration::from_millis(300);
        // The reader's block fails; the 127 others arrive every 20 ms, for
        // longer than the budget.
        let src = Arc::new(TestSource {
            latency: Duration::from_millis(20),
            fail_block: Some(0),
            concurrent: true,
            ..TestSource::new(128 * BLOCK_SIZE)
        });
        let source = Arc::clone(&src) as Arc<dyn ByteSource>;
        let (failed, took) = within(Duration::from_secs(20), move || {
            let mut ra = ReadAheadSource::from_byte_source_inner(source, BUDGET);
            let t0 = Instant::now();
            let got = ra.read(&mut [0u8; 16]);
            (got.is_err(), t0.elapsed())
        });
        assert!(failed, "a block that keeps failing surfaces an error");
        // Retries at 0, 70, 190 and 410 ms: the error surfaces near 430 ms.
        assert!(took < BUDGET * 4, "error after {took:?}, budget {BUDGET:?}");
        let tries = src.fail_calls.load(Ordering::SeqCst);
        assert!(tries <= 8, "{tries} requests for the failing block: its backoff restarted");
    }

    #[test]
    fn byte_source_requests_the_last_block_with_the_first() {
        let src = Arc::new(TestSource {
            latency: Duration::from_millis(50),
            concurrent: true,
            ..TestSource::new(40 * BLOCK_SIZE + 100)
        });
        let mut ra = ReadAheadSource::from_byte_source(Arc::clone(&src) as Arc<dyn ByteSource>);
        let mut head = [0u8; 16];
        ra.read_exact(&mut head).unwrap();
        assert_pattern(0, &head);
        let asked = src.offsets.lock().clone();
        assert!(
            asked.contains(&(40 * BLOCK_SIZE)),
            "the last block was not requested with the first: {asked:?}"
        );
    }

    #[test]
    fn byte_source_keeps_at_most_max_blocks() {
        let size = (MAX_BLOCKS as u64 + 16) * BLOCK_SIZE + 77;
        let src = Arc::new(TestSource::new(size));
        let mut ra = ReadAheadSource::from_byte_source(Arc::clone(&src) as Arc<dyn ByteSource>);
        let mut buf = vec![0u8; 256 * 1024];
        let (mut at, mut most) = (0u64, 0usize);
        loop {
            let n = ra.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            assert_pattern(at, &buf[..n]);
            at += n as u64;
            most = most.max(ra.shared.state.lock().blocks.as_ref().unwrap().map.len());
        }
        assert_eq!(at, size);
        // Only the reader's block and the next may go over the budget.
        assert!(most <= MAX_BLOCKS + 2, "{most} blocks kept, budget {MAX_BLOCKS}");
        // The blocks just behind the reader stay.
        let calls = src.calls();
        ra.seek(SeekFrom::End(-(KEEP_BLOCKS as i64 / 2) * BLOCK_SIZE as i64)).unwrap();
        ra.read_exact(&mut buf).unwrap();
        assert_eq!(src.calls(), calls, "a seek back within the kept window made a request");
    }

    #[test]
    fn byte_source_short_reads_resume_where_they_stopped() {
        let src = Arc::new(TestSource {
            max_read: 100_003,
            ..TestSource::new(6 * BLOCK_SIZE)
        });
        let mut ra = ReadAheadSource::from_byte_source(Arc::clone(&src) as Arc<dyn ByteSource>);
        for at in [1000, 4 * BLOCK_SIZE + 99_999] {
            ra.seek(SeekFrom::Start(at)).unwrap();
            let mut got = vec![0u8; BLOCK_SIZE as usize + 12_345];
            ra.read_exact(&mut got).unwrap();
            assert_pattern(at, &got);
        }
    }

    #[test]
    fn byte_source_reads_ahead_one_request_at_a_time() {
        let src = Arc::new(TestSource {
            latency: Duration::from_millis(30),
            concurrent: true,
            ..TestSource::new(32 * BLOCK_SIZE)
        });
        let mut ra = ReadAheadSource::from_byte_source(Arc::clone(&src) as Arc<dyn ByteSource>);
        ra.read_exact(&mut [0u8; 16]).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        drop(ra);
        // The reader's block, the next, and one read ahead.
        let most = src.max_inflight.load(Ordering::SeqCst);
        assert!(most <= 3, "{most} requests in flight at once");
    }

    #[test]
    fn byte_source_reads_one_at_a_time_unless_the_source_allows_more() {
        for concurrent in [false, true] {
            let src = Arc::new(TestSource {
                latency: Duration::from_millis(20),
                concurrent,
                ..TestSource::new(16 * BLOCK_SIZE)
            });
            let mut ra = ReadAheadSource::from_byte_source(Arc::clone(&src) as Arc<dyn ByteSource>);
            let mut buf = [0u8; 4096];
            for at in [0, 9 * BLOCK_SIZE + 7, 3 * BLOCK_SIZE, 16 * BLOCK_SIZE - 4096] {
                ra.seek(SeekFrom::Start(at)).unwrap();
                ra.read_exact(&mut buf).unwrap();
                assert_pattern(at, &buf);
            }
            drop(ra);
            let most = src.max_inflight.load(Ordering::SeqCst);
            if concurrent {
                assert!(most > 1, "a source that allows it gets requests in parallel");
            } else {
                assert_eq!(most, 1, "read_at ran on several threads at once");
            }
        }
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
    fn failed_seek_preserves_in_ring_cursor_and_realigns_before_appending() {
        use std::sync::atomic::{AtomicBool, Ordering};

        // Every 4-byte word encodes its exact byte offset so any byte-zero
        // append or cursor mismatch fails immediately.
        let total = 256 * 1024usize;
        let mut payload = Vec::with_capacity(total);
        for off in (0..total).step_by(4) {
            payload.extend_from_slice(&(off as u32).to_le_bytes());
        }

        struct SeekErrorReader {
            data: Vec<u8>,
            pos: usize,
            initial_cap: usize,
            release_reads: Arc<AtomicBool>,
            fail_target_seek: bool,
            fail_first_realign: bool,
            realign_seeks: Arc<Mutex<Vec<u64>>>,
            read_while_misaligned: Arc<AtomicBool>,
            misaligned: bool,
        }

        impl Read for SeekErrorReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.misaligned {
                    self.read_while_misaligned.store(true, Ordering::SeqCst);
                }
                if !self.release_reads.load(Ordering::Acquire) && self.pos >= self.initial_cap {
                    std::thread::sleep(Duration::from_millis(5));
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::WouldBlock,
                        "gated",
                    ));
                }
                let limit = if self.release_reads.load(Ordering::Acquire) {
                    self.data.len()
                } else {
                    self.initial_cap
                };
                if self.pos >= limit {
                    return Ok(0);
                }
                let n = buf.len().min(limit - self.pos).min(16 * 1024);
                buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
                self.pos += n;
                Ok(n)
            }
        }

        impl Seek for SeekErrorReader {
            fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
                let target = match pos {
                    SeekFrom::Start(n) => n,
                    SeekFrom::Current(d) => self.pos.saturating_add_signed(d as isize) as u64,
                    SeekFrom::End(d) => self.data.len().saturating_add_signed(d as isize) as u64,
                };
                if target == 192 * 1024 && self.fail_target_seek {
                    self.fail_target_seek = false;
                    // Simulate a failed reconnect resetting the underlying reader to byte 0.
                    self.pos = 0;
                    self.misaligned = true;
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::ConnectionReset,
                        "simulated seek failure",
                    ));
                }
                if self.misaligned {
                    self.realign_seeks.lock().push(target);
                    if self.fail_first_realign {
                        self.fail_first_realign = false;
                        // Keep underlying cursor stuck at byte 0 on failed realign.
                        self.pos = 0;
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::ConnectionReset,
                            "simulated realign failure",
                        ));
                    }
                    self.misaligned = false;
                }
                self.pos = (target as usize).min(self.data.len());
                Ok(self.pos as u64)
            }
        }

        let release_reads = Arc::new(AtomicBool::new(false));
        let realign_seeks = Arc::new(Mutex::new(Vec::new()));
        let read_while_misaligned = Arc::new(AtomicBool::new(false));
        let initial_cap = 64 * 1024usize;
        let reader = SeekErrorReader {
            data: payload.clone(),
            pos: 0,
            initial_cap,
            release_reads: Arc::clone(&release_reads),
            fail_target_seek: true,
            fail_first_realign: true,
            realign_seeks: Arc::clone(&realign_seeks),
            read_while_misaligned: Arc::clone(&read_while_misaligned),
            misaligned: false,
        };

        let mut source = ReadAheadSource::new(Box::new(reader));
        let shared = Arc::clone(&source.shared);

        // Wait until the ring holds 0..64 KiB, then read 32 KiB.
        let deadline = Instant::now() + Duration::from_secs(5);
        while shared.state.lock().head_pos < initial_cap as u64 {
            assert!(Instant::now() < deadline, "initial ring fill timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut first = vec![0u8; 32 * 1024];
        source.read_exact(&mut first).expect("initial 32 KiB read");
        assert_eq!(first, &payload[..32 * 1024]);

        // Out-of-ring seek fails and leaves underlying reader at byte 0.
        // Note: 192 KiB > head_pos (64 KiB), so suspend briefly to skip
        // forward-drain and go straight to explicit underlying seek.
        let monitor = source.monitor();
        monitor.suspend();
        let err = source
            .seek(SeekFrom::Start(192 * 1024))
            .expect_err("out-of-ring seek must fail");
        assert_eq!(err.kind(), std::io::ErrorKind::ConnectionReset);

        // Existing cursor must remain at 32 KiB, and a newer in-ring seek to
        // 16 KiB must succeed and never be overwritten by worker realignment.
        assert_eq!(source.stream_position().expect("pos after failed seek"), 32 * 1024);
        assert_eq!(
            source.seek(SeekFrom::Start(16 * 1024)).expect("in-ring seek"),
            16 * 1024
        );

        release_reads.store(true, Ordering::Release);
        monitor.resume();

        // Read 96 KiB from 16 KiB..112 KiB (crossing previous head_pos = 64 KiB):
        // worker must realign to 64 KiB before appending any new bytes.
        let mut span = vec![0u8; 96 * 1024];
        source
            .read_exact(&mut span)
            .expect("read across realigned head_pos");
        assert_eq!(
            span,
            &payload[16 * 1024..112 * 1024],
            "realigned read-ahead must match exact file offsets, never byte 0"
        );
        assert_eq!(source.stream_position().expect("final pos"), 112 * 1024);
        assert!(
            !read_while_misaligned.load(Ordering::SeqCst),
            "worker must never call reader.read() while misaligned after a seek error"
        );
        let realigns = realign_seeks.lock().clone();
        assert!(
            realigns.len() >= 2 && realigns.iter().all(|&off| off == initial_cap as u64),
            "expected worker to retry realignment seek at head_pos=64 KiB, got {realigns:?}"
        );
    }

    fn wait_for_fatal_error(shared: &SharedRing, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let mut st = shared.state.lock();
        while st.fatal_error.is_none() {
            if shared.consumer_cv.wait_until(&mut st, deadline).timed_out()
                && st.fatal_error.is_none()
            {
                panic!(
                    "fatal_error was not set within {timeout:?} (retry budget was not exhausted)"
                );
            }
        }
    }

    #[test]
    fn persistent_read_and_realign_errors_exhaust_retry_budget_once_and_park() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        // Case 1: Realignment `seek()` succeeds immediately (like
        // `HttpSource::seek` setting `self.pos`), while `read()` fails
        // persistently. Realignment must NOT reset the retry budget: the
        // budget must exhaust once, surface a fatal error, park cleanly
        // with zero further reads/seeks, and unpark on a fresh user seek.
        struct PersistentReadFailureReader {
            read_calls: Arc<AtomicUsize>,
            seek_calls: Arc<AtomicUsize>,
            allow_reads: Arc<AtomicBool>,
            pos: u64,
        }

        impl Read for PersistentReadFailureReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.read_calls.fetch_add(1, Ordering::SeqCst);
                if self.allow_reads.load(Ordering::Acquire) {
                    let n = buf.len().min(16);
                    buf[..n].fill(0x5A);
                    self.pos += n as u64;
                    return Ok(n);
                }
                Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    "persistent body error",
                ))
            }
        }

        impl Seek for PersistentReadFailureReader {
            fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
                self.seek_calls.fetch_add(1, Ordering::SeqCst);
                let target = match pos {
                    SeekFrom::Start(n) => n,
                    SeekFrom::Current(d) => self.pos.saturating_add_signed(d),
                    SeekFrom::End(_) => 0,
                };
                self.pos = target;
                Ok(self.pos)
            }
        }

        let read_calls = Arc::new(AtomicUsize::new(0));
        let seek_calls = Arc::new(AtomicUsize::new(0));
        let allow_reads = Arc::new(AtomicBool::new(false));
        let mut source = ReadAheadSource::with_retry_budget(
            Box::new(PersistentReadFailureReader {
                read_calls: Arc::clone(&read_calls),
                seek_calls: Arc::clone(&seek_calls),
                allow_reads: Arc::clone(&allow_reads),
                pos: 0,
            }),
            Duration::from_millis(120),
        );

        // Enforce the deadline before `read()` so a retry-reset regression
        // fails loudly within 2 s instead of hanging the test runner.
        wait_for_fatal_error(&source.shared, Duration::from_secs(2));
        let mut buf = [0u8; 8];
        let err = source
            .read(&mut buf)
            .expect_err("persistent post-realign read errors must exhaust retry budget");
        assert!(
            err.to_string().contains("persistent body error"),
            "unexpected fatal error: {err}"
        );

        // Give any in-flight wake a moment to settle into the parked wait,
        // then confirm zero further reads or seeks occur while parked.
        std::thread::sleep(Duration::from_millis(30));
        let reads_at_park = read_calls.load(Ordering::SeqCst);
        let seeks_at_park = seek_calls.load(Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(
            read_calls.load(Ordering::SeqCst),
            reads_at_park,
            "worker must stay parked after fatal read error"
        );
        assert_eq!(
            seek_calls.load(Ordering::SeqCst),
            seeks_at_park,
            "worker must not keep realigning while parked after fatal error"
        );

        // A brand-new user seek unparks the worker and clears the fatal error.
        allow_reads.store(true, Ordering::Release);
        assert_eq!(source.seek(SeekFrom::Start(64)).expect("recovery seek"), 64);
        source
            .read_exact(&mut buf)
            .expect("read after unparking seek");
        assert_eq!(buf, [0x5A; 8]);
        drop(source);

        // Case 2: Persistent realignment `seek()` failure after a failed read
        // must also exhaust the retry budget once and park cleanly.
        struct PersistentRealignFailureReader {
            seek_calls: Arc<AtomicUsize>,
            fail_seeks: Arc<AtomicBool>,
            pos: u64,
        }

        impl Read for PersistentRealignFailureReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.pos >= 16 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::ConnectionReset,
                        "stream dropped",
                    ));
                }
                let n = buf.len().min((16 - self.pos) as usize);
                buf[..n].fill(0xA5);
                self.pos += n as u64;
                Ok(n)
            }
        }

        impl Seek for PersistentRealignFailureReader {
            fn seek(&mut self, _pos: SeekFrom) -> std::io::Result<u64> {
                self.seek_calls.fetch_add(1, Ordering::SeqCst);
                if self.fail_seeks.load(Ordering::Acquire) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::ConnectionReset,
                        "persistent realign error",
                    ));
                }
                Ok(self.pos)
            }
        }

        let realign_seek_calls = Arc::new(AtomicUsize::new(0));
        let fail_seeks = Arc::new(AtomicBool::new(true));
        let mut source2 = ReadAheadSource::with_retry_budget(
            Box::new(PersistentRealignFailureReader {
                seek_calls: Arc::clone(&realign_seek_calls),
                fail_seeks: Arc::clone(&fail_seeks),
                pos: 0,
            }),
            Duration::from_millis(120),
        );

        // Consume the initial 16 bytes; next read hits the fatal realign error.
        let mut initial = [0u8; 16];
        source2.read_exact(&mut initial).expect("initial 16 bytes");
        assert_eq!(initial, [0xA5; 16]);

        wait_for_fatal_error(&source2.shared, Duration::from_secs(2));
        let err2 = source2
            .read(&mut buf)
            .expect_err("persistent realign seek failure must exhaust retry budget");
        assert!(
            err2.to_string().contains("persistent realign error"),
            "unexpected realign fatal error: {err2}"
        );

        std::thread::sleep(Duration::from_millis(30));
        let realign_at_park = realign_seek_calls.load(Ordering::SeqCst);
        assert!(realign_at_park >= 1, "expected at least one realign seek");
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(
            realign_seek_calls.load(Ordering::SeqCst),
            realign_at_park,
            "worker must park cleanly after fatal realign error instead of retrying at 50 ms"
        );
    }

    #[test]
    fn in_ring_seek_after_fatal_error_clears_fatal_and_resumes_reading() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let payload: Vec<u8> = (0..256u16).map(|i| (i & 0xFF) as u8).collect();

        struct RecoverableReader {
            data: Vec<u8>,
            pos: usize,
            allow_past_64: Arc<AtomicBool>,
        }

        impl Read for RecoverableReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.pos >= 64 && !self.allow_past_64.load(Ordering::Acquire) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::ConnectionReset,
                        "network dropped at 64",
                    ));
                }
                let limit = if self.allow_past_64.load(Ordering::Acquire) {
                    self.data.len()
                } else {
                    64
                };
                if self.pos >= limit {
                    return Ok(0);
                }
                let n = buf.len().min(limit - self.pos);
                buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
                self.pos += n;
                Ok(n)
            }
        }

        impl Seek for RecoverableReader {
            fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
                let target = match pos {
                    SeekFrom::Start(n) => n as usize,
                    SeekFrom::Current(d) => self.pos.saturating_add_signed(d as isize),
                    SeekFrom::End(d) => self.data.len().saturating_add_signed(d as isize),
                };
                self.pos = target.min(self.data.len());
                Ok(self.pos as u64)
            }
        }

        let allow_past_64 = Arc::new(AtomicBool::new(false));
        let mut source = ReadAheadSource::with_retry_budget(
            Box::new(RecoverableReader {
                data: payload.clone(),
                pos: 0,
                allow_past_64: Arc::clone(&allow_past_64),
            }),
            Duration::from_millis(120),
        );

        let mut head = [0u8; 64];
        source.read_exact(&mut head).expect("initial 64 bytes");
        assert_eq!(head, &payload[..64]);

        // Wait boundedly for the worker to exhaust retries and park on fatal_error.
        wait_for_fatal_error(&source.shared, Duration::from_secs(2));

        // `SeekFrom::Current(0)` must stay a pure, non-mutating position query.
        assert_eq!(source.stream_position().expect("position query"), 64);
        assert!(
            source.shared.state.lock().fatal_error.is_some(),
            "SeekFrom::Current(0) must not clear fatal_error"
        );
        let mut probe = [0u8; 8];
        assert!(
            source.read(&mut probe).is_err(),
            "read must still report fatal_error after position query"
        );

        // An in-ring seek (16 is inside tail_pos=0..head_pos=64) must route
        // through the worker, clear fatal_error, and resume reading past 64.
        allow_past_64.store(true, Ordering::Release);
        assert_eq!(
            source
                .seek(SeekFrom::Start(16))
                .expect("in-ring recovery seek"),
            16
        );
        assert!(
            source.shared.state.lock().fatal_error.is_none(),
            "in-ring seek after fatal_error must clear fatal_error"
        );
        let mut resumed = vec![0u8; 80];
        source
            .read_exact(&mut resumed)
            .expect("reads past old head_pos must resume cleanly");
        assert_eq!(resumed, &payload[16..96]);
    }
}
