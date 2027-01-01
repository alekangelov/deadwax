//! Covers. Each one is boiled down once to three small JPEGs, so browsing never touches the originals.
use image::{DynamicImage, GenericImageView, ImageReader, RgbImage, codecs::jpeg::JpegEncoder, imageops::FilterType};
use slint::{Rgba8Pixel, SharedPixelBuffer};
use std::{io::Cursor, path::Path};

/// Spine picture: a tenth of the cover's width, full height.
const STRIP: (u32, u32) = (80, 800);
const BIG: u32 = 1000;
const THUMB: u32 = 88;
pub const PLAIN: u32 = 0xffd6d8de;

pub struct Look {
    /// Where across the cover the spine is cut from, 0..1.
    pub cut: f32,
    pub accent: u32,
}

/// Writes `<key>.b.jpg` (big), `.s.jpg` (spine) and `.t.jpg` (thumbnail) into `dir`.
pub fn boil(bytes: &[u8], dir: &Path, key: &str) -> Option<Look> {
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format().ok()?;
    let mut lim = image::Limits::default();
    lim.max_alloc = Some(400 << 20);
    reader.limits(lim);
    let img = reader.decode().ok()?;
    let (w, h) = img.dimensions();
    let s = w.min(h);
    let square = img.crop_imm((w - s) / 2, (h - s) / 2, s, s);
    drop(img);
    let side = s.min(BIG);
    let big = if s > BIG { square.resize_exact(BIG, BIG, FilterType::CatmullRom) } else { square };
    let big = DynamicImage::ImageRgb8(big.to_rgb8());
    let small = big.thumbnail_exact(64, 64).to_rgb8();
    let cut = best_column(&small);
    let sw = (side / 10).max(1);
    let x = ((cut * side as f32) as i64 - sw as i64 / 2).clamp(0, (side - sw) as i64) as u32;
    let strip = big.crop_imm(x, 0, sw, side).resize_exact(STRIP.0, STRIP.1, FilterType::CatmullRom);
    let thumb = big.resize_exact(THUMB, THUMB, FilterType::CatmullRom);
    for (i, ext) in [(&big, "b"), (&strip, "s"), (&thumb, "t")] {
        let mut out = Vec::new();
        JpegEncoder::new_with_quality(&mut out, 90).encode_image(i).ok()?;
        std::fs::write(dir.join(format!("{key}.{ext}.jpg")), out).ok()?;
    }
    Some(Look { cut: (x as f32 + sw as f32 / 2.0) / side as f32, accent: accent(&small) })
}

pub fn load(path: &Path) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    let img = ImageReader::open(path).ok()?.decode().ok()?.into_rgba8();
    Some(SharedPixelBuffer::clone_from_slice(img.as_raw(), img.width(), img.height()))
}

/// The middle of a picture as a small square.
pub fn square(bytes: &[u8]) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    let img = image::load_from_memory(bytes).ok()?.resize_to_fill(84, 84, FilterType::CatmullRom).into_rgba8();
    Some(SharedPixelBuffer::clone_from_slice(img.as_raw(), img.width(), img.height()))
}

/// A picture all of it, no wider than `side`.
pub fn whole(bytes: &[u8], side: u32) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    let img = image::load_from_memory(bytes).ok()?;
    let img = if img.width().max(img.height()) > side { img.resize(side, side, FilterType::CatmullRom) } else { img }.into_rgba8();
    Some(SharedPixelBuffer::clone_from_slice(img.as_raw(), img.width(), img.height()))
}

/// A cover at the size a page needs.
pub fn card(path: &Path, side: u32) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    let img = ImageReader::open(path).ok()?.decode().ok()?;
    let img = if img.width() > side { img.resize_exact(side, side, FilterType::Triangle) } else { img }.into_rgba8();
    Some(SharedPixelBuffer::clone_from_slice(img.as_raw(), img.width(), img.height()))
}

/// Slices of several covers side by side, with a gap between: a playlist's picture.
pub fn reel(parts: &[(std::path::PathBuf, f32)], size: (u32, u32)) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    let (w, h) = size;
    let gap = if parts.len() > 3 { 8 } else { 4 };
    let n = parts.len() as u32;
    let mut out = image::RgbaImage::from_pixel(w, h, image::Rgba([0, 0, 0, 255]));
    let each = (w - gap * (n - 1)) / n;
    for (i, (path, cut)) in parts.iter().enumerate() {
        let Some(img) = ImageReader::open(path).ok().and_then(|r| r.decode().ok()) else { continue };
        let side = img.width().min(img.height());
        // As much of the cover as fits the slice's shape, around its best column.
        let (cw, ch) = if each >= h { (side, side * h / each) } else { (side * each / h, side) };
        let x = ((cut * side as f32) as i64 - cw as i64 / 2).clamp(0, (side - cw) as i64) as u32;
        let part = img.crop_imm(x, (side - ch) / 2, cw.max(1), ch.max(1)).resize_exact(each, h, FilterType::Triangle).into_rgba8();
        image::imageops::replace(&mut out, &part, (i as u32 * (each + gap)) as i64, 0);
    }
    Some(SharedPixelBuffer::clone_from_slice(out.as_raw(), w, h))
}

