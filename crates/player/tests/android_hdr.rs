//! Android HDR policy with real demuxed parameters: MediaCodec colour keys,
//! the HDR flag the subtitle surface follows, and the software surface route
//! (P010, then tone-mapped RGBA).

#[path = "support/split_rpu.rs"]
mod split_rpu;

use std::cell::{Cell, RefCell};
use std::fs::File;
use std::sync::atomic::{AtomicUsize, Ordering};

use oxideav_core::{
    CodecId, CodecParameters, MediaType, Packet, PixelFormat, RuntimeContext, StreamInfo, TimeBase,
    TransferCharacteristics, VideoFrame, VideoPlane,
};
use oxideav_pixfmt::ColorSpace;
use player::android_video::access_unit::{Framing, InputPlan, PictureInput, RpuRule};
use player::android_hdr::{
    media_codec_color_keys, stream_color_signal, sw_color, sw_rgba, video_is_hdr, HdrTransfer, MediaCodecColorKeys,
    HAL_PIXEL_FORMAT_RGBA_8888, HAL_PIXEL_FORMAT_RGBX_8888, SwApplied, SwWindow,
    SwFrameShape, SwPlan, SwStandard, SwSurface, SwSurfaceState, COLOR_RANGE_LIMITED, COLOR_STANDARD_BT2020,
    COLOR_STANDARD_BT709, COLOR_TRANSFER_HLG, COLOR_TRANSFER_SDR_VIDEO, COLOR_TRANSFER_ST2084,
};

/// hvcC from hevc10_hdr10_eac3.mkv: Main 10, BT.2020 / PQ / BT.2020 NCL in
/// the SPS VUI, then a prefix SEI array with CLL (1000, 400) and ST 2086
/// mastering (1000 / 0.005 cd/m²).
fn hdr10_hvcc() -> Vec<u8> {
    vec![
        0x01, 0x02, 0x20, 0x00, 0x00, 0x00, 0x90, 0x00, 0x00, 0x00, 0x00, 0x00, 0x78, 0xf0, 0x00, 0xfc, 0xfd, 0xfa,
        0xfa, 0x00, 0x00, 0x0f, 0x04, // header, 4 arrays
        0x20, 0x00, 0x01, 0x00, 0x18, 0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x02, 0x20, 0x00, 0x00, 0x03, 0x00, 0x90,
        0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x78, 0x95, 0x94, 0x09, // VPS
        0x21, 0x00, 0x01, 0x00, 0x2e, 0x42, 0x01, 0x01, 0x02, 0x20, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03,
        0x00, 0x00, 0x03, 0x00, 0x78, 0xa0, 0x03, 0xc0, 0x80, 0x11, 0x07, 0xca, 0xd9, 0x65, 0x65, 0x4a, 0x4c, 0x2f,
        0x01, 0x6a, 0x12, 0x20, 0x12, 0x08, 0x00, 0x00, 0x1f, 0x48, 0x00, 0x02, 0xee, 0x00, 0x40, // SPS
        0x22, 0x00, 0x01, 0x00, 0x06, 0x44, 0x01, 0xc0, 0x73, 0xc1, 0x89, // PPS
        0x27, 0x00, 0x02, // prefix SEI: CLL, then mastering display
        0x00, 0x09, 0x4e, 0x01, 0x90, 0x04, 0x03, 0xe8, 0x01, 0x90, 0x80, //
        0x00, 0x1e, 0x4e, 0x01, 0x89, 0x18, 0x33, 0xc2, 0x86, 0xc4, 0x1d, 0x4c, 0x0b, 0xb8, 0x84, 0xd0, 0x3e, 0x80,
        0x3d, 0x13, 0x40, 0x42, 0x00, 0x98, 0x96, 0x80, 0x00, 0x00, 0x03, 0x00, 0x32, 0x80,
    ]
}

/// Bit offset of the SPS VUI colour description (primaries, transfer,
/// matrix: 8 bits each) inside `hdr10_hvcc`.
const VUI_COLOUR_BIT: usize = 57 * 8 + 263;
const SEI_ARRAY_START: usize = 57 + 46 + 11;

/// `hdr10_hvcc` with other VUI colour code points and no SEI array, so the
/// record carries no mastering or light-level metadata.
fn hvcc_with_colour(primaries: u8, transfer: u8, matrix: u8) -> Vec<u8> {
    let mut hvcc = hdr10_hvcc();
    let mut set = |at: usize, value: u8| {
        for bit in 0..8 {
            let pos = at + bit;
            let mask = 0x80u8 >> (pos % 8);
            if value & (0x80 >> bit) != 0 {
                hvcc[pos / 8] |= mask;
            } else {
                hvcc[pos / 8] &= !mask;
            }
        }
    };
    set(VUI_COLOUR_BIT, primaries);
    set(VUI_COLOUR_BIT + 8, transfer);
    set(VUI_COLOUR_BIT + 16, matrix);
    assert_eq!(hvcc[SEI_ARRAY_START], 0x27, "SEI array position");
    hvcc.truncate(SEI_ARRAY_START);
    hvcc[22] = 3;
    hvcc
}

