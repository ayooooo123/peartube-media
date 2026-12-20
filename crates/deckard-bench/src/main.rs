//! Drive the Rust player as an app does, with a headless output.
//! `play` and `resume` use the media clock. Other modes run unpaced.
//!
//!   ptdrive open   <url>             open to the first video frame shown
//!   ptdrive seek   <url> <seconds>   exact seek on an open playback: request
//!                                    to the first frame shown at or after it
//!   ptdrive resume <url> <seconds>   paused seek, then play to the next frame
//!   ptdrive decode <url> <frames>    playback rate and CPU over `frames`
//!                                    frames after the warm-up
//!   ptdrive play   <url>             first frame, CPU, drops and pacing to EOF
//!   ptdrive verify <url>             PTS and hash of every frame, untimed
//!
//! `decoded` counts the frames the video decoder output in the measured span
//! (a counting wrapper around the registered factory).

use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use oxideav_core::arena;
use oxideav_core::{
    AudioFormat, CodecId, CodecInfo, CodecParameters, Decoder, DecoderFactory, ExecutionContext, Frame, Packet,
    PixelFormat, Result, RuntimeContext, SharedPacket,
};
use player::clock::current_monotonic_ns;
use player::{Event, Headless, Player, PlayerOptions};

/// Video codecs whose decoders are counted.
const COUNTED: [&str; 4] = ["av1", "h264", "h265", "hevc"];
/// Their factories in the player's own registry.
static ORIGINAL: LazyLock<[Option<DecoderFactory>; 4]> = LazyLock::new(|| {
    let stock = codecs::context();
    COUNTED.map(|id| stock.codecs.implementations(&CodecId::new(id)).iter().find_map(|imp| imp.make_decoder))
});
/// When each counted decoder output a video frame (CLOCK_MONOTONIC ns, the
/// clock the headless sink stamps frames with).
static OUTPUT_AT: Mutex<Vec<i64>> = Mutex::new(Vec::new());

fn counted<const I: usize>(params: &CodecParameters) -> Result<Box<dyn Decoder>> {
    let make = ORIGINAL[I].expect("wrapper registered without its factory");
    Ok(Box::new(Counting(make(params)?)))
}

struct Counting(Box<dyn Decoder>);

fn note_output() {
    OUTPUT_AT.lock().unwrap().push(current_monotonic_ns());
}

impl Decoder for Counting {
    fn codec_id(&self) -> &CodecId { self.0.codec_id() }
    fn send_packet(&mut self, packet: &Packet) -> Result<()> { self.0.send_packet(packet) }
    fn send_shared_packet(&mut self, packet: SharedPacket) -> Result<()> { self.0.send_shared_packet(packet) }
    fn receive_frame(&mut self) -> Result<Frame> {
        let frame = self.0.receive_frame()?;
        if matches!(frame, Frame::Video(_)) {
            note_output();
        }
        Ok(frame)
    }
    fn receive_decoded(&mut self) -> Result<oxideav_core::DecodedFrame> {
        use oxideav_core::DecodedFrame;
        let frame = self.0.receive_decoded()?;
        if matches!(frame, DecodedFrame::Picture(_) | DecodedFrame::Owned(Frame::Video(_))) {
            note_output();
        }
        Ok(frame)
    }
    fn receive_arena_frame(&mut self) -> Result<arena::sync::Frame> {
        let frame = self.0.receive_arena_frame()?;
        note_output();
        Ok(frame)
    }
    fn flush(&mut self) -> Result<()> { self.0.flush() }
    fn reset(&mut self) -> Result<()> { self.0.reset() }
    fn set_execution_context(&mut self, ctx: &ExecutionContext) { self.0.set_execution_context(ctx) }
    fn output_pixel_format(&self) -> Option<PixelFormat> { self.0.output_pixel_format() }
    fn output_video_dimensions(&self) -> Option<(u32, u32)> { self.0.output_video_dimensions() }
    fn output_audio_format(&self) -> Option<AudioFormat> { self.0.output_audio_format() }
    fn output_params(&self) -> Option<CodecParameters> { self.0.output_params() }
    fn output_params_generation(&self) -> u64 { self.0.output_params_generation() }
}

/// The player's registry with the video decoders of `COUNTED` wrapped:
/// decoder factories are first-registered-wins.
fn context() -> RuntimeContext {
    let wrappers: [DecoderFactory; 4] = [counted::<0>, counted::<1>, counted::<2>, counted::<3>];
    let mut ctx = RuntimeContext::new();
    for (i, id) in COUNTED.iter().enumerate() {
        if ORIGINAL[i].is_some() {
            ctx.codecs.register(CodecInfo::new(CodecId::new(*id)).decoder(wrappers[i]));
        }
    }
    codecs::register_all(&mut ctx);
    ctx
}

