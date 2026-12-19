//! Decode, cut, shrink and encode images. Shared by export, apply and the
//! browse frame, so all three crop exactly the same way.

use std::io::Cursor;
use std::path::Path;

use anyhow::{Context, Result};
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{CompressionType, FilterType as PngFilter, PngEncoder};
use image::imageops::FilterType;
use image::{DynamicImage, ImageFormat, ImageReader};

use crate::crop::{Anchor, Layout, Region, regions};
use crate::manifest::Size;

pub fn decode(path: &Path) -> Result<(DynamicImage, Option<ImageFormat>)> {
    let reader = ImageReader::open(path)?.with_guessed_format()?;
    let format = reader.format();
    let img = reader
        .decode()
        .with_context(|| format!("decoding {}", path.display()))?;
    Ok((img, format))
}

/// Does this image need cutting by wpal? Only for spans and moved anchors:
/// a centered crop on one screen is what every desktop does anyway, so those
/// images stay whole (and in `apply`, become hardlinks instead of copies).
pub fn needs_cut(layout: &Layout, anchor: Anchor) -> bool {
    layout.screens.len() > 1 || !anchor.is_center()
}

/// Each screen's piece of an image, with the screen's size. Pieces keep the
/// image's resolution; shrink them with `shrink_to_cover` if you want.
pub fn pieces(img: &DynamicImage, layout: &Layout, anchor: Anchor) -> Vec<(DynamicImage, Size)> {
    regions(img.width(), img.height(), layout, anchor)
        .into_iter()
        .zip(&layout.screens)
        .map(|(r, &(_, _, screen))| (cut(img, r), screen))
        .collect()
}

/// `f` over every item, on all CPU cores, keeping order. Stops at an error.
// R101: `thread::scope` lets threads borrow `items` and `f` from this stack
// frame. Plain `thread::spawn` can't, since the thread might outlive them;
// a scope guarantees every thread is joined before it returns.
// `Sync` = safe to share between threads; `Send` = safe to move to one.
pub fn par_map<T: Sync, R: Send>(
    items: &[T],
    f: impl Fn(&T) -> Result<R> + Sync,
) -> Result<Vec<R>> {
    let workers = std::thread::available_parallelism().map_or(4, |n| n.get());
    let chunk = items.len().div_ceil(workers).max(1);
    let f = &f;
    std::thread::scope(|s| {
        let handles: Vec<_> = items
            .chunks(chunk)
            .map(|chunk| s.spawn(move || chunk.iter().map(f).collect::<Result<Vec<_>>>()))
            .collect();
        let mut out = Vec::with_capacity(items.len());
        for h in handles {
            // `join` returns Err only if the thread panicked.
            out.extend(h.join().expect("worker thread panicked")?);
        }
        Ok(out)
    })
}

pub fn cut(img: &DynamicImage, r: Region) -> DynamicImage {
    img.crop_imm(r.x, r.y, r.w, r.h)
}

/// Scale down to the smallest size that still covers the screen. Anything
/// bigger is bytes the screen can't show. Never scales up.
pub fn shrink_to_cover(img: DynamicImage, screen: Size) -> DynamicImage {
    let (w, h) = (f64::from(img.width()), f64::from(img.height()));
    let scale = (f64::from(screen.w) / w).max(f64::from(screen.h) / h);
    if scale >= 1.0 {
        return img;
    }
    let nw = (w * scale).ceil() as u32;
    let nh = (h * scale).ceil() as u32;
    img.resize_exact(nw, nh, FilterType::Lanczos3)
}

/// For a piece already cut to the screen's shape: scale down to exactly the
/// screen's size. (`shrink_to_cover` rounds up, which can leave a pixel over.)
pub fn shrink_to_screen(img: DynamicImage, screen: Size) -> DynamicImage {
    if img.width() <= screen.w || img.height() <= screen.h {
        return img; // never upscale
    }
    img.resize_exact(screen.w, screen.h, FilterType::Lanczos3)
}

pub fn jpeg(img: &DynamicImage, quality: u8) -> Result<Vec<u8>> {
    let mut buf = Cursor::new(Vec::new());
    // JPEG has no alpha; `to_rgb8` drops it.
    img.to_rgb8()
        .write_with_encoder(JpegEncoder::new_with_quality(&mut buf, quality))?;
    Ok(buf.into_inner())
}

/// `small`: slow but tight (for files you hand out). Otherwise fast, for
/// files that stay on this machine. The fast default can be much bigger: a
/// 1.5 MB PNG came out at 6.9 MB.
pub fn png(img: &DynamicImage, small: bool) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let level = if small {
        CompressionType::Best
    } else {
        CompressionType::Fast
    };
    let encoder = PngEncoder::new_with_quality(&mut bytes, level, PngFilter::Adaptive);
    img.write_with_encoder(encoder)?;
    Ok(bytes)
}

/// Keep the kind: JPEG stays JPEG, everything else becomes lossless PNG.
pub fn encode_like(
    img: &DynamicImage,
    format: Option<ImageFormat>,
    jpeg_quality: u8,
    small: bool,
) -> Result<(&'static str, Vec<u8>)> {
    if format == Some(ImageFormat::Jpeg) {
        Ok(("jpg", jpeg(img, jpeg_quality)?))
    } else {
        Ok(("png", png(img, small)?))
    }
}