/// Writes one HEVC sample with `hvcc` to an MP4 and returns the parameters
/// the MP4 demuxer reports for it.
fn mp4_params(name: &str, hvcc: Vec<u8>, width: u32, height: u32) -> CodecParameters {
    let mut ctx = RuntimeContext::new();
    oxideav_mp4::register(&mut ctx);
    let time_base = TimeBase::new(1, 25);
    let mut params = CodecParameters::video(CodecId::new("h265"));
    params.width = Some(width);
    params.height = Some(height);
    params.extradata = hvcc;
    let stream = StreamInfo { index: 0, time_base, duration: Some(1), start_time: Some(0), params };
    // Tests run in parallel and share fixtures, so every call gets its own file.
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("android-hdr-{}-{name}-{n}.mp4", std::process::id()));
    // The workspace builds oxideav-core decode-only, so the registry has no muxers.
    let mut muxer = oxideav_mp4::muxer::open(Box::new(File::create(&path).unwrap()), &[stream]).unwrap();
    muxer.write_header().unwrap();
    let mut packet = Packet::new(0, time_base, vec![0, 0, 0, 3, 0x26, 0x01, 0xaf]).with_pts(0).with_keyframe(true);
    packet.dts = Some(0);
    packet.duration = Some(1);
    muxer.write_packet(&packet).unwrap();
    muxer.write_trailer().unwrap();
    drop(muxer);
    let demuxer = ctx.containers.open_demuxer("mp4", Box::new(File::open(&path).unwrap()), &ctx.codecs).unwrap();
    let params = demuxer.streams().iter().find(|s| s.params.media_type == MediaType::Video).unwrap().params.clone();
    drop(demuxer);
    std::fs::remove_file(&path).unwrap();
    // The MP4 shape: the record is the only colour source.
    assert!(params.color_signal.transfer.is_unspecified(), "{name}: MP4 demuxer now reports a transfer");
    params
}

fn hdr10_mp4() -> CodecParameters {
    mp4_params("hdr10", hdr10_hvcc(), 1920, 1080)
}

fn hlg_mp4() -> CodecParameters {
    mp4_params("hlg", hvcc_with_colour(9, 18, 9), 1920, 1080)
}

fn sdr_mp4() -> CodecParameters {
    mp4_params("sdr", hvcc_with_colour(1, 1, 1), 1920, 1080)
}

/// Plays a film whose groups end with a picture without Dolby Vision metadata
/// and a block with that metadata but no picture. The decoder must get every
/// picture once, with its own metadata last. Otherwise the TV leaves Dolby
/// Vision for a moment at the end of every group and shows a black screen.
fn check_split_rpu(profile: u8) {
    use split_rpu::{ENHANCEMENT_LAYER, KEYFRAME, RPU, SLICE};
    let blocks = split_rpu::split_groups(profile);
    let pictures = split_rpu::play(&format!("profile-{profile}"), profile, &hdr10_hvcc(), &blocks);
    assert_eq!(pictures.len(), 9, "one packet for each picture: {pictures:?}");
    for (n, (time, keyframe, nals)) in pictures.iter().enumerate() {
        let is_key = n % 3 == 0;
        let n = n as u8;
        assert_eq!(*time, (u64::from(n) * 1001 + 12) / 24, "picture {n} keeps its time");
        assert_eq!(*keyframe, is_key, "picture {n}");
        let mut expected = Vec::new();
        if is_key && profile != 5 {
            expected.extend([(32, n), (33, n), (34, n)]);
        }
        expected.push((if is_key { KEYFRAME } else { SLICE }, n));
        if profile == 7 {
            expected.push((ENHANCEMENT_LAYER, n));
        }
        expected.push((RPU, n));
        assert_eq!(*nals, expected, "profile {profile}, picture {n}");
    }
}

#[test]
fn split_rpu_profile_8_reaches_its_picture() {
    check_split_rpu(8);
}

/// Profile 5 has no HDR10 base layer: without the RPU the colours are wrong too.
#[test]
fn split_rpu_profile_5_reaches_its_picture() {
    check_split_rpu(5);
}

/// Profile 7 has its enhancement layer in the same block; both move together.
#[test]
fn split_rpu_profile_7_reaches_its_picture_with_the_enhancement_layer() {
    check_split_rpu(7);
}

/// An access unit delimiter or an SEI in a block of its own sits between the
/// picture and the block with its RPU. A third block is too far away.
#[test]
fn split_rpu_is_found_behind_a_block_with_nothing_for_the_picture() {
    let key = (0, true, vec![(21, 0), (62, 0)]);
    let next = (83, true, vec![(32, 2), (21, 2), (62, 2)]);
    for (name, between) in [("aud", (35, 1)), ("sei", (39, 1)), ("suffix-sei", (40, 1))] {
        let blocks = [
            key.clone(),
            (42, false, vec![(1, 1)]),
            (83, false, vec![between]),
            (83, false, vec![(32, 2), (62, 1)]),
            next.clone(),
        ];
        let pictures = split_rpu::play(name, 8, &hdr10_hvcc(), &blocks);
        let times: Vec<_> = pictures.iter().map(|picture| picture.0).collect();
        assert_eq!(times, [0, 42, 83], "{name}");
        assert_eq!(pictures[1].2.last(), Some(&(62, 1)), "{name}: {pictures:?}");
        assert_eq!(pictures[2].2.last(), Some(&(62, 2)), "{name}: {pictures:?}");
    }
    let blocks = [
        key.clone(),
        (42, false, vec![(1, 1)]),
        (83, false, vec![(39, 1)]),
        (83, false, vec![(39, 1)]),
        (83, false, vec![(62, 1)]),
        next.clone(),
    ];
    assert_eq!(
        split_rpu::play("too-far", 8, &hdr10_hvcc(), &blocks),
        [
            key,
            (42, false, vec![(1, 1)]),
            (83, true, vec![(32, 2), (39, 1), (39, 1), (21, 2), (62, 2)]),
        ]
    );
}

