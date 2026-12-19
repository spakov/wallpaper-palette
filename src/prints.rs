//! Fingerprints of images we've looked at, so browse can tell when two
//! images are the same picture (see `imaging::fingerprint`).
//!
//! Kept in the cache dir as `prints.tsv`, one "content id, hex, WxH" line
//! (the hex is the shade pattern, then the average color)
//! per image. Keyed by content id (`sources::Cache::listing`), never by name, so
//! an entry can't go stale: changed bytes get a new id. Losing it is harmless;
//! browse fills it in again as you look around.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::imaging::Print;

#[derive(Default)]
pub struct Prints {
    /// Content id -> (fingerprint, pixel size).
    map: HashMap<String, (Print, (u32, u32))>,
    path: PathBuf,
    dirty: bool,
}

impl Prints {
    pub fn load(cache_root: &Path) -> Self {
        let path = cache_root.join("prints.tsv");
        let text = fs::read_to_string(&path).unwrap_or_default();
        // R101: `filter_map` + `?` inside the closure: any line that doesn't
        // parse is skipped instead of failing the whole file.
        let map = text
            .lines()
            .filter_map(|line| {
                let mut cols = line.split('\t');
                let (id, hex, dims) = (cols.next()?, cols.next()?, cols.next()?);
                let (w, h) = dims.split_once('x')?;
                let dims = (w.parse().ok()?, h.parse().ok()?);
                Some((id.to_string(), (from_hex(hex)?, dims)))
            })
            .collect();
        Prints {
            map,
            path,
            dirty: false,
        }
    }

    pub fn get(&self, id: &str) -> Option<&Print> {
        self.map.get(id).map(|(p, _)| p)
    }

    pub fn dims(&self, id: &str) -> Option<(u32, u32)> {
        self.map.get(id).map(|&(_, d)| d)
    }

    pub fn has(&self, id: &str) -> bool {
        self.map.contains_key(id)
    }

    pub fn insert(&mut self, id: String, print: Print, dims: (u32, u32)) {
        // R101: `insert` returns the old value, if any; `!=` on an `Option`
        // compares what's inside, so re-learning the same print isn't a change.
        if self.map.insert(id, (print, dims)) != Some((print, dims)) {
            self.dirty = true;
        }
    }

    pub fn save(&mut self) -> Result<()> {
        if !self.dirty {
            return Ok(());
        }
        let mut ids: Vec<_> = self.map.keys().collect();
        ids.sort(); // stable file, readable diffs
        let mut text = String::new();
        for id in ids {
            let (print, (w, h)) = &self.map[id];
            writeln!(text, "{id}\t{}\t{w}x{h}", to_hex(print))?;
        }
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir)?;
        }
        let tmp = self.path.with_extension("tsv.tmp");
        fs::write(&tmp, text)?;
        fs::rename(&tmp, &self.path)?;
        self.dirty = false;
        Ok(())
    }
}

fn to_hex(p: &Print) -> String {
    let mut s = String::with_capacity(Print::LEN * 2);
    for b in p.to_bytes() {
        // Writing into a String can't fail.
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// Lines from before prints had a color are the wrong length: skipped, so
/// browse takes those prints again.
fn from_hex(s: &str) -> Option<Print> {
    let mut out = [0; Print::LEN];
    if s.len() != out.len() * 2 {
        return None;
    }
    for (i, b) in out.iter_mut().enumerate() {
        // `get` instead of indexing: a stray multi-byte character would make
        // `&s[a..b]` panic; `get` just says None.
        *b = u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(Print::from_bytes(&out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_skips_junk() {
        let dir = std::env::temp_dir().join(format!("wpal-prints-{}", std::process::id()));
        let mut p = Prints::load(&dir);
        let mut print = Print {
            shade: [0; 256],
            color: [1, 2, 3],
        };
        print.shade[0] = 0xab;
        print.shade[255] = 7;
        p.insert("git:abc".into(), print, (3440, 1440));
        p.save().unwrap();
        fs::write(
            dir.join("prints.tsv"),
            fs::read_to_string(dir.join("prints.tsv")).unwrap() + "junk\nx\tzz\n",
        )
        .unwrap();
        let back = Prints::load(&dir);
        assert_eq!(back.get("git:abc"), Some(&print));
        assert_eq!(back.dims("git:abc"), Some((3440, 1440)));
        assert_eq!(back.map.len(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }
}
