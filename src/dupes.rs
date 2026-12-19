//! `wpal dupes`: the same picture in several places, across every source.
//!
//! Uses the same fingerprints as browse's `≈` mark (`imaging::fingerprint`)
//! and the same cache (`prints.rs`), so each image is only ever decoded once.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Result, ensure};

use crate::imaging::{self, Print};
use crate::manifest::{ImageRef, Manifest, Source};
use crate::prints::Prints;
use crate::sources::{self, Cache};

pub fn run(m: &Manifest, cache: &Cache, fetch: bool, alike: f64) -> Result<()> {
    ensure!(
        (0.0..=1.0).contains(&alike),
        "--alike is between 0 and 1 (default {})",
        imaging::ALIKE
    );

    // Every image, with its content id.
    let mut images: Vec<(ImageRef, String)> = Vec::new();
    for (name, src) in &m.sources {
        match cache.listing(name, src) {
            Ok(listing) => images.extend(
                (listing.into_iter())
                    .map(|(path, content)| {
                        let img = ImageRef {
                            source: name.clone(),
                            path,
                        };
                        (img, content)
                    })
                    .filter(|(img, _)| !m.hidden.contains(img)),
            ),
            Err(_) => say!("skipping {name}: not fetched yet (run `wpal sync`)"),
        }
    }
    let mut prints = Prints::load(&cache.root);

    // What still needs a fingerprint: once per content, since identical
    // files share one.
    let mut todo: BTreeMap<&str, &ImageRef> = BTreeMap::new();
    for (img, content) in &images {
        if !prints.has(content) {
            todo.entry(content).or_insert(img);
        }
    }

    // A git source only has the images a set uses, plus any you've
    // previewed. Compare the rest only if asked: it can be a big download.
    let mut skipped = 0;
    for (name, src) in &m.sources {
        let Source::Git(_) = src else { continue };
        let repo = cache.source_root(name, src);
        let ids: Vec<&str> = (todo.iter())
            .filter(|(_, img)| img.source == *name)
            .filter_map(|(content, _)| content.strip_prefix("git:"))
            .collect();
        if ids.is_empty() {
            continue;
        }
        let missing = sources::missing_blobs(&repo, &ids)?;
        if missing.is_empty() {
            continue;
        }
        if fetch {
            let ids: Vec<&str> = missing.iter().map(String::as_str).collect();
            let n = ids.len();
            sources::fetch_blobs(&repo, &ids, |done| {
                eprint!("\r{name}: downloading images {done}/{n}");
            })?;
            eprintln!();
        } else {
            skipped += missing.len();
            todo.retain(|content, img| {
                img.source != *name
                    || !(content.strip_prefix("git:")).is_some_and(|id| missing.contains(id))
            });
        }
    }

    // Fingerprint on every core.
    let jobs: Vec<_> = (todo.iter())
        .map(|(content, img)| (*content, cache.loader(img, &m.sources[&img.source])))
        .collect();
    let counter = AtomicUsize::new(0);
    let n = jobs.len();
    // R101: `AtomicUsize` is a number several threads can bump at once
    // without a lock. `Relaxed` = we only need the count, not ordering
    // with other memory.
    let results = imaging::par_map(&jobs, |(content, load)| {
        let img = (load.read().ok()).and_then(|bytes| image::load_from_memory(&bytes).ok());
        let done = counter.fetch_add(1, Ordering::Relaxed) + 1;
        eprint!("\rfingerprinting {done}/{n}");
        Ok(img.map(|img| {
            let dims = (img.width(), img.height());
            (content.to_string(), imaging::fingerprint(&img), dims)
        }))
    })?;
    if n > 0 {
        eprintln!();
    }
    let mut unreadable = 0;
    for r in results {
        match r {
            Some((content, print, dims)) => prints.insert(content, print, dims),
            None => unreadable += 1,
        }
    }
    prints.save()?;

    // Group: by fingerprint, then gather every image with those contents.
    let mut by_content: BTreeMap<&str, Vec<&ImageRef>> = BTreeMap::new();
    for (img, content) in &images {
        by_content.entry(content).or_default().push(img);
    }
    let contents: Vec<&str> = by_content.keys().copied().collect();
    let found: Vec<Option<&Print>> = contents.iter().map(|c| prints.get(c)).collect();
    let mut groups: Vec<Vec<(&ImageRef, &str)>> = group(&found, alike)
        .into_iter()
        .map(|members| {
            (members.iter())
                .flat_map(|&i| {
                    // R101: copy the `&str` out first. A `move` closure
                    // would otherwise try to move the whole `contents` Vec.
                    let content = contents[i];
                    by_content[content].iter().map(move |img| (*img, content))
                })
                .collect::<Vec<_>>()
        })
        .filter(|g| g.len() > 1)
        .collect();

    // Largest first: that's usually the copy to keep. Among equals, one
    // that's already in a set.
    let usage = usage(m);
    let pixels = |content: &str| {
        prints
            .dims(content)
            .map_or(0, |(w, h)| u64::from(w) * u64::from(h))
    };
    for g in &mut groups {
        // R101: tuples compare field by field, so a tuple key sorts by
        // several things at once. `Reverse` flips one field to descending.
        g.sort_by_key(|(img, content)| {
            let unused = !usage.contains_key(img);
            (std::cmp::Reverse(pixels(content)), unused, img.to_string())
        });
    }
    groups.sort_by_key(|g| g[0].0.to_string());

    for g in &groups {
        let (_, first) = g[0];
        for (i, (img, content)) in g.iter().enumerate() {
            let used = usage.get(*img);
            let mark = if used.is_some() { '*' } else { ' ' };
            let dims = prints
                .dims(content)
                .map_or_else(|| "?".into(), |(w, h)| format!("{w}x{h}"));
            let how = match (i, prints.get(first).zip(prints.get(content))) {
                (0, _) => String::new(),
                _ if *content == first => "same".into(),
                (_, Some((a, b))) => format!("{:.3}", imaging::similarity(a, b)),
                (_, None) => "?".into(),
            };
            let sets = used.map_or_else(String::new, |u| format!("  ({})", u.join(", ")));
            say!("{mark} {dims:>9}  {how:>5}  {img}{sets}");
        }
        say!();
    }

    let extra: usize = groups.iter().map(|g| g.len() - 1).sum();
    say!(
        "{} group(s); {extra} image(s) could go. Largest first, * = in a set, \
         numbers = how alike (1 = identical).",
        groups.len()
    );
    if skipped > 0 {
        say!("{skipped} image(s) aren't downloaded, so weren't compared: `wpal dupes --fetch`");
    }
    if unreadable > 0 {
        say!("{unreadable} image(s) couldn't be read");
    }
    Ok(())
}

