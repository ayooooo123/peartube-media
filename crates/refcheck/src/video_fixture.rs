//! Small software playback fixtures encoded and muxed entirely in Rust.

use oxideav_core::{CodecOptions, CodecParameters, Frame, Muxer, PixelFormat, Rational, StreamInfo, TimeBase, VideoFrame, VideoPlane};
use oxideav_mkv::mux::MkvMuxer;
use std::{fs::File, path::Path};

/// Write a 64×48 AVC track, with one flat luma value per picture in display order.
pub fn h264_mkv(path: &Path, rate: u32, gop: u32, bframes: u32, luma: impl IntoIterator<Item = u8>) {
    let mut params = CodecParameters::video("h264".into());
    params.width = Some(64);
    params.height = Some(48);
    params.pixel_format = Some(PixelFormat::Yuv420P);
    params.frame_rate = Some(Rational::new(rate.into(), 1));
    params.options = CodecOptions::new()
        .set("format", "avcc")
        .set("gop", gop.to_string())
        .set("bframes", bframes.to_string())
        .set("qp", "12");
    let mut encoder = oxideav_h264::h264_encoder::make_encoder(&params).unwrap();
    let stream = StreamInfo {
        index: 0,
        params: encoder.output_params().clone(),
        time_base: TimeBase::new(1, rate.into()),
        start_time: Some(0),
        duration: None,
    };
    let mut mux = MkvMuxer::new_matroska(Box::new(File::create(path).unwrap()), &[stream]).unwrap();
    mux.with_key_frame_clusters(true).unwrap();
    mux.with_duration_finalization().unwrap();
    mux.write_header().unwrap();
    let mut input = Frame::Video(VideoFrame {
        pts: None,
        planes: vec![
            VideoPlane { stride: 64, data: vec![0; 64 * 48] },
            VideoPlane { stride: 32, data: vec![128; 32 * 24] },
            VideoPlane { stride: 32, data: vec![128; 32 * 24] },
        ],
    });
    let mut sent = 0;
    let mut written = 0;
    for sample in luma.into_iter().map(Some).chain([None]) {
        if let Some(y) = sample {
            let Frame::Video(video) = &mut input else { unreachable!() };
            video.pts = Some(sent);
            video.planes[0].data.fill(y);
            encoder.send_frame(&input).unwrap();
            sent += 1;
        } else {
            encoder.flush().unwrap();
        }
        while let Ok(mut packet) = encoder.receive_packet() {
            // The encoder adds one presentation tick when reordering. MKV
            // stores PTS, not DTS; start every fixture at the same origin.
            if bframes != 0 {
                packet.pts = packet.pts.map(|p| p - 1);
            }
            mux.write_packet(&packet).unwrap();
            written += 1;
        }
    }
    assert_eq!(written, sent);
    mux.write_trailer().unwrap();
}
