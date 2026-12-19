//! `wpal export`: self-contained copies of a set, for handing to someone.
//!
//! Real files (never links), and nothing that points back to you: names are
//! shuffled by default, there's no index, and every image is re-encoded,
//! because a plain copy keeps embedded metadata (EXIF: camera, author,
//! sometimes GPS). `--email` also shrinks images to their screen size,
//! switches photos to JPEG (flat art stays PNG when that's smaller) and
//! splits the files into parts that fit in one email.
//!
//! An export is for one display's screens, so images are cut to their shape
//! (centered, or where the crop anchor says), as browse's "as shown" view
//! shows them. `--whole` keeps images whole, for screens you don't know;
//! spans are cut regardless. A span's images become one piece per screen, in
//! a subfolder per screen, with the same name in each so pieces pair up.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail};
use image::{DynamicImage, ImageFormat};
use serde::Deserialize;

use crate::applied::verify;
use crate::crop::{Anchor, Layout};
use crate::imaging::{self, decode, encode_like, jpeg, pieces, shrink_to_cover, shrink_to_screen};
use crate::lock::Lock;
use crate::manifest::Manifest;
use crate::sources::{Cache, sha256_hex};

/// How exported files are named.
// R101: one enum, two derives from two different crates: serde reads it from
// palette.toml, clap parses it from `--names`. Both are generated code.
#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Naming {
    /// `01-name.jpg`: sorts in set order
    Ordered,
    /// Random names (`3fa91c2e.jpg`), new each export
    #[default]
    Shuffle,
}

/// Messages must fit under this. 15 MB is a safe floor for mail servers in
/// 2026; most allow 20-25 MB.
const EMAIL_LIMIT: u64 = 15_000_000;

/// Raw attachment bytes that fit in `EMAIL_LIMIT`. Base64 turns 3 bytes into
/// 4, line breaks add 2 bytes per 76, and headers need some room.
const EMAIL_BUDGET: u64 = (EMAIL_LIMIT - 200_000) * 3 / 4 * 76 / 78;

/// JPEG quality: normal export, email, and fallbacks for oversized images.
const JPEG_QUALITY: u8 = 90;
const EMAIL_QUALITIES: &[u8] = &[85, 75, 65];

pub struct Options {
    pub email: bool,
    /// Don't cut single-screen images to the screen's shape.
    pub whole: bool,
    pub display: Option<String>,
    pub names: Naming,
}

/// One encoded image, ready to write: one piece per screen (just one,
/// unless it's a span).
struct Encoded {
    /// Name it had in the set, for `ordered` naming.
    stem: String,
    ext: &'static str,
    pieces: Vec<Vec<u8>>,
}

impl Encoded {
    fn size(&self) -> u64 {
        self.pieces.iter().map(|p| p.len() as u64).sum()
    }
}

pub fn export(
    m: &Manifest,
    cache: &Cache,
    lock: &Lock,
    query: &str,
    dest: &Path,
    opts: &Options,
) -> Result<()> {
    let (key, displays) = m.find_set(query)?;
    if displays.values().all(Vec::is_empty) {
        bail!("set {key:?} has no images yet");
    }
    let chosen: Vec<(&String, &Vec<_>)> = displays
        .iter()
        .filter(|(d, _)| opts.display.as_ref().is_none_or(|want| want == *d))
        .collect();
    if chosen.is_empty() {
        let names: Vec<&str> = displays.keys().map(String::as_str).collect();
        bail!(
            "set {key:?} has no display {:?} (has: {})",
            opts.display.as_deref().unwrap_or(""),
            names.join(", ")
        );
    }

    // No marker means no safety net, so only write into a new or empty folder.
    if dest.exists() && fs::read_dir(dest)?.next().is_some() {
        bail!("{} isn't empty; pick a new folder", dest.display());
    }

    let mut seq = Seq::new();
    let mut total = 0u64;
    let mut parts_total = 0usize;
    for (display, images) in &chosen {
        let paths = verify(m, cache, lock, images)?;
        let layout = m.layout(display);
        let screens = m.screens(display);
        let jobs: Vec<(PathBuf, Anchor)> = paths
            .into_iter()
            .zip(images.iter())
            .map(|(p, img)| (p, m.anchor(display, img)))
            .collect();
        let encoded = imaging::par_map(&jobs, |(p, a)| encode(p, &layout, *a, opts))?;

        let names = name_all(&encoded, opts.names, &mut seq);
        let base = if chosen.len() > 1 {
            dest.join(display)
        } else {
            dest.to_path_buf()
        };

        let parts = if opts.email {
            pack(&encoded)
        } else {
            vec![(0..encoded.len()).collect()]
        };
        parts_total += parts.len();
        for (p, part) in parts.iter().enumerate() {
            let dir = if parts.len() > 1 {
                base.join(format!("part-{}", p + 1))
            } else {
                base.clone()
            };
            fs::create_dir_all(&dir)?;
            let mut bytes = 0u64;
            for &i in part {
                for (screen, piece) in screens.iter().zip(&encoded[i].pieces) {
                    let at = if screens.len() > 1 {
                        dir.join(screen)
                    } else {
                        dir.clone()
                    };
                    fs::create_dir_all(&at)?;
                    fs::write(at.join(&names[i]), piece)?;
                }
                bytes += encoded[i].size();
            }
            total += bytes;
            let mail = if opts.email {
                format!(", ~{} as an email", mb(bytes * 4 / 3))
            } else {
                String::new()
            };
            say!(
                "{}  {} file(s), {}{mail}",
                dir.display(),
                part.len(),
                mb(bytes)
            );
        }
    }
    if opts.email && parts_total > 1 {
        say!(
            "{parts_total} parts: send one email per part (each fits under {}).",
            mb(EMAIL_LIMIT)
        );
    }
    if chosen.len() > 1 || parts_total > 1 {
        say!("total {}", mb(total));
    }
    Ok(())
}

