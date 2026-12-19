#![cfg(feature = "ffmpeg")]
#![forbid(unsafe_code)]

use oxideav_core::{
    CodecId, CodecParameters, Error, Frame, Packet, PixelFormat, RuntimeContext, TimeBase,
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
    params.limits = params.limits.with_max_alloc_bytes_per_frame(34 * 26);
    let mut limited = ctx.codecs.first_decoder(&params).unwrap();
    limited.send_packet(&first).unwrap();
    limited.flush().unwrap();
    assert!(matches!(
        limited.receive_frame(),
        Err(Error::ResourceExhausted(_))
    ));
}
