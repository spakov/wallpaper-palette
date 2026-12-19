//! Edit palette.toml in place, keeping your comments and layout.
//!
//! `toml` (used by manifest.rs) turns TOML into structs and loses formatting.
//! `toml_edit` keeps a syntax tree, so we can change one array and write
//! everything else back byte-for-byte.

use anyhow::{Context, Result, bail};
use toml_edit::{Array, DocumentMut, Item, Table, Value, value};

use crate::crop::Anchor;

/// Add `image` to `set`/`display`, or remove it if it's already there.
/// Returns true if it was added.
pub fn toggle(doc: &mut DocumentMut, set: &str, display: &str, image: &str) -> Result<bool> {
    let table = set_table(doc, set)?;
    // R101: `entry().or_insert()` = "get it, or create it first". One lookup.
    let item = table.entry(display).or_insert_with(|| value(Array::new()));
    let arr = item
        .as_array_mut()
        .with_context(|| format!("sets.{set:?}.{display} isn't a list"))?;

    // R101: `position` returns Option<usize>: where it is, if anywhere.
    // It's its own statement on purpose. Written inside `match (...)`, the
    // iterator's borrow of `arr` would last the whole match, and the compiler
    // would (rightly) refuse `arr.remove` below. See RUST101.md, gotcha 5.
    let found = arr.iter().position(|v| entry_image(v) == Some(image));
    // An older inline crop would leave with the entry: rescue it first.
    let inline = found.and_then(|i| inline_anchor(arr.get(i)?));
    let added = match found {
        Some(i) => {
            arr.remove(i);
            false
        }
        None => {
            arr.push(image);
            true
        }
    };

    if arr.is_empty() {
        table.remove(display);
    } else {
        tidy(arr);
    }
    if let Some(a) = inline {
        set_anchor(doc, display, image, Some(a))?;
    }
    Ok(added)
}

/// The crop in an older `{ image, anchor = [x, y] }` entry, if any.
fn inline_anchor(v: &Value) -> Option<Anchor> {
    let xy = v.as_inline_table()?.get("anchor")?.as_array()?;
    let num = |i: usize| {
        let v = xy.get(i)?;
        v.as_float().or_else(|| v.as_integer().map(|n| n as f64))
    };
    Some(Anchor {
        x: num(0)?,
        y: num(1)?,
    })
}

/// Hide an image: add it to `[hidden] images`, at the end of the file if
/// there's no `[hidden]` yet. Returns false if it was hidden already.
/// Unhiding is by hand: delete its line.
pub fn hide(doc: &mut DocumentMut, image: &str) -> Result<bool> {
    let hidden = doc
        .entry("hidden")
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_mut()
        .context("`hidden` isn't a table")?;
    let arr = hidden
        .entry("images")
        .or_insert_with(|| value(Array::new()))
        .as_array_mut()
        .context("hidden.images isn't a list")?;
    if arr.iter().any(|v| v.as_str() == Some(image)) {
        return Ok(false);
    }
    arr.push(image);
    tidy(arr);
    Ok(true)
}

/// Create an empty set.
pub fn new_set(doc: &mut DocumentMut, set: &str) -> Result<()> {
    if set.trim().is_empty() {
        bail!("set name is empty");
    }
    let sets = sets_table(doc)?;
    if sets.contains_key(set) {
        bail!("set {set:?} already exists");
    }
    sets.insert(set, Item::Table(Table::new()));
    Ok(())
}

/// Rename a set. The key holds the tags too, so this is also how you retag.
pub fn rename_set(doc: &mut DocumentMut, old: &str, new: &str) -> Result<()> {
    let new = new.trim();
    if crate::manifest::parse_set_key(new).name.is_empty() {
        bail!("set needs a name, not just tags");
    }
    if old == new {
        return Ok(());
    }
    let sets = sets_table(doc)?;
    if sets.contains_key(new) {
        bail!("set {new:?} already exists");
    }
    // The table remembers its position in the file, so remove + insert
    // writes it back where it was, comments included.
    let item = sets
        .remove(old)
        .with_context(|| format!("no set {old:?}"))?;
    sets.insert(new, item);
    Ok(())
}

pub fn delete_set(doc: &mut DocumentMut, set: &str) -> Result<()> {
    sets_table(doc)?
        .remove(set)
        .with_context(|| format!("no set {set:?}"))?;
    Ok(())
}

/// Move `image` up (negative) or down (positive) within its list.
/// Returns false if it was already at that end.
pub fn move_image(
    doc: &mut DocumentMut,
    set: &str,
    display: &str,
    image: &str,
    delta: isize,
) -> Result<bool> {
    let arr = set_table(doc, set)?
        .get_mut(display)
        .and_then(Item::as_array_mut)
        .with_context(|| format!("{display} has no images in {set:?}"))?;
    let from = arr
        .iter()
        .position(|v| entry_image(v) == Some(image))
        .with_context(|| format!("{image} isn't in {set:?} on {display}"))?;
    let to = from.saturating_add_signed(delta).min(arr.len() - 1);
    if to == from {
        return Ok(false);
    }
    // R101: `remove` hands back ownership of the value; `insert` takes it.
    // The value is moved, never copied or dropped in between.
    let v = arr.remove(from);
    arr.insert(to, v);
    tidy(arr);
    Ok(true)
}

