//! Regression tests for live and broadcast MPEG-TS streams whose 90 kHz
//! PTS/DTS values begin far above zero (for example running 33-bit broadcast
//! timestamps like `pts = 4_515_120_180` = `50_168.002 s` on live HLS-TS relays
//! and `.m2ts` captures).

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use oxideav_core::MediaType;
use player::{Headless, Player, PlayerOptions, State};

const BROADCAST_OFFSET_SECS: &str = "50168.002";

fn tempfile(name: &str) -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    std::env::temp_dir().join(format!(
        "peartube-live-start-pts-{}-{n}-{name}",
        std::process::id()
    ))
}

fn video_encoder_args() -> &'static [&'static str] {
    static ARGS: std::sync::OnceLock<&'static [&'static str]> = std::sync::OnceLock::new();
    ARGS.get_or_init(|| {
        let out = Command::new(refcheck::system_ffmpeg())
            .args(["-hide_banner", "-encoders"])
            .output()
            .expect("ffmpeg -encoders");
        let list = String::from_utf8_lossy(&out.stdout);
        if list.contains("libx264") {
            &[
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-g",
                "25",
                "-bf",
                "0",
            ]
        } else {
            &[
                "-c:v",
                "mpeg2video",
                "-pix_fmt",
                "yuv420p",
                "-g",
                "25",
                "-bf",
                "0",
            ]
        }
    })
}