fn cpu_ms() -> f64 {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: getrusage fills the struct it is given.
    let usage = unsafe {
        libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr());
        usage.assume_init()
    };
    let ms = |t: libc::timeval| t.tv_sec as f64 * 1e3 + t.tv_usec as f64 / 1e3;
    ms(usage.ru_utime) + ms(usage.ru_stime)
}

fn decoded_between(from: i64, to: i64) -> usize {
    OUTPUT_AT.lock().unwrap().iter().filter(|&&at| at > from && at <= to).count()
}

struct Run {
    player: Player,
    backend: Arc<Headless>,
    events: Receiver<Event>,
    opened_at: i64,
}

impl Run {
    fn open(url: &str, md5_frames: usize, realtime: bool) -> Run {
        let ctx = Arc::new(context());
        let backend = Headless::new();
        backend.set_frame_md5_limit(Some(md5_frames));
        let (tx, events) = std::sync::mpsc::channel();
        let opened_at = current_monotonic_ns();
        let player = Player::open(url, backend.clone(), ctx,
            PlayerOptions { realtime, ..PlayerOptions::default() },
            move |event| {
                // The receiver is gone only once the run is over; later events are moot.
                if tx.send(event).is_err() {}
            });
        Run { player, backend, events, opened_at }
    }

    /// Polls the capture until `done(frames, flushes, frames before the last
    /// flush)` or the playback ends; false when it ended first.
    fn wait(&self, done: impl Fn(usize, usize, usize) -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(900);
        loop {
            let (frames, flushes, at_flush) = self.backend.video_progress();
            if done(frames, flushes, at_flush) {
                return true;
            }
            match self.events.try_recv() {
                Ok(Event::Error(error)) => fail(&error),
                Ok(Event::Ended) => return done(frames, flushes, at_flush),
                Ok(Event::Changed) | Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => fail("player gone"),
            }
            if Instant::now() > deadline {
                fail("timed out");
            }
            std::thread::sleep(Duration::from_micros(200));
        }
    }
}

fn fail(why: &str) -> ! {
    println!("RESULT error={}", why.replace(char::is_whitespace, "_"));
    std::process::exit(1)
}

