use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use parking_lot::{Condvar, Mutex, MutexGuard};

pub const RING_CAPACITY: usize = 64 * 1024 * 1024; // 64 MiB
const CHUNK_SIZE: usize = 512 * 1024; // 512 KiB per read (matches Hyperblobs block quantum)
/// Refill hysteresis once the forward read-ahead window (`capacity - keep`) is
/// full: resume reading as soon as the consumer advances by 1 MiB instead of
/// idling until `keep + CHUNK_SIZE` (8.5 MiB, ~34 s at 2 Mbps) is consumed.
const REFILL_HYSTERESIS: usize = 1024 * 1024; // 1 MiB (2 chunks)
/// TCP/TLS connect timeout for HTTP sources so dead hosts fail fast instead of
/// blocking `open_source` or reconnects indefinitely.
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Per-read idle timeout for open-ended HTTP range reads (restarts on every
/// received chunk) so half-open/stalled CDN sockets reconnect transparently
/// instead of wedging the read-ahead worker indefinitely.
const HTTP_PER_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// Timeout for sending HTTP request headers and receiving response headers.
const HTTP_HEADER_TIMEOUT: Duration = Duration::from_secs(10);

pub trait ReadSeekSend: Read + Seek + Send + 'static {}
impl<T: Read + Seek + Send + 'static> ReadSeekSend for T {}

struct RingState {
    buffer: Vec<u8>,
    capacity: usize,
    tail_pos: u64,
    head_pos: u64,
    cur_pos: u64,
    ring_start: usize,
    eof: bool,
    fatal_error: Option<String>,
    seek_req: Option<SeekFrom>,
    seek_res: Option<std::io::Result<u64>>,
    suspended: bool,
    stop: bool,
    /// The worker is inside a read or seek of the underlying source, with
    /// the ring unlocked. Over a stalled network that call blocks for as long
    /// as the peer withholds bytes.
    io: bool,
    /// The consumer is blocked in `read` or `seek` waiting for bytes that
    /// have not arrived: the ring is empty and the source is not at its end.
    starved: bool,
}

type StarveHook = Arc<dyn Fn(bool) + Send + Sync>;

struct SharedRing {
    state: Mutex<RingState>,
    consumer_cv: Condvar,
    worker_cv: Condvar,
    on_starved: Mutex<Option<StarveHook>>,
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
}

impl ReadAheadSource {
    pub fn new(reader: Box<dyn ReadSeekSend>) -> Self {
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
                seek_res: None,
                suspended: false,
                stop: false,
                io: false,
                starved: false,
            }),
            consumer_cv: Condvar::new(),
            worker_cv: Condvar::new(),
            on_starved: Mutex::new(None),
        });

        let shared_clone = Arc::clone(&shared);
        let worker_thread = std::thread::Builder::new()
            .name("peartube-source-readahead".into())
            .spawn(move || {
                #[cfg(target_os = "macos")]
                crate::clock::pin_ecore();
                worker_loop(reader, shared_clone);
            })
            .expect("failed to spawn source read-ahead thread");

        Self {
            shared,
            worker_thread: Some(worker_thread),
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
        let in_io = {
            let mut state = self.shared.stop();
            if state.io {
                // The worker sits in a read or seek of the underlying source,
                // which over a stalled network returns only when the peer
                // sends or gives up: leave it (it exits as soon as the call
                // returns, without touching the ring) and free the ring now.
                state.buffer = Vec::new();
            }
            state.io
        };
        if let Some(thread) = self.worker_thread.take() {
            if !in_io {
                // Parked on the ring: it sees the stop right away.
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

        // Relative seeks use the consumer cursor, not the worker's read-ahead
        // cursor. Only end-relative seeks depend on the underlying source.
        state.seek_req = Some(target.map(SeekFrom::Start).unwrap_or(pos));
        state.seek_res = None;
        self.shared.worker_cv.notify_one();

        // The worker may sit in a network read that has not returned: the
        // seek waits for bytes like a read does.
        while state.seek_req.is_some() && !state.stop {
            if !state.starved {
                self.shared.set_starved(&mut state, true);
                continue;
            }
            self.shared.consumer_cv.wait(&mut state);
        }
        self.shared.set_starved(&mut state, false);

        match state.seek_res.take() {
            Some(Ok(new_pos)) => Ok(new_pos),
            Some(Err(e)) => Err(e),
            // Stopped before the worker got to it.
            None => Err(stopped_error()),
        }
    }
}

fn worker_loop(mut reader: Box<dyn ReadSeekSend>, shared: Arc<SharedRing>) {
    let mut failure_start: Option<std::time::Instant> = None;
    let mut backoff = Duration::from_millis(50);
    let mut temp_buf = vec![0u8; CHUNK_SIZE];
    let mut refilling = true;

    let mut state = shared.state.lock();
    loop {
        if state.stop {
            break;
        }

        if let Some(seek_from) = state.seek_req {
            // An HTTP source drains a short forward hop from its open
            // response, which blocks while the peer withholds bytes: seek
            // with the ring unlocked so a stop never waits behind it. The
            // request stays posted until its result is in.
            let res = source_io(&mut state, || reader.seek(seek_from));
            if state.stop {
                break;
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
        if ahead >= max_ahead {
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

        let ahead_room = (max_ahead - ahead) as usize;
        let write_room = (state.capacity - buffered).min(ahead_room);
        let read_amount = temp_buf.len().min(write_room);
        let ring_write_offset = ((state.ring_start as u64 + (state.head_pos - state.tail_pos))
            % state.capacity as u64) as usize;
        if read_amount == 0 {
            continue;
        }

        let read_result = source_io(&mut state, || reader.read(&mut temp_buf[..read_amount]));
        if state.stop {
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
                    if state.stop {
                        break;
                    }
                    if state.seek_req.is_none() {
                        let _ = source_io(&mut state, || reader.seek(SeekFrom::Start(resume_pos)));
                    }
                }
            }
        }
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

/// Opens a URL (http, https with the `https` feature, or file) with
/// read-ahead ring buffering.
pub fn open_source(url: &str) -> std::io::Result<ReadAheadSource> {
    if url.starts_with("http://") || url.starts_with("https://") {
        let cfg = oxideav_http::HttpConfig::builder()
            .range_probe(true)
            .timeout_connect(Some(HTTP_CONNECT_TIMEOUT))
            .timeout_send_request(Some(HTTP_HEADER_TIMEOUT))
            .timeout_recv_response(Some(HTTP_HEADER_TIMEOUT))
            .timeout_per_read(Some(HTTP_PER_READ_TIMEOUT))
            .build();
        let http = oxideav_http::HttpSource::open_with_config(url, &cfg)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string()))?;
        Ok(ReadAheadSource::new(Box::new(http)))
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
}