/// A closed spine exactly as it appears on screen: cut to size, dimmed, and shaded where the
/// title goes. Painting it once here is what lets the shelf move smoothly without a graphics card.
pub fn spine(path: Option<&Path>, plain: [u8; 3], size: (u32, u32), scale: f32, title: f32) -> SharedPixelBuffer<Rgba8Pixel> {
    let (w, h) = (size.0.max(1), size.1.max(1));
    let src = path.and_then(|p| ImageReader::open(p).ok()?.decode().ok()).map(|i| i.into_rgb8());
    let mut out = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
    let shade = |from_bottom: f32| {
        let d = from_bottom / scale;
        let dark = if d < 40.0 {
            0.84
        } else if d < title {
            0.84 - 0.18 * (d - 40.0) / (title - 40.0)
        } else {
            0.66 * (1.0 - (d - title) / 130.0).max(0.0)
        };
        0.8 * (1.0 - dark)
    };
    let px = out.make_mut_bytes();
    let row = w as usize * 4;
    // The cover is as tall as the spine, but never narrower than ten spines.
    let step = src.as_ref().map_or(1.0, |s| s.height() as f32 / (h as f32).max(600.0 * scale));
    for y in 0..h {
        let m = shade((h - y) as f32 - 0.5);
        let line = &mut px[y as usize * row..][..row];
        let Some(s) = &src else {
            let c = plain.map(|v| (v as f32 * m) as u8);
            line.chunks_exact_mut(4).for_each(|p| p.copy_from_slice(&[c[0], c[1], c[2], 255]));
            continue;
        };
        let sy = ((y as f32 + 0.5) * step - 0.5).clamp(0.0, s.height() as f32 - 1.0);
        let (y0, fy) = (sy as u32, sy.fract());
        let y1 = (y0 + 1).min(s.height() - 1);
        for x in 0..w {
            let sx = (s.width() as f32 / 2.0 + (x as f32 + 0.5 - w as f32 / 2.0) * step - 0.5).clamp(0.0, s.width() as f32 - 1.0);
            let (x0, fx) = (sx as u32, sx.fract());
            let x1 = (x0 + 1).min(s.width() - 1);
            let [a, b, c, d] = [s.get_pixel(x0, y0), s.get_pixel(x1, y0), s.get_pixel(x0, y1), s.get_pixel(x1, y1)];
            let p = &mut line[x as usize * 4..][..4];
            for k in 0..3 {
                let top = a[k] as f32 + (b[k] as f32 - a[k] as f32) * fx;
                let low = c[k] as f32 + (d[k] as f32 - c[k] as f32) * fx;
                p[k] = ((top + (low - top) * fy) * m + 0.5) as u8;
            }
            p[3] = 255;
        }
    }
    out
}

fn hsv(p: &[u8; 3]) -> (f32, f32, f32) {
    let [r, g, b] = p.map(|v| v as f32 / 255.0);
    let (max, min) = (r.max(g).max(b), r.min(g).min(b));
    let d = max - min;
    let h = if d < 1e-4 {
        0.0
    } else if max == r {
        ((g - b) / d).rem_euclid(6.0)
    } else if max == g {
        (b - r) / d + 2.0
    } else {
        (r - g) / d + 4.0
    };
    (h * 60.0, if max > 0.0 { d / max } else { 0.0 }, max)
}

/// The most telling slice: colourful, and changing from top to bottom.
fn best_column(img: &RgbImage) -> f32 {
    const W: u32 = 6;
    let score = |x0: u32| {
        let (mut sum, mut sq, mut col, n) = (0.0, 0.0, 0.0, (W * 64) as f32);
        for x in x0..x0 + W {
            for y in 0..64 {
                let (_, s, v) = hsv(&img.get_pixel(x, y).0);
                sum += v;
                sq += v * v;
                col += s * v;
            }
        }
        let mean = sum / n;
        let off = ((x0 as f32 + W as f32 / 2.0) / 64.0 - 0.5).abs();
        (sq / n - mean * mean).max(0.0).sqrt() * 1.2 + col / n + mean * 0.3 - off * 0.12
    };
    let best = (1..64 - W).max_by(|a, b| score(*a).total_cmp(&score(*b))).unwrap_or(29);
    (best as f32 + W as f32 / 2.0) / 64.0
}

/// The cover's strongest colour, lifted until it reads on black.
fn accent(img: &RgbImage) -> u32 {
    let mut bins = [[0f32; 4]; 24];
    for p in img.pixels() {
        let (h, s, v) = hsv(&p.0);
        let w = s * s * v;
        for (b, x) in bins[(h / 15.0) as usize % 24].iter_mut().zip([1.0, h, s, v]) {
            *b += x * w;
        }
    }
    let b = bins.iter().max_by(|a, b| a[0].total_cmp(&b[0])).unwrap();
    if b[0] < 40.0 {
        return PLAIN;
    }
    let (h, mut s, v) = (b[1] / b[0], (b[2] / b[0]).min(0.72), (b[3] / b[0]).max(0.96).min(1.0));
    loop {
        let c = rgb(h, s, v);
        let lin = |c: f32| if c <= 0.04 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) };
        if 0.2126 * lin(c[0]) + 0.7152 * lin(c[1]) + 0.0722 * lin(c[2]) > 0.29 || s < 0.05 {
            return c.iter().fold(0xff, |n, c| n << 8 | (c * 255.0).round() as u32);
        }
        s -= 0.03;
    }
}

fn rgb(h: f32, s: f32, v: f32) -> [f32; 3] {
    [5.0, 3.0, 1.0].map(|n: f32| {
        let k = (n + h / 60.0) % 6.0;
        v - v * s * k.min(4.0 - k).clamp(0.0, 1.0)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn accents_keep_their_hue_and_stay_readable() {
        let flat = |c: [u8; 3]| RgbImage::from_pixel(64, 64, image::Rgb(c));
        let red = accent(&flat([190, 20, 10])).to_be_bytes();
        assert!(red[0] == 255 && red[1] > 200 && red[1] > red[2] + 60 && red[1] > red[3] + 60, "{red:?}");
        assert_eq!(accent(&flat([90, 90, 90])), PLAIN);
        let blue = accent(&flat([5, 10, 160])).to_be_bytes();
        assert!(blue[3] > blue[1], "{blue:?}");
    }
}
