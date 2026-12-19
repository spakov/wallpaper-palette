# wallpaper-palette

Curate wallpaper sets from declared sources, then put them on your desktop or hand them to someone.

```sh
wpal init                       # starter config
wpal sync                       # fetch sources, pin them in palette.lock
wpal browse                     # pick images for sets, with previews (alias: b)
wpal ls                         # list what's available (* = in a set)
wpal sets -t dark               # sets tagged #dark
wpal config                     # edit palette.toml in $EDITOR, then check it
wpal dupes                      # the same picture in several places
wpal apply "Catppuccin Mocha"   # make it your wallpaper (KDE Plasma)
wpal apply --restore            # back to what you had before wpal
wpal export "Nord" ~/out --email  # plain copies for sharing, split to fit emails
```

Sets are named `"Name #tag #tag"`. Where a command takes a set, give its name plus as many of its tags as it takes to pick one, in any order: `"Catppuccin Mocha #home"`. If several sets still match, wpal lists them.

## Install

```sh
cargo install --git https://github.com/spakov/wallpaper-palette --locked
```

That builds `wpal` into `~/.cargo/bin`. You need:

- Rust 1.90 or newer ([rustup.rs](https://rustup.rs))
- `git` and `curl` on `PATH` (Windows 10 and later, and macOS, ship `curl`)
- For `apply` on KDE Plasma: `qdbus` and `kscreen-doctor`, which Plasma ships

It's written and used on Linux with KDE Plasma. CI builds and tests it on macOS and Windows too, and it runs on Windows 11 in Windows Terminal, previews included. Only KDE gets its wallpaper set by `apply`; elsewhere, `apply` prepares folders you can point your desktop at.

### On Windows

In PowerShell:

```powershell
winget install Rustlang.Rustup Git.Git
# open a new terminal, so PATH picks them up
cargo install --git https://github.com/spakov/wallpaper-palette --locked
wpal init
wpal browse
```

rustup may ask to install the Visual Studio Build Tools, which Rust needs on Windows: say yes. The first build takes a few minutes. Use Windows Terminal: it shows real image previews (sixel), where other consoles get blocky ones.

Config lives in `./palette.toml`, or in your config dir (`wpal paths`). `wpal init` writes a starter; [examples/palette.toml](examples/palette.toml) is a fuller example.

## Browse

Previews use sixel (foot, WezTerm, …), kitty or iTerm2 graphics, and fall back to colored half-blocks.

| Key | |
|---|---|
| `j` `k` `g` `G` | move, top, bottom |
| `^d` `^u` / `^f` `^b` (`PgDn` `PgUp`) | half / full page |
| `space` | add/remove image in the current set and display |
| `J` `K` | reorder it within the set (order for slideshows and `--names ordered`) |
| `c` | crop frame: `hjkl` move, `HJKL` far, `0` center; `space` keeps it and adds the image to the set; `enter` `esc` `c` keep it and leave |
| `x` | hide the image: `enter` confirms, `esc` cancels. See [Hiding images](#hiding-images) |
| `o` | view, cycling: crop frames on every image; every image as its screen shows it (just what's kept, spans with their bezel gaps); back to normal. Remembered, and named in the header |
| `[` `]` / `S` | previous/next set / sets panel |
| `n` / `r` / `D` | new / rename (and retag) / delete the current set |
| `d` | next display |
| `h` `l` (`←` `→`) | move between columns |
| `/` | filter by the current column; on `*` or `≈`, show only rows marked there. `esc` clears |
| `s` / `u` | cycle source / show only the current set, in order |
| `?` / `q` | all keys / quit (syncs if anything changed). `esc` never quits |
| mouse | click a row to select it; the wheel scrolls the list, keeping the selection unless it would scroll out of sight |

The list has columns:

| Column | Shows |
|---|---|
| name | the file name: green if in the current set and display, yellow if in another set, gray if in none |
| source | where it comes from |
| size | pixels, colored by fit on the current display |
| `@` | on the current display's wallpaper right now: the picture, or every image in its slideshow (Plasma doesn't say which slide is up). KDE Plasma only; elsewhere the column isn't there |
| `≈` | `≈` (red) looks like an image already in the current set, `~` looks like another image |
| `*` | `*` in the current set and display (numbers with `u`, in order), `·` in another set; colored like the name |

The mark columns sit at the right edge, next to the preview, so they're in view while you look at the picture. `h` and `l` move between columns; the current one's title is highlighted, and a filtered one is underlined. You start on the name column, so `/` searches names unless you move. When the terminal is narrow, the list scrolls sideways to the column you're on; the mark columns always stay. When it's wide, the list grows to show every column, up to half the screen.

The header shows the set and display, your position and the match count (`3/11 of 271` when filtered), any filters, and the source you're looking at (`source: all`, or one name; `s` cycles). The bottom line is a status bar: key reminders, as many as fit, and messages; while a filter hides rows, it says so, highlighted. `j` or `k` past either end of the list rings the terminal bell. Browse speaks Spanish (Mexico) when your locale is Spanish, for its keys, help and prompts so far; `WPAL_LANG=en` or `WPAL_LANG=es-MX` overrides that. Counts group their digits the local way (`1,234` or `1.234`). A `*` under the preview means the image is in the current set and display. Browse reopens where you left off: set, display, selection, scroll, column and filters, saved per `palette.toml` in your state dir (`~/.local/state/wallpaper-palette/`). Fit is rated per display: green fits, yellow is acceptable (slight upscale, or ≤35% cropped, like 16:9 on an ultrawide), red is blurry (upscaled >1.5x) or heavily cropped. Flat images (a solid color, or near enough) always fit: scaling blurs nothing and cropping loses nothing. Browse knows an image is flat once it has its fingerprint (after a preview, or for images in sets). `sync` reports the yellow and red ones.

If the colors are hard to read in your terminal, use `--no-color` or set `NO_COLOR=1`. Then only bold and reverse video are used, and fit levels are spelled out (`(ok)`, `(bad)`). Previews still show the image.

Edits are written to `palette.toml` immediately and keep your comments.

### Duplicates

Repos often carry the same picture under different names, resized or re-encoded. `≈` flags ones that look like an image already in your set, `~` ones that look like any other image, and the preview names the image it looks like. Adding one anyway says so too.

- Identical files are spotted from git's own file ids, before anything is downloaded.
- Otherwise browse compares fingerprints: a 16x16 grayscale thumbnail per image, compared by correlation. Shrunk, re-encoded, recolored and slightly cropped copies match; different pictures in the same style don't. Flat images (a solid color, or near enough) look like nothing: close shades are a choice, and a small logo on a solid vanishes at 16x16. Identical files are still caught.
- Images in sets get a fingerprint in the background as browse starts. Every other image gets one when you first preview it, so `≈` marks fill in as you look around.
- Fingerprints are cached in `prints.tsv` in the cache dir, by content, so they never go stale. Deleting the file only costs time.

`wpal dupes` checks every source at once and lists the groups, largest copy first:

```
  3840x2160         wallpkgs:wallpapers/catppuccin/catppuccin-01.png
* 3840x2160  0.996  wallpkgs:wallpapers/catppuccin/catppuccin-vibrant-gate.png  (Catppuccin Mocha #home #dark: main)
  1920x1080   same  orangci:vibrant-gate.jpg
```

`*` = in a set; the number is how alike it is to the first (1 = identical; `same` = the very same file). It compares what's on disk. Git sources only hold the images your sets use and the ones you've previewed, so it reports how many it skipped; `--fetch` downloads those too, and they stay in the cache. `--alike 0.9` loosens the match.

## palette.toml

```toml
[sources]
wallpkgs = { git = "https://github.com/NotAShelf/wallpkgs", paths = ["wallpapers/nord"] }
misc     = { urls = ["https://example.com/foo.png"] }
mine     = { dir = "~/Pictures/Wallpapers" }

[displays]
main = "3440x1440"
tv   = { size = "3840x2160", output = "HDMI-A-2" }  # output: optional, for `apply`

[sets."Nord #dark #work"]
main = ["wallpkgs:wallpapers/nord/nord-city.png"]
tv   = ["mine:fog.jpg", "mine:dunes.png"]

[crops."mine:dunes.png"]
tv = [0.5, 0.2]
```

- **Images** are `source:path`.
- **Git sources** fetch only file *names* (a partial clone), then check out only the images a set uses. Browsing a 250-image repo costs a few MB.
- **`palette.lock`** pins each repo's commit and each image's sha256. `sync` honors the pins and works offline; `sync -u` moves to upstream. `apply` and `export` refuse images that changed since they were locked, and sync first if anything's missing.
- **`sync`** warns when an image is smaller than its display or will crop badly.

### Crops

Screens crop wallpaper from the center. To keep a different part, give the image a crop **anchor** for that display: `[x, y]` from `[0, 0]` (keep the top-left) to `[1, 1]` (bottom-right). Easiest from browse: `c` shows a frame (what's dimmed gets cut). Move it with `hjkl` (`HJKL` for big steps); any way out of crop mode keeps it, `space` also adds the image to the set, and `0` re-centers. Only the direction the image actually crops moves. `o` turns on frames for every image, so you can see what each display would cut while you pick; press it again to see every image cut the way the screen shows it, with nothing dimmed. Crop mode always shows the frame.

Crops live in `[crops]`, as metadata about the image on each display, separate from sets. Removing an image from a set and adding it back keeps its crop, and every set showing it on that display uses the same one.

### Hiding images

Some images in a source you'll never want. `x` in browse hides one, after you confirm with `enter`; it's written to `palette.toml`:

```toml
[hidden]
images = [
    "wallpkgs:wallpapers/nord/nord-ugly.png",
]
```

Browse, `ls` and `dupes` skip hidden images. To bring one back, delete its line (`wpal config`). An image in a set can't be hidden: take it out of every set first, or it would stay on your desktop with no way to find it in browse.

### Spans

One image across several screens:

```toml
[displays]
work-left  = { size = "1920x1200", output = "DP-1" }
work-right = { size = "1920x1200", output = "DP-2" }
work       = { span = ["work-left", "work-right"], gap = 80 }   # 3920x1200

[sets."Nord Wide #work"]
work = ["wallpkgs:wallpapers/nord/nord-city.png"]
```

Screens sit left to right, vertically centered. `gap` is the pixels hidden by the bezels, so lines crossing the gap stay straight. Measure it in pixels at the screens' density, or eyeball it. A set uses either the span or its screens, not both. Fit is rated against the whole span, and browse frames each screen's piece.

## Apply

`wpal apply <set>` sets each display's screen: one image becomes a picture, several become a slideshow.

```toml
[apply]
interval = "1d"    # slideshow: 90s, 30m, 12h, 1d (default)
order = "random"   # or "set": your order from browse (J/K)
```

- Screens are matched by `output` (see `kscreen-doctor -o`), else by size, physical or scaled. A screen that's off is skipped, and keeps its current wallpaper.
- A set only changes the displays it lists.
- The first apply saves your current wallpapers, and `wpal apply --restore` puts them back.
- Images go in `~/.local/share/wallpaper-palette/applied/` as **hardlinks** (copies across drives). They don't depend on the cache: clearing `~/.cache` can't blank your desktop.
- Images with an anchor, or on a span, are cut to each screen's exact shape and size, and saved as new files (Plasma's own crop then has nothing to cut). The rest stay hardlinks.
- KDE Plasma for now. Elsewhere, apply prepares the folders and prints a stable path per display (`applied/<display>`) to point your wallpaper tool at.

## Export

`wpal export <set> <new-folder>` writes self-contained copies for sharing: plain files, no links, nothing that points back to you.

- Names are shuffled (`3fa91c2e.jpg`), and there's no index file. Use `--names ordered` (or `[export] names = "ordered"`) for `01-name.jpg`.
- Every image is re-encoded, which drops embedded metadata (EXIF: camera, author, GPS). JPEG stays JPEG (quality 90); everything else becomes lossless PNG.
- `--email` shrinks each image to the smallest size that still covers its screen, saves JPEG (quality 85; an image that wasn't a JPEG stays PNG when that's smaller, as solid colors and flat art usually are), and splits files into `part-1/`, `part-2/`… that each fit a 15 MB email, a safe floor for 2026 mail servers. Send one email per part.
- Images are cut to the display's shape, as browse's "as shown" view (`o` twice) shows them: centered, or where the crop anchor says. A span's images are cut into one piece per screen, in a folder per screen, with matching names.
- `--whole` keeps images whole, for someone whose screen you don't know: a 16:9 picture cut for an ultrawide loses a quarter of its height, and their desktop would crop it again. Spans are cut regardless.
- `--display tv` exports one display. With several displays, each gets a subfolder.
- The folder must be new or empty: with no marker file, wpal won't overwrite anything.

Wallpapers belong to their artists. Since an export drops embedded credits, check each image's license before you share it, and credit the artist where you can.

## Building

```sh
cargo build --release   # target/release/wpal
cargo test
cargo clippy --all-targets
```

## Learning Rust with it

This repo doubles as a Rust tour: comments starting with `R101:` explain the language where the code uses it, and [RUST101.md](RUST101.md) gives a reading order, the concepts, real gotchas from building it, and exercises.

It's an unusual way in. Most people start with [the Rust book](https://doc.rust-lang.org/book/) and small exercises like [Rustlings](https://github.com/rust-lang/rustlings), building up from syntax. RUST101 goes the other way: read a complete program that does something real, and look things up as they come. That suits you if you already program in another language and learn best from real code. Keep the book open alongside it for the why; if you're new to programming itself, start with the book.

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option: the usual choice for Rust code.
