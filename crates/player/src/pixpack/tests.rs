use super::*;
use std::hint::black_box;
use std::time::Instant;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }
}

type Il8 = unsafe fn(*const u8, *const u8, *mut u8, usize) -> usize;
type Sh16 = unsafe fn(*const u8, *mut u8, usize, u32, u16) -> usize;
type IlSh16 = unsafe fn(*const u8, *const u8, *mut u8, usize, u32, u16) -> usize;

/// Every SIMD body this machine can run, plus the dispatched one.
fn paths() -> Vec<(&'static str, Il8, Sh16, IlSh16)> {
    let mut out: Vec<(&'static str, Il8, Sh16, IlSh16)> = vec![(
        "dispatch",
        simd::interleave_u8,
        simd::shift_u16,
        simd::interleave_shift_u16,
    )];
    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    out.push(("neon", neon::interleave_u8, neon::shift_u16, neon::interleave_shift_u16));
    #[cfg(target_arch = "x86_64")]
    {
        out.push(("sse2", sse2::interleave_u8, sse2::shift_u16, sse2::interleave_shift_u16));
        if std::is_x86_feature_detected!("avx2") {
            out.push(("avx2", avx2::interleave_u8, avx2::shift_u16, avx2::interleave_shift_u16));
        }
    }
    out
}

const SHIFTS: [(u32, u16); 7] = [
    (6, 0xFFFF),
    (6, 0xFFC0),
    (4, 0xFFFF),
    (4, 0xFFC0),
    (0, 0xFFFF),
    (0, 0xFFC0),
    (15, 0x5A5A),
];

#[test]
fn every_simd_path_matches_scalar() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let lengths = (0..=130).chain([255, 256, 257, 959, 960, 961, 1919, 1920, 1921]);
    for n in lengths {
        // Start one byte in so no path can lean on alignment.
        let u = rng.bytes(2 * n + 1);
        let v = rng.bytes(2 * n + 1);
        let (u, v) = (&u[1..], &v[1..]);
        for (name, il8, sh16, ilsh16) in paths() {
            let mut want = vec![0u8; 2 * n];
            let mut got = vec![0u8; 2 * n];
            unsafe {
                scalar::interleave_u8(u.as_ptr(), v.as_ptr(), want.as_mut_ptr(), 0, n);
                let done = il8(u.as_ptr(), v.as_ptr(), got.as_mut_ptr(), n);
                assert!(done <= n);
                scalar::interleave_u8(u.as_ptr(), v.as_ptr(), got.as_mut_ptr(), done, n);
            }
            assert_eq!(got, want, "{name} interleave_u8 n={n}");
            for (shift, mask) in SHIFTS {
                let mut want = vec![0u8; 2 * n];
                let mut got = vec![0u8; 2 * n];
                unsafe {
                    scalar::shift_u16(u.as_ptr(), want.as_mut_ptr(), 0, n, shift, mask);
                    let done = sh16(u.as_ptr(), got.as_mut_ptr(), n, shift, mask);
                    assert!(done <= n);
                    scalar::shift_u16(u.as_ptr(), got.as_mut_ptr(), done, n, shift, mask);
                }
                assert_eq!(got, want, "{name} shift_u16 n={n} shift={shift} mask={mask:#x}");
                let mut want = vec![0u8; 4 * n];
                let mut got = vec![0u8; 4 * n];
                unsafe {
                    scalar::interleave_shift_u16(u.as_ptr(), v.as_ptr(), want.as_mut_ptr(), 0, n, shift, mask);
                    let done = ilsh16(u.as_ptr(), v.as_ptr(), got.as_mut_ptr(), n, shift, mask);
                    assert!(done <= n);
                    scalar::interleave_shift_u16(u.as_ptr(), v.as_ptr(), got.as_mut_ptr(), done, n, shift, mask);
                }
                assert_eq!(got, want, "{name} interleave_shift_u16 n={n} shift={shift} mask={mask:#x}");
            }
        }
    }
}

/// Independent per-sample references for a whole picture.
fn sample(p: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([p[2 * i], p[2 * i + 1]])
}

