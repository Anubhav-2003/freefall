//! What changed between two frames, and the smaller pictures sent for it.

use freefall_brain_api::Frame;
use jpeg_encoder::{ColorType, Encoder};
use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

/// The width frames are compared at.
const THUMB: usize = 160;
const THRESHOLD: u8 = 24;

fn decode(jpeg: &[u8], space: ColorSpace) -> Option<(Vec<u8>, usize, usize)> {
    let options = DecoderOptions::default().jpeg_set_out_colorspace(space);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(jpeg), options);
    let pixels = decoder.decode().ok()?;
    let (w, h) = decoder.dimensions()?;
    (w > 0 && h > 0).then_some((pixels, w, h))
}

/// Box average of `channels` interleaved bytes down to `tw` x `th`.
fn shrink(pixels: &[u8], w: usize, h: usize, channels: usize, tw: usize, th: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(tw * th * channels);
    for y in 0..th {
        let (y0, y1) = (y * h / th, ((y + 1) * h / th).max(y * h / th + 1).min(h));
        for x in 0..tw {
            let (x0, x1) = (x * w / tw, ((x + 1) * w / tw).max(x * w / tw + 1).min(w));
            for c in 0..channels {
                let mut sum = 0u64;
                for row in y0..y1 {
                    let line = &pixels[(row * w + x0) * channels..(row * w + x1) * channels];
                    sum += line
                        .iter()
                        .skip(c)
                        .step_by(channels)
                        .map(|&v| u64::from(v))
                        .sum::<u64>();
                }
                out.push((sum / ((x1 - x0) * (y1 - y0)) as u64) as u8);
            }
        }
    }
    out
}

/// A small grey picture of a frame: all that is kept of the last one sent.
pub(crate) struct Thumb {
    grey: Vec<u8>,
    height: usize,
    size: (usize, usize),
}

impl Thumb {
    pub fn of(jpeg: &[u8]) -> Option<Thumb> {
        let (pixels, w, h) = decode(jpeg, ColorSpace::Luma)?;
        let height = ((h * THUMB + w / 2) / w).max(1);
        Some(Thumb {
            grey: shrink(&pixels, w, h, 1, THUMB, height),
            height,
            size: (w, h),
        })
    }
}

/// (changed fraction, bounding box in `cur` pixels), or None for no change.
pub(crate) fn diff(prev: Option<&Thumb>, cur: &Thumb) -> Option<(f64, [usize; 4])> {
    let (w, h) = cur.size;
    let Some(prev) = prev.filter(|p| p.size == cur.size) else {
        return Some((1.0, [0, 0, w, h]));
    };
    let mut b = [usize::MAX, usize::MAX, 0, 0];
    for (i, (a, c)) in prev.grey.iter().zip(&cur.grey).enumerate() {
        if a.abs_diff(*c) > THRESHOLD {
            let (x, y) = (i % THUMB, i / THUMB);
            b = [b[0].min(x), b[1].min(y), b[2].max(x + 1), b[3].max(y + 1)];
        }
    }
    if b[0] == usize::MAX {
        return None;
    }
    let frac = ((b[2] - b[0]) * (b[3] - b[1])) as f64 / (THUMB * cur.height) as f64;
    let (sx, sy) = (w as f64 / THUMB as f64, h as f64 / cur.height as f64);
    let full = [
        (b[0] as f64 * sx) as usize,
        (b[1] as f64 * sy) as usize,
        ((b[2] as f64 * sx) as usize + 1).min(w),
        ((b[3] as f64 * sy) as usize + 1).min(h),
    ];
    Some((frac, full))
}

fn encode(rgb: &[u8], w: usize, h: usize, quality: u8) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    Encoder::new(&mut out, quality)
        .encode(rgb, u16::try_from(w).ok()?, u16::try_from(h).ok()?, ColorType::Rgb)
        .ok()?;
    Some(out)
}

/// The changed region as its own frame, with the note that says where it is.
pub(crate) fn crop(frame: &Frame, area: [usize; 4]) -> Option<(Frame, String)> {
    let (pixels, w, h) = decode(&frame.jpeg, ColorSpace::RGB)?;
    let pad = 24;
    let (x0, y0) = (area[0].saturating_sub(pad), area[1].saturating_sub(pad));
    let (x1, y1) = ((area[2] + pad).min(w), (area[3] + pad).min(h));
    let (cw, ch) = (x1.checked_sub(x0)?, y1.checked_sub(y0)?);
    let mut rgb = Vec::with_capacity(cw * ch * 3);
    for row in y0..y1 {
        rgb.extend_from_slice(&pixels[(row * w + x0) * 3..(row * w + x1) * 3]);
    }
    let mut meta = frame.meta.clone();
    meta.insert("crop".into(), vec![x0, y0, cw, ch].into());
    let note = format!(
        "Screen update: only the region x={x0} y={y0} w={cw} h={ch} of the {w}x{h} screen changed; this image is that region."
    );
    let region = Frame {
        jpeg: encode(&rgb, cw, ch, 75)?.into(),
        width: cw as u32,
        height: ch as u32,
        t: frame.t,
        seq: frame.seq,
        meta,
        ..Frame::default()
    };
    Some((region, note))
}

/// The frame's JPEG scaled down to `edge`, or None when it fits already.
pub(crate) fn fit(frame: &Frame, edge: u32) -> Option<Vec<u8>> {
    let longest = frame.width.max(frame.height);
    if longest <= edge {
        return None;
    }
    let (pixels, w, h) = decode(&frame.jpeg, ColorSpace::RGB)?;
    let scale = |n: usize| (n * edge as usize / longest as usize).max(1);
    let (tw, th) = (scale(w), scale(h));
    encode(&shrink(&pixels, w, h, 3, tw, th), tw, th, 80)
}
