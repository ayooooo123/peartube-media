//! dav1d against oxideav-av1 on the generated corpus (corpus/generate.sh,
//! PEARTUBE_CORPUS_DIR): `av1_opus.mkv`, `av1_grain.ivf` (film grain
//! synthesis, a keyframe every 10 frames) and `av1_odd.ivf` (321x179). The
//! frames, their planes and the output description must be identical; a seek
//! must give the frames of the full decode; a truncated or corrupt stream
//! must end without a panic or a hang and recover at the next keyframe. A
//! missing sample fails. Linking needs libdav1d: see scripts/build-dav1d.sh.

use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use codec_dav1d::{Dav1dDecoder, Settings};
use oxideav_av1::ivf::IvfReader;
use oxideav_av1::obu::{ObuIter, ObuType};
use oxideav_av1::sequence_header::parse_sequence_header;
use oxideav_core::{
    CodecId, CodecParameters, Decoder, Error, ExecutionContext, Frame, Packet, RuntimeContext, TimeBase, VideoFrame,
};

fn sample(name: &str) -> PathBuf {
    std::env::var_os("PEARTUBE_CORPUS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap()).join("projects/peartube-media-corpus"))
        .join(name)
}

/// The AV1 stream's parameters and packets, from IVF or from the Matroska
/// demuxer the player uses.
fn av1_packets(name: &str) -> (CodecParameters, Vec<Packet>) {
    let path = sample(name);
    let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    if bytes.starts_with(b"DKIF") {
        let frames = IvfReader::new(&bytes).expect("IVF header").read_all().expect("IVF frames");
        let packets = frames
            .into_iter()
            .map(|f| {
                let mut p = Packet::new(0, TimeBase::new(1, 25), f.payload);
                p.pts = Some(f.pts as i64);
                p
            })
            .collect();
        return (CodecParameters::video(CodecId::new("av1")), packets);
    }
    let mut ctx = RuntimeContext::new();
    oxideav_mkv::register(&mut ctx);
    let mut demuxer = ctx
        .containers
        .open_demuxer("matroska", Box::new(std::fs::File::open(&path).expect("open")), &ctx.codecs)
        .expect("demuxer");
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

/// Decodes as the player does: the thread budget first, every frame drained
/// after each packet, then a flush. Errors are counted, not fatal.
fn decode(decoder: &mut dyn Decoder, packets: &[Packet]) -> (Vec<VideoFrame>, usize) {
    decoder.set_execution_context(&ExecutionContext::auto());
    let mut frames = Vec::new();
    let mut errors = 0;
    let mut drain = |decoder: &mut dyn Decoder, errors: &mut usize| loop {
        match decoder.receive_frame() {
            Ok(Frame::Video(frame)) => frames.push(frame),
            Ok(_) => {}
            Err(Error::NeedMore | Error::Eof) => break,
            Err(_) => {
                *errors += 1;
                break;
            }
        }
    };
    for packet in packets {
        if decoder.send_packet(packet).is_err() {
            errors += 1;
        }
        drain(decoder, &mut errors);
    }
    if decoder.flush().is_err() {
        errors += 1;
    }
    drain(decoder, &mut errors);
    (frames, errors)
}

/// The dav1d decoder's frames, its error count and whether it still runs
/// dav1d, from a thread that must finish within a minute.
fn decode_dav1d(params: &CodecParameters, packets: Vec<Packet>) -> (Vec<VideoFrame>, usize, bool) {
    let params = params.clone();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut dav1d = Dav1dDecoder::new(&params).expect("dav1d decoder");
        let (frames, errors) = decode(&mut dav1d, &packets);
        tx.send((frames, errors, dav1d.uses_dav1d())).unwrap();
    });
    rx.recv_timeout(Duration::from_secs(60)).expect("the dav1d decoder panicked or hung")
}

fn decode_oxideav(params: &CodecParameters, packets: &[Packet]) -> Vec<VideoFrame> {
    let mut oxideav = oxideav_av1::registry::make_decoder(params).expect("oxideav-av1 decoder");
    let (frames, errors) = decode(oxideav.as_mut(), packets);
    assert_eq!(errors, 0, "oxideav-av1 errors");
    frames
}

fn assert_same_frames(ours: &[VideoFrame], theirs: &[VideoFrame], what: &str) {
    assert!(!theirs.is_empty(), "{what}: no frames");
    assert_eq!(ours.len(), theirs.len(), "{what}: frame count");
    for (i, (a, b)) in ours.iter().zip(theirs).enumerate() {
        assert_eq!(a.pts, b.pts, "{what}: frame {i} pts");
        assert_eq!(a.planes.len(), b.planes.len(), "{what}: frame {i} plane count");
        for (p, (x, y)) in a.planes.iter().zip(&b.planes).enumerate() {
            assert_eq!(x.stride, y.stride, "{what}: frame {i} plane {p} stride");
            assert!(x.data == y.data, "{what}: frame {i} plane {p} samples differ");
        }
    }
}

