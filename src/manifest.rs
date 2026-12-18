//! `palette.toml`: the file you edit. Sources, displays, sets.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

// R101: `#[derive(...)]` asks the compiler to write boilerplate for us.
// `Deserialize` comes from serde: it generates the TOML -> struct parser.
// `Debug` lets you print the value with `{:?}`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    // R101: `#[serde(default)]` means "missing in the file? use an empty map".
    #[serde(default)]
    pub sources: BTreeMap<String, Source>,
    #[serde(default)]
    pub displays: BTreeMap<String, Display>,
    #[serde(default)]
    pub sets: BTreeMap<String, BTreeMap<String, Vec<ImageRef>>>,
    #[serde(default)]
    pub export: ExportOptions,
    #[serde(default)]
    pub apply: ApplyOptions,
}

/// A screen: `main = "3440x1440"`, or `main = { size = "3440x1440", output = "DP-2" }`.
// R101: `#[serde(from = ...)]` parses into a helper type first, then converts
// with `From`. Callers only ever see the one tidy struct.
#[derive(Debug, Clone, Deserialize)]
#[serde(from = "DisplayDef")]
pub struct Display {
    pub size: Size,
    /// Output (connector) name like `DP-2`, for `wpal apply`. Optional: without
    /// it, the screen is found by size.
    pub output: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum DisplayDef {
    Short(Size),
    Full(DisplayFull),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DisplayFull {
    size: Size,
    output: Option<String>,
}

impl From<DisplayDef> for Display {
    fn from(d: DisplayDef) -> Self {
        match d {
            DisplayDef::Short(size) => Display { size, output: None },
            DisplayDef::Full(f) => Display {
                size: f.size,
                output: f.output,
            },
        }
    }
}

/// `[export]` in palette.toml.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExportOptions {
    #[serde(default)]
    pub names: crate::export::Naming,
}

/// `[apply]` in palette.toml.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ApplyOptions {
    /// How long each image stays up in a slideshow: "1d", "12h", "30m", "90s".
    pub interval: Interval,
    pub order: Order,
}

impl Default for ApplyOptions {
    fn default() -> Self {
        ApplyOptions {
            interval: Interval(86_400), // once a day: relaxed
            order: Order::Random,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Order {
    Random,
    /// Your set's order (J/K in browse).
    Set,
}

/// A duration in seconds, written like "1d" or "30m".
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Interval(pub u64);

impl FromStr for Interval {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let s = s.trim();
        // R101: `split_at` on a byte index; safe here because the suffix
        // letters are ASCII, so the index is always on a character boundary.
        let digits = s.trim_end_matches(|c: char| c.is_ascii_alphabetic());
        let (n, unit) = s.split_at(digits.len());
        let n: u64 = n
            .trim()
            .parse()
            .with_context(|| format!("interval {s:?} should look like 1d, 12h, 30m or 90s"))?;
        let mult = match unit {
            "" | "s" => 1,
            "m" => 60,
            "h" => 3_600,
            "d" => 86_400,
            _ => bail!("interval {s:?}: unit must be s, m, h or d"),
        };
        if n == 0 {
            bail!("interval must be more than zero");
        }
        Ok(Interval(n * mult))
    }
}

impl fmt::Display for Interval {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let s = self.0;
        match () {
            _ if s.is_multiple_of(86_400) => write!(f, "{}d", s / 86_400),
            _ if s.is_multiple_of(3_600) => write!(f, "{}h", s / 3_600),
            _ if s.is_multiple_of(60) => write!(f, "{}m", s / 60),
            _ => write!(f, "{s}s"),
        }
    }
}

impl<'de> Deserialize<'de> for Interval {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

// R101: an `enum` in Rust is a "sum type": a value is exactly ONE of these
// variants, and each variant carries its own data. `untagged` tells serde to
// pick the variant by which keys are present (`git`, `dir` or `urls`).
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum Source {
    Git(GitSource),
    Dir(DirSource),
    Urls(UrlsSource),
}

// R101: `deny_unknown_fields` turns a typo like `path = [...]` into an error
// instead of a silently ignored key.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GitSource {
    pub git: String,
    // R101: `Option<T>` is "maybe a T". No null in Rust; absence is a type.
    pub rev: Option<String>,
    #[serde(default)]
    pub paths: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirSource {
    pub dir: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UrlsSource {
    pub urls: Vec<String>,
}

impl Source {
    pub fn kind(&self) -> &'static str {
        // R101: `match` must cover every variant. Add a variant to the enum and
        // the compiler points at every match you forgot to update.
        match self {
            Source::Git(_) => "git",
            Source::Dir(_) => "dir",
            Source::Urls(_) => "urls",
        }
    }
}

/// A display size like `3440x1440`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size {
    pub w: u32,
    pub h: u32,
}

// R101: traits are Rust's interfaces. Implementing `FromStr` gives us
// `"3440x1440".parse::<Size>()` for free.
impl FromStr for Size {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        // R101: `?` means "if this is an error, return it now; else unwrap".
        // `.context()` wraps the error with a human message on the way out.
        let (w, h) = s
            .split_once('x')
            .with_context(|| format!("size {s:?} should look like 1920x1080"))?;
        Ok(Size {
            w: w.trim().parse().context("bad width")?,
            h: h.trim().parse().context("bad height")?,
        })
    }
}

impl fmt::Display for Size {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}x{}", self.w, self.h)
    }
}