/// Does this image get cut? A span always does: it's in pieces. Otherwise
/// only when its shape differs from the screen's, unless `--whole`.
fn should_cut(w: u32, h: u32, layout: &Layout, whole: bool) -> bool {
    layout.screens.len() > 1 || (!whole && crate::crop::slack(w, h, layout) != (false, false))
}

/// Decode, cut if needed, and re-encode one image.
fn encode(path: &Path, layout: &Layout, anchor: Anchor, opts: &Options) -> Result<Encoded> {
    let email = opts.email;
    let (img, format) = decode(path)?;
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let cut = should_cut(img.width(), img.height(), layout, opts.whole);
    let parts = if cut {
        pieces(&img, layout, anchor)
    } else {
        vec![(img, layout.canvas)]
    };

    if email {
        let shrunk: Vec<DynamicImage> = (parts.into_iter())
            .map(|(piece, screen)| {
                if cut {
                    shrink_to_screen(piece, screen)
                } else {
                    shrink_to_cover(piece, screen)
                }
            })
            .collect();
        let (ext, pieces) = email_encode(&shrunk, format)?;
        return Ok(Encoded { stem, ext, pieces });
    }

    let mut ext = "jpg";
    let mut out = Vec::new();
    for (piece, _) in parts {
        let (e, bytes) = encode_like(&piece, format, JPEG_QUALITY, true)?;
        ext = e;
        out.push(bytes);
    }
    Ok(Encoded {
        stem,
        ext,
        pieces: out,
    })
}

/// For email: JPEG, except that a source that wasn't a JPEG stays PNG when
/// that's smaller. Solid colors, gradients and flat art compress better
/// losslessly, and JPEG would smudge their edges.
fn email_encode(
    pieces: &[DynamicImage],
    format: Option<ImageFormat>,
) -> Result<(&'static str, Vec<Vec<u8>>)> {
    let mut jpegs = Vec::new();
    for piece in pieces {
        let mut bytes = jpeg(piece, EMAIL_QUALITIES[0])?;
        // Rare: one image too big for a whole email. Trade quality for size.
        for &q in &EMAIL_QUALITIES[1..] {
            if (bytes.len() as u64) <= EMAIL_BUDGET {
                break;
            }
            bytes = jpeg(piece, q)?;
        }
        jpegs.push(bytes);
    }
    if format != Some(ImageFormat::Jpeg) {
        let pngs = (pieces.iter())
            .map(|p| imaging::png(p, true))
            .collect::<Result<Vec<_>>>()?;
        let total = |v: &[Vec<u8>]| v.iter().map(|b| b.len() as u64).sum::<u64>();
        if total(&pngs) < total(&jpegs) && pngs.iter().all(|b| b.len() as u64 <= EMAIL_BUDGET) {
            return Ok(("png", pngs));
        }
    }
    Ok(("jpg", jpegs))
}

fn name_all(encoded: &[Encoded], naming: Naming, seq: &mut Seq) -> Vec<String> {
    let width = encoded.len().to_string().len().max(2);
    let mut taken = BTreeSet::new();
    encoded
        .iter()
        .enumerate()
        .map(|(i, e)| match naming {
            Naming::Ordered => format!("{:0width$}-{}.{}", i + 1, e.stem, e.ext),
            // R101: `loop` + `break value` makes the loop an expression.
            Naming::Shuffle => loop {
                let name = format!("{}.{}", seq.next_hex8(), e.ext);
                if taken.insert(name.clone()) {
                    break name;
                }
            },
        })
        .collect()
}

