//! Dank PDF (Rust) - tiny, top-bar-less PDF viewer for Hyprland / DankMaterialShell.
//!
//! * Every tool lives in the left sidebar (Tools / Pages tabs), collapsible (Ctrl+B).
//! * Eased wheel scrolling with an adjustable **scroll sensitivity** slider.
//! * Pages tab: thumbnails + checkboxes -> **remove pages** or **extract to a new PDF**.
//! * Only visible tiles are rendered (+ a small look-ahead), byte-bounded cache, live reload on file change.

use gtk::{cairo, gdk, gio, glib, prelude::*};
use serde::{Deserialize, Serialize};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet, VecDeque},
    f64::consts::PI,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Condvar, Mutex},
};

const APP_ID: &str = "io.dankpdf.Viewer";
const APP_NAME: &str = "Dank PDF";
const MARGIN: f64 = 16.0;
const GAP: f64 = 12.0;
const EXPANDED_W: i32 = 252;
const COLLAPSED_W: i32 = 54;
const CACHE_BYTES: usize = 96 * 1024 * 1024; // hard cap for rendered tiles
const TRIM_SLACK: usize = 16 * 1024 * 1024; // extra kept beyond the working set once idle
const TILE: i32 = 768; // logical px edge of a tile (only used for big pages)
const WHOLE_MAX_BYTES: f64 = 16.0 * 1048576.0; // pages smaller than this stay one texture
const THUMB_W: i32 = 130;
const WHEEL_STEP: f64 = 150.0;
const WHEEL_ACCEL: f64 = 0.40;
const EASE_TAU: f64 = 0.065;
const TOUCHPAD_GAIN: f64 = 2.2;
const FLING_DECAY: f64 = 2.2; // kinetic glide: lower = longer

// ------------------------------------------------- GPU page canvas widget --
// A tiny custom widget: pages are drawn as GPU textures through GtkSnapshot, so
// scrolling only moves render nodes (no CPU rasterisation per frame).
mod pagecanvas {
    use gtk::{glib, prelude::*, subclass::prelude::*};
    use std::cell::RefCell;

    mod imp {
        use super::*;

        #[derive(Default)]
        pub struct PageCanvas {
            pub paint: RefCell<Option<Box<dyn Fn(&gtk::Snapshot, f64, f64)>>>,
            pub resize: RefCell<Option<Box<dyn Fn()>>>,
        }

        #[glib::object_subclass]
        impl ObjectSubclass for PageCanvas {
            const NAME: &'static str = "DankPageCanvas";
            type Type = super::PageCanvas;
            type ParentType = gtk::Widget;
        }

        impl ObjectImpl for PageCanvas {}

        impl WidgetImpl for PageCanvas {
            fn snapshot(&self, snapshot: &gtk::Snapshot) {
                let obj = self.obj();
                if let Some(f) = self.paint.borrow().as_ref() {
                    f(snapshot, obj.width() as f64, obj.height() as f64);
                }
            }
            fn size_allocate(&self, width: i32, height: i32, baseline: i32) {
                self.parent_size_allocate(width, height, baseline);
                if let Some(f) = self.resize.borrow().as_ref() {
                    f();
                }
            }
        }
    }

    glib::wrapper! {
        pub struct PageCanvas(ObjectSubclass<imp::PageCanvas>) @extends gtk::Widget;
    }

    impl PageCanvas {
        pub fn new() -> Self {
            let w: Self = glib::Object::new();
            w.set_hexpand(true);
            w.set_vexpand(true);
            w.set_focusable(true);
            w.set_overflow(gtk::Overflow::Hidden);
            w
        }
        pub fn set_painter(&self, f: impl Fn(&gtk::Snapshot, f64, f64) + 'static) {
            *self.imp().paint.borrow_mut() = Some(Box::new(f));
        }
        pub fn set_on_resize(&self, f: impl Fn() + 'static) {
            *self.imp().resize.borrow_mut() = Some(Box::new(f));
        }
    }
}
use pagecanvas::PageCanvas as Canvas;

fn grect(x: f64, y: f64, w: f64, h: f64) -> gtk::graphene::Rect {
    gtk::graphene::Rect::new(x as f32, y as f32, w as f32, h as f32)
}

// ------------------------------------------------------------------ config --
#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
struct Config {
    sensitivity: f64,
    expanded: bool,
    tab: String,
    pages: HashMap<String, usize>,
}

impl Default for Config {
    fn default() -> Self {
        Config { sensitivity: 2.0, expanded: false, tab: "tools".into(), pages: HashMap::new() }
    }
}

fn config_home() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config"))
}

fn state_file() -> PathBuf {
    config_home().join("dank-pdf").join("state.json")
}

