//! A paused backwards scrub must display a real decoded frame without
//! feeding the new decoder until play. Compare each landing and the whole
//! resumed segment with uninterrupted playback, not just the seek clock.

use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use oxideav_core::{CodecId, CodecInfo, CodecParameters, Decoder, Frame, Packet, PixelFormat, RuntimeContext};
use player::{Headless, Player, PlayerOptions};

// Each seek constructs a fresh software decoder. This binary runs one test.
static SENT: AtomicUsize = AtomicUsize::new(0);
struct Counted(Box<dyn Decoder>);

impl Decoder for Counted {
    fn codec_id(&self) -> &CodecId { self.0.codec_id() }
    fn send_packet(&mut self, packet: &Packet) -> oxideav_core::Result<()> {
        SENT.fetch_add(1, Ordering::SeqCst);
        self.0.send_packet(packet)
    }
    fn receive_frame(&mut self) -> oxideav_core::Result<Frame> { self.0.receive_frame() }
    fn receive_decoded(&mut self) -> oxideav_core::Result<oxideav_core::DecodedFrame> {
        self.0.receive_decoded()
    }
    fn flush(&mut self) -> oxideav_core::Result<()> { self.0.flush() }
    fn reset(&mut self) -> oxideav_core::Result<()> { self.0.reset() }
    fn output_video_dimensions(&self) -> Option<(u32, u32)> { self.0.output_video_dimensions() }
    fn output_pixel_format(&self) -> Option<PixelFormat> { self.0.output_pixel_format() }
}

fn counted(params: &CodecParameters) -> oxideav_core::Result<Box<dyn Decoder>> {
    SENT.store(0, Ordering::SeqCst);
    Ok(Box::new(Counted(codecs::context().codecs.first_decoder(params)?)))
}

#[cfg(feature = "ffmpeg")]
fn native(params: &CodecParameters) -> oxideav_core::Result<Box<dyn Decoder>> {
    let mut ctx = RuntimeContext::new();
    player::ffmpeg::register(&mut ctx);
    SENT.store(0, Ordering::SeqCst);
    Ok(Box::new(Counted(ctx.codecs.first_decoder(params)?)))
}

fn wait(player: &Player, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        let state = player.state();
        assert!(state.error.is_none() && Instant::now() < deadline, "{state:?}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn backwards_scrub_reuses_preroll_then_resumes_once_at_the_right_picture() {
    for (name, bframes) in [("scrub", "bframes=0"), ("scrub_sparse", "bframes=2:b-adapt=0:b-pyramid=none")] {
        scrub(name, bframes, counted, false);
        #[cfg(feature = "ffmpeg")]
        scrub(name, bframes, native, false);
    }
    #[cfg(feature = "ffmpeg")]
    scrub("scrub_eviction", "bframes=0", native, true);
}

fn scrub(name: &str, bframes: &str, decoder: oxideav_core::DecoderFactory, eviction: bool) {
    let size = if eviction { "1920x1080" } else { "128x80" };
    let path = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}.mkv"));
    assert!(Command::new(refcheck::system_ffmpeg())
        .args(["-nostdin", "-v", "error", "-y", "-f", "lavfi", "-i", &format!("testsrc2=size={size}:rate=10:duration=3.2"),
            "-c:v", "libx264", "-x264-params", &format!("keyint=20:scenecut=0:{bframes}")])
        .arg(&path).status().unwrap().success());
    let url = path.to_str().unwrap();
    let mut ctx = RuntimeContext::new();
    ctx.codecs.register(CodecInfo::new(CodecId::new("h264")).decoder(decoder));
    codecs::register_all(&mut ctx);
    let ctx = Arc::new(ctx);
    let reference = Headless::new();
    let reference_ctx = if eviction { ctx.clone() } else { Arc::new(codecs::context()) };
    let uninterrupted = Player::open(url, reference.clone(), reference_ctx,
        PlayerOptions { realtime: false, ..PlayerOptions::default() }, |_| {});
    wait(&uninterrupted, || uninterrupted.state().ended);
    drop(uninterrupted);
    let reference = &reference.capture().video[0];
    assert_eq!(reference.pts.len(), 32);

    let open = || {
        let backend = Headless::new();
        let player = Player::open(url, backend.clone(), ctx.clone(), PlayerOptions::default(), |_| {});
        player.pause();
        wait(&player, || backend.video_progress().0 > 0);
        (player, backend)
    };
    let seek = |player: &Player, backend: &Headless, ms: u64, hit: bool| {
        let target = Duration::from_millis(ms);
        let (_, before, _) = backend.video_progress();
        let start = Instant::now();
        player.seek(target);
        wait(player, || {
            let (n, flushes, index) = backend.video_progress();
            flushes > before && n > index && !player.state().buffering
        });
        let packets = SENT.load(Ordering::SeqCst);
        let video = &backend.capture().video[0];
        let index = *video.flushes.last().unwrap();
        let expected = reference.pts.partition_point(|&pts| pts < target);
        eprintln!("{ms} ms: {packets} packets, {:?} to observed landing", start.elapsed());
        assert_eq!(video.pts[index], reference.pts[expected]);
        assert_eq!(video.frame_md5[index], reference.frame_md5[expected]);
        assert_eq!(packets == 0, hit, "seek to {ms} ms");
        (index, expected)
    };
    let (player, backend) = open();
    seek(&player, &backend, 1650, false);
    if bframes != "bframes=0" {
        seek(&player, &backend, 900, true); // reference P
        // B pictures 4 and 5 were skipped: don't substitute P picture 6.
        seek(&player, &backend, 410, false);
        return;
    }
    if eviction {
        // Seventeen native 1080p pictures exceed 32 MiB but not the 64-picture
        // count cap. Recent pictures hit; the oldest must be decoded again.
        seek(&player, &backend, 1410, true);
        seek(&player, &backend, 100, false);
        return;
    }
    seek(&player, &backend, 1010, true); // between frame timestamps
    seek(&player, &backend, 800, true); // supersedes the pending restart
    // Even an identical track and key packet in a second session must miss.
    let (other, sink) = open();
    seek(&other, &sink, 600, false);
    drop(other);
    seek(&player, &backend, 600, true);
    seek(&player, &backend, 2850, false); // different GOP, no stale preview
    let (start, expected) = seek(&player, &backend, 2450, true);
    player.play();
    wait(&player, || player.state().ended);
    let video = &backend.capture().video[0];
    assert_eq!(&video.pts[start..], &reference.pts[expected..]);
    assert_eq!(&video.frame_md5[start..], &reference.frame_md5[expected..]);
}
