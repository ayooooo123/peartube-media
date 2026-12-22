//! Frame-MD5 fixtures for the generated MPEG-4 Part 2 streams, for CI: the
//! product registry's decode (the forked `oxideav-mpeg4video` in
//! ecosystem-compat mode behind the m4v demuxer) against expected frames
//! recorded from the pinned FFmpeg 2da55bf on its C IDCT path
//! (`-cpuflags 0`). Each expected file is `tests/fixtures/frame_md5/<stem>.txt`:
//! one line per frame `<width>,<height>,<pix_fmt>,<md5>`; see
//! `tests/fixtures/README`. These run without FFmpeg.

mod support;

use std::fs;
use std::path::Path;

use support::{FrameSig, fixture, our_frames};

fn expected(stem: &str) -> Vec<FrameSig> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/frame_md5")
        .join(format!("{stem}.txt"));
    let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let fields: Vec<&str> = l.split(',').collect();
            assert_eq!(fields.len(), 4, "{}: {l}", path.display());
            (
                fields[0].parse().unwrap(),
                fields[1].parse().unwrap(),
                fields[2].to_string(),
                fields[3].to_string(),
            )
        })
        .collect()
}

fn check(stem: &str) {
    let path = fixture(&format!("{stem}.m4v"));
    let expected = expected(stem);
    let ours = our_frames(&path);
    let first = ours.iter().zip(&expected).position(|(a, b)| a != b);
    assert!(
        ours.len() == expected.len() && first.is_none(),
        "{}: {} frames, expected {}; first differing frame {first:?}: ours {:?}, expected {:?}",
        path.display(),
        ours.len(),
        expected.len(),
        first.map(|k| &ours[k]),
        first.map(|k| &expected[k]),
    );
}

#[test]
fn ipb_bf2() {
    check("ipb_bf2_64x64");
}

#[test]
fn qpel() {
    check("qpel_64x64");
}

#[test]
fn qp_rd() {
    check("qp_rd_64x64");
}

#[test]
fn interlaced() {
    check("ilaced_64x64");
}

#[test]
fn ipb_aic_qpel() {
    check("ipb_aic_qpel_64x64");
}

#[test]
fn qpel_mv4() {
    check("qpel_mv4_bf2_64x64");
}
