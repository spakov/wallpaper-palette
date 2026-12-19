//! `wpal browse`: pick images for sets, with previews in the terminal.
//!
//! Previews use sixel, kitty or iTerm2 graphics when the terminal has them,
//! and colored half-blocks when it doesn't. Decoding happens on a worker
//! thread, so holding `j` never freezes the UI.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use image::imageops::FilterType;
use image::{DynamicImage, Rgba};
use ratatui::crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate};
use ratatui::layout::{Constraint, Layout, Rect, Size};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Clear, List, ListItem, ListState, Paragraph, Scrollbar, ScrollbarOrientation,
    ScrollbarState,
};
use ratatui::{DefaultTerminal, Frame};
use ratatui_image::picker::Picker;
use ratatui_image::protocol::Protocol;
use ratatui_image::{Image, Resize};
use toml_edit::DocumentMut;

use crate::crop::{self, Anchor};
use crate::edit;
use crate::fit::{Fit, Level};
use crate::i18n::{count, tr};
use crate::imaging::{self, Print};
use crate::manifest::{ImageRef, Manifest};
use crate::prints::Prints;
use crate::sources::{Cache, Load};
use crate::table;

/// Every style the UI uses, in one place, so there's a no-color variant.
// R101: `Copy` on a struct of small values (Style is a few bytes) makes
// passing it around as cheap as passing an integer.
#[derive(Clone, Copy)]
struct Theme {
    accent: Style,
    selected: Style,
    /// Images in the current set and display.
    member: Style,
    dim: Style,
    good: Style,
    ok: Style,
    bad: Style,
    /// The bottom line: a status bar.
    bar: Style,
    /// Keys named in the status bar.
    key: Style,
    /// No colors: fit levels need words, since color can't carry them.
    plain: bool,
}

impl Theme {
    /// ANSI colors, so your terminal theme decides the exact shades
    /// (magenta is pink in Catppuccin).
    // R101: `const fn` runs at compile time, so these cost nothing at runtime.
    const fn color() -> Self {
        let accent = Style::new().fg(Color::Magenta);
        Theme {
            accent,
            // Undoes dim, so a gray (unused) row stays readable when selected.
            selected: accent
                .add_modifier(Modifier::REVERSED)
                .remove_modifier(Modifier::DIM),
            member: Style::new().add_modifier(Modifier::BOLD),
            dim: Style::new().add_modifier(Modifier::DIM),
            good: Style::new().fg(Color::Green),
            ok: Style::new().fg(Color::Yellow),
            bad: Style::new().fg(Color::Red),
            // From the 256-color grays, which every terminal shows the same
            // way, unlike ANSI black (often the background itself). The bar
            // sets its own text color, so it reads on light themes too.
            bar: Style::new().bg(Color::Indexed(233)).fg(Color::Indexed(250)),
            key: Style::new().fg(Color::White).add_modifier(Modifier::BOLD),
            plain: false,
        }
    }

    /// `--no-color` / `NO_COLOR`: only bold and reverse, which every terminal
    /// since the VT100 renders legibly. Dim is out too: some consoles turn it
    /// into an unreadable color.
    const fn plain() -> Self {
        let bold = Style::new().add_modifier(Modifier::BOLD);
        Theme {
            accent: bold,
            selected: Style::new().add_modifier(Modifier::REVERSED),
            member: bold,
            dim: Style::new(),
            good: Style::new(),
            ok: Style::new(),
            bad: bold,
            bar: Style::new().add_modifier(Modifier::REVERSED),
            key: bold,
            plain: true,
        }
    }
}
const THUMBS_KEPT: usize = 24;

/// Run the browser. Returns true if palette.toml changed.
pub fn run(config: &Path, cache: &Cache, color: bool) -> Result<bool> {
    let text =
        fs::read_to_string(config).with_context(|| format!("reading {}", config.display()))?;
    let doc: DocumentMut = text.parse()?;
    let m = Manifest::parse(&text)?;

    // R101: `ratatui::init` switches to the alternate screen and raw mode, and
    // installs a panic hook that restores the terminal even if we crash.
    // We handle NO_COLOR ourselves (Theme::plain). crossterm also reacts to
    // it, by writing color codes with empty parameters: `ESC[;m`, which
    // terminals read as "reset everything", wiping out bold and reverse too.
    // So tell crossterm to stand down; the plain theme sends no colors anyway.
    ratatui::crossterm::style::force_color_output(true);
    let mut terminal = ratatui::init();
    // Clicks and the wheel come to us as events now. (Shift+drag still
    // selects text in most terminals.)
    let _ = execute!(std::io::stdout(), EnableMouseCapture);
    // Ask the terminal what graphics it supports. Must happen before we read keys.
    let picker = Picker::from_query_stdio().unwrap_or_else(|_| Picker::halfblocks());
    let theme = if color {
        Theme::color()
    } else {
        Theme::plain()
    };
    let state = crate::state::path_for(config);
    let result = App::new(config, cache, doc, m, picker, theme).and_then(|mut app| {
        if let Some(p) = &state {
            app.restore(&crate::state::Saved::load(p));
        }
        app.run(&mut terminal)?;
        if let Some(p) = &state {
            // Losing the state is harmless, so a failed save isn't an error.
            let _ = app.snapshot().save(p);
        }
        // Fingerprints are a cache too: losing them only costs time.
        let _ = app.prints.save();
        Ok(app.dirty)
    });
    // An empty pointer shape hands the pointer back to the terminal.
    let _ = execute!(std::io::stdout(), DisableMouseCapture);
    let _ = write!(std::io::stdout(), "{}", pointer_shape(""));
    ratatui::restore();
    result
}

/// OSC 22: ask the terminal for a mouse pointer shape (CSS cursor names,
/// like `pointer` for the hand). foot, kitty, WezTerm and others know it;
/// the rest ignore it.
fn pointer_shape(name: &str) -> String {
    format!("\x1b]22;{name}\x1b\\")
}

// ---------------------------------------------------------------------------
// Preview worker: one background thread, talking over two channels.

/// A thumbnail is specific to its image, its size on screen, and the crop
/// frame drawn on it (display, anchor in thousandths, and whether it's
/// shown cut, as the screen would, instead of framed).
#[derive(Clone, PartialEq)]
struct Key {
    id: String,
    cols: u16,
    rows: u16,
    frame: Option<(String, i32, i32, bool)>,
}

struct Request {
    key: Key,
    /// Content id, for the fingerprint learned while decoding.
    content: String,
    load: Load,
    area: Size,
    /// The crop to show, and whether to cut it out (`View::Shown`) rather
    /// than frame it.
    frame: Option<(crop::Layout, Anchor, bool)>,
}

/// (content id, fingerprint, pixel size).
type Printed = (String, Print, (u32, u32));

struct Response {
    key: Key,
    result: Result<Thumb, String>,
    /// Set when the image was decoded afresh.
    print: Option<Printed>,
}

struct Thumb {
    protocol: Protocol,
    dims: (u32, u32),
}

// R101: "fearless concurrency". `mpsc` = multi-producer, single-consumer
// channel. Values *move* through it: once sent, the sender can't touch them.
// `move ||` moves `picker` into the thread, so no other thread can touch it.
// Sharing something by accident won't compile.
fn spawn_worker(picker: Picker) -> (Sender<Request>, Receiver<Response>) {
    let (req_tx, req_rx) = mpsc::channel::<Request>();
    let (res_tx, res_rx) = mpsc::channel::<Response>();
    thread::spawn(move || {
        // The last image decoded and shrunk, so moving a crop frame only
        // redraws the frame instead of decoding the file again.
        let mut last: Option<Decoded> = None;
        // `recv` blocks until a request arrives, and errors when the UI quits.
        while let Ok(mut req) = req_rx.recv() {
            // Skip requests that piled up while we were busy: only the newest matters.
            while let Ok(newer) = req_rx.try_recv() {
                req = newer;
            }
            // R101: a `match` that splits one Result into two values.
            let (result, print) = match render(&picker, &req, &mut last) {
                Ok((thumb, print)) => {
                    let dims = thumb.dims;
                    (Ok(thumb), print.map(|p| (req.content, p, dims)))
                }
                Err(e) => (Err(format!("{e:#}")), None),
            };
            if res_tx
                .send(Response {
                    key: req.key,
                    result,
                    print,
                })
                .is_err()
            {
                break;
            }
        }
    });
    (req_tx, res_rx)
}

/// An image decoded and shrunk for one preview size.
struct Decoded {
    id: String,
    area: Size,
    dims: (u32, u32),
    small: DynamicImage,
}

/// Draw a preview. Also returns the image's fingerprint, if it had to be
/// decoded: the full image is in hand then, so it costs next to nothing.
fn render(
    picker: &Picker,
    req: &Request,
    last: &mut Option<Decoded>,
) -> Result<(Thumb, Option<Print>)> {
    let reuse = last
        .as_ref()
        .is_some_and(|d| d.id == req.key.id && d.area == req.area);
    let mut print = None;
    if !reuse {
        let bytes = req.load.read()?;
        let img = image::load_from_memory(&bytes).context("can't decode this format")?;
        print = Some(imaging::fingerprint(&img));
        let dims = (img.width(), img.height());
        // Downscale with a smooth filter first; the widget's own resize is nearest-neighbor.
        let font = picker.font_size();
        let px_w = u32::from(req.area.width) * u32::from(font.width);
        let px_h = u32::from(req.area.height) * u32::from(font.height);
        let small = if img.width() > px_w || img.height() > px_h {
            img.resize(px_w, px_h, FilterType::Triangle)
        } else {
            img
        };
        *last = Some(Decoded {
            id: req.key.id.clone(),
            area: req.area,
            dims,
            small,
        });
    }
    let d = last.as_ref().expect("set above");
    let img = match &req.frame {
        Some((layout, anchor, false)) => draw_frame(&d.small, layout, *anchor),
        Some((layout, anchor, true)) => cut_view(&d.small, layout, *anchor),
        None => d.small.clone(),
    };
    let protocol = picker.new_protocol(img, req.area, Resize::Fit(None))?;
    Ok((
        Thumb {
            protocol,
            dims: d.dims,
        },
        print,
    ))
}

