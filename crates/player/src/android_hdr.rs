//! Pure Android HDR policy: the colour keys MediaCodec gets, whether the
//! video surface carries HDR (the subtitle surface follows it), and how a
//! software-decoded frame reaches the surface.
//!
//! Kept outside `#[cfg(target_os = "android")]` so host `cargo test` and CI
//! exercise it with real demuxed parameters.

#![forbid(unsafe_code)]

use std::sync::LazyLock;

use oxideav_core::{
    CodecParameters, ColorPrimaries, ColorRange, ColorSignal, MatrixCoefficients, PixelFormat,
    TransferCharacteristics, VideoFrame, VideoPlane,
};
use oxideav_pixfmt::{ColorSpace, ConvertOptions, FrameInfo};

use crate::headers::codec;
use crate::headers::types::VideoConfig;

// android.media.MediaFormat COLOR_* constants.
pub const COLOR_STANDARD_BT709: i32 = 1;
pub const COLOR_STANDARD_BT601_PAL: i32 = 2;
pub const COLOR_STANDARD_BT601_NTSC: i32 = 4;
pub const COLOR_STANDARD_BT2020: i32 = 6;
pub const COLOR_TRANSFER_LINEAR: i32 = 1;
pub const COLOR_TRANSFER_SDR_VIDEO: i32 = 3;
pub const COLOR_TRANSFER_ST2084: i32 = 6;
pub const COLOR_TRANSFER_HLG: i32 = 7;
pub const COLOR_RANGE_FULL: i32 = 1;
pub const COLOR_RANGE_LIMITED: i32 = 2;

/// An HDR transfer function.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HdrTransfer {
    /// SMPTE ST 2084 (transfer_characteristics 16).
    Pq,
    /// ARIB STD-B67 (transfer_characteristics 18).
    Hlg,
}

impl HdrTransfer {
    pub fn of(transfer: TransferCharacteristics) -> Option<Self> {
        match transfer {
            TransferCharacteristics::SMPTE_ST2084 => Some(Self::Pq),
            TransferCharacteristics::ARIB_STD_B67 => Some(Self::Hlg),
            _ => None,
        }
    }
}

/// The `MediaFormat` colour keys for a stream. `None` leaves a key unset.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MediaCodecColorKeys {
    pub standard: Option<i32>,
    pub transfer: Option<i32>,
    pub range: Option<i32>,
    /// CTA-861.3 Type 1 `hdr-static-info` from ST 2086 mastering and CLL/FALL.
    pub hdr_static_info: Option<[u8; 25]>,
}

/// The colour keys for `params`, from its codec headers (SPS VUI, AV1
/// sequence header) first and the container second.
pub fn media_codec_color_keys(params: &CodecParameters) -> MediaCodecColorKeys {
    media_codec_color_keys_with(params, codec::video_config(params, &[]).as_ref())
}

pub(crate) fn media_codec_color_keys_with(
    params: &CodecParameters,
    cfg: Option<&VideoConfig>,
) -> MediaCodecColorKeys {
    let sig = params.color_signal;
    let colour = cfg.and_then(|c| c.colour);
    let primaries = colour.map_or(u16::from(sig.primaries.0), |c| c.primaries);
    let transfer = colour.map_or(u16::from(sig.transfer.0), |c| c.transfer);
    let matrix = colour.map_or(u16::from(sig.matrix.0), |c| c.matrix);
    let full = colour.map(|c| c.full_range).or_else(|| sig.range.full_range_flag());

    let standard = if primaries == 9 || matrix == 9 || matrix == 10 {
        Some(COLOR_STANDARD_BT2020)
    } else if primaries == 1 || matrix == 1 {
        Some(COLOR_STANDARD_BT709)
    } else if primaries == 5 || matrix == 5 {
        Some(COLOR_STANDARD_BT601_PAL)
    } else if primaries == 6 || matrix == 6 {
        Some(COLOR_STANDARD_BT601_NTSC)
    } else {
        None
    };
    let transfer = match transfer {
        16 => Some(COLOR_TRANSFER_ST2084),
        18 => Some(COLOR_TRANSFER_HLG),
        8 => Some(COLOR_TRANSFER_LINEAR),
        1 | 6 | 14 | 15 => Some(COLOR_TRANSFER_SDR_VIDEO),
        _ => None,
    };
    let range = full.map(|full| if full { COLOR_RANGE_FULL } else { COLOR_RANGE_LIMITED });
    let mdcv = cfg.and_then(|c| c.mastering_display).or_else(|| codec::container_mdcv(params));
    let clli = cfg.and_then(|c| c.content_light).or_else(|| codec::container_clli(params));
    MediaCodecColorKeys {
        standard,
        transfer,
        range,
        hdr_static_info: codec::build_android_hdr_static_info(mdcv, clli),
    }
}

