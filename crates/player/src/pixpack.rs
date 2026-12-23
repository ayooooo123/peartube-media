//! Row kernels that pack a decoded planar YUV picture into the buffer layouts the
//! platform sinks take: biplanar 8-bit (`NV12`/`NV16`/`NV24` chroma), MSB-aligned
//! 16-bit (`P010`, CoreVideo `x420`/`x422`/`x444`/`ptv0`) and plain row copies (`YV12`).
//!
//! Each kernel has a scalar reference and a SIMD body: NEON on aarch64 and SSE2 on
//! x86_64 (both baseline, so always on), AVX2 on x86_64 behind runtime detection.
//! The SIMD bodies stop at the last whole vector and the scalar loop finishes the row,
//! and tests hold every path bit-exact to the scalar reference. The player is built at
//! `opt-level = "z"`, where LLVM does not vectorise loops, so the explicit SIMD is
//! what makes these kernels run at memory speed.

use std::mem::MaybeUninit;

/// A destination row: initialised bytes, or a locked native buffer that may be uninitialised.
/// Kernels only ever write initialised bytes into it.
///
/// # Safety
///
/// `raw` must return a pointer valid for reads and writes of the returned
/// length for the whole `&mut self` borrow, and must stay within the same
/// allocation on every call. Kernels write only inside that range.
pub(crate) unsafe trait Dst {
    fn raw(&mut self) -> (*mut u8, usize);
}

// SAFETY: `[u8]` returns its own valid, writable buffer for the borrow.
unsafe impl Dst for [u8] {
    fn raw(&mut self) -> (*mut u8, usize) {
        (self.as_mut_ptr(), self.len())
    }
}

// SAFETY: `[MaybeUninit<u8>]` has the same layout and returns its own valid,
// writable buffer for the borrow.
unsafe impl Dst for [MaybeUninit<u8>] {
    fn raw(&mut self) -> (*mut u8, usize) {
        (self.as_mut_ptr().cast(), self.len())
    }
}

/// Copies `src` into the start of `dst`.
#[cfg(any(test, target_os = "android"))]
#[inline]
pub(crate) fn copy<D: Dst + ?Sized>(src: &[u8], dst: &mut D) {
    let (d, len) = dst.raw();
    assert!(src.len() <= len);
    // SAFETY: the `Dst` contract makes `d` valid for `len >= src.len()` bytes
    // and it cannot overlap the shared `src`.
    unsafe { std::ptr::copy_nonoverlapping(src.as_ptr(), d, src.len()) }
}

/// Sets every byte of `dst` to `byte`.
#[cfg(any(test, target_os = "android"))]
#[inline]
pub(crate) fn fill<D: Dst + ?Sized>(dst: &mut D, byte: u8) {
    let (d, len) = dst.raw();
    // SAFETY: the `Dst` contract makes `d` valid for writes of `len` bytes.
    unsafe { std::ptr::write_bytes(d, byte, len) }
}

/// Interleaves `u` and `v` into `dst` as `u0 v0 u1 v1 …`, for `dst.len() / 2` pairs.
#[cfg(any(test, target_os = "macos", target_os = "ios"))]
pub(crate) fn interleave_u8<D: Dst + ?Sized>(u: &[u8], v: &[u8], dst: &mut D) {
    let (d, len) = dst.raw();
    let n = len / 2;
    assert!(u.len() >= n && v.len() >= n);
    // SAFETY: `u`/`v` hold `n` bytes each and `d` holds `2n`; the shared sources cannot alias `d`.
    unsafe {
        let done = simd::interleave_u8(u.as_ptr(), v.as_ptr(), d, n);
        scalar::interleave_u8(u.as_ptr(), v.as_ptr(), d, done, n);
    }
}

/// Writes `(sample << shift) & mask` for each little-endian `u16` sample of `src`, for
/// `dst.len() / 2` samples. `shift` must be below 16.
pub(crate) fn shift_u16<D: Dst + ?Sized>(src: &[u8], dst: &mut D, shift: u32, mask: u16) {
    assert!(shift < 16);
    let (d, len) = dst.raw();
    let n = len / 2;
    assert!(src.len() >= n * 2);
    // SAFETY: `src` holds `2n` bytes and `d` holds `2n`; the shared source cannot alias `d`.
    unsafe {
        let done = simd::shift_u16(src.as_ptr(), d, n, shift, mask);
        scalar::shift_u16(src.as_ptr(), d, done, n, shift, mask);
    }
}

