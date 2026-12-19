//! wpal: curate wallpaper sets from declared sources.

// R101: `println!` panics if stdout is closed (`wpal ls | head`). `say!` is our
// own macro: it expands to `writeln!(...)?`, which returns the error instead,
// so `main` can treat a closed pipe as success. Macros run at compile time and
// write code for you; the `!` marks a macro call.
macro_rules! say {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        writeln!(std::io::stdout(), $($arg)*)?
    }};
}

// R101: `mod x;` pulls in src/x.rs. Each file is a module with its own namespace.
mod applied;
mod browse;
mod crop;
mod dupes;
mod edit;
mod export;
mod fit;
mod i18n;
mod imaging;
mod kde;
mod lock;
mod manifest;
mod prints;
mod sources;
mod state;
mod table;

use std::collections::BTreeSet;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

use lock::Lock;
use manifest::{Manifest, parse_set_key};
use sources::Cache;

// R101: clap's derive turns this struct into a full CLI parser, `--help`
// included. Doc comments (`///`) become the help text.
/// Curate wallpaper sets from declared sources.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// palette.toml to use (default: ./palette.toml, then the config dir)
    #[arg(short, long, global = true)]
    config: Option<PathBuf>,

    /// No colors, only bold and reverse (also: NO_COLOR=1)
    #[arg(long, global = true)]
    no_color: bool,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Write a starter palette.toml
    Init,
    /// Fetch sources and pin them in palette.lock
    Sync {
        /// Move to the latest upstream instead of the pinned commits
        #[arg(short, long)]
        update: bool,
        /// Only these sources
        sources: Vec<String>,
    },
    /// List images in sources (`*` = used in a set)
    Ls {
        source: Option<String>,
        /// Show image sizes
        #[arg(short, long)]
        long: bool,
    },
    /// Browse images and add them to sets (previews in the terminal)
    #[command(visible_alias = "b")]
    Browse,
    /// Edit palette.toml in $VISUAL or $EDITOR, then check it
    Config,
    /// List sets
    Sets {
        /// Only sets with all these tags (with or without the #)
        #[arg(short, long)]
        tag: Vec<String>,
    },
    /// Set a set as your wallpaper (KDE Plasma; elsewhere, prepares folders)
    Apply {
        /// Set name, e.g. "Catppuccin Mocha"
        #[arg(required_unless_present = "restore")]
        set: Option<String>,
        /// Put back the wallpapers you had before the first apply
        #[arg(long, conflicts_with = "set")]
        restore: bool,
    },
    /// Copy a set to a folder: plain files, no metadata (for sharing)
    Export {
        /// Set name, e.g. "Catppuccin Mocha"
        set: String,
        /// New or empty folder to write into
        dir: PathBuf,
        /// Shrink to screen size, JPEG, and split into parts that fit an email
        #[arg(short, long)]
        email: bool,
        /// Only this display's images
        #[arg(short, long)]
        display: Option<String>,
        /// Keep images whole instead of cut to the display's shape (for
        /// screens you don't know; spans are still cut)
        #[arg(short, long)]
        whole: bool,
        /// File naming (default: `[export] names` in palette.toml, else shuffle)
        #[arg(short, long, value_enum)]
        names: Option<export::Naming>,
    },
    /// Find the same picture in several places: renamed, resized, re-encoded
    Dupes {
        /// Also download images that aren't on disk yet (they stay in the cache)
        #[arg(short, long)]
        fetch: bool,
        /// How alike counts as the same picture, 0 to 1
        #[arg(long, default_value_t = imaging::ALIKE)]
        alike: f64,
    },
    /// Show where things live
    Paths,
}