fn load_config() -> Config {
    std::fs::read_to_string(state_file())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_config(cfg: &Config) {
    let p = state_file();
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(s) = serde_json::to_string(cfg) {
        let _ = std::fs::write(p, s);
    }
}

// ------------------------------------------------------------------- theme --
struct Pal {
    canvas: String,
    panel: String,
    fg: String,
    accent: String,
    on_accent: String,
}

fn palette() -> Pal {
    let mut colors: HashMap<String, String> = HashMap::new();
    for sub in ["gtk-4.0", "gtk-3.0"] {
        let path = config_home().join(sub).join("dank-colors.css");
        if let Ok(text) = std::fs::read_to_string(path) {
            for line in text.lines() {
                if let Some(rest) = line.trim().strip_prefix("@define-color ") {
                    let mut it = rest.splitn(2, char::is_whitespace);
                    if let (Some(k), Some(v)) = (it.next(), it.next()) {
                        colors.insert(k.to_string(), v.trim().trim_end_matches(';').trim().to_string());
                    }
                }
            }
            break;
        }
    }
    let pick = |keys: &[&str], default: &str| -> String {
        for k in keys {
            let mut val = colors.get(*k).cloned();
            let mut hops = 0;
            while let Some(v) = val.clone() {
                if let (true, true) = (v.starts_with('@'), hops < 6) {
                    val = colors.get(&v[1..]).cloned();
                    hops += 1;
                } else {
                    break;
                }
            }
            if let Some(v) = val {
                if gdk::RGBA::parse(v.as_str()).is_ok() {
                    return v;
                }
            }
        }
        default.to_string()
    };
    Pal {
        canvas: pick(&["view_bg_color", "surface_dim", "background", "window_bg_color"], "#141218"),
        panel: pick(
            &["sidebar_bg_color", "headerbar_bg_color", "card_bg_color", "surface_container", "surface", "window_bg_color"],
            "#1d1b20",
        ),
        fg: pick(&["window_fg_color", "view_fg_color", "on_surface", "on_background"], "#e6e0e9"),
        accent: pick(&["accent_bg_color", "accent_color", "primary"], "#d0bcff"),
        on_accent: pick(&["accent_fg_color", "on_primary"], "#381e72"),
    }
}

fn alpha(c: &str, a: f32) -> String {
    let c = gdk::RGBA::parse(c).unwrap_or(gdk::RGBA::WHITE);
    format!(
        "rgba({},{},{},{:.2})",
        (c.red() * 255.0).round(),
        (c.green() * 255.0).round(),
        (c.blue() * 255.0).round(),
        a
    )
}

fn build_css(p: &Pal) -> String {
    let (fg, acc, onacc, panel) = (&p.fg, &p.accent, &p.on_accent, &p.panel);
    format!(
        r#"
window.dp-window {{ background: {canvas}; }}
.dp-sidebar {{ background: {panel}; color: {fg}; padding: 6px; border-right: 1px solid {l10}; }}
.dp-sidebar button, .dp-float button {{ background: transparent; color: {fg}; border: none; box-shadow: none;
    min-height: 0; min-width: 0; padding: 7px 9px; border-radius: 12px; }}
.dp-sidebar button:hover, .dp-float button:hover {{ background: {l10}; }}
.dp-sidebar button:checked, .dp-sidebar stackswitcher button:checked {{ background: {a28}; color: {acc}; }}
.dp-danger {{ color: #ffb4ab; }}
.dp-sidebar entry, .dp-float entry, .dp-float searchentry {{ background: {l08}; color: {fg}; border: none;
    box-shadow: none; border-radius: 12px; min-height: 0; padding: 5px 8px; }}
.dp-section {{ font-size: 9pt; font-weight: 700; letter-spacing: 1px; opacity: .55; margin: 10px 4px 2px 4px; }}
.dp-sidebar scrolledwindow, .dp-sidebar scrolledwindow viewport, .dp-pages, .dp-pages row {{ background: transparent; }}
.dp-pages row {{ border-radius: 10px; padding: 5px 4px; margin: 1px 0; color: {fg}; }}
.dp-pages row:hover {{ background: {l08}; }}
.dp-pages row:selected {{ background: {a28}; color: {fg}; }}
.dp-mini {{ font-size: 9pt; opacity: .85; margin: 2px 0; }}
.dp-hint {{ opacity: .55; color: {fg}; }}
.dp-float {{ background: {panel}; color: {fg}; border-radius: 18px; padding: 6px 8px;
    border: 1px solid {l14}; margin: 14px; box-shadow: 0 8px 28px rgba(0,0,0,.45); }}
.dp-toast {{ background: {acc}; color: {onacc}; border-radius: 14px; padding: 8px 18px; margin: 0 0 22px 0;
    font-weight: 600; box-shadow: 0 6px 20px rgba(0,0,0,.4); }}
scrollbar {{ background: transparent; }}
scrollbar slider {{ background: {l35}; border-radius: 8px; min-width: 7px; min-height: 7px; }}
scrollbar slider:hover {{ background: {l60}; }}
"#,
        canvas = p.canvas,
        panel = panel,
        fg = fg,
        acc = acc,
        onacc = onacc,
        l08 = alpha(fg, 0.08),
        l10 = alpha(fg, 0.10),
        l14 = alpha(fg, 0.14),
        l35 = alpha(fg, 0.35),
        l60 = alpha(fg, 0.60),
        a28 = alpha(acc, 0.28),
    )
}

// --------------------------------------------------------------- rendering --
/// Tile grid of a page of `pw`x`ph` logical px: small pages are a single tile.
fn tile_grid(pw: f64, ph: f64, sf: i32) -> (i32, i32) {
    if pw * ph * (sf * sf) as f64 * 4.0 <= WHOLE_MAX_BYTES {
        (1, 1)
    } else {
        let t = TILE as f64;
        (((pw / t).ceil() as i32).max(1), ((ph / t).ceil() as i32).max(1))
    }
}

/// Logical rect (x, y, w, h) of tile (tx, ty) inside a page. tx < 0 means "whole page".
fn tile_rect(pw: f64, ph: f64, tx: i32, ty: i32) -> (f64, f64, f64, f64) {
    if tx < 0 || ty < 0 {
        return (0.0, 0.0, pw, ph);
    }
    let t = TILE as f64;
    let (x0, y0) = (tx as f64 * t, ty as f64 * t);
    (x0, y0, (pw - x0).min(t), (ph - y0).min(t))
}

/// Whole page (thumbnails, export).
fn render_surface(
    doc: &poppler::Document,
    i: usize,
    zoom: f64,
    rot: i32,
    invert: bool,
    sf: i32,
) -> Option<cairo::ImageSurface> {
    render_tile(doc, i, zoom, rot, invert, sf, -1, -1)
}

/// Render one tile (or the whole page when tx/ty < 0) at exactly zoom*sf device pixels.
fn render_tile(
    doc: &poppler::Document,
    i: usize,
    zoom: f64,
    rot: i32,
    invert: bool,
    sf: i32,
    tx: i32,
    ty: i32,
) -> Option<cairo::ImageSurface> {
    let page = doc.page(i as i32)?;
    let (w, h) = page.size();
    let (rw, rh) = if rot % 180 != 0 { (h, w) } else { (w, h) };
    let pw = (rw * zoom - 1e-6).ceil().max(1.0);
    let ph = (rh * zoom - 1e-6).ceil().max(1.0);
    let (tx, ty) = if tile_grid(pw, ph, sf) == (1, 1) { (-1, -1) } else { (tx, ty) };
    let (x0, y0, tw, th) = tile_rect(pw, ph, tx, ty);
    let surf = cairo::ImageSurface::create(cairo::Format::ARgb32, tw as i32 * sf, th as i32 * sf).ok()?;
    {
        let cr = cairo::Context::new(&surf).ok()?;
        cr.set_source_rgb(1.0, 1.0, 1.0);
        cr.paint().ok()?;
        let z = zoom * sf as f64;
        cr.translate(-x0 * sf as f64, -y0 * sf as f64);
        match rot {
            90 => {
                cr.translate(h * z, 0.0);
                cr.rotate(PI / 2.0);
            }
            180 => {
                cr.translate(w * z, h * z);
                cr.rotate(PI);
            }
            270 => {
                cr.translate(0.0, w * z);
                cr.rotate(3.0 * PI / 2.0);
            }
            _ => {}
        }
        cr.scale(z, z);
        page.render(&cr);
        if invert {
            cr.identity_matrix();
            cr.set_operator(cairo::Operator::Difference);
            cr.set_source_rgb(1.0, 1.0, 1.0);
            cr.paint().ok()?;
        }
    }
    surf.set_device_scale(sf as f64, sf as f64);
    Some(surf)
}

// ---------------------------------------------------- background renderer --
// A worker thread owns its own Poppler document, renders pages off the UI
// thread and sends back raw pixels. The UI thread only ever paints cached
// surfaces, so scrolling never waits on Poppler.
#[derive(Clone)]
struct Job {
    gen: u64,
    page: usize,
    tx: i32, // tile column, -1 = whole page
    ty: i32,
    zoom: f64,
    rot: i32,
    invert: bool,
    sf: i32,
}

impl Job {
    fn key(&self) -> Key {
        (self.page, self.tx, self.ty, (self.zoom * 1000.0).round() as i32, self.rot, self.invert, self.sf)
    }
}

struct Done {
    job: Job,
    data: Vec<u8>,
    w: i32,
    h: i32,
    stride: i32,
}

struct Inner {
    path: Option<PathBuf>,
    gen: u64,
    jobs: VecDeque<Job>,
}

/// Job queue shared by all render threads; the newest request list replaces the old one.
struct Shared {
    m: Mutex<Inner>,
    cv: Condvar,
}

impl Shared {
    fn new() -> Arc<Shared> {
        Arc::new(Shared {
            m: Mutex::new(Inner { path: None, gen: 0, jobs: VecDeque::new() }),
            cv: Condvar::new(),
        })
    }
    fn set_doc(&self, p: PathBuf, gen: u64) {
        let mut g = self.m.lock().unwrap();
        g.path = Some(p);
        g.gen = gen;
        g.jobs.clear();
        drop(g);
        self.cv.notify_all();
    }
    fn submit(&self, jobs: Vec<Job>) {
        let mut g = self.m.lock().unwrap();
        g.jobs = jobs.into();
        drop(g);
        self.cv.notify_all();
    }
}

fn worker(sh: Arc<Shared>, tx: async_channel::Sender<Done>) {
    let mut doc: Option<poppler::Document> = None;
    let mut loaded = 0u64;
    loop {
        let (job, path, gen) = {
            let mut g = sh.m.lock().unwrap();
            loop {
                if let Some(j) = g.jobs.pop_front() {
                    break (j, g.path.clone(), g.gen);
                }
                g = sh.cv.wait(g).unwrap();
            }
        };
        if job.gen != gen {
            continue;
        }
        if loaded != gen || doc.is_none() {
            doc = path
                .and_then(|p| glib::filename_to_uri(&p, None).ok())
                .and_then(|u| poppler::Document::from_file(&u, None).ok());
            loaded = gen;
        }
        let Some(d) = &doc else { continue };
        if let Some(mut surf) = render_tile(d, job.page, job.zoom, job.rot, job.invert, job.sf, job.tx, job.ty) {
            surf.flush();
            let (w, h, stride) = (surf.width(), surf.height(), surf.stride());
            let bytes = surf.data().ok().map(|b| b.to_vec());
            if let Some(data) = bytes {
                if tx.send_blocking(Done { job, data, w, h, stride }).is_err() {
                    return;
                }
            }
        }
    }
}

// ----------------------------------------------------------- page editing --
/// Delete the given 1-based pages and write the result to `dst` (atomic rename).
fn write_without_pages(src: &Path, dst: &Path, remove: &[u32]) -> Result<(), String> {
    let mut d = lopdf::Document::load(src).map_err(|e| e.to_string())?;
    d.delete_pages(remove);
    d.prune_objects();
    d.renumber_objects();
    let tmp = dst.with_extension("pdf.dankpdf-tmp");
    d.save(&tmp).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, dst).map_err(|e| e.to_string())
}

// ------------------------------------------------------------------- state --
#[derive(Clone, Copy, PartialEq)]
enum Fit {
    Width,
    Page,
    Free,
}

type Key = (usize, i32, i32, i32, i32, bool, i32); // page, tile x, tile y (-1 = whole page), zoom*1000, rot, invert, sf
type Hit = (usize, f64, f64, f64, f64); // page, x1, y1, x2, y2 (top-left origin, points)

struct State {
    doc: Option<poppler::Document>,
    path: Option<PathBuf>,
    sizes: Vec<(f64, f64)>,
    tops: Vec<f64>,
    total_w: f64,
    total_h: f64,
    zoom: f64,
    fit: Fit,
    rot: i32,
    invert: bool,
    cur: usize,
    pending: Option<usize>,
    target: Option<f64>,
    cache: Vec<(Key, gdk::Texture, usize)>,
    cache_bytes: usize,
    hits: Vec<Hit>,
    hit_idx: Option<usize>,
    selected: HashSet<usize>,
    cfg: Config,
    gen: u64,
    last_sig: Vec<Key>,
    last_vy: f64,
    vel: (f64, f64),
}

impl State {
    fn n(&self) -> usize {
        self.sizes.len()
    }
    fn rdim(&self, i: usize) -> (f64, f64) {
        let (w, h) = self.sizes[i];
        if self.rot % 180 != 0 { (h, w) } else { (w, h) }
    }
    fn px(&self, i: usize) -> (f64, f64) {
        let (w, h) = self.rdim(i);
        ((w * self.zoom - 1e-6).ceil().max(1.0), (h * self.zoom - 1e-6).ceil().max(1.0))
    }
    fn page_at(&self, y: f64) -> usize {
        if self.tops.is_empty() {
            return 0;
        }
        self.tops.partition_point(|&t| t <= y).saturating_sub(1).min(self.n() - 1)
    }
    fn apply_fit(&mut self, w: f64, h: f64) {
        if self.n() == 0 {
            return;
        }
        let (aw, ah) = ((w - 2.0 * MARGIN).max(50.0), (h - 2.0 * MARGIN).max(50.0));
        match self.fit {
            Fit::Width => {
                let r = (0..self.n()).map(|i| self.rdim(i).0).fold(1.0, f64::max);
                self.zoom = (aw / r).clamp(0.1, 8.0);
            }
            Fit::Page => {
                let (pw, ph) = self.rdim(self.cur.min(self.n() - 1));
                self.zoom = (aw / pw).min(ah / ph).clamp(0.1, 8.0);
            }
            Fit::Free => {}
        }
    }
    fn layout(&mut self) {
        let mut y = MARGIN;
        let mut maxw: f64 = 0.0;
        self.tops.clear();
        for i in 0..self.n() {
            let (pw, ph) = self.px(i);
            self.tops.push(y);
            y += ph + GAP;
            maxw = maxw.max(pw);
        }
        self.total_h = y - GAP + MARGIN;
        self.total_w = maxw + 2.0 * MARGIN;
    }
    /// page space (points, unrotated, top-left origin) -> pixels within the rotated page
    fn from_page(&self, i: usize, x: f64, y: f64) -> (f64, f64) {
        let z = self.zoom;
        let (w, h) = self.sizes[i];
        match self.rot {
            90 => ((h - y) * z, x * z),
            180 => ((w - x) * z, (h - y) * z),
            270 => (y * z, (w - x) * z),
            _ => (x * z, y * z),
        }
    }
    fn key(&self, i: usize, tx: i32, ty: i32, sf: i32) -> Key {
        (i, tx, ty, (self.zoom * 1000.0).round() as i32, self.rot, self.invert, sf)
    }
    fn cache_get(&mut self, k: &Key) -> Option<gdk::Texture> {
        let pos = self.cache.iter().position(|e| &e.0 == k)?;
        let e = self.cache.remove(pos);
        let t = e.1.clone();
        self.cache.push(e);
        Some(t)
    }
    fn cache_put(&mut self, k: Key, t: gdk::Texture) {
        let bytes = (t.width() * t.height() * 4) as usize;
        self.cache_bytes += bytes;
        self.cache.push((k, t, bytes));
        while self.cache_bytes > CACHE_BYTES && self.cache.len() > 1 {
            let (_, _, b) = self.cache.remove(0);
            self.cache_bytes -= b;
        }
    }
    fn cache_clear(&mut self) {
        self.cache.clear();
        self.cache_bytes = 0;
        self.last_sig.clear();
    }
    /// Once everything wanted is rendered, drop tiles that are no longer needed
    /// (oldest first) so memory falls back to the working set + a little slack.
    fn trim_to(&mut self, wanted: &HashSet<Key>, slack: usize) {
        let keep: usize = self.cache.iter().filter(|e| wanted.contains(&e.0)).map(|e| e.2).sum();
        let limit = keep + slack;
        let mut i = 0;
        while self.cache_bytes > limit && i < self.cache.len() {
            if wanted.contains(&self.cache[i].0) {
                i += 1;
                continue;
            }
            let (_, _, b) = self.cache.remove(i);
            self.cache_bytes -= b;
        }
    }
    /// Nearest-zoom whole-page render of page `i`, shown only while zooming until the sharp one lands.
    fn stale(&self, i: usize, sf: i32) -> Option<gdk::Texture> {
        let mut best: Option<(f64, &gdk::Texture)> = None;
        for (k, s, _) in &self.cache {
            if k.0 == i && k.1 < 0 && k.4 == self.rot && k.5 == self.invert && k.6 == sf {
                let d = (k.3 as f64 - self.zoom * 1000.0).abs();
                if best.map_or(true, |b| d < b.0) {
                    best = Some((d, s));
                }
            }
        }
        best.map(|b| b.1.clone())
    }
}

// ---------------------------------------------------------------------- UI --
struct Ui {
    win: gtk::ApplicationWindow,
    area: Canvas,
    vadj: gtk::Adjustment,
    hadj: gtk::Adjustment,
    hbar: gtk::Scrollbar,
    st: RefCell<State>,
    canvas: gdk::RGBA,
    // sidebar
    side: gtk::Box,
    switcher: gtk::StackSwitcher,
    stack: gtk::Stack,
    mini: gtk::Label,
    expanded: Cell<bool>,
    page_entry: gtk::Entry,
    total_lbl: gtk::Label,
    zoom_lbl: gtk::Label,
    list: gtk::ListBox,
    checks: RefCell<Vec<gtk::CheckButton>>,
    sel_lbl: gtk::Label,
    thumbs: RefCell<HashMap<usize, cairo::ImageSurface>>,
    hint: gtk::Label,
    // overlays
    find_rev: gtk::Revealer,
    find_entry: gtk::SearchEntry,
    find_status: gtk::Label,
    toast_rev: gtk::Revealer,
    toast_lbl: gtk::Label,
    toast_id: RefCell<Option<glib::SourceId>>,
    // misc
    ticking: Cell<bool>,
    internal: Cell<bool>,
    wheel_t: Cell<i64>,
    streak: Cell<u32>,
    my: Cell<f64>,
    search_id: RefCell<Option<glib::SourceId>>,
    reload_id: RefCell<Option<glib::SourceId>>,
    mon: RefCell<Option<gio::FileMonitor>>,
    ignore_until: Cell<i64>,
    present: Cell<bool>,
    shared: Arc<Shared>,
    rail: gtk::ListBox,
    rail_sc: gtk::ScrolledWindow,
    list_sc: gtk::ScrolledWindow,
}

fn btn(label: &str, tip: &str) -> gtk::Button {
    let b = gtk::Button::with_label(label);
    b.set_focus_on_click(false);
    if !tip.is_empty() {
        b.set_tooltip_text(Some(tip));
    }
    b
}

fn section(t: &str) -> gtk::Label {
    let l = gtk::Label::new(Some(t));
    l.set_xalign(0.0);
    l.add_css_class("dp-section");
    l
}

fn row(children: &[&gtk::Widget], homogeneous: bool) -> gtk::Box {
    let b = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    b.set_homogeneous(homogeneous);
    for c in children {
        b.append(*c);
    }
    b
}

impl Ui {
    fn new(app: &gtk::Application) -> Rc<Ui> {
        let cfg = load_config();
        let pal = palette();
        let win = gtk::ApplicationWindow::builder()
            .application(app)
            .default_width(1100)
            .default_height(800)
            .decorated(false)
            .title(APP_NAME)
            .build();
        win.add_css_class("dp-window");

        let area = Canvas::new();
        area.set_hexpand(true);
        area.set_vexpand(true);
        area.set_focusable(true);
        let vadj = gtk::Adjustment::new(0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
        let hadj = gtk::Adjustment::new(0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
        let hbar = gtk::Scrollbar::new(gtk::Orientation::Horizontal, Some(&hadj));
        hbar.set_visible(false);

        let list = gtk::ListBox::new();
        list.add_css_class("dp-pages");
        list.set_selection_mode(gtk::SelectionMode::Single);

        let toast_lbl = gtk::Label::new(None);
        toast_lbl.add_css_class("dp-toast");
        let hint = gtk::Label::new(Some("Open a PDF with Ctrl+O, or drop one here"));
        hint.add_css_class("dp-hint");

        let shared = Shared::new();
        let (dtx, drx) = async_channel::unbounded::<Done>();
        let nw = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2).clamp(1, 2);
        for _ in 0..nw {
            let (sh, tx) = (shared.clone(), dtx.clone());
            std::thread::spawn(move || worker(sh, tx));
        }
        let expanded = Cell::new(cfg.expanded);
        let ui = Rc::new(Ui {
            win,
            area,
            vadj,
            hadj,
            hbar,
            canvas: gdk::RGBA::parse(pal.canvas.as_str()).unwrap_or(gdk::RGBA::BLACK),
            st: RefCell::new(State {
                doc: None,
                path: None,
                sizes: vec![],
                tops: vec![],
                total_w: 0.0,
                total_h: 0.0,
                zoom: 1.0,
                fit: Fit::Width,
                rot: 0,
                invert: false,
                cur: 0,
                pending: None,
                target: None,
                cache: vec![],
                cache_bytes: 0,
                hits: vec![],
                hit_idx: None,
                selected: HashSet::new(),
                cfg,
                gen: 0,
                last_sig: vec![],
                last_vy: 0.0,
                vel: (0.0, 0.0),
            }),
            side: gtk::Box::new(gtk::Orientation::Vertical, 4),
            switcher: gtk::StackSwitcher::new(),
            stack: gtk::Stack::new(),
            mini: gtk::Label::new(None),
            expanded,
            page_entry: gtk::Entry::new(),
            total_lbl: gtk::Label::new(Some("/ 0")),
            zoom_lbl: gtk::Label::new(Some("100%")),
            list,
            checks: RefCell::new(vec![]),
            sel_lbl: gtk::Label::new(Some("0 selected")),
            thumbs: RefCell::new(HashMap::new()),
            hint,
            find_rev: gtk::Revealer::new(),
            find_entry: gtk::SearchEntry::new(),
            find_status: gtk::Label::new(None),
            toast_rev: gtk::Revealer::new(),
            toast_lbl,
            toast_id: RefCell::new(None),
            ticking: Cell::new(false),
            internal: Cell::new(false),
            wheel_t: Cell::new(0),
            streak: Cell::new(0),
            my: Cell::new(0.0),
            search_id: RefCell::new(None),
            reload_id: RefCell::new(None),
            mon: RefCell::new(None),
            ignore_until: Cell::new(0),
            present: Cell::new(false),
            shared,
            rail: gtk::ListBox::new(),
            rail_sc: gtk::ScrolledWindow::new(),
            list_sc: gtk::ScrolledWindow::new(),
        });
        let u = ui.clone();
        glib::spawn_future_local(async move {
            while let Ok(d) = drx.recv().await {
                u.on_rendered(d);
            }
        });
        ui.setup();
        ui
    }

    fn on_click(self: &Rc<Self>, b: &gtk::Button, f: impl Fn(&Rc<Ui>) + 'static) {
        let u = self.clone();
        b.connect_clicked(move |_| {
            f(&u);
            u.area.grab_focus();
        });
    }

    // ------------------------------------------------------------ building --
    fn setup(self: &Rc<Self>) {
        // --- canvas + scrollbars
        let grid = gtk::Grid::new();
        let vbar = gtk::Scrollbar::new(gtk::Orientation::Vertical, Some(&self.vadj));
        grid.attach(&self.area, 0, 0, 1, 1);
        grid.attach(&vbar, 1, 0, 1, 1);
        grid.attach(&self.hbar, 0, 1, 1, 1);

        let u = self.clone();
        self.area.set_painter(move |snap, w, h| u.paint(snap, w, h));
        let u = self.clone();
        self.area.set_on_resize(move || u.relayout(0.0));
        let u = self.clone();
        self.vadj.connect_value_changed(move |_| {
            if !u.internal.get() {
                u.st.borrow_mut().target = None;
            }
            u.update_cur();
            u.area.queue_draw();
        });
        let u = self.clone();
        self.hadj.connect_value_changed(move |_| u.area.queue_draw());

        // --- input: wheel / touchpad / ctrl+zoom
        let sc = gtk::EventControllerScroll::new(
            gtk::EventControllerScrollFlags::BOTH_AXES | gtk::EventControllerScrollFlags::KINETIC,
        );
        let u = self.clone();
        sc.connect_scroll(move |c, dx, dy| {
            let st = c.current_event_state();
            let wheel = c.unit() == gdk::ScrollUnit::Wheel;
            if st.contains(gdk::ModifierType::CONTROL_MASK) {
                let f = 1.1f64.powf(if wheel { -dy } else { -dy / 25.0 });
                u.zoom_at(f, u.my.get());
                return glib::Propagation::Stop;
            }
            let (mut dx, mut dy) = (dx, dy);
            if st.contains(gdk::ModifierType::SHIFT_MASK) {
                std::mem::swap(&mut dx, &mut dy);
            }
            let sens = u.st.borrow().cfg.sensitivity;
            if wheel {
                let now = glib::monotonic_time();
                let streak = if now - u.wheel_t.get() < 150_000 { (u.streak.get() + 1).min(8) } else { 0 };
                u.streak.set(streak);
                u.wheel_t.set(now);
                let gain = 1.0 + WHEEL_ACCEL * streak as f64;
                if dx != 0.0 {
                    u.scroll_h(dx * WHEEL_STEP * sens);
                }
                if dy != 0.0 {
                    u.scroll_v(dy * WHEEL_STEP * sens * gain, true);
                }
            } else {
                if dx != 0.0 {
                    u.scroll_h(dx * TOUCHPAD_GAIN * sens);
                }
                if dy != 0.0 {
                    u.scroll_v(dy * TOUCHPAD_GAIN * sens, false);
                }
            }
            glib::Propagation::Stop
        });
        let u2 = self.clone();
        sc.connect_decelerate(move |_, vx, vy| {
            let g = TOUCHPAD_GAIN * u2.st.borrow().cfg.sensitivity;
            let (vx, vy) = (vx * g, vy * g);
            let v = vx.hypot(vy);
            if v < 120.0 {
                return;
            }
            let cap = (9000.0 / v).min(1.0);
            {
                let mut st = u2.st.borrow_mut();
                st.target = None;
                st.vel = (vx * cap, vy * cap);
            }
            u2.kick();
        });
        self.area.add_controller(sc);

        let motion = gtk::EventControllerMotion::new();
        let u = self.clone();
        motion.connect_motion(move |_, _, y| u.my.set(y));
        self.area.add_controller(motion);

        let drag = gtk::GestureDrag::new();
        let origin = Rc::new(Cell::new((0.0, 0.0)));
        let (u, o) = (self.clone(), origin.clone());
        drag.connect_drag_begin(move |_, _, _| {
            u.area.grab_focus();
            o.set((u.hadj.value(), u.vadj.value()));
            {
                let mut st = u.st.borrow_mut();
                st.target = None;
                st.vel = (0.0, 0.0);
            }
        });
        let (u, o) = (self.clone(), origin);
        drag.connect_drag_update(move |_, ox, oy| {
            let (h0, v0) = o.get();
            u.set_h(h0 - ox);
            u.set_v(v0 - oy);
        });
        self.area.add_controller(drag);

        let pinch = gtk::GestureZoom::new();
        let base = Rc::new(Cell::new(1.0));
        let (u, b) = (self.clone(), base.clone());
        pinch.connect_begin(move |_, _| b.set(u.st.borrow().zoom));
        let (u, b) = (self.clone(), base);
        pinch.connect_scale_changed(move |g, s| {
            let (_, cy) = g.bounding_box_center().map(|(_, y)| ((), y)).unwrap_or(((), u.my.get()));
            let z = u.st.borrow().zoom;
            u.zoom_at(b.get() * s / z, cy);
        });
        self.area.add_controller(pinch);

        let dt = gtk::DropTarget::new(gio::File::static_type(), gdk::DragAction::COPY);
        let u = self.clone();
        dt.connect_drop(move |_, v, _, _| {
            if let Ok(f) = v.get::<gio::File>() {
                if let Some(p) = f.path() {
                    u.load(&p, None);
                    return true;
                }
            }
            false
        });
        self.area.add_controller(dt);

        // --- keys
        let kc = gtk::EventControllerKey::new();
        let u = self.clone();
        kc.connect_key_pressed(move |_, key, _, st| u.on_key(key, st));
        self.win.add_controller(kc);

        // --- sidebar
        self.build_sidebar();

        // --- overlays
        let ov = gtk::Overlay::new();
        ov.set_child(Some(&grid));
        ov.set_hexpand(true);
        self.hint.set_halign(gtk::Align::Center);
        self.hint.set_valign(gtk::Align::Center);
        self.hint.set_can_target(false);
        ov.add_overlay(&self.hint);
        self.build_find(&ov);
        self.toast_rev.set_halign(gtk::Align::Center);
        self.toast_rev.set_valign(gtk::Align::End);
        self.toast_rev.set_transition_type(gtk::RevealerTransitionType::Crossfade);
        self.toast_rev.set_can_target(false);
        self.toast_rev.set_child(Some(&self.toast_lbl));
        ov.add_overlay(&self.toast_rev);

        let root = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        root.append(&self.side);
        root.append(&ov);
        self.win.set_child(Some(&root));

        let u = self.clone();
        self.win.connect_close_request(move |_| {
            {
                let mut st = u.st.borrow_mut();
                st.cfg.expanded = u.expanded.get();
                st.cfg.tab = u.stack.visible_child_name().map(|s| s.to_string()).unwrap_or_default();
                if let Some(p) = st.path.clone() {
                    let cur = st.cur;
                    st.cfg.pages.insert(p.to_string_lossy().into_owned(), cur);
                }
                while st.cfg.pages.len() > 100 {
                    if let Some(k) = st.cfg.pages.keys().next().cloned() {
                        st.cfg.pages.remove(&k);
                    }
                }
                save_config(&st.cfg);
            }
            glib::Propagation::Proceed
        });
        self.apply_expanded();
        self.area.grab_focus();
    }

    fn build_sidebar(self: &Rc<Self>) {
        let side = &self.side;
        side.add_css_class("dp-sidebar");
        side.set_hexpand(false);
        side.set_halign(gtk::Align::Start);

        // top row: collapse toggle + tab switcher
        let toggle = btn("☰", "Show / hide tools (Ctrl+B)");
        self.on_click(&toggle, |u| u.toggle_sidebar());
        self.switcher.set_stack(Some(&self.stack));
        self.switcher.set_hexpand(true);
        let top = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        top.append(&toggle);
        top.append(&self.switcher);
        side.append(&top);

        // ---------------- Tools tab
        let t = gtk::Box::new(gtk::Orientation::Vertical, 4);
        t.append(&section("FILE"));
        let b = btn("Open…", "Open file (Ctrl+O)");
        self.on_click(&b, |u| u.open_dialog());
        t.append(&b);
        let b = btn("Export page as PNG", "Ctrl+E");
        self.on_click(&b, |u| u.export_png());
        t.append(&b);

        t.append(&section("NAVIGATE"));
        self.page_entry.set_width_chars(4);
        self.page_entry.set_max_width_chars(5);
        gtk::prelude::EditableExt::set_alignment(&self.page_entry, 0.5);
        self.page_entry.set_hexpand(true);
        let u = self.clone();
        self.page_entry.connect_activate(move |e| {
            if let Ok(n) = e.text().trim().parse::<usize>() {
                u.goto_page(n.saturating_sub(1), true);
            }
            u.area.grab_focus();
        });
        let up = btn("▲", "Previous page");
        self.on_click(&up, |u| {
            let c = u.st.borrow().cur;
            u.goto_page(c.saturating_sub(1), true)
        });
        let down = btn("▼", "Next page");
        self.on_click(&down, |u| {
            let c = u.st.borrow().cur;
            u.goto_page(c + 1, true)
        });
        t.append(&row(
            &[up.upcast_ref(), self.page_entry.upcast_ref(), self.total_lbl.upcast_ref(), down.upcast_ref()],
            false,
        ));

        t.append(&section("ZOOM"));
        let zo = btn("−", "Zoom out (-)");
        self.on_click(&zo, |u| u.zoom_at(0.8, u.area.height() as f64 / 2.0));
        let zi = btn("+", "Zoom in (+)");
        self.on_click(&zi, |u| u.zoom_at(1.25, u.area.height() as f64 / 2.0));
        self.zoom_lbl.set_hexpand(true);
        t.append(&row(&[zo.upcast_ref(), self.zoom_lbl.upcast_ref(), zi.upcast_ref()], false));
        let fw = btn("Fit width", "w");
        self.on_click(&fw, |u| u.set_fit(Fit::Width));
        let fp = btn("Fit page", "p");
        self.on_click(&fp, |u| u.set_fit(Fit::Page));
        t.append(&row(&[fw.upcast_ref(), fp.upcast_ref()], true));

        t.append(&section("VIEW"));
        let rl = btn("⟲ Left", "Rotate left (Shift+R)");
        self.on_click(&rl, |u| u.rotate(-90));
        let rr = btn("⟳ Right", "Rotate right (r)");
        self.on_click(&rr, |u| u.rotate(90));
        t.append(&row(&[rl.upcast_ref(), rr.upcast_ref()], true));
        let inv = btn("Invert colours", "Night reading (i)");
        self.on_click(&inv, |u| u.toggle_invert());
        t.append(&inv);
        let fs = btn("Fullscreen", "F11");
        self.on_click(&fs, |u| u.toggle_fullscreen());
        t.append(&fs);
        let pr = btn("Present", "Presentation mode (F5)");
        self.on_click(&pr, |u| u.toggle_presentation());
        t.append(&pr);

        t.append(&section("SCROLLING"));
        let lbl = gtk::Label::new(Some("Scroll sensitivity"));
        lbl.set_xalign(0.0);
        lbl.add_css_class("dp-mini");
        t.append(&lbl);
        let scale = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.2, 8.0, 0.1);
        scale.set_draw_value(true);
        scale.set_value_pos(gtk::PositionType::Right);
        scale.set_digits(1);
        scale.add_mark(1.0, gtk::PositionType::Bottom, None);
        scale.set_value(self.st.borrow().cfg.sensitivity);
        scale.set_focus_on_click(false);
        let u = self.clone();
        scale.connect_value_changed(move |s| {
            u.st.borrow_mut().cfg.sensitivity = (s.value() * 10.0).round() / 10.0;
        });
        t.append(&scale);
        let reset = btn("Reset to 1.0", "");
        let sc2 = scale.clone();
        self.on_click(&reset, move |_| sc2.set_value(1.0));
        t.append(&reset);

        t.append(&section("FIND"));
        let f = btn("Find…", "Ctrl+F");
        self.on_click(&f, |u| u.open_find());
        t.append(&f);

        let tools_sc = gtk::ScrolledWindow::new();
        tools_sc.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        tools_sc.set_min_content_width(EXPANDED_W - 14);
        tools_sc.set_child(Some(&t));
        self.stack.add_titled(&tools_sc, Some("tools"), "Tools");

        // ---------------- Pages tab (thumbnails + page editing)
        let p = gtk::Box::new(gtk::Orientation::Vertical, 4);
        p.append(&section("SELECT"));
        let all = btn("All", "");
        self.on_click(&all, |u| u.select_pages(|_| true));
        let none = btn("None", "");
        self.on_click(&none, |u| u.select_pages(|_| false));
        let odd = btn("Odd", "");
        self.on_click(&odd, |u| u.select_pages(|i| i % 2 == 0));
        let even = btn("Even", "");
        self.on_click(&even, |u| u.select_pages(|i| i % 2 == 1));
        p.append(&row(&[all.upcast_ref(), none.upcast_ref(), odd.upcast_ref(), even.upcast_ref()], true));
        let invsel = btn("Invert selection", "");
        let u = self.clone();
        invsel.connect_clicked(move |_| {
            let cur: HashSet<usize> = u.st.borrow().selected.clone();
            u.select_pages(|i| !cur.contains(&i));
        });
        p.append(&invsel);
        self.sel_lbl.set_xalign(0.0);
        self.sel_lbl.add_css_class("dp-mini");
        p.append(&self.sel_lbl);
        let rem = btn("Remove selected pages…", "Save a copy without the selected pages");
        rem.add_css_class("dp-danger");
        self.on_click(&rem, |u| u.remove_selected());
        p.append(&rem);
        let ext = btn("Extract selected → new PDF…", "Save only the selected pages");
        self.on_click(&ext, |u| u.extract_selected());
        p.append(&ext);

        let u = self.clone();
        self.list.connect_row_activated(move |_, row| {
            u.goto_page(row.index().max(0) as usize, true);
            u.area.grab_focus();
        });
        self.list_sc.set_vexpand(true);
        self.list_sc.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        self.list_sc.set_child(Some(&self.list));
        p.append(&self.list_sc);
        self.stack.add_titled(&p, Some("pages"), "Pages");

        self.stack.set_vexpand(true);
        self.stack.set_transition_type(gtk::StackTransitionType::None);
        side.append(&self.stack);

        // collapsed rail: every page number, click to jump
        self.rail.add_css_class("dp-pages");
        self.rail.set_selection_mode(gtk::SelectionMode::Single);
        let u = self.clone();
        self.rail.connect_row_activated(move |_, r| {
            u.goto_page(r.index().max(0) as usize, true);
            u.area.grab_focus();
        });
        self.rail_sc.set_vexpand(true);
        self.rail_sc.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        self.rail_sc.set_child(Some(&self.rail));
        side.append(&self.rail_sc);

        self.mini.set_justify(gtk::Justification::Center);
        self.mini.add_css_class("dp-mini");
        side.append(&self.mini);

        let tab = self.st.borrow().cfg.tab.clone();
        self.stack.set_visible_child_name(if tab == "pages" { "pages" } else { "tools" });
    }

    fn build_find(self: &Rc<Self>, ov: &gtk::Overlay) {
        self.find_entry.set_placeholder_text(Some("Find in document"));
        self.find_entry.set_width_chars(22);
        let u = self.clone();
        self.find_entry.connect_search_changed(move |e| u.start_search(e.text().trim()));
        let u = self.clone();
        self.find_entry.connect_activate(move |_| u.step_hit(1));
        let u = self.clone();
        self.find_entry.connect_stop_search(move |_| u.close_find());
        self.find_status.set_width_chars(9);
        self.find_status.add_css_class("dp-mini");
        let prev = btn("▲", "Previous match");
        self.on_click(&prev, |u| u.step_hit(-1));
        let next = btn("▼", "Next match");
        self.on_click(&next, |u| u.step_hit(1));
        let close = btn("✕", "Close (Esc)");
        self.on_click(&close, |u| u.close_find());
        let bx = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        bx.add_css_class("dp-float");
        for w in [
            self.find_entry.upcast_ref::<gtk::Widget>(),
            self.find_status.upcast_ref(),
            prev.upcast_ref(),
            next.upcast_ref(),
            close.upcast_ref(),
        ] {
            bx.append(w);
        }
        self.find_rev.set_halign(gtk::Align::End);
        self.find_rev.set_valign(gtk::Align::Start);
        self.find_rev.set_transition_type(gtk::RevealerTransitionType::SlideDown);
        self.find_rev.set_child(Some(&bx));
        ov.add_overlay(&self.find_rev);
    }

    // ---------------------------------------------------------- small utils --
    fn toast(self: &Rc<Self>, msg: &str) {
        self.toast_lbl.set_text(msg);
        self.toast_rev.set_reveal_child(true);
        if let Some(id) = self.toast_id.borrow_mut().take() {
            id.remove();
        }
        let u = self.clone();
        *self.toast_id.borrow_mut() = Some(glib::timeout_add_local_once(
            std::time::Duration::from_millis(1900),
            move || {
                u.toast_id.borrow_mut().take();
                u.toast_rev.set_reveal_child(false);
            },
        ));
    }

    fn alert(&self, msg: &str, detail: &str) {
        gtk::AlertDialog::builder().message(msg).detail(detail).build().show(Some(&self.win));
    }

    fn apply_expanded(&self) {
        let e = self.expanded.get();
        self.stack.set_visible(e);
        self.switcher.set_visible(e);
        self.mini.set_visible(!e);
        self.rail_sc.set_visible(!e);
        self.side.set_size_request(if e { EXPANDED_W } else { COLLAPSED_W }, -1);
    }

    fn toggle_sidebar(&self) {
        self.expanded.set(!self.expanded.get());
        self.apply_expanded();
    }

    fn toggle_fullscreen(&self) {
        if self.win.is_fullscreen() {
            self.win.unfullscreen();
        } else {
            self.win.fullscreen();
        }
    }

    fn toggle_presentation(self: &Rc<Self>) {
        if !self.present.get() {
            self.present.set(true);
            self.side.set_visible(false);
            self.win.fullscreen();
            self.set_fit(Fit::Page);
            self.toast("Presentation — Esc or F5 to exit");
        } else {
            self.present.set(false);
            self.side.set_visible(true);
            self.win.unfullscreen();
            self.set_fit(Fit::Width);
        }
    }

    fn toggle_invert(self: &Rc<Self>) {
        {
            let mut st = self.st.borrow_mut();
            st.invert = !st.invert;
        }
        self.area.queue_draw();
    }

    // ------------------------------------------------------------- layout ---
    fn relayout(self: &Rc<Self>, sy: f64) {
        let (w, h) = (self.area.width() as f64, self.area.height() as f64);
        if w < 2.0 || h < 2.0 {
            return;
        }
        let (vy, hx, up_v, up_h, total_w);
        {
            let mut st = self.st.borrow_mut();
            if st.doc.is_none() || st.n() == 0 {
                return;
            }
            let cur_vy = self.vadj.value();
            let anchor = if st.tops.is_empty() {
                None
            } else {
                let p = st.page_at(cur_vy + sy);
                let (_, ph) = st.px(p);
                Some((p, (cur_vy + sy - st.tops[p]) / ph))
            };
            let old_up = self.hadj.upper();
            let hfrac = if old_up > 0.0 { (self.hadj.value() + w / 2.0) / old_up } else { 0.5 };
            st.apply_fit(w, h);
            st.layout();
            up_v = st.total_h.max(h);
            up_h = st.total_w.max(w);
            total_w = st.total_w;
            let mut v = match anchor {
                Some((p, f)) => st.tops[p] + f * st.px(p).1 - sy,
                None => 0.0,
            };
            if let Some(p) = st.pending.take() {
                v = st.tops[p.min(st.n() - 1)] - GAP / 2.0;
            }
            vy = v.clamp(0.0, (up_v - h).max(0.0));
            hx = (hfrac * up_h - w / 2.0).clamp(0.0, (up_h - w).max(0.0));
        }
        self.internal.set(true);
        self.vadj.configure(vy, 0.0, up_v, 70.0, h * 0.9, h);
        self.hadj.configure(hx, 0.0, up_h, 50.0, w * 0.9, w);
        self.internal.set(false);
        self.hbar.set_visible(total_w > w + 1.5);
        self.update_cur();
        let z = self.st.borrow().zoom;
        self.zoom_lbl.set_text(&format!("{}%", (z * 100.0).round()));
        self.area.queue_draw();
    }

    fn set_fit(self: &Rc<Self>, f: Fit) {
        self.st.borrow_mut().fit = f;
        self.relayout(0.0);
    }

    fn zoom_at(self: &Rc<Self>, f: f64, sy: f64) {
        {
            let mut st = self.st.borrow_mut();
            if st.doc.is_none() {
                return;
            }
            st.fit = Fit::Free;
            st.zoom = (st.zoom * f).clamp(0.1, 8.0);
        }
        self.relayout(sy);
    }

    fn rotate(self: &Rc<Self>, d: i32) {
        {
            let mut st = self.st.borrow_mut();
            st.rot = (st.rot + d).rem_euclid(360);
        }
        self.relayout(0.0);
    }

    fn update_cur(self: &Rc<Self>) {
        let changed;
        {
            let mut st = self.st.borrow_mut();
            if st.tops.is_empty() {
                return;
            }
            let p = st.page_at(self.vadj.value() + self.vadj.page_size() * 0.3);
            changed = p != st.cur;
            st.cur = p;
        }
        if changed {
            self.sync_page_ui();
        }
    }

    fn sync_page_ui(&self) {
        let (cur, n) = {
            let st = self.st.borrow();
            (st.cur, st.n())
        };
        self.page_entry.set_text(&(cur + 1).to_string());
        self.total_lbl.set_text(&format!("/ {n}"));
        self.mini.set_markup(&if n > 0 { format!("<b>{}</b>\n<small>{}</small>", cur + 1, n) } else { String::new() });
        if let Some(r) = self.list.row_at_index(cur as i32) {
            self.list.select_row(Some(&r));
            if self.list_sc.is_mapped() {
                Self::center_row(&self.list_sc, &self.list, &r);
            }
        }
        if let Some(r) = self.rail.row_at_index(cur as i32) {
            self.rail.select_row(Some(&r));
            if self.rail_sc.is_mapped() {
                Self::center_row(&self.rail_sc, &self.rail, &r);
            }
        }
    }

    // ------------------------------------------------------------ scrolling --
    fn v_max(&self) -> f64 {
        (self.vadj.upper() - self.vadj.page_size()).max(0.0)
    }
    fn set_v(&self, v: f64) {
        self.internal.set(true);
        self.vadj.set_value(v.clamp(0.0, self.v_max()));
        self.internal.set(false);
    }
    fn set_h(&self, v: f64) {
        let hi = (self.hadj.upper() - self.hadj.page_size()).max(0.0);
        self.hadj.set_value(v.clamp(0.0, hi));
    }
    fn scroll_h(&self, dx: f64) {
        self.set_h(self.hadj.value() + dx);
    }
    fn scroll_v(self: &Rc<Self>, dy: f64, smooth: bool) {
        if smooth {
            let base = self.st.borrow().target.unwrap_or_else(|| self.vadj.value());
            {
                let mut st = self.st.borrow_mut();
                st.vel.1 = 0.0;
                st.target = Some((base + dy).clamp(0.0, self.v_max()));
            }
            self.kick();
        } else {
            {
                let mut st = self.st.borrow_mut();
                st.target = None;
                st.vel.1 = 0.0;
            }
            self.set_v(self.vadj.value() + dy);
        }
    }
    fn scroll_to(self: &Rc<Self>, y: f64, animate: bool) {
        let y = y.clamp(0.0, self.v_max());
        if animate && (y - self.vadj.value()).abs() < 3.0 * self.vadj.page_size() {
            self.st.borrow_mut().target = Some(y);
            self.kick();
        } else {
            self.st.borrow_mut().target = None;
            self.set_v(y);
        }
    }
    fn kick(self: &Rc<Self>) {
        if self.ticking.replace(true) {
            return;
        }
        let u = self.clone();
        let last = Cell::new(0i64);
        self.area.add_tick_callback(move |_, clock| {
            let t = clock.frame_time();
            let dt = if last.get() == 0 { 1.0 / 60.0 } else { ((t - last.get()) as f64 / 1e6).clamp(0.001, 0.05) };
            last.set(t);
            let mut busy = false;
            let target = u.st.borrow().target;
            if let Some(tg) = target {
                let cur = u.vadj.value();
                let d = tg - cur;
                if d.abs() < 0.5 {
                    u.set_v(tg);
                    u.st.borrow_mut().target = None;
                } else {
                    u.set_v(cur + d * (1.0 - (-dt / EASE_TAU).exp()));
                    busy = true;
                }
            }
            let (vx, vy) = u.st.borrow().vel;
            if vx != 0.0 || vy != 0.0 {
                let k = (-dt * FLING_DECAY).exp();
                let (mut nvx, mut nvy) = (vx, vy);
                if vy != 0.0 {
                    let nv = u.vadj.value() + vy * dt;
                    u.set_v(nv);
                    nvy = if nv < 0.0 || nv > u.v_max() || (vy * k).abs() < 12.0 { 0.0 } else { vy * k };
                }
                if vx != 0.0 {
                    let hmax = (u.hadj.upper() - u.hadj.page_size()).max(0.0);
                    let nh = u.hadj.value() + vx * dt;
                    u.set_h(nh);
                    nvx = if nh < 0.0 || nh > hmax || (vx * k).abs() < 12.0 { 0.0 } else { vx * k };
                }
                u.st.borrow_mut().vel = (nvx, nvy);
                busy = busy || nvx != 0.0 || nvy != 0.0;
            }
            if busy {
                glib::ControlFlow::Continue
            } else {
                u.ticking.set(false);
                glib::ControlFlow::Break
            }
        });
    }
    fn goto_page(self: &Rc<Self>, i: usize, animate: bool) {
        let top = {
            let st = self.st.borrow();
            if st.tops.is_empty() {
                return;
            }
            st.tops[i.min(st.n() - 1)]
        };
        self.scroll_to(top - GAP / 2.0, animate);
    }

    // -------------------------------------------------------------- drawing --
    fn paint(&self, snap: &gtk::Snapshot, w: f64, h: f64) {
        snap.append_color(&self.canvas, &grect(0.0, 0.0, w, h));
        let mut st = self.st.borrow_mut();
        if st.doc.is_none() || st.tops.is_empty() {
            return;
        }
        let (vy, hx) = (self.vadj.value(), self.hadj.value());
        let cw = st.total_w.max(w);
        let sf = self.win.scale_factor().max(1);
        let s = sf as f64;
        let snapv = |v: f64| (v * s).round() / s; // pixel-snap so textures stay crisp
        let shadow = gdk::RGBA::new(0.0, 0.0, 0.0, 0.30);
        let blank = if st.invert { gdk::RGBA::new(0.08, 0.08, 0.08, 1.0) } else { gdk::RGBA::WHITE };
        let first = st.page_at(vy);
        for i in first..st.n() {
            if st.tops[i] >= vy + h {
                break;
            }
            let (pw, ph) = st.px(i);
            let x = snapv((cw - pw) / 2.0 - hx);
            let y = snapv(st.tops[i] - vy);
            let bx = grect(x, y, pw, ph);
            snap.append_color(&shadow, &grect(x + 2.0, y + 3.0, pw, ph));
            snap.append_color(&blank, &bx);
            let (cols, rows) = tile_grid(pw, ph, sf);
            if cols == 1 && rows == 1 {
                // small page: one texture; while zooming show the previous zoom's render until the sharp one lands
                let key = st.key(i, -1, -1, sf);
                let tex = match st.cache_get(&key) {
                    Some(t) => Some(t),
                    None => st.stale(i, sf),
                };
                if let Some(t) = tex {
                    snap.append_texture(&t, &bx);
                }
            } else {
                // big page: only the tiles that intersect the viewport
                let (lx0, lx1) = ((-x).max(0.0), (w - x).min(pw));
                let (ly0, ly1) = ((-y).max(0.0), (h - y).min(ph));
                if lx1 > lx0 && ly1 > ly0 {
                    let t = TILE as f64;
                    let tx0 = (lx0 / t).floor() as i32;
                    let tx1 = (((lx1 - 1e-6) / t).floor() as i32).min(cols - 1);
                    let ty0 = (ly0 / t).floor() as i32;
                    let ty1 = (((ly1 - 1e-6) / t).floor() as i32).min(rows - 1);
                    for ty in ty0..=ty1 {
                        for tx in tx0..=tx1 {
                            let (x0, y0, tw, th) = tile_rect(pw, ph, tx, ty);
                            let key = st.key(i, tx, ty, sf);
                            if let Some(tex) = st.cache_get(&key) {
                                snap.append_texture(&tex, &grect(x + x0, y + y0, tw, th));
                            }
                        }
                    }
                }
            }
            for (idx, hit) in st.hits.iter().enumerate().filter(|(_, hh)| hh.0 == i) {
                let a = st.from_page(i, hit.1, hit.2);
                let b = st.from_page(i, hit.3, hit.4);
                let col = if Some(idx) == st.hit_idx {
                    gdk::RGBA::new(1.0, 0.55, 0.10, 0.60)
                } else {
                    gdk::RGBA::new(1.0, 0.90, 0.20, 0.45)
                };
                snap.append_color(
                    &col,
                    &grect(x + a.0.min(b.0), y + a.1.min(b.1), (a.0 - b.0).abs(), (a.1 - b.1).abs()),
                );
            }
        }
        self.pump(&mut st, vy, hx, w, h, sf);
    }

    /// Ask the workers for whatever is missing. Visible tiles first, then a look-ahead
    /// in the scroll direction, trimmed so the whole working set fits the cache budget.
    fn pump(&self, st: &mut State, vy: f64, hx: f64, w: f64, h: f64, sf: i32) {
        let n = st.n();
        let down = vy >= st.last_vy;
        st.last_vy = vy;
        if n == 0 || st.tops.is_empty() {
            return;
        }
        let cw = st.total_w.max(w);
        let (back, ahead) = (h * 0.25, h * 1.0);
        let (top_ext, bot_ext) = if down { (back, ahead) } else { (ahead, back) };
        let mx = w * 0.25;
        let dir = if down { 1.0 } else { -1.0 };
        // (visible, priority distance, key, bytes, already cached)
        let mut items: Vec<(bool, f64, Key, usize, bool)> = vec![];
        let first = st.page_at((vy - top_ext).max(0.0));
        for i in first..n {
            if st.tops[i] >= vy + h + bot_ext {
                break;
            }
            let (pw, ph) = st.px(i);
            let (px, py) = ((cw - pw) / 2.0 - hx, st.tops[i] - vy);
            let (cols, rows) = tile_grid(pw, ph, sf);
            let whole = cols == 1 && rows == 1;
            for ty in 0..rows {
                for tx in 0..cols {
                    let (tx, ty) = if whole { (-1, -1) } else { (tx, ty) };
                    let (x0, y0, tw, th) = tile_rect(pw, ph, tx, ty);
                    let (rx, ry) = (px + x0, py + y0);
                    if !(rx < w + mx && rx + tw > -mx && ry < h + bot_ext && ry + th > -top_ext) {
                        continue;
                    }
                    let vis = rx < w && rx + tw > 0.0 && ry < h && ry + th > 0.0;
                    let d = (ry + th / 2.0 - h / 2.0) * dir;
                    let dist = if d >= 0.0 { d } else { -d * 2.0 };
                    let k = st.key(i, tx, ty, sf);
                    let cached = st.cache.iter().any(|e| e.0 == k);
                    let bytes = (tw * th) as usize * (sf * sf) as usize * 4;
                    items.push((vis, dist, k, bytes, cached));
                }
            }
        }
        if items.is_empty() {
            return;
        }
        items.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal)));
        let budget = CACHE_BYTES * 3 / 4;
        let mut acc = 0usize;
        let mut wanted: HashSet<Key> = HashSet::new();
        let mut jobs = vec![];
        for (vis, _, k, bytes, cached) in items {
            if !vis && acc + bytes > budget {
                continue; // look-ahead that would blow the memory budget
            }
            acc += bytes;
            wanted.insert(k);
            if !cached {
                jobs.push(Job { gen: st.gen, page: k.0, tx: k.1, ty: k.2, zoom: st.zoom, rot: st.rot, invert: st.invert, sf });
            }
        }
        if jobs.is_empty() {
            st.trim_to(&wanted, TRIM_SLACK);
        }
        let sig: Vec<Key> = jobs.iter().map(|j| j.key()).collect();
        if sig != st.last_sig {
            st.last_sig = sig;
            self.shared.submit(jobs);
        }
    }

    /// A page finished rendering on a worker thread (runs on the UI thread).
    fn on_rendered(&self, d: Done) {
        {
            let mut st = self.st.borrow_mut();
            if d.job.gen != st.gen {
                return;
            }
            let bytes = glib::Bytes::from_owned(d.data);
            let tex: gdk::Texture = gdk::MemoryTexture::new(
                d.w,
                d.h,
                gdk::MemoryFormat::B8g8r8a8Premultiplied,
                &bytes,
                d.stride as usize,
            )
            .upcast();
            st.cache_put(d.job.key(), tex);
        }
        self.area.queue_draw();
    }

    fn center_row(sc: &gtk::ScrolledWindow, list: &gtk::ListBox, row: &gtk::ListBoxRow) {
        if let Some(b) = row.compute_bounds(list) {
            let adj = sc.vadjustment();
            let y = b.y() as f64 + b.height() as f64 / 2.0 - adj.page_size() / 2.0;
            adj.set_value(y.clamp(0.0, (adj.upper() - adj.page_size()).max(0.0)));
        }
    }

    fn draw_thumb(&self, i: usize, cr: &cairo::Context, w: i32, h: i32) {
        let cached = self.thumbs.borrow().get(&i).cloned();
        let surf = match cached {
            Some(s) => s,
            None => {
                let doc = self.st.borrow().doc.clone();
                let Some(doc) = doc else { return };
                let Some(pg) = doc.page(i as i32) else { return };
                let (pw, _) = pg.size();
                let sf = self.win.scale_factor().max(1);
                let Some(s) = render_surface(&doc, i, THUMB_W as f64 / pw, 0, false, sf) else {
                    cr.set_source_rgba(1.0, 1.0, 1.0, 0.1);
                    cr.rectangle(0.0, 0.0, w as f64, h as f64);
                    let _ = cr.fill();
                    return;
                };
                let mut t = self.thumbs.borrow_mut();
                if t.len() > 48 {
                    t.clear();
                }
                t.insert(i, s.clone());
                s
            }
        };
        let _ = cr.set_source_surface(&surf, ((w - THUMB_W) / 2).max(0) as f64, 0.0);
        let _ = cr.paint();
    }

    // ------------------------------------------------------------ file i/o ---
    fn open_dialog(self: &Rc<Self>) {
        let dlg = gtk::FileDialog::new();
        let flt = gtk::FileFilter::new();
        flt.set_name(Some("PDF documents"));
        flt.add_mime_type("application/pdf");
        let store = gio::ListStore::new::<gtk::FileFilter>();
        store.append(&flt);
        dlg.set_filters(Some(&store));
        let u = self.clone();
        dlg.open(Some(&self.win), gio::Cancellable::NONE, move |res| {
            if let Ok(f) = res {
                if let Some(p) = f.path() {
                    u.load(&p, None);
                }
            }
        });
    }

    fn save_dialog(self: &Rc<Self>, name: &str, cb: impl Fn(&Rc<Ui>, PathBuf) + 'static) {
        let dlg = gtk::FileDialog::new();
        dlg.set_initial_name(Some(name));
        let u = self.clone();
        dlg.save(Some(&self.win), gio::Cancellable::NONE, move |res| {
            if let Ok(f) = res {
                if let Some(p) = f.path() {
                    cb(&u, p);
                }
            }
        });
    }

    /// Load `path`. `keep` = page to return to (live reload), otherwise last-read page.
    fn load(self: &Rc<Self>, path: &Path, keep: Option<usize>) {
        let uri = match glib::filename_to_uri(path, None) {
            Ok(u) => u,
            Err(e) => return self.alert("Could not open file", &e.to_string()),
        };
        let doc = match poppler::Document::from_file(&uri, None) {
            Ok(d) => d,
            Err(e) => {
                if keep.is_some() {
                    self.queue_reload(700); // half-written file during live reload
                } else {
                    self.alert("Could not open file", &e.to_string());
                }
                return;
            }
        };
        let n = doc.n_pages().max(0) as usize;
        let sizes: Vec<(f64, f64)> =
            (0..n).map(|i| doc.page(i as i32).map(|p| p.size()).unwrap_or((612.0, 792.0))).collect();
        {
            let mut st = self.st.borrow_mut();
            let key = path.to_string_lossy().into_owned();
            let start = keep.unwrap_or_else(|| st.cfg.pages.get(&key).copied().unwrap_or(0)).min(n.saturating_sub(1));
            st.doc = Some(doc);
            st.path = Some(path.to_path_buf());
            st.sizes = sizes;
            st.tops.clear();
            st.hits.clear();
            st.hit_idx = None;
            st.selected.clear();
            st.cur = start;
            st.pending = if start > 0 { Some(start) } else { None };
            st.cache_clear();
            if keep.is_none() {
                st.rot = 0;
            }
            st.gen += 1;
            let g = st.gen;
            self.shared.set_doc(path.to_path_buf(), g);
        }
        self.hint.set_visible(false);
        self.vadj.configure(0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
        self.rebuild_list();
        self.win.set_title(Some(&format!(
            "{} — {}",
            path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
            APP_NAME
        )));
        self.watch(path);
        self.relayout(0.0);
        self.sync_page_ui();
        self.area.grab_focus();
    }

    fn rebuild_list(self: &Rc<Self>) {
        while let Some(c) = self.list.first_child() {
            self.list.remove(&c);
        }
        self.checks.borrow_mut().clear();
        self.thumbs.borrow_mut().clear();
        let sizes = self.st.borrow().sizes.clone();
        while let Some(c) = self.rail.first_child() {
            self.rail.remove(&c);
        }
        for i in 0..sizes.len() {
            let l = gtk::Label::new(Some(&(i + 1).to_string()));
            l.set_margin_top(3);
            l.set_margin_bottom(3);
            self.rail.append(&l);
        }
        for (i, (w, h)) in sizes.iter().enumerate() {
            let da = gtk::DrawingArea::new();
            da.set_content_width(THUMB_W);
            da.set_content_height(((THUMB_W as f64 * h / w) as i32).max(40));
            let u = self.clone();
            da.set_draw_func(move |_, cr, w, h| u.draw_thumb(i, cr, w, h));
            let chk = gtk::CheckButton::new();
            chk.set_valign(gtk::Align::Center);
            let u = self.clone();
            chk.connect_toggled(move |c| u.on_check(i, c.is_active()));
            self.checks.borrow_mut().push(chk.clone());
            let lbl = gtk::Label::new(Some(&(i + 1).to_string()));
            lbl.add_css_class("dp-mini");
            let vb = gtk::Box::new(gtk::Orientation::Vertical, 2);
            vb.append(&da);
            vb.append(&lbl);
            let hb = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            hb.append(&chk);
            hb.append(&vb);
            self.list.append(&hb);
        }
        self.sel_lbl.set_text("0 selected");
    }

    fn on_check(&self, i: usize, active: bool) {
        let n = {
            let mut st = self.st.borrow_mut();
            if active {
                st.selected.insert(i);
            } else {
                st.selected.remove(&i);
            }
            st.selected.len()
        };
        self.sel_lbl.set_text(&format!("{n} selected"));
    }

    fn select_pages(&self, f: impl Fn(usize) -> bool) {
        let checks: Vec<gtk::CheckButton> = self.checks.borrow().clone();
        for (i, c) in checks.iter().enumerate() {
            c.set_active(f(i));
        }
    }

    // --- page editing
    fn selection(&self) -> (PathBuf, usize, Vec<usize>) {
        let st = self.st.borrow();
        let mut sel: Vec<usize> = st.selected.iter().copied().collect();
        sel.sort_unstable();
        (st.path.clone().unwrap_or_default(), st.n(), sel)
    }

    fn remove_selected(self: &Rc<Self>) {
        let (src, n, sel) = self.selection();
        if n == 0 {
            return;
        }
        if sel.is_empty() {
            return self.toast("Tick the pages to remove first");
        }
        if sel.len() >= n {
            return self.toast("Can't remove every page");
        }
        let stem = src.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or("document".into());
        let remove: Vec<u32> = sel.iter().map(|&i| i as u32 + 1).collect();
        self.save_dialog(&format!("{stem}-edited.pdf"), move |u, dst| {
            match write_without_pages(&src, &dst, &remove) {
                Ok(()) => {
                    u.toast(&format!("Removed {} page(s)", remove.len()));
                    u.load(&dst, None);
                }
                Err(e) => u.alert("Could not remove pages", &e),
            }
        });
    }

    fn extract_selected(self: &Rc<Self>) {
        let (src, n, sel) = self.selection();
        if n == 0 {
            return;
        }
        if sel.is_empty() {
            return self.toast("Tick the pages to extract first");
        }
        let stem = src.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or("document".into());
        let keep: HashSet<usize> = sel.iter().copied().collect();
        let remove: Vec<u32> = (0..n).filter(|i| !keep.contains(i)).map(|i| i as u32 + 1).collect();
        let count = sel.len();
        self.save_dialog(&format!("{stem}-extract.pdf"), move |u, dst| {
            match write_without_pages(&src, &dst, &remove) {
                Ok(()) => u.toast(&format!("Saved {count} page(s) to a new PDF")),
                Err(e) => u.alert("Could not extract pages", &e),
            }
        });
    }

    fn export_png(self: &Rc<Self>) {
        let (path, cur, doc) = {
            let st = self.st.borrow();
            (st.path.clone(), st.cur, st.doc.clone())
        };
        let Some(doc) = doc else { return };
        let stem = path
            .as_ref()
            .and_then(|p| p.file_stem())
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or("page".into());
        self.save_dialog(&format!("{stem}-p{}.png", cur + 1), move |u, dst| {
            let Some(pg) = doc.page(cur as i32) else { return };
            let (w, h) = pg.size();
            let s = 3.0;
            let Ok(surf) = cairo::ImageSurface::create(cairo::Format::ARgb32, (w * s) as i32, (h * s) as i32) else {
                return;
            };
            {
                let Ok(cr) = cairo::Context::new(&surf) else { return };
                cr.set_source_rgb(1.0, 1.0, 1.0);
                let _ = cr.paint();
                cr.scale(s, s);
                pg.render(&cr);
            }
            match std::fs::File::create(&dst).map_err(|e| e.to_string()).and_then(|mut f| {
                surf.write_to_png(&mut f).map_err(|e| e.to_string())
            }) {
                Ok(()) => u.toast(&format!("Saved page {} as PNG", cur + 1)),
                Err(e) => u.alert("Could not export", &e),
            }
        });
    }

    // --- live reload
    fn watch(self: &Rc<Self>, path: &Path) {
        if let Some(m) = self.mon.borrow_mut().take() {
            m.cancel();
        }
        let f = gio::File::for_path(path);
        if let Ok(m) = f.monitor_file(gio::FileMonitorFlags::NONE, gio::Cancellable::NONE) {
            let u = self.clone();
            m.connect_changed(move |_, _, _, ev| {
                use gio::FileMonitorEvent as E;
                if matches!(ev, E::ChangesDoneHint | E::Created | E::Renamed | E::MovedIn)
                    && glib::monotonic_time() > u.ignore_until.get()
                {
                    u.queue_reload(500);
                }
            });
            *self.mon.borrow_mut() = Some(m);
        }
    }

    fn queue_reload(self: &Rc<Self>, ms: u64) {
        if let Some(id) = self.reload_id.borrow_mut().take() {
            id.remove();
        }
        let u = self.clone();
        *self.reload_id.borrow_mut() = Some(glib::timeout_add_local_once(
            std::time::Duration::from_millis(ms),
            move || {
                u.reload_id.borrow_mut().take();
                let (p, cur) = {
                    let st = u.st.borrow();
                    (st.path.clone(), st.cur)
                };
                if let Some(p) = p {
                    u.load(&p, Some(cur));
                    u.toast("Reloaded");
                }
            },
        ));
    }

    // --------------------------------------------------------------- search --
    fn start_search(self: &Rc<Self>, text: &str) {
        if let Some(id) = self.search_id.borrow_mut().take() {
            id.remove();
        }
        {
            let mut st = self.st.borrow_mut();
            st.hits.clear();
            st.hit_idx = None;
        }
        self.area.queue_draw();
        let (doc, n) = {
            let st = self.st.borrow();
            (st.doc.clone(), st.n())
        };
        let Some(doc) = doc else { return };
        if text.is_empty() {
            self.find_status.set_text("");
            return;
        }
        self.find_status.set_text("Searching…");
        let text = text.to_string();
        let page = Cell::new(0usize);
        let u = self.clone();
        let id = glib::idle_add_local(move || {
            for _ in 0..3 {
                let i = page.get();
                if i >= n {
                    break;
                }
                page.set(i + 1);
                if let Some(p) = doc.page(i as i32) {
                    let hh = u.st.borrow().sizes[i].1;
                    let rects = p.find_text(&text);
                    let mut st = u.st.borrow_mut();
                    for r in rects {
                        st.hits.push((i, r.x1(), hh - r.y2(), r.x2(), hh - r.y1()));
                    }
                }
            }
            let first_found = {
                let mut st = u.st.borrow_mut();
                if st.hit_idx.is_none() && !st.hits.is_empty() {
                    let cur = st.cur;
                    let idx = st.hits.iter().position(|h| h.0 >= cur).unwrap_or(0);
                    st.hit_idx = Some(idx);
                    true
                } else {
                    false
                }
            };
            if first_found {
                u.show_hit();
            }
            u.area.queue_draw();
            if page.get() >= n {
                u.search_id.borrow_mut().take();
                let total = u.st.borrow().hits.len();
                if total == 0 {
                    u.find_status.set_text("No results");
                } else {
                    u.report_hits();
                }
                glib::ControlFlow::Break
            } else {
                glib::ControlFlow::Continue
            }
        });
        *self.search_id.borrow_mut() = Some(id);
    }

    fn report_hits(&self) {
        let st = self.st.borrow();
        if let Some(i) = st.hit_idx {
            self.find_status.set_text(&format!("{} / {}", i + 1, st.hits.len()));
        }
    }

    fn step_hit(self: &Rc<Self>, d: i32) {
        {
            let mut st = self.st.borrow_mut();
            let n = st.hits.len() as i32;
            if n == 0 {
                return;
            }
            let next = match st.hit_idx {
                None => if d > 0 { 0 } else { n - 1 },
                Some(i) => (i as i32 + d).rem_euclid(n),
            };
            st.hit_idx = Some(next as usize);
        }
        self.show_hit();
        self.report_hits();
    }

    fn show_hit(self: &Rc<Self>) {
        let y = {
            let st = self.st.borrow();
            let Some(i) = st.hit_idx else { return };
            let (p, x1, y1, x2, y2) = st.hits[i];
            let a = st.from_page(p, x1, y1);
            let b = st.from_page(p, x2, y2);
            st.tops[p] + a.1.min(b.1)
        };
        let vh = self.vadj.page_size();
        if y < self.vadj.value() + 20.0 || y > self.vadj.value() + vh - 40.0 {
            self.scroll_to(y - vh / 3.0, true);
        }
        self.area.queue_draw();
    }

    fn open_find(self: &Rc<Self>) {
        if self.st.borrow().doc.is_none() {
            return;
        }
        self.find_rev.set_reveal_child(true);
        self.find_entry.grab_focus();
        self.find_entry.select_region(0, -1);
    }

    fn close_find(self: &Rc<Self>) {
        self.find_rev.set_reveal_child(false);
        self.find_entry.set_text("");
        self.start_search("");
        self.area.grab_focus();
    }

    // ----------------------------------------------------------------- keys --
    fn on_key(self: &Rc<Self>, key: gdk::Key, state: gdk::ModifierType) -> glib::Propagation {
        use glib::Propagation::{Proceed, Stop};
        if gtk::prelude::GtkWindowExt::focus(&self.win).map_or(false, |w| w.dynamic_cast_ref::<gtk::Editable>().is_some()) {
            return Proceed;
        }
        let ctrl = state.contains(gdk::ModifierType::CONTROL_MASK);
        let page = self.vadj.page_size() * 0.9;
        let cur = self.st.borrow().cur;
        let n = self.st.borrow().n();
        let h = self.area.height() as f64 / 2.0;

        if ctrl {
            match key {
                gdk::Key::o | gdk::Key::O => self.open_dialog(),
                gdk::Key::f | gdk::Key::F => self.open_find(),
                gdk::Key::b | gdk::Key::B => self.toggle_sidebar(),
                gdk::Key::e | gdk::Key::E => self.export_png(),
                gdk::Key::q | gdk::Key::w => self.win.close(),
                gdk::Key::plus | gdk::Key::equal => self.zoom_at(1.25, h),
                gdk::Key::minus => self.zoom_at(0.8, h),
                gdk::Key::_0 => {
                    {
                        let mut st = self.st.borrow_mut();
                        st.fit = Fit::Free;
                        st.zoom = 1.0;
                    }
                    self.relayout(0.0);
                }
                _ => return Proceed,
            }
            return Stop;
        }
        match key {
            gdk::Key::Escape => {
                if self.present.get() {
                    self.toggle_presentation();
                } else if self.find_rev.reveals_child() {
                    self.close_find();
                }
            }
            gdk::Key::j | gdk::Key::Down => self.scroll_v(80.0, true),
            gdk::Key::k | gdk::Key::Up => self.scroll_v(-80.0, true),
            gdk::Key::Page_Down | gdk::Key::space => self.scroll_v(page, true),
            gdk::Key::Page_Up => self.scroll_v(-page, true),
            gdk::Key::Home => self.goto_page(0, true),
            gdk::Key::End => self.goto_page(n.saturating_sub(1), true),
            gdk::Key::Right | gdk::Key::l => {
                if self.hbar.is_visible() { self.scroll_h(60.0) } else { self.goto_page(cur + 1, true) }
            }
            gdk::Key::Left | gdk::Key::h => {
                if self.hbar.is_visible() { self.scroll_h(-60.0) } else { self.goto_page(cur.saturating_sub(1), true) }
            }
            gdk::Key::plus | gdk::Key::equal => self.zoom_at(1.25, h),
            gdk::Key::minus => self.zoom_at(0.8, h),
            gdk::Key::w => self.set_fit(Fit::Width),
            gdk::Key::p => self.set_fit(Fit::Page),
            gdk::Key::r => self.rotate(90),
            gdk::Key::R => self.rotate(-90),
            gdk::Key::i => self.toggle_invert(),
            gdk::Key::n => self.step_hit(1),
            gdk::Key::N => self.step_hit(-1),
            gdk::Key::slash => self.open_find(),
            gdk::Key::g => {
                self.expanded.set(true);
                self.stack.set_visible_child_name("tools");
                self.apply_expanded();
                self.page_entry.grab_focus();
                self.page_entry.select_region(0, -1);
            }
            gdk::Key::F4 | gdk::Key::F9 => self.toggle_sidebar(),
            gdk::Key::F5 => self.toggle_presentation(),
            gdk::Key::F11 => self.toggle_fullscreen(),
            gdk::Key::q => self.win.close(),
            _ => return Proceed,
        }
        Stop
    }
}