/// No polling or frame hashing in the paced measurement. Include opening,
/// drain and shutdown in CPU time; check pixels in a separate pass.
fn playback(url: &str, verify: bool) {
    let ctx = Arc::new(codecs::context());
    let backend = Headless::new();
    if !verify {
        backend.set_frame_md5_limit(Some(0));
    }
    let cpu = cpu_ms();
    let start = current_monotonic_ns();
    let player = Player::open(url, backend.clone(), ctx,
        PlayerOptions { realtime: !verify, ..PlayerOptions::default() }, |_| {});
    let state = player.wait();
    drop(player);
    let wall_ms = (current_monotonic_ns() - start) as f64 / 1e6;
    let cpu_ms = cpu_ms() - cpu;
    if let Some(e) = state.error {
        fail(&e);
    }
    if !state.ended {
        fail("incomplete_playback");
    }
    let capture = backend.capture();
    let v = capture.video.first().filter(|v| !v.pts.is_empty()).unwrap_or_else(|| fail("no_video_frame"));
    if verify {
        for (pts, hash) in v.pts.iter().zip(&v.frame_md5) {
            println!("{} {hash}", pts.as_nanos());
        }
        return;
    }
    // Compare with each actual PTS interval, including variable frame rates.
    let mut errors: Vec<_> = v.shown_at.windows(2).zip(v.pts.windows(2)).map(|(wall, pts)| {
        let expected = pts[1].as_nanos() as i128 - pts[0].as_nanos() as i128;
        (i128::from(wall[1] - wall[0]) - expected).unsigned_abs()
    }).collect();
    if errors.is_empty() {
        fail("need_two_frames");
    }
    errors.sort_unstable();
    let p95 = errors[(errors.len() * 95).div_ceil(100) - 1];
    println!("RESULT first_ms={:.3} wall_ms={wall_ms:.3} cpu_ms={cpu_ms:.3} frames={} dropped={} jitter_p95_ms={:.3} jitter_max_ms={:.3}",
        (v.shown_at[0] - start) as f64 / 1e6, v.pts.len(), state.dropped_frames,
        p95 as f64 / 1e6, *errors.last().unwrap() as f64 / 1e6);
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let arg = |i: usize| args.get(i).map(String::as_str).unwrap_or_else(|| fail("usage: ptdrive open|seek|resume|decode|play|verify <url> [seconds|frames]"));
    let url = arg(2);
    match arg(1) {
        "play" | "verify" => playback(url, arg(1) == "verify"),
        "open" => {
            let run = Run::open(url, 1, false);
            if !run.wait(|frames, _, _| frames >= 1) {
                fail("no_video_frame");
            }
            let capture = run.backend.capture();
            let video = &capture.video[0];
            let shown = video.shown_at[0];
            println!("RESULT ms={:.3} decoded={} pts={:.6} md5={}",
                (shown - run.opened_at) as f64 / 1e6, decoded_between(run.opened_at, shown),
                video.pts[0].as_secs_f64(), video.frame_md5[0]);
        }
        "seek" | "resume" => {
            let resume = arg(1) == "resume";
            let target = Duration::from_secs_f64(arg(3).parse().unwrap_or_else(|_| fail("bad seconds")));
            let run = Run::open(url, if resume { 2 } else { 1 }, resume);
            if !run.wait(|frames, _, _| frames >= 1) {
                fail("no_video_frame");
            }
            // Paused, the pipelines fill and go idle; the seek then starts
            // from rest, as a user's seek on a paused or steady playback.
            run.player.pause();
            std::thread::sleep(Duration::from_millis(300));
            let (_, flushes, _) = run.backend.video_progress();
            let asked_at = current_monotonic_ns();
            run.player.seek(target);
            if !resume {
                run.player.play();
            }
            if !run.wait(|frames, now_flushes, at_flush| now_flushes > flushes && frames > at_flush) {
                fail("no_frame_after_seek");
            }
            if resume {
                let (frames, _, at_flush) = run.backend.video_progress();
                if frames != at_flush + 1 {
                    fail("advanced_while_paused");
                }
                let play_at = current_monotonic_ns();
                run.player.play();
                if !run.wait(|n, _, _| n > frames) {
                    fail("no_frame_after_resume");
                }
                let capture = run.backend.capture();
                let video = &capture.video[0];
                let shown = video.shown_at[frames];
                if shown < play_at {
                    fail("resumed_before_play");
                }
                println!("RESULT seek_ms={:.3} resume_ms={:.3} pts={:.6} md5={} next_pts={:.6} next_md5={}",
                    (video.shown_at[at_flush] - asked_at) as f64 / 1e6, (shown - play_at) as f64 / 1e6,
                    video.pts[at_flush].as_secs_f64(), video.frame_md5[at_flush],
                    video.pts[frames].as_secs_f64(), video.frame_md5[frames]);
                return;
            }
            let capture = run.backend.capture();
            let video = &capture.video[0];
            let landed = *video.flushes.last().unwrap();
            let shown = video.shown_at[landed];
            println!("RESULT ms={:.3} decoded={} pts={:.6} md5={}",
                (shown - asked_at) as f64 / 1e6, decoded_between(asked_at, shown),
                video.pts[landed].as_secs_f64(), video.frame_md5[landed]);
        }
        "decode" => {
            let want: usize = arg(3).parse().unwrap_or_else(|_| fail("bad frames"));
            let run = Run::open(url, 16, false);
            // shown_at is taken before hashing. Start on the first un-hashed
            // frame so neither clock includes a hash.
            if !run.wait(|frames, _, _| frames > 16) {
                fail("incomplete_warmup");
            }
            let cpu_start = cpu_ms();
            if !run.wait(|frames, _, _| frames.saturating_sub(17) >= want) {
                fail("incomplete_decode");
            }
            let cpu = cpu_ms() - cpu_start;
            let capture = run.backend.capture();
            let video = &capture.video[0];
            let (first_at, last_at) = (video.shown_at[16], video.shown_at[16 + want]);
            let md5: Vec<&str> = video.frame_md5.iter().take(16).map(String::as_str).collect();
            println!("RESULT ms={:.3} fps={:.3} frames={want} decoded={} cpu_ms={cpu:.1} md5={}",
                (last_at - first_at) as f64 / 1e6, want as f64 * 1e9 / (last_at - first_at) as f64,
                decoded_between(first_at, last_at), md5.join(","));
        }
        _ => fail("unknown mode"),
    }
    // The measurement is printed; skip the teardown.
    std::process::exit(0)
}