// R101: no exceptions in Rust: errors are values you return. `run` returns a
// Result and `main` decides what each outcome means for the exit code.
fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        // `wpal ls | head` closes the pipe early. That's not a failure.
        Err(e) if is_broken_pipe(&e) => ExitCode::SUCCESS,
        Err(e) => {
            // R101: `{e:#}` prints anyhow's whole context chain on one line.
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn is_broken_pipe(e: &anyhow::Error) -> bool {
    // R101: `downcast_ref` asks "is the error underneath really an io::Error?"
    e.downcast_ref::<std::io::Error>()
        .is_some_and(|io| io.kind() == std::io::ErrorKind::BrokenPipe)
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let config = config_path(cli.config)?;
    let lock_path = config.with_extension("lock");
    let cache = Cache::new()?;
    // The NO_COLOR convention (no-color.org): set and non-empty means no color.
    // R101: `var_os` returns Option<OsString>; `is_some_and` checks inside it.
    let color = !cli.no_color && !std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());

    match cli.cmd {
        Cmd::Init => init(&config),
        Cmd::Paths => {
            say!("config  {}", config.display());
            say!("lock    {}", lock_path.display());
            say!("cache   {}", cache.root.display());
            say!("applied {}", applied::root()?.display());
            Ok(())
        }
        Cmd::Sync { update, sources } => {
            let m = Manifest::load(&config)?;
            sync(&m, &cache, &lock_path, update, &sources, color)
        }
        Cmd::Ls { source, long } => {
            let m = Manifest::load(&config)?;
            ls(&m, &cache, source.as_deref(), long)
        }
        Cmd::Browse => {
            let changed = browse::run(&config, &cache, color)?;
            if changed {
                // New picks may need fetching and locking before export.
                say!("palette.toml changed; syncing");
                let m = Manifest::load(&config)?;
                sync(&m, &cache, &lock_path, false, &[], color)?;
            }
            Ok(())
        }
        Cmd::Config => {
            if edit_config(&config)? {
                say!("palette.toml changed; syncing");
                let m = Manifest::load(&config)?;
                sync(&m, &cache, &lock_path, false, &[], color)?;
            }
            Ok(())
        }
        Cmd::Dupes { fetch, alike } => {
            let m = Manifest::load(&config)?;
            dupes::run(&m, &cache, fetch, alike)
        }
        Cmd::Sets { tag } => {
            let m = Manifest::load(&config)?;
            sets(&m, &tag)
        }
        Cmd::Apply { restore: true, .. } => {
            let kde = kde::Kde::detect().context("--restore needs a KDE Plasma session")?;
            let file = kde::restore_file().context("no state directory on this platform")?;
            if kde.restore(&file)? {
                applied::clear(&applied::root()?)?;
                say!("restored your previous wallpapers");
            } else {
                say!("nothing to restore (wpal hasn't changed your wallpaper)");
            }
            Ok(())
        }
        // R101: patterns can reach inside: this arm only matches when `set`
        // is Some, and binds the String inside it.
        Cmd::Apply { set: Some(set), .. } => {
            let m = Manifest::load(&config)?;
            let (key, _) = m.find_set(&set)?;
            let key = key.clone();
            ensure_ready(&m, &cache, &lock_path, &key, color)?;
            let lock = Lock::load(&lock_path)?;
            let root = applied::root()?;
            let applied = applied::materialize(&m, &cache, &lock, &key, &root)?;
            // R101: a `match` that evaluates to a value: whichever backend ran
            // tells us which displays it actually set.
            let used = match kde::Kde::detect() {
                Some(kde) => {
                    let file =
                        kde::restore_file().context("no state directory on this platform")?;
                    kde.apply(&m.displays, &applied, &m.apply, &file)?
                }
                None => {
                    say!(
                        "No wallpaper backend for this desktop yet. Point your wallpaper tool at:"
                    );
                    for display in applied.keys() {
                        say!("{display:<8} {}", root.join(display).display());
                    }
                    applied.keys().cloned().collect()
                }
            };
            // Only now remove old folders: the desktop has moved on to the new ones.
            applied::finish(&root, &applied, &used, &key)?;
            Ok(())
        }
        Cmd::Apply { set: None, .. } => unreachable!("clap requires a set unless --restore"),
        Cmd::Export {
            set,
            dir,
            email,
            display,
            whole,
            names,
        } => {
            let m = Manifest::load(&config)?;
            let (key, _) = m.find_set(&set)?;
            let key = key.clone();
            ensure_ready(&m, &cache, &lock_path, &key, color)?;
            let lock = Lock::load(&lock_path)?;
            let opts = export::Options {
                email,
                whole,
                display,
                names: names.unwrap_or(m.export.names),
            };
            export::export(&m, &cache, &lock, &key, &dir, &opts)
        }
    }
}

