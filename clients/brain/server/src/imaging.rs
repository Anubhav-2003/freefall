//! The only place a JPEG is decoded: `inspect` zooms and `copy` pictures.

use freefall_brain_api::Frame;
use freefall_engine::Imaging;
use jpeg_encoder::{ColorType, Encoder};
use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

/// The largest frame a client may send.
pub(crate) const MAX_PIXELS: u64 = 16_000_000;

fn decoder(jpeg: &[u8]) -> JpegDecoder<ZCursor<&[u8]>> {
    let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGB);
    JpegDecoder::new_with_options(ZCursor::new(jpeg), options)
}

/// Width and height from the headers; no pixel is decoded.
pub(crate) fn dimensions(jpeg: &[u8]) -> Result<(u32, u32), String> {
    if !jpeg.starts_with(&[0xff, 0xd8]) || !jpeg.ends_with(&[0xff, 0xd9]) {
        return Err("not a whole JPEG".into());
    }
    let mut d = decoder(jpeg);
    d.decode_headers().map_err(|e| e.to_string())?;
    let (w, h) = d.dimensions().ok_or("no JPEG dimensions")?;
    if w == 0 || h == 0 || w as u64 * h as u64 > MAX_PIXELS {
        return Err("frame too large".into());
    }
    Ok((w as u32, h as u32))
}

/// Packed RGB pixels.
pub(crate) struct Rgb {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<u8>,
}

impl Rgb {
    pub fn decode(jpeg: &[u8]) -> Result<Rgb, String> {
        dimensions(jpeg)?;
        let mut d = decoder(jpeg);
        let pixels = d.decode().map_err(|e| e.to_string())?;
        let (width, height) = d.dimensions().ok_or("no JPEG dimensions")?;
        if pixels.len() != width * height * 3 {
            return Err("unsupported JPEG".into());
        }
        Ok(Rgb { width, height, pixels })
    }

    /// `left..right` x `top..bottom`, clipped to the picture.
    pub fn crop(&self, [left, top, right, bottom]: [i64; 4]) -> Option<Rgb> {
        let x0 = left.clamp(0, self.width as i64) as usize;
        let y0 = top.clamp(0, self.height as i64) as usize;
        let x1 = right.clamp(0, self.width as i64) as usize;
        let y1 = bottom.clamp(0, self.height as i64) as usize;
        if x1 <= x0 || y1 <= y0 {
            return None;
        }
        let mut pixels = Vec::with_capacity((x1 - x0) * (y1 - y0) * 3);
        for y in y0..y1 {
            pixels.extend_from_slice(&self.pixels[(y * self.width + x0) * 3..(y * self.width + x1) * 3]);
        }
        Some(Rgb {
            width: x1 - x0,
            height: y1 - y0,
            pixels,
        })
    }

    /// Bilinear resize (only ever used to enlarge).
    fn resize(&self, width: usize, height: usize) -> Rgb {
        let mut pixels = Vec::with_capacity(width * height * 3);
        let at = |i: usize, n: usize, m: usize| {
            let p = ((i as f32 + 0.5) * m as f32 / n as f32 - 0.5).clamp(0.0, (m - 1) as f32);
            (p as usize, (p as usize + 1).min(m - 1), p.fract())
        };
        for y in 0..height {
            let (y0, y1, fy) = at(y, height, self.height);
            for x in 0..width {
                let (x0, x1, fx) = at(x, width, self.width);
                for c in 0..3 {
                    let p = |x: usize, y: usize| f32::from(self.pixels[(y * self.width + x) * 3 + c]);
                    let top = p(x0, y0) + (p(x1, y0) - p(x0, y0)) * fx;
                    let low = p(x0, y1) + (p(x1, y1) - p(x0, y1)) * fx;
                    pixels.push((top + (low - top) * fy).round() as u8);
                }
            }
        }
        Rgb { width, height, pixels }
    }

    fn jpeg(&self) -> Result<Vec<u8>, String> {
        let side = |v: usize| u16::try_from(v).map_err(|_| "crop too large".to_string());
        let mut out = Vec::new();
        Encoder::new(&mut out, 80)
            .encode(&self.pixels, side(self.width)?, side(self.height)?, ColorType::Rgb)
            .map_err(|e| e.to_string())?;
        Ok(out)
    }

    pub fn png(&self) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        let mut e = png::Encoder::new(&mut out, self.width as u32, self.height as u32);
        e.set_color(png::ColorType::Rgb);
        e.set_depth(png::BitDepth::Eight);
        e.write_header()
            .and_then(|mut w| w.write_image_data(&self.pixels))
            .map_err(|e| e.to_string())?;
        Ok(out)
    }
}

/// `copy X Y W H`: that region as a PNG with its size, or None when (almost)
/// nothing of it is inside.
pub(crate) fn crop_png(frame: &Frame, [x, y, w, h]: [i64; 4]) -> Option<(Vec<u8>, usize, usize)> {
    let crop = Rgb::decode(&frame.jpeg)
        .ok()?
        .crop([x, y, x.saturating_add(w), y.saturating_add(h)])?;
    if crop.width < 2 || crop.height < 2 {
        return None;
    }
    Some((crop.png().ok()?, crop.width, crop.height))
}

pub struct Jpeg;

impl Imaging for Jpeg {
    fn crop(&self, frame: &Frame, rect: [i64; 4]) -> Result<Frame, String> {
        let mut crop = Rgb::decode(&frame.jpeg)?
            .crop(rect)
            .ok_or("region outside the screenshot")?;
        let scale = (640.0 / crop.width.max(crop.height) as f64).min(4.0);
        if scale > 1.0 {
            crop = crop.resize(
                (crop.width as f64 * scale) as usize,
                (crop.height as f64 * scale) as usize,
            );
        }
        Ok(Frame {
            jpeg: crop.jpeg()?.into(),
            width: crop.width as u32,
            height: crop.height as u32,
            t: frame.t,
            ..Frame::default()
        })
    }
}