/// Set (or clear, with None or the center) an image's crop on a display:
///
/// ```toml
/// [crops."src:path.png"]
/// main = [0.5, 0.25]
/// ```
///
/// Crops are metadata about the image, kept apart from sets, so removing an
/// image from a set and adding it back keeps its crop.
pub fn set_anchor(
    doc: &mut DocumentMut,
    display: &str,
    image: &str,
    anchor: Option<Anchor>,
) -> Result<()> {
    unlink_inline(doc, display, image);
    let crops = doc
        .entry("crops")
        .or_insert_with(|| {
            let mut t = Table::new();
            t.set_implicit(true); // only `[crops."x"]` headers, no bare `[crops]`
            Item::Table(t)
        })
        .as_table_mut()
        .context("`crops` isn't a table")?;
    match anchor.filter(|a| !a.is_center()) {
        Some(a) => {
            // Three decimals is far finer than anyone can see, and keeps the
            // file readable: 0.35, not 0.35000000000000003.
            let round = |v: f64| (v * 1000.0).round() / 1000.0;
            let mut xy = Array::new();
            xy.push(round(a.x));
            xy.push(round(a.y));
            let per_image = crops
                .entry(image)
                .or_insert_with(|| Item::Table(Table::new()))
                .as_table_mut()
                .with_context(|| format!("crops for {image} aren't a table"))?;
            per_image.insert(display, value(xy));
        }
        None => {
            if let Some(t) = crops.get_mut(image).and_then(Item::as_table_mut) {
                t.remove(display);
                if t.is_empty() {
                    crops.remove(image);
                }
            }
        }
    }
    if crops.is_empty() {
        doc.remove("crops");
    }
    Ok(())
}

/// Turn older `{ image = "x", anchor = [..] }` entries for this image and
/// display back into plain strings: the crop now lives in `[crops]`.
fn unlink_inline(doc: &mut DocumentMut, display: &str, image: &str) {
    let Some(sets) = doc.get_mut("sets").and_then(Item::as_table_mut) else {
        return;
    };
    for (_, set) in sets.iter_mut() {
        let Some(arr) = set.get_mut(display).and_then(Item::as_array_mut) else {
            continue;
        };
        let hits: Vec<usize> = arr
            .iter()
            .enumerate()
            .filter(|(_, v)| v.is_inline_table() && entry_image(v) == Some(image))
            .map(|(i, _)| i)
            .collect();
        for i in hits {
            arr.replace(i, image);
        }
        tidy(arr);
    }
}

/// The image an entry refers to: a plain string, or a table's `image`.
fn entry_image(v: &Value) -> Option<&str> {
    match v {
        Value::String(s) => Some(s.value()),
        Value::InlineTable(t) => t.get("image").and_then(Value::as_str),
        _ => None,
    }
}

fn sets_table(doc: &mut DocumentMut) -> Result<&mut Table> {
    let sets = doc
        .entry("sets")
        .or_insert_with(|| {
            let mut t = Table::new();
            // Implicit: don't write an empty `[sets]` header, just `[sets."X"]`.
            t.set_implicit(true);
            Item::Table(t)
        })
        .as_table_mut()
        .context("`sets` isn't a table")?;
    Ok(sets)
}

// R101: returning `&mut Table` hands the caller a borrow *into* `doc`. The
// compiler tracks that `doc` stays borrowed until the caller is done with it.
fn set_table<'a>(doc: &'a mut DocumentMut, set: &str) -> Result<&'a mut Table> {
    sets_table(doc)?
        .get_mut(set)
        .with_context(|| format!("no set {set:?}"))?
        .as_table_mut()
        .with_context(|| format!("set {set:?} isn't a table"))
}

