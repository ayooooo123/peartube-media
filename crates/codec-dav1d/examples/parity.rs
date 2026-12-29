//! Decodes an AV1 file (IVF, or Matroska/WebM) with one backend and prints
//! the frame count, the MD5 of the planes of every frame in output order
//! (`dav1d --muxer md5` hashes the same bytes), and the decode time.
//!
//! ```sh
//! cargo run --release -p codec-dav1d --example parity -- <file> <dav1d|oxideav> [threads [max_frame_delay]]
//! ```
//!
//! `threads` 0 (the default) is one per CPU. `max_frame_delay` applies to
//! dav1d; leave it out for the backend's default. `PARITY_NO_MD5=1` skips
//! the hash, which otherwise bounds the frame rate at 4K.

use std::time::Instant;

use codec_dav1d::{Dav1dDecoder, Settings};
use oxideav_av1::ivf::IvfReader;
use oxideav_core::{
    CodecId, CodecParameters, Decoder, Error, ExecutionContext, Frame, Packet, RuntimeContext, TimeBase,
};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [path, backend, rest @ ..] = args.as_slice() else {
        eprintln!("usage: parity <file> <dav1d|oxideav> [threads [max_frame_delay]]");
        std::process::exit(2);
    };
    let threads: usize = rest.first().map_or(0, |s| s.parse().expect("threads"));
    let max_frame_delay: Option<u32> = rest.get(1).map(|s| s.parse().expect("max_frame_delay"));
    let (params, packets) = read(path);

    // dav1d stays concrete so a silent fallback to oxideav-av1 is caught.
    let mut dav1d = None;
    let mut oxideav = None;
    let decoder: &mut dyn Decoder = match backend.as_str() {
        "dav1d" => dav1d.insert(
            Dav1dDecoder::with_settings(&params, Settings { threads: Some(threads as u32), max_frame_delay })
                .expect("dav1d decoder"),
        ),
        "oxideav" => oxideav.insert(oxideav_av1::registry::make_decoder(&params).expect("oxideav-av1 decoder")).as_mut(),
        other => panic!("unknown backend {other}"),
    };
    decoder.set_execution_context(&if threads == 0 {
        ExecutionContext::auto()
    } else {
        ExecutionContext::with_threads(threads)
    });

    let hash = std::env::var_os("PARITY_NO_MD5").is_none_or(|v| v != "1");
    let start = Instant::now();
    let mut md5 = md5::Context::new();
    let mut frames = 0usize;
    let mut drain = |decoder: &mut dyn Decoder| loop {
        match decoder.receive_frame() {
            Ok(Frame::Video(frame)) => {
                frames += 1;
                if hash {
                    for plane in &frame.planes {
                        md5.consume(&plane.data);
                    }
                }
            }
            Ok(_) => {}
            Err(Error::NeedMore | Error::Eof) => break,
            Err(e) => panic!("decode: {e}"),
        }
    };
    for packet in &packets {
        decoder.send_packet(packet).expect("send_packet");
        drain(&mut *decoder);
    }
    decoder.flush().expect("flush");
    drain(&mut *decoder);
    let secs = start.elapsed().as_secs_f64();
    if dav1d.as_ref().is_some_and(|d| !d.uses_dav1d()) {
        eprintln!("parity: dav1d fell back to oxideav-av1");
        std::process::exit(1);
    }
    println!(
        "{backend} threads={threads} max_frame_delay={max_frame_delay:?} frames={frames} md5={:x} secs={secs:.3} fps={:.1}",
        md5.compute(),
        frames as f64 / secs
    );
}

/// The AV1 stream's parameters and packets.
fn read(path: &str) -> (CodecParameters, Vec<Packet>) {
    let bytes = std::fs::read(path).unwrap_or_else(|e| panic!("read {path}: {e}"));
    if bytes.starts_with(b"DKIF") {
        let frames = IvfReader::new(&bytes).expect("IVF header").read_all().expect("IVF frames");
        let time_base = TimeBase::new(1, 1000);
        let packets = frames
            .into_iter()
            .map(|f| {
                let mut p = Packet::new(0, time_base, f.payload);
                p.pts = Some(f.pts as i64);
                p
            })
            .collect();
        return (CodecParameters::video(CodecId::new("av1")), packets);
    }
    let mut ctx = RuntimeContext::new();
    oxideav_mkv::register(&mut ctx);
    let file = std::fs::File::open(path).expect("open");
    let mut demuxer = ctx.containers.open_demuxer("matroska", Box::new(file), &ctx.codecs).expect("demuxer");
    let stream = demuxer
        .streams()
        .iter()
        .find(|s| s.params.codec_id.as_str() == "av1")
        .expect("an AV1 stream")
        .clone();
    let mut packets = Vec::new();
    loop {
        match demuxer.next_packet() {
            Ok(p) if p.stream_index == stream.index => packets.push(p),
            Ok(_) => {}
            Err(Error::Eof) => break,
            Err(e) => panic!("demux: {e}"),
        }
    }
    (stream.params, packets)
}
