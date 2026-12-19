//! `palette.toml`: the file you edit. Sources, displays, sets.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::crop::{Anchor, Layout};

// R101: `#[derive(...)]` asks the compiler to write boilerplate for us.
// `Deserialize` comes from serde: it generates the TOML -> struct parser.
// `Debug` lets you print the value with `{:?}`.
// R101: `try_from` = parse the file into `RawManifest` (exactly what's
// written), then convert with `TryFrom`, which also validates. Code that
// uses a Manifest never sees the raw, unchecked form.
#[derive(Debug, Deserialize)]
#[serde(try_from = "RawManifest")]
pub struct Manifest {
    pub sources: BTreeMap<String, Source>,
    pub displays: BTreeMap<String, Display>,
    /// set -> display -> images, in order.
    pub sets: BTreeMap<String, BTreeMap<String, Vec<ImageRef>>>,
    /// Crop anchors, from `[crops]`: (display, image). Metadata about an
    /// image, so they outlive its membership in any set.
    pub anchors: BTreeMap<(String, ImageRef), Anchor>,
    pub export: ExportOptions,
    pub apply: ApplyOptions,
    /// Images you never want to see: browse, `ls` and `dupes` skip them.
    pub hidden: BTreeSet<ImageRef>,
}

/// `[hidden]`: `images = ["src:path", ...]`. A table, so it can grow other
/// ways to hide (patterns, say) without breaking existing files.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawHidden {
    #[serde(default)]
    images: Vec<ImageRef>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawManifest {
    // R101: `#[serde(default)]` means "missing in the file? use an empty map".
    #[serde(default)]
    sources: BTreeMap<String, Source>,
    #[serde(default)]
    displays: BTreeMap<String, Display>,
    #[serde(default)]
    sets: BTreeMap<String, BTreeMap<String, Vec<RawEntry>>>,
    #[serde(default)]
    export: ExportOptions,
    #[serde(default)]
    apply: ApplyOptions,
    /// `[crops."src:path"]` then `display = [x, y]`.
    #[serde(default)]
    crops: BTreeMap<ImageRef, BTreeMap<String, [f64; 2]>>,
    #[serde(default)]
    hidden: RawHidden,
}

/// A set entry: `"src:path"`. Also read: `{ image = "src:path", anchor = [x, y] }`,
/// an older way to store a crop (moved to `[crops]` on the next edit).
#[derive(Deserialize)]
#[serde(untagged)]
enum RawEntry {
    Plain(ImageRef),
    Full(EntryFull),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EntryFull {
    image: ImageRef,
    anchor: Option<[f64; 2]>,
}

impl TryFrom<RawManifest> for Manifest {
    type Error = anyhow::Error;

    fn try_from(raw: RawManifest) -> Result<Self> {
        let mut displays = raw.displays;
        // A span's size is its screens side by side, plus the gaps.
        let spans: Vec<(String, Vec<String>, u32)> = displays
            .iter()
            .filter(|(_, d)| !d.span.is_empty())
            .map(|(n, d)| (n.clone(), d.span.clone(), d.gap))
            .collect();
        for (name, members, gap) in spans {
            let mut sizes = Vec::new();
            for m in &members {
                match displays.get(m) {
                    None => bail!("span {name:?} uses unknown display {m:?}"),
                    Some(d) if !d.span.is_empty() => {
                        bail!("span {name:?} can't contain span {m:?}")
                    }
                    Some(d) => sizes.push(d.size),
                }
            }
            if members.len() < 2 {
                bail!("span {name:?} needs at least two displays");
            }
            let size = Layout::row(&sizes, gap).canvas;
            displays.get_mut(&name).expect("listed above").size = size;
        }

        let mut sets = BTreeMap::new();
        let mut anchors = BTreeMap::new();
        let check = |img: &ImageRef, x: f64, y: f64| {
            if (0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y) {
                Ok(Anchor { x, y })
            } else {
                bail!("crop for {img} must be between 0 and 1")
            }
        };
        for (img, by_display) in raw.crops {
            for (display, [x, y]) in by_display {
                if !displays.contains_key(&display) {
                    bail!("crop for {img} uses unknown display {display:?}");
                }
                anchors.insert((display, img.clone()), check(&img, x, y)?);
            }
        }
        for (key, by_display) in raw.sets {
            let mut out = BTreeMap::new();
            for (display, entries) in by_display {
                let mut images = Vec::new();
                for e in entries {
                    match e {
                        RawEntry::Plain(img) => images.push(img),
                        RawEntry::Full(f) => {
                            if let Some([x, y]) = f.anchor {
                                // `[crops]` wins over the older inline form.
                                anchors
                                    .entry((display.clone(), f.image.clone()))
                                    .or_insert(check(&f.image, x, y)?);
                            }
                            images.push(f.image);
                        }
                    }
                }
                out.insert(display, images);
            }
            sets.insert(key, out);
        }

        let m = Manifest {
            hidden: raw.hidden.images.into_iter().collect(),
            sources: raw.sources,
            displays,
            sets,
            anchors,
            export: raw.export,
            apply: raw.apply,
        };
        m.validate()?;
        Ok(m)
    }
}

/// A screen: `main = "3440x1440"`, or `main = { size = "3440x1440", output = "DP-2" }`.
/// Or a span of screens showing one image: `desk = { span = ["left", "right"], gap = 40 }`.
// R101: `#[serde(from = ...)]` parses into a helper type first, then converts
// with `From`. Callers only ever see the one tidy struct.
#[derive(Debug, Clone, Deserialize)]
#[serde(try_from = "DisplayDef")]
pub struct Display {
    pub size: Size,
    /// Output (connector) name like `DP-2`, for `wpal apply`. Optional: without
    /// it, the screen is found by size.
    pub output: Option<String>,
    /// For a span: the displays it covers, left to right. Empty otherwise.
    pub span: Vec<String>,
    /// For a span: pixels hidden behind the bezels between screens.
    pub gap: u32,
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
    size: Option<Size>,
    output: Option<String>,
    span: Option<Vec<String>>,
    gap: Option<u32>,
}

// R101: `TryFrom` is `From` that can fail. serde calls it for us
// (`#[serde(try_from)]` above) and turns the error into a parse error.
impl TryFrom<DisplayDef> for Display {
    type Error = anyhow::Error;

