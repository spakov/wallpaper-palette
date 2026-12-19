//! KDE Plasma backend for `wpal apply`.
//!
//! Plasma runs JavaScript sent over D-Bus (`evaluateScript`), which can set
//! each screen's wallpaper. `kscreen-doctor -j` tells us which screen is which
//! output (DP-2, HDMI-A-2). We match them up by position.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::applied::Applied;
use crate::manifest::{ApplyOptions, Display, Order};

pub struct Kde {
    qdbus: &'static str,
}

/// One desktop's wallpaper.
pub enum Showing {
    Image(PathBuf),
    /// A slideshow's folders.
    Slides(Vec<PathBuf>),
}

impl Kde {
    /// Some(Kde) if we're in a Plasma session with a qdbus tool around.
    pub fn detect() -> Option<Kde> {
        let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
        if !desktop.split(':').any(|d| d.eq_ignore_ascii_case("KDE")) {
            return None;
        }
        // R101: `into_iter().find()` over an array literal: the first tool
        // that runs wins. Distros name it differently.
        let qdbus = ["qdbus6", "qdbus-qt6", "qdbus"].into_iter().find(|q| {
            Command::new(q)
                .arg("--version")
                .output()
                .is_ok_and(|o| o.status.success())
        })?;
        Some(Kde { qdbus })
    }

