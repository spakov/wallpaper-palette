//! Browse state kept between sessions: where you were, what you'd selected.
//!
//! One small file per palette.toml, in the platform's state directory
//! (`~/.local/state/wallpaper-palette/` on Linux). Losing it is harmless.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::sources::sha256_hex;

// R101: everything is stored by *name*, not by index. If you rename a set or
// remove an image, restoring just falls back instead of pointing at the
// wrong thing.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Saved {
    pub set: Option<String>,
    pub display: Option<String>,
    /// Image id (`source:path`) under the cursor.
    pub selected: Option<String>,
    /// First visible row of the list.
    pub offset: usize,
    pub source: Option<String>,
    pub filter: String,
    /// Column names: the focused one, the one the filter searches, and the
    /// mark column whose rows alone are shown.
    pub column: Option<String>,
    pub filter_column: Option<String>,
    pub marked: Option<String>,
    pub used_only: bool,
    /// Crop frames on every image (`o` once).
    pub overlay: bool,
    /// Every image as its screen shows it (`o` twice).
    pub as_shown: bool,
}

/// Where the state for this config lives. Keyed by the config's real path,
/// so a test config and your real one don't overwrite each other.
pub fn path_for(config: &Path) -> Option<PathBuf> {
    // R101: `or_else` tries a fallback only if the first is None. macOS and
    // Windows have no separate "state" dir, so they use the data dir.
    let dir = dirs::state_dir().or_else(dirs::data_dir)?;
    let real = fs::canonicalize(config).unwrap_or_else(|_| config.to_path_buf());
    let id = &sha256_hex(real.to_string_lossy().as_bytes())[..12];
    Some(
        dir.join("wallpaper-palette")
            .join(format!("browse-{id}.toml")),
    )
}

impl Saved {
    /// Missing or unreadable state just means "start fresh".
    pub fn load(path: &Path) -> Saved {
        fs::read_to_string(path)
            .ok()
            .and_then(|text| toml::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("toml.tmp");
        fs::write(&tmp, toml::to_string(self)?)?;
        fs::rename(&tmp, path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_tolerates_junk() {
        let s = Saved {
            set: Some("Nord #dark".into()),
            selected: Some("a:b.png".into()),
            offset: 12,
            ..Saved::default()
        };
        let back: Saved = toml::from_str(&toml::to_string(&s).unwrap()).unwrap();
        assert_eq!(back.set.as_deref(), Some("Nord #dark"));
        assert_eq!(back.offset, 12);
        // Unknown or missing keys are fine: old state files keep working.
        let old: Saved = toml::from_str("offset = 3\nsomething_else = 1").unwrap();
        assert_eq!(old.offset, 3);
    }
}