/// Blocks that one picture waited through do not shorten the wait of the next.
#[test]
fn split_rpu_wait_starts_again_with_each_picture() {
    let blocks = [
        (0, true, vec![(21, 0), (62, 0)]),
        (42, false, vec![(1, 1)]),
        (83, false, vec![(39, 2)]),
        (83, false, vec![(1, 2), (62, 2)]),
        (125, false, vec![(1, 3)]),
        (167, false, vec![(39, 4)]),
        (167, false, vec![(62, 3)]),
        (167, false, vec![(1, 4), (62, 4)]),
    ];
    assert_eq!(
        split_rpu::play("wait-again", 8, &hdr10_hvcc(), &blocks),
        [
            (0, true, vec![(21, 0), (62, 0)]),
            (42, false, vec![(1, 1)]),
            (83, false, vec![(39, 2), (1, 2), (62, 2)]),
            (125, false, vec![(1, 3), (62, 3)]),
            (167, false, vec![(39, 4), (1, 4), (62, 4)]),
        ]
    );
}

/// A slice of the enhancement layer is not a picture of its own.
#[test]
fn split_rpu_block_with_layer_1_slices_goes_to_the_picture_before() {
    use split_rpu::LAYER_1;
    let key = (0, true, vec![(21, 0), (LAYER_1 | 21, 0), (62, 0)]);
    let next = (83, true, vec![(32, 2), (21, 2), (LAYER_1 | 21, 2), (62, 2)]);
    let blocks = [
        key.clone(),
        (42, false, vec![(1, 1)]),
        (83, false, vec![(32, 2), (LAYER_1 | 34, 1), (LAYER_1 | 1, 1), (62, 1)]),
        next.clone(),
    ];
    assert_eq!(
        split_rpu::play("layer-1", 7, &hdr10_hvcc(), &blocks),
        [key, (42, false, vec![(1, 1), (LAYER_1 | 34, 1), (LAYER_1 | 1, 1), (62, 1)]), next]
    );
}

/// A block with no NAL unit is not queued, and changes nothing around it.
#[test]
fn split_rpu_survives_an_empty_block() {
    use split_rpu::NOTHING;
    let blocks = [
        (0, true, vec![(21, 0), (62, 0)]),
        (42, false, vec![(1, 1)]),
        (42, false, vec![NOTHING]),
        (83, false, vec![(32, 2), (33, 2), (62, 1)]),
        (83, false, vec![NOTHING]),
        (83, true, vec![(21, 2), (62, 2)]),
        (125, false, vec![NOTHING]),
    ];
    assert_eq!(
        split_rpu::play("empty", 8, &hdr10_hvcc(), &blocks),
        [
            (0, true, vec![(21, 0), (62, 0)]),
            (42, false, vec![(1, 1), (62, 1)]),
            (83, true, vec![(32, 2), (33, 2), (21, 2), (62, 2)]),
        ]
    );
}

/// A damaged picture still goes to the decoder, which may hide the damage. Its
/// bytes do not change, and what waits for a real picture keeps waiting.
#[test]
fn split_rpu_repair_passes_a_damaged_block_on() {
    use split_rpu::DAMAGED;
    let blocks = [
        (0, true, vec![(21, 0), (62, 0)]),
        (42, false, vec![(1, 1)]),
        (83, false, vec![DAMAGED]),
        (125, false, vec![(33, 3)]),
        (125, false, vec![DAMAGED]),
        (167, false, vec![(1, 4), (62, 4)]),
    ];
    assert_eq!(
        split_rpu::play("damaged", 8, &hdr10_hvcc(), &blocks),
        [
            (0, true, vec![(21, 0), (62, 0)]),
            (42, false, vec![(1, 1)]),
            (83, false, vec![DAMAGED]),
            (125, false, vec![DAMAGED]),
            (167, false, vec![(33, 3), (1, 4), (62, 4)]),
        ]
    );
}

/// A file can have each RPU in a block in front of its picture. With no picture
/// waiting for one, it belongs to the next picture, unless that has its own.
#[test]
fn split_rpu_in_front_of_its_picture_stays_with_it() {
    let blocks = [
        (0, false, vec![(62, 0)]),
        (0, true, vec![(21, 0)]),
        (42, false, vec![(63, 1), (62, 1)]),
        (42, false, vec![(1, 1)]),
        (83, false, vec![(62, 9)]),
        (83, false, vec![(1, 2), (62, 2)]),
    ];
    assert_eq!(
        split_rpu::play("in-front", 8, &hdr10_hvcc(), &blocks),
        [
            (0, true, vec![(21, 0), (62, 0)]),
            (42, false, vec![(1, 1), (63, 1), (62, 1)]),
            (83, false, vec![(1, 2), (62, 2)]),
        ]
    );
}

