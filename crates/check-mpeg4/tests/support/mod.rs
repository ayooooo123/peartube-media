//! Shared helpers for the `check-mpeg4` tests.

use oxideav_core::{Frame, MediaType};
use std::path::{Path, PathBuf};

/// One output frame: width, height, FFmpeg's name for its pixel format,
/// and the MD5 of its planes packed without stride (framemd5's layout).
pub type FrameSig = (u32, u32, String, String);

/// A generated fixture under `tests/fixtures`.
pub fn fixture(name: &str) -> PathBuf {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    assert!(
        path.is_file(),
        "missing generated fixture {} (see tests/fixtures/README)",
        path.display()
    );
    path
}

/// Our frames of the first video stream through the product registry:
/// each frame at the size and format its decoder reported for it.
pub fn our_frames(path: &Path) -> Vec<FrameSig> {
    let decoded = refcheck::decode(path, &[codecs::register_all], MediaType::Video, 0);
    decoded
        .frames
        .iter()
        .zip(&decoded.frame_video_layouts)
        .enumerate()
        .map(|(i, (frame, layout))| {
            let Frame::Video(v) = frame else {
                panic!("{}: frame {i} is not video", path.display())
            };
            let (Some((w, h)), Some(format)) = *layout else {
                panic!(
                    "{}: frame {i}: the decoder reported {layout:?}",
                    path.display()
                )
            };
            let planes: Vec<(usize, usize)> = (0..format.plane_count())
                .map(|p| {
                    (
                        format.plane_row_bytes(p, w).unwrap(),
                        format.plane_dimensions(p, w, h).unwrap().1 as usize,
                    )
                })
                .collect();
            (
                w,
                h,
                refcheck::ffmpeg_pix_fmt(format).to_string(),
                refcheck::md5_hex(&refcheck::pack(v, &planes)),
            )
        })
        .collect()
}