/// Whether `params` describes HDR video: a PQ or HLG transfer, ST 2086
/// mastering metadata, or a Dolby Vision record, from the container or the
/// codec headers. MP4 and MPEG-TS demuxers leave `params.color_signal`
/// unspecified, so the codec headers carry the signal for those containers.
pub fn video_is_hdr(params: &CodecParameters) -> bool {
    video_is_hdr_with(params, codec::video_config(params, &[]).as_ref())
}

pub(crate) fn video_is_hdr_with(params: &CodecParameters, cfg: Option<&VideoConfig>) -> bool {
    let has_dovi = codec::container_dovi_record(params)
        .or_else(|| codec::find_dovi_box(&params.extradata).map(<[u8]>::to_vec))
        .is_some_and(|rec| rec.len() >= 4);
    has_dovi
        || HdrTransfer::of(params.color_signal.transfer).is_some()
        || cfg
            .and_then(|c| c.colour)
            .is_some_and(|c| matches!(c.transfer, 16 | 18))
        || cfg.is_some_and(|c| c.mastering_display.is_some())
        || codec::container_mdcv(params).is_some()
}

/// `params.color_signal` with unspecified primaries, transfer and matrix
/// filled from the codec headers.
pub fn stream_color_signal(params: &CodecParameters) -> ColorSignal {
    let mut sig = params.color_signal;
    let Some(colour) = codec::video_config(params, &[]).and_then(|c| c.colour) else {
        return sig;
    };
    let code = |v: u16| u8::try_from(v).unwrap_or(2);
    if sig.primaries.is_unspecified() {
        sig.primaries = ColorPrimaries(code(colour.primaries));
    }
    if sig.transfer.is_unspecified() {
        sig.transfer = TransferCharacteristics(code(colour.transfer));
    }
    if sig.matrix.is_unspecified() {
        sig.matrix = MatrixCoefficients(code(colour.matrix));
    }
    sig
}

/// The colour standard of a software surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwStandard {
    Bt2020,
    Bt709,
    Bt601_525,
    Bt601_625,
}

/// How a software frame is described to the surface and converted to RGBA.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SwColor {
    pub standard: SwStandard,
    pub transfer: Option<HdrTransfer>,
    pub full_range: bool,
    /// The YUV matrix and range for a conversion to RGBA.
    pub rgba: ColorSpace,
}