/// Interleaves the little-endian `u16` samples of `u` and `v` into `dst` as
/// `u0 v0 u1 v1 …`, each as `(sample << shift) & mask`, for `dst.len() / 4` pairs.
/// `shift` must be below 16.
pub(crate) fn interleave_shift_u16<D: Dst + ?Sized>(
    u: &[u8],
    v: &[u8],
    dst: &mut D,
    shift: u32,
    mask: u16,
) {
    assert!(shift < 16);
    let (d, len) = dst.raw();
    let n = len / 4;
    assert!(u.len() >= n * 2 && v.len() >= n * 2);
    // SAFETY: `u`/`v` hold `2n` bytes each and `d` holds `4n`; the shared sources cannot alias `d`.
    unsafe {
        let done = simd::interleave_shift_u16(u.as_ptr(), v.as_ptr(), d, n, shift, mask);
        scalar::interleave_shift_u16(u.as_ptr(), v.as_ptr(), d, done, n, shift, mask);
    }
}

/// Scalar references. Each processes items `from..n`.
mod scalar {
    #[inline]
    unsafe fn sample(p: *const u8, i: usize) -> u16 {
        // SAFETY: callers keep `i` below the sample count `p` holds.
        unsafe { u16::from_le_bytes([*p.add(2 * i), *p.add(2 * i + 1)]) }
    }

    #[inline]
    unsafe fn put(d: *mut u8, i: usize, s: u16) {
        let b = s.to_le_bytes();
        // SAFETY: callers keep `i` below the sample count `d` holds.
        unsafe {
            *d.add(2 * i) = b[0];
            *d.add(2 * i + 1) = b[1];
        }
    }

    #[cfg(any(test, target_os = "macos", target_os = "ios"))]
    pub(super) unsafe fn interleave_u8(u: *const u8, v: *const u8, d: *mut u8, from: usize, n: usize) {
        for i in from..n {
            // SAFETY: `from..n` is within the caller-validated `n` items, so
            // `i` indexes one readable byte in `u` and `v` and one writable
            // output pair in `d`.
            unsafe {
                *d.add(2 * i) = *u.add(i);
                *d.add(2 * i + 1) = *v.add(i);
            }
        }
    }

    pub(super) unsafe fn shift_u16(s: *const u8, d: *mut u8, from: usize, n: usize, shift: u32, mask: u16) {
        for i in from..n {
            // SAFETY: `from..n` is within the caller-validated `n` samples, so
            // `sample` reads and `put` writes inside the source and destination.
            unsafe {
                put(d, i, (sample(s, i) << shift) & mask);
            }
        }
    }

    pub(super) unsafe fn interleave_shift_u16(
        u: *const u8,
        v: *const u8,
        d: *mut u8,
        from: usize,
        n: usize,
        shift: u32,
        mask: u16,
    ) {
        for i in from..n {
            // SAFETY: `from..n` is within the caller-validated `n` pairs, so
            // the two samples read from `u` and `v` and both output samples
            // written to `d` stay in bounds.
            unsafe {
                put(d, 2 * i, (sample(u, i) << shift) & mask);
                put(d, 2 * i + 1, (sample(v, i) << shift) & mask);
            }
        }
    }
}

/// The SIMD body for this target: each returns how many items it wrote, from 0.
#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
mod simd {
    pub(super) use super::neon::*;
}

#[cfg(target_arch = "x86_64")]
mod simd {
    use super::{avx2, sse2};

    #[inline]
    fn has_avx2() -> bool {
        std::is_x86_feature_detected!("avx2")
    }

    #[cfg(any(test, target_os = "macos", target_os = "ios"))]
    pub(super) unsafe fn interleave_u8(u: *const u8, v: *const u8, d: *mut u8, n: usize) -> usize {
        // SAFETY: the caller passes buffers valid for `n` items; SSE2 is
        // baseline on x86_64 and AVX2 is selected only when detected.
        unsafe {
            if has_avx2() {
                avx2::interleave_u8(u, v, d, n)
            } else {
                sse2::interleave_u8(u, v, d, n)
            }
        }
    }