/// Metadata in front of a picture is for that picture. A later one without an
/// RPU stays without, whether the first one took the metadata or had its own.
#[test]
fn split_rpu_in_front_of_a_picture_never_reaches_the_one_after() {
    let blocks = [
        (0, true, vec![(21, 0), (62, 0)]),
        (42, false, vec![(63, 1), (62, 1)]),
        (42, false, vec![(1, 1)]),
        (83, false, vec![(1, 2)]),
        (125, false, vec![(1, 3), (62, 3)]),
        (167, false, vec![(62, 9)]),
        (167, false, vec![(1, 4), (62, 4)]),
        (208, false, vec![(1, 5)]),
    ];
    assert_eq!(
        split_rpu::play("front-once", 8, &hdr10_hvcc(), &blocks),
        [
            (0, true, vec![(21, 0), (62, 0)]),
            (42, false, vec![(1, 1), (63, 1), (62, 1)]),
            (83, false, vec![(1, 2)]),
            (125, false, vec![(1, 3), (62, 3)]),
            (167, false, vec![(1, 4), (62, 4)]),
            (208, false, vec![(1, 5)]),
        ]
    );
}

/// A Dolby Vision decoder's input for one picture, with or without an RPU.
fn dolby_vision_input(input: &mut PictureInput, rpu: bool) -> Vec<u8> {
    let plan = InputPlan {
        framing: Framing::AnnexB,
        convert_p7_to_81: false,
        strip_hdr10_plus: true,
        rpu: RpuRule::EveryPicture,
    };
    let mut packet = vec![0, 0, 0, 1, 1 << 1, 1, 0xAF, 0x80];
    if rpu {
        packet.extend_from_slice(&RPU_NAL);
    }
    input.prepare(plan, &packet).into_owned()
}

const RPU_NAL: [u8; 8] = [0, 0, 0, 1, 62 << 1, 1, 0x19, 0x80];

/// One missing RPU is a gap. More of them mean that the Dolby Vision part has
/// ended: an old RPU on another scene would give wrong colours.
#[test]
fn a_missing_rpu_is_repeated_for_one_picture_only() {
    let mut input = PictureInput::default();
    for _ in 0..2 {
        assert!(dolby_vision_input(&mut input, true).ends_with(&RPU_NAL));
        assert!(!input.repeated_rpu());
        assert!(dolby_vision_input(&mut input, false).ends_with(&RPU_NAL));
        assert!(input.repeated_rpu());
        for _ in 0..3 {
            assert!(!dolby_vision_input(&mut input, false).ends_with(&RPU_NAL));
            assert!(!input.repeated_rpu());
        }
    }
}

#[test]
fn an_rpu_is_not_repeated_after_a_seek_or_in_another_film() {
    let mut input = PictureInput::default();
    dolby_vision_input(&mut input, true);
    input.restart();
    assert!(!dolby_vision_input(&mut input, false).ends_with(&RPU_NAL));
    assert!(!input.repeated_rpu());
}

/// Two pictures never share a time, but after a seek the exact time is free again.
#[test]
fn a_seek_gives_the_exact_time_again() {
    let mut input = PictureInput::default();
    let at = std::time::Duration::from_secs(5);
    assert_eq!([input.stamp(at), input.stamp(at)], [5_000_000, 5_000_001]);
    input.restart();
    assert_eq!(input.stamp(at), 5_000_000);
}

/// T0: HDR10 HEVC in MP4 (signal only in the SPS VUI and SEI) is HDR, so
/// the subtitle surface uses BT.2020 PQ over it.
#[test]
fn t0_mp4_hdr10_hevc_is_hdr() {
    assert!(video_is_hdr(&hdr10_mp4()));
}

/// T0b: HLG HEVC in MP4 has no mastering metadata, so only the transfer
/// marks it HDR.
#[test]
fn t0b_mp4_hlg_hevc_without_mastering_is_hdr() {
    assert!(video_is_hdr(&hlg_mp4()));
}

/// Positive control: the Matroska shape, a container colour signal with no
/// codec record.
#[test]
fn t0_control_container_pq_signal_is_hdr() {
    let mut params = CodecParameters::video(CodecId::new("h265"));
    params.color_signal.transfer = TransferCharacteristics::SMPTE_ST2084;
    assert!(video_is_hdr(&params));
}

/// SDR control: BT.709 HEVC in MP4 is not HDR.
#[test]
fn t0_sdr_mp4_hevc_is_not_hdr() {
    assert!(!video_is_hdr(&sdr_mp4()));
}

/// T1: HDR10 MediaCodec keys, with the 25-byte CTA-861.3 static info
/// (primaries G/B/R, white point, 1000 / 0.005 cd/m², CLL 1000, FALL 400).
#[test]
fn t1_mp4_hdr10_color_keys() {
    let expected_static_info = [
        0x00, 0xd0, 0x84, 0x80, 0x3e, 0xc2, 0x33, 0xc4, 0x86, 0x4c, 0x1d, 0xb8, 0x0b, 0x13, 0x3d, 0x42, 0x40, 0xe8,
        0x03, 0x32, 0x00, 0xe8, 0x03, 0x90, 0x01,
    ];
    assert_eq!(
        media_codec_color_keys(&hdr10_mp4()),
        MediaCodecColorKeys {
            standard: Some(COLOR_STANDARD_BT2020),
            transfer: Some(COLOR_TRANSFER_ST2084),
            range: Some(COLOR_RANGE_LIMITED),
            hdr_static_info: Some(expected_static_info),
        }
    );
}