/// Fingerprint images in the background, one at a time, and send each
/// back as it's done. Used for images in sets, which `sync` has already
/// fetched, so this never downloads anything.
fn spawn_printer(jobs: Vec<(String, Load)>, tx: Sender<Printed>) {
    thread::spawn(move || {
        for (content, load) in jobs {
            // One unreadable image shouldn't stop the rest.
            let Ok(img) = load
                .read()
                .and_then(|b| image::load_from_memory(&b).map_err(Into::into))
            else {
                continue;
            };
            let dims = (img.width(), img.height());
            if tx
                .send((content, imaging::fingerprint(&img), dims))
                .is_err()
            {
                break; // browse has quit
            }
        }
    });
}

/// A span can always be cut; one screen only if the image's shape differs.
fn needs_cut_possible(axes: (bool, bool), layout: &crop::Layout) -> bool {
    layout.screens.len() > 1 || axes.0 || axes.1
}

/// Show what a crop keeps: everything else dimmed, each screen outlined.
/// Drawn into the pixels, because sixel images cover any text drawn on top.
fn draw_frame(img: &DynamicImage, layout: &crop::Layout, anchor: Anchor) -> DynamicImage {
    let mut px = img.to_rgba8();
    let (w, h) = px.dimensions();
    let keep = crop::regions(w, h, layout, anchor);
    let inside = |x: u32, y: u32| {
        keep.iter()
            .any(|r| x >= r.x && x < r.x + r.w && y >= r.y && y < r.y + r.h)
    };
    let edge = |x: u32, y: u32| {
        keep.iter().any(|r| {
            let (x1, y1) = (r.x + r.w - 1, r.y + r.h - 1);
            let on_x = (x == r.x || x == x1) && (r.y..=y1).contains(&y);
            let on_y = (y == r.y || y == y1) && (r.x..=x1).contains(&x);
            on_x || on_y
        })
    };
    for (x, y, p) in px.enumerate_pixels_mut() {
        if edge(x, y) {
            *p = Rgba([255, 255, 255, 255]);
        } else if !inside(x, y) {
            // R101: `map` on a fixed-size array returns a new array.
            let [r, g, b, a] = p.0;
            let [r, g, b] = [r, g, b].map(|c| (u16::from(c) * 3 / 10) as u8);
            *p = Rgba([r, g, b, a]);
        }
    }
    DynamicImage::ImageRgba8(px)
}

/// Show only what the screens keep, as they'd show it. A span's pieces sit
/// where its screens do, bezel gaps included, on black.
fn cut_view(img: &DynamicImage, layout: &crop::Layout, anchor: Anchor) -> DynamicImage {
    let keep = crop::regions(img.width(), img.height(), layout, anchor);
    let (Some(first), Some((_, _, screen))) = (keep.first(), layout.screens.first()) else {
        return img.clone();
    };
    if let [only] = keep.as_slice() {
        return img.crop_imm(only.x, only.y, only.w, only.h);
    }
    // Image pixels per canvas pixel, as `regions` scaled them.
    let scale = f64::from(first.w) / f64::from(screen.w);
    let px = |v: u32| (f64::from(v) * scale).round() as u32;
    let mut out = image::RgbaImage::from_pixel(
        px(layout.canvas.w).max(1),
        px(layout.canvas.h).max(1),
        Rgba([0, 0, 0, 255]),
    );
    for (r, &(ox, oy, _)) in keep.iter().zip(&layout.screens) {
        let piece = img.crop_imm(r.x, r.y, r.w, r.h).to_rgba8();
        image::imageops::overlay(&mut out, &piece, i64::from(px(ox)), i64::from(px(oy)));
    }
    DynamicImage::ImageRgba8(out)
}

/// How the preview shows crops, beyond the ones an image already has.
/// `o` cycles through them; browse remembers the choice.
#[derive(Clone, Copy, PartialEq)]
enum View {
    /// Framed only when the image gets cut (a crop, or a span).
    Plain,
    /// A crop frame on every image.
    Frames,
    /// Every image cut as the screen shows it: nothing dimmed, no frame.
    Shown,
}

// ---------------------------------------------------------------------------
// App state

struct Item {
    img: ImageRef,
    id: String,
    /// What the bytes are, as `Cache::listing` names them.
    content: String,
    /// Pixel size, if the file is on disk (read from its header: cheap).
    dims: Option<(u32, u32)>,
    name: String,
    dir: String,
}

// R101: `PartialEq` lets us compare modes with `==`; `Clone, Copy` lets us
// copy a mode out of `self` without borrowing it.
#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Normal,
    Filter,
    NewSet,
    Rename,
    ConfirmDelete,
    /// "Hide this image?": enter hides it, anything else doesn't.
    ConfirmHide,
    /// Moving the selected image's crop frame.
    Crop,
}

/// The list's columns, left to right. The mark columns sit at the right
/// edge, next to the preview, and stay put; the rest scroll sideways when
/// the terminal is too narrow (`table::visible`).
#[derive(Clone, Copy, PartialEq)]
enum Col {
    Name,
    Source,
    Size,
    /// `*` in this set, `·` in another one.
    Set,
    /// `≈` looks like an image in this set, `~` like any other image.
    Dup,
    /// `@` on this display's wallpaper right now. KDE Plasma only: the
    /// column doesn't exist elsewhere.
    Wall,
}

impl Col {
    const ALL: [Col; 6] = [
        Col::Name,
        Col::Source,
        Col::Size,
        Col::Wall,
        Col::Dup,
        Col::Set,
    ];

    /// Mark columns: one character, pinned to the right edge.
    fn is_mark(self) -> bool {
        matches!(self, Col::Set | Col::Dup | Col::Wall)
    }

    fn title(self) -> &'static str {
        match self {
            Col::Set => "*",
            Col::Dup => "≈",
            Col::Wall => "@",
            Col::Name => "name",
            Col::Source => "source",
            Col::Size => "size",
        }
    }

    /// The name used in the state file and the header.
    fn word(self) -> &'static str {
        match self {
            Col::Set => "set",
            Col::Dup => "dupes",
            Col::Wall => "wallpaper",
            Col::Name => "name",
            Col::Source => "source",
            Col::Size => "size",
        }
    }

    fn from_word(word: &str) -> Option<Col> {
        Col::ALL.into_iter().find(|c| c.word() == word)
    }

    /// Blank cells after the column's text.
    fn gap(self) -> u16 {
        if self.is_mark() { 1 } else { 2 }
    }
}

struct Areas {
    header: Rect,
    /// The status bar's text: the bar itself spans the whole `footer`.
    footer_text: Rect,
    /// The whole left pane, for overlays.
    side: Rect,
    /// Column titles, above the list.
    columns: Rect,
    list: Rect,
    preview: Rect,
    image: Rect,
    /// One line under the image, for the "in this set" mark.
    mark: Rect,
    info: Rect,
    footer: Rect,
}

/// Split the screen. `list_width` is what the list would like; it gets
/// between 35% and half of the width, and the preview the rest.
fn areas(area: Rect, list_width: u16) -> Areas {
    use Constraint::{Fill, Length};
    // R101: destructuring an array: `areas()` returns [Rect; 3], we name each.
    let [header, body, footer] = Layout::vertical([Length(1), Fill(1), Length(1)]).areas(area);
    let low = area.width * 35 / 100;
    let width = list_width.clamp(low, (area.width / 2).max(low));
    let [side, preview] = Layout::horizontal([Length(width), Fill(1)]).areas(body);
    // One blank cell between text and the screen's edges, which look soft
    // on some monitors. (The mark columns' gap pads the list's right side.)
    let pad = |r: Rect, left: u16, right: u16| Rect {
        x: r.x + left.min(r.width),
        width: r.width.saturating_sub(left + right),
        ..r
    };
    let [columns, list] = Layout::vertical([Length(1), Fill(1)]).areas(pad(side, 1, 0));
    let inner = Block::new().borders(Borders::LEFT).inner(preview);
    let inner = pad(inner, 1, 1);
    let [image, mark, info] = Layout::vertical([Fill(1), Length(1), Length(3)]).areas(inner);
    Areas {
        header: pad(header, 1, 1),
        footer_text: pad(footer, 1, 1),
        side,
        columns,
        list,
        preview,
        image,
        mark,
        info,
        footer,
    }
}

// R101: `App<'a>` borrows `config` and `cache` from `run`'s caller. The
// lifetime says "an App can't outlive what it borrows". The compiler checks it.
struct App<'a> {
    config: &'a Path,
    cache: &'a Cache,
    doc: DocumentMut,
    m: Manifest,
    items: Vec<Item>,
    /// Indices into `items` that pass the current filters.
    view: Vec<usize>,
    list: ListState,
    list_height: u16,
    /// Where the list was last drawn, so a click can find its row.
    list_area: Rect,
    /// Ring the terminal bell after the next draw (j/k past either end).
    bell: bool,
    /// The mouse pointer shape we last asked for.
    pointer: &'static str,
    /// For the loading spinner.
    started: Instant,
    filter: String,
    source: Option<String>,
    used_only: bool,
    /// Frames on every image, or every image as its screen shows it.
    crop_view: View,
    /// The sets panel: an overlay where j/k pick the current set.
    sets_open: bool,
    help_open: bool,
    /// Clear the terminal before the next draw: images drawn with terminal
    /// graphics aren't text, and only a full repaint removes them.
    repaint: bool,
    set: usize,
    display: usize,
    mode: Mode,
    input: String,
    status: String,
    dirty: bool,
    thumbs: VecDeque<(Key, Thumb)>,
    failed: Option<(Key, String)>,
    requested: Option<Key>,
    /// The anchor being adjusted in crop mode, not yet saved.
    crop: Anchor,
    /// Images on each screen's wallpaper now (screen -> ids), when we
    /// can tell (KDE Plasma). None hides the `@` column.
    wall: Option<HashMap<String, HashSet<String>>>,
    /// The column `h`/`l` move between; `/` acts on it.
    focus: Col,
    /// The column the text filter searches.
    filter_col: Col,
    /// Only rows with a mark in this column (`/` on a mark column).
    marked: Option<Col>,
    /// Item index by id (`source:path`).
    index: HashMap<String, usize>,
    /// Items by content id: identical files share one.
    by_content: HashMap<String, Vec<usize>>,
    /// Look-alike links between content ids, both ways.
    edges: HashMap<String, Vec<String>>,
    /// Items that look like some other image (not one in this set): item
    /// index -> that image's item index.
    loose: HashMap<usize, usize>,
    prints: Prints,
    prints_rx: Receiver<Printed>,
    /// Items that look like an image in the current set and display: item
    /// index -> that image's item index.
    twins: HashMap<usize, usize>,
    tx: Sender<Request>,
    rx: Receiver<Response>,
    t: Theme,
}