/// Split files into parts that each fit one email: biggest first, each into
/// the first part with room ("first-fit decreasing"). Simple, and close to
/// the fewest parts possible.
fn pack(encoded: &[Encoded]) -> Vec<Vec<usize>> {
    let mut order: Vec<usize> = (0..encoded.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(encoded[i].size()));
    let mut parts: Vec<(u64, Vec<usize>)> = Vec::new();
    for i in order {
        let size = encoded[i].size();
        match parts
            .iter_mut()
            .find(|(used, _)| used + size <= EMAIL_BUDGET)
        {
            Some((used, files)) => {
                *used += size;
                files.push(i);
            }
            // Doesn't fit anywhere (or alone is over budget): a part of its own.
            None => parts.push((size, vec![i])),
        }
    }
    parts
        .into_iter()
        .map(|(_, mut files)| {
            files.sort(); // keep set order within a part
            files
        })
        .collect()
}

fn mb(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1_000_000.0)
}

/// A tiny, non-cryptographic random sequence: enough to shuffle file names,
/// no dependency needed. Each step hashes the previous state.
struct Seq(String);

impl Seq {
    fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        Seq(format!("{nanos}-{}", std::process::id()))
    }

    fn next_hex8(&mut self) -> String {
        self.0 = sha256_hex(self.0.as_bytes());
        self.0[..8].to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enc(n: usize) -> Encoded {
        Encoded {
            stem: String::new(),
            ext: "jpg",
            pieces: vec![vec![0; n]],
        }
    }

    #[test]
    fn email_keeps_flat_art_as_png_and_photos_as_jpeg() {
        let solid = DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            800,
            600,
            image::Rgb([245, 194, 231]),
        ));
        let (ext, _) = email_encode(std::slice::from_ref(&solid), Some(ImageFormat::Png)).unwrap();
        assert_eq!(ext, "png");
        // A JPEG source stays JPEG, whatever it holds.
        let (ext, _) = email_encode(&[solid], Some(ImageFormat::Jpeg)).unwrap();
        assert_eq!(ext, "jpg");
        // Noise: what photos look like to a compressor.
        let mut n = 12345u32;
        let noisy = DynamicImage::ImageRgb8(image::RgbImage::from_fn(400, 300, |_, _| {
            n = n.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let b = n.to_le_bytes();
            image::Rgb([b[1], b[2], b[3]])
        }));
        let (ext, _) = email_encode(&[noisy], Some(ImageFormat::Png)).unwrap();
        assert_eq!(ext, "jpg");
    }

    #[test]
    fn cuts_to_the_screen_unless_whole() {
        use crate::manifest::Size;
        let wide = Layout::single(Size { w: 3440, h: 1440 });
        assert!(should_cut(3840, 2160, &wide, false)); // 16:9 on 21:9
        assert!(!should_cut(3840, 2160, &wide, true));
        assert!(!should_cut(3440, 1440, &wide, false)); // already that shape
        assert!(!should_cut(6880, 2885, &wide, false)); // within 0.5%
        let s = Size { w: 1920, h: 1200 };
        let span = Layout::row(&[s, s], 80);
        assert!(should_cut(3920, 1200, &span, true)); // spans always
    }

    #[test]
    fn budget_is_sane() {
        // ~10.8 MB of files per 15 MB email.
        assert!((10_500_000..11_000_000).contains(&EMAIL_BUDGET));
    }

    #[test]
    fn packs_into_few_parts() {
        let mb = 1_000_000;
        let files: Vec<Encoded> = [5, 4, 3, 2, 1, 1].iter().map(|&n| enc(n * mb)).collect();
        let parts = pack(&files);
        // 16 MB of files, ~10.8 MB per part: 2 parts, every file placed once.
        assert_eq!(parts.len(), 2);
        for part in &parts {
            let used: u64 = part.iter().map(|&i| files[i].size()).sum();
            assert!(used <= EMAIL_BUDGET);
        }
        let mut all: Vec<usize> = parts.concat();
        all.sort();
        assert_eq!(all, (0..6).collect::<Vec<_>>());
        // 6+5+4+3+2+1 = 21 MB can't go in 2: one side would be over budget.
        let hard: Vec<Encoded> = [6, 5, 4, 3, 2, 1].iter().map(|&n| enc(n * mb)).collect();
        assert_eq!(pack(&hard).len(), 3);
    }
}
