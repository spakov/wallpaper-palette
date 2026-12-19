//! Fetching sources into the cache and finding images in them.
//!
//! Git and downloads use the system `git` and `curl`: smaller binary, and
//! your existing proxy/auth/ssh config just works.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};

use crate::lock::Lock;
use crate::manifest::{GitSource, ImageRef, Source, expand_home};

pub const IMAGE_EXTS: &[&str] = &["png", "jpg", "jpeg", "webp", "gif", "bmp", "avif", "jxl"];

pub struct Cache {
    pub root: PathBuf,
}

impl Cache {
    pub fn new() -> Result<Self> {
        let root = dirs::cache_dir()
            .context("no cache directory on this platform")?
            .join("wallpaper-palette");
        Ok(Cache { root })
    }

    /// Where a source's files live on disk.
    pub fn source_root(&self, name: &str, src: &Source) -> PathBuf {
        match src {
            // Keyed by URL too, so changing a source's URL starts fresh.
            Source::Git(g) => self
                .root
                .join("git")
                .join(format!("{name}-{}", &sha256_hex(g.git.as_bytes())[..8])),
            Source::Dir(d) => expand_home(&d.dir),
            Source::Urls(_) => self.root.join("urls").join(name),
        }
    }

    pub fn resolve(&self, img: &ImageRef, src: &Source) -> PathBuf {
        self.source_root(&img.source, src).join(&img.path)
    }

    /// How to get an image's bytes, even if it isn't checked out yet.
    pub fn loader(&self, img: &ImageRef, src: &Source) -> Load {
        let path = self.resolve(img, src);
        match src {
            Source::Git(_) if !path.exists() => Load::Git {
                repo: self.source_root(&img.source, src),
                path: img.path.clone(),
            },
            _ => Load::File(path),
        }
    }

    /// Bring one source up to date. Respects pins in `lock` unless `update`.
    // R101: `&mut Lock` is an exclusive borrow: we may change the lock, and
    // nobody else can touch it while we hold it. `&Source` is a shared
    // (read-only) borrow. The compiler enforces both, at compile time.
    // R101: `&[&str]` is a "slice": a borrowed view of some list, whatever owns it.
    pub fn sync(
        &self,
        name: &str,
        src: &Source,
        lock: &mut Lock,
        update: bool,
        wanted: &[&str],
    ) -> Result<String> {
        let root = self.source_root(name, src);
        match src {
            Source::Dir(_) => {
                ensure!(root.is_dir(), "{} is not a directory", root.display());
                Ok("local".into())
            }
            Source::Urls(u) => {
                fs::create_dir_all(&root)?;
                let mut fetched = 0;
                for url in &u.urls {
                    let file = root.join(url_filename(url)?);
                    if update || !file.exists() {
                        download(url, &file)?;
                        fetched += 1;
                    }
                }
                Ok(format!(
                    "{fetched} downloaded, {} cached",
                    u.urls.len() - fetched
                ))
            }
            Source::Git(g) => {
                let pinned = lock.commits.get(name).cloned();
                let commit = sync_git(&root, g, pinned.as_deref(), update, wanted)?;
                let msg = match &pinned {
                    Some(old) if *old != commit => format!("{} -> {}", short(old), short(&commit)),
                    _ => short(&commit).to_string(),
                };
                let msg = format!("{msg}, {} image(s) checked out", wanted.len());
                lock.commits.insert(name.to_string(), commit);
                Ok(msg)
            }
        }
    }

    /// Every image in a source, as paths relative to the source root.
    pub fn list(&self, name: &str, src: &Source) -> Result<Vec<String>> {
        Ok(self
            .listing(name, src)?
            .into_iter()
            .map(|(p, _)| p)
            .collect())
    }