impl<'a> App<'a> {
    fn new(
        config: &'a Path,
        cache: &'a Cache,
        doc: DocumentMut,
        m: Manifest,
        picker: Picker,
        t: Theme,
    ) -> Result<Self> {
        let (tx, rx) = spawn_worker(picker);
        let (prints_tx, prints_rx) = mpsc::channel();
        let wall = live_wallpapers(&m);
        let mut app = App {
            config,
            cache,
            doc,
            m,
            items: Vec::new(),
            view: Vec::new(),
            list: ListState::default(),
            list_height: 10,
            list_area: Rect::default(),
            bell: false,
            pointer: "",
            started: Instant::now(),
            filter: String::new(),
            source: None,
            used_only: false,
            crop_view: View::Plain,
            sets_open: false,
            help_open: false,
            repaint: false,
            set: 0,
            display: 0,
            mode: Mode::Normal,
            input: String::new(),
            status: String::new(),
            dirty: false,
            thumbs: VecDeque::new(),
            failed: None,
            requested: None,
            crop: Anchor::CENTER,
            wall,
            focus: Col::Name,
            filter_col: Col::Name,
            marked: None,
            index: HashMap::new(),
            by_content: HashMap::new(),
            edges: HashMap::new(),
            loose: HashMap::new(),
            prints: Prints::load(&cache.root),
            prints_rx,
            twins: HashMap::new(),
            tx,
            rx,
            t,
        };
        app.load_items();
        app.build_edges();
        spawn_printer(app.unprinted_set_images(), prints_tx);
        app.refresh_view();
        Ok(app)
    }

    fn load_items(&mut self) {
        let mut missing = Vec::new();
        for (name, src) in &self.m.sources {
            let Ok(listing) = self.cache.listing(name, src) else {
                missing.push(name.as_str());
                continue;
            };
            for (rel, content) in listing {
                let (dir, file) = rel.rsplit_once('/').unwrap_or(("", &rel));
                let img = ImageRef {
                    source: name.clone(),
                    path: rel.clone(),
                };
                let path = self.cache.resolve(&img, src);
                let dims = imagesize::size(&path)
                    .ok()
                    .map(|d| (d.width as u32, d.height as u32));
                self.items.push(Item {
                    img,
                    dims,
                    id: format!("{name}:{rel}"),
                    content,
                    name: file.to_string(),
                    dir: if dir.is_empty() {
                        format!("{name}:")
                    } else {
                        format!("{name}:{dir}/")
                    },
                });
            }
        }
        if !missing.is_empty() {
            self.status = format!("not fetched: {} (run wpal sync)", missing.join(", "));
        }
        self.index = (self.items.iter().enumerate())
            .map(|(i, it)| (it.id.clone(), i))
            .collect();
    }

    /// Link every pair of look-alikes among the images we have prints for.
    fn build_edges(&mut self) {
        self.by_content.clear();
        for (i, it) in self.items.iter().enumerate() {
            self.by_content
                .entry(it.content.clone())
                .or_default()
                .push(i);
        }
        let printed: Vec<(&String, &Print)> = (self.by_content.keys())
            .filter_map(|c| Some((c, self.prints.get(c)?)))
            .collect();
        let mut edges: HashMap<String, Vec<String>> = HashMap::new();
        for (n, (a, pa)) in printed.iter().enumerate() {
            for (b, pb) in &printed[n + 1..] {
                if imaging::similarity(pa, pb) >= imaging::ALIKE {
                    edges.entry(a.to_string()).or_default().push(b.to_string());
                    edges.entry(b.to_string()).or_default().push(a.to_string());
                }
            }
        }
        self.edges = edges;
    }

    /// Learn a fingerprint, linking it to its look-alikes. Only compares the
    /// new one against the rest, so it stays fast as prints trickle in.
    /// Returns false if we knew it already.
    fn learn(&mut self, content: String, print: Print, dims: (u32, u32)) -> bool {
        if self.prints.has(&content) {
            return false;
        }
        self.prints.insert(content.clone(), print, dims);
        // R101: collect into a Vec first: it borrows `self.prints` and
        // `self.by_content`, and that borrow has to end before we change
        // `self.edges`.
        let others: Vec<String> = (self.by_content.keys())
            .filter(|c| **c != content)
            .filter(|c| {
                (self.prints.get(c))
                    .is_some_and(|p| imaging::similarity(&print, p) >= imaging::ALIKE)
            })
            .cloned()
            .collect();
        for other in &others {
            self.edges
                .entry(other.clone())
                .or_default()
                .push(content.clone());
        }
        self.edges.insert(content, others);
        true
    }

    /// Marks and filters depend on fingerprints: catch up after learning some.
    fn after_learning(&mut self) {
        if self.marked == Some(Col::Dup) {
            self.refresh_view(); // rows may join the "only dupes" view
        } else {
            self.refresh_twins();
        }
    }

    /// Pixel size, from the fingerprint cache or the file on disk.
    /// How item `i`, at `w`×`h`, fits a display. Flat images fit anything,
    /// once we have their fingerprint to tell.
    fn fit(&self, i: usize, w: u32, h: u32, display: crate::manifest::Size) -> Fit {
        let fit = Fit::of(w, h, display);
        let flat = (self.prints.get(&self.items[i].content)).is_some_and(Print::is_flat);
        if flat { fit.flat() } else { fit }
    }

    fn dims(&self, i: usize) -> Option<(u32, u32)> {
        let it = &self.items[i];
        self.prints.dims(&it.content).or(it.dims)
    }

    /// The text a column shows for an item, which `/` searches.
    fn cell_text(&self, i: usize, col: Col) -> String {
        let it = &self.items[i];
        match col {
            Col::Name => it.name.clone(),
            Col::Source => it.dir.clone(),
            Col::Size => self
                .dims(i)
                .map_or_else(String::new, |(w, h)| format!("{w}x{h}")),
            Col::Set | Col::Dup | Col::Wall => String::new(),
        }
    }

    /// The columns there are: all of them, less `@` where we can't tell
    /// what's on the wallpaper.
    fn columns(&self) -> Vec<Col> {
        (Col::ALL.into_iter())
            .filter(|&c| c != Col::Wall || self.wall.is_some())
            .collect()
    }

    /// Is this image on the current display's wallpaper now?
    fn on_wallpaper(&self, it: &Item) -> bool {
        let (Some(wall), Some(display)) = (&self.wall, self.display_name()) else {
            return false;
        };
        (self.m.screens(display).iter())
            .any(|s| wall.get(*s).is_some_and(|ids| ids.contains(&it.id)))
    }

    /// How wide each column would like to be, gap included. Measured over
    /// the rows in view, so a filter or one source doesn't waste room on
    /// names you can't see.
    fn col_widths(&self) -> Vec<u16> {
        let widest = |f: fn(&Item) -> &str| {
            let w = (self.view.iter())
                .map(|&i| f(&self.items[i]).chars().count())
                .max();
            u16::try_from(w.unwrap_or(0)).unwrap_or(u16::MAX)
        };
        let set = if self.used_only {
            // Room for the set's numbers, in "in set" mode.
            self.target().len().to_string().len() as u16
        } else {
            1
        };
        (self.columns().into_iter())
            .map(|c| {
                let text = match c {
                    Col::Set => set,
                    Col::Name => widest(|it| &it.name).max(4),
                    Col::Source => widest(|it| &it.dir).max(6),
                    Col::Size => 9, // "3840x2160"
                    Col::Dup | Col::Wall => 1,
                };
                text + c.gap()
            })
            .collect()
    }

    /// The list's preferred width: everything, if the screen allows.
    fn list_width(&self) -> u16 {
        self.col_widths().iter().sum::<u16>() + 1
    }

    /// Images in any set that have no fingerprint yet, once each.
    fn unprinted_set_images(&self) -> Vec<(String, Load)> {
        let mut seen = std::collections::HashSet::new();
        (self.m.referenced_images().iter())
            .filter_map(|img| self.index.get(&img.to_string()))
            .map(|&i| &self.items[i])
            // R101: `HashSet::insert` returns false if it was already there.
            .filter(|it| !self.prints.has(&it.content) && seen.insert(it.content.clone()))
            .map(|it| {
                let load = self.cache.loader(&it.img, &self.m.sources[&it.img.source]);
                (it.content.clone(), load)
            })
            .collect()
    }

    /// Which items look like an image in the current set and display (`≈`,
    /// in `twins`), or like any other image (`~`, in `loose`). Identical
    /// files always count; otherwise both need a fingerprint, which appears
    /// once an image has been previewed, is in a set, or `wpal dupes` ran.
    fn refresh_twins(&mut self) {
        let target: HashSet<usize> = (self.target().iter())
            .filter_map(|img| self.index.get(&img.to_string()).copied())
            .collect();
        let mut twins = HashMap::new();
        let mut loose = HashMap::new();
        // Empty lists to borrow when a lookup finds nothing.
        let (no_items, no_links) = (Vec::new(), Vec::new());
        for (i, it) in self.items.iter().enumerate() {
            // Every other image that looks like this one: identical bytes
            // first, then look-alikes.
            let same = self.by_content.get(&it.content).unwrap_or(&no_items);
            let alike = (self.edges.get(&it.content).unwrap_or(&no_links).iter())
                .flat_map(|c| self.by_content.get(c).unwrap_or(&no_items));
            let others: Vec<usize> = (same.iter().chain(alike))
                .copied()
                .filter(|&j| j != i && !self.m.hidden.contains(&self.items[j].img))
                .collect();
            if let Some(&j) = others.iter().find(|j| target.contains(j)) {
                twins.insert(i, j);
            } else if let Some(&j) = others.first() {
                loose.insert(i, j);
            }
        }
        self.twins = twins;
        self.loose = loose;
    }

    // --- current selections ---

    fn set_key(&self) -> Option<&String> {
        self.m.sets.keys().nth(self.set)
    }

    fn display_name(&self) -> Option<&String> {
        self.m.displays.keys().nth(self.display)
    }

    fn selected(&self) -> Option<&Item> {
        self.items.get(self.selected_index()?)
    }

    fn selected_index(&self) -> Option<usize> {
        self.view.get(self.list.selected()?).copied()
    }

    /// The image in this set that the selected one looks like, if any.
    fn selected_twin(&self) -> Option<&Item> {
        let t = self.twins.get(&self.selected_index()?)?;
        self.items.get(*t)
    }