/// Packs padded planar 4:2:0 frames, with odd sizes, row by row through the public kernels
/// into padded destinations, then checks every visible byte against a per-sample reference
/// and that no kernel touched the destination's row padding.
#[test]
fn padded_odd_frames_pack_exactly_and_keep_row_padding() {
    let mut rng = Rng(0xD1B5_4A32_D192_ED03);
    for (w, h) in [(1usize, 1usize), (3, 3), (17, 5), (33, 7), (95, 3), (1921, 3), (64, 2)] {
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        for bytes_per in [1usize, 2] {
            let ys = w * bytes_per + 13;
            let cs = cw * bytes_per + 7;
            let y = rng.bytes(ys * h);
            let u = rng.bytes(cs * ch);
            let v = rng.bytes(cs * ch);
            let yd_stride = w * bytes_per + 19;
            let cd_stride = cw * 2 * bytes_per + 11;
            let mut yd = vec![0xA5u8; yd_stride * h];
            let mut cd = vec![0x5Au8; cd_stride * ch];
            for (shift, mask) in SHIFTS {
                for r in 0..h {
                    let src = &y[r * ys..];
                    let dst = &mut yd[r * yd_stride..r * yd_stride + w * bytes_per];
                    if bytes_per == 1 {
                        copy(&src[..w], dst);
                    } else {
                        shift_u16(src, dst, shift, mask);
                    }
                }
                for r in 0..ch {
                    let (us, vs) = (&u[r * cs..], &v[r * cs..]);
                    let dst = &mut cd[r * cd_stride..r * cd_stride + cw * 2 * bytes_per];
                    if bytes_per == 1 {
                        interleave_u8(us, vs, dst);
                    } else {
                        interleave_shift_u16(us, vs, dst, shift, mask);
                    }
                }
                for r in 0..h {
                    let row = &yd[r * yd_stride..(r + 1) * yd_stride];
                    for x in 0..w {
                        if bytes_per == 1 {
                            assert_eq!(row[x], y[r * ys + x]);
                        } else {
                            let want = (sample(&y[r * ys..], x) << shift) & mask;
                            assert_eq!(sample(row, x), want, "Y {w}x{h} r={r} x={x}");
                        }
                    }
                    assert!(row[w * bytes_per..].iter().all(|&b| b == 0xA5), "Y padding {w}x{h}");
                }
                for r in 0..ch {
                    let row = &cd[r * cd_stride..(r + 1) * cd_stride];
                    for x in 0..cw {
                        if bytes_per == 1 {
                            assert_eq!(row[2 * x], u[r * cs + x]);
                            assert_eq!(row[2 * x + 1], v[r * cs + x]);
                        } else {
                            assert_eq!(sample(row, 2 * x), (sample(&u[r * cs..], x) << shift) & mask);
                            assert_eq!(sample(row, 2 * x + 1), (sample(&v[r * cs..], x) << shift) & mask);
                        }
                    }
                    assert!(row[cw * 2 * bytes_per..].iter().all(|&b| b == 0x5A), "UV padding {w}x{h}");
                }
                if bytes_per == 1 {
                    break;
                }
            }
        }
    }
}

#[test]
fn fill_writes_every_byte_of_both_destination_types() {
    for &(len, byte) in &[(0usize, 0xA5u8), (1, 0x00), (7, 0xA5), (31, 0x3C), (33, 0xFF), (259, 0x81)] {
        let mut init = vec![0x5Au8; len];
        fill(&mut init[..], byte);
        assert!(init.iter().all(|&b| b == byte), "fill [u8] len={len} byte={byte:#x}");
        let mut uninit = vec![MaybeUninit::<u8>::uninit(); len];
        fill(&mut uninit[..], byte);
        // SAFETY: `fill` initialized every byte of `uninit` above.
        let got: Vec<u8> = uninit.iter().map(|b| unsafe { b.assume_init() }).collect();
        assert!(got.iter().all(|&b| b == byte), "fill MaybeUninit len={len} byte={byte:#x}");
    }
}

