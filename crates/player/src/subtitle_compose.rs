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

/// Target HDR subtitle peak luminance in nits (`250 nits` ≈ `0.6015` ST2084 PQ) —
/// crisp, steady white over HDR10 / HDR10+ / Dolby Vision highlights without
/// flashbanging in dark scenes, and independent of SurfaceFlinger SDR dimming.
pub const HDR_SUBTITLE_PEAK_NITS: f32 = 250.0;

/// Smooth pixel-local sRGB luma lift applied to HDR subtitles so pre-attenuated
/// UHD Blu-ray PGS palettes (commonly `Y ≈ 160–185`) land cleanly around
/// `200–250 nits` without per-cue peak sniffing or fade-frame step jumps.
pub const HDR_SUBTITLE_LUMA_LIFT: f32 = 1.30;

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

/// Converts linear BT.709 / sRGB primaries to linear BT.2020 primaries (ITU-R BT.2087).
#[inline]
pub fn bt709_to_bt2020_linear(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    let r2020 = 0.627_404 * r + 0.329_282 * g + 0.043_314 * b;
    let g2020 = 0.069_097 * r + 0.919_540 * g + 0.011_363 * b;
    let b2020 = 0.016_392 * r + 0.088_013 * g + 0.895_595 * b;
    (
        r2020.clamp(0.0, 1.0),
        g2020.clamp(0.0, 1.0),
        b2020.clamp(0.0, 1.0),
    )
}

/// Encodes absolute linear luminance in nits (`0.0..=10000.0`) to normalized
/// SMPTE ST 2084 (PQ) `[0.0, 1.0]`.
#[inline]
pub fn linear_nits_to_pq(nits: f32) -> f32 {
    if nits.is_nan() || nits <= 0.0 {
        return 0.0;
    }
    const M1: f32 = 2610.0 / 16384.0;
    const M2: f32 = 2523.0 / 32.0;
    const C1: f32 = 3424.0 / 4096.0;
    const C2: f32 = 2413.0 / 128.0;
    const C3: f32 = 2392.0 / 128.0;
    let y = (nits / 10_000.0).clamp(0.0, 1.0);
    let ym = y.powf(M1);
    ((C1 + C2 * ym) / (1.0 + C3 * ym)).powf(M2).clamp(0.0, 1.0)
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

fn compose_hdr_bt2020_pq_slots<S: ByteSlot>(
    dst: &mut [S],
    dst_stride: usize,
    dst_height: usize,
    images: &[SubtitleImage],
    video_width: u32,
    peak_nits: f32,
    luma_lift: f32,
    row_scratch: &mut Vec<u8>,
) {
    let dst_len = dst.len();
    let lift = if luma_lift > 1.0 { luma_lift } else { 1.0 };
    let nits = peak_nits.clamp(80.0, 1000.0);
    let mut linear_lut = [0.0f32; 256];
    let mut neutral_pq_lut = [0u16; 256];
    for i in 0..256 {
        let lin = srgb_u8_to_linear(i as u8, lift);
        linear_lut[i] = lin;
        neutral_pq_lut[i] = (linear_nits_to_pq(lin * nits) * 255.0).round() as u16;
    }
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
                let au = u16::from(a);
                let (pr, pg, pb) = if src_px[0] == src_px[1] && src_px[1] == src_px[2] {
                    let v = neutral_pq_lut[src_px[0] as usize];
                    (v, v, v)
                } else {
                    let (r2020, g2020, b2020) = bt709_to_bt2020_linear(
                        linear_lut[src_px[0] as usize],
                        linear_lut[src_px[1] as usize],
                        linear_lut[src_px[2] as usize],
                    );
                    (
                        (linear_nits_to_pq(r2020 * nits) * 255.0).round() as u16,
                        (linear_nits_to_pq(g2020 * nits) * 255.0).round() as u16,
                        (linear_nits_to_pq(b2020 * nits) * 255.0).round() as u16,
                    )
                };
                // Premultiply in buffer space so SurfaceFlinger HWC and Skia RenderEngine
                // both unpremultiply before applying the ST2084 PQ EOTF.
                dst_px[0].set(((pr * au + 127) / 255) as u8);
                dst_px[1].set(((pg * au + 127) / 255) as u8);
                dst_px[2].set(((pb * au + 127) / 255) as u8);
                dst_px[3].set(a);
            }
        },
    );
}

/// Paints premultiplied `RGBA8888` subtitle cues encoded as absolute-luminance
/// `ADATASPACE_BT2020_PQ` (`ST2084`) onto an already-zeroed `MaybeUninit<u8>`
/// buffer, so Android HWC and GPU `RenderEngine` render steady ~250-nit HDR
/// subtitles over HDR10 / HDR10+ / Dolby Vision video without SDR dimming or
/// composition-path flashing.
pub fn compose_hdr_bt2020_pq_uninit(
    dst: &mut [std::mem::MaybeUninit<u8>],
    dst_stride: usize,
    dst_height: usize,
    images: &[SubtitleImage],
    video_width: u32,
    peak_nits: f32,
    luma_lift: f32,
    row_scratch: &mut Vec<u8>,
) {
    compose_hdr_bt2020_pq_slots(
        dst,
        dst_stride,
        dst_height,
        images,
        video_width,
        peak_nits,
        luma_lift,
        row_scratch,
    );
}

