//! The folders `wpal apply` points your desktop at.
//!
//! Images are *hardlinked* (or copied) into the data dir, never symlinked into
//! the cache. A hardlink is a second name for the same file: no extra space,
//! and the data only goes away when the last name does. So clearing
//! `~/.cache`, or moving a file out of a `dir` source, can't blank your
//! desktop.
//!
//! Images that need cutting (a moved crop anchor, or a span across screens)
//! are written as new files instead, already in each screen's exact shape, so
//! the desktop's centered crop has nothing left to cut.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::imaging::{self, decode, encode_like, needs_cut, pieces, shrink_to_screen};
use crate::kde::Showing;
use crate::lock::Lock;
use crate::manifest::{ImageRef, Manifest};
use crate::sources::{Cache, sha256_file, sha256_hex};

/// Marks a folder as ours (we never delete a folder without it), and doubles
/// as the index of what each file is.
pub const MARKER: &str = ".wpal-export";

/// One display's applied folder.
pub struct Applied {
    pub dir: PathBuf,
    /// Files in set order.
    pub files: Vec<PathBuf>,
}

#[derive(Serialize)]
struct Index<'a> {
    set: &'a str,
    display: &'a str,
    files: BTreeMap<String, Entry>,
}

#[derive(Serialize)]
struct Entry {
    image: String,
    sha256: String,
}

/// Where applied folders live.
pub fn root() -> Result<PathBuf> {
    Ok(dirs::data_dir()
        .context("no data directory on this platform")?
        .join("wallpaper-palette/applied"))
}

/// The index, read back: only what `live` needs.
#[derive(Deserialize)]
struct IndexIn {
    files: BTreeMap<String, EntryIn>,
}

#[derive(Deserialize)]
struct EntryIn {
    image: String,
}

/// Images (`source:path`) on a screen's wallpaper right now: the one shown,
/// or all of a slideshow's. Empty unless the desktop really points at our
/// folder for this screen, so a wallpaper you've changed by hand since
/// `wpal apply` doesn't count.
pub fn live(root: &Path, screen: &str, showing: &[Showing]) -> Vec<String> {
    // `<root>/<screen>` is a link to the current folder; the desktop points
    // at the folder itself, so compare real paths.
    let Ok(dir) = fs::canonicalize(root.join(screen)) else {
        return Vec::new();
    };
    let index = fs::read_to_string(dir.join(MARKER))
        .ok()
        .and_then(|text| toml::from_str::<IndexIn>(&text).ok());
    let Some(index) = index else {
        return Vec::new();
    };
    let ours = |p: &Path| fs::canonicalize(p).is_ok_and(|p| p == dir);
    let mut out = Vec::new();
    for s in showing {
        match s {
            Showing::Image(file) if file.parent().is_some_and(ours) => {
                let name = file.file_name().unwrap_or_default().to_string_lossy();
                out.extend(index.files.get(&*name).map(|e| e.image.clone()));
            }
            Showing::Slides(dirs) if dirs.iter().any(|d| ours(d)) => {
                out.extend(index.files.values().map(|e| e.image.clone()));
            }
            _ => {}
        }
    }
    out
}

/// Check a set's images against the lock: present, and unchanged.
/// Returns each image's cached path.
pub fn verify(
    m: &Manifest,
    cache: &Cache,
    lock: &Lock,
    images: &[ImageRef],
) -> Result<Vec<PathBuf>> {
    images
        .iter()
        .map(|img| {
            let path = cache.resolve(img, &m.sources[&img.source]);
            let id = img.to_string();
            // R101: `let ... else` binds on success or must leave the scope.
            let Some(want) = lock.images.get(&id) else {
                bail!("{id} isn't in palette.lock yet; run `wpal sync`");
            };
            if !path.exists() {
                bail!("{id} is missing from the cache; run `wpal sync`");
            }
            if &sha256_file(&path)? != want {
                bail!("{id} changed since it was locked; run `wpal sync` to accept it");
            }
            Ok(path)
        })
        // R101: collecting an iterator of `Result`s into `Result<Vec<_>>`
        // stops at the first error. One line replaces a loop with early return.
        .collect()
}