#[test]
fn uninit_destinations_take_the_same_bytes() {
    let mut rng = Rng(7);
    let n = 77;
    let u = rng.bytes(2 * n);
    let v = rng.bytes(2 * n);
    let mut init = vec![0u8; 4 * n];
    let mut uninit = vec![MaybeUninit::<u8>::uninit(); 4 * n];
    interleave_shift_u16(&u, &v, &mut init[..], 6, 0xFFC0);
    interleave_shift_u16(&u, &v, &mut uninit[..], 6, 0xFFC0);
    let uninit: Vec<u8> = uninit.iter().map(|b| unsafe { b.assume_init() }).collect();
    assert_eq!(init, uninit);
}

// ---------------------------------------------------------------------------------------
// Benchmark: `cargo test --release -p player --lib pixpack::tests::bench -- --ignored --nocapture`.
// The "before" kernels are the per-frame loops these kernels replaced, kept verbatim.

struct Plane {
    data: Vec<u8>,
    stride: usize,
}

struct Frame {
    w: usize,
    h: usize,
    planes: [Plane; 3],
}

fn frame(rng: &mut Rng, w: usize, h: usize, bytes_per: usize) -> Frame {
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    // Decoders pad rows to 64 bytes.
    let plane = |rng: &mut Rng, pw: usize, ph: usize| {
        let stride = (pw * bytes_per).next_multiple_of(64);
        let mut data = rng.bytes(stride * ph);
        if bytes_per == 2 {
            for s in data.chunks_exact_mut(2) {
                s[1] &= 0x03;
            }
        }
        Plane { data, stride }
    };
    Frame {
        w,
        h,
        planes: [plane(rng, w, h), plane(rng, cw, ch), plane(rng, cw, ch)],
    }
}

/// CoreVideo-style biplanar destination with 64-byte row alignment.
struct BiDst {
    y: Vec<u8>,
    y_stride: usize,
    uv: Vec<u8>,
    uv_stride: usize,
}

fn bi_dst(w: usize, h: usize, bytes_per: usize) -> BiDst {
    let y_stride = (w * bytes_per).next_multiple_of(64);
    let uv_stride = (w.div_ceil(2) * 2 * bytes_per).next_multiple_of(64);
    BiDst {
        y: vec![0; y_stride * h],
        y_stride,
        uv: vec![0; uv_stride * h.div_ceil(2)],
        uv_stride,
    }
}

/// Apple `try_pack_direct_planar_into_pixel_buffer`, 8-bit branch, before.
fn apple_nv12_before(f: &Frame, d: &mut BiDst) {
    let (width, y_h, cw, ch) = (f.w, f.h, f.w.div_ceil(2), f.h.div_ceil(2));
    let (yp, up, vp) = (&f.planes[0], &f.planes[1], &f.planes[2]);
    let (y_dst, y_stride, uv_dst, uv_stride) = (&mut d.y, d.y_stride, &mut d.uv, d.uv_stride);
    for r in 0..y_h {
        let s = r * yp.stride;
        let d = r * y_stride;
        let n = width.min(yp.stride).min(y_stride);
        if s + n <= yp.data.len() {
            y_dst[d..d + n].copy_from_slice(&yp.data[s..s + n]);
        }
    }
    for r in 0..ch {
        let su = r * up.stride;
        let sv = r * vp.stride;
        let d = r * uv_stride;
        let pairs = cw.min(up.stride).min(vp.stride).min(uv_stride / 2);
        for x in 0..pairs {
            if su + x < up.data.len() && sv + x < vp.data.len() {
                uv_dst[d + x * 2] = up.data[su + x];
                uv_dst[d + x * 2 + 1] = vp.data[sv + x];
            }
        }
    }
}