/// Resolves a software frame's colour: the frame's own signal first, then
/// `stream` (see [`stream_color_signal`]), then a size-based default.
/// Studio-range `Y=16..235` maps to true black instead of washed-out grey.
pub fn sw_color(
    params: &CodecParameters,
    stream: ColorSignal,
    frame: &VideoFrame,
    src_fmt: PixelFormat,
    w: u32,
    h: u32,
) -> SwColor {
    let fsig = frame.color_signal().unwrap_or_default();
    let full_range = matches!(
        src_fmt,
        PixelFormat::YuvJ420P | PixelFormat::YuvJ422P | PixelFormat::YuvJ444P
    ) || fsig.range == ColorRange::Full
        || (fsig.range.is_unspecified() && params.resolved_color_range() == ColorRange::Full);
    let matrix = if fsig.matrix.is_unspecified() { stream.matrix } else { fsig.matrix };
    let primaries = if fsig.primaries.is_unspecified() { stream.primaries } else { fsig.primaries };
    let transfer = if fsig.transfer.is_unspecified() { stream.transfer } else { fsig.transfer };

    let standard = if matches!(matrix, MatrixCoefficients::BT2020_NCL | MatrixCoefficients::BT2020_CL)
        || primaries == ColorPrimaries::BT2020
    {
        SwStandard::Bt2020
    } else if matrix == MatrixCoefficients::BT709 || primaries == ColorPrimaries::BT709 {
        SwStandard::Bt709
    } else if matches!(
        matrix,
        MatrixCoefficients::BT601_525 | MatrixCoefficients::SMPTE_ST240 | MatrixCoefficients::FCC
    ) || matches!(
        primaries,
        ColorPrimaries::BT601_525 | ColorPrimaries::SMPTE_ST240 | ColorPrimaries::BT470_SYSTEM_M
    ) {
        SwStandard::Bt601_525
    } else if matrix == MatrixCoefficients::BT470_SYSTEM_BG
        || primaries == ColorPrimaries::BT470_SYSTEM_BG
    {
        SwStandard::Bt601_625
    } else if w >= 1280 || h >= 720 {
        SwStandard::Bt709
    } else {
        SwStandard::Bt601_625
    };
    let rgba = match (standard, full_range) {
        (SwStandard::Bt2020, false) => ColorSpace::Bt2020Limited,
        (SwStandard::Bt2020, true) => ColorSpace::Bt2020Full,
        (SwStandard::Bt709, false) => ColorSpace::Bt709Limited,
        (SwStandard::Bt709, true) => ColorSpace::Bt709Full,
        (SwStandard::Bt601_525 | SwStandard::Bt601_625, false) => ColorSpace::Bt601Limited,
        (SwStandard::Bt601_525 | SwStandard::Bt601_625, true) => ColorSpace::Bt601Full,
    };
    SwColor { standard, transfer: HdrTransfer::of(transfer), full_range, rgba }
}

/// The 4-byte HAL formats that take [`sw_rgba`] pixels byte for byte.
pub const HAL_PIXEL_FORMAT_RGBA_8888: i32 = 1;
pub const HAL_PIXEL_FORMAT_RGBX_8888: i32 = 2;

/// The window calls a software route makes before it locks a buffer.
pub trait SwWindow {
    /// `ANativeWindow_setBuffersGeometry` with a HAL pixel format.
    fn set_geometry(&self, w: u32, h: u32, format: i32) -> bool;
    /// `ANativeWindow_setBuffersDataSpace` with an `ADataSpace` value.
    fn set_data_space(&self, data_space: i32) -> bool;
}

/// The software geometry last applied to a window: width, height, HAL format
/// and data space.
pub type SwApplied = Option<(u32, u32, i32, i32)>;

/// The buffer format a software frame goes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwSurface {
    /// 10-bit YUV with the stream's data space (HDR stays HDR).
    P010,
    /// 8-bit YUV with the stream's data space.
    Yv12,
    /// 8-bit RGBA with the sRGB data space.
    Rgba,
}

/// What one decoded frame can offer each buffer format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SwFrameShape {
    pub p010: bool,
    pub yv12: bool,
}

/// One frame's route to the surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SwPlan {
    pub surface: SwSurface,
    /// Tone-map this HDR transfer to SDR before the sRGB surface shows it.
    pub tone_map: Option<HdrTransfer>,
    /// The surface shows HDR, so the subtitle surface must use BT.2020 PQ.
    pub hdr_output: bool,
}

/// RGBA is the last route. A surface that refuses it this many frames of one
/// size in a row cannot show video ([`SwSurfaceState::is_rejected`]).
const RGBA_REFUSALS_IN_A_ROW: u8 = 3;

/// The buffer formats one surface rejected. A rejection holds until the
/// surface or its geometry is replaced ([`SwSurfaceState::default`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SwSurfaceState {
    p010_rejected: bool,
    yv12_rejected: bool,
    /// RGBA frames of `rgba_refused_size` that the surface refused in a row.
    rgba_refusals: u8,
    rgba_refused_size: (u32, u32),
}