fn config_path(flag: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(p) = flag {
        return Ok(p);
    }
    let local = PathBuf::from("palette.toml");
    if local.exists() {
        return Ok(local);
    }
    Ok(dirs::config_dir()
        .context("no config directory on this platform")?
        .join("wallpaper-palette/palette.toml"))
}

/// Sync first if any image in the set is missing or not locked yet.
fn ensure_ready(
    m: &Manifest,
    cache: &Cache,
    lock_path: &Path,
    key: &str,
    color: bool,
) -> Result<()> {
    let lock = Lock::load(lock_path)?;
    let ready = m.sets[key].values().flatten().all(|img| {
        lock.images.contains_key(&img.to_string())
            && cache.resolve(img, &m.sources[&img.source]).exists()
    });
    if !ready {
        say!("fetching images first");
        sync(m, cache, lock_path, false, &[], color)?;
    }
    Ok(())
}

fn init(config: &Path) -> Result<()> {
    if config.exists() {
        bail!("{} already exists", config.display());
    }
    if let Some(dir) = config.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // R101: `include_str!` embeds a file into the binary at compile time.
    std::fs::write(config, include_str!("../examples/palette.toml"))?;
    say!("wrote {}", config.display());
    Ok(())
}

/// Open palette.toml in the user's editor until it parses (or they give
/// up). Returns true if it changed.
fn edit_config(config: &Path) -> Result<bool> {
    if !config.exists() {
        bail!(
            "{} doesn't exist yet: `wpal init` writes one",
            config.display()
        );
    }
    let before = std::fs::read(config)?;
    let editor = editor_command();
    // `code --wait`, `subl -w`: the variable can carry arguments.
    let mut words = editor.split_whitespace();
    let program = words.next().context("$EDITOR is empty")?;
    loop {
        let status = std::process::Command::new(program)
            .args(words.clone())
            .arg(config)
            .status()
            .with_context(|| format!("starting {editor}"))?;
        if !status.success() {
            bail!("{editor} exited with {status}");
        }
        let Err(e) = Manifest::load(config) else {
            break;
        };
        eprintln!("error: {e:#}");
        if !std::io::stdin().is_terminal() || !ask("Edit again? [Y/n] ")? {
            bail!("{} has errors; it's saved as is", config.display());
        }
    }
    Ok(std::fs::read(config)? != before)
}

/// `$VISUAL`, then `$EDITOR`, then something every system has.
fn editor_command() -> String {
    ["VISUAL", "EDITOR"]
        .iter()
        .filter_map(|v| std::env::var(v).ok())
        .find(|e| !e.trim().is_empty())
        .unwrap_or_else(|| if cfg!(windows) { "notepad" } else { "vi" }.into())
}

/// A yes/no question on the terminal; yes unless they say no.
fn ask(question: &str) -> Result<bool> {
    use std::io::Write as _;
    eprint!("{question}");
    std::io::stderr().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(!answer.trim().to_lowercase().starts_with('n'))
}

