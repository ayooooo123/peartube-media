//! Pure RGBA straight-alpha subtitle composition. No platform code: the
//! Android subtitle sink locks its ANativeWindow and calls into this; the
//! host fuzz test exercises the same math against hostile inputs.

use crate::backend::SubtitleImage;

/// Where a `canvas_width x canvas_height` subtitle canvas goes on a surface
/// of `surface_width x surface_height`: a buffer of the surface's shape,
/// `(width, height, x, y)`, with the canvas centred at `(x, y)` keeping its
/// own shape. The platform scales the buffer to the surface evenly, so a
/// canvas the size of the video lands on the letterboxed picture and a 16:9
/// Blu-ray canvas fills a 16:9 slot. `None` when a size is empty or the
/// buffer would exceed `max_pixels`: the canvas is then drawn as it is.
pub fn fit_canvas(
    canvas_width: u32,
    canvas_height: u32,
    surface_width: u32,
    surface_height: u32,
    max_pixels: u64,
) -> Option<(u32, u32, u32, u32)> {
    let (cw, ch) = (u64::from(canvas_width), u64::from(canvas_height));
    let (sw, sh) = (u64::from(surface_width), u64::from(surface_height));
    if cw == 0 || ch == 0 || sw == 0 || sh == 0 {
        return None;
    }
    // Rounded to the nearest pixel, never below the canvas.
    let (bw, bh) = if cw * sh >= ch * sw {
        (cw, (cw * sh + sw / 2) / sw)
    } else {
        ((ch * sw + sh / 2) / sh, ch)
    };
    if bw * bh > max_pixels || bw > i32::MAX as u64 || bh > i32::MAX as u64 {
        return None;
    }
    Some((bw as u32, bh as u32, ((bw - cw) / 2) as u32, ((bh - ch) / 2) as u32))
}

/// Blends `images` (straight alpha) into an RGBA buffer of `dst.len()`
/// bytes laid out as `dst_stride`-pixel rows, `dst_height` rows. All
/// coordinates are widened to i64 before the range checks so hostile
/// `x`/`y` values (including i32::MIN/MAX) cannot overflow; the buffer
/// bounds come from the locked surface, not from the caller.
fn compose_row(dst_row: &mut [u8], target_y: i64, max_x: i64, images: &[SubtitleImage]) {
    for img in images {
        if img.width == 0 || img.height == 0 || img.rgba.is_empty() {
            continue;
        }
        let row = target_y - i64::from(img.y);
        if row < 0 || row >= i64::from(img.height) {
            continue;
        }
        let src_stride = img.width as usize * 4;
        for col in 0..i64::from(img.width) {
            let target_x = i64::from(img.x) + col;
            if target_x < 0 || target_x >= max_x {
                continue;
            }
            let src_idx = row as usize * src_stride + col as usize * 4;
            if src_idx + 4 <= img.rgba.len() {
                let src_pixel: [u8; 4] = [
                    img.rgba[src_idx],
                    img.rgba[src_idx + 1],
                    img.rgba[src_idx + 2],
                    img.rgba[src_idx + 3],
                ];
                let dst_idx = target_x as usize * 4;
                if dst_idx + 4 > dst_row.len() {
                    continue;
                }
                let dst_pixel: [u8; 4] = [
                    dst_row[dst_idx],
                    dst_row[dst_idx + 1],
                    dst_row[dst_idx + 2],
                    dst_row[dst_idx + 3],
                ];
                let blended = oxideav_pixfmt::over_straight(src_pixel, dst_pixel);
                dst_row[dst_idx] = blended[0];
                dst_row[dst_idx + 1] = blended[1];
                dst_row[dst_idx + 2] = blended[2];
                dst_row[dst_idx + 3] = blended[3];
            }
        }
    }
}

pub fn compose_straight(
    dst: &mut [u8],
    dst_stride: usize,
    dst_height: usize,
    images: &[SubtitleImage],
    video_width: u32,
) {
    let max_x = dst_stride.min(video_width as usize) as i64;
    if max_x <= 0 || images.is_empty() {
        return;
    }
    for target_y in 0..dst_height {
        let Some(row_start) = target_y
            .checked_mul(dst_stride)
            .and_then(|px| px.checked_mul(4))
        else {
            break;
        };
        if row_start >= dst.len() {
            break;
        }
        let row_len = dst_stride.saturating_mul(4).min(dst.len() - row_start);
        compose_row(&mut dst[row_start..row_start + row_len], target_y as i64, max_x, images);
    }
}