impl SwSurfaceState {
    pub fn plan(&self, shape: SwFrameShape, transfer: Option<HdrTransfer>) -> SwPlan {
        let surface = if shape.p010 && !self.p010_rejected {
            SwSurface::P010
        } else if shape.yv12 && !self.yv12_rejected {
            SwSurface::Yv12
        } else {
            SwSurface::Rgba
        };
        match surface {
            SwSurface::P010 | SwSurface::Yv12 => {
                SwPlan { surface, tone_map: None, hdr_output: transfer.is_some() }
            }
            SwSurface::Rgba => SwPlan { surface, tone_map: transfer, hdr_output: false },
        }
    }

    pub fn reject(&mut self, surface: SwSurface) {
        match surface {
            SwSurface::P010 => self.p010_rejected = true,
            SwSurface::Yv12 => self.yv12_rejected = true,
            SwSurface::Rgba => {}
        }
    }

    /// Counts a refused RGBA frame of `size`. A refusal at a new size starts
    /// the count again: a format change can give the frames a new size on
    /// the same surface.
    fn refuse_rgba(&mut self, size: (u32, u32)) {
        if self.rgba_refused_size != size {
            self.rgba_refused_size = size;
            self.rgba_refusals = 0;
        }
        self.rgba_refusals = self.rgba_refusals.saturating_add(1);
    }

    /// A buffer locked for YV12 refused the YV12 write. The surface stops
    /// using YV12, and the frame takes the RGBA route ([`Self::plan`] then
    /// [`sw_rgba`]). Returns true when the locked buffer can carry that frame:
    /// `RGBA_8888` or `RGBX_8888` of the frame's size. Otherwise the caller
    /// posts the buffer and locks a new one.
    pub fn yv12_write_refused(&mut self, format: i32, buf_w: usize, buf_h: usize, w: usize, h: usize) -> bool {
        self.yv12_rejected = true;
        matches!(format, HAL_PIXEL_FORMAT_RGBA_8888 | HAL_PIXEL_FORMAT_RGBX_8888) && (buf_w, buf_h) == (w, h)
    }

    /// Points `window` at `surface` buffers: `w` × `h` in the HAL `format`,
    /// queued under `data_space`. `applied` caches only the geometry; the data
    /// space is set for every frame, so a buffer never goes out under an older
    /// one. Returns false when the window refuses either call. Then `applied`
    /// is cleared, so the next frame sets both again, and P010 or YV12 is
    /// rejected for this surface. RGBA is rejected after three refusals in a
    /// row at one size. After false, the caller must not present the frame or
    /// change the HDR mode for it.
    pub fn configure(
        &mut self,
        window: &impl SwWindow,
        applied: &mut SwApplied,
        surface: SwSurface,
        (w, h): (u32, u32),
        format: i32,
        data_space: i32,
    ) -> bool {
        let key = Some((w, h, format, data_space));
        let ok = (*applied == key || window.set_geometry(w, h, format)) && window.set_data_space(data_space);
        if ok {
            *applied = key;
            self.rgba_refusals = 0;
        } else {
            *applied = None;
            if surface == SwSurface::Rgba {
                self.refuse_rgba((w, h));
            }
            self.reject(surface);
        }
        ok
    }

    /// Sets the sRGB `data_space` for an RGBA buffer that a YV12 lock gave
    /// ([`Self::yv12_write_refused`]). That buffer already has the frame's
    /// `size`, so the geometry stays. A refusal counts like one in
    /// [`Self::configure`], and an accepted data space starts the count again.
    pub fn configure_held_rgba(&mut self, window: &impl SwWindow, size: (u32, u32), data_space: i32) -> bool {
        let ok = window.set_data_space(data_space);
        if ok {
            self.rgba_refusals = 0;
        } else {
            self.refuse_rgba(size);
        }
        ok
    }