/// T2: HLG keys carry the HLG transfer and no static info.
#[test]
fn t2_mp4_hlg_color_keys() {
    assert_eq!(
        media_codec_color_keys(&hlg_mp4()),
        MediaCodecColorKeys {
            standard: Some(COLOR_STANDARD_BT2020),
            transfer: Some(COLOR_TRANSFER_HLG),
            range: Some(COLOR_RANGE_LIMITED),
            hdr_static_info: None,
        }
    );
}

/// SDR control for T1/T2.
#[test]
fn t1_sdr_mp4_color_keys() {
    assert_eq!(
        media_codec_color_keys(&sdr_mp4()),
        MediaCodecColorKeys {
            standard: Some(COLOR_STANDARD_BT709),
            transfer: Some(COLOR_TRANSFER_SDR_VIDEO),
            range: Some(COLOR_RANGE_LIMITED),
            hdr_static_info: None,
        }
    );
}

const W: u32 = 4;
const H: u32 = 2;

/// A Yuv420P10Le frame of one grey level, with no frame colour signal.
fn grey_p10(y: u16) -> VideoFrame {
    let plane = |value: u16, samples: usize| VideoPlane {
        stride: samples * 2,
        data: std::iter::repeat_n(value.to_le_bytes(), samples * if samples == W as usize { H as usize } else { 1 })
            .flatten()
            .collect(),
    };
    VideoFrame { pts: Some(0), planes: vec![plane(y, W as usize), plane(512, W as usize / 2), plane(512, W as usize / 2)] }
}

/// A Yuv420P frame of one grey level, with no frame colour signal.
fn grey_p8(y: u8) -> VideoFrame {
    let plane = |value: u8, samples: usize, rows: usize| VideoPlane { stride: samples, data: vec![value; samples * rows] };
    VideoFrame {
        pts: Some(0),
        planes: vec![plane(y, W as usize, H as usize), plane(128, W as usize / 2, 1), plane(128, W as usize / 2, 1)],
    }
}

/// 10-bit limited-range luma code for a non-linear signal `e`.
fn y10(e: f32) -> u16 {
    (64.0 + e * 876.0).round() as u16
}

/// T4: an HDR10 MP4 frame without its own colour signal still gets a
/// BT.2020 / ST 2084 / limited P010 surface, and the surface shows HDR.
#[test]
fn t4_software_hdr10_frame_uses_p010_with_pq_data_space() {
    let params = hdr10_mp4();
    let color = sw_color(&params, stream_color_signal(&params), &grey_p10(512), PixelFormat::Yuv420P10Le, 1920, 1080);
    assert_eq!(color.standard, SwStandard::Bt2020);
    assert_eq!(color.transfer, Some(HdrTransfer::Pq));
    assert!(!color.full_range);
    assert_eq!(color.rgba, ColorSpace::Bt2020Limited);
    let plan = SwSurfaceState::default().plan(SwFrameShape { p010: true, yv12: false }, color.transfer);
    assert_eq!(plan, SwPlan { surface: SwSurface::P010, tone_map: None, hdr_output: true });
}

/// T4 SDR control: an 8-bit BT.709 frame goes to YV12 as SDR.
#[test]
fn t4_software_sdr_frame_uses_yv12_bt709() {
    let params = sdr_mp4();
    let color = sw_color(&params, stream_color_signal(&params), &grey_p8(126), PixelFormat::Yuv420P, 1920, 1080);
    assert_eq!(color.standard, SwStandard::Bt709);
    assert_eq!(color.transfer, None);
    assert_eq!(color.rgba, ColorSpace::Bt709Limited);
    let plan = SwSurfaceState::default().plan(SwFrameShape { p010: false, yv12: true }, color.transfer);
    assert_eq!(plan, SwPlan { surface: SwSurface::Yv12, tone_map: None, hdr_output: false });
}

/// T5 + T6: once a surface rejects P010, every later HDR frame goes to RGBA
/// tone-mapped to SDR, and the subtitle surface leaves PQ. A new surface
/// tries P010 again.
#[test]
fn t5_t6_p010_rejection_holds_and_routes_hdr_to_tone_mapped_rgba() {
    let shape = SwFrameShape { p010: true, yv12: false };
    let mut state = SwSurfaceState::default();
    assert_eq!(state.plan(shape, Some(HdrTransfer::Pq)).surface, SwSurface::P010);
    state.reject(SwSurface::P010);
    let rgba = SwPlan { surface: SwSurface::Rgba, tone_map: Some(HdrTransfer::Pq), hdr_output: false };
    assert_eq!(state.plan(shape, Some(HdrTransfer::Pq)), rgba);
    assert_eq!(state.plan(shape, Some(HdrTransfer::Pq)), rgba, "the rejection must hold for the next frame");
    assert_eq!(
        state.plan(shape, None),
        SwPlan { surface: SwSurface::Rgba, tone_map: None, hdr_output: false },
        "SDR is never tone-mapped"
    );
    assert_eq!(SwSurfaceState::default().plan(shape, Some(HdrTransfer::Pq)).surface, SwSurface::P010);
}

fn rgba_of(frame: &VideoFrame, tone_map: Option<HdrTransfer>) -> [u8; 4] {
    let (pixels, stride) = sw_rgba(frame, PixelFormat::Yuv420P10Le, W, H, ColorSpace::Bt2020Limited, tone_map).unwrap();
    assert!(stride >= W as usize * 4 && pixels.len() >= stride * (H as usize - 1) + W as usize * 4);
    let first: [u8; 4] = pixels[..4].try_into().unwrap();
    for row in 0..H as usize {
        for px in pixels[row * stride..][..W as usize * 4].chunks_exact(4) {
            assert_eq!(px, first, "a flat frame must stay flat");
        }
    }
    first
}