/// Paints straight-alpha subtitle cues onto an already-zeroed `MaybeUninit<u8>`
/// surface buffer one wet scanline at a time — no raw pointer view needed.
#[inline]
pub fn compose_straight_scanlines(
    dst_len: usize,
    dst_stride: usize,
    dst_height: usize,
    images: &[SubtitleImage],
    video_width: u32,
    row_scratch: &mut Vec<u8>,
    mut emit_row: impl FnMut(usize, &[u8]),
) {
    let max_x = dst_stride.min(video_width as usize) as i64;
    if max_x <= 0 || images.is_empty() {
        return;
    }
    for target_y in 0..dst_height {
        let ty = target_y as i64;
        let overlaps = images.iter().any(|img| {
            img.width > 0
                && img.height > 0
                && !img.rgba.is_empty()
                && ty >= i64::from(img.y)
                && ty < i64::from(img.y) + i64::from(img.height)
        });
        if !overlaps {
            continue;
        }
        let Some(row_start) = target_y
            .checked_mul(dst_stride)
            .and_then(|px| px.checked_mul(4))
        else {
            break;
        };
        if row_start >= dst_len {
            break;
        }
        let row_bytes = dst_stride
            .saturating_mul(4)
            .min(dst_len - row_start)
            .min((max_x as usize).saturating_mul(4));
        let usable_bytes = row_bytes & !3;
        if usable_bytes == 0 {
            continue;
        }
        row_scratch.clear();
        row_scratch.resize(usable_bytes, 0);
        compose_row(row_scratch, ty, max_x, images);
        emit_row(row_start, row_scratch);
    }
}

pub fn compose_straight_uninit(
    dst: &mut [std::mem::MaybeUninit<u8>],
    dst_stride: usize,
    dst_height: usize,
    images: &[SubtitleImage],
    video_width: u32,
    row_scratch: &mut Vec<u8>,
) {
    let dst_len = dst.len();
    compose_straight_scanlines(
        dst_len,
        dst_stride,
        dst_height,
        images,
        video_width,
        row_scratch,
        |row_start, pixels| {
            for (out, &byte) in dst[row_start..row_start + pixels.len()]
                .iter_mut()
                .zip(pixels.iter())
            {
                out.write(byte);
            }
        },
    );
}

/// Target HDR subtitle white point in Android `ADATASPACE_SCRGB_LINEAR` units
/// (where `1.0` = 80 nits): `3.125` ≈ 250 nits — bright and legible over HDR10 /
/// Dolby Vision highlights without flashbanging in dark scenes.
pub const HDR_SUBTITLE_SCRGB_WHITE_SCALE: f32 = 250.0 / 80.0;

/// Detects UHD Blu-ray PGS bitmap cues whose palette was pre-attenuated to mid-grey
/// (commonly `Y ≈ 140–185`, sRGB `~145–195`) and returns a linear gain factor to lift
/// peak subtitle white toward `235` before HDR scaling. Leaves already-bright cues
/// (`>= 216`, e.g. text SRT/ASS at `255`) and empty/dark cues untouched (`1.0`).
pub fn uhd_pgs_luma_gain(images: &[SubtitleImage]) -> f32 {
    let mut peak: u8 = 0;
    for img in images {
        for px in img.rgba.chunks_exact(4) {
            if px[3] >= 128 {
                peak = peak.max(px[0].max(px[1]).max(px[2]));
                if peak > 215 {
                    return 1.0;
                }
            }
        }
    }
    if (80..=215).contains(&peak) {
        (235.0 / f32::from(peak)).clamp(1.0, 1.85)
    } else {
        1.0
    }
}