    fn try_from(d: DisplayDef) -> Result<Self> {
        Ok(match d {
            DisplayDef::Short(size) => Display {
                size,
                output: None,
                span: Vec::new(),
                gap: 0,
            },
            DisplayDef::Full(f) => match (f.size, f.span) {
                (Some(size), None) => {
                    if f.gap.is_some() {
                        bail!("`gap` only makes sense in a span");
                    }
                    Display {
                        size,
                        output: f.output,
                        span: Vec::new(),
                        gap: 0,
                    }
                }
                (None, Some(span)) => {
                    if f.output.is_some() {
                        bail!("a span has no `output`; set it on each display it covers");
                    }
                    Display {
                        size: Size { w: 0, h: 0 }, // filled in once all displays are read
                        output: None,
                        span,
                        gap: f.gap.unwrap_or(0),
                    }
                }
                (Some(_), Some(_)) => bail!("a display has either `size` or `span`, not both"),
                (None, None) => bail!("a display needs `size` (or `span`)"),
            },
        })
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
        // Validation happens inside, in `TryFrom<RawManifest>`.
        Ok(toml::from_str(text)?)
    }

    /// Check cross-references serde can't: sets naming unknown displays/sources.
    fn validate(&self) -> Result<()> {
        for (key, displays) in &self.sets {
            for (display, images) in displays {
                let Some(d) = self.displays.get(display) else {
                    bail!("set {key:?} uses unknown display {display:?}");
                };
                // A screen can't show a span's slice and its own image at once.
                if let Some(m) = d.span.iter().find(|m| displays.contains_key(*m)) {
                    bail!("set {key:?} uses both span {display:?} and its display {m:?}");
                }
                for img in images {
                    if !self.sources.contains_key(&img.source) {
                        bail!("set {key:?} uses unknown source in {img}");
                    }
                }
            }
        }
        if let Some(img) = self
            .hidden
            .iter()
            .find(|i| !self.sources.contains_key(&i.source))
        {
            bail!("[hidden] uses unknown source in {img}");
        }
        Ok(())
    }

    /// How a display's screens sit on its canvas (one screen, or a span).
    pub fn layout(&self, display: &str) -> Layout {
        let d = &self.displays[display];
        if d.span.is_empty() {
            Layout::single(d.size)
        } else {
            let sizes: Vec<Size> = d.span.iter().map(|m| self.displays[m].size).collect();
            Layout::row(&sizes, d.gap)
        }
    }

    /// The real screens a display covers: itself, or a span's members.
    pub fn screens<'a>(&'a self, display: &'a str) -> Vec<&'a str> {
        let span = &self.displays[display].span;
        if span.is_empty() {
            vec![display]
        } else {
            span.iter().map(String::as_str).collect()
        }
    }

    /// The crop anchor for an image on a display (center if unset).
    pub fn anchor(&self, display: &str, img: &ImageRef) -> Anchor {
        // R101: a tuple key means building an owned tuple to look up. Fine
        // for a small map; a big one might use a nested map instead.
        self.anchors
            .get(&(display.to_string(), img.clone()))
            .copied()
            .unwrap_or_default()
    }