/// T5: PQ reference white (203 cd/m²) lands near SDR white, not at the
/// 58 % grey a plain matrix conversion of the PQ code gives.
#[test]
fn t5_pq_reference_white_tone_maps_near_sdr_white() {
    let white = y10(oxideav_pixfmt::transfer::pq_inverse_eotf(203.0));
    let [r, g, b, a] = rgba_of(&grey_p10(white), Some(HdrTransfer::Pq));
    assert!((235..=250).contains(&r), "reference white mapped to {r}");
    assert_neutral(r, g, b);
    assert_eq!(a, 255);
}

/// Grey stays grey: neutral chroma must not tint after the tone map.
fn assert_neutral(r: u8, g: u8, b: u8) {
    assert!(r == g && r == b, "grey mapped to ({r}, {g}, {b})");
}

/// T5: black stays black, the 10 000 cd/m² peak stays below clipping noise,
/// and a grey ramp never gets darker as the signal rises.
#[test]
fn t5_pq_tone_map_is_monotonic_from_black_to_peak() {
    assert!(rgba_of(&grey_p10(64), Some(HdrTransfer::Pq))[0] <= 1);
    assert!(rgba_of(&grey_p10(940), Some(HdrTransfer::Pq))[0] >= 250);
    let mut last = 0;
    for code in (64..=940).step_by(16) {
        let level = rgba_of(&grey_p10(code), Some(HdrTransfer::Pq))[0];
        assert!(level >= last, "Y={code} mapped to {level}, below {last}");
        last = level;
    }
}

/// T5: HLG 75 % (BT.2408 reference white) lands near SDR white too.
#[test]
fn t5_hlg_reference_white_tone_maps_near_sdr_white() {
    let [r, g, b, _] = rgba_of(&grey_p10(y10(0.75)), Some(HdrTransfer::Hlg));
    assert!((230..=252).contains(&r), "HLG reference white mapped to {r}");
    assert_neutral(r, g, b);
}

/// `HAL_PIXEL_FORMAT_YV12` and `HAL_PIXEL_FORMAT_RGB_565`.
const HAL_PIXEL_FORMAT_YV12: i32 = 0x3231_5659;
const HAL_PIXEL_FORMAT_RGB_565: i32 = 4;
const YV12_SHAPE: SwFrameShape = SwFrameShape { p010: false, yv12: true };

/// Runs one 8-bit frame through a YV12 lock refusal on a same-size RGBA
/// buffer, then the RGBA route, and returns the plan and the first pixel.
fn after_yv12_refusal(y: u8, transfer: Option<HdrTransfer>, rgba: ColorSpace) -> (SwPlan, [u8; 4]) {
    let mut state = SwSurfaceState::default();
    assert_eq!(state.plan(YV12_SHAPE, transfer).surface, SwSurface::Yv12);
    let (w, h) = (W as usize, H as usize);
    assert!(state.yv12_write_refused(HAL_PIXEL_FORMAT_RGBA_8888, w, h, w, h), "a same-size RGBA buffer carries the frame");
    let plan = state.plan(YV12_SHAPE, transfer);
    assert_eq!(state.plan(YV12_SHAPE, transfer), plan, "the refusal must hold for the next frame");
    let (pixels, _) = sw_rgba(&grey_p8(y), PixelFormat::Yuv420P, W, H, rgba, plan.tone_map).unwrap();
    (plan, pixels[..4].try_into().unwrap())
}

/// T7: an 8-bit HLG frame whose locked buffer refuses YV12 goes through the
/// RGBA route: tone-mapped to SDR, and the subtitle surface leaves HDR. The
/// raw matrix copy gives 75 % grey (191) and keeps the HDR mode.
#[test]
fn t7_hdr_yv12_lock_refusal_tone_maps_through_rgba_route() {
    let (plan, [r, g, b, a]) = after_yv12_refusal(180, Some(HdrTransfer::Hlg), ColorSpace::Bt2020Limited);
    assert_eq!(plan, SwPlan { surface: SwSurface::Rgba, tone_map: Some(HdrTransfer::Hlg), hdr_output: false });
    assert!((230..=252).contains(&r), "HLG reference white mapped to {r}");
    assert_neutral(r, g, b);
    assert_eq!(a, 255);
}

/// T7 SDR control: the same refusal on SDR is the plain conversion with the
/// HDR mode off.
#[test]
fn t7_sdr_yv12_lock_refusal_is_not_tone_mapped() {
    let (plan, px) = after_yv12_refusal(126, None, ColorSpace::Bt709Limited);
    assert_eq!(plan, SwPlan { surface: SwSurface::Rgba, tone_map: None, hdr_output: false });
    assert!((126..=130).contains(&px[0]), "mid grey mapped to {}", px[0]);
    assert_eq!(px, [px[0], px[0], px[0], 255]);
}

