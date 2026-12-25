//! BGRA pixels to a JPEG. All per-pixel work is in this file, so SIMD kernels
//! can be swapped in here.

use freefall_client_core::privacy::black_out;
use jpeg_encoder::{ColorType, Encoder};

/// The Swift client's JPEG quality (0.7).
pub const JPEG_QUALITY: u8 = 70;

/// Copy BGRA rows with `stride` bytes each into a tightly packed buffer.
/// `out` is reused between frames.
pub fn pack_bgra(src: &[u8], stride: usize, width: u32, height: u32, out: &mut Vec<u8>) -> Result<(), String> {
    let (w, h) = (width as usize, height as usize);
    let row = w * 4;
    if w == 0 || h == 0 || stride < row || src.len() < stride * (h - 1) + row {
        return Err("capture: the frame buffer is smaller than its size".into());
    }
    out.clear();
    out.reserve(row * h);
    for line in src.chunks(stride).take(h) {
        out.extend_from_slice(&line[..row]);
    }
    Ok(())
}

/// Black out everything outside `keep` (global points; None keeps all), then
/// `hide`, in a packed BGRA frame that shows `region`.
pub fn mask(
    bgra: &mut Vec<u8>,
    width: u32,
    height: u32,
    region: [f64; 4],
    keep: Option<&[[f64; 4]]>,
    hide: &[[f64; 4]],
) {
    if let Some(keep) = keep {
        let mut out = vec![0u8; bgra.len()];
        let (w, h) = (width as usize, height as usize);
        let (sx, sy) = (f64::from(width) / region[2], f64::from(height) / region[3]);
        for r in keep {
            // Whole pixels the window touches, as the Swift mask keeps.
            let x0 = (((r[0] - region[0]) * sx).floor().max(0.0) as usize).min(w);
            let y0 = (((r[1] - region[1]) * sy).floor().max(0.0) as usize).min(h);
            let x1 = (((r[0] + r[2] - region[0]) * sx).ceil().max(0.0) as usize).min(w);
            let y1 = (((r[1] + r[3] - region[1]) * sy).ceil().max(0.0) as usize).min(h);
            if x0 >= x1 {
                continue;
            }
            for y in y0..y1 {
                let span = (y * w + x0) * 4..(y * w + x1) * 4;
                out[span.clone()].copy_from_slice(&bgra[span]);
            }
        }
        *bgra = out;
    }
    black_out(bgra, width, height, 4, region, hide);
}

/// Encode a packed BGRA frame as JPEG.
pub fn encode_bgra_jpeg(bgra: &[u8], width: u32, height: u32) -> Result<Vec<u8>, String> {
    let (w, h) = (
        u16::try_from(width).map_err(|_| "capture: frame too wide")?,
        u16::try_from(height).map_err(|_| "capture: frame too tall")?,
    );
    let mut out = Vec::with_capacity(bgra.len() / 16);
    Encoder::new(&mut out, JPEG_QUALITY)
        .encode(bgra, w, h, ColorType::Bgra)
        .map_err(|e| format!("capture: JPEG encoding failed: {e}"))?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stride_padding_is_dropped_and_short_buffers_refused() {
        // 2x2 with 4 bytes of padding per row; the last row may be unpadded.
        let src: Vec<u8> = (0..20).collect();
        let mut out = Vec::new();
        pack_bgra(&src, 12, 2, 2, &mut out).unwrap();
        assert_eq!(out, [&src[0..8], &src[12..20]].concat());
        assert!(pack_bgra(&src[..19], 12, 2, 2, &mut out).is_err());
        assert!(pack_bgra(&src, 4, 2, 2, &mut out).is_err());
    }

    #[test]
    fn keep_and_hide_black_out() {
        let region = [10.0, 0.0, 4.0, 1.0];
        let mut px = vec![9u8; 16];
        mask(
            &mut px,
            4,
            1,
            region,
            Some(&[[11.0, 0.0, 2.0, 1.0]]),
            &[[12.0, 0.0, 1.0, 1.0]],
        );
        assert_eq!(px, [0, 0, 0, 0, 9, 9, 9, 9, 0, 0, 0, 0, 0, 0, 0, 0]);
        let mut px = vec![9u8; 16];
        mask(&mut px, 4, 1, region, Some(&[]), &[]);
        assert!(px.iter().all(|&b| b == 0), "no window keeps nothing");
    }

    #[test]
    fn encodes_a_jpeg_of_that_size() {
        let jpeg = encode_bgra_jpeg(&vec![128u8; 64 * 32 * 4], 64, 32).unwrap();
        assert_eq!(&jpeg[..2], &[0xff, 0xd8]);
        assert!(encode_bgra_jpeg(&[0; 4], 70_000, 1).is_err());
    }
}
