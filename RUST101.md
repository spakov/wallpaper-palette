# Rust 101, using this repo

This project doubles as a Rust tour. Every lesson in the code is a comment starting with `R101:`.

It's top-down, unlike most Rust tutorials: a whole working program first, the pieces explained where they're used. It assumes you already program in something else. For the ground-up version, read [the Rust book](https://doc.rust-lang.org/book/) alongside; [Rustlings](https://github.com/rust-lang/rustlings) is good practice for the syntax.

```sh
grep -rn R101 src/
```

Read the files in this order: `main.rs` → `manifest.rs` → `lock.rs` → `sources.rs` → `export.rs`. Then for step 2: `edit.rs` → `browse.rs`. Step 3: `applied.rs` → `kde.rs` → `export.rs`. Crops and spans: `crop.rs` (pure geometry; read its tests first) → `imaging.rs` → `draw_frame` in `browse.rs`. Duplicates: `fingerprint` and `similarity` in `imaging.rs` → `prints.rs` → `refresh_twins` and `spawn_printer` in `browse.rs` → `dupes.rs` (a union-find, and a progress counter shared by threads). Layout: `table.rs` (pure functions for fitting columns and hints into any width; read its tests first) → `draw_list` and `hints` in `browse.rs`.

## The vibe, in one paragraph

Rust moves work from runtime to compile time. The compiler is strict, and it's more of a pair programmer than a gatekeeper. Its errors explain the problem, often suggest the fix, and link to docs. Once code compiles, a whole class of bugs is gone: no null, no use-after-free, no data races, no forgotten `case`, no unhandled error you didn't *choose* to ignore. Expect to fight it for a week, then miss it in other languages.

## Tooling (cargo does everything)

| Command | Does |
|---|---|
| `cargo build` / `cargo build --release` | compile to `target/debug/wpal` or `target/release/wpal` |
| `cargo run -- sync` | build and run; args after `--` go to wpal |
| `cargo test` | run the `#[test]` functions next to the code |
| `cargo clippy` | linter, opinionated and educational. Read its suggestions |
| `cargo fmt` | the one true formatting; no style debates |
| `cargo doc --open` | browsable docs for this crate *and every dependency* |
| `cargo add foo` | add a dependency (a "crate") from crates.io |

`Cargo.toml` is our manifest and `Cargo.lock` pins exact versions. Yes, that's the same design as `palette.toml` + `palette.lock`.

For your editor, `brew install rust-analyzer` gives inline types and errors as you type, in nvim or anything with LSP.

## Concepts, and where to see them

**Immutable by default.** `let x` can't change; `let mut x` can. See `sync()` in `main.rs`.

**Ownership and borrowing.** This is the big one. Every value has one owner, and when the owner goes away the value is freed (no GC, no `free()`). Other code can *borrow* it:
- `&T`: shared, read-only. Any number at once.
- `&mut T`: exclusive, read-write. Only one, and no `&T`s alongside it.

That single rule rules out data races and dangling pointers at compile time. See `Cache::sync(&self, …, lock: &mut Lock, …)`: it reads the cache and *edits* the lock. You'll also see `String` (owned, heap) next to `&str` (a borrowed view into some string). Functions usually take `&str` and store `String`.

**No null: `Option<T>`.** It's either `Some(value)` or `None`, and you can't use the value without handling `None`. See `GitSource.rev`.

**No exceptions: `Result<T, E>`.** It's either `Ok(value)` or `Err(error)`. The `?` operator returns early on `Err`. `anyhow`'s `.context("…")` adds a human message as the error bubbles up, which is why errors print like `parsing palette.toml: TOML parse error at line 2…`. See `Manifest::load`.

**Enums carry data, and `match` is exhaustive.** `Source` is *either* `Git`, `Dir` or `Urls`, each with its own fields. Every `match` on it must handle all three, or it won't compile. See `Source::kind`, `Cache::source_root`.

**Traits are interfaces.** Implement `FromStr` and you get `"3440x1440".parse::<Size>()`. Implement `Display` and you get `format!("{size}")`. `#[derive(Debug, Deserialize, …)]` has the compiler write the common ones for you. See `Size` in `manifest.rs`.

**Lifetimes.** `SetKey<'a>` holds `&str`s that point into the original key string. `'a` is a compile-time proof that the `SetKey` can't outlive the string it points into. You rarely write these; the compiler infers most.

**Iterators and closures.** These are pipelines that compile to plain loops (zero cost): `.iter().filter(|x| …).map(|x| …).collect()`. See `Manifest::find_set`, `referenced_images`.

**Macros.** A `!` means a macro: code that writes code at compile time. `println!`, `format!`, `include_str!` (embeds `examples/palette.toml` into the binary), and our own `say!` in `main.rs`.

**Per-platform code.** `#[cfg(unix)]` vs `#[cfg(windows)]` compiles different `link()` functions. See `export.rs`.

**Threads and channels.** `browse.rs` decodes previews on a worker thread. Values *move* through an `mpsc` channel: once sent, the sender can't touch them. A type can only cross threads if it's `Send`, and the compiler checks that for you. That's "fearless concurrency": sharing data unsafely is a compile error. See `spawn_worker`.

**Scoped threads.** `export.rs` re-encodes images on every core with `std::thread::scope`. Unlike `thread::spawn`, scoped threads may *borrow* local data (the list of paths), because the scope guarantees every thread has finished before it returns. The borrow checker understands that, so no `Arc` or cloning is needed.

**Collecting `Result`s.** `applied::verify` maps each image to a `Result` and then `.collect()`s into `Result<Vec<_>>`. That single line stops at the first error, which replaces a loop with an early return.

**Validating while parsing.** `#[serde(try_from = "RawManifest")]` parses palette.toml into a raw struct that mirrors the file, then converts it with `TryFrom`, where spans get their sizes and anchors get checked. Code that holds a `Manifest` never sees an unchecked one. This is "parse, don't validate": make invalid states unrepresentable after the front door.

**`Sync` and `Send`.** `imaging::par_map` takes any `Fn(&T) -> Result<R> + Sync` and runs it on every core. `Sync` means "safe to use from several threads at once" and `Send` means "safe to hand to another thread". The compiler works out which types have them, so passing something that isn't thread-safe (an `Rc`, say) to `par_map` won't compile.

**Generics and closures.** `App::apply<T>(f: impl FnOnce(&mut DocumentMut) -> Result<T>)` takes *any* edit function. It does the clone/validate/write dance once, and every edit (toggle, new set) reuses it.

**Bits of arithmetic, no crate.** `imaging::similarity` is the Pearson correlation in a dozen lines: `zip` walks two arrays in step, and `f64::from(u8)` widens without a cast that could silently truncate. The first attempt was a 64-bit "difference hash" compared with XOR and `count_ones`. It mistook different dark pictures for each other, so measure before you trust a clever trick.

**Structs that borrow.** `App<'a>` holds `&'a Path` and `&'a Cache` instead of owning copies. The lifetime says the App can't outlive them.

**Tests live beside code.** `#[cfg(test)] mod tests` at the bottom of `manifest.rs` and `sources.rs`.

## Real gotchas from building this

1. **`println!` panics on a closed pipe.** `wpal ls | head` crashed with "failed printing to stdout: Broken pipe". The fix was `writeln!`, which returns an error instead, plus a `main` that treats `BrokenPipe` as success. That's the reason for `say!`.
2. **`cargo clippy` doesn't rebuild your binary.** It only type-checks. I tested a stale `target/debug/wpal` for a while. Use `cargo run` or `cargo build`.
3. **Vague errors from serde's `untagged` enums.** A typo in a source prints "data did not match any variant of untagged enum Source". The typo is caught, but the message is weak. See exercise 3.
4. **Clippy taught me a newer feature.** It flagged a nested `if let` + `if` and suggested a *let chain* (`if let Some(x) = y && cond`), new in the 2024 edition. See `ls()`.

5. **A borrow that lasted too long.** In `edit.rs`, `match arr.iter().position(…) { Some(i) => arr.remove(i), … }` didn't compile. The temporary iterator in a `match (...)` lives until the match ends, so `arr` was still borrowed when `remove` wanted it exclusively. Binding the position on its own line first ends that borrow. This trips everyone once.
6. **Debug builds are *slow* for number crunching.** Previews took ~5 s until `[profile.dev.package."*"] opt-level = 3` in `Cargo.toml`, which optimizes dependencies even in dev builds. The first build takes longer; after that it's quick, and our own code still compiles fast.

7. **Read your dependencies' source; it's right there.** In no-color mode, the selected row lost its highlight, but only with `NO_COLOR=1`, not with `--no-color`. Logging the raw output showed the cause: crossterm (a dependency) honors `NO_COLOR` too, by writing color codes with empty parameters (`ESC[;m`), and terminals read that as "reset all attributes". Cargo keeps every dependency's source in `~/.cargo/registry/src/`, so `grep -rn NO_COLOR` found it in a minute, along with the official override (`force_color_output`).

8. **Borrowing `self` through a getter.** In `browse.rs` `start_crop`, `let item = self.selected()` borrows *all* of `self`, not just one item, because the compiler only sees the method's signature (`&self` in, `&Item` out). Assigning `self.crop_axes = …` while `item` was still used later wouldn't compile. The fix was reordering: compute everything into locals, finish using `item`, *then* write to `self`. Borrows end at their last use, not at the end of the block. (And yes, gotcha 2 got me again while testing it.)

## Exercises (break it on purpose)

1. **Feel exhaustiveness.** Add `Archive(ArchiveSource)` to `enum Source`. Run `cargo build` and fix each place the compiler points to.
2. **Feel the borrow checker.** In `sync()` in `main.rs`, change `cache.sync(name, src, &mut lock, …)` to pass `lock` without `&mut`. Read the error ("expected `&mut Lock`, found `Lock`"). Then try using `lock` after moving it somewhere.
3. **Better error message.** Replace `#[serde(untagged)]` on `Source` with a hand-written `Deserialize` that says *"source needs one of: git, dir, urls"*. Look at how `Size` bridges `FromStr`.
4. **Write a test.** Add one for `escape_glob` in `sources.rs` (`"a[1].png"` → `"a\[1\].png"`).
5. **Small feature.** Add `wpal sets --json`. `serde_json` is already a dependency (`kde.rs` uses it); you'll need `#[derive(Serialize)]`.
6. **TUI feature.** In `browse.rs`, make `x` remove the selected image from *every* set. Start from `edit::toggle` and the `membership` function.
7. **Concurrency.** Make the preview worker prefetch the *next* image after finishing the current one. Where does the request queue live, and who owns it?
8. **Pixels.** In `draw_frame` (`browse.rs`), make the outline use a dashed line, or the accent color. Run `cargo test frame` to keep the existing test passing (or update it on purpose).
9. **Measure it.** Write a `#[test] #[ignore]` in `imaging.rs` that fingerprints every image in a folder (from an env var) and prints the ten most similar pairs. Run it with `cargo test --release -- --ignored --nocapture`. Is `ALIKE = 0.95` right for your images?