    /// Some other image the selected one looks like, if no image in this set.
    fn selected_loose(&self) -> Option<&Item> {
        let t = self.loose.get(&self.selected_index()?)?;
        self.items.get(*t)
    }

    /// Images in the current set on the current display, in order.
    fn target(&self) -> &[ImageRef] {
        let (Some(set), Some(display)) = (self.set_key(), self.display_name()) else {
            return &[];
        };
        // R101: `map_or` = "use this default if None, else transform".
        self.m.sets[set].get(display).map_or(&[], Vec::as_slice)
    }

    fn refresh_view(&mut self) {
        // Marks first: the "only marked" filter reads them.
        self.refresh_twins();
        let keep = self.selected().map(|i| i.id.clone());
        let needle = self.filter.to_lowercase();
        let used = self.m.referenced_images();
        let target = self.target();
        // R101: building the new Vec borrows `self` immutably (target, items)…
        let view: Vec<usize> = self
            .items
            .iter()
            .enumerate()
            .filter(|(_, it)| !self.m.hidden.contains(&it.img))
            .filter(|(_, it)| self.source.as_ref().is_none_or(|s| *s == it.img.source))
            .filter(|(i, _)| {
                needle.is_empty()
                    || (self.cell_text(*i, self.filter_col).to_lowercase()).contains(&needle)
            })
            .filter(|(i, it)| match self.marked {
                Some(Col::Set) => used.contains(&it.img),
                Some(Col::Dup) => self.twins.contains_key(i) || self.loose.contains_key(i),
                Some(Col::Wall) => self.on_wallpaper(it),
                _ => true,
            })
            .filter(|(_, it)| !self.used_only || target.contains(&it.img))
            .map(|(i, _)| i)
            .collect();
        // In "in set" mode, show the set's own order, since that's what J/K change.
        let mut view = view;
        if self.used_only {
            view.sort_by_key(|&i| target.iter().position(|t| *t == self.items[i].img));
        }
        // …and only after those borrows end may we mutate `self`.
        self.view = view;
        let pos = keep
            .and_then(|id| self.view.iter().position(|&i| self.items[i].id == id))
            .unwrap_or(0);
        self.list.select(if self.view.is_empty() {
            None
        } else {
            Some(pos)
        });
    }

    // --- state between sessions ---

    fn restore(&mut self, s: &crate::state::Saved) {
        // R101: `if let Some(x) = a && let Some(y) = b(x)`: a let chain with
        // two patterns. Each step only runs if the one before matched.
        if let Some(set) = &s.set
            && let Some(i) = self.m.sets.keys().position(|k| k == set)
        {
            self.set = i;
        }
        if let Some(d) = &s.display
            && let Some(i) = self.m.displays.keys().position(|k| k == d)
        {
            self.display = i;
        }
        self.source = s
            .source
            .clone()
            .filter(|src| self.m.sources.contains_key(src));
        self.filter = s.filter.clone();
        // R101: `and_then` chains two steps that may each come up empty.
        // Only columns this session has: `@` may be gone (not on KDE now).
        let cols = self.columns();
        let col = |w: &Option<String>| {
            (w.as_deref().and_then(Col::from_word)).filter(|c| cols.contains(c))
        };
        self.focus = col(&s.column).unwrap_or(Col::Name);
        self.filter_col = col(&s.filter_column)
            .filter(|c| !c.is_mark())
            .unwrap_or(Col::Name);
        self.marked = col(&s.marked).filter(|c| c.is_mark());
        self.used_only = s.used_only;
        self.crop_view = if s.as_shown {
            View::Shown
        } else if s.overlay {
            View::Frames
        } else {
            View::Plain
        };
        self.refresh_view();
        if let Some(id) = &s.selected
            && let Some(pos) = self.view.iter().position(|&i| self.items[i].id == *id)
        {
            self.list.select(Some(pos));
        }
        // ratatui corrects the offset on the next draw if it would hide the selection.
        *self.list.offset_mut() = s.offset;
    }

    fn snapshot(&self) -> crate::state::Saved {
        crate::state::Saved {
            set: self.set_key().cloned(),
            display: self.display_name().cloned(),
            selected: self.selected().map(|i| i.id.clone()),
            offset: self.list.offset(),
            source: self.source.clone(),
            filter: self.filter.clone(),
            column: Some(self.focus.word().into()),
            filter_column: Some(self.filter_col.word().into()),
            marked: self.marked.map(|c| c.word().into()),
            used_only: self.used_only,
            overlay: self.crop_view == View::Frames,
            as_shown: self.crop_view == View::Shown,
        }
    }

    // --- editing ---

    /// Apply an edit to palette.toml: in memory, validated, then written.
    // R101: generics + closures. `f` is any function that edits a document and
    // returns some `T`. We don't care what `T` is; the caller gets it back.
    fn apply<T>(&mut self, f: impl FnOnce(&mut DocumentMut) -> Result<T>) -> Result<T> {
        let mut doc = self.doc.clone();
        let out = f(&mut doc)?;
        let text = doc.to_string();
        let m = Manifest::parse(&text).context("edit produced an invalid palette.toml")?;
        write_atomic(self.config, &text)?;
        self.doc = doc;
        self.m = m;
        self.dirty = true;
        Ok(out)
    }

    fn toggle(&mut self) {
        let Some(id) = self.selected().map(|i| i.id.clone()) else {
            return;
        };
        let (Some(set), Some(display)) = (self.set_key().cloned(), self.display_name().cloned())
        else {
            self.status = tr("no set yet: press n").into();
            return;
        };
        let twin = self.selected_twin().map(|t| t.id.clone());
        self.status = match self.apply(|doc| edit::toggle(doc, &set, &display, &id)) {
            Ok(true) => match twin {
                Some(t) => format!("+ {id}, but it looks like {t}, already in this set"),
                None => format!("+ {id}"),
            },
            Ok(false) => format!("- {id}"),
            Err(e) => format!("{e:#}"),
        };
        self.refresh_view();
    }

    /// Add the selected image to the set, if it isn't there already. Keeps
    /// any status already showing (a saved crop) after the `+`.
    fn add_to_set(&mut self) {
        let Some(item) = self.selected() else { return };
        if self.target().contains(&item.img) {
            return;
        }
        let before = std::mem::take(&mut self.status);
        self.toggle();
        if !before.is_empty() {
            self.status = format!("{} · {before}", self.status);
        }
    }

    /// Ask before hiding: it's undone only by editing palette.toml. An
    /// image in a set stays visible: hiding it would leave it on your
    /// desktop with no way to see it here.
    fn start_hide(&mut self) {
        let Some(item) = self.selected() else { return };
        let used = self
            .m
            .sets
            .values()
            .any(|d| d.values().any(|i| i.contains(&item.img)));
        if used {
            self.status = tr("in a set: remove it from every set first").into();
            return;
        }
        self.mode = Mode::ConfirmHide;
    }

    fn hide(&mut self) {
        let Some(id) = self.selected().map(|i| i.id.clone()) else {
            return;
        };
        let at = self.list.selected().unwrap_or(0);
        self.status = match self.apply(|doc| edit::hide(doc, &id)) {
            Ok(_) => format!("{} {id}", tr("hidden:")),
            Err(e) => format!("{e:#}"),
        };
        self.refresh_view();
        // The next image moves up into its place: select that one.
        if !self.view.is_empty() {
            self.list.select(Some(at.min(self.view.len() - 1)));
        }
    }

    fn new_set(&mut self, name: String) {
        let name = name.trim().to_string();
        self.status = match self.apply(|doc| edit::new_set(doc, &name)) {
            Ok(()) => {
                self.set = self.m.sets.keys().position(|k| *k == name).unwrap_or(0);
                format!("new set {name}")
            }
            Err(e) => format!("{e:#}"),
        };
        self.refresh_view();
    }

    fn rename_set(&mut self, new: String) {
        let Some(old) = self.set_key().cloned() else {
            return;
        };
        let new = new.trim().to_string();
        self.status = match self.apply(|doc| edit::rename_set(doc, &old, &new)) {
            Ok(()) => {
                self.set = self.m.sets.keys().position(|k| *k == new).unwrap_or(0);
                format!("renamed to {new}")
            }
            Err(e) => format!("{e:#}"),
        };
        self.refresh_view();
    }

    fn delete_set(&mut self) {
        let Some(key) = self.set_key().cloned() else {
            return;
        };
        self.status = match self.apply(|doc| edit::delete_set(doc, &key)) {
            Ok(()) => {
                self.set = self.set.min(self.m.sets.len().saturating_sub(1));
                format!("deleted {key}")
            }
            Err(e) => format!("{e:#}"),
        };
        self.refresh_view();
    }

    fn reorder(&mut self, delta: isize) {
        let Some(item) = self.selected() else { return };
        if !self.target().contains(&item.img) {
            self.status = tr("not in this set").into();
            return;
        }
        let id = item.id.clone();
        let (Some(set), Some(display)) = (self.set_key().cloned(), self.display_name().cloned())
        else {
            return;
        };
        if let Err(e) = self.apply(|doc| edit::move_image(doc, &set, &display, &id, delta)) {
            self.status = format!("{e:#}");
        }
        self.refresh_view();
    }

    /// Start typing into the footer.
    fn prompt(&mut self, mode: Mode, initial: String) {
        self.input = initial;
        self.mode = mode;
    }

    // --- previews ---

    /// The crop frame to draw on the selected image, if any: while adjusting
    /// it, with frames or the screen's view on, or when this image gets cut
    /// (a crop, or a span). The bool: cut it out instead of framing it.
    fn frame(&self) -> Option<(String, crop::Layout, Anchor, bool)> {
        let item = self.selected()?;
        let display = self.display_name()?;
        let layout = self.m.layout(display);
        let anchor = if self.mode == Mode::Crop {
            self.crop
        } else {
            self.m.anchor(display, &item.img)
        };
        let cropping = self.mode == Mode::Crop;
        // Crop mode always frames: you need to see what you're cutting.
        let shown = self.crop_view == View::Shown && !cropping;
        let show =
            cropping || self.crop_view != View::Plain || crate::imaging::needs_cut(&layout, anchor);
        show.then(|| (display.clone(), layout, anchor, shown))
    }

    fn preview_key(&self, area: Rect) -> Option<Key> {
        let item = self.selected()?;
        let milli = |v: f64| (v * 1000.0).round() as i32;
        Some(Key {
            id: item.id.clone(),
            cols: area.width,
            rows: area.height,
            frame: (self.frame()).map(|(d, _, a, shown)| (d, milli(a.x), milli(a.y), shown)),
        })
    }