// R101: serde doesn't know about our `FromStr`, so we bridge it by hand:
// "deserialize a String, then parse it". Same trick for `ImageRef` below.
impl<'de> Deserialize<'de> for Size {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

/// `source:path/inside/source.png`
// R101: `Ord` lets it live in a BTreeMap/BTreeSet (sorted, deterministic).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ImageRef {
    pub source: String,
    pub path: String,
}

impl FromStr for ImageRef {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.split_once(':') {
            Some((src, path)) if !src.is_empty() && !path.is_empty() => {
                if path.split(['/', '\\']).any(|part| part == "..") {
                    bail!("image {s:?} must not contain '..'");
                }
                Ok(ImageRef {
                    source: src.to_string(),
                    path: path.trim_start_matches('/').to_string(),
                })
            }
            // R101: `_` is the catch-all arm.
            _ => bail!("image {s:?} should look like source:path/to/file.png"),
        }
    }
}

impl fmt::Display for ImageRef {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}:{}", self.source, self.path)
    }
}

impl<'de> Deserialize<'de> for ImageRef {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

/// A set key split into its name and `#tags`.
pub struct SetKey<'a> {
    pub name: String,
    pub tags: Vec<&'a str>,
}

// R101: the `'a` is a lifetime. It says "the `&str` tags borrow from `key`",
// so the compiler won't let a SetKey outlive the string it points into.
// Borrowing instead of copying is free, and the compiler proves it's safe.
pub fn parse_set_key(key: &str) -> SetKey<'_> {
    let mut name = Vec::new();
    let mut tags = Vec::new();
    for word in key.split_whitespace() {
        match word.strip_prefix('#') {
            Some(tag) if !tag.is_empty() => tags.push(tag),
            _ => name.push(word),
        }
    }
    SetKey {
        name: name.join(" "),
        tags,
    }
}

impl Manifest {
    pub fn load(path: &Path) -> Result<Self> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("parsing {}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Self> {
        let m: Manifest = toml::from_str(text)?;
        m.validate()?;
        Ok(m)
    }

    /// Check cross-references serde can't: sets naming unknown displays/sources.
    fn validate(&self) -> Result<()> {
        for (key, displays) in &self.sets {
            for (display, images) in displays {
                if !self.displays.contains_key(display) {
                    bail!("set {key:?} uses unknown display {display:?}");
                }
                for img in images {
                    if !self.sources.contains_key(&img.source) {
                        bail!("set {key:?} uses unknown source in {img}");
                    }
                }
            }
        }
        Ok(())
    }

    /// Find a set by its name (tags optional), case-insensitive.
    pub fn find_set(&self, query: &str) -> Result<(&String, &BTreeMap<String, Vec<ImageRef>>)> {
        let want = parse_set_key(query).name.to_lowercase();
        // R101: iterators chain like shell pipes and compile down to plain loops.
        let hits: Vec<_> = self
            .sets
            .iter()
            .filter(|(k, _)| parse_set_key(k).name.to_lowercase() == want)
            .collect();
        match hits.as_slice() {
            [one] => Ok(*one),
            [] => bail!("no set named {query:?} (try `wpal sets`)"),
            _ => bail!("{query:?} matches several sets; be more specific"),
        }
    }

    /// Every image any set references, deduplicated and sorted.
    pub fn referenced_images(&self) -> std::collections::BTreeSet<&ImageRef> {
        self.sets
            .values()
            .flat_map(|d| d.values())
            .flatten()
            .collect()
    }
}

/// Expand a leading `~` to the home directory.
pub fn expand_home(p: &str) -> PathBuf {
    match p.strip_prefix("~") {
        Some(rest) => {
            let home = dirs::home_dir().unwrap_or_default();
            home.join(rest.trim_start_matches(['/', '\\']))
        }
        None => PathBuf::from(p),
    }
}

// R101: tests live right next to the code. `cargo test` runs them.
// `#[cfg(test)]` means this module only exists in test builds.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_key_splits_name_and_tags() {
        let k = parse_set_key("Catppuccin Mocha #work #dark");
        assert_eq!(k.name, "Catppuccin Mocha");
        assert_eq!(k.tags, ["work", "dark"]);
    }

    #[test]
    fn size_parses() {
        assert_eq!(
            "3440x1440".parse::<Size>().unwrap(),
            Size { w: 3440, h: 1440 }
        );
        assert!("wide".parse::<Size>().is_err());
    }

    #[test]
    fn displays_short_and_full() {
        let m = Manifest::parse(
            "[displays]\nmain = \"3440x1440\"\ntv = { size = \"3840x2160\", output = \"HDMI-A-2\" }\n",
        )
        .unwrap();
        assert_eq!(m.displays["main"].size, Size { w: 3440, h: 1440 });
        assert_eq!(m.displays["tv"].output.as_deref(), Some("HDMI-A-2"));
        assert!(Manifest::parse("[displays]\nx = { size = \"1x1\", outptu = \"a\" }").is_err());
    }

    #[test]
    fn intervals() {
        assert_eq!("1d".parse::<Interval>().unwrap(), Interval(86_400));
        assert_eq!("90".parse::<Interval>().unwrap(), Interval(90));
        assert_eq!(Interval(1_800).to_string(), "30m");
        assert!("1w".parse::<Interval>().is_err());
        assert!("0m".parse::<Interval>().is_err());
    }

    #[test]
    fn image_ref_rejects_traversal() {
        assert!("cat:a/b.png".parse::<ImageRef>().is_ok());
        assert!("cat:../../etc/passwd".parse::<ImageRef>().is_err());
        assert!("nocolon".parse::<ImageRef>().is_err());
    }
}