/// Tight bounding box of `images` clamped to `video_w x video_h`.
pub fn tight_bounds(
    images: &[SubtitleImage],
    video_w: usize,
    video_h: usize,
) -> Option<(usize, usize, usize, usize)> {
    let mut min_x = usize::MAX;
    let mut min_y = usize::MAX;
    let mut max_x = 0usize;
    let mut max_y = 0usize;
    for img in images {
        if img.width == 0 || img.height == 0 {
            continue;
        }
        let stride = (img.width as usize).checked_mul(4)?;
        let expected = stride.checked_mul(img.height as usize)?;
        if img.rgba.len() < expected {
            continue;
        }
        let x0_i = i64::from(img.x);
        let y0_i = i64::from(img.y);
        let x1_i = x0_i.saturating_add(i64::from(img.width));
        let y1_i = y0_i.saturating_add(i64::from(img.height));
        let cx0 = x0_i.clamp(0, video_w as i64) as usize;
        let cy0 = y0_i.clamp(0, video_h as i64) as usize;
        let cx1 = x1_i.clamp(0, video_w as i64) as usize;
        let cy1 = y1_i.clamp(0, video_h as i64) as usize;
        if cx0 < cx1 && cy0 < cy1 {
            min_x = min_x.min(cx0);
            min_y = min_y.min(cy0);
            max_x = max_x.max(cx1);
            max_y = max_y.max(cy1);
        }
    }
    (min_x < max_x && min_y < max_y).then_some((min_x, min_y, max_x, max_y))
}