    fn request_preview(&mut self, image_area: Rect) {
        let Some(key) = self.preview_key(image_area) else {
            return;
        };
        let Some(item) = self.selected() else { return };
        let cached = self.thumbs.iter().any(|(k, _)| *k == key);
        let failed = self.failed.as_ref().is_some_and(|(k, _)| *k == key);
        if cached || failed || self.requested.as_ref() == Some(&key) || image_area.area() == 0 {
            return;
        }
        let load = self
            .cache
            .loader(&item.img, &self.m.sources[&item.img.source]);
        let area = Size::new(image_area.width, image_area.height);
        // If the worker is gone, there's nothing useful to do but not preview.
        let frame = self.frame().map(|(_, l, a, shown)| (l, a, shown));
        let _ = self.tx.send(Request {
            key: key.clone(),
            content: item.content.clone(),
            load,
            area,
            frame,
        });
        self.requested = Some(key);
    }

    /// Take fingerprints from the background printer.
    fn receive_prints(&mut self) {
        let mut any = false;
        while let Ok((content, print, dims)) = self.prints_rx.try_recv() {
            any |= self.learn(content, print, dims);
        }
        if any {
            self.after_learning();
        }
    }

    /// Take finished previews. Returns true if any arrived.
    fn receive(&mut self) -> bool {
        let mut any = false;
        while let Ok(res) = self.rx.try_recv() {
            any = true;
            if let Some((content, print, dims)) = res.print
                && self.learn(content, print, dims)
            {
                self.after_learning();
            }
            match res.result {
                Ok(thumb) => {
                    self.thumbs.push_back((res.key, thumb));
                    if self.thumbs.len() > THUMBS_KEPT {
                        self.thumbs.pop_front();
                    }
                }
                Err(e) => self.failed = Some((res.key, e)),
            }
        }
        any
    }

    // --- main loop ---