/// Apple 8-bit branch, after.
fn apple_nv12_after(f: &Frame, d: &mut BiDst) {
    let (width, y_h, cw, ch) = (f.w, f.h, f.w.div_ceil(2), f.h.div_ceil(2));
    let (yp, up, vp) = (&f.planes[0], &f.planes[1], &f.planes[2]);
    for r in 0..y_h {
        let n = width.min(yp.stride).min(d.y_stride);
        if let Some(src) = yp.data.get(r * yp.stride..r * yp.stride + n) {
            copy(src, &mut d.y[r * d.y_stride..r * d.y_stride + n]);
        }
    }
    let pairs = cw.min(up.stride).min(vp.stride).min(d.uv_stride / 2);
    for r in 0..ch {
        if let (Some(u), Some(v)) = (
            up.data.get(r * up.stride..r * up.stride + pairs),
            vp.data.get(r * vp.stride..r * vp.stride + pairs),
        ) {
            interleave_u8(u, v, &mut d.uv[r * d.uv_stride..r * d.uv_stride + pairs * 2]);
        }
    }
}

/// Apple 10-bit (`x420`) branch, before.
fn apple_x420_before(f: &Frame, d: &mut BiDst, src_bits: u32) {
    let (width, y_h, cw, ch) = (f.w, f.h, f.w.div_ceil(2), f.h.div_ceil(2));
    let (yp, up, vp) = (&f.planes[0], &f.planes[1], &f.planes[2]);
    let (y_dst, y_stride, uv_dst, uv_stride) = (&mut d.y, d.y_stride, &mut d.uv, d.uv_stride);
    let map_u16 = |raw: u16, x: usize, r: usize| -> u16 {
        match src_bits {
            10 => raw << 6,
            12 => {
                let msb16 = raw << 4;
                let h = ((x as u32).wrapping_mul(0x9E37_79B9) ^ (r as u32).wrapping_mul(0x85EB_CA6B)).rotate_right(11);
                let tpdf = ((h & 0x1F) + ((h >> 8) & 0x1F)) as u16;
                msb16.saturating_add(tpdf) & 0xFFC0
            }
            _ => {
                let h = ((x as u32).wrapping_mul(0x9E37_79B9) ^ (r as u32).wrapping_mul(0x85EB_CA6B)).rotate_right(11);
                let tpdf = ((h & 0x1F) + ((h >> 8) & 0x1F)) as u16;
                raw.saturating_add(tpdf) & 0xFFC0
            }
        }
    };
    for r in 0..y_h {
        let s = r * yp.stride;
        let d = r * y_stride;
        let cols = width.min(yp.stride / 2).min(y_stride / 2);
        for x in 0..cols {
            let so = s + x * 2;
            if so + 2 <= yp.data.len() {
                let v = map_u16(u16::from_le_bytes([yp.data[so], yp.data[so + 1]]), x, r);
                y_dst[d + x * 2..d + x * 2 + 2].copy_from_slice(&v.to_le_bytes());
            }
        }
    }
    for r in 0..ch {
        let su = r * up.stride;
        let sv = r * vp.stride;
        let d = r * uv_stride;
        let cols = cw.min(up.stride / 2).min(vp.stride / 2).min(uv_stride / 4);
        for x in 0..cols {
            let uo = su + x * 2;
            let vo = sv + x * 2;
            if uo + 2 <= up.data.len() && vo + 2 <= vp.data.len() {
                let u = map_u16(u16::from_le_bytes([up.data[uo], up.data[uo + 1]]), x, r);
                let v = map_u16(u16::from_le_bytes([vp.data[vo], vp.data[vo + 1]]), x + 1, r);
                uv_dst[d + x * 4..d + x * 4 + 2].copy_from_slice(&u.to_le_bytes());
                uv_dst[d + x * 4 + 2..d + x * 4 + 4].copy_from_slice(&v.to_le_bytes());
            }
        }
    }
}

