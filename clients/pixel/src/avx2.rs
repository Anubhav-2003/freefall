//! AVX2 kernels. Every function needs AVX2; callers check [`available`].

use std::arch::x86_64::*;

use crate::scalar;

#[inline]
pub fn available() -> bool {
    // std caches the CPUID result in an atomic.
    std::arch::is_x86_feature_detected!("avx2")
}

/// 8 pixels a step: shuffle each lane to 12 packed bytes, then close the gap.
#[target_feature(enable = "avx2")]
pub unsafe fn rgb_row(src: &[u8], dst: &mut [u8]) {
    let n = (src.len() / 4).min(dst.len() / 3);
    let mut i = 0;
    let shuffle = _mm256_setr_epi8(
        2, 1, 0, 6, 5, 4, 10, 9, 8, 14, 13, 12, -1, -1, -1, -1, 2, 1, 0, 6, 5, 4, 10, 9, 8, 14, 13, 12, -1, -1, -1, -1,
    );
    let pack = _mm256_setr_epi32(0, 1, 2, 4, 5, 6, 3, 7);
    // Each step writes 32 bytes and advances 24, so it needs 11 pixels of room.
    while i + 11 <= n {
        // SAFETY: i + 11 <= n, so 32 bytes are readable at 4i and writable at 3i.
        unsafe {
            let v = _mm256_loadu_si256(src.as_ptr().add(i * 4).cast());
            let v = _mm256_permutevar8x32_epi32(_mm256_shuffle_epi8(v, shuffle), pack);
            _mm256_storeu_si256(dst.as_mut_ptr().add(i * 3).cast(), v);
        }
        i += 8;
    }
    scalar::rgb_row(&src[i * 4..n * 4], &mut dst[i * 3..n * 3]);
}

/// 16 source pixels of two rows to 8 pixels a step, exact rounding: channels
/// are paired across neighbours, then summed as 16-bit words.
#[target_feature(enable = "avx2")]
pub unsafe fn halve_row(a: &[u8], b: &[u8], dst: &mut [u8]) {
    let n = (a.len() / 8).min(b.len() / 8).min(dst.len() / 4);
    let mut i = 0;
    let ones = _mm256_set1_epi8(1);
    let two = _mm256_set1_epi16(2);
    // b0 b1 g0 g1 r0 r1 x0 x1 for each pixel pair.
    let pair = _mm256_setr_epi8(
        0, 4, 1, 5, 2, 6, 3, 7, 8, 12, 9, 13, 10, 14, 11, 15, 0, 4, 1, 5, 2, 6, 3, 7, 8, 12, 9, 13, 10, 14, 11, 15,
    );
    while i + 8 <= n {
        // SAFETY: i + 8 <= n, so 64 bytes are readable at 8i in both rows and
        // 32 bytes writable at 4i.
        unsafe {
            let sum = |off: usize| {
                let ra = _mm256_loadu_si256(a.as_ptr().add(i * 8 + off).cast());
                let rb = _mm256_loadu_si256(b.as_ptr().add(i * 8 + off).cast());
                let ra = _mm256_maddubs_epi16(_mm256_shuffle_epi8(ra, pair), ones);
                let rb = _mm256_maddubs_epi16(_mm256_shuffle_epi8(rb, pair), ones);
                _mm256_srli_epi16::<2>(_mm256_add_epi16(_mm256_add_epi16(ra, rb), two))
            };
            let packed = _mm256_packus_epi16(sum(0), sum(32));
            let ordered = _mm256_permute4x64_epi64::<0b11_01_10_00>(packed);
            _mm256_storeu_si256(dst.as_mut_ptr().add(i * 4).cast(), ordered);
        }
        i += 8;
    }
    scalar::halve_row(&a[i * 8..n * 8], &b[i * 8..n * 8], &mut dst[i * 4..n * 4]);
}

/// One bit per pixel of 8 where a colour channel moved more than the level.
#[inline]
#[target_feature(enable = "avx2")]
unsafe fn mask8(a: *const u8, b: *const u8, level: __m256i, colour: __m256i) -> u32 {
    // SAFETY: the caller checked that 32 bytes are readable at both.
    let (a, b) = unsafe { (_mm256_loadu_si256(a.cast()), _mm256_loadu_si256(b.cast())) };
    let diff = _mm256_or_si256(_mm256_subs_epu8(a, b), _mm256_subs_epu8(b, a));
    let over = _mm256_and_si256(_mm256_subs_epu8(diff, level), colour);
    let same = _mm256_cmpeq_epi32(over, _mm256_setzero_si256());
    !(_mm256_movemask_ps(_mm256_castsi256_ps(same)) as u32) & 0xff
}

#[target_feature(enable = "avx2")]
pub unsafe fn changed_span(a: &[u8], b: &[u8], level: u8) -> Option<(usize, usize)> {
    let n = a.len().min(b.len()) / 4;
    let (lv, colour) = (_mm256_set1_epi8(level as i8), _mm256_set1_epi32(0x00ff_ffff));
    let whole = n / 8 * 8;
    // SAFETY: i + 8 <= whole <= n for every block below.
    let block = |i: usize| unsafe { mask8(a.as_ptr().add(i * 4), b.as_ptr().add(i * 4), lv, colour) };
    let tail =
        scalar::changed_span(&a[whole * 4..n * 4], &b[whole * 4..n * 4], level).map(|(l, r)| (whole + l, whole + r));
    let mut first = None;
    let mut i = 0;
    while i < whole {
        let m = block(i);
        if m != 0 {
            first = Some(i + m.trailing_zeros() as usize);
            break;
        }
        i += 8;
    }
    let Some(first) = first else { return tail };
    if let Some((_, last)) = tail {
        return Some((first, last));
    }
    let mut j = whole;
    loop {
        j -= 8;
        let m = block(j);
        if m != 0 {
            return Some((first, j + 31 - m.leading_zeros() as usize));
        }
    }
}