    /// True when the surface rejected `surface`. A rejected RGBA leaves no
    /// route, so the caller reports a fatal error.
    pub fn is_rejected(&self, surface: SwSurface) -> bool {
        match surface {
            SwSurface::P010 => self.p010_rejected,
            SwSurface::Yv12 => self.yv12_rejected,
            SwSurface::Rgba => self.rgba_refusals >= RGBA_REFUSALS_IN_A_ROW,
        }
    }
}

/// Converts a software frame to packed 8-bit RGBA for an sRGB surface and
/// returns the pixels with their row stride. With `tone_map`, the frame is
/// converted at 16 bits per channel and tone-mapped to SDR BT.709.
pub fn sw_rgba(
    frame: &VideoFrame,
    src_fmt: PixelFormat,
    w: u32,
    h: u32,
    rgba: ColorSpace,
    tone_map: Option<HdrTransfer>,
) -> oxideav_core::Result<(Vec<u8>, usize)> {
    let opts = ConvertOptions::new().with_color_space(rgba);
    let info = FrameInfo::new(src_fmt, w, h);
    match tone_map {
        None => {
            let mut out = oxideav_pixfmt::convert(frame, info, PixelFormat::Rgba, &opts)?;
            let plane = out.planes.swap_remove(0);
            Ok((plane.data, plane.stride))
        }
        Some(transfer) => {
            let wide = yuv420_to_16(frame, src_fmt, w as usize, h as usize);
            let (frame, info) = match &wide {
                Some(wide) => (wide, FrameInfo::new(PixelFormat::Yuv420P16Le, w, h)),
                None => (frame, info),
            };
            let deep = oxideav_pixfmt::convert(frame, info, PixelFormat::Rgba64Le, &opts)?;
            let plane = &deep.planes[0];
            let (w, h) = (w as usize, h as usize);
            Ok((tone_map_rgba64(&plane.data, plane.stride, w, h, transfer), w * 4))
        }
    }
}

/// Widens 8- to 12-bit YUV 4:2:0 to 16 bits with the BT.2100 bit shift, so
/// limited-range black and the chroma midpoint stay exact. The converter
/// widens 8-bit samples by ×257, which moves the chroma midpoint, and the
/// tone map turns that offset into a visible tint on grey. Returns `None`
/// for other formats and for planes too short for `w` × `h`.
fn yuv420_to_16(frame: &VideoFrame, src_fmt: PixelFormat, w: usize, h: usize) -> Option<VideoFrame> {
    let (bytes, shift) = match src_fmt {
        PixelFormat::Yuv420P => (1, 8),
        PixelFormat::Yuv420P10Le => (2, 6),
        PixelFormat::Yuv420P12Le => (2, 4),
        _ => return None,
    };
    let mask = u16::MAX >> shift;
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let mut planes = Vec::with_capacity(3);
    for (plane, (pw, ph)) in frame.planes.get(..3)?.iter().zip([(w, h), (cw, ch), (cw, ch)]) {
        let mut data = Vec::with_capacity(pw * ph * 2);
        for row in 0..ph {
            let line = plane.data.get(row * plane.stride..)?.get(..pw * bytes)?;
            if bytes == 1 {
                data.extend(line.iter().flat_map(|&v| (u16::from(v) << shift).to_le_bytes()));
            } else {
                data.extend(
                    line.chunks_exact(2)
                        .flat_map(|b| ((u16::from_le_bytes([b[0], b[1]]) & mask) << shift).to_le_bytes()),
                );
            }
        }
        planes.push(VideoPlane { stride: pw * 2, data });
    }
    Some(VideoFrame { pts: frame.pts, planes })
}

/// BT.2408 HDR reference white: SDR white on the output.
const REFERENCE_WHITE_NITS: f32 = 203.0;
/// BT.2100 nominal HLG display peak.
const HLG_PEAK_NITS: f32 = 1000.0;
/// BT.2100 HLG system gamma at a 1000 cd/m² peak.
const HLG_SYSTEM_GAMMA: f32 = 1.2;
/// Linear level (relative to reference white) where highlight roll-off starts.
const KNEE: f32 = 0.75;
const LUT_BITS: u32 = 12;
const LUT_SIZE: usize = 1 << LUT_BITS;
/// BT.2087 linear BT.2020 to BT.709 primaries.
const BT2020_TO_BT709: [[f32; 3]; 3] = [
    [1.6605, -0.5876, -0.0728],
    [-0.1246, 1.1329, -0.0083],
    [-0.0182, -0.1006, 1.1187],
];