/// Apple 10-bit branch, after: the same bounds, one kernel call per row.
fn apple_x420_after(f: &Frame, d: &mut BiDst) {
    let (width, y_h, cw, ch) = (f.w, f.h, f.w.div_ceil(2), f.h.div_ceil(2));
    let (yp, up, vp) = (&f.planes[0], &f.planes[1], &f.planes[2]);
    let cols = width.min(yp.stride / 2).min(d.y_stride / 2);
    for r in 0..y_h {
        if let Some(src) = yp.data.get(r * yp.stride..r * yp.stride + cols * 2) {
            shift_u16(src, &mut d.y[r * d.y_stride..r * d.y_stride + cols * 2], 6, 0xFFFF);
        }
    }
    let cols = cw.min(up.stride / 2).min(vp.stride / 2).min(d.uv_stride / 4);
    for r in 0..ch {
        if let (Some(u), Some(v)) = (
            up.data.get(r * up.stride..r * up.stride + cols * 2),
            vp.data.get(r * vp.stride..r * vp.stride + cols * 2),
        ) {
            interleave_shift_u16(u, v, &mut d.uv[r * d.uv_stride..r * d.uv_stride + cols * 4], 6, 0xFFFF);
        }
    }
}

/// Android `write_p010_locked_guard` copy loops, before (into an uninitialised buffer).
fn android_p010_before(f: &Frame, dst: &mut [MaybeUninit<u8>], stride_px: usize, src_bits: u32) -> bool {
    let (buf_w, buf_h) = (f.w, f.h);
    let row_bytes = stride_px * 2;
    let y_bytes = row_bytes * buf_h;
    let shift = 16u32.saturating_sub(src_bits.clamp(10, 16));
    let map_u16 = |b0: u8, b1: u8| -> [u8; 2] { ((u16::from_le_bytes([b0, b1]) << shift) & 0xFFC0).to_le_bytes() };
    let (y_src, ys) = (&f.planes[0].data, f.planes[0].stride);
    for r in 0..buf_h {
        let s = r * ys;
        let d = r * row_bytes;
        if s + buf_w * 2 > y_src.len() {
            return false;
        }
        for x in 0..buf_w {
            let px = map_u16(y_src[s + x * 2], y_src[s + x * 2 + 1]);
            dst[d + x * 2].write(px[0]);
            dst[d + x * 2 + 1].write(px[1]);
        }
    }
    let (u_src, us) = (&f.planes[1].data, f.planes[1].stride);
    let (v_src, vs) = (&f.planes[2].data, f.planes[2].stride);
    let cw = buf_w / 2;
    let ch = buf_h / 2;
    for r in 0..ch {
        let su = r * us;
        let sv = r * vs;
        let d = y_bytes + r * row_bytes;
        if su + cw * 2 > u_src.len() || sv + cw * 2 > v_src.len() {
            return false;
        }
        for x in 0..cw {
            let cb = map_u16(u_src[su + x * 2], u_src[su + x * 2 + 1]);
            let cr = map_u16(v_src[sv + x * 2], v_src[sv + x * 2 + 1]);
            dst[d + x * 4].write(cb[0]);
            dst[d + x * 4 + 1].write(cb[1]);
            dst[d + x * 4 + 2].write(cr[0]);
            dst[d + x * 4 + 3].write(cr[1]);
        }
    }
    true
}

/// Android P010, after.
fn android_p010_after(f: &Frame, dst: &mut [MaybeUninit<u8>], stride_px: usize, src_bits: u32) -> bool {
    let (buf_w, buf_h) = (f.w, f.h);
    let row_bytes = stride_px * 2;
    let y_bytes = row_bytes * buf_h;
    let shift = 16u32.saturating_sub(src_bits.clamp(10, 16));
    let (y_src, ys) = (&f.planes[0].data, f.planes[0].stride);
    for r in 0..buf_h {
        let Some(src) = y_src.get(r * ys..r * ys + buf_w * 2) else { return false };
        shift_u16(src, &mut dst[r * row_bytes..r * row_bytes + buf_w * 2], shift, 0xFFC0);
    }
    let (u_src, us) = (&f.planes[1].data, f.planes[1].stride);
    let (v_src, vs) = (&f.planes[2].data, f.planes[2].stride);
    let cw = buf_w / 2;
    for r in 0..buf_h / 2 {
        let (Some(u), Some(v)) = (u_src.get(r * us..r * us + cw * 2), v_src.get(r * vs..r * vs + cw * 2)) else {
            return false;
        };
        let d = y_bytes + r * row_bytes;
        interleave_shift_u16(u, v, &mut dst[d..d + cw * 4], shift, 0xFFC0);
    }
    true
}