    /// Every image with a content id: `git:<blob id>` for git, which names
    /// the bytes themselves (identical files share it, across repos too, and
    /// we get it without downloading anything); for files, the path, size
    /// and modification time, which change whenever the file does.
    pub fn listing(&self, name: &str, src: &Source) -> Result<Vec<(String, String)>> {
        let root = self.source_root(name, src);
        ensure!(
            root.exists(),
            "source {name:?} isn't fetched yet; run `wpal sync`"
        );
        let mut out = Vec::new();
        // R101: `if let` is a one-armed `match`.
        if let Source::Git(g) = src {
            // Only trees are fetched, so list from git, not from disk.
            // Each entry is "<mode> blob <id>\t<path>".
            let mut args = vec!["ls-tree", "-r", "-z", "HEAD", "--"];
            args.extend(g.paths.iter().map(|p| p.trim_matches('/')));
            out = git(&root, &args)?
                .split('\0')
                .filter_map(|entry| {
                    let (meta, path) = entry.split_once('\t')?;
                    let id = meta.rsplit(' ').next()?;
                    is_image(Path::new(path)).then(|| (path.to_string(), format!("git:{id}")))
                })
                .collect();
        } else {
            let mut paths = Vec::new();
            walk(&root, &root, &mut paths)?;
            for rel in paths {
                let meta = fs::metadata(root.join(&rel))?;
                let modified = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_nanos());
                let id = format!("file:{name}:{rel}:{}:{modified}", meta.len());
                out.push((rel, id));
            }
        }
        out.sort();
        Ok(out)
    }
}

/// Which of these git blob ids aren't downloaded yet. Asks git with lazy
/// fetching off, so the question itself never downloads anything.
pub fn missing_blobs(repo: &Path, ids: &[&str]) -> Result<HashSet<String>> {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["cat-file", "--batch-check"])
        .env("GIT_NO_LAZY_FETCH", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("running git")?;
    // R101: write stdin from another thread, or a big list deadlocks: git
    // fills its stdout pipe while we're still blocked writing to its stdin.
    let mut stdin = child.stdin.take().context("git stdin")?;
    let input: String = ids.iter().map(|id| format!("{id}\n")).collect();
    let writer = std::thread::spawn(move || stdin.write_all(input.as_bytes()));
    let out = child.wait_with_output()?;
    writer
        .join()
        .map_err(|_| anyhow::anyhow!("writer thread panicked"))??;
    // Each line is "<id> blob <size>" or "<id> missing".
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.strip_suffix(" missing"))
        .map(String::from)
        .collect())
}

/// Download these blobs in batches, the way git itself fills in a partial
/// clone. `progress` hears how many are done.
pub fn fetch_blobs(repo: &Path, ids: &[&str], mut progress: impl FnMut(usize)) -> Result<()> {
    let mut done = 0;
    for batch in ids.chunks(100) {
        let mut args = vec![
            "-c",
            "fetch.negotiationAlgorithm=noop",
            "fetch",
            "-q",
            "--no-tags",
            "--no-write-fetch-head",
            "--filter=blob:none",
            "origin",
        ];
        args.extend(batch);
        git(repo, &args)?;
        done += batch.len();
        progress(done);
    }
    Ok(())
}

/// Owned instructions for reading an image. Owned (no borrows) so it can be
/// sent to another thread.
// R101: a type with only owned data is automatically `Send`: safe to move to
// another thread. The compiler checks this for every value you send.
#[derive(Debug, Clone)]
pub enum Load {
    File(PathBuf),
    Git { repo: PathBuf, path: String },
}

impl Load {
    pub fn read(&self) -> Result<Vec<u8>> {
        match self {
            Load::File(p) => fs::read(p).with_context(|| format!("reading {}", p.display())),
            // Fetches just this blob (partial clone), without checking it out.
            Load::Git { repo, path } => {
                git_bytes(repo, &["cat-file", "blob", &format!("HEAD:{path}")])
            }
        }
    }
}