    pub(super) unsafe fn shift_u16(s: *const u8, d: *mut u8, n: usize, shift: u32, mask: u16) -> usize {
        // SAFETY: the caller passes buffers valid for `n` samples; SSE2 is
        // baseline on x86_64 and AVX2 is selected only when detected.
        unsafe {
            if has_avx2() {
                avx2::shift_u16(s, d, n, shift, mask)
            } else {
                sse2::shift_u16(s, d, n, shift, mask)
            }
        }
    }

    pub(super) unsafe fn interleave_shift_u16(
        u: *const u8,
        v: *const u8,
        d: *mut u8,
        n: usize,
        shift: u32,
        mask: u16,
    ) -> usize {
        // SAFETY: the caller passes buffers valid for `n` pairs; SSE2 is
        // baseline on x86_64 and AVX2 is selected only when detected.
        unsafe {
            if has_avx2() {
                avx2::interleave_shift_u16(u, v, d, n, shift, mask)
            } else {
                sse2::interleave_shift_u16(u, v, d, n, shift, mask)
            }
        }
    }
}

#[cfg(not(any(all(target_arch = "aarch64", target_endian = "little"), target_arch = "x86_64")))]
mod simd {
    #[cfg(any(test, target_os = "macos", target_os = "ios"))]
    pub(super) unsafe fn interleave_u8(_: *const u8, _: *const u8, _: *mut u8, _: usize) -> usize {
        0
    }
    pub(super) unsafe fn shift_u16(_: *const u8, _: *mut u8, _: usize, _: u32, _: u16) -> usize {
        0
    }
    pub(super) unsafe fn interleave_shift_u16(
        _: *const u8,
        _: *const u8,
        _: *mut u8,
        _: usize,
        _: u32,
        _: u16,
    ) -> usize {
        0
    }
}

// Loads and stores go through byte vectors, so no pointer needs `u16` alignment.
#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
mod neon {
    use std::arch::aarch64::*;

    #[cfg(any(test, target_os = "macos", target_os = "ios"))]
    pub(crate) unsafe fn interleave_u8(u: *const u8, v: *const u8, d: *mut u8, n: usize) -> usize {
        let mut i = 0;
        // SAFETY: callers pass `n` readable bytes in `u` and `v` and `2n`
        // writable bytes in `d`; both loops stop at or below `n`.
        unsafe {
            while i + 32 <= n {
                let (a, b) = (vld1q_u8_x2(u.add(i)), vld1q_u8_x2(v.add(i)));
                vst2q_u8(d.add(2 * i), uint8x16x2_t(a.0, b.0));
                vst2q_u8(d.add(2 * i + 32), uint8x16x2_t(a.1, b.1));
                i += 32;
            }
            while i + 16 <= n {
                vst2q_u8(d.add(2 * i), uint8x16x2_t(vld1q_u8(u.add(i)), vld1q_u8(v.add(i))));
                i += 16;
            }
        }
        i
    }

    #[inline(always)]
    unsafe fn load(p: *const u8, i: usize, sh: int16x8_t, m: uint16x8_t) -> uint16x8_t {
        // SAFETY: `load` is called with `i + 8 <= n` and `p` has `2n` bytes,
        // so the 16 bytes read from `p + 2 * i` are in bounds.
        unsafe { vandq_u16(vshlq_u16(vreinterpretq_u16_u8(vld1q_u8(p.add(2 * i))), sh), m) }
    }

    pub(crate) unsafe fn shift_u16(s: *const u8, d: *mut u8, n: usize, shift: u32, mask: u16) -> usize {
        let mut i = 0;
        // SAFETY: callers pass `2n` readable bytes in `s` and `2n` writable
        // bytes in `d`; `load` reads 16 samples and the stores write 32 bytes
        // only while `i + 16 <= n`.
        unsafe {
            let sh = vdupq_n_s16(shift as i16);
            let m = vdupq_n_u16(mask);
            while i + 16 <= n {
                let a = load(s, i, sh, m);
                let b = load(s, i + 8, sh, m);
                vst1q_u8(d.add(2 * i), vreinterpretq_u8_u16(a));
                vst1q_u8(d.add(2 * i + 16), vreinterpretq_u8_u16(b));
                i += 16;
            }
        }
        i
    }