fn make_broadcast_ts(duration_secs: u32, offset_secs: &str) -> Vec<u8> {
    let path = tempfile("broadcast.ts");
    let dur = duration_secs.to_string();
    let out = Command::new(refcheck::system_ffmpeg())
        .args([
            "-v",
            "error",
            "-nostdin",
            "-y",
            "-f",
            "lavfi",
            "-i",
            &format!("testsrc2=size=160x120:rate=25:duration={dur}"),
            "-f",
            "lavfi",
            "-i",
            &format!("sine=frequency=440:sample_rate=48000:duration={dur}"),
        ])
        .args(video_encoder_args())
        .args([
            "-c:a",
            "aac",
            "-b:a",
            "96k",
            "-output_ts_offset",
            offset_secs,
            "-f",
            "mpegts",
        ])
        .arg(&path)
        .output()
        .expect("ffmpeg generates broadcast mpegts fixture");
    assert!(
        out.status.success(),
        "ffmpeg failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let bytes = std::fs::read(&path).expect("read generated mpegts fixture");
    remove_tempfile(&path);
    bytes
}

fn remove_tempfile(path: &std::path::Path) {
    if let Err(err) = std::fs::remove_file(path) {
        assert_eq!(
            err.kind(),
            std::io::ErrorKind::NotFound,
            "remove temp fixture {path:?}: {err}"
        );
    }
}

/// Verifies with the raw `mpegts` demuxer that the fixture truly carries
/// raw broadcast timestamps above `min_start_secs`.
fn assert_raw_mpegts_starts_above(bytes: &[u8], min_start_secs: f64) {
    let ctx = codecs::context();
    let mut demux = ctx
        .containers
        .open_demuxer(
            "mpegts",
            Box::new(std::io::Cursor::new(bytes.to_vec())),
            &ctx.codecs,
        )
        .expect("open raw mpegts demuxer");
    let streams = demux.streams().to_vec();
    let mut seen_video = None;
    let mut seen_audio = None;
    for _ in 0..64 {
        let pkt = demux.next_packet().expect("raw mpegts packet");
        let Some(stream) = streams.iter().find(|s| s.index == pkt.stream_index) else {
            continue;
        };
        let Some(ts) = pkt.pts.or(pkt.dts) else {
            continue;
        };
        let secs = pkt.time_base.seconds_of(ts);
        match stream.params.media_type {
            MediaType::Video if seen_video.is_none() => seen_video = Some(secs),
            MediaType::Audio if seen_audio.is_none() => seen_audio = Some(secs),
            _ => {}
        }
        if seen_video.is_some() && seen_audio.is_some() {
            break;
        }
    }
    let v = seen_video.expect("raw mpegts video timestamp");
    let a = seen_audio.expect("raw mpegts audio timestamp");
    assert!(
        v >= min_start_secs && a >= min_start_secs,
        "fixture must carry broadcast PTS >= {min_start_secs}s (got video={v:.3}s audio={a:.3}s)"
    );
}

/// Minimal HTTP/1.1 `200 OK` chunked server with no `Content-Length` and no
/// `Range` support, matching live HLS-TS relay responses that trigger
/// `StreamingHttpSource`.
struct ChunkedLiveServer {
    addr: std::net::SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl ChunkedLiveServer {
    fn start(payload: Vec<u8>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind live server");
        listener
            .set_nonblocking(true)
            .expect("set_nonblocking on live listener");
        let addr = listener.local_addr().expect("live server local_addr");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let payload = Arc::new(payload);
        let handle = std::thread::spawn(move || {
            let mut workers = Vec::new();
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let data = Arc::clone(&payload);
                        let stop_conn = Arc::clone(&stop_bg);
                        workers.push(std::thread::spawn(move || {
                            serve_chunked(stream, &data, &stop_conn);
                        }));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for w in workers {
                let _ = w.join();
            }
        });
        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }

    fn url(&self) -> String {
        format!("http://{}/live.ts", self.addr)
    }
}

impl Drop for ChunkedLiveServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn serve_chunked(stream: TcpStream, payload: &[u8], stop: &AtomicBool) {
    if stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .is_err()
        || stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .is_err()
    {
        return;
    }
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return;
    }
    let is_head = request_line.starts_with("HEAD ");
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) if line == "\r\n" || line == "\n" => break,
            Ok(_) => {}
        }
    }

    let mut writer = stream;
    let headers = "HTTP/1.1 200 OK\r\n\
                   Content-Type: video/mp2t\r\n\
                   Transfer-Encoding: chunked\r\n\
                   Connection: close\r\n\
                   \r\n";
    if writer.write_all(headers.as_bytes()).is_err() {
        return;
    }
    if is_head {
        if writer.flush().is_err() {
            return;
        }
        return;
    }

    // Stream in 16 KiB HTTP chunks like a live relay.
    for chunk in payload.chunks(16 * 1024) {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let header = format!("{:x}\r\n", chunk.len());
        if writer.write_all(header.as_bytes()).is_err()
            || writer.write_all(chunk).is_err()
            || writer.write_all(b"\r\n").is_err()
        {
            return;
        }
    }
    if writer.write_all(b"0\r\n\r\n").is_ok()
        && let Err(err) = writer.flush()
    {
        eprintln!("chunked test server flush error: {err}");
    }
}

