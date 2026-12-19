#![cfg(feature = "ffmpeg")]
#![forbid(unsafe_code)]

use oxideav_core::{
    CodecId, CodecParameters, DecodedFrame, Error, Frame, Packet, PixelFormat, RuntimeContext,
    TimeBase,
};

// A fresh black IDR with non-macroblock-aligned dimensions exercises both
// cropping and the copy out of FFmpeg's padded planes.
fn black_idr(size: &str, pts: i64) -> Packet {
    let out = std::process::Command::new(refcheck::system_ffmpeg())
        .args([
            "-v",
            "error",
            "-nostdin",
            "-f",
            "lavfi",
            "-i",
            &format!("color=black:s={size}"),
            "-frames:v",
            "1",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-f",
            "h264",
            "-",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Packet::new(0, TimeBase::new(1, 25), out.stdout).with_pts(pts)
}

#[test]
fn drain_reset_and_change_shape() {
    let mut ctx = RuntimeContext::new();
    player::ffmpeg::register(&mut ctx);
    let mut params = CodecParameters::video(CodecId::new("h264"));
    let mut decoder = ctx.codecs.first_decoder(&params).unwrap();
    let first = black_idr("34x26", 7);
    decoder.send_packet(&first).unwrap();
    decoder.reset().unwrap(); // discard a buffered frame without presenting it
    for (width, height, pts, generation) in [(34, 26, 19, 0), (52, 30, 82, 1)] {
        let packet = black_idr(&format!("{width}x{height}"), pts);
        decoder.send_packet(&packet).unwrap();
        decoder.flush().unwrap();
        if generation > 0 {
            let Frame::StreamParams(shape) = decoder.receive_frame().unwrap() else {
                panic!("missing shape change")
            };
            assert_eq!(shape.width.zip(shape.height), Some((width, height)));
        }
        let Frame::Video(frame) = decoder.receive_frame().unwrap() else {
            panic!("missing frame")
        };
        assert_eq!(frame.pts, Some(pts));
        assert_eq!(decoder.output_params_generation(), generation);
        assert_eq!(decoder.output_video_dimensions(), Some((width, height)));
        assert_eq!(decoder.output_pixel_format(), Some(PixelFormat::Yuv420P));
        assert_eq!(frame.planes.len(), 3);
        for (i, plane) in frame.planes.iter().enumerate() {
            let div = if i == 0 { 1 } else { 2 };
            assert_eq!(plane.stride, (width / div) as usize);
            assert_eq!(plane.data.len(), plane.stride * (height / div) as usize);
            assert!(
                plane
                    .data
                    .iter()
                    .all(|&b| b == if i == 0 { 16 } else { 128 })
            );
        }
        assert!(matches!(decoder.receive_frame(), Err(Error::Eof)));
        decoder.reset().unwrap();
    }
    // The padded buffer exceeds the cap, but the exact visible payload fits.
    // Exercise the fallback both directly and behind a shape-change event.
    const VISIBLE: usize = 34 * 26 * 3 / 2;
    params.limits = params.limits.with_max_alloc_bytes_per_frame(VISIBLE as u64);
    let mut exact = ctx.codecs.first_decoder(&params).unwrap();
    for (packet, shape_change) in [(&first, false), (&black_idr("32x24", 8), true)] {
        exact.send_packet(packet).unwrap();
        exact.flush().unwrap();
        if shape_change {
            assert!(matches!(exact.receive_decoded(), Ok(DecodedFrame::Owned(Frame::StreamParams(_)))));
        }
        let DecodedFrame::Owned(Frame::Video(frame)) = exact.receive_decoded().unwrap() else {
            panic!("padded buffers exceed the plane limit");
        };
        assert_eq!(frame.pts, packet.pts);
        let expected = if shape_change { 32 * 24 * 3 / 2 } else { VISIBLE };
        assert_eq!(frame.planes.iter().map(|p| p.data.capacity()).sum::<usize>(), expected);
        for (i, plane) in frame.planes.iter().enumerate() {
            assert!(plane.data.iter().all(|&b| b == if i == 0 { 16 } else { 128 }));
        }
        assert!(matches!(exact.receive_decoded(), Err(Error::Eof)));
        exact.reset().unwrap();
    }
    params.limits = params.limits.with_max_alloc_bytes_per_frame(VISIBLE as u64 - 1);
    let mut limited = ctx.codecs.first_decoder(&params).unwrap();
    limited.send_packet(&first).unwrap();
    limited.flush().unwrap();
    assert!(matches!(
        limited.receive_frame(),
        Err(Error::ResourceExhausted(_))
    ));
}

#[test]
fn picture_survives_reset_shape_change_and_decoder_drop() {
    let mut ctx = RuntimeContext::new();
    player::ffmpeg::register(&mut ctx);
    let params = CodecParameters::video(CodecId::new("h264"));
    let mut decoder = ctx.codecs.first_decoder(&params).unwrap();
    let first = black_idr("34x26", 19);
    decoder.send_packet(&first).unwrap();
    decoder.flush().unwrap();
    let DecodedFrame::Picture(picture) = decoder.receive_decoded().unwrap() else {
        panic!("expected decoder-backed picture")
    };
    assert!(matches!(decoder.receive_frame(), Err(Error::Eof)));
    decoder.reset().unwrap();

    let next = black_idr("52x30", 82);
    decoder.send_packet(&next).unwrap();
    decoder.flush().unwrap();
    assert!(matches!(
        decoder.receive_decoded(),
        Ok(DecodedFrame::Owned(Frame::StreamParams(_)))
    ));
    // The old API drains the same pending picture, not a second queue.
    let Frame::Video(owned) = decoder.receive_frame().unwrap() else {
        panic!("missing pending frame")
    };
    assert_eq!(owned.pts, Some(82));
    assert_eq!(owned.planes[0].data.len(), 52 * 30);
    assert!(matches!(decoder.receive_decoded(), Err(Error::Eof)));
    decoder.reset().unwrap();
    decoder.send_packet(&first).unwrap();
    decoder.flush().unwrap();
    assert!(matches!(decoder.receive_frame(), Ok(Frame::StreamParams(_))));
    decoder.reset().unwrap(); // discard the pending picture, not the held one
    assert!(matches!(decoder.receive_decoded(), Err(Error::NeedMore)));
    drop(decoder);

    std::thread::spawn(move || {
        assert_eq!(picture.pts(), Some(19));
        assert_eq!(picture.plane_count(), 3);
        assert!(picture.retained_bytes() >= 34 * 26 * 3 / 2);
        for (i, (width, height, value)) in [(34, 26, 16), (17, 13, 128), (17, 13, 128)]
            .into_iter()
            .enumerate()
        {
            assert_eq!(picture.rows(i), height);
            let expected = vec![value; width];
            for y in 0..height {
                assert_eq!(picture.row(i, y), Some(expected.as_slice()));
            }
            assert!(picture.row(i, height).is_none());
        }
        assert!(picture.row(3, 0).is_none());
        assert!(picture.row(usize::MAX, usize::MAX).is_none());
    })
    .join()
    .unwrap();
}

#[test]
fn headless_hashes_visible_rows_in_display_order() {
    use player::{Headless, Player, PlayerOptions};
    use std::io::Write;
    use std::process::{Command, Stdio};
    use std::sync::Arc;
    use std::time::Duration;

    // Lossless encode of distinct, nonuniform planes: the original bytes
    // are the oracle, including the last row of each cropped chroma plane.
    let path = std::env::temp_dir().join(format!("player-rows-{}.mkv", std::process::id()));
    let mut encoder = Command::new(refcheck::system_ffmpeg())
        .args([
            "-v", "error", "-n", "-f", "rawvideo", "-pix_fmt", "yuv420p", "-s", "34x26",
            "-framerate", "25", "-i", "pipe:0", "-c:v", "libx264", "-qp", "0",
        ])
        .arg(&path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = encoder.stdin.take().unwrap();
    let mut expected = Vec::new();
    for n in 0..4 {
        let pixels: Vec<u8> = (0..34 * 26 * 3 / 2)
            .map(|i| (i * 13 + n * 71) as u8)
            .collect();
        stdin.write_all(&pixels).unwrap();
        expected.push(format!("{:x}", md5::compute(pixels)));
    }
    drop(stdin);
    assert!(encoder.wait().unwrap().success());

    let mut ctx = RuntimeContext::new();
    player::ffmpeg::register(&mut ctx);
    codecs::register_all(&mut ctx);
    let backend = Headless::new();
    let player = Player::open(
        path.to_str().unwrap(),
        backend.clone(),
        Arc::new(ctx),
        PlayerOptions {
            realtime: false,
            ..PlayerOptions::default()
        },
        |_| {},
    );
    let state = player.wait();
    drop(player);
    std::fs::remove_file(path).unwrap();
    assert!(state.ended && state.error.is_none(), "{state:?}");
    let capture = backend.capture();
    let video = &capture.video[0];
    assert_eq!(video.frame_md5, expected);
    assert_eq!(video.pts, [0, 40, 80, 120].map(Duration::from_millis));
}