/// Decodes `name` with both backends and compares frames and descriptions.
fn assert_matches(name: &str) -> (CodecParameters, Vec<Packet>, Vec<VideoFrame>) {
    let (params, packets) = av1_packets(name);
    let mut dav1d = Dav1dDecoder::new(&params).expect("dav1d decoder");
    let (ours, errors) = decode(&mut dav1d, &packets);
    assert_eq!(errors, 0, "{name}: dav1d errors");
    assert!(dav1d.uses_dav1d(), "{name}: dav1d fell back to oxideav-av1");
    let mut oxideav = oxideav_av1::registry::make_decoder(&params).expect("oxideav-av1 decoder");
    let (theirs, errors) = decode(oxideav.as_mut(), &packets);
    assert_eq!(errors, 0, "{name}: oxideav-av1 errors");
    assert_same_frames(&ours, &theirs, name);
    let (a, b) = (dav1d.output_params().expect("dav1d params"), oxideav.output_params().expect("oxideav params"));
    assert_eq!((a.width, a.height), (b.width, b.height), "{name}: size");
    assert_eq!(a.pixel_format, b.pixel_format, "{name}: pixel format");
    assert_eq!(a.color_signal, b.color_signal, "{name}: colour");
    assert_eq!(a.frame_rate, b.frame_rate, "{name}: frame rate");
    assert_eq!(dav1d.output_params_generation(), oxideav.output_params_generation(), "{name}: generation");
    (params, packets, ours)
}

/// The first sequence header in `packets`.
fn sequence_header(packets: &[Packet]) -> oxideav_av1::sequence_header::SequenceHeader {
    packets
        .iter()
        .flat_map(|p| ObuIter::new(&p.data).map_while(|o| o.ok()))
        .find(|o| o.obu_type == ObuType::SequenceHeader)
        .map(|o| parse_sequence_header(o.payload).expect("sequence header"))
        .expect("a sequence header")
}

/// The packets that start with a sequence header: the encoders put one ahead
/// of every key frame.
fn keyframes(packets: &[Packet]) -> Vec<usize> {
    (0..packets.len())
        .filter(|&i| {
            ObuIter::new(&packets[i].data)
                .map_while(|o| o.ok())
                .any(|o| o.obu_type == ObuType::SequenceHeader)
        })
        .collect()
}

/// The frames of `frames` with presentation times in `range`.
fn in_pts(frames: &[VideoFrame], range: std::ops::Range<i64>) -> Vec<VideoFrame> {
    frames.iter().filter(|f| f.pts.is_some_and(|t| range.contains(&t))).cloned().collect()
}

#[test]
fn matroska_matches_oxideav() {
    assert_matches("av1_opus.mkv");
}

#[test]
fn film_grain_matches_oxideav() {
    let (_, packets, _) = assert_matches("av1_grain.ivf");
    assert!(sequence_header(&packets).film_grain_params_present, "the sample has no film grain");
}

#[test]
fn odd_size_matches_oxideav() {
    let (_, packets, frames) = assert_matches("av1_odd.ivf");
    let seq = sequence_header(&packets);
    assert_eq!((seq.max_frame_width_minus_1 + 1, seq.max_frame_height_minus_1 + 1), (321, 179));
    // 321x179 4:2:0: 161x90 chroma.
    assert_eq!(frames[0].planes.iter().map(|p| p.data.len()).collect::<Vec<_>>(), [321 * 179, 161 * 90, 161 * 90]);
}

/// A seek builds a fresh decoder and starts at a key frame: both backends
/// return the frames that the full decode returned for those times.
#[test]
fn seek_matches_full_decode() {
    let (params, packets, full) = assert_matches("av1_grain.ivf");
    let keys = keyframes(&packets);
    assert!(keys.len() >= 3, "keyframes at {keys:?}");
    for &k in &keys[1..] {
        let from = packets[k].pts.unwrap();
        let (ours, errors, dav1d) = decode_dav1d(&params, packets[k..].to_vec());
        assert_eq!(errors, 0, "seek to {from}: dav1d errors");
        assert!(dav1d, "seek to {from}: dav1d fell back");
        let theirs = decode_oxideav(&params, &packets[k..]);
        assert_same_frames(&ours, &theirs, &format!("seek to {from}, dav1d against oxideav-av1"));
        assert_same_frames(&ours, &in_pts(&full, from..i64::MAX), &format!("seek to {from}, against the full decode"));
    }
}