/// What an image looks like, in 256 bytes: a 16x16 grayscale thumbnail.
/// Resized, re-encoded or recolored copies of a picture keep the same
/// pattern of light and dark, so their thumbnails rise and fall together.
pub type Print = [u8; 256];

pub fn fingerprint(img: &DynamicImage) -> Print {
    // A cheap box-filter thumbnail first, so huge images don't cost the
    // smooth filter's full price. Both steps keep enough to compare.
    let g = img
        .thumbnail(256, 256)
        .resize_exact(16, 16, FilterType::Triangle)
        .to_luma8();
    let mut out = [0; 256];
    out.copy_from_slice(g.as_raw());
    out
}

/// How alike two prints are, from 1.0 (same) down to -1.0 (negative).
/// Correlation compares the *pattern*, not the brightness, so a lighter or
/// darker copy still scores near 1.0, and two different dark pictures don't
/// look alike just because both are mostly dark.
pub fn similarity(a: &Print, b: &Print) -> f64 {
    let mean = |p: &Print| p.iter().map(|&v| f64::from(v)).sum::<f64>() / 256.0;
    let (ma, mb) = (mean(a), mean(b));
    let (mut ab, mut aa, mut bb) = (0.0, 0.0, 0.0);
    // R101: `zip` walks two iterators in step, like Python's zip.
    for (&x, &y) in a.iter().zip(b) {
        let (dx, dy) = (f64::from(x) - ma, f64::from(y) - mb);
        ab += dx * dy;
        aa += dx * dx;
        bb += dy * dy;
    }
    // A flat image has no pattern to correlate: only its shade can match.
    if aa < 1.0 || bb < 1.0 {
        return if (ma - mb).abs() < 8.0 { 1.0 } else { 0.0 };
    }
    ab / (aa * bb).sqrt()
}

/// Close enough to call them the same picture.
pub const ALIKE: f64 = 0.95;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shrinks_only_to_cover() {
        let img = DynamicImage::new_rgb8(5120, 2880);
        let out = shrink_to_cover(img, Size { w: 3440, h: 1440 });
        // Width decides: 3440 wide, height still covers 1440.
        assert_eq!(out.width(), 3440);
        assert!(out.height() >= 1440);
        let small = shrink_to_cover(DynamicImage::new_rgb8(800, 600), Size { w: 3440, h: 1440 });
        assert_eq!(small.width(), 800);
    }

    #[test]
    fn span_pieces_shrink_to_screens() {
        let s = Size { w: 1920, h: 1200 };
        let layout = Layout::row(&[s, s], 0);
        assert!(needs_cut(&layout, Anchor::CENTER));
        assert!(!needs_cut(&Layout::single(s), Anchor::CENTER));
        let parts = pieces(&DynamicImage::new_rgb8(7680, 2400), &layout, Anchor::CENTER);
        assert_eq!(parts.len(), 2);
        for (p, screen) in parts {
            assert_eq!((p.width(), p.height()), (3840, 2400));
            let p = shrink_to_cover(p, screen);
            assert_eq!((p.width(), p.height()), (1920, 1200));
        }
    }

    #[test]
    fn par_map_keeps_order_and_errors() {
        let items: Vec<u32> = (0..100).collect();
        let out = par_map(&items, |&i| Ok(i * 2)).unwrap();
        assert_eq!(out, (0..100).map(|i| i * 2).collect::<Vec<_>>());
        assert!(
            par_map(&items, |&i| if i == 57 {
                anyhow::bail!("no")
            } else {
                Ok(i)
            })
            .is_err()
        );
    }

    /// A test picture: diagonal stripes, with a blob whose place sets it apart.
    fn picture(w: u32, h: u32, blob_x: f64) -> DynamicImage {
        DynamicImage::ImageRgb8(image::RgbImage::from_fn(w, h, |x, y| {
            let (fx, fy) = (f64::from(x) / f64::from(w), f64::from(y) / f64::from(h));
            let stripes = ((fx * 3.0 + fy * 2.0) * 6.0).sin() * 60.0 + 100.0;
            let blob = if (fx - blob_x).hypot(fy - 0.5) < 0.15 {
                90.0
            } else {
                0.0
            };
            let v = (stripes + blob) as u8;
            image::Rgb([v, v / 2, 255 - v])
        }))
    }

    #[test]
    fn copies_look_alike_and_different_pictures_dont() {
        let a = picture(1600, 900, 0.3);
        let print = fingerprint(&a);
        // Shrunk and re-encoded: the classic duplicate.
        let small = a.resize(800, 450, FilterType::Triangle);
        let copy = image::load_from_memory(&jpeg(&small, 60).unwrap()).unwrap();
        assert!(similarity(&print, &fingerprint(&copy)) >= ALIKE);
        // Recolored: same pattern of light and dark.
        assert!(similarity(&print, &fingerprint(&a.huerotate(90).brighten(20))) >= ALIKE);
        // Same style, different composition.
        let other = picture(1600, 900, 0.7);
        assert!(similarity(&print, &fingerprint(&other)) < ALIKE);
    }

    #[test]
    fn flat_images_compare_by_shade() {
        let gray = |v| {
            fingerprint(&DynamicImage::ImageLuma8(image::GrayImage::from_pixel(
                64,
                64,
                image::Luma([v]),
            )))
        };
        assert!(similarity(&gray(30), &gray(32)) >= ALIKE);
        assert!(similarity(&gray(30), &gray(200)) < ALIKE);
    }
}