/// T7: only a 4-byte RGBA buffer of the frame's size is reused. Others are
/// posted and the RGBA route locks a new buffer, but YV12 stays refused.
#[test]
fn t7_yv12_lock_refusal_reuses_only_same_size_rgba_buffers() {
    let (w, h) = (W as usize, H as usize);
    for (format, bw, bh, reuse) in [
        (HAL_PIXEL_FORMAT_RGBA_8888, w, h, true),
        (HAL_PIXEL_FORMAT_RGBX_8888, w, h, true),
        (HAL_PIXEL_FORMAT_RGBA_8888, w * 2, h, false),
        (HAL_PIXEL_FORMAT_RGBA_8888, w, h + 2, false),
        (HAL_PIXEL_FORMAT_RGB_565, w, h, false),
        (HAL_PIXEL_FORMAT_YV12, w * 2, h * 2, false),
    ] {
        let mut state = SwSurfaceState::default();
        assert_eq!(state.yv12_write_refused(format, bw, bh, w, h), reuse, "format {format:#x} {bw}x{bh}");
        assert_eq!(state.plan(YV12_SHAPE, None).surface, SwSurface::Rgba);
    }
}

/// A window that refuses the calls a test names and records the rest.
#[derive(Default)]
struct FakeWindow {
    refuse_geometry: Cell<bool>,
    refuse_data_space: Cell<bool>,
    geometry_calls: Cell<u32>,
    data_spaces: RefCell<Vec<i32>>,
}

impl SwWindow for FakeWindow {
    fn set_geometry(&self, _w: u32, _h: u32, _format: i32) -> bool {
        self.geometry_calls.set(self.geometry_calls.get() + 1);
        !self.refuse_geometry.get()
    }

    fn set_data_space(&self, data_space: i32) -> bool {
        self.data_spaces.borrow_mut().push(data_space);
        !self.refuse_data_space.get()
    }
}

const HAL_PIXEL_FORMAT_YCBCR_P010: i32 = 0x36;
/// ADATASPACE_BT2020_HLG and ADATASPACE_SRGB.
const BT2020_HLG: i32 = 168_165_376;
const SRGB: i32 = 142_671_872;

/// T8: a window that refuses the HLG data space after it took the geometry.
/// P010 and YV12 must not present under the older data space or keep the
/// HDR mode: the route is rejected, the geometry is forgotten, and the next
/// plan is the tone-mapped RGBA route with the HDR mode off.
#[test]
fn t8_refused_hdr_data_space_rejects_route_without_caching() {
    for (surface, shape, format) in [
        (SwSurface::P010, SwFrameShape { p010: true, yv12: false }, HAL_PIXEL_FORMAT_YCBCR_P010),
        (SwSurface::Yv12, YV12_SHAPE, HAL_PIXEL_FORMAT_YV12),
    ] {
        let window = FakeWindow { refuse_data_space: Cell::new(true), ..FakeWindow::default() };
        let mut state = SwSurfaceState::default();
        let mut applied: SwApplied = None;
        assert_eq!(state.plan(shape, Some(HdrTransfer::Hlg)).surface, surface);
        assert!(!state.configure(&window, &mut applied, surface, (W, H), format, BT2020_HLG), "{surface:?}");
        assert_eq!(applied, None, "{surface:?}: a refused data space must not be cached");
        assert_eq!(
            state.plan(shape, Some(HdrTransfer::Hlg)),
            SwPlan { surface: SwSurface::Rgba, tone_map: Some(HdrTransfer::Hlg), hdr_output: false },
            "{surface:?}"
        );
    }
}

/// T8 negative control: the same window accepting the data space keeps the
/// route, caches the geometry, and still sets the data space on every frame.
#[test]
fn t8_accepted_data_space_caches_geometry_and_sets_it_every_frame() {
    let window = FakeWindow::default();
    let mut state = SwSurfaceState::default();
    let mut applied: SwApplied = None;
    let shape = SwFrameShape { p010: true, yv12: false };
    for _ in 0..2 {
        assert!(state.configure(&window, &mut applied, SwSurface::P010, (W, H), HAL_PIXEL_FORMAT_YCBCR_P010, BT2020_HLG));
    }
    assert_eq!(applied, Some((W, H, HAL_PIXEL_FORMAT_YCBCR_P010, BT2020_HLG)));
    assert_eq!(window.geometry_calls.get(), 1, "a cached geometry is not set again");
    assert_eq!(*window.data_spaces.borrow(), [BT2020_HLG, BT2020_HLG], "the data space is set for every frame");
    assert!(state.plan(shape, Some(HdrTransfer::Hlg)).hdr_output);
}

/// T8: a refused sRGB data space on the RGBA route is not cached, so the next
/// frame sets the geometry and the data space again.
#[test]
fn t8_refused_srgb_is_retried_on_the_next_frame() {
    let rgba = HAL_PIXEL_FORMAT_RGBA_8888;
    let window = FakeWindow { refuse_data_space: Cell::new(true), ..FakeWindow::default() };
    let mut state = SwSurfaceState::default();
    let mut applied: SwApplied = Some((W, H, HAL_PIXEL_FORMAT_YV12, BT2020_HLG));
    assert!(!state.configure(&window, &mut applied, SwSurface::Rgba, (W, H), rgba, SRGB));
    assert_eq!(applied, None);
    window.refuse_data_space.set(false);
    assert!(state.configure(&window, &mut applied, SwSurface::Rgba, (W, H), rgba, SRGB));
    assert_eq!(window.geometry_calls.get(), 2, "the retry sets the geometry again");
    assert_eq!(*window.data_spaces.borrow(), [SRGB, SRGB]);
    assert_eq!(applied, Some((W, H, rgba, SRGB)));
}