/// Blends straight-alpha RGBA `images` into a tight-bounded premultiplied RGBA8888
/// buffer suitable for CoreGraphics (`CGImageAlphaInfo::PremultipliedLast`).
///
/// Uses widened `u32` arithmetic with rounding and no division by output alpha,
/// guaranteeing valid premultiplied channels (`r, g, b <= a`) and zero overflow
/// on overlapping translucent cues. Returns `(rgba_bytes, x, y, width, height)`.
pub fn compose_premultiplied_tight(
    images: &[SubtitleImage],
    video_width: u32,
    video_height: u32,
) -> Option<(Vec<u8>, u32, u32, u32, u32)> {
    if images.is_empty() || video_width == 0 || video_height == 0 {
        return None;
    }
    let vw = video_width as usize;
    let vh = video_height as usize;
    let (bx0, by0, bx1, by1) = tight_bounds(images, vw, vh)?;
    let w = bx1 - bx0;
    let h = by1 - by0;
    let byte_len = w.checked_mul(h)?.checked_mul(4)?;
    if byte_len > 256 * 1024 * 1024 {
        return None;
    }
    let mut buf = vec![0u8; byte_len];
    for img in images {
        if img.width == 0 || img.height == 0 {
            continue;
        }
        let Some(stride) = (img.width as usize).checked_mul(4) else {
            continue;
        };
        let Some(expected) = stride.checked_mul(img.height as usize) else {
            continue;
        };
        if img.rgba.len() < expected {
            continue;
        }
        let x0_i = i64::from(img.x);
        let y0_i = i64::from(img.y);
        let x1_i = x0_i.saturating_add(i64::from(img.width));
        let y1_i = y0_i.saturating_add(i64::from(img.height));
        let cx0 = x0_i.max(bx0 as i64).min(bx1 as i64);
        let cy0 = y0_i.max(by0 as i64).min(by1 as i64);
        let cx1 = x1_i.max(bx0 as i64).min(bx1 as i64);
        let cy1 = y1_i.max(by0 as i64).min(by1 as i64);
        if cx0 >= cx1 || cy0 >= cy1 {
            continue;
        }
        for vy_i in cy0..cy1 {
            let row = (vy_i - y0_i) as usize;
            let dy = (vy_i as usize) - by0;
            for vx_i in cx0..cx1 {
                let col = (vx_i - x0_i) as usize;
                let s = row * stride + col * 4;
                let a = u32::from(img.rgba[s + 3]);
                if a == 0 {
                    continue;
                }
                let r = u32::from(img.rgba[s]);
                let g = u32::from(img.rgba[s + 1]);
                let b = u32::from(img.rgba[s + 2]);
                let dx = (vx_i as usize) - bx0;
                let d = (dy * w + dx) * 4;
                if a == 255 {
                    buf[d] = r as u8;
                    buf[d + 1] = g as u8;
                    buf[d + 2] = b as u8;
                    buf[d + 3] = 255;
                } else {
                    // Source is straight RGBA; destination in `buf` is premultiplied RGBA.
                    let inv_a = 255 - a;
                    let dr = u32::from(buf[d]);
                    let dg = u32::from(buf[d + 1]);
                    let db = u32::from(buf[d + 2]);
                    let da = u32::from(buf[d + 3]);
                    let out_a = a + (da * inv_a + 127) / 255;
                    let out_r = (r * a + dr * inv_a + 127) / 255;
                    let out_g = (g * a + dg * inv_a + 127) / 255;
                    let out_b = (b * a + db * inv_a + 127) / 255;
                    buf[d] = out_r.min(out_a) as u8;
                    buf[d + 1] = out_g.min(out_a) as u8;
                    buf[d + 2] = out_b.min(out_a) as u8;
                    buf[d + 3] = out_a.min(255) as u8;
                }
            }
        }
    }
    Some((buf, bx0 as u32, by0 as u32, w as u32, h as u32))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linear_nits_to_pq_matches_st2084_reference_points() {
        assert_eq!(linear_nits_to_pq(0.0), 0.0);
        assert!((linear_nits_to_pq(100.0) - 0.5081).abs() < 0.002);
        assert!((linear_nits_to_pq(250.0) - 0.6015).abs() < 0.002);
        assert!((linear_nits_to_pq(10_000.0) - 1.0).abs() < 0.0001);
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
    fn compose_hdr_bt2020_pq_emits_steady_neutral_hdr_white_and_monotonic_ramp() {
        let mut scratch = Vec::new();
        let mut prev = 0u8;
        for v in [0u8, 80, 140, 160, 180, 200, 215, 216, 235, 255] {
            let img = SubtitleImage {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
                rgba: vec![v, v, v, 255],
            };
            let mut out = vec![0u8; 4];
            compose_hdr_bt2020_pq_slots(
                &mut out,
                1,
                1,
                &[img],
                1,
                HDR_SUBTITLE_PEAK_NITS,
                HDR_SUBTITLE_LUMA_LIFT,
                &mut scratch,
            );
            assert_eq!(out[0], out[1]);
            assert_eq!(out[1], out[2]);
            assert_eq!(out[3], 255);
            assert!(out[0] >= prev, "non-monotonic PQ output at v={v}: {} < {prev}", out[0]);
            prev = out[0];
        }
        // Full white at 250 nits encodes to PQ ~0.6015 * 255 ≈ 153
        assert!((151..=156).contains(&prev), "expected ~153 PQ white, got {prev}");

        // Translucent pixel premultiplies PQ-encoded value cleanly
        let semi = SubtitleImage {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
            rgba: vec![255, 255, 255, 128],
        };
        let mut out = vec![0u8; 4];
        compose_hdr_bt2020_pq_slots(
            &mut out,
            1,
            1,
            &[semi],
            1,
            HDR_SUBTITLE_PEAK_NITS,
            HDR_SUBTITLE_LUMA_LIFT,
            &mut scratch,
        );
        assert!((75..=79).contains(&out[0]), "expected ~77 premul PQ, got {}", out[0]);
        assert_eq!(out[3], 128);
    }

    #[test]
    fn compose_premultiplied_tight_emits_valid_premultiplied_pixels_without_overflow() {
        let semi_white = SubtitleImage {
            x: 4,
            y: 6,
            width: 1,
            height: 1,
            rgba: vec![255, 255, 255, 128],
        };
        let (buf1, x, y, w, h) =
            compose_premultiplied_tight(std::slice::from_ref(&semi_white), 16, 16)
                .expect("single translucent pixel");
        assert_eq!((x, y, w, h), (4, 6, 1, 1));
        // Straight (255, 255, 255, 128) over clear must become premultiplied (128, 128, 128, 128).
        assert_eq!(buf1, vec![128, 128, 128, 128]);

        // Two overlapping straight white translucent pixels must not overflow u16 and must
        // yield premultiplied white at alpha = 128 + round(128 * 127 / 255) = 192.
        let (buf2, ..) =
            compose_premultiplied_tight(&[semi_white.clone(), semi_white], 16, 16)
                .expect("two overlapping translucent pixels");
        assert_eq!(buf2, vec![192, 192, 192, 192]);
        assert!(buf2[0] <= buf2[3] && buf2[1] <= buf2[3] && buf2[2] <= buf2[3]);

        // Overlapping distinct colors: red (255,0,0,128) over green (0,255,0,128).
        let semi_green = SubtitleImage {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
            rgba: vec![0, 255, 0, 128],
        };
        let semi_red = SubtitleImage {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
            rgba: vec![255, 0, 0, 128],
        };
        let (buf3, ..) = compose_premultiplied_tight(&[semi_green, semi_red], 16, 16)
            .expect("red over green");
        assert_eq!(buf3, vec![128, 64, 0, 192]);
    }
}