/// One image per line once a list has more than one, for readable diffs.
fn tidy(arr: &mut Array) {
    let multiline = arr.len() > 1;
    for v in arr.iter_mut() {
        let prefix = if multiline { "\n    " } else { "" };
        v.decor_mut().set_prefix(prefix);
        v.decor_mut().set_suffix("");
    }
    arr.set_trailing_comma(multiline);
    arr.set_trailing(if multiline { "\n" } else { "" });
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: &str = r#"# my comment survives
[sources]
a = { dir = "/x" }  # so does this

[displays]
main = "100x100"

[sets."Dark #work"]
main = ["a:1.png"]
"#;

    // R101: a small helper returning the edited text, so each test is a line.
    fn edited(f: impl FnOnce(&mut DocumentMut)) -> String {
        let mut doc: DocumentMut = START.parse().unwrap();
        f(&mut doc);
        doc.to_string()
    }

    #[test]
    fn add_keeps_comments_and_goes_multiline() {
        let out = edited(|d| assert!(toggle(d, "Dark #work", "main", "a:2.png").unwrap()));
        assert!(out.contains("# my comment survives"));
        assert!(out.contains("# so does this"));
        assert!(out.contains("main = [\n    \"a:1.png\",\n    \"a:2.png\",\n]"));
    }

    #[test]
    fn remove_last_drops_the_key() {
        let out = edited(|d| assert!(!toggle(d, "Dark #work", "main", "a:1.png").unwrap()));
        assert!(out.contains("[sets.\"Dark #work\"]"));
        assert!(!out.contains("main = ["));
    }

    #[test]
    fn new_set_then_add() {
        let out = edited(|d| {
            new_set(d, "Light").unwrap();
            toggle(d, "Light", "main", "a:3.png").unwrap();
        });
        assert!(out.contains("[sets.Light]\nmain = [\"a:3.png\"]"));
        assert!(!out.contains("[sets]\n"));
    }

    const TWO: &str = r#"[sets."A #x"]
# about B
[sets.B]
main = ["s:1", "s:2", "s:3"]

[sets.C]
"#;

    fn edited_two(f: impl FnOnce(&mut DocumentMut)) -> String {
        let mut doc: DocumentMut = TWO.parse().unwrap();
        f(&mut doc);
        doc.to_string()
    }

    #[test]
    fn rename_stays_in_place_with_comment() {
        let out = edited_two(|d| rename_set(d, "B", "Bee #dark").unwrap());
        let (a, bee, c) = (
            out.find("A #x"),
            out.find("# about B"),
            out.find("[sets.C]"),
        );
        assert!(a < bee && bee < c, "order changed:\n{out}");
        assert!(out.contains("# about B\n[sets.\"Bee #dark\"]\nmain"));
    }

    #[test]
    fn rename_rejects_clash_and_tags_only() {
        let mut doc: DocumentMut = TWO.parse().unwrap();
        assert!(rename_set(&mut doc, "B", "C").is_err());
        assert!(rename_set(&mut doc, "B", "#dark").is_err());
    }

    #[test]
    fn delete_removes_only_that_set() {
        let out = edited_two(|d| delete_set(d, "B").unwrap());
        assert!(!out.contains("[sets.B]"));
        assert!(out.contains("[sets.C]"));
    }

    #[test]
    fn move_image_reorders_and_clamps() {
        let out = edited_two(|d| {
            assert!(move_image(d, "B", "main", "s:3", -1).unwrap());
            assert!(!move_image(d, "B", "main", "s:1", -1).unwrap());
        });
        assert!(out.contains("\"s:1\",\n    \"s:3\",\n    \"s:2\""), "{out}");
    }

    #[test]
    fn hide_adds_a_hidden_table_once() {
        let out = edited(|d| {
            assert!(hide(d, "a:2.png").unwrap());
            assert!(hide(d, "a:3.png").unwrap());
            assert!(!hide(d, "a:2.png").unwrap());
        });
        assert!(out.starts_with("# my comment survives"), "{out}");
        assert!(
            out.ends_with("\n[hidden]\nimages = [\n    \"a:2.png\",\n    \"a:3.png\",\n]\n"),
            "{out}"
        );
        let m = crate::manifest::Manifest::parse(&out).unwrap();
        assert_eq!(m.hidden.len(), 2);
    }

    #[test]
    fn crops_live_outside_sets() {
        let mut doc: DocumentMut =
            "[sets.B]\nmain = [{ image = \"s:2\", anchor = [1, 1] }, \"s:3\"]\n"
                .parse()
                .unwrap();
        set_anchor(
            &mut doc,
            "main",
            "s:2",
            Some(Anchor {
                x: 0.3,
                y: 1.0 / 3.0,
            }),
        )
        .unwrap();
        let out = doc.to_string();
        assert!(
            out.contains("[crops.\"s:2\"]\nmain = [0.3, 0.333]"),
            "{out}"
        );
        assert!(
            out.contains("main = [\n    \"s:2\",\n    \"s:3\",\n]"),
            "{out}"
        ); // inline form gone
        // Removing the image from the set keeps its crop, even in the older form.
        let mut old: DocumentMut = "[sets.B]\nmain = [{ image = \"s:2\", anchor = [1, 0.5] }]\n"
            .parse()
            .unwrap();
        assert!(!toggle(&mut old, "B", "main", "s:2").unwrap());
        assert!(
            old.to_string()
                .contains("[crops.\"s:2\"]\nmain = [1.0, 0.5]"),
            "{old}"
        );
        assert!(!toggle(&mut doc, "B", "main", "s:2").unwrap());
        assert!(doc.to_string().contains("[crops.\"s:2\"]"));
        // Centering removes it, and the empty tables with it.
        set_anchor(&mut doc, "main", "s:2", Some(Anchor::CENTER)).unwrap();
        assert!(!doc.to_string().contains("crops"), "{doc}");
    }

    #[test]
    fn new_set_rejects_duplicates() {
        let mut doc: DocumentMut = START.parse().unwrap();
        assert!(new_set(&mut doc, "Dark #work").is_err());
    }
}
