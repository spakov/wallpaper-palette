//! Edit palette.toml in place, keeping your comments and layout.
//!
//! `toml` (used by manifest.rs) turns TOML into structs and loses formatting.
//! `toml_edit` keeps a syntax tree, so we can change one array and write
//! everything else back byte-for-byte.

use anyhow::{Context, Result, bail};
use toml_edit::{Array, DocumentMut, Item, Table, value};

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
    let found = arr.iter().position(|v| v.as_str() == Some(image));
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
    Ok(added)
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
        .position(|v| v.as_str() == Some(image))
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
    fn new_set_rejects_duplicates() {
        let mut doc: DocumentMut = START.parse().unwrap();
        assert!(new_set(&mut doc, "Dark #work").is_err());
    }
}