    fn script(&self, js: &str) -> Result<String> {
        let out = Command::new(self.qdbus)
            .args([
                "org.kde.plasmashell",
                "/PlasmaShell",
                "org.kde.PlasmaShell.evaluateScript",
                js,
            ])
            .output()
            .context("running qdbus")?;
        if !out.status.success() {
            bail!(
                "plasmashell script failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn desktops(&self) -> Result<Vec<Desktop>> {
        let out = self.script(READ_DESKTOPS)?;
        serde_json::from_str(out.trim()).context("reading Plasma's desktops")
    }

    /// What each desktop's wallpaper shows right now. Only reads.
    pub fn showing(&self) -> Result<Vec<Showing>> {
        let shown = self.desktops()?.into_iter().filter_map(|d| {
            match d.plugin.as_str() {
                "org.kde.image" => d.config.get("Image").map(|u| Showing::Image(url_path(u))),
                // Plasma doesn't record which slide is up, only the folders.
                "org.kde.slideshow" => {
                    let paths = d.config.get("SlidePaths")?;
                    let dirs = paths.split(',').filter(|p| !p.is_empty()).map(url_path);
                    Some(Showing::Slides(dirs.collect()))
                }
                _ => None, // a color, a plugin we don't know
            }
        });
        Ok(shown.collect())
    }

    /// Point each display's screen at its applied folder. Returns the displays
    /// it actually set (others were skipped, e.g. a screen that's off).
    /// `restore_file` gets the current wallpapers first, once, for `--restore`.
    pub fn apply(
        &self,
        displays: &BTreeMap<String, Display>,
        applied: &BTreeMap<String, Applied>,
        opts: &ApplyOptions,
        restore_file: &Path,
    ) -> Result<BTreeSet<String>> {
        let outputs = outputs()?;
        let desktops = self.desktops()?;

        if !restore_file.exists() {
            if let Some(dir) = restore_file.parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(restore_file, serde_json::to_string_pretty(&desktops)?)?;
        }

        let mut used = BTreeSet::new();
        let mut js = String::from("var ds = desktops();\n");
        for (name, a) in applied {
            let Some(output) = find_output(name, &displays[name], &outputs)? else {
                continue;
            };
            let ids: Vec<u32> = desktops
                .iter()
                .filter(|d| (d.x, d.y) == (output.pos.x, output.pos.y))
                .map(|d| d.id)
                .collect();
            if ids.is_empty() {
                say!(
                    "{name:<8} skipped: Plasma has no desktop on {}",
                    output.name
                );
                continue;
            }
            js += &set_wallpaper(&ids, a, opts);
            used.insert(name.clone());
            match a.files.len() {
                1 => say!("{name:<8} {} -> picture", output.name),
                n => say!(
                    "{name:<8} {} -> slideshow of {n}, {}, every {}",
                    output.name,
                    if opts.order == Order::Random {
                        "random"
                    } else {
                        "in set order"
                    },
                    opts.interval
                ),
            }
        }
        if !used.is_empty() {
            self.script(&js)?;
        }
        Ok(used)
    }

    /// Put back the wallpapers saved before the first `apply`.
    pub fn restore(&self, restore_file: &Path) -> Result<bool> {
        let Ok(text) = std::fs::read_to_string(restore_file) else {
            return Ok(false);
        };
        let saved: Vec<Desktop> =
            serde_json::from_str(&text).context("reading saved wallpapers")?;
        let mut js = String::from("var ds = desktops();\n");
        for d in &saved {
            let mut body = format!(
                "d.wallpaperPlugin = {plugin};\nd.currentConfigGroup = [\"Wallpaper\", {plugin}, \"General\"];\n",
                plugin = lit(&d.plugin)
            );
            for (k, v) in &d.config {
                body += &format!("d.writeConfig({}, {});\n", lit(k), lit(v));
            }
            js += &for_desktops(&[d.id], &body);
        }
        self.script(&js)?;
        std::fs::remove_file(restore_file)?;
        Ok(true)
    }
}

/// A Plasma desktop (one per screen per activity) and its wallpaper settings.
#[derive(Debug, Serialize, Deserialize)]
struct Desktop {
    id: u32,
    x: i32,
    y: i32,
    plugin: String,
    config: BTreeMap<String, String>,
}

const READ_DESKTOPS: &str = r#"
var out = [];
var ds = desktops();
for (var i = 0; i < ds.length; i++) {
  var d = ds[i];
  d.currentConfigGroup = ["Wallpaper", d.wallpaperPlugin, "General"];
  var cfg = {};
  var keys = d.configKeys;
  for (var k = 0; k < keys.length; k++) cfg[keys[k]] = String(d.readConfig(keys[k]));
  var g = screenGeometry(d.screen);
  out.push({id: d.id, x: g.x, y: g.y, plugin: d.wallpaperPlugin, config: cfg});
}
print(JSON.stringify(out));
"#;

fn set_wallpaper(ids: &[u32], a: &Applied, opts: &ApplyOptions) -> String {
    // FillMode 2 = scale and crop: cover the screen, like `fit.rs` assumes.
    let body = if let [only] = a.files.as_slice() {
        format!(
            "d.wallpaperPlugin = \"org.kde.image\";\n\
             d.currentConfigGroup = [\"Wallpaper\", \"org.kde.image\", \"General\"];\n\
             d.writeConfig(\"Image\", {});\n\
             d.writeConfig(\"FillMode\", 2);\n",
            lit(&file_url(only))
        )
    } else {
        // SlideshowMode: 0 = Random, 1 = Alphabetical (our files are numbered
        // in set order). From Plasma's SortingMode enum.
        let mode = if opts.order == Order::Random { 0 } else { 1 };
        format!(
            "d.wallpaperPlugin = \"org.kde.slideshow\";\n\
             d.currentConfigGroup = [\"Wallpaper\", \"org.kde.slideshow\", \"General\"];\n\
             d.writeConfig(\"SlidePaths\", [{}]);\n\
             d.writeConfig(\"SlideInterval\", {});\n\
             d.writeConfig(\"SlideshowMode\", {mode});\n\
             d.writeConfig(\"FillMode\", 2);\n",
            lit(&a.dir.to_string_lossy()),
            opts.interval.0
        )
    };
    for_desktops(ids, &body)
}

fn for_desktops(ids: &[u32], body: &str) -> String {
    let ids: Vec<String> = ids.iter().map(u32::to_string).collect();
    format!(
        "for (var i = 0; i < ds.length; i++) {{\n  var d = ds[i];\n  if ([{}].indexOf(d.id) < 0) continue;\n{body}}}\n",
        ids.join(", ")
    )
}

/// A JavaScript string literal. JSON strings are valid JS, and serde_json
/// escapes quotes, backslashes and control characters, so a file name can
/// never break out of the string and run as code.
fn lit(s: &str) -> String {
    serde_json::to_string(s).expect("strings always serialize")
}

/// `file://` URL with anything unusual percent-encoded. A `#` or `?` in a
/// file name would otherwise be read as a URL fragment or query.
fn file_url(p: &Path) -> String {
    let mut url = String::from("file://");
    for b in p.to_string_lossy().bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => {
                url.push(b as char)
            }
            _ => url += &format!("%{b:02X}"),
        }
    }
    url
}