    fn run(&mut self, terminal: &mut DefaultTerminal) -> Result<()> {
        loop {
            let size = terminal.size()?;
            let a = areas(Rect::new(0, 0, size.width, size.height), self.list_width());
            self.list_height = a.list.height;
            self.list_area = a.list;
            self.request_preview(a.image);
            self.receive_prints();
            // One synchronized update per frame: the terminal shows nothing
            // until it ends, so a full repaint never flashes a blank screen.
            // Terminals without it (mode 2026) ignore the request.
            execute!(terminal.backend_mut(), BeginSynchronizedUpdate)?;
            // R101: `|` (not `||`) on bools runs both sides: `receive` has
            // to happen whether or not a repaint was already due.
            if self.receive() | std::mem::take(&mut self.repaint) {
                // Graphics protocols draw outside ratatui's cell grid; a full
                // repaint clears leftovers from the previous image.
                terminal.clear()?;
            }
            terminal.draw(|f| self.draw(f))?;
            execute!(terminal.backend_mut(), EndSynchronizedUpdate)?;
            if std::mem::take(&mut self.bell) {
                terminal.backend_mut().write_all(b"\x07")?;
                terminal.backend_mut().flush()?;
            }

            if event::poll(Duration::from_millis(50))? {
                match event::read()? {
                    // R101: Windows reports key release too; only act on presses.
                    Event::Key(k) if k.kind == KeyEventKind::Press => {
                        if !self.key(k) {
                            return Ok(());
                        }
                    }
                    Event::Mouse(m) => {
                        let want = self.mouse(m);
                        if want != self.pointer {
                            self.pointer = want;
                            write!(terminal.backend_mut(), "{}", pointer_shape(want))?;
                            terminal.backend_mut().flush()?;
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    /// Handle a key. Returns false to quit.
    fn key(&mut self, k: KeyEvent) -> bool {
        if self.help_open {
            self.help_open = false;
            self.repaint = true; // bring the preview back
            return true;
        }
        match self.mode {
            Mode::Normal if self.sets_open => self.sets_key(k),
            Mode::Normal => self.normal_key(k),
            Mode::ConfirmDelete => {
                if k.code == KeyCode::Char('y') {
                    self.delete_set();
                }
                self.mode = Mode::Normal;
                true
            }
            Mode::ConfirmHide => {
                self.mode = Mode::Normal;
                if k.code == KeyCode::Enter {
                    self.hide();
                }
                true
            }
            Mode::Filter | Mode::NewSet | Mode::Rename => {
                self.text_key(k);
                true
            }
            Mode::Crop => {
                self.crop_key(k);
                true
            }
        }
    }

    /// Handle the mouse: a click selects a row, the wheel scrolls. Returns
    /// the pointer shape for where it is: a hand over rows you can click.
    fn mouse(&mut self, m: MouseEvent) -> &'static str {
        let browsing = self.mode == Mode::Normal && !self.sets_open && !self.help_open;
        if !browsing {
            return "default";
        }
        let row = self.list_row(m.column, m.row);
        match m.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(pos) = row {
                    self.status.clear();
                    self.list.select(Some(pos));
                }
            }
            MouseEventKind::ScrollDown => self.scroll(3),
            MouseEventKind::ScrollUp => self.scroll(-3),
            _ => {}
        }
        if row.is_some() { "pointer" } else { "default" }
    }

    /// The list position under a screen cell, if there's a row there.
    fn list_row(&self, x: u16, y: u16) -> Option<usize> {
        let a = self.list_area;
        let inside = (a.x..a.x + a.width).contains(&x) && (a.y..a.y + a.height).contains(&y);
        let pos = self.list.offset() + usize::from(y.checked_sub(a.y)?);
        (inside && pos < self.view.len()).then_some(pos)
    }

    /// Scroll the list without moving the selection, like vi's ^e/^y. If
    /// the selection would scroll out of sight, it stays at the edge.
    fn scroll(&mut self, delta: isize) {
        let height = usize::from(self.list_height).max(1);
        let max = self.view.len().saturating_sub(height);
        let offset = self.list.offset().saturating_add_signed(delta).min(max);
        *self.list.offset_mut() = offset;
        if let Some(sel) = self.list.selected() {
            let last = (offset + height - 1).min(self.view.len().saturating_sub(1));
            self.list.select(Some(sel.clamp(offset, last)));
        }
    }

    fn start_crop(&mut self) {
        let (Some(item), Some(display)) = (self.selected(), self.display_name()) else {
            return;
        };
        let layout = self.m.layout(display);
        let anchor = self.m.anchor(display, &item.img);
        if !needs_cut_possible(self.crop_axes(), &layout) {
            self.status = tr("fits exactly: nothing to crop").into();
            return;
        }
        // R101: `item` borrows from `self`, so `self` can't change while
        // `item` is in use. Compute into locals first, then assign: the
        // borrow ends at its last use (above), so these writes are fine.
        let (sideways, updown) = self.crop_axes();
        self.crop = Anchor {
            x: if sideways { anchor.x } else { 0.5 },
            y: if updown { anchor.y } else { 0.5 },
        };
        self.mode = Mode::Crop;
    }

    /// Which ways the selected image's crop can move: (sideways, up/down).
    /// Both, until its preview has loaded and we know its size.
    fn crop_axes(&self) -> (bool, bool) {
        let (Some(item), Some(display)) = (self.selected(), self.display_name()) else {
            return (true, true);
        };
        self.thumbs
            .iter()
            .find(|(k, _)| k.id == item.id)
            .map_or((true, true), |(_, t)| {
                crop::slack(t.dims.0, t.dims.1, &self.m.layout(display))
            })
    }

    fn crop_key(&mut self, k: KeyEvent) {
        // Small steps on hjkl and arrows; big ones on HJKL and shift+arrows.
        let far = k.modifiers.contains(KeyModifiers::SHIFT);
        let (dx, dy) = match k.code {
            KeyCode::Char('h') | KeyCode::Left => (-1.0, 0.0),
            KeyCode::Char('l') | KeyCode::Right => (1.0, 0.0),
            KeyCode::Char('k') | KeyCode::Up => (0.0, -1.0),
            KeyCode::Char('j') | KeyCode::Down => (0.0, 1.0),
            KeyCode::Char('H') => (-5.0, 0.0),
            KeyCode::Char('L') => (5.0, 0.0),
            KeyCode::Char('K') => (0.0, -5.0),
            KeyCode::Char('J') => (0.0, 5.0),
            KeyCode::Char('0') => {
                self.crop = Anchor::CENTER;
                return;
            }
            // Every way out keeps the crop: like adding to a set, it's saved
            // as you go. `0` is the way back to the center. Space also adds
            // the image to the set (never removes it): you framed it because
            // you want it.
            KeyCode::Char(' ') => {
                self.save_crop();
                return self.add_to_set();
            }
            KeyCode::Enter | KeyCode::Esc | KeyCode::Char('c' | 'q') => {
                return self.save_crop();
            }
            _ => return,
        };
        // An axis with nothing to crop stays centered.
        let (sideways, updown) = self.crop_axes();
        let (dx, dy) = (
            if sideways { dx } else { 0.0 },
            if updown { dy } else { 0.0 },
        );
        if !sideways {
            self.crop.x = 0.5;
        }
        if !updown {
            self.crop.y = 0.5;
        }
        let step = if far && f64::abs(dx) + f64::abs(dy) == 1.0 {
            0.25
        } else {
            0.05
        };
        self.crop = self.crop.nudged(dx * step, dy * step);
    }

    fn save_crop(&mut self) {
        self.mode = Mode::Normal;
        let Some(id) = self.selected().map(|i| i.id.clone()) else {
            return;
        };
        let Some(display) = self.display_name().cloned() else {
            return;
        };
        let anchor = self.crop;
        let img: ImageRef = match id.parse() {
            Ok(img) => img,
            Err(_) => return,
        };
        if self.m.anchor(&display, &img) == anchor {
            return; // unchanged: don't touch the file
        }
        self.status = match self.apply(|doc| edit::set_anchor(doc, &display, &id, Some(anchor))) {
            Ok(()) if anchor.is_center() => format!("{id}: centered on {display}"),
            Ok(()) => format!(
                "{id}: crop on {display} at {:.2}, {:.2}",
                anchor.x, anchor.y
            ),
            Err(e) => format!("{e:#}"),
        };
    }

    fn text_key(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let mode = self.mode;
        match k.code {
            KeyCode::Enter => {
                let text = std::mem::take(&mut self.input);
                self.mode = Mode::Normal;
                match mode {
                    Mode::NewSet => self.new_set(text),
                    Mode::Rename => self.rename_set(text),
                    _ => {}
                }
                return;
            }
            KeyCode::Esc => {
                if mode == Mode::Filter {
                    self.filter.clear();
                    self.refresh_view();
                }
                self.input.clear();
                self.mode = Mode::Normal;
                return;
            }
            KeyCode::Backspace => {
                self.input.pop();
            }
            // Readline habits: Ctrl-U clears, Ctrl-W deletes a word.
            KeyCode::Char('u') if ctrl => self.input.clear(),
            KeyCode::Char('w') if ctrl => {
                let trimmed = self.input.trim_end();
                let cut = trimmed.rfind(' ').map_or(0, |i| i + 1);
                self.input.truncate(cut);
            }
            KeyCode::Char(_) if ctrl => {}
            KeyCode::Char(c) => self.input.push(c),
            _ => {}
        }
        // Filter as you type.
        if mode == Mode::Filter {
            self.filter = self.input.clone();
            self.refresh_view();
        }
    }

    /// Keys that work the same in the image list and the sets panel.
    /// Returns None if the key isn't one of them.
    fn shared_key(&mut self, k: KeyEvent) -> Option<bool> {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::Char('q') => return Some(false),
            KeyCode::Char('c') if ctrl => return Some(false),
            KeyCode::Char('?') => {
                self.help_open = true;
                self.repaint = true; // help covers the preview: clear its image
            }
            KeyCode::Char(']') => self.cycle_set(1),
            KeyCode::Char('[') => self.cycle_set(-1),
            KeyCode::Char('d') if !ctrl => {
                self.display = (self.display + 1) % self.m.displays.len().max(1);
                self.refresh_view();
            }
            KeyCode::Char('n') => self.prompt(Mode::NewSet, String::new()),
            KeyCode::Char('r') => match self.set_key().cloned() {
                Some(key) => self.prompt(Mode::Rename, key),
                None => self.status = tr("no set yet: press n").into(),
            },
            KeyCode::Char('D') if self.set_key().is_some() => self.mode = Mode::ConfirmDelete,
            _ => return None,
        }
        Some(true)
    }

    fn sets_key(&mut self, k: KeyEvent) -> bool {
        self.status.clear();
        match k.code {
            KeyCode::Char('j') | KeyCode::Down => self.cycle_set(1),
            KeyCode::Char('k') | KeyCode::Up => self.cycle_set(-1),
            KeyCode::Char('S') | KeyCode::Esc | KeyCode::Enter => self.sets_open = false,
            _ => return self.shared_key(k).unwrap_or(true),
        }
        true
    }

    fn normal_key(&mut self, k: KeyEvent) -> bool {
        self.status.clear();
        if let Some(keep_going) = self.shared_key(k) {
            return keep_going;
        }
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let page = usize::from(self.list_height / 2).max(1);
        let full = usize::from(self.list_height.saturating_sub(1)).max(1);
        match k.code {
            // Esc backs out of things (a filter); only q quits.
            KeyCode::Esc if !self.filter.is_empty() || self.marked.is_some() => {
                self.filter.clear();
                self.marked = None;
                self.refresh_view();
            }
            KeyCode::Char('h') | KeyCode::Left => self.move_column(-1),
            KeyCode::Char('l') | KeyCode::Right => self.move_column(1),
            KeyCode::Char('j') | KeyCode::Down => self.move_by(1),
            KeyCode::Char('k') | KeyCode::Up => self.move_by(-1),
            KeyCode::Char('d') if ctrl => self.move_by(page as isize),
            KeyCode::Char('u') if ctrl => self.move_by(-(page as isize)),
            // vi/less full pages.
            KeyCode::Char('f') if ctrl => self.move_by(full as isize),
            KeyCode::Char('b') if ctrl => self.move_by(-(full as isize)),
            KeyCode::PageDown => self.move_by(full as isize),
            KeyCode::PageUp => self.move_by(-(full as isize)),
            KeyCode::Char('g') | KeyCode::Home => self.move_by(isize::MIN),
            KeyCode::Char('G') | KeyCode::End => self.move_by(isize::MAX),
            KeyCode::Char(' ') | KeyCode::Enter => self.toggle(),
            KeyCode::Char('J') => self.reorder(1),
            KeyCode::Char('K') => self.reorder(-1),
            KeyCode::Char('S') => self.sets_open = true,
            KeyCode::Char('s') => self.cycle_source(),
            KeyCode::Char('c') => self.start_crop(),
            KeyCode::Char('x') => self.start_hide(),
            KeyCode::Char('o') => {
                self.crop_view = match self.crop_view {
                    View::Plain => View::Frames,
                    View::Frames => View::Shown,
                    View::Shown => View::Plain,
                };
            }
            KeyCode::Char('u') => {
                self.used_only = !self.used_only;
                self.refresh_view();
            }
            KeyCode::Char('/') => self.start_filter(),
            _ => {}
        }
        true
    }

    fn move_column(&mut self, delta: isize) {
        let cols = self.columns();
        let at = cols.iter().position(|&c| c == self.focus).unwrap_or(0);
        self.focus = cols[at.saturating_add_signed(delta).min(cols.len() - 1)];
    }

    /// `/` filters by the focused column: text columns search, mark columns
    /// toggle "only rows with a mark here".
    fn start_filter(&mut self) {
        if self.focus.is_mark() {
            self.marked = if self.marked == Some(self.focus) {
                None
            } else {
                Some(self.focus)
            };
            self.refresh_view();
            return;
        }
        if self.filter_col != self.focus {
            // One text filter at a time: a new column starts a new search.
            self.filter.clear();
            self.filter_col = self.focus;
            self.refresh_view();
        }
        self.prompt(Mode::Filter, self.filter.clone());
    }

    fn move_by(&mut self, delta: isize) {
        if self.view.is_empty() {
            return;
        }
        let last = self.view.len() - 1;
        let cur = self.list.selected().unwrap_or(0);
        // R101: integer overflow is a bug Rust takes seriously (it panics in
        // debug builds). `saturating_add_signed` clamps instead.
        let next = cur.saturating_add_signed(delta).min(last);
        // Bump into either end: beep, like vi and less. Not for g/G.
        if next == cur && delta.unsigned_abs() < usize::MAX / 2 {
            self.bell = true;
        }
        self.list.select(Some(next));
    }

    fn cycle_set(&mut self, step: isize) {
        let n = self.m.sets.len();
        if n > 0 {
            self.set = (self.set as isize + step).rem_euclid(n as isize) as usize;
            self.refresh_view();
        }
    }

    fn cycle_source(&mut self) {
        // R101: `Option` chains read top to bottom: find the current source's
        // position, take the next one, or wrap around to "all" (None).
        let names: Vec<&String> = self.m.sources.keys().collect();
        let next = match &self.source {
            None => names.first().map(|s| s.to_string()),
            Some(cur) => names
                .iter()
                .position(|n| *n == cur)
                .and_then(|i| names.get(i + 1))
                .map(|s| s.to_string()),
        };
        self.source = next;
        self.refresh_view();
    }

    // --- drawing ---

    fn draw(&mut self, f: &mut Frame) {
        let a = areas(f.area(), self.list_width());
        let (left, center, right) = self.header();
        // The count goes in the middle if there's room, else just after the
        // set name, else nowhere: the set and filters matter more.
        let (lw, cw, rw) = (
            left.width() as u16,
            center.width() as u16,
            right.width() as u16,
        );
        let width = a.header.width;
        let centered = width.saturating_sub(cw) / 2;
        let at = if centered >= lw + 2 && centered + cw + 2 <= width.saturating_sub(rw) {
            Some(centered)
        } else if lw + 2 + cw + 2 + rw <= width {
            Some(lw + 2)
        } else {
            None
        };
        f.render_widget(left, a.header);
        f.render_widget(right.right_aligned(), a.header);
        if let Some(x) = at {
            let area = Rect {
                x: a.header.x + x,
                width: cw,
                ..a.header
            };
            f.render_widget(center, area);
        }
        self.draw_list(f, a.columns, a.list);
        let cropping = self.mode == Mode::Crop;
        // In crop mode the image and its frame are all that matter: fade
        // everything else, bold and colors included, so the eye goes there.
        // (j/k move the frame now, not the cursor; the faded list says so.)
        let quiet = self.t.dim.remove_modifier(Modifier::BOLD);
        if cropping {
            f.buffer_mut().set_style(a.side, quiet);
        }
        f.render_widget(
            Block::new()
                .borders(Borders::LEFT)
                .border_style(if cropping { self.t.accent } else { self.t.dim }),
            a.preview,
        );
        self.draw_scrollbar(f, a.list, a.preview);
        if self.help_open {
            // Help gets the whole width, so the preview steps aside.
            let body = a.side.union(a.preview);
            let width = body.width.min(76);
            self.draw_help(f, Rect { width, ..body });
        } else {
            self.draw_preview(f, a.image, a.info);
        }
        if let Some(item) = self.selected()
            && self.target().contains(&item.img)
            && !self.help_open
        {
            f.render_widget(
                Line::styled("*", self.t.good.patch(self.t.member)).centered(),
                a.mark,
            );
        }
        if cropping {
            f.buffer_mut().set_style(a.mark.union(a.info), quiet);
        }
        // The status bar: its background first, then the text over it.
        f.buffer_mut().set_style(a.footer, self.t.bar);
        f.render_widget(self.footer(a.footer_text.width), a.footer_text);
        // The sets panel sits over the list, never over the preview: terminal
        // graphics are drawn on top of text, and would cover it.
        if self.sets_open && !self.help_open {
            self.draw_sets(f, a.side);
        }
    }

    fn draw_sets(&self, f: &mut Frame, area: Rect) {
        let items: Vec<ListItem> = self
            .m
            .sets
            .iter()
            .map(|(key, displays)| {
                let k = crate::manifest::parse_set_key(key);
                let mut spans = vec![Span::raw(k.name)];
                for t in k.tags {
                    spans.push(Span::raw(format!(" #{t}")).style(self.t.dim));
                }
                let counts: Vec<String> = displays
                    .iter()
                    .map(|(d, i)| format!("{d}:{}", i.len()))
                    .collect();
                spans.push(Span::raw(format!("  {}", counts.join(" "))).style(self.t.dim));
                ListItem::new(Line::from(spans))
            })
            .collect();
        let block = Block::bordered()
            .title(tr(" sets "))
            .title_bottom(tr(" j/k pick  n new  r rename  D delete  enter done "));
        let list = List::new(items)
            .block(block)
            .highlight_style(self.t.selected);
        let mut state = ListState::default().with_selected(Some(self.set));
        f.render_widget(Clear, area);
        f.render_stateful_widget(list, area, &mut state);
    }

    fn draw_help(&self, f: &mut Frame, area: Rect) {
        const KEYS: &[(&str, &str)] = &[
            ("j k g G", "move, top, bottom"),
            ("^d ^u / ^f ^b", "half / full page"),
            ("space", "add/remove in set + display"),
            ("J K", "reorder within set"),
            ("h l", "column; / filters by it"),
            ("* ·", "in this set / in another set"),
            ("≈ ~", "looks like one in this set / like another image"),
            ("@", "on this display's wallpaper now (KDE Plasma)"),
            (
                "c",
                "crop: hjkl move (HJKL far), 0 center, space keep + add, esc keep",
            ),
            ("[ ]", "previous/next set"),
            ("S", "sets panel"),
            ("n r D", "new / rename+retag / delete set"),
            (
                "o",
                "view: crop frames on every image, then as screens show it, then off",
            ),
            ("x", "hide this image (listed in palette.toml's [hidden])"),
            ("d", "next display"),
            ("s", "cycle source"),
            ("u", "only this set (in order)"),
            (
                "/",
                "filter; on a mark column: only marked rows; esc clears",
            ),
            ("mouse", "click selects, wheel scrolls"),
            ("q", "quit (syncs if changed)"),
        ];
        let lines: Vec<Line> = KEYS
            .iter()
            .map(|(k, what)| {
                Line::from(vec![
                    Span::raw(format!("{k:>14}  ")).style(self.t.accent),
                    Span::raw(tr(what)),
                ])
            })
            .collect();
        f.render_widget(Clear, area);
        f.render_widget(
            Paragraph::new(lines).block(Block::bordered().title(tr(" keys "))),
            area,
        );
    }

    fn header(&self) -> (Line<'_>, Line<'_>, Line<'_>) {
        let mut spans = Vec::new();
        match self.set_key() {
            Some(key) => {
                let k = crate::manifest::parse_set_key(key);
                spans.push(Span::styled(k.name, self.t.accent.bold()));
                for t in k.tags {
                    spans.push(Span::raw(format!(" #{t}")).style(self.t.dim));
                }
            }
            None => spans.push(Span::raw(tr("no sets")).style(self.t.dim)),
        }
        if let Some(d) = self.display_name() {
            spans.push(Span::raw("  › ").style(self.t.dim));
            spans.push(Span::raw(d.clone()).bold());
            spans.push(Span::raw(format!(" {}", self.m.displays[d].size)).style(self.t.dim));
        }
        // "where am I / how many match", plus the total when filtered.
        let at = self.list.selected().map_or(0, |i| i + 1);
        let mut center =
            vec![Span::raw(format!("{}/{}", count(at), count(self.view.len()))).bold()];
        if self.view.len() != self.items.len() {
            center.push(
                Span::raw(format!("{}{}", tr(" of "), count(self.items.len()))).style(self.t.dim),
            );
        }
        let mut right = Vec::new();
        let mut tag = |text: String| {
            right.push(Span::raw(text).style(self.t.accent));
            right.push(Span::raw("  "));
        };
        if !self.filter.is_empty() {
            tag(format!("/{} in {}", self.filter, self.filter_col.word()));
        }
        if let Some(c) = self.marked {
            tag(format!("only {}", c.word()));
        }
        if self.used_only {
            tag(tr("in set").into());
        }
        match self.crop_view {
            View::Plain => {}
            View::Frames => tag(tr("frames").into()),
            View::Shown => tag(tr("as shown").into()),
        }
        right.push(Span::raw(tr("source: ")).style(self.t.dim));
        right.push(Span::raw(self.source.as_deref().unwrap_or(tr("all"))).bold());
        let right = Line::from(right);
        (Line::from(spans), Line::from(center), right)
    }

    fn draw_list(&mut self, f: &mut Frame, titles: Rect, area: Rect) {
        let target = self.target();
        let used = self.m.referenced_images();
        let display = self.display_name().map(|d| self.m.displays[d].size);
        let all = self.columns();
        let pinned = all.iter().filter(|c| c.is_mark()).count();
        let focus = all.iter().position(|&c| c == self.focus).unwrap_or(0);
        let (strip, marks) = table::visible(&self.col_widths(), pinned, focus, area.width);
        // Blank room between the strip and the marks, so the marks sit at
        // the right edge, next to the preview. `None` stands for it.
        let used_width: u16 = strip.iter().chain(&marks).map(|&(_, w)| w).sum();
        let spacer = area.width.saturating_sub(used_width);
        let cols: Vec<Option<(usize, u16)>> = (strip.into_iter().map(Some))
            .chain(std::iter::once(None))
            .chain(marks.into_iter().map(Some))
            .collect();
        // One cell: text cut to fit, padded, then the column's gap unstyled,
        // so a highlighted title doesn't run into its neighbor.
        let cell = |col: Col, width: u16, text: &str, style: Style| -> [Span<'static>; 2] {
            let room = width.saturating_sub(col.gap());
            let text = table::truncate(text, usize::from(room));
            let pad = usize::from(room);
            let gap = usize::from(width - room);
            [
                Span::styled(format!("{text:<pad$}"), style),
                Span::raw(" ".repeat(gap)),
            ]
        };

        // Column titles: the focused one highlighted, a filtered one underlined.
        let mut head = Vec::new();
        for &col_w in &cols {
            let Some((c, w)) = col_w else {
                head.push(Span::raw(" ".repeat(usize::from(spacer))));
                continue;
            };
            let col = all[c];
            let mut style = if col == self.focus {
                self.t.selected
            } else {
                self.t.member
            };
            let filtered =
                (col == self.filter_col && !self.filter.is_empty()) || self.marked == Some(col);
            if filtered {
                style = style.add_modifier(Modifier::UNDERLINED);
            }
            head.extend(cell(col, w, col.title(), style));
        }
        f.render_widget(Line::from(head), titles);

        let items: Vec<ListItem> = self
            .view
            .iter()
            .map(|&i| {
                let it = &self.items[i];
                let pos = target.iter().position(|t| *t == it.img);
                // Green: in this set. Yellow: in another set. Gray: in none.
                let (member, mark_style) = if pos.is_some() {
                    (
                        self.t.good.patch(self.t.member),
                        self.t.good.patch(self.t.member),
                    )
                } else if used.contains(&it.img) {
                    (self.t.ok, self.t.ok)
                } else {
                    (self.t.dim, self.t.dim)
                };
                let mut spans = Vec::new();
                for &col_w in &cols {
                    let Some((c, w)) = col_w else {
                        spans.push(Span::raw(" ".repeat(usize::from(spacer))));
                        continue;
                    };
                    let col = all[c];
                    // Plain ASCII/Latin-1 marks, plus U+2248, which is in the
                    // standard fonts of every desktop. Some fonts ship blank
                    // glyphs for fancier symbols like U+25CF, and those never
                    // fall back.
                    let (text, style): (String, Style) = match col {
                        Col::Set => match pos {
                            Some(n) if self.used_only => {
                                (format!("{:>1$}", n + 1, usize::from(w - 1)), mark_style)
                            }
                            Some(_) => ("*".into(), mark_style),
                            None if used.contains(&it.img) => ("·".into(), mark_style),
                            None => (String::new(), Style::new()),
                        },
                        Col::Dup => {
                            if self.twins.contains_key(&i) {
                                // Red: you already have this picture.
                                ("≈".into(), self.t.bad)
                            } else if self.loose.contains_key(&i) {
                                ("~".into(), self.t.dim)
                            } else {
                                (String::new(), Style::new())
                            }
                        }
                        Col::Wall if self.on_wallpaper(it) => {
                            ("@".into(), self.t.accent.patch(self.t.member))
                        }
                        Col::Wall => (String::new(), Style::new()),
                        Col::Name => (it.name.clone(), member),
                        Col::Source => (it.dir.clone(), self.t.dim),
                        Col::Size => match (self.dims(i), display) {
                            (Some((iw, ih)), Some(d)) => {
                                let style = match self.fit(i, iw, ih, d).level {
                                    Level::Good => self.t.good,
                                    Level::Ok => self.t.ok,
                                    Level::Bad => self.t.bad,
                                };
                                (format!("{iw}x{ih}"), style)
                            }
                            _ => (self.cell_text(i, Col::Size), self.t.dim),
                        },
                    };
                    spans.extend(cell(col, w, &text, style));
                }
                ListItem::new(Line::from(spans))
            })
            .collect();
        let list = List::new(items).highlight_style(self.t.selected);
        f.render_stateful_widget(list, area, &mut self.list);
    }

    /// Scroll indicator drawn *on* the preview's left border: the border is
    /// the track, and only the thumb stands out.
    fn draw_scrollbar(&self, f: &mut Frame, list: Rect, border: Rect) {
        // `offset()` (first visible row) was updated when the list rendered.
        let height = usize::from(list.height);
        if self.view.len() > height {
            let bar_area = Rect {
                y: list.y,
                width: 1,
                height: list.height,
                ..border
            };
            let mut state = ScrollbarState::new(self.view.len() - height + 1)
                .viewport_content_length(height)
                .position(self.list.offset());
            let bar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .begin_symbol(None)
                .end_symbol(None)
                .track_symbol(Some("│"))
                .track_style(self.t.dim)
                .thumb_symbol("┃")
                .thumb_style(self.t.accent);
            f.render_stateful_widget(bar, bar_area, &mut state);
        }
    }

    fn draw_preview(&self, f: &mut Frame, image: Rect, info: Rect) {
        let Some(item) = self.selected() else { return };
        let Some(key) = self.preview_key(image) else {
            return;
        };

        if let Some((_, thumb)) = self.thumbs.iter().find(|(k, _)| *k == key) {
            // Center the image in its area.
            let s = thumb.protocol.size();
            let x = image.x + image.width.saturating_sub(s.width) / 2;
            let y = image.y + image.height.saturating_sub(s.height) / 2;
            let at = Rect::new(x, y, s.width.min(image.width), s.height.min(image.height));
            f.render_widget(Image::new(&thumb.protocol), at);

            let (w, h) = thumb.dims;
            let lines = vec![
                Line::from(vec![
                    Span::raw(format!("{w}x{h}  ")).bold(),
                    Span::raw(item.id.as_str()).style(self.t.dim),
                ]),
                self.fit_line(w, h),
                self.membership(&item.img, self.selected_twin(), self.selected_loose()),
            ];
            f.render_widget(Paragraph::new(lines), info);
        } else {
            let msg = match &self.failed {
                Some((k, e)) if *k == key => Line::raw(e.as_str()).style(self.t.bad),
                _ => {
                    // Plain ASCII: some fonts ship blank braille and circles.
                    let spin = ["|", "/", "-", "\\"];
                    let tick = (self.started.elapsed().as_millis() / 120) as usize;
                    Line::raw(format!("{} {}", spin[tick % spin.len()], tr("loading")))
                        .style(self.t.dim)
                }
            };
            // In the middle of where the image will be.
            let mid = image.height / 2;
            let area = Rect {
                y: image.y + mid,
                height: image.height - mid,
                ..image
            };
            f.render_widget(
                Paragraph::new(msg)
                    .centered()
                    .wrap(ratatui::widgets::Wrap { trim: true }),
                area,
            );
        }
    }

    /// "main: crops 25% · tv: fits", each colored by how well it fits.
    fn fit_line(&self, w: u32, h: u32) -> Line<'_> {
        let current = self.display_name();
        let mut spans = Vec::new();
        for (name, display) in &self.m.displays {
            let size = &display.size;
            if !spans.is_empty() {
                spans.push(Span::raw(" · ").style(self.t.dim));
            }
            let fit = match self.selected_index() {
                Some(i) => self.fit(i, w, h, *size),
                None => Fit::of(w, h, *size),
            };
            let (style, word) = match fit.level {
                Level::Good => (self.t.good, ""),
                Level::Ok => (self.t.ok, " (ok)"),
                Level::Bad => (self.t.bad, " (bad)"),
            };
            let word = if self.t.plain { word } else { "" };
            let mut span = Span::styled(format!("{name}: {fit}{word}"), style);
            if Some(name) == current {
                span = span.bold();
            }
            spans.push(span);
        }
        Line::from(spans)
    }

    /// "Nord: main · Catppuccin Mocha: tv"
    fn membership(&self, img: &ImageRef, twin: Option<&Item>, loose: Option<&Item>) -> Line<'_> {
        let mut spans = Vec::new();
        if let Some(t) = twin {
            spans.push(Span::styled(format!("≈ looks like {}  ", t.id), self.t.bad));
        } else if let Some(t) = loose {
            spans.push(Span::styled(format!("~ looks like {}  ", t.id), self.t.dim));
        }
        let mut parts = Vec::new();
        for (key, displays) in &self.m.sets {
            for (d, imgs) in displays {
                if imgs.contains(img) {
                    parts.push(format!("{}: {d}", crate::manifest::parse_set_key(key).name));
                }
            }
        }
        spans.push(Span::raw(parts.join(" · ")).style(self.t.dim));
        Line::from(spans)
    }

