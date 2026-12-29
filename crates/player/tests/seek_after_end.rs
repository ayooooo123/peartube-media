//! A seek after the playback has ended, or while one stream has already
//! played to its end, plays from the target again.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use player::{Event, Headless, Player, PlayerOptions};

/// 25 pictures a second for `video` seconds, a tone for `audio` seconds.
fn make(name: &str, video: u32, audio: u32) -> PathBuf {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("seek_after_end_{name}.mkv"));
    let status = Command::new(refcheck::system_ffmpeg())
        .args(["-nostdin", "-v", "error", "-y"])
        .args(["-f", "lavfi", "-i", &format!("testsrc2=size=160x96:rate=25:duration={video}")])
        .args(["-f", "lavfi", "-i", &format!("sine=sample_rate=48000:duration={audio}")])
        .args(["-c:v", "libx264", "-g", "25", "-c:a", "pcm_s16le", "-f", "matroska"])
        .arg(&path)
        .status()
        .unwrap();
    assert!(status.success());
    path
}

fn open(path: &Path, realtime: bool) -> (Player, Arc<Headless>, Receiver<Event>) {
    let backend = Headless::new();
    let (tx, rx) = std::sync::mpsc::channel();
    let player = Player::open(path.to_str().unwrap(), backend.clone(), Arc::new(codecs::context()),
        PlayerOptions { realtime, ..PlayerOptions::default() },
        move |event| { let _ = tx.send(event); });
    (player, backend, rx)
}

fn wait_ended(player: &Player, rx: &Receiver<Event>) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Event::Ended) => break,
            Ok(Event::Error(error)) => panic!("{error}"),
            Ok(Event::Changed) => {}
            Err(error) => panic!("no end: {error}: {:?}", player.state()),
        }
    }
    let state = player.state();
    assert!(state.ended && !state.playing && state.error.is_none(), "{state:?}");
}

/// Seeks a playback that has ended. The pause keeps a short film from ending again before the check.
fn seek_from_end(player: &Player, to: Duration) {
    player.pause();
    player.seek(to);
    let state = player.state();
    assert!(!state.ended, "the seek did not leave the end: {state:?}");
    player.play();
}

/// The pictures that the newest video output showed since its last flush.
fn shown(backend: &Headless, from: Duration) -> Vec<String> {
    let capture = backend.capture();
    let video = capture.video.last().expect("a video output");
    let start = video.flushes.last().copied().unwrap_or(0);
    video.pts.iter().zip(&video.frame_md5).skip(start)
        .filter(|(pts, _)| **pts >= from).map(|(_, md5)| md5.clone()).collect()
}

#[test]
fn a_seek_after_the_end_plays_to_a_second_end() {
    let path = make("again", 2, 2);
    let full = refcheck::ffmpeg_video_md5s(&path, 0, "yuv420p");
    assert_eq!(full.len(), 50);
    let (player, backend, rx) = open(&path, false);
    wait_ended(&player, &rx);
    for second in [1, 0] {
        let target = Duration::from_secs(second);
        seek_from_end(&player, target);
        wait_ended(&player, &rx);
        assert_eq!(shown(&backend, target), full[second as usize * 25..], "from {second} s");
    }
}

#[test]
fn a_seek_to_the_exact_end_ends_again_and_leaves_the_player_usable() {
    let path = make("exact", 2, 2);
    let (player, backend, rx) = open(&path, false);
    wait_ended(&player, &rx);
    seek_from_end(&player, player.state().duration.expect("a duration"));
    wait_ended(&player, &rx);
    seek_from_end(&player, Duration::ZERO);
    wait_ended(&player, &rx);
    assert_eq!(shown(&backend, Duration::ZERO).len(), 50);
}

#[test]
fn a_paused_seek_after_the_end_waits_for_play() {
    let path = make("paused", 2, 2);
    let (player, backend, rx) = open(&path, false);
    wait_ended(&player, &rx);
    player.pause();
    player.seek(Duration::from_secs(1));
    let state = player.state();
    assert!(!state.ended && !state.playing, "{state:?}");
    std::thread::sleep(Duration::from_millis(300));
    assert!(!player.state().ended, "a paused playback does not end");
    player.play();
    wait_ended(&player, &rx);
    assert_eq!(shown(&backend, Duration::from_secs(1)).len(), 25);
}

/// The picture ends at 1 s and its pipeline leaves; the tone plays on.
#[test]
fn a_seek_during_the_audio_tail_brings_the_picture_back() {
    let path = make("tail", 1, 4);
    let (player, backend, rx) = open(&path, true);
    let deadline = Instant::now() + Duration::from_secs(20);
    while player.state().position < Duration::from_millis(2500) {
        assert!(Instant::now() < deadline, "{:?}", player.state());
        std::thread::sleep(Duration::from_millis(5));
    }
    let before: usize = backend.capture().video.iter().map(|v| v.pts.len()).sum();
    player.seek(Duration::ZERO);
    wait_ended(&player, &rx);
    let after: usize = backend.capture().video.iter().map(|v| v.pts.len()).sum();
    assert!(after >= before + 20, "{before} pictures before the seek, {after} after it");
}

fn last_shown_at(backend: &Headless) -> i64 {
    backend.capture().video.iter().flat_map(|v| v.shown_at.last().copied()).max().unwrap_or(0)
}

/// Seeks that arrive while the pipelines are leaving lose no picture.
#[test]
fn seeks_that_race_the_end_lose_nothing() {
    let path = make("race", 1, 1);
    let (player, backend, _rx) = open(&path, false);
    for round in 0..60u64 {
        let deadline = Instant::now() + Duration::from_secs(30);
        // Land around the moment the last picture is shown.
        while shown(&backend, Duration::ZERO).len() < 25 && !player.state().ended {
            assert!(Instant::now() < deadline, "round {round}: {:?}", player.state());
            std::thread::yield_now();
        }
        std::thread::sleep(Duration::from_micros(round * 200));
        let old = last_shown_at(&backend);
        player.seek(Duration::ZERO);
        while !player.state().ended {
            assert!(Instant::now() < deadline, "round {round}: {:?}", player.state());
            std::thread::yield_now();
        }
        assert_eq!(shown(&backend, Duration::ZERO).len(), 25, "round {round}");
        let capture = backend.capture();
        let video = capture.video.last().unwrap();
        let first = video.shown_at[video.flushes.last().copied().unwrap_or(0)];
        assert!(first > old, "round {round}: only pictures from before the seek");
        player.seek(Duration::ZERO);
    }
}