    /// Find a set by its name (tags optional), case-insensitive.
    /// Find a set by name, narrowed by any tags given, case-insensitive:
    /// "catppuccin mocha #home" picks "Catppuccin Mocha #home #dark" over
    /// "Catppuccin Mocha #work #dark". Tags can come in any order.
    pub fn find_set(&self, query: &str) -> Result<(&String, &BTreeMap<String, Vec<ImageRef>>)> {
        let q = parse_set_key(query);
        let want = q.name.to_lowercase();
        // R101: iterators chain like shell pipes and compile down to plain loops.
        let hits: Vec<_> = self
            .sets
            .iter()
            .filter(|(k, _)| {
                let set = parse_set_key(k);
                // Just tags (`"#work"`) means any name.
                (want.is_empty() || set.name.to_lowercase() == want)
                    && q.tags
                        .iter()
                        .all(|t| set.tags.iter().any(|st| st.eq_ignore_ascii_case(t)))
            })
            .collect();
        match hits.as_slice() {
            [one] => Ok(*one),
            [] => bail!("no set matches {query:?} (try `wpal sets`)"),
            many => {
                let names: Vec<&str> = many.iter().map(|(k, _)| k.as_str()).collect();
                bail!(
                    "{query:?} matches {} sets; add a tag to pick one:\n  {}",
                    many.len(),
                    names.join("\n  ")
                )
            }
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
    fn spans_and_anchors() {
        let m = Manifest::parse(
            r#"
[sources]
s = { dir = "/x" }
[displays]
left = "1920x1200"
right = "1920x1200"
desk = { span = ["left", "right"], gap = 40 }
[sets.A]
desk = ["s:a.png", "s:b.png", { image = "s:c.png", anchor = [1, 1] }]
[crops."s:a.png"]
desk = [0.25, 0]
"#,
        )
        .unwrap();
        assert_eq!(m.displays["desk"].size, Size { w: 3880, h: 1200 });
        let a: ImageRef = "s:a.png".parse().unwrap();
        let b: ImageRef = "s:b.png".parse().unwrap();
        let c: ImageRef = "s:c.png".parse().unwrap();
        assert_eq!(m.anchor("desk", &a), Anchor { x: 0.25, y: 0.0 });
        assert!(m.anchor("desk", &b).is_center());
        assert!(m.anchor("left", &a).is_center());
        assert_eq!(m.anchor("desk", &c), Anchor { x: 1.0, y: 1.0 }); // older form
        assert_eq!(m.sets["A"]["desk"].len(), 3);
    }

    #[test]
    fn span_mistakes_are_errors() {
        let base = "[sources]\ns = { dir = \"/x\" }\n[displays]\nl = \"1x1\"\nr = \"1x1\"\n";
        let bad = [
            "d = { span = [\"l\", \"nope\"] }",
            "d = { span = [\"l\"] }",
            "d = { span = [\"l\", \"r\"], output = \"DP-1\" }",
            "d = { size = \"1x1\", span = [\"l\", \"r\"] }",
            "d = { span = [\"l\", \"r\"] }\n[sets.A]\nd = [\"s:a\"]\nl = [\"s:b\"]",
            "d = { span = [\"l\", \"r\"] }\n[sets.A]\nd = [{ image = \"s:a\", anchor = [2, 0] }]",
            "d = { span = [\"l\", \"r\"] }\n[crops.\"s:a\"]\nd = [0.5, 1.5]",
            "d = { span = [\"l\", \"r\"] }\n[crops.\"s:a\"]\nnope = [0.5, 0.5]",
        ];
        for b in bad {
            assert!(Manifest::parse(&format!("{base}{b}")).is_err(), "{b}");
        }
    }

    #[test]
    fn find_set_narrows_by_tags() {
        let m = Manifest::parse(
            r#"
[sets."Catppuccin Mocha #home #dark"]
[sets."Catppuccin Mocha #work #dark"]
[sets."Nord"]
"#,
        )
        .unwrap();
        let key = |q: &str| m.find_set(q).map(|(k, _)| k.clone());
        assert_eq!(
            key("catppuccin mocha #HOME").unwrap(),
            "Catppuccin Mocha #home #dark"
        );
        assert_eq!(
            key("Catppuccin Mocha #dark #work").unwrap(),
            "Catppuccin Mocha #work #dark"
        );
        assert_eq!(key("#work").unwrap(), "Catppuccin Mocha #work #dark");
        assert!(key("#dark").is_err(), "two sets have #dark");
        assert_eq!(key("nord").unwrap(), "Nord");
        let err = key("Catppuccin Mocha #dark").unwrap_err().to_string();
        assert!(
            err.contains("matches 2 sets") && err.contains("#work #dark"),
            "{err}"
        );
        assert!(key("Catppuccin Mocha #light").is_err());
        assert!(key("Catppuccin").is_err()); // names match whole, not by prefix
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