// R101: `Option<&str>` borrowed from the caller: no copy of the commit string.
fn sync_git(
    dir: &Path,
    g: &GitSource,
    pinned: Option<&str>,
    update: bool,
    wanted: &[&str],
) -> Result<String> {
    if !dir.join(".git").exists() {
        fs::create_dir_all(dir)?;
        git(dir, &["init", "-q"])?;
        git(dir, &["remote", "add", "origin", "--", &g.git])?;
        // Partial clone: fetch trees now, image blobs only when checked out.
        git(dir, &["config", "remote.origin.promisor", "true"])?;
        git(
            dir,
            &["config", "remote.origin.partialclonefilter", "blob:none"],
        )?;
    }

    // Check out only the exact files sets use; the rest stay as names only.
    // Patterns are gitignore-style, so escape glob characters in file names.
    let patterns: Vec<String> = if wanted.is_empty() {
        vec!["/.wpal-nothing".into()]
    } else {
        wanted
            .iter()
            .map(|p| format!("/{}", escape_glob(p)))
            .collect()
    };
    let mut args = vec!["sparse-checkout", "set", "--no-cone", "--"];
    // R101: `extend` + `map` borrows each String as &str; nothing is copied.
    args.extend(patterns.iter().map(String::as_str));
    git(dir, &args)?;

    let head = git(dir, &["rev-parse", "-q", "--verify", "HEAD"]).ok();
    let target = match (update, pinned) {
        // Already at the pinned commit: no network needed.
        (false, Some(pin)) if head.as_deref() == Some(pin) => return Ok(pin.to_string()),
        (false, Some(pin)) => pin.to_string(),
        _ => g.rev.clone().unwrap_or_else(|| "HEAD".into()),
    };
    git(
        dir,
        &["fetch", "-q", "--depth", "1", "origin", "--", &target],
    )?;
    git(
        dir,
        &[
            "-c",
            "advice.detachedHead=false",
            "checkout",
            "-q",
            "--detach",
            "FETCH_HEAD",
        ],
    )?;
    git(dir, &["rev-parse", "HEAD"])
}

/// Run git in `dir`, returning trimmed stdout or an error with its stderr.
fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = git_bytes(dir, args)?;
    Ok(String::from_utf8_lossy(&out).trim().to_string())
}

fn git_bytes(dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .context("running git (is it installed?)")?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(out.stdout)
}

fn download(url: &str, dest: &Path) -> Result<()> {
    let tmp = dest.with_extension("part");
    let status = Command::new("curl")
        .args([
            "-fsSL",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--max-filesize",
            "200M",
            "-o",
        ])
        .arg(&tmp)
        .arg("--url")
        .arg(url)
        .status()
        .context("running curl (is it installed?)")?;
    if !status.success() {
        let _ = fs::remove_file(&tmp);
        bail!("download failed: {url}");
    }
    // Rename is atomic: a half-finished download never looks complete.
    fs::rename(&tmp, dest)?;
    Ok(())
}

/// `https://x/y/foo.png?w=1` -> `foo.png`
fn url_filename(url: &str) -> Result<&str> {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let name = path.rsplit('/').next().unwrap_or("");
    ensure!(
        !name.is_empty() && name != ".." && name != ".",
        "can't name a file from {url}"
    );
    Ok(name)
}

/// Recursively collect image files under `dir`, relative to `root`.
// R101: recursion with an `&mut Vec` accumulator: one Vec, many borrowers in
// turn, never at the same time.
fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue; // skips .git and other hidden things
        }
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            walk(root, &path, out)?;
        } else if is_image(&path) {
            let rel = path.strip_prefix(root)?;
            // Forward slashes everywhere, so refs look the same on Windows.
            let parts: Vec<_> = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect();
            out.push(parts.join("/"));
        }
    }
    Ok(())
}

pub fn is_image(path: &Path) -> bool {
    // R101: `Option` chains: each step may produce "nothing", and `is_some_and`
    // answers false if any step did.
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| IMAGE_EXTS.contains(&e.to_ascii_lowercase().as_str()))
}

pub fn sha256_file(path: &Path) -> Result<String> {
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    Ok(sha256_hex(&bytes))
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for b in digest.iter() {
        // R101: writing into a String with `write!` never fails, so `unwrap`
        // is fine here. Elsewhere `unwrap` means "crash if wrong": use sparingly.
        write!(hex, "{b:02x}").unwrap();
    }
    hex
}

fn escape_glob(p: &str) -> String {
    let mut out = String::with_capacity(p.len());
    for c in p.chars() {
        if matches!(c, '*' | '?' | '[' | ']' | '\\' | '!' | '#') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn short(commit: &str) -> &str {
    &commit[..commit.len().min(10)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_names() {
        assert_eq!(
            url_filename("https://a.b/c/foo.png?x=1").unwrap(),
            "foo.png"
        );
        assert!(url_filename("https://a.b/c/").is_err());
    }

    #[test]
    fn known_sha256() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
