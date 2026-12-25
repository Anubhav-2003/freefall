//! Pixel kernels on the capture path: 32-bit BGRX in, no allocation inside
//! the loops. Each kernel has a scalar twin (`scalar`) that is the
//! definition; the AVX2 and NEON versions must match it bit for bit
//! (`tests/twins.rs`). AVX2 is detected at run time, so one x86-64 binary
//! runs on any CPU; NEON is part of every arm64 target.

pub mod scalar;

#[cfg(target_arch = "x86_64")]
mod avx2;
#[cfg(target_arch = "aarch64")]
mod neon;

/// A borrowed 32-bit image, rows `stride` bytes apart.
#[derive(Clone, Copy)]
pub struct Image<'a> {
    data: &'a [u8],
    pub width: usize,
    pub height: usize,
    pub stride: usize,
}

impl<'a> Image<'a> {
    /// None when the buffer is too short for the size, or a size overflows.
    pub fn new(data: &'a [u8], width: usize, height: usize, stride: usize) -> Option<Image<'a>> {
        let row = width.checked_mul(4)?;
        let need = match height {
            0 => 0,
            h => stride.checked_mul(h - 1)?.checked_add(row)?,
        };
        (stride >= row && data.len() >= need).then_some(Image {
            data,
            width,
            height,
            stride,
        })
    }
    #[inline]
    pub fn row(&self, y: usize) -> &'a [u8] {
        &self.data[y * self.stride..y * self.stride + self.width * 4]
    }
}

/// Which kernels this machine runs: `avx2`, `neon` or `scalar`.
pub fn backend() -> &'static str {
    #[cfg(target_arch = "x86_64")]
    if avx2::available() {
        return "avx2";
    }
    #[cfg(target_arch = "aarch64")]
    return "neon";
    #[allow(unreachable_code)]
    "scalar"
}

/// BGRX rows to packed RGB. `out` is resized to `width * height * 3`.
pub fn bgrx_to_rgb(src: Image, out: &mut Vec<u8>) {
    out.resize(src.width * src.height * 3, 0);
    if src.width == 0 {
        return;
    }
    for (y, dst) in out.chunks_exact_mut(src.width * 3).enumerate() {
        rgb_row(src.row(y), dst);
    }
}

#[inline]
fn rgb_row(src: &[u8], dst: &mut [u8]) {
    #[cfg(target_arch = "x86_64")]
    if avx2::available() {
        // SAFETY: AVX2 was detected; the kernel bounds itself by the slices.
        return unsafe { avx2::rgb_row(src, dst) };
    }
    #[cfg(target_arch = "aarch64")]
    // SAFETY: NEON is part of every arm64 target.
    return unsafe { neon::rgb_row(src, dst) };
    #[allow(unreachable_code)]
    scalar::rgb_row(src, dst)
}

/// Half size in both directions, each pixel the rounded mean of 2 x 2. An odd
/// last row or column is dropped. Returns the new width and height.
pub fn halve(src: Image, out: &mut Vec<u8>) -> (usize, usize) {
    let (w, h) = (src.width / 2, src.height / 2);
    out.resize(w * h * 4, 0);
    if w == 0 {
        return (w, h);
    }
    for (y, dst) in out.chunks_exact_mut(w * 4).enumerate() {
        let (a, b) = (&src.row(2 * y)[..w * 8], &src.row(2 * y + 1)[..w * 8]);
        halve_row(a, b, dst);
    }
    (w, h)
}

#[inline]
fn halve_row(a: &[u8], b: &[u8], dst: &mut [u8]) {
    #[cfg(target_arch = "x86_64")]
    if avx2::available() {
        // SAFETY: AVX2 was detected; the kernel bounds itself by the slices.
        return unsafe { avx2::halve_row(a, b, dst) };
    }
    #[cfg(target_arch = "aarch64")]
    // SAFETY: NEON is part of every arm64 target.
    return unsafe { neon::halve_row(a, b, dst) };
    #[allow(unreachable_code)]
    scalar::halve_row(a, b, dst)
}

/// `[x, y, w, h]` around the pixels where any colour channel differs by more
/// than `level`; None when none does, or the sizes differ. The fourth byte
/// (alpha or padding) is ignored.
pub fn changed_rect(a: Image, b: Image, level: u8) -> Option<[usize; 4]> {
    if (a.width, a.height) != (b.width, b.height) {
        return None;
    }
    let (mut x0, mut x1, mut y0, mut y1) = (usize::MAX, 0, usize::MAX, 0);
    for y in 0..a.height {
        let (ra, rb) = (a.row(y), b.row(y));
        // Most rows of a live screen are identical: memcmp is the fast exit.
        if ra == rb {
            continue;
        }
        if let Some((l, r)) = changed_span(ra, rb, level) {
            x0 = x0.min(l);
            x1 = x1.max(r);
            y0 = y0.min(y);
            y1 = y;
        }
    }
    (y0 != usize::MAX).then(|| [x0, y0, x1 - x0 + 1, y1 - y0 + 1])
}

#[inline]
fn changed_span(a: &[u8], b: &[u8], level: u8) -> Option<(usize, usize)> {
    #[cfg(target_arch = "x86_64")]
    if avx2::available() {
        // SAFETY: AVX2 was detected; the kernel bounds itself by the slices.
        return unsafe { avx2::changed_span(a, b, level) };
    }
    #[cfg(target_arch = "aarch64")]
    // SAFETY: NEON is part of every arm64 target.
    return unsafe { neon::changed_span(a, b, level) };
    #[allow(unreachable_code)]
    scalar::changed_span(a, b, level)
}
