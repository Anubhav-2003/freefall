//! NEON kernels (every arm64 target).

use std::arch::aarch64::*;

use crate::scalar;

#[target_feature(enable = "neon")]
pub unsafe fn rgb_row(src: &[u8], dst: &mut [u8]) {
    let n = (src.len() / 4).min(dst.len() / 3);
    let mut i = 0;
    while i + 16 <= n {
        // SAFETY: i + 16 <= n, so 64 bytes are readable at 4i, 48 writable at 3i.
        unsafe {
            let v = vld4q_u8(src.as_ptr().add(i * 4));
            vst3q_u8(dst.as_mut_ptr().add(i * 3), uint8x16x3_t(v.2, v.1, v.0));
        }
        i += 16;
    }
    scalar::rgb_row(&src[i * 4..n * 4], &mut dst[i * 3..n * 3]);
}

#[target_feature(enable = "neon")]
pub unsafe fn halve_row(a: &[u8], b: &[u8], dst: &mut [u8]) {
    let n = (a.len() / 8).min(b.len() / 8).min(dst.len() / 4);
    let mut i = 0;
    while i + 8 <= n {
        // SAFETY: i + 8 <= n, so 64 bytes are readable at 8i, 32 writable at 4i.
        unsafe {
            let (p, q) = (vld4q_u8(a.as_ptr().add(i * 8)), vld4q_u8(b.as_ptr().add(i * 8)));
            let mean = |x: uint8x16_t, y: uint8x16_t| vrshrn_n_u16::<2>(vpadalq_u8(vpaddlq_u8(x), y));
            let out = uint8x8x4_t(mean(p.0, q.0), mean(p.1, q.1), mean(p.2, q.2), mean(p.3, q.3));
            vst4_u8(dst.as_mut_ptr().add(i * 4), out);
        }
        i += 8;
    }
    scalar::halve_row(&a[i * 8..n * 8], &b[i * 8..n * 8], &mut dst[i * 4..n * 4]);
}

#[target_feature(enable = "neon")]
pub unsafe fn changed_span(a: &[u8], b: &[u8], level: u8) -> Option<(usize, usize)> {
    let n = a.len().min(b.len()) / 4;
    let whole = n / 4 * 4;
    let (lv, colour) = (vdupq_n_u8(level), vdupq_n_u32(0x00ff_ffff));
    let hit = |i: usize| {
        // SAFETY: i + 4 <= whole <= n for every block below.
        let (x, y) = unsafe { (vld1q_u8(a.as_ptr().add(i * 4)), vld1q_u8(b.as_ptr().add(i * 4))) };
        let over = vreinterpretq_u32_u8(vcgtq_u8(vabdq_u8(x, y), lv));
        vmaxvq_u32(vandq_u32(over, colour)) != 0
    };
    let first = (0..whole).step_by(4).find(|i| hit(*i)).unwrap_or(whole);
    let last = (first..whole).step_by(4).rev().find(|i| hit(*i));
    // The block is known; the scalar twin finds the pixel in it.
    let end = last.map_or(whole, |l| l + 4);
    let head = scalar::changed_span(&a[first * 4..end * 4], &b[first * 4..end * 4], level);
    let tail = scalar::changed_span(&a[whole * 4..n * 4], &b[whole * 4..n * 4], level);
    match (head, tail) {
        (Some((l, r)), None) => Some((first + l, first + r)),
        (Some((l, _)), Some((_, r))) => Some((first + l, whole + r)),
        (None, Some((l, r))) => Some((whole + l, whole + r)),
        (None, None) => None,
    }
}
