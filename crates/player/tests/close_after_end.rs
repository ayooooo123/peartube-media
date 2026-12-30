//! A player that has played to the end waits there for a seek. It must still
//! close at once, leave no thread, and not hold up the next film.
//! One test in its own program: it counts the threads of the process.
#![cfg(target_os = "linux")]

use std::mem::ManuallyDrop;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use player::{Event, Headless, Player, PlayerOptions};

const PATIENCE: Duration = Duration::from_secs(20);

fn film() -> PathBuf {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join("close_after_end.mkv");
    let status = Command::new(refcheck::system_ffmpeg())
        .args(["-nostdin", "-v", "error", "-y"])
        .args(["-f", "lavfi", "-i", "testsrc2=size=160x96:rate=25:duration=1"])
        .args(["-f", "lavfi", "-i", "sine=sample_rate=48000:duration=1"])
        .args(["-c:v", "libx264", "-g", "25", "-c:a", "pcm_s16le", "-f", "matroska"])
        .arg(&path)
        .status()
        .unwrap();
    assert!(status.success());
    path
}

/// Only `close` drops the player: a failed test must not hang in the drop of another one.
struct Playback {
    player: ManuallyDrop<Player>,
    backend: Arc<Headless>,
    events: Receiver<Event>,
}

impl Playback {
    fn open(path: &Path) -> Self {
        let backend = Headless::new();
        let (tx, events) = std::sync::mpsc::channel();
        let player = Player::open(path.to_str().unwrap(), backend.clone(), Arc::new(codecs::context()),
            PlayerOptions { realtime: true, ..PlayerOptions::default() },
            move |event| { let _ = tx.send(event); });
        Self { player: ManuallyDrop::new(player), backend, events }
    }

    /// Plays to the end. This file is about closing: `seek_after_end` counts
    /// the pictures. Playback in real time drops late ones on a busy host, so
    /// most of the 25 are enough to show that the film did play.
    fn to_end(path: &Path) -> Self {
        let playback = Self::open(path);
        let deadline = Instant::now() + PATIENCE;
        loop {
            match playback.events.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(Event::Ended) => break,
                Ok(Event::Changed) => {}
                Ok(Event::Error(error)) => panic!("{error}"),
                Err(error) => panic!("no end: {error}: {:?}", playback.player.state()),
            }
        }
        let pictures: usize = playback.backend.capture().video.iter().map(|v| v.pts.len()).sum();
        assert!(pictures >= 20, "{pictures} of 25 pictures");
        playback
    }

    /// Closes on another thread, so a close that hangs fails the test instead of blocking it.
    fn close(self, what: &str) {
        let (tx, done) = std::sync::mpsc::channel();
        let closer = std::thread::spawn(move || {
            drop(ManuallyDrop::into_inner(self.player));
            let _ = tx.send(());
        });
        assert!(done.recv_timeout(Duration::from_secs(5)).is_ok(), "{what}: the player did not close in 5 s");
        closer.join().unwrap();
    }
}

/// The names of the threads of this process.
fn threads() -> Vec<String> {
    let mut names: Vec<_> = std::fs::read_dir("/proc/self/task").unwrap()
        .filter_map(|task| std::fs::read_to_string(task.ok()?.path().join("comm")).ok())
        .map(|name| name.trim().to_owned()).collect();
    names.sort();
    names
}

/// A joined thread can stay listed for a moment.
fn settles_to(expected: &[String], what: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while threads() != expected {
        assert!(Instant::now() < deadline, "{what}: threads left: {:?}, expected {expected:?}", threads());
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_player_that_waits_at_the_end_closes_and_the_next_film_starts() {
    let path = film();
    // Pools that serve the whole process start here and stay. Two films at once, as below.
    let first = Playback::to_end(&path);
    Playback::to_end(&path).close("warm-up, next film");
    first.close("warm-up, first film");
    let deadline = Instant::now() + Duration::from_secs(5);
    while threads().iter().any(|name| name.starts_with("peartube-")) {
        assert!(Instant::now() < deadline, "after the warm-up: {:?}", threads());
        std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(Duration::from_millis(500));
    let idle = threads();

    for round in 0..3 {
        // The next film starts while the first one still waits at its end.
        let first = Playback::to_end(&path);
        // A player that leaves at its end is gone by then.
        std::thread::sleep(Duration::from_millis(300));
        assert!(threads().iter().any(|name| name.starts_with("peartube-playe")), "the player does not wait at its end");
        let next = Playback::to_end(&path);
        first.close(&format!("round {round}, first film"));
        next.close(&format!("round {round}, next film"));
        settles_to(&idle, &format!("round {round}, both closed"));

        // The first film closes, then the next one starts.
        Playback::to_end(&path).close(&format!("round {round}, close first"));
        Playback::to_end(&path).close(&format!("round {round}, start after the close"));
        settles_to(&idle, &format!("round {round}, one after the other"));

        // A close right after a seek that wakes the player.
        let woken = Playback::to_end(&path);
        woken.player.seek(Duration::ZERO);
        woken.close(&format!("round {round}, close after a seek"));
        settles_to(&idle, &format!("round {round}, closed after a seek"));
    }
}