fn wait_for_state(
    player: &Player,
    timeout: Duration,
    what: &str,
    pred: impl Fn(&State) -> bool,
) -> State {
    let deadline = Instant::now() + timeout;
    loop {
        let st = player.state();
        if pred(&st) {
            return st;
        }
        assert!(
            st.error.is_none(),
            "{what}: playback errored: {:?}",
            st.error
        );
        assert!(
            Instant::now() < deadline,
            "{what}: timed out after {timeout:?}; state={st:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn live_chunked_http_mpegts_with_broadcast_start_pts_plays_immediately() {
    let bytes = make_broadcast_ts(2, BROADCAST_OFFSET_SECS);
    assert_raw_mpegts_starts_above(&bytes, 50_000.0);

    let server = ChunkedLiveServer::start(bytes);
    let backend = Headless::new();
    let started = Instant::now();
    let player = Player::open(
        &server.url(),
        backend.clone(),
        Arc::new(codecs::context()),
        PlayerOptions::default(), // realtime: true
        |_| {},
    );

    let state = wait_for_state(
        &player,
        Duration::from_secs(10),
        "live chunked MPEG-TS with 50168s start PTS",
        |st| st.ended,
    );
    let elapsed = started.elapsed();
    drop(player);

    assert!(state.ended && state.error.is_none(), "state={state:?}");
    assert!(
        state.duration.is_none(),
        "unbounded live HTTP stream should have unknown duration, got {:?}",
        state.duration
    );
    assert!(
        elapsed < Duration::from_secs(8),
        "live 2s stream took {elapsed:?} (stalled on broadcast start PTS)"
    );

    let capture = backend.capture();
    let video = capture.video.first().expect("video stream opened");
    assert!(
        video.frame_md5.len() >= 35,
        "expected decoded video frames from 2s@25fps live TS, got {} (pts={:?})",
        video.frame_md5.len(),
        video.pts
    );
    let first_v = video.pts.first().copied().expect("first video pts");
    let last_v = video.pts.last().copied().expect("last video pts");
    assert!(
        first_v < Duration::from_millis(300),
        "expected rebased first video PTS near 0s, got {first_v:?}"
    );
    assert!(
        last_v >= Duration::from_millis(1500) && last_v < Duration::from_secs(4),
        "expected rebased final video PTS near 2s, got {last_v:?}"
    );

    let audio = capture.audio.first().expect("audio stream opened");
    assert!(!audio.pcm.is_empty(), "expected decoded audio samples");
    let first_a = audio
        .writes
        .first()
        .map(|&(pts, _)| pts)
        .expect("first audio write");
    assert!(
        first_a < Duration::from_millis(300),
        "expected rebased first audio PTS near 0s, got {first_a:?}"
    );
}

#[test]
fn seekable_broadcast_mpegts_with_large_start_pts_plays_and_seeks_relative_to_zero() {
    let bytes = make_broadcast_ts(4, BROADCAST_OFFSET_SECS);
    assert_raw_mpegts_starts_above(&bytes, 50_000.0);

    let path = tempfile("seekable_broadcast.ts");
    std::fs::write(&path, &bytes).expect("write seekable broadcast ts");

    let backend = Headless::new();
    let player = Player::open(
        path.to_str().unwrap(),
        backend.clone(),
        Arc::new(codecs::context()),
        PlayerOptions::default(), // realtime: true
        |_| {},
    );

    let playing = wait_for_state(
        &player,
        Duration::from_secs(6),
        "seekable broadcast TS startup",
        |st| !st.buffering && st.position >= Duration::from_millis(400),
    );
    assert!(
        playing.position < Duration::from_secs(3),
        "expected normalized startup position, got {:?}",
        playing.position
    );
    let dur = playing.duration.expect("seekable TS duration");
    assert!(
        dur >= Duration::from_secs(3) && dur <= Duration::from_secs(6),
        "expected ~4s relative duration, got {dur:?}"
    );

    // Seek to 2.0s relative to stream start (raw PTS ~50170s).
    let target = Duration::from_secs(2);
    player.seek(target);
    let final_state = wait_for_state(
        &player,
        Duration::from_secs(10),
        "seekable broadcast TS post-seek completion",
        |st| st.ended,
    );
    drop(player);
    remove_tempfile(&path);

    assert!(
        final_state.ended && final_state.error.is_none(),
        "state={final_state:?}"
    );
    let capture = backend.capture();
    let video = capture.video.first().expect("video stream opened");
    let flush_idx = *video.flushes.last().expect("video flush after seek");
    let post_seek = &video.pts[flush_idx..];
    assert!(
        post_seek.len() >= 30,
        "expected ~50 frames for 2s..4s after seek, got {}",
        post_seek.len()
    );
    assert!(
        post_seek[0] >= target && post_seek[0] < Duration::from_millis(2500),
        "post-seek first frame landed at {:?}, expected near {target:?}",
        post_seek[0]
    );
    let last = *post_seek.last().unwrap();
    assert!(
        last >= Duration::from_millis(3500) && last < Duration::from_secs(5),
        "post-seek final frame at {last:?}, expected near 4s"
    );
    let audio = capture.audio.first().expect("audio stream opened");
    assert!(!audio.pcm.is_empty(), "expected decoded audio samples");
}

#[test]
fn seekable_broadcast_mpegts_seek_before_first_packet_translates_target() {
    let bytes = make_broadcast_ts(4, BROADCAST_OFFSET_SECS);
    let path = tempfile("seek_before_first_packet.ts");
    std::fs::write(&path, &bytes).expect("write broadcast ts");

    let backend = Headless::new();
    let target = Duration::from_secs(2);
    let player = Player::open(
        path.to_str().unwrap(),
        backend.clone(),
        Arc::new(codecs::context()),
        PlayerOptions {
            realtime: false,
            ..PlayerOptions::default()
        },
        |_| {},
    );
    player.pause();
    player.seek(target);
    player.play();

    let final_state = wait_for_state(
        &player,
        Duration::from_secs(15),
        "seek-before-first-packet broadcast TS",
        |st| st.ended,
    );
    drop(player);
    remove_tempfile(&path);

    assert!(
        final_state.ended && final_state.error.is_none(),
        "state={final_state:?}"
    );
    let capture = backend.capture();
    let video = capture.video.first().expect("video stream opened");
    let flush_idx = video.flushes.last().copied().unwrap_or(0);
    let post_seek = &video.pts[flush_idx..];
    assert!(
        post_seek.len() >= 40,
        "expected ~50 frames from 2s..4s, got {} (pts={post_seek:?})",
        post_seek.len()
    );
    assert!(
        post_seek[0] >= target && post_seek[0] < Duration::from_millis(2500),
        "first frame after initial seek landed at {:?}, expected near {target:?}",
        post_seek[0]
    );
}

#[test]
fn seekable_mpegts_default_muxdelay_keeps_container_pts_unchanged() {
    // Standard ffmpeg MPEG-TS without `-output_ts_offset` carries ~1.4 s muxdelay.
    // Finite/seekable files below SEEKABLE_REBASE_THRESHOLD_SECS must keep their
    // exact container timestamps (as expected by seek_entry / intra_refresh tests).
    let bytes = make_broadcast_ts(2, "0");
    let ctx = codecs::context();
    let mut demux = ctx
        .containers
        .open_demuxer(
            "mpegts",
            Box::new(std::io::Cursor::new(bytes.clone())),
            &ctx.codecs,
        )
        .expect("open raw mpegts");
    let video_idx = demux
        .streams()
        .iter()
        .find(|s| s.params.media_type == MediaType::Video)
        .expect("video stream")
        .index;
    let raw_first = loop {
        let pkt = demux.next_packet().expect("raw video packet");
        if pkt.stream_index == video_idx {
            break Duration::from_secs_f64(pkt.time_base.seconds_of(pkt.pts.unwrap()));
        }
    };
    assert!(
        raw_first >= Duration::from_secs(1) && raw_first < Duration::from_secs(3),
        "expected standard ffmpeg ~1.4s muxdelay, got {raw_first:?}"
    );

    let path = tempfile("default_muxdelay.ts");
    std::fs::write(&path, &bytes).expect("write default muxdelay ts");

    let backend = Headless::new();
    let player = Player::open(
        path.to_str().unwrap(),
        backend.clone(),
        Arc::new(codecs::context()),
        PlayerOptions {
            realtime: false,
            ..PlayerOptions::default()
        },
        |_| {},
    );
    let final_state = wait_for_state(
        &player,
        Duration::from_secs(10),
        "seekable default-muxdelay TS",
        |st| st.ended,
    );
    drop(player);
    remove_tempfile(&path);

    assert!(
        final_state.ended && final_state.error.is_none(),
        "state={final_state:?}"
    );
    let capture = backend.capture();
    let video = capture.video.first().expect("video stream opened");
    let first_pts = video.pts.first().copied().expect("first video frame");
    assert!(
        first_pts.abs_diff(raw_first) < Duration::from_millis(2),
        "expected finite ~1.4s muxdelay TS to preserve container PTS {raw_first:?}, got {first_pts:?}"
    );
}