    pub(crate) unsafe fn interleave_shift_u16(
        u: *const u8,
        v: *const u8,
        d: *mut u8,
        n: usize,
        shift: u32,
        mask: u16,
    ) -> usize {
        let mut i = 0;
        // SAFETY: callers pass `2n` readable bytes in `u` and `v` and `4n`
        // writable bytes in `d`; the loop reads 8 pairs and writes 32 bytes
        // only while `i + 8 <= n`.
        unsafe {
            let sh = vdupq_n_s16(shift as i16);
            let m = vdupq_n_u16(mask);
            while i + 8 <= n {
                let a = load(u, i, sh, m);
                let b = load(v, i, sh, m);
                vst1q_u8(d.add(4 * i), vreinterpretq_u8_u16(vzip1q_u16(a, b)));
                vst1q_u8(d.add(4 * i + 16), vreinterpretq_u8_u16(vzip2q_u16(a, b)));
                i += 8;
            }
        }
        i
    }
}

#[cfg(target_arch = "x86_64")]
mod sse2 {
    use std::arch::x86_64::*;

    #[cfg(any(test, target_os = "macos", target_os = "ios"))]
    pub(crate) unsafe fn interleave_u8(u: *const u8, v: *const u8, d: *mut u8, n: usize) -> usize {
        let mut i = 0;
        // SAFETY: callers pass `n` readable bytes in `u` and `v` and `2n`
        // writable bytes in `d`; the loop stops at or below `n`.
        unsafe {
            while i + 16 <= n {
                let a = _mm_loadu_si128(u.add(i).cast());
                let b = _mm_loadu_si128(v.add(i).cast());
                _mm_storeu_si128(d.add(2 * i).cast(), _mm_unpacklo_epi8(a, b));
                _mm_storeu_si128(d.add(2 * i + 16).cast(), _mm_unpackhi_epi8(a, b));
                i += 16;
            }
        }
        i
    }

    #[inline(always)]
    unsafe fn load(p: *const u8, i: usize, sh: __m128i, m: __m128i) -> __m128i {
        // SAFETY: `load` is called with `i + 8 <= n` and `p` has `2n` bytes,
        // so the 16 bytes read from `p + 2 * i` are in bounds.
        unsafe { _mm_and_si128(_mm_sll_epi16(_mm_loadu_si128(p.add(2 * i).cast()), sh), m) }
    }

    pub(crate) unsafe fn shift_u16(s: *const u8, d: *mut u8, n: usize, shift: u32, mask: u16) -> usize {
        let mut i = 0;
        // SAFETY: callers pass `2n` readable bytes in `s` and `2n` writable
        // bytes in `d`; `load` reads 8 samples and the two stores write 16
        // bytes each (32 total) only while `i + 16 <= n`.
        unsafe {
            let sh = _mm_cvtsi32_si128(shift as i32);
            let m = _mm_set1_epi16(mask as i16);
            while i + 16 <= n {
                _mm_storeu_si128(d.add(2 * i).cast(), load(s, i, sh, m));
                _mm_storeu_si128(d.add(2 * i + 16).cast(), load(s, i + 8, sh, m));
                i += 16;
            }
        }
        i
    }

    pub(crate) unsafe fn interleave_shift_u16(
        u: *const u8,
        v: *const u8,
        d: *mut u8,
        n: usize,
        shift: u32,
        mask: u16,
    ) -> usize {
        let mut i = 0;
        // SAFETY: callers pass `2n` readable bytes in `u` and `v` and `4n`
        // writable bytes in `d`; the loop reads 8 pairs and writes 32 bytes
        // only while `i + 8 <= n`.
        unsafe {
            let sh = _mm_cvtsi32_si128(shift as i32);
            let m = _mm_set1_epi16(mask as i16);
            while i + 8 <= n {
                let a = load(u, i, sh, m);
                let b = load(v, i, sh, m);
                _mm_storeu_si128(d.add(4 * i).cast(), _mm_unpacklo_epi16(a, b));
                _mm_storeu_si128(d.add(4 * i + 16).cast(), _mm_unpackhi_epi16(a, b));
                i += 8;
            }
        }
        i
    }
}