/// Converts an 8-bit sRGB channel value (optionally lifted by `luma_gain`) to
/// scene-linear `[0.0, 1.0]` using the IEC 61966-2-1 transfer function.
#[inline]
pub fn srgb_u8_to_linear(v: u8, luma_gain: f32) -> f32 {
    let c = ((f32::from(v) * luma_gain).min(255.0)) / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// Encodes a non-negative finite `f32` to IEEE 754 binary16 (`f16`) bits.
#[inline]
pub fn f32_to_f16_bits(v: f32) -> u16 {
    if !(v > 0.0) {
        return 0;
    }
    let bits = v.to_bits();
    let exp = ((bits >> 23) & 0xFF) as i32 - 127;
    let mant = bits & 0x007F_FFFF;
    if exp > 15 {
        return 0x7BFF; // max finite half-float (65504.0)
    }
    if exp < -14 {
        // Subnormal half-float
        let shift = -14 - exp;
        if shift > 10 {
            return 0;
        }
        let full_mant = 0x0080_0000 | mant;
        return (full_mant >> (13 + shift)) as u16;
    }
    let h_exp = ((exp + 15) as u16) << 10;
    let h_mant = ((mant + 0x0000_1000) >> 13) as u16;
    h_exp.saturating_add(h_mant)
}

trait ByteSlot {
    fn set(&mut self, v: u8);
}

impl ByteSlot for u8 {
    #[inline]
    fn set(&mut self, v: u8) {
        *self = v;
    }
}

impl ByteSlot for std::mem::MaybeUninit<u8> {
    #[inline]
    fn set(&mut self, v: u8) {
        self.write(v);
    }
}

fn compose_premul_slots<S: ByteSlot>(
    dst: &mut [S],
    dst_stride: usize,
    dst_height: usize,
    images: &[SubtitleImage],
    video_width: u32,
    luma_gain: f32,
    row_scratch: &mut Vec<u8>,
) {
    let dst_len = dst.len();
    let gain = if luma_gain > 1.0 { luma_gain } else { 1.0 };
    compose_straight_scanlines(
        dst_len,
        dst_stride,
        dst_height,
        images,
        video_width,
        row_scratch,
        |row_start, pixels| {
            let out_slice = &mut dst[row_start..row_start + pixels.len()];
            for (dst_px, src_px) in out_slice.chunks_exact_mut(4).zip(pixels.chunks_exact(4)) {
                let a = src_px[3];
                if a == 0 {
                    continue;
                }
                let (r, g, b) = if gain > 1.0 {
                    (
                        (f32::from(src_px[0]) * gain).round().min(255.0) as u16,
                        (f32::from(src_px[1]) * gain).round().min(255.0) as u16,
                        (f32::from(src_px[2]) * gain).round().min(255.0) as u16,
                    )
                } else {
                    (u16::from(src_px[0]), u16::from(src_px[1]), u16::from(src_px[2]))
                };
                let au = u16::from(a);
                dst_px[0].set(((r * au + 127) / 255) as u8);
                dst_px[1].set(((g * au + 127) / 255) as u8);
                dst_px[2].set(((b * au + 127) / 255) as u8);
                dst_px[3].set(a);
            }
        },
    );
}

/// Paints premultiplied RGBA8888 subtitle cues onto an already-zeroed
/// `MaybeUninit<u8>` buffer (matching Android SurfaceFlinger's default
/// `BLEND_MODE_PREMULTIPLIED` for `PixelFormat.TRANSLUCENT` surfaces).
pub fn compose_premul_uninit(
    dst: &mut [std::mem::MaybeUninit<u8>],
    dst_stride: usize,
    dst_height: usize,
    images: &[SubtitleImage],
    video_width: u32,
    luma_gain: f32,
    row_scratch: &mut Vec<u8>,
) {
    compose_premul_slots(dst, dst_stride, dst_height, images, video_width, luma_gain, row_scratch);
}

fn compose_hdr_scrgb_f16_slots<S: ByteSlot>(
    dst: &mut [S],
    dst_stride: usize,
    dst_height: usize,
    images: &[SubtitleImage],
    video_width: u32,
    luma_gain: f32,
    scrgb_white_scale: f32,
    row_scratch: &mut Vec<u8>,
) {
    let max_x = dst_stride.min(video_width as usize) as i64;
    if max_x <= 0 || images.is_empty() {
        return;
    }
    let gain = if luma_gain > 1.0 { luma_gain } else { 1.0 };
    let mut linear_lut = [0.0f32; 256];
    for (i, slot) in linear_lut.iter_mut().enumerate() {
        *slot = srgb_u8_to_linear(i as u8, gain) * scrgb_white_scale;
    }
    let dst_len = dst.len();
    for target_y in 0..dst_height {
        let ty = target_y as i64;
        let overlaps = images.iter().any(|img| {
            img.width > 0
                && img.height > 0
                && !img.rgba.is_empty()
                && ty >= i64::from(img.y)
                && ty < i64::from(img.y) + i64::from(img.height)
        });
        if !overlaps {
            continue;
        }
        let Some(row_start) = target_y
            .checked_mul(dst_stride)
            .and_then(|px| px.checked_mul(8))
        else {
            break;
        };
        if row_start >= dst_len {
            break;
        }
        let avail_px = ((dst_len - row_start) / 8)
            .min(dst_stride)
            .min(max_x as usize);
        if avail_px == 0 {
            continue;
        }
        row_scratch.clear();
        row_scratch.resize(avail_px * 4, 0);
        compose_row(row_scratch, ty, avail_px as i64, images);
        let out_row = &mut dst[row_start..row_start + avail_px * 8];
        for (dst_px, src_px) in out_row.chunks_exact_mut(8).zip(row_scratch.chunks_exact(4)) {
            let a = src_px[3];
            if a == 0 {
                continue;
            }
            let af = f32::from(a) / 255.0;
            let r = f32_to_f16_bits(linear_lut[src_px[0] as usize] * af).to_le_bytes();
            let g = f32_to_f16_bits(linear_lut[src_px[1] as usize] * af).to_le_bytes();
            let b = f32_to_f16_bits(linear_lut[src_px[2] as usize] * af).to_le_bytes();
            let ab = f32_to_f16_bits(af).to_le_bytes();
            dst_px[0].set(r[0]);
            dst_px[1].set(r[1]);
            dst_px[2].set(g[0]);
            dst_px[3].set(g[1]);
            dst_px[4].set(b[0]);
            dst_px[5].set(b[1]);
            dst_px[6].set(ab[0]);
            dst_px[7].set(ab[1]);
        }
    }
}

/// Paints premultiplied `RGBA16F` (`R16G16B16A16_FLOAT`) linear scRGB subtitle
/// cues onto an already-zeroed `MaybeUninit<u8>` buffer (`8` bytes per pixel)
/// for `ADATASPACE_SCRGB_LINEAR`, bypassing Android SurfaceFlinger SDR dimming
/// over HDR10 / Dolby Vision video.
pub fn compose_hdr_scrgb_f16_uninit(
    dst: &mut [std::mem::MaybeUninit<u8>],
    dst_stride: usize,
    dst_height: usize,
    images: &[SubtitleImage],
    video_width: u32,
    luma_gain: f32,
    scrgb_white_scale: f32,
    row_scratch: &mut Vec<u8>,
) {
    compose_hdr_scrgb_f16_slots(
        dst,
        dst_stride,
        dst_height,
        images,
        video_width,
        luma_gain,
        scrgb_white_scale,
        row_scratch,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f16_bits_to_f32(bits: u16) -> f32 {
        let exp = ((bits >> 10) & 0x1F) as i32;
        let mant = (bits & 0x03FF) as u32;
        if exp == 0 {
            if mant == 0 {
                return 0.0;
            }
            return (mant as f32) * 2.0f32.powi(-24);
        }
        let f_exp = ((exp - 15 + 127) as u32) << 23;
        let f_mant = mant << 13;
        f32::from_bits(f_exp | f_mant)
    }

    #[test]
    fn f32_to_f16_roundtrips_hdr_subtitle_values() {
        for &v in &[0.0f32, 0.5, 1.0, 2.5, HDR_SUBTITLE_SCRGB_WHITE_SCALE, 3.5] {
            let rt = f16_bits_to_f32(f32_to_f16_bits(v));
            assert!((rt - v).abs() < 0.01, "v={v} rt={rt}");
        }
    }

    #[test]
    fn uhd_pgs_luma_gain_lifts_dimmed_grey_and_leaves_bright_white_alone() {
        let dimmed = SubtitleImage {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
            rgba: vec![160, 160, 160, 255],
        };
        let gain = uhd_pgs_luma_gain(&[dimmed]);
        assert!((gain - (235.0 / 160.0)).abs() < 0.01, "gain={gain}");

        let bright = SubtitleImage {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
            rgba: vec![255, 255, 255, 255],
        };
        assert_eq!(uhd_pgs_luma_gain(&[bright]), 1.0);
    }

    #[test]
    fn compose_premul_premultiplies_translucent_pixels() {
        let img = SubtitleImage {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
            rgba: vec![200, 100, 50, 128],
        };
        let mut out = vec![0u8; 4];
        let mut scratch = Vec::new();
        compose_premul_slots(&mut out, 1, 1, &[img], 1, 1.0, &mut scratch);
        assert_eq!(out, vec![100, 50, 25, 128]);
    }

    #[test]
    fn compose_hdr_scrgb_f16_emits_calibrated_hdr_white_for_dimmed_pgs() {
        let dimmed_pgs = SubtitleImage {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
            rgba: vec![160, 160, 160, 255],
        };
        let gain = uhd_pgs_luma_gain(std::slice::from_ref(&dimmed_pgs));
        let mut bytes = vec![0u8; 8];
        let mut scratch = Vec::new();
        compose_hdr_scrgb_f16_slots(
            &mut bytes,
            1,
            1,
            &[dimmed_pgs],
            1,
            gain,
            HDR_SUBTITLE_SCRGB_WHITE_SCALE,
            &mut scratch,
        );
        let r = f16_bits_to_f32(u16::from_le_bytes([bytes[0], bytes[1]]));
        let a = f16_bits_to_f32(u16::from_le_bytes([bytes[6], bytes[7]]));
        // Lifted from 160 -> 235 (~0.83 linear) * 3.125 ≈ 2.60 scRGB linear (~208 nits)
        assert!(r > 2.3 && r < 3.2, "expected bright HDR subtitle white, got r={r}");
        assert!((a - 1.0).abs() < 0.001, "expected alpha=1.0, got a={a}");
    }
}
