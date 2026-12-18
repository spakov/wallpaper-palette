//! `wpal export`: self-contained copies of a set, for handing to someone.
//!
//! Real files (never links), and nothing that points back to you: names are
//! shuffled by default, there's no index, and every image is re-encoded,
//! because a plain copy keeps embedded metadata (EXIF: camera, author,
//! sometimes GPS). `--email` also shrinks images to their screen size,
//! switches to JPEG and splits the files into parts that fit in one email.

use std::collections::BTreeSet;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{CompressionType, FilterType as PngFilter, PngEncoder};
use image::imageops::FilterType;
use image::{DynamicImage, ImageFormat, ImageReader};
use serde::Deserialize;

use crate::applied::verify;
use crate::lock::Lock;
use crate::manifest::{Manifest, Size};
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
    pub display: Option<String>,
    pub names: Naming,
}

/// One encoded image, ready to write.
struct Encoded {
    /// Name it had in the set, for `ordered` naming.
    stem: String,
    ext: &'static str,
    bytes: Vec<u8>,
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
        let size = m.displays[*display].size;
        let encoded = encode_all(&paths, size, opts.email)?;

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
                fs::write(dir.join(&names[i]), &encoded[i].bytes)?;
                bytes += encoded[i].bytes.len() as u64;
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

/// Re-encode every image, on all CPU cores.
// R101: `thread::scope` lets threads borrow `paths` from this stack frame.
// Normal `thread::spawn` can't, because the thread might outlive the data;
// a scope guarantees every thread is joined before it returns.
fn encode_all(paths: &[PathBuf], screen: Size, email: bool) -> Result<Vec<Encoded>> {
    let workers = std::thread::available_parallelism().map_or(4, |n| n.get());
    let chunk = paths.len().div_ceil(workers).max(1);
    std::thread::scope(|s| {
        let handles: Vec<_> = paths
            .chunks(chunk)
            .map(|chunk| {
                s.spawn(move || {
                    chunk
                        .iter()
                        .map(|p| encode(p, screen, email))
                        .collect::<Result<Vec<_>>>()
                })
            })
            .collect();
        let mut out = Vec::with_capacity(paths.len());
        for h in handles {
            // `join` returns Err only if the thread panicked.
            out.extend(h.join().expect("encoder thread panicked")?);
        }
        Ok(out)
    })
}

fn encode(path: &Path, screen: Size, email: bool) -> Result<Encoded> {
    let reader = ImageReader::open(path)?.with_guessed_format()?;
    let format = reader.format();
    let img = reader
        .decode()
        .with_context(|| format!("decoding {}", path.display()))?;
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();

    if email {
        let img = shrink_to_cover(img, screen);
        let mut bytes = jpeg(&img, EMAIL_QUALITIES[0])?;
        // Rare: one image too big for a whole email. Trade quality for size.
        for &q in &EMAIL_QUALITIES[1..] {
            if (bytes.len() as u64) <= EMAIL_BUDGET {
                break;
            }
            bytes = jpeg(&img, q)?;
        }
        return Ok(Encoded {
            stem,
            ext: "jpg",
            bytes,
        });
    }

    // Keep the kind: JPEG stays JPEG, everything else becomes lossless PNG.
    if format == Some(ImageFormat::Jpeg) {
        Ok(Encoded {
            stem,
            ext: "jpg",
            bytes: jpeg(&img, JPEG_QUALITY)?,
        })
    } else {
        let mut bytes = Vec::new();
        // The default is fast but weak: a 1.5 MB PNG came out at 6.9 MB.
        let encoder =
            PngEncoder::new_with_quality(&mut bytes, CompressionType::Best, PngFilter::Adaptive);
        img.write_with_encoder(encoder)?;
        Ok(Encoded {
            stem,
            ext: "png",
            bytes,
        })
    }
}

/// Scale down to the smallest size that still covers the screen. Anything
/// bigger is bytes the screen can't show.
fn shrink_to_cover(img: DynamicImage, screen: Size) -> DynamicImage {
    let (w, h) = (f64::from(img.width()), f64::from(img.height()));
    let scale = (f64::from(screen.w) / w).max(f64::from(screen.h) / h);
    if scale >= 1.0 {
        return img;
    }
    let nw = (w * scale).ceil() as u32;
    let nh = (h * scale).ceil() as u32;
    img.resize_exact(nw, nh, FilterType::Lanczos3)
}

fn jpeg(img: &DynamicImage, quality: u8) -> Result<Vec<u8>> {
    let mut buf = Cursor::new(Vec::new());
    // JPEG has no alpha; `to_rgb8` drops it.
    img.to_rgb8()
        .write_with_encoder(JpegEncoder::new_with_quality(&mut buf, quality))?;
    Ok(buf.into_inner())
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
    order.sort_by_key(|&i| std::cmp::Reverse(encoded[i].bytes.len()));
    let mut parts: Vec<(u64, Vec<usize>)> = Vec::new();
    for i in order {
        let size = encoded[i].bytes.len() as u64;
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
            bytes: vec![0; n],
        }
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
            let used: usize = part.iter().map(|&i| files[i].bytes.len()).sum();
            assert!(used as u64 <= EMAIL_BUDGET);
        }
        let mut all: Vec<usize> = parts.concat();
        all.sort();
        assert_eq!(all, (0..6).collect::<Vec<_>>());
        // 6+5+4+3+2+1 = 21 MB can't go in 2: one side would be over budget.
        let hard: Vec<Encoded> = [6, 5, 4, 3, 2, 1].iter().map(|&n| enc(n * mb)).collect();
        assert_eq!(pack(&hard).len(), 3);
    }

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
}