/// Callers must have checked `is_x86_feature_detected!("avx2")`.
#[cfg(target_arch = "x86_64")]
mod avx2 {
    use std::arch::x86_64::*;

    #[target_feature(enable = "avx2")]
    #[cfg(any(test, target_os = "macos", target_os = "ios"))]
    pub(crate) unsafe fn interleave_u8(u: *const u8, v: *const u8, d: *mut u8, n: usize) -> usize {
        let mut i = 0;
        // SAFETY: callers pass `n` readable bytes in `u` and `v` and `2n`
        // writable bytes in `d`; the loop stops at or below `n`.
        unsafe {
            while i + 32 <= n {
                let a = _mm256_loadu_si256(u.add(i).cast());
                let b = _mm256_loadu_si256(v.add(i).cast());
                // Unpacks work per 128-bit lane; the permutes put the halves back in order.
                let lo = _mm256_unpacklo_epi8(a, b);
                let hi = _mm256_unpackhi_epi8(a, b);
                _mm256_storeu_si256(d.add(2 * i).cast(), _mm256_permute2x128_si256::<0x20>(lo, hi));
                _mm256_storeu_si256(d.add(2 * i + 32).cast(), _mm256_permute2x128_si256::<0x31>(lo, hi));
                i += 32;
            }
        }
        i
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn load(p: *const u8, i: usize, sh: __m128i, m: __m256i) -> __m256i {
        // SAFETY: `load` is called with `i + 16 <= n` and `p` has `2n` bytes,
        // so the 32 bytes read from `p + 2 * i` are in bounds.
        unsafe { _mm256_and_si256(_mm256_sll_epi16(_mm256_loadu_si256(p.add(2 * i).cast()), sh), m) }
    }

    #[target_feature(enable = "avx2")]
    pub(crate) unsafe fn shift_u16(s: *const u8, d: *mut u8, n: usize, shift: u32, mask: u16) -> usize {
        let mut i = 0;
        // SAFETY: callers pass `2n` readable bytes in `s` and `2n` writable
        // bytes in `d`; `load` reads 16 samples and the two stores write 32
        // bytes each (64 total) only while `i + 32 <= n`.
        unsafe {
            let sh = _mm_cvtsi32_si128(shift as i32);
            let m = _mm256_set1_epi16(mask as i16);
            while i + 32 <= n {
                _mm256_storeu_si256(d.add(2 * i).cast(), load(s, i, sh, m));
                _mm256_storeu_si256(d.add(2 * i + 32).cast(), load(s, i + 16, sh, m));
                i += 32;
            }
        }
        i
    }

    #[target_feature(enable = "avx2")]
    pub(crate) unsafe fn interleave_shift_u16(
        u: *const u8,
        v: *const u8,
        d: *mut u8,
        n: usize,
        shift: u32,
        mask: u16,
    ) -> usize {
        let mut i = 0;
        // SAFETY: callers pass `2n` readable bytes in `u` and `v` and `4n`
        // writable bytes in `d`; the loop reads 16 pairs and writes 64 bytes
        // only while `i + 16 <= n`.
        unsafe {
            let sh = _mm_cvtsi32_si128(shift as i32);
            let m = _mm256_set1_epi16(mask as i16);
            while i + 16 <= n {
                let a = load(u, i, sh, m);
                let b = load(v, i, sh, m);
                let lo = _mm256_unpacklo_epi16(a, b);
                let hi = _mm256_unpackhi_epi16(a, b);
                _mm256_storeu_si256(d.add(4 * i).cast(), _mm256_permute2x128_si256::<0x20>(lo, hi));
                _mm256_storeu_si256(d.add(4 * i + 32).cast(), _mm256_permute2x128_si256::<0x31>(lo, hi));
                i += 16;
            }
        }
        i
    }
}

#[cfg(test)]
mod tests;