/// T8: RGBA is the last route. A surface that keeps refusing it must be
/// rejected, so the player reports an error instead of dropping every frame
/// while the audio plays on. One or two refusals in a row are retried, and an
/// accepted frame starts the count again.
#[test]
fn t8_rgba_refused_three_frames_in_a_row_rejects_the_surface() {
    let rgba = HAL_PIXEL_FORMAT_RGBA_8888;
    let window = FakeWindow { refuse_geometry: Cell::new(true), ..FakeWindow::default() };
    let mut state = SwSurfaceState::default();
    let mut applied: SwApplied = None;
    for _ in 0..2 {
        assert!(!state.configure(&window, &mut applied, SwSurface::Rgba, (W, H), rgba, SRGB));
        assert!(!state.is_rejected(SwSurface::Rgba), "a refused frame is retried");
    }
    window.refuse_geometry.set(false);
    assert!(state.configure(&window, &mut applied, SwSurface::Rgba, (W, H), rgba, SRGB));
    window.refuse_data_space.set(true);
    for _ in 0..2 {
        assert!(!state.configure(&window, &mut applied, SwSurface::Rgba, (W, H), rgba, SRGB));
    }
    assert!(!state.is_rejected(SwSurface::Rgba), "an accepted frame starts the count again");
    assert!(!state.configure(&window, &mut applied, SwSurface::Rgba, (W, H), rgba, SRGB));
    assert!(state.is_rejected(SwSurface::Rgba), "three refusals in a row reject RGBA");
}

/// T8: a format change can give the frames a new size on the same surface
/// (a Frames transition without reset). Refusals at the old size must not
/// count against the new size.
#[test]
fn t8_rgba_refusals_count_per_frame_size() {
    let rgba = HAL_PIXEL_FORMAT_RGBA_8888;
    let window = FakeWindow { refuse_geometry: Cell::new(true), ..FakeWindow::default() };
    let mut state = SwSurfaceState::default();
    let mut applied: SwApplied = None;
    for _ in 0..2 {
        assert!(!state.configure(&window, &mut applied, SwSurface::Rgba, (W, H), rgba, SRGB));
    }
    assert!(!state.configure(&window, &mut applied, SwSurface::Rgba, (W / 2, H / 2), rgba, SRGB));
    assert!(!state.is_rejected(SwSurface::Rgba), "a refusal at a new size starts a new count");
    for _ in 0..2 {
        assert!(!state.configure(&window, &mut applied, SwSurface::Rgba, (W / 2, H / 2), rgba, SRGB));
    }
    assert!(state.is_rejected(SwSurface::Rgba), "three refusals in a row at one size reject RGBA");
}

/// T8: a YV12 lock can give an RGBA buffer of the frame's size. The frame then
/// sets only the sRGB data space ([`SwSurfaceState::configure_held_rgba`]).
/// That refusal counts toward rejecting RGBA, and its success starts the
/// count again.
#[test]
fn t8_held_rgba_buffer_counts_like_a_configure() {
    let rgba = HAL_PIXEL_FORMAT_RGBA_8888;
    let window = FakeWindow { refuse_data_space: Cell::new(true), ..FakeWindow::default() };
    let mut state = SwSurfaceState::default();
    let mut applied: SwApplied = None;
    assert!(!state.configure_held_rgba(&window, (W, H), SRGB));
    assert_eq!(window.geometry_calls.get(), 0, "the held buffer keeps its geometry");
    assert_eq!(*window.data_spaces.borrow(), [SRGB]);
    for _ in 0..2 {
        assert!(!state.configure(&window, &mut applied, SwSurface::Rgba, (W, H), rgba, SRGB));
    }
    assert!(state.is_rejected(SwSurface::Rgba), "a refused held buffer counts");

    let mut state = SwSurfaceState::default();
    for _ in 0..2 {
        assert!(!state.configure(&window, &mut applied, SwSurface::Rgba, (W, H), rgba, SRGB));
    }
    window.refuse_data_space.set(false);
    assert!(state.configure_held_rgba(&window, (W, H), SRGB));
    window.refuse_data_space.set(true);
    assert!(!state.configure(&window, &mut applied, SwSurface::Rgba, (W, H), rgba, SRGB));
    assert!(!state.is_rejected(SwSurface::Rgba), "an accepted held buffer starts the count again");
}

/// T8: a refused geometry stops before the data space.
#[test]
fn t8_refused_geometry_skips_data_space() {
    let window = FakeWindow { refuse_geometry: Cell::new(true), ..FakeWindow::default() };
    let mut state = SwSurfaceState::default();
    let mut applied: SwApplied = None;
    assert!(!state.configure(&window, &mut applied, SwSurface::Yv12, (W, H), HAL_PIXEL_FORMAT_YV12, BT2020_HLG));
    assert!(window.data_spaces.borrow().is_empty());
    assert_eq!(state.plan(YV12_SHAPE, None).surface, SwSurface::Rgba);
}

/// T5 SDR control: without a tone map, RGBA is the plain matrix conversion.
#[test]
fn t5_sdr_rgba_is_not_tone_mapped() {
    let (pixels, _) = sw_rgba(&grey_p8(126), PixelFormat::Yuv420P, W, H, ColorSpace::Bt709Limited, None).unwrap();
    assert!((126..=130).contains(&pixels[0]), "mid grey mapped to {}", pixels[0]);
    assert_eq!(&pixels[..4], &[pixels[0], pixels[0], pixels[0], 255]);
}