fn sync(
    m: &Manifest,
    cache: &Cache,
    lock_path: &Path,
    update: bool,
    only: &[String],
    color: bool,
) -> Result<()> {
    // R101: `mut` is opt-in. Everything is immutable unless you say otherwise.
    let mut lock = Lock::load(lock_path)?;
    let mut failed = BTreeSet::new();

    for name in only {
        if !m.sources.contains_key(name) {
            bail!("no source named {name:?}");
        }
    }

    for (name, src) in &m.sources {
        if !only.is_empty() && !only.contains(name) {
            continue;
        }
        // Paths of this source's images that some set uses.
        let wanted: Vec<&str> = m
            .referenced_images()
            .into_iter()
            .filter(|i| i.source == *name)
            .map(|i| i.path.as_str())
            .collect();
        match cache.sync(name, src, &mut lock, update, &wanted) {
            Ok(msg) => say!("✓ {name:<12} {:<5} {msg}", src.kind()),
            Err(e) => {
                say!("✗ {name:<12} {:<5} {e:#}", src.kind());
                failed.insert(name.as_str());
            }
        }
    }

    // Forget pins for sources that are gone from the manifest.
    lock.commits.retain(|name, _| m.sources.contains_key(name));

    // Hash every image a set uses. Keep old hashes for sources we skipped.
    let mut images = std::collections::BTreeMap::new();
    for img in m.referenced_images() {
        let id = img.to_string();
        let skipped = failed.contains(img.source.as_str())
            || (!only.is_empty() && !only.contains(&img.source));
        if skipped {
            if let Some(old) = lock.images.get(&id) {
                images.insert(id, old.clone());
            }
            continue;
        }
        let path = cache.resolve(img, &m.sources[&img.source]);
        if !path.is_file() {
            say!("! missing  {id}");
            continue;
        }
        let hash = sources::sha256_file(&path)?;
        if lock.images.get(&id).is_some_and(|old| *old != hash) {
            say!("! changed  {id}");
        }
        images.insert(id, hash);
    }
    lock.images = images;
    lock.save(lock_path)?;

    // Fit report, so a 1080p image on the ultrawide doesn't surprise you.
    // R101: `IsTerminal` is in std: color only when a human is watching,
    // plain text when piped into a file or another program.
    let color = color && std::io::stdout().is_terminal();
    for (key, displays) in &m.sets {
        for (display, imgs) in displays {
            for img in imgs {
                let path = cache.resolve(img, &m.sources[&img.source]);
                let Some(mut fit) = fit::Fit::of_file(&path, m.displays[display].size) else {
                    continue;
                };
                // Only decode the ones we'd warn about: a solid color fits anything.
                if fit.level != fit::Level::Good
                    && imaging::decode(&path).is_ok_and(|(i, _)| imaging::fingerprint(&i).is_flat())
                {
                    fit = fit.flat();
                }
                let (word, ansi) = match fit.level {
                    fit::Level::Good => continue,
                    fit::Level::Ok => ("ok ", "33"),
                    fit::Level::Bad => ("bad", "31"),
                };
                let word = if color {
                    format!("\x1b[{ansi}m{word}\x1b[0m")
                } else {
                    word.into()
                };
                let set = parse_set_key(key).name;
                say!("! fit {word}  {img} on {display} ({set}): {fit}");
            }
        }
    }

    if !failed.is_empty() {
        bail!("{} source(s) failed", failed.len());
    }
    Ok(())
}

fn ls(m: &Manifest, cache: &Cache, only: Option<&str>, long: bool) -> Result<()> {
    // R101: a "let chain" (new in edition 2024): pattern match and test at once.
    if let Some(name) = only
        && !m.sources.contains_key(name)
    {
        bail!("no source named {name:?}");
    }
    let used: BTreeSet<String> = m
        .referenced_images()
        .iter()
        .map(|i| i.to_string())
        .collect();
    for (name, src) in &m.sources {
        if only.is_some_and(|o| o != name) {
            continue;
        }
        let root = cache.source_root(name, src);
        for rel in cache.list(name, src)? {
            let id = format!("{name}:{rel}");
            if m.hidden.iter().any(|h| h.to_string() == id) {
                continue;
            }
            let mark = if used.contains(&id) { '*' } else { ' ' };
            if long {
                let size = imagesize::size(root.join(&rel))
                    .map(|d| format!("{}x{}", d.width, d.height))
                    .unwrap_or_else(|_| "?".into());
                say!("{mark} {size:>11}  {id}");
            } else {
                say!("{mark} {id}");
            }
        }
    }
    Ok(())
}

fn sets(m: &Manifest, want: &[String]) -> Result<()> {
    let want: Vec<&str> = want.iter().map(|t| t.trim_start_matches('#')).collect();
    for (key, displays) in &m.sets {
        let k = parse_set_key(key);
        if !want.iter().all(|t| k.tags.contains(t)) {
            continue;
        }
        let tags: Vec<String> = k.tags.iter().map(|t| format!("#{t}")).collect();
        let counts: Vec<String> = displays
            .iter()
            .map(|(d, i)| format!("{d}:{}", i.len()))
            .collect();
        say!("{:<24} {:<20} {}", k.name, tags.join(" "), counts.join(" "));
    }
    Ok(())
}
