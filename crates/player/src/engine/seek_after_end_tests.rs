//! A seek that arrives while the video thread leaves at the end of the film.

use std::path::Path;
use std::sync::mpsc;

use super::transport::{At, Hold};
use super::*;
use crate::headless::{Capture, Headless};

const PATIENCE: Duration = Duration::from_secs(20);

#[derive(Clone, Copy, Debug, PartialEq)]
enum Step {
    Playing,
    /// The video thread took the end marker and is held before it leaves.
    Leaving,
    /// The subtitles have left, and a seek was requested. The demux loop
    /// applies it before it asks again whether every pipeline has left.
    Sought,
    /// The video thread may leave.
    Released,
}

/// Plays a film. The demux loop applies a seek to the start, reads the film
/// to its end again and sees the video thread still running. Only then does
/// that thread leave, with the end marker of the first viewing.
fn seek_while_the_video_leaves(path: &Path, options: PlayerOptions) -> Capture {
    let step = Arc::new((Mutex::new(Step::Playing), Condvar::new()));
    let backend = Headless::new();
    let (tx, rx) = mpsc::channel();
    let player = Player::open(path.to_str().unwrap(), backend.clone(), Arc::new(codecs::context()), options,
        move |event| { let _ = tx.send(event); });
    let steps = Arc::clone(&step);
    player.shared.transport.lock().hold = Hold(Some(Arc::new(move |shared: &SharedState, at: At<'_>| {
        let (step, changed) = &*steps;
        let mut now = step.lock();
        match (at, *now) {
            (At::VideoLeaves, Step::Playing) => {
                *now = Step::Leaving;
                while *now != Step::Released {
                    if changed.wait_for(&mut now, PATIENCE).timed_out() { return; }
                }
            }
            (At::Drained { subtitles_left: true, .. }, Step::Leaving) => {
                *now = Step::Sought;
                drop(now);
                shared.request_seek(Duration::ZERO);
            }
            (At::Drained { video_left, .. }, Step::Sought) => {
                *now = Step::Released;
                changed.notify_all();
                drop(now);
                let deadline = Instant::now() + PATIENCE;
                while !video_left() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            _ => {}
        }
    })));

    let deadline = Instant::now() + 3 * PATIENCE;
    loop {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Event::Ended) => break,
            Ok(Event::Changed) => {}
            Ok(Event::Error(error)) => panic!("{error}"),
            Err(error) => panic!("no end: {error}: {:?}", player.state()),
        }
    }
    assert_eq!(*step.0.lock(), Step::Released, "the threads did not leave in the order of this test");
    drop(player);
    backend.capture()
}

fn film(name: &str, args: &[&str]) -> PathBuf {
    let path = std::env::temp_dir().join(format!("peartube-{name}-{}.mkv", std::process::id()));
    let status = std::process::Command::new(refcheck::system_ffmpeg())
        .args(["-nostdin", "-v", "error", "-y"])
        .args(args)
        .args(["-c:v", "libx264", "-g", "25", "-f", "matroska"])
        .arg(&path)
        .status()
        .unwrap();
    assert!(status.success());
    path
}

fn remove(path: &Path) {
    if let Err(error) = std::fs::remove_file(path) {
        eprintln!("could not remove {}: {error}", path.display());
    }
}

#[test]
fn a_worker_that_leaves_with_an_old_end_does_not_end_the_seek() {
    let path = film("old-end", &["-f", "lavfi", "-i", "testsrc2=size=160x96:rate=25:duration=1"]);
    // Realtime: the hold is in place long before the film's one second is over.
    let capture = seek_while_the_video_leaves(&path, PlayerOptions { realtime: true, ..PlayerOptions::default() });
    remove(&path);
    let pictures: usize = capture.video.iter().map(|v| v.pts.len()).sum();
    // 25 in each viewing; a busy host may drop a late one or two.
    assert!(pictures >= 40, "the seek played nothing: {pictures} pictures in two viewings");
}

/// Without realtime the subtitles leave as soon as their lane has drained,
/// before the video. A seek brings them back too.
#[test]
fn subtitles_that_left_first_come_back_after_a_seek() {
    let text = std::env::temp_dir().join(format!("peartube-old-line-{}.srt", std::process::id()));
    std::fs::write(&text, "1\n00:00:00,200 --> 00:00:00,600\nA line\n").unwrap();
    // Twenty seconds of pictures: the hold is in place before they are decoded.
    let path = film("old-line", &["-f", "lavfi", "-i", "testsrc2=size=160x96:rate=25:duration=20",
        "-i", text.to_str().unwrap(), "-map", "0:v", "-map", "1:s", "-c:s", "srt"]);
    let capture = seek_while_the_video_leaves(&path,
        PlayerOptions { realtime: false, subtitle: Some(1), ..PlayerOptions::default() });
    remove(&text);
    remove(&path);
    let lines = capture.subtitles.iter().flat_map(|s| &s.shows).filter(|(_, images)| *images > 0).count();
    // The seek may start the pipelines over more than once.
    assert!(lines >= 2, "the line did not come back after the seek: shown {lines} times");
}