/// Build fresh applied folders for a set under `root`, replacing old ones.
pub fn materialize(
    m: &Manifest,
    cache: &Cache,
    lock: &Lock,
    key: &str,
    root: &Path,
) -> Result<BTreeMap<String, Applied>> {
    let displays = &m.sets[key];

    // Check everything before touching the filesystem: all or nothing.
    let mut sources = BTreeMap::new();
    for (display, images) in displays {
        sources.insert(display.as_str(), verify(m, cache, lock, images)?);
    }

    // Each apply gets new folder names (`main.3f9a1c`). Desktops reload when
    // the configured path changes; reusing a path could leave a slideshow
    // showing the old set until its next tick, which for "1d" is tomorrow.
    let stamp = &sha256_hex(format!("{:?}", std::time::SystemTime::now()).as_bytes())[..6];
    fs::create_dir_all(root)?;
    let mut out = BTreeMap::new();
    for (display, images) in displays {
        // A span fills several screens: one folder each, files in step.
        let layout = m.layout(display);
        let screens = m.screens(display);
        let mut dirs = Vec::new();
        for screen in &screens {
            let dir = root.join(format!("{screen}.{stamp}"));
            fs::create_dir_all(&dir)?;
            dirs.push(dir);
        }
        let width = images.len().to_string().len().max(2);

        // Cutting means decoding and encoding, so do those on every core.
        let jobs: Vec<(usize, &ImageRef, &PathBuf)> = images
            .iter()
            .zip(&sources[display.as_str()])
            .enumerate()
            .map(|(i, (img, src))| (i, img, src))
            .collect();
        let made = imaging::par_map(&jobs, |&(i, img, src)| {
            let file = src
                .file_name()
                .context("image has no file name")?
                .to_string_lossy();
            let name = format!("{:0width$}-{file}", i + 1);
            let anchor = m.anchor(display, img);
            if !needs_cut(&layout, anchor) {
                let at = dirs[0].join(&name);
                link_or_copy(src, &at)?;
                return Ok(vec![at]);
            }
            let (pic, format) = decode(src)?;
            let mut files = Vec::new();
            for ((piece, screen), dir) in pieces(&pic, &layout, anchor).into_iter().zip(&dirs) {
                let piece = shrink_to_screen(piece, screen);
                // Stays on this machine: high quality, fast PNG.
                let (ext, bytes) = encode_like(&piece, format, 95, false)?;
                let stem = Path::new(&name)
                    .file_stem()
                    .unwrap_or_default()
                    .to_string_lossy();
                let at = dir.join(format!("{stem}.{ext}"));
                fs::write(&at, bytes)?;
                files.push(at);
            }
            Ok(files)
        })?;

        for (s, (screen, dir)) in screens.iter().zip(&dirs).enumerate() {
            let mut index = Index {
                set: key,
                display: screen,
                files: BTreeMap::new(),
            };
            let mut files = Vec::new();
            for (img, at) in images.iter().zip(&made) {
                let at = &at[s];
                index.files.insert(
                    at.file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned(),
                    Entry {
                        image: img.to_string(),
                        sha256: lock.images[&img.to_string()].clone(),
                    },
                );
                files.push(at.clone());
            }
            let text = format!(
                "# Made by `wpal apply`. wpal only deletes folders that have this file.\n\n{}",
                toml::to_string(&index)?
            );
            fs::write(dir.join(MARKER), text)?;
            out.insert(
                screen.to_string(),
                Applied {
                    dir: dir.clone(),
                    files,
                },
            );
        }
    }
    Ok(out)
}

/// Finish an apply. For each display the desktop now uses: point the stable
/// `<root>/<display>` link at the new folder and delete its older folders.
/// Displays that were skipped (screen off) keep their old folder, since the
/// desktop still points at it, and their unused new folder goes.
/// Displays this set doesn't define are left completely alone.
pub fn finish(
    root: &Path,
    applied: &BTreeMap<String, Applied>,
    used: &std::collections::BTreeSet<String>,
    key: &str,
) -> Result<()> {
    if !used.is_empty() {
        fs::write(root.join("current"), format!("{key}\n"))?;
    }
    for (display, a) in applied {
        if !used.contains(display) {
            fs::remove_dir_all(&a.dir)?;
            continue;
        }
        point_stable_link(root, display, &a.dir)?;
        for entry in fs::read_dir(root)? {
            let dir = entry?.path();
            let name = dir.file_name().map(|n| n.to_string_lossy().into_owned());
            // Folders are named `<display>.<stamp>`; the display can contain dots.
            let ours = name
                .as_deref()
                .and_then(|n| n.rsplit_once('.'))
                .is_some_and(|(d, _)| d == display);
            if ours && dir != a.dir && dir.join(MARKER).exists() {
                fs::remove_dir_all(&dir)?;
            }
        }
    }
    Ok(())
}

/// Remove everything `apply` made under `root`: marked folders, the stable
/// links pointing into them, and the `current` note. For `--restore`.
pub fn clear(root: &Path) -> Result<()> {
    let Ok(entries) = fs::read_dir(root) else {
        return Ok(());
    };
    for entry in entries {
        let path = entry?.path();
        let is_link = path
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_symlink());
        if is_link {
            // Ours if `main` points at `main.<stamp>`. Checked by name, not by
            // looking inside: the folder may already be gone.
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
            let target = fs::read_link(&path).ok();
            // R101: `zip` on two Options: Some only if both are Some.
            let ours = name.zip(target).is_some_and(|(n, t)| {
                t.to_string_lossy()
                    .strip_prefix(&format!("{n}."))
                    .is_some_and(|stamp| !stamp.contains('/'))
            });
            if ours {
                fs::remove_file(&path)?;
            }
        } else if path.join(MARKER).exists() {
            fs::remove_dir_all(&path)?;
        }
    }
    let _ = fs::remove_file(root.join("current"));
    Ok(())
}

/// `<root>/main` -> `main.3f9a1c`: a path that never changes, for tools you
/// point at a folder once. Replaced atomically: create, then rename over.
#[cfg(unix)]
fn point_stable_link(root: &Path, display: &str, dir: &Path) -> Result<()> {
    let link = root.join(display);
    let tmp = root.join(format!(".{display}.tmp"));
    let _ = fs::remove_file(&tmp);
    let target = dir.file_name().context("applied folder has no name")?;
    std::os::unix::fs::symlink(target, &tmp)?;
    fs::rename(&tmp, &link).with_context(|| format!("updating {}", link.display()))
}

// Windows needs admin rights or Developer Mode for symlinks; skip the stable
// link there. The KDE backend doesn't need it.
#[cfg(not(unix))]
fn point_stable_link(_root: &Path, _display: &str, _dir: &Path) -> Result<()> {
    Ok(())
}

/// Hardlink if we can (same filesystem), copy if we can't.
fn link_or_copy(src: &Path, at: &Path) -> Result<()> {
    fs::hard_link(src, at)
        .or_else(|_| fs::copy(src, at).map(|_| ()))
        .with_context(|| format!("placing {}", at.display()))
}