/// The stream ends in the middle of a frame: dav1d fails on it, the decoder
/// falls back without a panic or a hang, and every frame it returns is the
/// full decode's.
#[test]
fn truncated_stream_ends_cleanly() {
    let (params, packets, full) = assert_matches("av1_grain.ivf");
    let cut = packets.len() * 55 / 100;
    let mut damaged = packets[..cut].to_vec();
    let mut last = packets[cut].clone();
    last.data.truncate(last.data.len() / 2);
    damaged.push(last);
    let (ours, errors, dav1d) = decode_dav1d(&params, damaged);
    assert!(errors > 0 || !dav1d, "the truncated frame went unnoticed");
    assert!(!ours.is_empty(), "no frames before the cut");
    for frame in &ours {
        let same = in_pts(&full, frame.pts.unwrap()..frame.pts.unwrap() + 1);
        assert_same_frames(std::slice::from_ref(frame), &same, &format!("frame at {:?}", frame.pts));
    }
}

/// One frame in the middle of a group is cut in half, which dav1d rejects:
/// the decoder switches to oxideav-av1 with good packets still to come. The
/// frames before the damage are the full decode's, none comes twice or out of
/// order, and the decode is the full decode's again from the next key frame.
#[test]
fn mid_stream_failure_falls_back_without_repeats() {
    let (params, packets, full) = assert_matches("av1_grain.ivf");
    let keys = keyframes(&packets);
    let (start, next) = (keys[1], keys[2]);
    let bad = start + (next - start) / 2;
    let mut damaged = packets.clone();
    let half = damaged[bad].data.len() / 2;
    damaged[bad].data.truncate(half);
    let (ours, _, uses_dav1d) = decode_dav1d(&params, damaged);
    assert!(!uses_dav1d, "dav1d accepted the cut frame");
    let pts: Vec<i64> = ours.iter().map(|f| f.pts.expect("pts")).collect();
    assert!(pts.windows(2).all(|w| w[0] < w[1]), "pts repeat or go back: {pts:?}");
    let bad_pts = packets[bad].pts.unwrap();
    let next_pts = packets[next].pts.unwrap();
    assert_same_frames(&in_pts(&ours, 0..bad_pts), &in_pts(&full, 0..bad_pts), "before the cut frame");
    assert_same_frames(
        &in_pts(&ours, next_pts..i64::MAX),
        &in_pts(&full, next_pts..i64::MAX),
        "from the next key frame on",
    );
}

/// dav1d refuses its settings (more than 256 threads): the decoder opens
/// oxideav-av1 instead, and the frames are the full decode's.
#[test]
fn open_failure_falls_back() {
    let (params, packets, full) = assert_matches("av1_grain.ivf");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let settings = Settings { threads: Some(257), max_frame_delay: None };
        let mut dav1d = Dav1dDecoder::with_settings(&params, settings).expect("decoder");
        let (frames, errors) = decode(&mut dav1d, &packets);
        tx.send((frames, errors, dav1d.uses_dav1d())).unwrap();
    });
    let (ours, errors, uses_dav1d) = rx.recv_timeout(Duration::from_secs(60)).expect("panicked or hung");
    assert!(!uses_dav1d, "dav1d opened with 257 threads");
    assert_eq!(errors, 0, "errors");
    assert_same_frames(&ours, &full, "oxideav-av1 after the failed open");
}

/// One frame in the middle of a group is corrupt: no panic or hang, the
/// groups before it are intact, and the decode is the full decode's again
/// from the next key frame on.
#[test]
fn corrupt_frame_recovers_at_next_keyframe() {
    let (params, packets, full) = assert_matches("av1_grain.ivf");
    let keys = keyframes(&packets);
    let (start, next) = (keys[1], keys[2]);
    let bad = start + (next - start) / 2;
    let mut damaged = packets.clone();
    let data = &mut damaged[bad].data;
    let half = data.len() / 2;
    for b in &mut data[half..] {
        *b ^= 0x5A;
    }
    let (ours, _, _) = decode_dav1d(&params, damaged);
    let (start_pts, next_pts) = (packets[start].pts.unwrap(), packets[next].pts.unwrap());
    assert_same_frames(&in_pts(&ours, 0..start_pts), &in_pts(&full, 0..start_pts), "before the damaged group");
    assert_same_frames(
        &in_pts(&ours, next_pts..i64::MAX),
        &in_pts(&full, next_pts..i64::MAX),
        "from the next key frame on",
    );
}