/// Which sets use each image: "Set #tags: display".
fn usage(m: &Manifest) -> BTreeMap<&ImageRef, Vec<String>> {
    let mut out: BTreeMap<&ImageRef, Vec<String>> = BTreeMap::new();
    for (key, displays) in &m.sets {
        for (display, imgs) in displays {
            for img in imgs {
                out.entry(img)
                    .or_default()
                    .push(format!("{key}: {display}"));
            }
        }
    }
    out
}

/// Split fingerprints into groups of look-alikes. Look-alike is chained: if
/// A is like B and B like C, all three are one group. Images without a
/// fingerprint stay alone. Returns indices into `prints`.
// R101: a "union-find": every item points at a parent, and a group is
// everything that leads to the same root. `find` walks up to the root;
// joining two groups is pointing one root at the other.
fn group(prints: &[Option<&Print>], alike: f64) -> Vec<Vec<usize>> {
    let mut parent: Vec<usize> = (0..prints.len()).collect();
    fn find(parent: &mut [usize], mut i: usize) -> usize {
        while parent[i] != i {
            parent[i] = parent[parent[i]]; // shortcut the path as we go
            i = parent[i];
        }
        i
    }
    for i in 0..prints.len() {
        let Some(a) = prints[i] else { continue };
        for (j, b) in prints.iter().enumerate().skip(i + 1) {
            if let Some(b) = b
                && imaging::similarity(a, b) >= alike
            {
                let (ri, rj) = (find(&mut parent, i), find(&mut parent, j));
                parent[rj] = ri;
            }
        }
    }
    let mut groups: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for i in 0..prints.len() {
        let root = find(&mut parent, i);
        groups.entry(root).or_default().push(i);
    }
    groups.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn print(seed: u8) -> Print {
        // A ramp whose direction depends on the seed: different seeds give
        // patterns that don't correlate.
        let mut p = Print { shade: [0; 256] };
        for (i, v) in p.shade.iter_mut().enumerate() {
            let (x, y) = ((i % 16) as u8, (i / 16) as u8);
            *v = match seed {
                0 => x * 16,
                1 => y * 16,
                _ => (x ^ y) * 16,
            };
        }
        p
    }

    #[test]
    fn groups_chain_and_leave_strangers_alone() {
        let (a, b, c) = (print(0), print(1), print(2));
        let mut a2 = a;
        a2.shade[0] = 40; // a slightly different copy of a
        let prints = [Some(&a), Some(&b), Some(&a2), None, Some(&c)];
        let groups = group(&prints, 0.95);
        assert!(groups.contains(&vec![0, 2]));
        assert!(groups.contains(&vec![1]));
        assert!(groups.contains(&vec![3]));
        assert_eq!(groups.len(), 4);
    }
}