/// A path from Plasma's config: a `file://` URL (percent-decoded) or a
/// plain path, as `apply` writes for slideshows.
fn url_path(s: &str) -> PathBuf {
    let Some(rest) = s.strip_prefix("file://") else {
        return PathBuf::from(s);
    };
    let bytes = rest.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        // R101: `get(..)` + `and_then` instead of indexing: a stray `%` at the
        // end is kept as is instead of panicking.
        let hex = (bytes.get(i + 1..i + 3))
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match (bytes[i], hex) {
            (b'%', Some(b)) => {
                out.push(b);
                i += 3;
            }
            (b, _) => {
                out.push(b);
                i += 1;
            }
        }
    }
    PathBuf::from(String::from_utf8_lossy(&out).into_owned())
}

// --- outputs (kscreen-doctor) ---

#[derive(Debug, Deserialize)]
struct Screens {
    outputs: Vec<Output>,
}

#[derive(Debug, Deserialize)]
struct Output {
    name: String,
    enabled: bool,
    connected: bool,
    pos: Pos,
    /// Current mode size in physical pixels.
    size: Option<PxSize>,
    scale: f64,
}

#[derive(Debug, Deserialize)]
struct Pos {
    x: i32,
    y: i32,
}

#[derive(Debug, Deserialize)]
struct PxSize {
    width: u32,
    height: u32,
}

fn outputs() -> Result<Vec<Output>> {
    let out = Command::new("kscreen-doctor")
        .arg("-j")
        .output()
        .context("running kscreen-doctor")?;
    let screens: Screens =
        serde_json::from_slice(&out.stdout).context("reading kscreen-doctor's output")?;
    Ok(screens.outputs)
}

/// Which output a display means: by `output = "..."`, else by size (physical
/// or scaled). None, with a note, if it isn't connected or can't be told apart.
fn find_output<'a>(name: &str, d: &Display, outputs: &'a [Output]) -> Result<Option<&'a Output>> {
    let live = |o: &&Output| o.enabled && o.connected;
    if let Some(want) = &d.output {
        return Ok(match outputs.iter().find(|o| o.name == *want) {
            Some(o) if live(&o) => Some(o),
            Some(_) => {
                say!("{name:<8} skipped: {want} is off or disconnected");
                None
            }
            None => {
                let names: Vec<&str> = outputs.iter().map(|o| o.name.as_str()).collect();
                say!(
                    "{name:<8} skipped: no output {want} (have: {})",
                    names.join(", ")
                );
                None
            }
        });
    }
    let matches: Vec<&Output> = outputs
        .iter()
        .filter(live)
        .filter(|o| {
            o.size.as_ref().is_some_and(|s| {
                let (w, h) = (d.size.w, d.size.h);
                let logical = |v: u32| (f64::from(v) / o.scale).round() as u32;
                (s.width, s.height) == (w, h) || (logical(s.width), logical(s.height)) == (w, h)
            })
        })
        .collect();
    Ok(match matches.as_slice() {
        [one] => Some(one),
        [] => {
            say!(
                "{name:<8} skipped: no connected screen is {}; set `output = \"...\"`",
                d.size
            );
            None
        }
        _ => {
            say!(
                "{name:<8} skipped: several screens are {}; set `output = \"...\"`",
                d.size
            );
            None
        }
    })
}

/// Where `--restore` keeps the pre-wpal wallpapers.
pub fn restore_file() -> Option<PathBuf> {
    Some(
        dirs::state_dir()
            .or_else(dirs::data_dir)?
            .join("wallpaper-palette/kde-restore.json"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literals_cannot_escape() {
        assert_eq!(lit(r#"a"); evil(); ("#), r#""a\"); evil(); (""#);
        assert_eq!(lit("x\ny"), r#""x\ny""#);
    }

    #[test]
    fn urls_decode_back_to_paths() {
        let p = Path::new("/home/me/a b#1?%.png");
        assert_eq!(url_path(&file_url(p)), p);
        assert_eq!(url_path("/plain/dir"), Path::new("/plain/dir"));
        assert_eq!(url_path("file:///odd%"), Path::new("/odd%"));
    }

    #[test]
    fn urls_encode_odd_names() {
        assert_eq!(
            file_url(Path::new("/a b/c#1.png")),
            "file:///a%20b/c%231.png"
        );
    }
}
