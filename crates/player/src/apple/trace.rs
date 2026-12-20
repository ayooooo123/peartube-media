//! Opt-in display trace for diagnosing brief picture flashes.
//!
//! Set `PEARTUBE_PLAYER_TRACE=<path>` before launch and the Apple backend appends
//! one line per layer EDR change, stream EDR change, overlay show/hide, layer
//! flush/detach/unbind, VideoToolbox session error or invalidation, and PSE
//! mitigation result:
//!
//! `mono_ms=<CLOCK_MONOTONIC> unix_ms=<wall> thr=<main|bg> pts=<s|-> last_pts=<s|-> ev=<name> ...`
//!
//! While set, each enqueued frame may also add `ev=hb edr=<0|1> stream_edr=<0|1>`
//! at most once per second, so a steady stretch still proves the trace was live.
//!
//! `pts` is the event's own frame time when it has one; `last_pts` is the most
//! recently enqueued frame. The variable is read once; when it is unset every
//! call site costs one atomic load and never allocates.

use std::ffi::OsString;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use objc2_core_media::{CMTime, CMTimeFlags};

pub(crate) const ENV: &str = "PEARTUBE_PLAYER_TRACE";

static SINK: LazyLock<Option<File>> = LazyLock::new(|| resolve(std::env::var_os(ENV)));
/// Last enqueued frame PTS in ns; `u64::MAX` = none yet. Written only while tracing.
static LAST_PTS_NS: AtomicU64 = AtomicU64::new(u64::MAX);
/// CLOCK_MONOTONIC ms of the last heartbeat line; 0 = none yet.
static LAST_HB_MS: AtomicU64 = AtomicU64::new(0);
const HEARTBEAT_MS: u64 = 1000;
/// Set after the first failed append, so a full disk reports once, not per frame.
static WRITE_FAILED: AtomicBool = AtomicBool::new(false);

/// Appends one trace line when `PEARTUBE_PLAYER_TRACE` is set; arguments are
/// not evaluated otherwise. First argument: the event's frame PTS (`Option<Duration>`).
macro_rules! ptrace {
    ($pts:expr, $($arg:tt)+) => {
        if $crate::apple::trace::enabled() {
            $crate::apple::trace::emit($pts, format_args!($($arg)+));
        }
    };
}
pub(crate) use ptrace;

fn resolve(var: Option<OsString>) -> Option<File> {
    let path = var.filter(|p| !p.is_empty())?;
    match OpenOptions::new().create(true).append(true).open(&path) {
        Ok(file) => Some(file),
        Err(e) => {
            eprintln!(
                "[peartube-apple] {ENV}={}: cannot open trace file, tracing off: {e}",
                path.to_string_lossy()
            );
            None
        }
    }
}

fn sink() -> Option<&'static File> {
    SINK.as_ref()
}

#[inline]
pub(crate) fn enabled() -> bool {
    sink().is_some()
}

/// Records the PTS of the frame just handed to the layer, for `last_pts`.
#[inline]
pub(crate) fn note_enqueued(pts: Duration) {
    LAST_PTS_NS.store(
        u64::try_from(pts.as_nanos()).unwrap_or(u64::MAX - 1),
        Ordering::Relaxed,
    );
}

/// Writes `ev=hb` with the layer's current EDR request at most once per second.
/// Called from the per-frame enqueue path only while tracing.
pub(crate) fn heartbeat(pts: Duration, edr: bool, stream_edr: bool) {
    let now = mono_ms() as u64;
    let last = LAST_HB_MS.load(Ordering::Relaxed);
    if last != 0 && now.saturating_sub(last) < HEARTBEAT_MS {
        return;
    }
    if LAST_HB_MS
        .compare_exchange(last, now.max(1), Ordering::Relaxed, Ordering::Relaxed)
        .is_ok()
    {
        emit(
            Some(pts),
            format_args!("hb edr={} stream_edr={}", u8::from(edr), u8::from(stream_edr)),
        );
    }
}

pub(crate) fn cm_pts(t: CMTime) -> Option<Duration> {
    if !t.flags.contains(CMTimeFlags::Valid) || t.timescale <= 0 {
        return None;
    }
    Some(Duration::from_secs_f64(
        (t.value as f64 / f64::from(t.timescale)).max(0.0),
    ))
}

#[doc(hidden)]
pub(crate) fn emit(pts: Option<Duration>, event: fmt::Arguments<'_>) {
    if let Some(file) = sink() {
        let last = match LAST_PTS_NS.load(Ordering::Relaxed) {
            u64::MAX => None,
            ns => Some(Duration::from_nanos(ns)),
        };
        if let Err(e) = write_line(file, mono_ms(), unix_ms(), is_main(), pts, last, event)
            && !WRITE_FAILED.swap(true, Ordering::Relaxed)
        {
            eprintln!("[peartube-apple] {ENV}: trace append failed, later lines may be missing: {e}");
        }
    }
}

fn mono_ms() -> f64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: valid out-pointer; CLOCK_MONOTONIC is always available on Apple targets.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as f64 * 1e3 + ts.tv_nsec as f64 / 1e6
}

fn unix_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64() * 1e3)
}

fn is_main() -> bool {
    // SAFETY: no preconditions.
    unsafe { libc::pthread_main_np() == 1 }
}

struct Secs(Option<Duration>);

impl fmt::Display for Secs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(d) => write!(f, "{:.6}", d.as_secs_f64()),
            None => f.write_str("-"),
        }
    }
}

/// One `write_all` per line on an `O_APPEND` file keeps lines from different
/// threads whole.
fn write_line(
    mut file: &File,
    mono_ms: f64,
    unix_ms: f64,
    main: bool,
    pts: Option<Duration>,
    last_pts: Option<Duration>,
    event: fmt::Arguments<'_>,
) -> io::Result<()> {
    let line = format!(
        "mono_ms={mono_ms:.3} unix_ms={unix_ms:.3} thr={} pts={} last_pts={} ev={event}\n",
        if main { "main" } else { "bg" },
        Secs(pts),
        Secs(last_pts),
    );
    file.write_all(line.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unset_or_empty_opens_nothing_and_set_appends_across_opens() {
        assert!(resolve(None).is_none());
        assert!(resolve(Some(OsString::new())).is_none());

        let path = std::env::temp_dir().join(format!(
            "peartube-player-trace-{}-{}.log",
            std::process::id(),
            unix_ms() as u64
        ));
        if let Err(e) = std::fs::remove_file(&path) {
            assert_eq!(e.kind(), io::ErrorKind::NotFound, "stale trace file: {e}");
        }
        for (i, pts) in [(1, Some(Duration::from_millis(1500))), (2, None)] {
            let file = resolve(Some(path.clone().into_os_string())).expect("trace file");
            write_line(
                &file,
                10.0,
                20.0,
                false,
                pts,
                None,
                format_args!("edr_set on={i}"),
            )
            .expect("append trace line");
        }
        let text = std::fs::read_to_string(&path).expect("read trace");
        std::fs::remove_file(&path).expect("remove trace file");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines,
            [
                "mono_ms=10.000 unix_ms=20.000 thr=bg pts=1.500000 last_pts=- ev=edr_set on=1",
                "mono_ms=10.000 unix_ms=20.000 thr=bg pts=- last_pts=- ev=edr_set on=2",
            ]
        );
    }
}