fn lut<T>(f: impl Fn(f32) -> T) -> Vec<T> {
    (0..LUT_SIZE).map(|i| f(i as f32 / (LUT_SIZE - 1) as f32)).collect()
}

/// PQ 12-bit code to linear light relative to reference white.
static PQ_LUT: LazyLock<Vec<f32>> =
    LazyLock::new(|| lut(|e| oxideav_pixfmt::transfer::pq_eotf(e) / REFERENCE_WHITE_NITS));
/// HLG 12-bit code to scene light in `[0, 1]`.
static HLG_LUT: LazyLock<Vec<f32>> = LazyLock::new(|| lut(oxideav_pixfmt::transfer::hlg_inverse_oetf));
/// Linear light in `[0, 1]` (12-bit index) to 8-bit sRGB.
static SRGB_LUT: LazyLock<Vec<u8>> = LazyLock::new(|| {
    lut(|l| {
        let v = if l <= 0.003_130_8 { 12.92 * l } else { 1.055 * l.powf(1.0 / 2.4) - 0.055 };
        (v * 255.0).round().clamp(0.0, 255.0) as u8
    })
});

/// Maps PQ or HLG BT.2020 `Rgba64Le` pixels to 8-bit sRGB BT.709 RGBA.
/// Reference white lands near SDR white; highlights above `KNEE` roll off
/// toward 1.0 on the brightest channel, so hue holds and nothing clips hard.
pub fn tone_map_rgba64(src: &[u8], stride: usize, w: usize, h: usize, transfer: HdrTransfer) -> Vec<u8> {
    let decode: &[f32] = match transfer {
        HdrTransfer::Pq => &PQ_LUT,
        HdrTransfer::Hlg => &HLG_LUT,
    };
    let encode: &[u8] = &SRGB_LUT;
    let hlg_gain = HLG_PEAK_NITS / REFERENCE_WHITE_NITS;
    let mut out = vec![0u8; w * h * 4];
    if out.is_empty() {
        return out;
    }
    for (src_row, dst_row) in src.chunks(stride.max(1)).take(h).zip(out.chunks_exact_mut(w * 4)) {
        for (px, dst) in src_row.chunks_exact(8).take(w).zip(dst_row.chunks_exact_mut(4)) {
            let channel = |i: usize| decode[usize::from(u16::from_le_bytes([px[i], px[i + 1]]) >> (16 - LUT_BITS))];
            let (mut r, mut g, mut b) = (channel(0), channel(2), channel(4));
            if transfer == HdrTransfer::Hlg {
                let y_s = 0.2627 * r + 0.6780 * g + 0.0593 * b;
                let gain = if y_s > 0.0 { hlg_gain * y_s.powf(HLG_SYSTEM_GAMMA - 1.0) } else { 0.0 };
                (r, g, b) = (r * gain, g * gain, b * gain);
            }
            let m = &BT2020_TO_BT709;
            let mut rgb = [
                (m[0][0] * r + m[0][1] * g + m[0][2] * b).max(0.0),
                (m[1][0] * r + m[1][1] * g + m[1][2] * b).max(0.0),
                (m[2][0] * r + m[2][1] * g + m[2][2] * b).max(0.0),
            ];
            let peak = rgb[0].max(rgb[1]).max(rgb[2]);
            if peak > KNEE {
                let rolled = KNEE + (1.0 - KNEE) * (1.0 - (-(peak - KNEE) / (1.0 - KNEE)).exp());
                let scale = rolled / peak;
                rgb.iter_mut().for_each(|c| *c *= scale);
            }
            for (d, c) in dst.iter_mut().zip(rgb) {
                *d = encode[(c.min(1.0) * (LUT_SIZE - 1) as f32).round() as usize];
            }
            dst[3] = 255;
        }
    }
    out
}