// --------------------------------------------------------------------- main --
fn install_css() {
    let provider = gtk::CssProvider::new();
    provider.load_from_data(&build_css(&palette()));
    if let Some(display) = gdk::Display::default() {
        gtk::style_context_add_provider_for_display(&display, &provider, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
    }
}

/// glibc: give big page buffers back to the OS instead of keeping them in per-thread arenas.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn tune_malloc() {
    extern "C" {
        fn mallopt(param: i32, value: i32) -> i32;
    }
    // M_TRIM_THRESHOLD = -1, M_MMAP_THRESHOLD = -3, M_ARENA_MAX = -8
    unsafe {
        mallopt(-8, 2);
        mallopt(-3, 128 * 1024);
        mallopt(-1, 1024 * 1024);
    }
}
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn tune_malloc() {}

fn main() -> glib::ExitCode {
    tune_malloc();
    let app = gtk::Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::HANDLES_OPEN)
        .build();
    app.connect_startup(|_| install_css());
    app.connect_activate(|a| {
        Ui::new(a).win.present();
    });
    app.connect_open(|a, files, _| {
        for f in files {
            let ui = Ui::new(a);
            ui.win.present();
            if let Some(p) = f.path() {
                ui.load(&p, None);
            }
        }
    });
    app.run()
}