    fn footer(&self, width: u16) -> Line<'_> {
        match self.mode {
            Mode::Filter => Line::from(vec![
                Span::raw(format!("/ in {}: ", self.filter_col.word())).style(self.t.key),
                Span::raw(format!("{}▏", self.input)),
                Span::raw(tr("   enter keeps it, esc clears")),
            ]),
            Mode::NewSet | Mode::Rename => Line::from(vec![
                Span::raw(tr(if self.mode == Mode::NewSet {
                    "new set: "
                } else {
                    "rename: "
                }))
                .style(self.t.accent),
                Span::raw(format!("{}▏", self.input)),
                Span::raw(tr("   Name #tag #tag")).style(self.t.dim),
            ]),
            Mode::ConfirmHide => Line::from(vec![
                Span::raw(tr("hide ")).style(self.t.bad),
                Span::raw(self.selected().map_or("", |i| i.id.as_str())),
                Span::raw(tr("? enter hides, esc cancels")).style(self.t.bad),
                Span::raw(tr("   (to unhide: wpal config)")).style(self.t.dim),
            ]),
            Mode::ConfirmDelete => Line::from(vec![
                Span::raw(tr("delete ")).style(self.t.bad),
                Span::raw(self.set_key().map_or("", String::as_str)),
                Span::raw(tr("? y/n")).style(self.t.bad),
            ]),
            // Loud on purpose: a mode you can't see is a mode you can't leave.
            Mode::Crop => Line::from(vec![
                Span::raw(" CROP ").style(
                    self.t
                        .accent
                        .add_modifier(Modifier::REVERSED | Modifier::BOLD),
                ),
                Span::raw(format!("  {:.2}, {:.2}", self.crop.x, self.crop.y)),
                Span::raw(tr(match self.crop_axes() {
                    (true, false) => "   h l move  H L far  0 center",
                    (false, true) => "   j k move  J K far  0 center",
                    _ => "   hjkl move  HJKL far  0 center",
                }))
                .style(self.t.dim),
                Span::raw(tr("   space: keep + add to set  esc: keep")).style(self.t.accent),
            ]),
            Mode::Normal if !self.status.is_empty() => Line::raw(self.status.as_str()),
            Mode::Normal => self.hints(width),
        }
    }
}