/// Android `write_yv12_locked_guard` copy loops, before.
fn android_yv12_before(f: &Frame, dst: &mut [MaybeUninit<u8>], y_stride: usize) {
    let (w_usz, h_usz) = (f.w, f.h);
    let (cw, ch) = (w_usz / 2, h_usz / 2);
    let c_stride = (y_stride / 2 + 15) & !15;
    let y_bytes = y_stride * h_usz;
    let c_bytes = c_stride * ch;
    let black_y = 16u8;
    let (y_src, y_src_stride) = (&f.planes[0].data, f.planes[0].stride);
    for row in 0..h_usz {
        let s = row * y_src_stride;
        let d = row * y_stride;
        for (out, &b) in dst[d..d + w_usz].iter_mut().zip(&y_src[s..s + w_usz]) {
            out.write(b);
        }
        for out in &mut dst[d + w_usz..d + y_stride] {
            out.write(black_y);
        }
    }
    let v_base = y_bytes;
    let u_base = y_bytes + c_bytes;
    for ((c_src, c_src_stride), base) in [
        ((&f.planes[2].data, f.planes[2].stride), v_base),
        ((&f.planes[1].data, f.planes[1].stride), u_base),
    ] {
        for row in 0..ch {
            let s = row * c_src_stride;
            let d = base + row * c_stride;
            for (out, &b) in dst[d..d + cw].iter_mut().zip(&c_src[s..s + cw]) {
                out.write(b);
            }
            for out in &mut dst[d + cw..d + c_stride] {
                out.write(128);
            }
        }
    }
}

/// Android YV12, after.
fn android_yv12_after(f: &Frame, dst: &mut [MaybeUninit<u8>], y_stride: usize) {
    let (w_usz, h_usz) = (f.w, f.h);
    let (cw, ch) = (w_usz / 2, h_usz / 2);
    let c_stride = (y_stride / 2 + 15) & !15;
    let y_bytes = y_stride * h_usz;
    let c_bytes = c_stride * ch;
    let (y_src, y_src_stride) = (&f.planes[0].data, f.planes[0].stride);
    for row in 0..h_usz {
        let d = row * y_stride;
        copy(&y_src[row * y_src_stride..row * y_src_stride + w_usz], &mut dst[d..d + w_usz]);
        fill(&mut dst[d + w_usz..d + y_stride], 16);
    }
    for ((c_src, c_src_stride), base) in [
        ((&f.planes[2].data, f.planes[2].stride), y_bytes),
        ((&f.planes[1].data, f.planes[1].stride), y_bytes + c_bytes),
    ] {
        for row in 0..ch {
            let d = base + row * c_stride;
            copy(&c_src[row * c_src_stride..row * c_src_stride + cw], &mut dst[d..d + cw]);
            fill(&mut dst[d + cw..d + c_stride], 128);
        }
    }
}

fn median(mut v: Vec<u128>) -> u128 {
    v.sort_unstable();
    v[v.len() / 2]
}

/// Times `before` and `after` alternately, then `after` back to back with warm caches (as
/// swscale reference loops run); returns the three median ns per frame.
fn race(iters: usize, mut before: impl FnMut(), mut after: impl FnMut()) -> (u128, u128, u128) {
    for _ in 0..3 {
        before();
        after();
    }
    let (mut b, mut a) = (Vec::new(), Vec::new());
    for _ in 0..iters {
        let t = Instant::now();
        before();
        b.push(t.elapsed().as_nanos());
        let t = Instant::now();
        after();
        a.push(t.elapsed().as_nanos());
    }
    let mut warm = Vec::new();
    for _ in 0..iters {
        let t = Instant::now();
        after();
        warm.push(t.elapsed().as_nanos());
    }
    (median(b), median(a), median(warm))
}

fn report(kernel: &str, w: usize, h: usize, iters: usize, (b, a, warm): (u128, u128, u128)) {
    println!(
        "{kernel:<28} {w}x{h}  before {b:>10} ns/frame  after {a:>9} ns/frame  {:>6.2}x  warm {warm:>9} ns/frame  (n={iters})",
        b as f64 / a as f64
    );
}