impl App<'_> {
    /// The status bar's key reminders, as many as fit, least useful
    /// dropped first. `?` and `q` always stay, so you can't get stuck.
    fn hints(&self, width: u16) -> Line<'_> {
        // A filter hides rows: say so where the eye goes for keys, and how
        // to get them back.
        let filtered = !self.filter.is_empty() || self.marked.is_some();
        // (key, what it does, how much it matters)
        let mut hints: Vec<(&str, &str, u8)> = vec![
            ("space", "add/remove", 9),
            ("c", "crop", 4),
            ("o", "view", 1),
            ("x", "hide", 0),
            ("[ ]", "set", 6),
            ("S", "sets", 2),
            ("d", "display", 5),
            ("s", "source", 7),
            ("h l", "column", 3),
            ("/", if filtered { "filtered" } else { "filter" }, 8),
            ("?", "keys", 10),
            ("q", "quit", 10),
        ];
        if filtered {
            hints.insert(9, ("esc", "unfilter", 9));
        }
        let sizes: Vec<(usize, u8)> = hints
            .iter()
            .map(|(k, what, rank)| (k.chars().count() + 1 + tr(what).chars().count(), *rank))
            .collect();
        let keep = table::hints_that_fit(&sizes, 2, usize::from(width));
        let mut spans = Vec::new();
        for (n, &i) in keep.iter().enumerate() {
            let (k, what, _) = hints[i];
            if n > 0 {
                spans.push(Span::raw("  "));
            }
            let loud = filtered && (k == "/" || k == "esc");
            // On the bar's own background: reversed accent reads on any theme.
            let style = if loud {
                self.t
                    .accent
                    .add_modifier(Modifier::REVERSED | Modifier::BOLD)
            } else {
                Style::new()
            };
            spans.push(Span::styled(k, if loud { style } else { self.t.key }));
            spans.push(Span::styled(format!(" {}", tr(what)), style));
        }
        Line::from(spans)
    }
}

/// What's on each screen's wallpaper now, as image ids per screen. None if
/// we can't ask (not KDE Plasma, or it didn't answer): then browse has no
/// `@` column at all, rather than one that's always empty.
fn live_wallpapers(m: &Manifest) -> Option<HashMap<String, HashSet<String>>> {
    let showing = crate::kde::Kde::detect()?.showing().ok()?;
    let root = crate::applied::root().ok()?;
    Some(
        (m.displays.iter())
            .filter(|(_, d)| d.span.is_empty()) // spans live in their members
            .map(|(name, _)| {
                let ids = crate::applied::live(&root, name, &showing);
                (name.clone(), ids.into_iter().collect())
            })
            .collect(),
    )
}

/// Write via a temp file + rename, so a crash never leaves half a config.
/// Follows symlinks first, so a symlinked palette.toml stays a symlink.
fn write_atomic(path: &Path, text: &str) -> Result<()> {
    let real = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let tmp = real.with_extension("toml.tmp");
    fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
    fs::rename(&tmp, &real).with_context(|| format!("replacing {}", real.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::Size as Px;

    #[test]
    fn cut_view_keeps_only_what_screens_show() {
        // 100x50, left half red, right half blue; anchored left on a square.
        let img = DynamicImage::ImageRgba8(image::RgbaImage::from_fn(100, 50, |x, _| {
            if x < 50 {
                Rgba([255, 0, 0, 255])
            } else {
                Rgba([0, 0, 255, 255])
            }
        }));
        let out = cut_view(
            &img,
            &crop::Layout::single(Px { w: 50, h: 50 }),
            Anchor { x: 0.0, y: 0.5 },
        );
        assert_eq!((out.width(), out.height()), (50, 50));
        assert_eq!(out.to_rgba8().get_pixel(49, 25).0, [255, 0, 0, 255]);
        // Two square screens with a gap: both halves, black between them.
        let span = crop::Layout::row(&[Px { w: 25, h: 25 }, Px { w: 25, h: 25 }], 10);
        let out = cut_view(&img, &span, Anchor::CENTER).to_rgba8();
        let (w, h) = out.dimensions();
        assert!(w > h);
        assert_eq!(out.get_pixel(0, h / 2).0, [255, 0, 0, 255]);
        assert_eq!(out.get_pixel(w / 2, h / 2).0, [0, 0, 0, 255]);
        assert_eq!(out.get_pixel(w - 1, h / 2).0, [0, 0, 255, 255]);
    }

    #[test]
    fn frame_dims_what_gets_cut() {
        // 100x50 image on a square screen, anchored left: keep x 0..50.
        let img = DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            100,
            50,
            Rgba([200, 100, 50, 255]),
        ));
        let layout = crop::Layout::single(Px { w: 50, h: 50 });
        let out = draw_frame(&img, &layout, Anchor { x: 0.0, y: 0.5 }).to_rgba8();
        assert_eq!(out.get_pixel(25, 25).0, [200, 100, 50, 255]); // kept
        assert_eq!(out.get_pixel(75, 25).0, [60, 30, 15, 255]); // dimmed
        assert_eq!(out.get_pixel(0, 25).0, [255, 255, 255, 255]); // outline
        assert_eq!(out.get_pixel(49, 25).0, [255, 255, 255, 255]);
    }
}