#[test]
#[ignore = "benchmark; run with --release --ignored --nocapture"]
fn bench() {
    #[cfg(target_arch = "aarch64")]
    let path = "neon";
    #[cfg(target_arch = "x86_64")]
    let path = if std::is_x86_feature_detected!("avx2") { "avx2" } else { "sse2" };
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    let path = "scalar";
    println!("pixpack bench, SIMD path: {path}");
    let iters = 31;
    let mut rng = Rng(42);
    for (w, h) in [(1920, 1080), (3840, 2160)] {
        let f8 = frame(&mut rng, w, h, 1);
        let f10 = frame(&mut rng, w, h, 2);

        let (mut d0, mut d1) = (bi_dst(w, h, 1), bi_dst(w, h, 1));
        let r = race(iters, || apple_nv12_before(black_box(&f8), &mut d0), || apple_nv12_after(black_box(&f8), &mut d1));
        assert_eq!(d0.y, d1.y);
        assert_eq!(d0.uv, d1.uv);
        report("apple yuv420p->nv12", w, h, iters, r);

        let (mut d0, mut d1) = (bi_dst(w, h, 2), bi_dst(w, h, 2));
        let r = race(
            iters,
            || apple_x420_before(black_box(&f10), &mut d0, black_box(10)),
            || apple_x420_after(black_box(&f10), &mut d1),
        );
        assert_eq!(d0.y, d1.y);
        assert_eq!(d0.uv, d1.uv);
        report("apple yuv420p10->x420", w, h, iters, r);

        let stride_px = w.next_multiple_of(64);
        let len = stride_px * 2 * (h + h / 2);
        let (mut b0, mut b1) = (vec![MaybeUninit::<u8>::new(0); len], vec![MaybeUninit::<u8>::new(0); len]);
        let r = race(
            iters,
            || assert!(android_p010_before(black_box(&f10), &mut b0, stride_px, black_box(10))),
            || assert!(android_p010_after(black_box(&f10), &mut b1, stride_px, black_box(10))),
        );
        let init = |b: &[MaybeUninit<u8>]| b.iter().map(|x| unsafe { x.assume_init() }).collect::<Vec<u8>>();
        assert!(init(&b0) == init(&b1));
        report("android yuv420p10->p010", w, h, iters, r);

        let y_stride = w.next_multiple_of(64);
        let len = y_stride * h + ((y_stride / 2 + 15) & !15) * h;
        let (mut b0, mut b1) = (vec![MaybeUninit::<u8>::new(0); len], vec![MaybeUninit::<u8>::new(0); len]);
        let r = race(
            iters,
            || android_yv12_before(black_box(&f8), &mut b0, y_stride),
            || android_yv12_after(black_box(&f8), &mut b1, y_stride),
        );
        assert!(init(&b0) == init(&b1));
        report("android yuv420p->yv12", w, h, iters, r);

        // The RGBA fallback both platforms take for shapes without a direct pack (reference only).
        for (fmt, f) in [(oxideav_core::PixelFormat::Yuv420P, &f8), (oxideav_core::PixelFormat::Yuv420P10Le, &f10)] {
            let vf = oxideav_core::VideoFrame {
                pts: None,
                planes: f
                    .planes
                    .iter()
                    .map(|p| oxideav_core::VideoPlane { stride: p.stride, data: p.data.clone() })
                    .collect(),
            };
            let info = oxideav_pixfmt::FrameInfo::new(fmt, w as u32, h as u32);
            let opts = oxideav_pixfmt::ConvertOptions::new();
            let mut t = Vec::new();
            for i in 0..iters + 3 {
                let s = Instant::now();
                black_box(oxideav_pixfmt::convert(black_box(&vf), info, oxideav_core::PixelFormat::Rgba, &opts).unwrap());
                if i >= 3 {
                    t.push(s.elapsed().as_nanos());
                }
            }
            println!("{:<28} {w}x{h}  oxideav-pixfmt {:>10} ns/frame (n={iters})", format!("{fmt:?}->rgba"), median(t));
        }
    }
}
