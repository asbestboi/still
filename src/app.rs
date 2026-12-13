use crate::io::{self, Doc, ExportSettings, Format};
use crate::layers::{Blend, Layer};
use crate::masks::{self, BrushStroke, Local, Mask, Refine, Seed, Shape};
use crate::pipeline::{self, Aspect, Histogram, Img, Params};
use crate::retouch::CloneStroke;
use crate::search::{self, Place};
use crate::ui_kit::{self as k, Btn, Fmt};
use egui::{Align2, Color32, CornerRadius, Id, Pos2, Rect, Response, Sense, Stroke, Ui, Vec2, pos2, vec2};
use crate::browse;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

// ---------------------------------------------------------------------------
// Background work
// ---------------------------------------------------------------------------

enum Job {
    /// `overlay`: mask index and its wash colour. `draft`: render at half size (fast, while dragging).
    /// `logical_w`: width of the working preview, which the canvas lays out by.
    /// `true_px`: the source is the picture at its real resolution, so the
    /// result can be shown as crisp pixels when zoomed in.
    Preview { src: Arc<Img>, logical_w: usize, params: Params, generation: u64, frame: Frame, overlay: Option<(usize, u32)>, draft: bool, true_px: bool },
    Thumbs { src: Arc<Img>, looks: Vec<Params>, ver: u64 },
}

enum Msg {
    /// `scale`: how many preview pixels one image pixel covers (2 for drafts).
    Preview { generation: u64, image: Arc<egui::ColorImage>, hist: Histogram, ms: f32, frame: Frame, overlay: Option<egui::ColorImage>, scale: f32, draft: bool, true_px: bool },
    Thumbs { ver: u64, images: Vec<egui::ColorImage> },
    Loaded(Result<Doc, String>),
    Picked(PathBuf),
    ExportTo(PathBuf),
    Exported(Result<PathBuf, String>),
    DialogClosed,
    LooksImported(Vec<(String, Params)>, Vec<String>),
    Info(String, Option<PathBuf>),
    Repreviewed(PathBuf, Arc<Img>),
    LayerFiles(Vec<PathBuf>),
    SaveProjectTo(PathBuf),
    LayerReady(Result<(PathBuf, f32), String>),
    /// A sharper source for zoomed-in viewing: photo, long edge, image.
    DetailReady(PathBuf, u32, Arc<Img>),
    /// An update check finished; `true` when asked for by hand.
    UpdateChecked(Result<Option<crate::update::Release>, String>, bool),
    UpdateProgress(f32),
    UpdateInstalled(Result<PathBuf, String>),
    FontImported(Result<String, String>),
    /// A plugin was installed (its name) or couldn't be.
    PluginInstalled(Result<String, String>),
    /// Photos browser: the folder to go through.
    BrowseDir(PathBuf),
    /// Photos browser: a photo's big view (if asked for) and thumbnail; no thumbnail when it couldn't be read.
    /// `kind` is what was asked for (see `LoadReq`); `size` the photo's own pixels.
    BrowseLoaded { path: PathBuf, kind: u8, view: Option<egui::ColorImage>, thumb: Option<egui::ColorImage>, hist: Option<Histogram>, size: [u32; 2] },
}

/// What the Plugins part of Settings asked for.
enum PluginAction {
    Install,
    ImportFolder,
    Toggle(usize, bool),
    Update(usize),
    Remove(usize),
    Reveal,
}

/// Where an update stands, for the banner and Settings.
#[derive(Clone)]
enum Upd {
    Idle,
    Checking,
    UpToDate,
    Available(crate::update::Release),
    Downloading(crate::update::Release, f32),
    Ready(crate::update::Release, PathBuf),
    Failed(String),
}

/// Texture filtering: real pixels stay crisp squares when magnified (if the
/// pixel view is on); anything resampled is smoothed.
fn tex_options(true_px: bool, pixel_view: bool) -> egui::TextureOptions {
    if true_px && pixel_view {
        egui::TextureOptions { magnification: egui::TextureFilter::Nearest, ..egui::TextureOptions::LINEAR }
    } else {
        egui::TextureOptions::LINEAR
    }
}

/// A fresh random seed (from the clock; good enough for arrangements).
fn random_seed() -> u32 {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1);
    let mut z = t.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    (z % 9_999_999) as u32 + 1
}

/// Largest long edge used for the sharper zoomed-in preview.
const DETAIL_MAX: u32 = 4000;
/// How many recent files the start screen remembers.
const RECENT_MAX: usize = 8;
const OVERLAY_COLORS: [u32; 3] = [0xFF2D28, 0x30D158, 0x0A84FF];
const CANVAS_COLORS: [Color32; 3] = [k::CANVAS, Color32::from_rgb(28, 28, 30), Color32::from_rgb(72, 72, 76)];

fn to_color_image(img: &Img) -> egui::ColorImage {
    // a transparent source (the unedited original) over the checkerboard too
    if let Some(a) = &img.alpha {
        return to_color_image_cutout(img, a);
    }
    let mut rgb = Vec::with_capacity(img.w * img.h * 3);
    for p in &img.px {
        for c in p {
            rgb.push((c.clamp(0.0, 1.0) * 255.0 + 0.5) as u8);
        }
    }
    egui::ColorImage::from_rgb([img.w, img.h], &rgb)
}

/// The picture over a grey checkerboard where it's transparent: a
/// transparent source, or where masks have cut it out.
fn to_color_image_cutout(img: &Img, alpha: &[f32]) -> egui::ColorImage {
    let cell = (img.w.max(img.h) / 90).max(4);
    let mut rgb = Vec::with_capacity(img.w * img.h * 3);
    for (i, p) in img.px.iter().enumerate() {
        let (x, y) = (i % img.w, i / img.w);
        let check = if (x / cell + y / cell).is_multiple_of(2) { 0.42 } else { 0.30 };
        let a = alpha[i].clamp(0.0, 1.0);
        for c in p {
            rgb.push(((c.clamp(0.0, 1.0) * a + check * (1.0 - a)) * 255.0 + 0.5) as u8);
        }
    }
    egui::ColorImage::from_rgb([img.w, img.h], &rgb)
}

/// The mask as a translucent red wash, like a rubylith.
fn overlay_image(a: &[f32], w: usize, h: usize, c: u32) -> egui::ColorImage {
    let mut rgba = Vec::with_capacity(w * h * 4);
    let (r, g, b) = ((c >> 16) as u8, (c >> 8) as u8, c as u8);
    for v in a {
        rgba.extend_from_slice(&[r, g, b, (v.clamp(0.0, 1.0) * 150.0) as u8]);
    }
    egui::ColorImage::from_rgba_unmultiplied([w, h], &rgba)
}

fn spawn_worker(ctx: egui::Context, jobs: Receiver<Job>, out: Sender<Msg>) {
    std::thread::spawn(move || {
        let mut cache = pipeline::StageCache::default();
        // the last preview source and its half-size copy for drafts
        let mut halves: Option<(Arc<Img>, Arc<Img>)> = None;
        while let Ok(first) = jobs.recv() {
            // coalesce: only the newest preview / thumbnail request matters
            let mut preview = None;
            let mut thumbs = None;
            let mut take = |j: Job| match j {
                Job::Preview { .. } => preview = Some(j),
                Job::Thumbs { .. } => thumbs = Some(j),
            };
            take(first);
            while let Ok(j) = jobs.try_recv() {
                take(j);
            }
            if let Some(Job::Preview { src, logical_w, params, generation, frame, overlay, draft, true_px }) = preview {
                let t = Instant::now();
                let full_w = logical_w as f32;
                let src = if draft {
                    match &halves {
                        Some((full, h)) if Arc::ptr_eq(full, &src) => h.clone(),
                        _ => {
                            let h = Arc::new(pipeline::half(&src));
                            halves = Some((src.clone(), h.clone()));
                            h
                        }
                    }
                } else {
                    src
                };
                let scale = full_w / src.w.max(1) as f32;
                let r = pipeline::process_cached(&src, &params, overlay.map(|o| o.0), &mut cache);
                let img = &r.img;
                let overlay = r.overlay.zip(overlay).map(|(a, (_, rgb))| overlay_image(&a, img.w, img.h, rgb));
                let hist = pipeline::histogram(img);
                let image = Arc::new(match &r.alpha {
                    Some(a) => to_color_image_cutout(img, a),
                    None => to_color_image(img),
                });
                let ms = t.elapsed().as_secs_f32() * 1000.0;
                let _ = out.send(Msg::Preview { generation, image, hist, ms, frame, overlay, scale, draft, true_px: true_px && !draft });
                ctx.request_repaint();
            }
            if let Some(Job::Thumbs { src, looks, ver }) = thumbs {
                use rayon::prelude::*;
                let images = looks
                    .par_iter()
                    .map(|p| {
                        let r = pipeline::process_ext(&src, p, None);
                        match &r.alpha {
                            Some(a) => to_color_image_cutout(&r.img, a),
                            None => to_color_image(&r.img),
                        }
                    })
                    .collect();
                let _ = out.send(Msg::Thumbs { ver, images });
                ctx.request_repaint();
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Photos browser loading
// ---------------------------------------------------------------------------

/// Long edge of the big picture in the Photos browser.
const BROWSE_VIEW_EDGE: u32 = 2000;
/// Long edge of the zoomed-in picture: every pixel of nearly any photo,
/// within what a GPU texture can hold.
const BROWSE_FULL_EDGE: u32 = 8192;
/// How far the Photos browser zooms in, in screen points per photo pixel.
const BROWSE_MAX_PX: f32 = 8.0;
/// Long edge of a filmstrip thumbnail.
const BROWSE_THUMB_EDGE: u32 = 240;
/// How many photos either side of the current one keep their big picture.
const BROWSE_KEEP: usize = 2;
/// The colour of a marked photo's badge.
const MARK_COLOR: Color32 = Color32::from_rgb(255, 204, 0);

/// A photo to load for the browser, and what for: 0 its thumbnail, 1 the big
/// picture, 2 every pixel (zoomed in).
type LoadReq = (PathBuf, u8);

/// What the browser wants loaded, most wanted first, and what's being loaded now.
#[derive(Default)]
struct LoadQueue {
    want: Vec<LoadReq>,
    busy: HashSet<LoadReq>,
}

type SharedQueue = Arc<(Mutex<LoadQueue>, Condvar)>;

fn spawn_browse_loaders(ctx: egui::Context, queue: SharedQueue, out: Sender<Msg>) {
    let n = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(2, 4) - 1;
    for _ in 0..n {
        let (ctx, queue, out) = (ctx.clone(), queue.clone(), out.clone());
        std::thread::spawn(move || {
            loop {
                let req = {
                    let (m, cv) = &*queue;
                    let mut q = m.lock().unwrap_or_else(|e| e.into_inner());
                    loop {
                        if let Some(i) = q.want.iter().position(|r| !q.busy.contains(r)) {
                            let r = q.want.remove(i);
                            q.busy.insert(r.clone());
                            break r;
                        }
                        q = cv.wait(q).unwrap_or_else(|e| e.into_inner());
                    }
                };
                let rgb = |i: image::RgbImage| egui::ColorImage::from_rgb([i.width() as usize, i.height() as usize], i.as_raw());
                let edge = match req.1 {
                    1 => Some(BROWSE_VIEW_EDGE),
                    2 => Some(BROWSE_FULL_EDGE),
                    _ => None,
                };
                let (view, thumb, hist, size) = match browse::load(&req.0, edge, BROWSE_THUMB_EDGE) {
                    Ok(l) => {
                        let hist = l.view.as_ref().filter(|_| req.1 == 1).map(browse::histogram);
                        (l.view.map(rgb), Some(rgb(l.thumb)), hist, l.size)
                    }
                    Err(_) => (None, None, None, [0, 0]),
                };
                queue.0.lock().unwrap_or_else(|e| e.into_inner()).busy.remove(&req);
                if out.send(Msg::BrowseLoaded { path: req.0, kind: req.1, view, thumb, hist, size }).is_err() {
                    return;
                }
                ctx.request_repaint();
            }
        });
    }
}

/// The Photos browser: a folder of photos to go through, mark and bin.
struct Browser {
    dir: Option<PathBuf>,
    /// The folder's photos in shooting order, with when each last changed.
    files: Vec<(PathBuf, Option<std::time::SystemTime>)>,
    cur: Option<PathBuf>,
    /// 0 all, 1 only marked
    show: usize,
    thumbs: HashMap<PathBuf, egui::TextureHandle>,
    views: HashMap<PathBuf, egui::TextureHandle>,
    /// Every pixel of the current photo, once zoomed in past the big picture.
    full: HashMap<PathBuf, egui::TextureHandle>,
    /// Brightness histograms of the photos that have their big picture.
    hists: HashMap<PathBuf, Histogram>,
    /// Each photo's own size in pixels, so 100 % means real pixels.
    sizes: HashMap<PathBuf, [u32; 2]>,
    failed: HashSet<PathBuf>,
    /// Plain stems of photos that have an edited copy in the folder.
    edited: HashSet<String>,
    queue: SharedQueue,
    /// What was last put in the queue, so it is only rebuilt when something changed.
    want_key: Option<(Option<PathBuf>, usize, usize, usize, bool)>,
    /// Filmstrip scroll position, and whether to bring the current photo into view.
    strip_x: f32,
    reveal: bool,
    /// Zoom (1 fits the photo in the window) and pan (screen points), and
    /// the photo they belong to: another photo starts fitted again.
    zoom: f32,
    pan: Vec2,
    zoom_of: Option<PathBuf>,
    /// The big picture is magnified, so every pixel should be loaded.
    want_full: bool,
    show_hist: bool,
}

impl Browser {
    /// Drop everything loaded for a photo (it changed or went away).
    fn forget(&mut self, p: &PathBuf) {
        self.thumbs.remove(p);
        self.views.remove(p);
        self.full.remove(p);
        self.hists.remove(p);
        self.sizes.remove(p);
        self.failed.remove(p);
    }

    /// Keep what's loaded for a photo that was renamed.
    fn rename(&mut self, from: &std::path::Path, to: &std::path::Path) {
        let to = to.to_path_buf();
        for map in [&mut self.thumbs, &mut self.views, &mut self.full] {
            if let Some(t) = map.remove(from) {
                map.insert(to.clone(), t);
            }
        }
        if let Some(h) = self.hists.remove(from) {
            self.hists.insert(to.clone(), h);
        }
        if let Some(sz) = self.sizes.remove(from) {
            self.sizes.insert(to.clone(), sz);
        }
        if self.failed.remove(from) {
            self.failed.insert(to.clone());
        }
        if self.zoom_of.as_deref() == Some(from) {
            self.zoom_of = Some(to);
        }
    }
}

// ---------------------------------------------------------------------------
// App state
// ---------------------------------------------------------------------------

/// What the Adjust, Effects and Glitch tabs edit ("Apply To").
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
enum Target {
    /// The whole photo's own settings.
    #[default]
    Photo,
    /// Mask i's own settings.
    Mask(usize),
    /// Layer i's own settings.
    Layer(usize),
}

impl Target {
    /// Follow mask `i` to its new place (None: it's gone, back to the photo).
    fn remap_mask(self, f: impl Fn(usize) -> Option<usize>) -> Target {
        match self {
            Target::Mask(i) => f(i).map(Target::Mask).unwrap_or(Target::Photo),
            t => t,
        }
    }

    /// The same for layer `i`.
    fn remap_layer(self, f: impl Fn(usize) -> Option<usize>) -> Target {
        match self {
            Target::Layer(i) => f(i).map(Target::Layer).unwrap_or(Target::Photo),
            t => t,
        }
    }
}

#[derive(PartialEq, Clone, Copy)]
enum Tab {
    Presets,
    Adjust,
    Masks,
    Retouch,
    Layers,
    Effects,
    Glitch,
    Crop,
}
const TABS: [(Tab, &str); 8] = [
    (Tab::Presets, "Presets"),
    (Tab::Adjust, "Adjust"),
    (Tab::Masks, "Masks"),
    (Tab::Retouch, "Retouch"),
    (Tab::Layers, "Layers"),
    (Tab::Effects, "Effects"),
    (Tab::Glitch, "Glitch"),
    (Tab::Crop, "Crop"),
];

/// What the preview texture shows, so overlays can be mapped onto it.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Frame {
    /// The finished picture, border included.
    Output,
    /// The whole rotated frame, ignoring the crop (Crop tab).
    Uncropped,
    /// Cropped but without the border (Masks tab).
    Unbordered,
}

/// An in-progress drag on a mask.
#[derive(Clone)]
enum MaskDrag {
    Paint,
    Handle { id: u8, offset: Vec2, origin: Pos2, start: Shape },
}

/// An in-progress transform of a layer on the canvas.
#[derive(Clone)]
struct LayerDrag {
    /// 0 move, 1 scale (corner), 2 rotate
    kind: u8,
    start: Layer,
    origin: Pos2,
    /// Scaling: the point (in the layer's own frame, -1..1) that stays put.
    anchor: Vec2,
}

/// How close (screen pixels) the magnet starts pulling.
const MAGNET_PX: f32 = 10.0;

/// A layer's rectangle on screen, for the magnet.
fn layer_box(l: &Layer, map: &Map) -> crate::magnet::Box2 {
    let (w, h) = l.size(map.long());
    crate::magnet::Box2 { c: map.n2s([l.x, l.y]), half: vec2(w, h) * 0.5, rot: l.rotation.to_radians() }
}

/// Screen-space outline of a layer: centre, the four corners, and the rotate knob.
fn layer_frame(l: &Layer, map: &Map) -> (Pos2, [Pos2; 4], Pos2) {
    let c = map.n2s([l.x, l.y]);
    let (w, h) = l.size(map.long());
    let (s, co) = l.rotation.to_radians().sin_cos();
    let ax = vec2(co, s) * (w * 0.5);
    let ay = vec2(-s, co) * (h * 0.5);
    let corners = [c - ax - ay, c + ax - ay, c + ax + ay, c - ax + ay];
    let knob = c - ay - vec2(-s, co) * 26.0;
    (c, corners, knob)
}

/// Mid-edge stretch handles: (kind, position). 3 right, 4 left, 5 bottom, 6 top.
fn layer_edges(l: &Layer, map: &Map) -> [(u8, Pos2); 4] {
    let c = map.n2s([l.x, l.y]);
    let (w, h) = l.size(map.long());
    let (s, co) = l.rotation.to_radians().sin_cos();
    let ax = vec2(co, s) * (w * 0.5);
    let ay = vec2(-s, co) * (h * 0.5);
    [(3, c + ax), (4, c - ax), (5, c + ay), (6, c - ay)]
}

/// Snap `v` to the nearest of `targets` within `dist` screen pixels.
fn snap(v: f32, targets: &[f32], dist: f32) -> Option<f32> {
    targets.iter().copied().filter(|t| (t - v).abs() < dist).min_by(|a, b| (a - v).abs().total_cmp(&(b - v).abs()))
}

/// Is `p` inside the layer's (rotated, possibly bent) outline?
fn layer_contains(l: &Layer, map: &Map, p: Pos2) -> bool {
    let c = map.n2s([l.x, l.y]);
    let (w, h) = l.size(map.long());
    let (s, co) = l.rotation.to_radians().sin_cos();
    let d = p - c;
    let (u, v) = (d.x * co + d.y * s, -d.x * s + d.y * co);
    if l.warp.is_identity() {
        // only the part the crop keeps can be picked
        let c = l.crop_rect();
        let (nu, nv) = (u / w.max(1e-3) + 0.5, v / h.max(1e-3) + 0.5);
        return (c[0]..=c[2]).contains(&nu) && (c[1]..=c[3]).contains(&nv);
    }
    point_in_polygon(&l.outline(map.long(), 12), [u, v])
}

/// Even-odd test of `p` against a closed polygon.
fn point_in_polygon(poly: &[[f32; 2]], p: [f32; 2]) -> bool {
    let mut inside = false;
    let n = poly.len();
    for i in 0..n {
        let (a, b) = (poly[i], poly[(i + n - 1) % n]);
        if (a[1] > p[1]) != (b[1] > p[1]) && p[0] < (b[0] - a[0]) * (p[1] - a[1]) / (b[1] - a[1]) + a[0] {
            inside = !inside;
        }
    }
    inside
}

/// A point in the layer's own unit square (0..1 across and down, as bent) on screen.
fn unit_to_screen(l: &Layer, map: &Map, q: [f32; 2]) -> Pos2 {
    let c = map.n2s([l.x, l.y]);
    let (w, h) = l.size(map.long());
    let (s, co) = l.rotation.to_radians().sin_cos();
    let (x, y) = ((q[0] - 0.5) * w, (q[1] - 0.5) * h);
    c + vec2(x * co - y * s, x * s + y * co)
}

/// A screen point in the layer's own unit square.
fn screen_to_unit(l: &Layer, map: &Map, p: Pos2) -> [f32; 2] {
    let c = map.n2s([l.x, l.y]);
    let (w, h) = l.size(map.long());
    let (s, co) = l.rotation.to_radians().sin_cos();
    let d = p - c;
    let (x, y) = (d.x * co + d.y * s, -d.x * s + d.y * co);
    [x / w.max(1e-3) + 0.5, y / h.max(1e-3) + 0.5]
}

/// The draggable points of the bend: perspective corners (mode 1) or mesh points (mode 2).
fn warp_handles(l: &Layer, map: &Map, mode: u8) -> Vec<Pos2> {
    match mode {
        1 => l.warp.quad().iter().map(|q| unit_to_screen(l, map, *q)).collect(),
        2 if l.warp.has_mesh() => {
            let h = crate::layers::Homography::square_to_quad(l.warp.quad());
            (0..l.warp.points()).map(|k| unit_to_screen(l, map, l.warp.apply(&h, l.warp.mesh_rest(k)[0], l.warp.mesh_rest(k)[1]))).collect()
        }
        _ => Vec::new(),
    }
}

/// A text layer's default name: its first line.
fn text_name(t: &str) -> String {
    let line = t.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("Text");
    let mut n: String = line.chars().take(32).collect();
    if line.chars().count() > 32 {
        n.push('…');
    }
    n
}

/// A clone stroke drawn straight onto the preview while it's painted, so the
/// brush keeps up with the pointer however slow the full render is. It works
/// like `retouch::apply` (copies from the picture as it was before the
/// stroke, the dabs' coverage is their maximum times the opacity), only on
/// the finished preview instead of the photo underneath.
struct CloneLive {
    /// What's painted so far, as opaque pixels over the preview, and the
    /// same on this side.
    tex: egui::TextureHandle,
    out: egui::ColorImage,
    /// The picture the stroke copies from: the preview as the stroke
    /// started, with any earlier stroke still waiting for its render.
    base: egui::ColorImage,
    /// The stroke's coverage, before opacity.
    alpha: Vec<f32>,
    /// Box of `out` painted on: x0, y0, x1, y1.
    dirty: Option<[usize; 4]>,
    /// Brush radius and its hard core, in texture pixels; opacity.
    r: f32,
    hard: f32,
    flow: f32,
    /// Source minus brush, in texture pixels.
    d: [f32; 2],
    /// The last dab and how far along the spacing it is.
    last: [f32; 2],
    carry: f32,
    /// Once the stroke is done: the preview generation that has it.
    until: Option<u64>,
}

impl CloneLive {
    fn new(ctx: &egui::Context, shown: &egui::ColorImage, opts: egui::TextureOptions) -> Self {
        let size = shown.size;
        let out = egui::ColorImage::filled(size, Color32::TRANSPARENT);
        CloneLive {
            tex: ctx.load_texture("clone_live", out.clone(), opts),
            out,
            base: shown.clone(),
            alpha: vec![0.0; size[0] * size[1]],
            dirty: None,
            r: 0.5,
            hard: 0.0,
            flow: 1.0,
            d: [0.0; 2],
            last: [0.0; 2],
            carry: 0.0,
            until: None,
        }
    }

    /// The preview now has every stroke: start over from it.
    fn clear(&mut self, shown: &egui::ColorImage, opts: egui::TextureOptions) {
        if let Some([x0, y0, x1, y1]) = self.dirty.take() {
            let w = self.out.size[0];
            for y in y0..y1 {
                self.out.pixels[y * w + x0..y * w + x1].fill(Color32::TRANSPARENT);
                self.alpha[y * w + x0..y * w + x1].fill(0.0);
            }
            self.tex.set_partial([x0, y0], egui::ColorImage::filled([x1 - x0, y1 - y0], Color32::TRANSPARENT), opts);
        }
        self.base.pixels.copy_from_slice(&shown.pixels);
    }

    /// Another stroke starts before the last one rendered: it copies from
    /// the picture with the last one, and that one stays on screen.
    fn bake(&mut self) {
        if let Some([x0, y0, x1, y1]) = self.dirty {
            let w = self.out.size[0];
            for y in y0..y1 {
                for i in y * w + x0..y * w + x1 {
                    if self.out.pixels[i].a() > 0 {
                        self.base.pixels[i] = self.out.pixels[i];
                    }
                    self.alpha[i] = 0.0;
                }
            }
        }
    }

    /// Stamp dabs along the line from the last one to `to` (just `to` when
    /// `first`), and put what changed on the texture.
    fn dab_to(&mut self, to: [f32; 2], opts: egui::TextureOptions, first: bool) {
        let (w, h) = (self.base.size[0], self.base.size[1]);
        let r = self.r;
        let spacing = (r * 0.2).max(0.5);
        let mut dabs = Vec::new();
        if first {
            dabs.push(to);
        } else {
            let p = self.last;
            let len = ((to[0] - p[0]).powi(2) + (to[1] - p[1]).powi(2)).sqrt();
            let mut t = spacing - self.carry;
            while t <= len {
                let f = t / len;
                dabs.push([p[0] + (to[0] - p[0]) * f, p[1] + (to[1] - p[1]) * f]);
                t += spacing;
            }
            self.carry = (self.carry + len) % spacing;
        }
        self.last = to;
        let clampx = |v: f32| (v.max(0.0) as usize).min(w);
        let clampy = |v: f32| (v.max(0.0) as usize).min(h);
        let (mut bx0, mut by0, mut bx1, mut by1) = (w, h, 0, 0);
        for d in &dabs {
            let (ix0, iy0) = (clampx((d[0] - r).floor()), clampy((d[1] - r).floor()));
            let (ix1, iy1) = (clampx((d[0] + r).ceil()), clampy((d[1] + r).ceil()));
            (bx0, by0, bx1, by1) = (bx0.min(ix0), by0.min(iy0), bx1.max(ix1), by1.max(iy1));
            for y in iy0..iy1 {
                let dy = y as f32 + 0.5 - d[1];
                let row = &mut self.alpha[y * w..(y + 1) * w];
                for x in ix0..ix1 {
                    let dx = x as f32 + 0.5 - d[0];
                    let dist = (dx * dx + dy * dy).sqrt();
                    if dist < r {
                        let v = 1.0 - pipeline::smoothstep(self.hard, r + 1e-3, dist);
                        let o = &mut row[x];
                        *o = o.max(v);
                    }
                }
            }
        }
        if bx1 <= bx0 || by1 <= by0 {
            return;
        }
        // the changed box, composited onto the picture from before the stroke
        for y in by0..by1 {
            for x in bx0..bx1 {
                let i = y * w + x;
                let a = self.alpha[i] * self.flow;
                if a <= 1e-4 {
                    continue;
                }
                let dst = self.base.pixels[i];
                // copying from past the preview (outside the crop) shows once rendered
                self.out.pixels[i] = match self.sample(x as f32 + 0.5 + self.d[0], y as f32 + 0.5 + self.d[1]) {
                    Some(src) => {
                        let mix = |d: u8, s: f32| (d as f32 + (s - d as f32) * a).round().clamp(0.0, 255.0) as u8;
                        Color32::from_rgba_premultiplied(mix(dst.r(), src[0]), mix(dst.g(), src[1]), mix(dst.b(), src[2]), mix(dst.a(), src[3]))
                    }
                    None => dst,
                };
            }
        }
        let (bw, bh) = (bx1 - bx0, by1 - by0);
        let mut part = Vec::with_capacity(bw * bh);
        for y in by0..by1 {
            part.extend_from_slice(&self.out.pixels[y * w + bx0..y * w + bx1]);
        }
        self.tex.set_partial([bx0, by0], egui::ColorImage::new([bw, bh], part), opts);
        self.dirty = Some(match self.dirty {
            Some(b) => [b[0].min(bx0), b[1].min(by0), b[2].max(bx1), b[3].max(by1)],
            None => [bx0, by0, bx1, by1],
        });
    }

    /// Bilinear sample of the base (premultiplied); `None` outside it.
    fn sample(&self, x: f32, y: f32) -> Option<[f32; 4]> {
        let (w, h) = (self.base.size[0], self.base.size[1]);
        if x < 0.0 || y < 0.0 || x > w as f32 || y > h as f32 {
            return None;
        }
        let (fx, fy) = ((x - 0.5).clamp(0.0, (w - 1) as f32), (y - 0.5).clamp(0.0, (h - 1) as f32));
        let (x0, y0) = (fx as usize, fy as usize);
        let (x1, y1) = ((x0 + 1).min(w - 1), (y0 + 1).min(h - 1));
        let (tx, ty) = (fx - x0 as f32, fy - y0 as f32);
        let px = |x: usize, y: usize| {
            let c = self.base.pixels[y * w + x];
            [c.r() as f32, c.g() as f32, c.b() as f32, c.a() as f32]
        };
        let (a, b, c, d) = (px(x0, y0), px(x1, y0), px(x0, y1), px(x1, y1));
        Some(std::array::from_fn(|i| {
            let top = a[i] + (b[i] - a[i]) * tx;
            let bot = c[i] + (d[i] - c[i]) * tx;
            top + (bot - top) * ty
        }))
    }
}

/// Maps between normalised frame coordinates and the screen.
#[derive(Clone, Copy)]
struct Map {
    img: Rect,
    c: [f32; 4],
}

impl Map {
    fn n2s(&self, n: [f32; 2]) -> Pos2 {
        let c = self.c;
        pos2(
            self.img.left() + (n[0] - c[0]) / (c[2] - c[0]) * self.img.width(),
            self.img.top() + (n[1] - c[1]) / (c[3] - c[1]) * self.img.height(),
        )
    }
    fn s2n(&self, p: Pos2) -> [f32; 2] {
        let c = self.c;
        [
            c[0] + (p.x - self.img.left()) / self.img.width() * (c[2] - c[0]),
            c[1] + (p.y - self.img.top()) / self.img.height() * (c[3] - c[1]),
        ]
    }
    /// Size of the whole frame on screen.
    fn frame(&self) -> Vec2 {
        vec2(self.img.width() / (self.c[2] - self.c[0]), self.img.height() / (self.c[3] - self.c[1]))
    }
    /// Screen pixels per long-edge unit.
    fn long(&self) -> f32 {
        let f = self.frame();
        f.x.max(f.y)
    }
}

/// Brush size slider (0..1) → radius in long-edge units, perceptually spaced.
fn brush_radius(t: f32) -> f32 {
    0.004 * 75f32.powf(t.clamp(0.0, 1.0))
}

/// Screen positions of a shape's handles.
fn mask_handles(shape: &Shape, map: &Map) -> Vec<(u8, Pos2)> {
    match shape {
        Shape::Linear { a, b } => {
            let (a, b) = (map.n2s(*a), map.n2s(*b));
            vec![(0, a), (1, b), (2, a + (b - a) * 0.5)]
        }
        Shape::Radial { c, rx, ry, angle, .. } => {
            let (rx, ry) = (*rx, *ry);
            let cs = map.n2s(*c);
            let l = map.long();
            let ax = vec2(angle.cos(), angle.sin());
            let ay = vec2(-ax.y, ax.x);
            vec![(10, cs), (11, cs + ax * rx * l), (12, cs - ax * rx * l), (13, cs + ay * ry * l), (14, cs - ay * ry * l)]
        }
        _ => Vec::new(),
    }
}

/// New shape for a handle dragged to `p` (pointer + grab offset), `delta` since the grab.
fn drag_handle(start: &Shape, id: u8, p: Pos2, delta: Vec2, map: &Map) -> Shape {
    let f = map.frame();
    let dn = [delta.x / f.x, delta.y / f.y];
    let add = |q: [f32; 2]| [q[0] + dn[0], q[1] + dn[1]];
    match (start.clone(), id) {
        (Shape::Linear { b, .. }, 0) => Shape::Linear { a: map.s2n(p), b },
        (Shape::Linear { a, .. }, 1) => Shape::Linear { a, b: map.s2n(p) },
        (Shape::Linear { a, b }, _) => Shape::Linear { a: add(a), b: add(b) },
        (Shape::Radial { c, rx, ry, angle, feather }, 10) => Shape::Radial { c: add(c), rx, ry, angle, feather },
        (Shape::Radial { c, ry, feather, .. }, 11 | 12) => {
            let mut v = p - map.n2s(c);
            if id == 12 {
                v = -v;
            }
            Shape::Radial { c, rx: (v.length() / map.long()).max(0.005), ry, angle: v.y.atan2(v.x), feather }
        }
        (Shape::Radial { c, rx, angle, feather, .. }, _) => {
            let v = p - map.n2s(c);
            let ay = vec2(-angle.sin(), angle.cos());
            Shape::Radial { c, rx, ry: (v.dot(ay).abs() / map.long()).max(0.005), angle, feather }
        }
        (s, _) => s,
    }
}

/// Index of the object-selection point under `p`, if any.
fn seed_at(shape: &Shape, map: &Map, p: Pos2) -> Option<usize> {
    let Shape::Object { seeds, .. } = shape else { return None };
    seeds
        .iter()
        .enumerate()
        .map(|(i, s)| (i, map.n2s(s.p).distance(p)))
        .filter(|(_, d)| *d < 10.0)
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(i, _)| i)
}

/// Composition guides over `r`.
fn draw_guides(painter: &egui::Painter, r: Rect, thirds: f32, golden: bool) {
    if thirds > 0.01 {
        let st = Stroke::new(1.0, Color32::from_white_alpha((thirds * 110.0) as u8));
        for t in [1.0 / 3.0, 2.0 / 3.0] {
            let (x, y) = (r.min.x + r.width() * t, r.min.y + r.height() * t);
            painter.line_segment([pos2(x, r.min.y), pos2(x, r.max.y)], st);
            painter.line_segment([pos2(r.min.x, y), pos2(r.max.x, y)], st);
        }
    }
    if golden {
        let st = Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 204, 0, 160));
        let phi = 0.618_034;
        for t in [1.0 - phi, phi] {
            let (x, y) = (r.min.x + r.width() * t, r.min.y + r.height() * t);
            painter.line_segment([pos2(x, r.min.y), pos2(x, r.max.y)], st);
            painter.line_segment([pos2(r.min.x, y), pos2(r.max.x, y)], st);
        }
    }
}

/// A guide line on the crop view for levelling the horizon: its centre as a
/// fraction of the uncropped preview, and its angle on screen (radians).
#[derive(Clone, Copy, PartialEq, Debug)]
struct Horizon {
    c: [f32; 2],
    angle: f32,
}

impl Horizon {
    /// Centre and the two end handles on screen.
    fn points(&self, img: Rect) -> (Pos2, Pos2, Pos2) {
        let c = img.lerp_inside(vec2(self.c[0], self.c[1]));
        let d = vec2(self.angle.cos(), self.angle.sin()) * (img.width().min(img.height()) * 0.42).max(60.0);
        (c, c - d, c + d)
    }
    /// 0 centre, 1 / 2 ends.
    fn hit(&self, img: Rect, p: Pos2) -> Option<u8> {
        let (c, a, b) = self.points(img);
        [(0u8, c), (1, a), (2, b)].into_iter().map(|(id, q)| (id, q.distance(p))).filter(|h| h.1 < 14.0).min_by(|x, y| x.1.total_cmp(&y.1)).map(|h| h.0)
    }
}

/// Keep a line angle within (-90°, 90°]: a line has no direction.
fn line_angle(a: f32) -> f32 {
    use std::f32::consts::{FRAC_PI_2, PI};
    let a = a.rem_euclid(PI);
    if a > FRAC_PI_2 { a - PI } else { a }
}

/// Which part of the crop rectangle is being dragged.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Grip {
    Move,
    Edge(i8, i8),
}

struct View {
    zoom: f32,
    pan: Vec2,
    dragging: bool,
}

pub struct App {
    doc: Option<Doc>,
    loading: Option<String>,
    params: Params,
    committed: Params,
    undo: Vec<Params>,
    redo: Vec<Params>,
    tab: usize,

    tex: Option<egui::TextureHandle>,
    orig_tex: Option<egui::TextureHandle>,
    hist: Histogram,
    generation: u64,
    shown_gen: u64,
    /// What the last preview job rendered: params, overlay, draft, detail edge (0 none), frame (0 none).
    last_sent: Option<(Params, Option<(usize, u32)>, bool, u32, Frame)>,
    /// Long edge the current zoom needs to look sharp, in source pixels.
    detail_need: f32,
    /// The sharper source for zooming in, and the edge being built.
    detail_src: Option<(PathBuf, u32, Arc<Img>)>,
    detail_req: Option<u32>,
    /// Zoom level and when it last changed, so the sharper source waits for the zoom to settle.
    detail_zoom: (f32, Instant),
    render_ms: f32,
    /// Duration of the last full-size render; slow ones get drafts while dragging.
    full_ms: f32,
    /// Preview pixels per texture pixel (2 while a draft is shown).
    tex_scale: f32,
    sent_at: Option<Instant>,
    tex_frame: Frame,
    overlay_tex: Option<egui::TextureHandle>,
    last_image: Option<Arc<egui::ColorImage>>,
    last_img_rect: Rect,
    mask_sel: Option<usize>,
    /// "Apply To" in the Adjust, Effects and Glitch tabs.
    target: Target,
    /// Sliders whose change is hidden from the preview (see [`Hider`]).
    hidden: HashSet<String>,
    /// The search in Settings, and whether its field should take the keyboard.
    search: String,
    search_focus: bool,
    mask_drag: Option<MaskDrag>,
    show_overlay: bool,
    /// Keep the red overlay up while a mask is being shaped; it goes away
    /// once its adjustments are touched.
    overlay_hold: bool,
    brush_size: f32,
    brush_feather: f32,
    brush_flow: f32,
    brush_erase: bool,
    picking_hue: bool,
    /// Object selections: clicks place − (remove) points instead of + points.
    seed_remove: bool,
    guide_thirds: bool,
    guide_golden: bool,
    prefs: io::Prefs,
    settings_open: bool,
    /// The open project file, and the edit as it was last saved.
    project: Option<PathBuf>,
    saved_params: Option<Params>,
    pending_project: Option<Params>,
    layer_sel: Option<usize>,
    layer_drag: Option<LayerDrag>,
    /// Guides shown while a layer is snapped (screen x / y).
    snap_lines: (Option<f32>, Option<f32>),
    /// Guides along the edges the magnet pulled a layer onto.
    magnet_lines: Vec<[Pos2; 2]>,
    /// Layer being dragged in the list, for reordering.
    list_drag: Option<usize>,
    /// Inline rename in the mask / layer list: target, text, focus on next frame.
    renaming: Option<(Rename, String, bool)>,
    /// Recently opened photos and projects, newest first.
    recent: Vec<PathBuf>,
    layers_loading: usize,
    crop_drag: Option<(Grip, [f32; 4], Pos2)>,
    horizon: Option<Horizon>,
    horizon_drag: Option<(u8, Horizon, Pos2)>,
    /// Clone tool: where to copy from (normalised frame point), and the
    /// source-minus-brush offset, fixed by the first stroke after choosing it.
    clone_source: Option<[f32; 2]>,
    clone_offset: Option<[f32; 2]>,
    clone_painting: bool,
    /// The stroke being painted, drawn straight onto the canvas so the brush
    /// keeps up; it stays up until the render with the stroke arrives.
    clone_live: Option<CloneLive>,
    /// The next click on the photo chooses the source.
    clone_pick_source: bool,
    clone_size: f32,
    clone_feather: f32,
    clone_opacity: f32,
    /// Animation playback, and when the frame on screen went up.
    playing: bool,
    frame_shown_at: Instant,
    /// The preview / original texture shows the picture's real pixels.
    tex_true_px: bool,
    orig_true_px: bool,
    update: Upd,
    /// The update banner was put away for this session.
    update_hidden: bool,
    /// A seed copied from one effect, to paste into another.
    seed_clip: Option<u32>,
    /// What dragging on a layer's handles does: 0 move / scale / turn,
    /// 1 perspective corners, 2 mesh points.
    warp_mode: u8,
    /// A perspective corner or mesh point being dragged: handle, layer at the start.
    warp_drag: Option<(usize, Layer)>,
    /// Put the cursor in the text box (a text layer was double-clicked).
    focus_text: bool,
    /// Fonts for the picker, found once when first needed.
    fonts: Option<Vec<crate::text::FontChoice>>,
    font_filter: String,
    logo: Option<egui::TextureHandle>,

    builtin: Vec<(String, Params)>,
    user_presets: Vec<(String, Params)>,
    /// installed plugins, and the Settings field for a GitHub link
    plugins: Vec<crate::plugins::Installed>,
    plugin_link: String,
    plugin_busy: bool,
    plugin_status: Option<String>,
    thumbs: Vec<egui::TextureHandle>,
    thumbs_ver: u64,
    new_preset: String,

    view: View,

    export: ExportSettings,
    export_open: bool,
    exporting: bool,
    dialog_open: bool,
    toast: Option<(String, Option<PathBuf>, Instant)>,
    /// The Photos browser is showing instead of the editor.
    photos: bool,
    browse: Browser,

    jobs: Sender<Job>,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, initial: Option<PathBuf>) -> Self {
        k::setup_fonts(&cc.egui_ctx);
        let plugins = crate::plugins::list();
        let from_plugins = crate::plugins::activate(&plugins);
        k::setup_style(&cc.egui_ctx);
        let (jobs, jobs_rx) = channel();
        let (tx, rx) = channel();
        spawn_worker(cc.egui_ctx.clone(), jobs_rx, tx.clone());
        let queue: SharedQueue = Arc::default();
        spawn_browse_loaders(cc.egui_ctx.clone(), queue.clone(), tx.clone());
        let saved = io::load_saved();
        let mut app = Self {
            doc: None,
            loading: None,
            params: Params::default(),
            committed: Params::default(),
            undo: Vec::new(),
            redo: Vec::new(),
            tab: 1,
            tex: None,
            orig_tex: None,
            hist: Histogram::default(),
            generation: 0,
            shown_gen: 0,
            last_sent: None,
            render_ms: 0.0,
            full_ms: 0.0,
            detail_need: 0.0,
            detail_src: None,
            detail_req: None,
            detail_zoom: (1.0, Instant::now()),
            tex_scale: 1.0,
            sent_at: None,
            tex_frame: Frame::Output,
            overlay_tex: None,
            last_image: None,
            last_img_rect: Rect::NOTHING,
            mask_sel: None,
            target: Target::Photo,
            hidden: HashSet::new(),
            search: String::new(),
            search_focus: false,
            mask_drag: None,
            show_overlay: false,
            overlay_hold: false,
            brush_size: 0.45,
            brush_feather: 0.6,
            brush_flow: 1.0,
            brush_erase: false,
            picking_hue: false,
            seed_remove: false,
            guide_thirds: saved.guide_thirds,
            guide_golden: saved.guide_golden,
            prefs: saved.prefs.clone(),
            settings_open: false,
            project: None,
            saved_params: None,
            pending_project: None,
            layer_sel: None,
            layer_drag: None,
            snap_lines: (None, None),
            magnet_lines: Vec::new(),
            list_drag: None,
            renaming: None,
            recent: saved.recent.clone(),
            layers_loading: 0,
            crop_drag: None,
            horizon: None,
            horizon_drag: None,
            clone_source: None,
            clone_offset: None,
            clone_painting: false,
            clone_live: None,
            clone_pick_source: false,
            clone_size: 0.35,
            clone_feather: 0.5,
            clone_opacity: 1.0,
            playing: false,
            frame_shown_at: Instant::now(),
            tex_true_px: false,
            orig_true_px: false,
            update: Upd::Idle,
            update_hidden: false,
            seed_clip: None,
            warp_mode: 0,
            warp_drag: None,
            focus_text: false,
            fonts: None,
            font_filter: String::new(),
            logo: None,
            builtin: pipeline::builtin_presets().into_iter().chain(from_plugins.looks).collect(),
            user_presets: saved.presets,
            plugins,
            plugin_link: String::new(),
            plugin_busy: false,
            plugin_status: (!from_plugins.errors.is_empty()).then(|| from_plugins.errors.join("\n")),
            thumbs: Vec::new(),
            thumbs_ver: 0,
            new_preset: String::new(),
            view: View { zoom: 1.0, pan: Vec2::ZERO, dragging: false },
            export: saved.export,
            export_open: false,
            exporting: false,
            dialog_open: false,
            toast: None,
            photos: false,
            browse: Browser {
                dir: saved.photos_dir.clone(),
                files: Vec::new(),
                cur: None,
                show: 0,
                thumbs: HashMap::new(),
                views: HashMap::new(),
                full: HashMap::new(),
                hists: HashMap::new(),
                sizes: HashMap::new(),
                failed: HashSet::new(),
                edited: HashSet::new(),
                queue,
                want_key: None,
                strip_x: 0.0,
                reveal: true,
                zoom: 1.0,
                pan: Vec2::ZERO,
                zoom_of: None,
                want_full: false,
                show_hist: true,
            },
            jobs,
            tx,
            rx,
        };
        app.apply_prefs();
        if app.prefs.check_updates && crate::update::package_manager().is_none() && !cfg!(test) {
            app.check_updates(&cc.egui_ctx, false);
        }
        if let Some(p) = initial {
            if io::is_look_file(&p) {
                app.import_look_files(&[p]);
            } else {
                app.open_path(p, &cc.egui_ctx);
            }
        }
        app
    }

    fn persist(&self) {
        io::store_saved(&io::Saved {
            presets: self.user_presets.clone(),
            export: self.export.clone(),
            guide_thirds: self.guide_thirds,
            guide_golden: self.guide_golden,
            prefs: self.prefs.clone(),
            recent: self.recent.clone(),
            photos_dir: self.browse.dir.clone(),
        });
    }

    /// Push preferences into the parts of the app that read them globally.
    fn apply_prefs(&self) {}

    // --- plugins -------------------------------------------------------------

    /// Read the installed plugins again and use what the enabled ones offer.
    fn reload_plugins(&mut self, ctx: &egui::Context) {
        self.plugins = crate::plugins::list();
        let loaded = crate::plugins::activate(&self.plugins);
        self.builtin = pipeline::builtin_presets().into_iter().chain(loaded.looks).collect();
        self.plugin_status = (!loaded.errors.is_empty()).then(|| loaded.errors.join("\n"));
        k::setup_style(ctx);
        self.request_thumbs();
    }

    fn plugin_action(&mut self, a: PluginAction, ctx: &egui::Context) {
        let done = |r: Result<(), String>, me: &mut Self, ok: String| {
            me.reload_plugins(ctx);
            me.plugin_status = Some(match r {
                Ok(()) => ok,
                Err(e) => format!("That didn't work: {e}"),
            });
        };
        match a {
            PluginAction::Install => {
                let link = self.plugin_link.trim().to_string();
                self.install_plugin_from(link, ctx);
            }
            PluginAction::Update(i) => {
                if let Some(src) = self.plugins.get(i).and_then(|p| p.source.clone()) {
                    self.install_plugin_from(src, ctx);
                }
            }
            PluginAction::Toggle(i, on) => {
                if let Some(p) = self.plugins.get(i).cloned() {
                    let r = crate::plugins::set_enabled(&p, on, &self.plugins);
                    let what = if on { "on" } else { "off" };
                    done(r, self, format!("{} is {what}.", p.manifest.name));
                }
            }
            PluginAction::Remove(i) => {
                if let Some(p) = self.plugins.get(i).cloned() {
                    let r = crate::plugins::remove(&p);
                    done(r, self, format!("Removed {}.", p.manifest.name));
                }
            }
            PluginAction::ImportFolder => {
                if self.dialog_open {
                    return;
                }
                self.dialog_open = true;
                self.plugin_busy = true;
                let (tx, ctx) = (self.tx.clone(), ctx.clone());
                std::thread::spawn(move || {
                    let picked = rfd::FileDialog::new().set_title("Import a Plugin Folder").pick_folder();
                    let r = match picked {
                        Some(dir) => crate::plugins::install_folder(&dir),
                        // cancelled: nothing to say
                        None => Err(String::new()),
                    };
                    let _ = tx.send(Msg::DialogClosed);
                    let _ = tx.send(Msg::PluginInstalled(r));
                    ctx.request_repaint();
                });
            }
            PluginAction::Reveal => {
                let dir = crate::plugins::dir();
                let _ = std::fs::create_dir_all(&dir);
                io::reveal(&dir);
            }
        }
    }

    fn install_plugin_from(&mut self, link: String, ctx: &egui::Context) {
        if self.plugin_busy {
            return;
        }
        self.plugin_busy = true;
        self.plugin_status = Some("Installing…".into());
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let r = crate::plugins::install_github(&link);
            let _ = tx.send(Msg::PluginInstalled(r));
            ctx.request_repaint();
        });
    }

    // --- updates -------------------------------------------------------------

    fn check_updates(&mut self, ctx: &egui::Context, manual: bool) {
        if matches!(self.update, Upd::Checking | Upd::Downloading(..)) {
            return;
        }
        self.update = Upd::Checking;
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let r = crate::update::check();
            let _ = tx.send(Msg::UpdateChecked(r, manual));
            ctx.request_repaint();
        });
    }

    fn install_update(&mut self, rel: crate::update::Release, ctx: &egui::Context) {
        if !crate::update::can_self_update() || rel.asset.is_none() {
            // builds from source, or no file for this system: the release page
            io::open_url(&rel.page);
            return;
        }
        self.update = Upd::Downloading(rel.clone(), 0.0);
        self.update_hidden = false;
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let (ptx, pctx) = (tx.clone(), ctx.clone());
            let r = crate::update::install(&rel, &move |f| {
                let _ = ptx.send(Msg::UpdateProgress(f));
                pctx.request_repaint();
            });
            let _ = tx.send(Msg::UpdateInstalled(r));
            ctx.request_repaint();
        });
    }

    // --- animations ------------------------------------------------------------

    /// Show frame `i` of an animated picture.
    fn goto_frame(&mut self, i: usize, ctx: &egui::Context) {
        let edge = self.prefs.preview_edge();
        let pixel_view = self.prefs.pixel_view;
        let Some(doc) = &mut self.doc else { return };
        let Some(n) = doc.anim.as_ref().map(|a| a.len()) else { return };
        let i = i % n.max(1);
        if i == doc.frame {
            return;
        }
        doc.show_frame(i, edge);
        self.orig_true_px = doc.preview.w as u32 == doc.full.width();
        self.orig_tex = Some(ctx.load_texture("original", to_color_image(&doc.preview), tex_options(self.orig_true_px, pixel_view)));
        self.detail_src = None;
        self.detail_req = None;
        // the edit is the same but the picture isn't: render again
        self.last_sent = None;
        self.frame_shown_at = Instant::now();
    }

    /// Advance a playing animation when its frame has been up long enough.
    fn tick_animation(&mut self, ctx: &egui::Context) {
        let Some((frame, delay)) = self.doc.as_ref().and_then(|d| d.anim.as_ref().map(|a| (d.frame, a.delay(d.frame)))) else {
            self.playing = false;
            return;
        };
        if !self.playing {
            return;
        }
        let due = std::time::Duration::from_millis(delay as u64);
        let up = self.frame_shown_at.elapsed();
        if up >= due {
            self.goto_frame(frame + 1, ctx);
            ctx.request_repaint_after(due);
        } else {
            ctx.request_repaint_after(due - up);
        }
    }

    /// Rebuild the working preview at the preferred size (Settings → Preview).
    fn rebuild_preview(&self, ctx: &egui::Context) {
        let Some(doc) = &self.doc else { return };
        let (full, path, edge) = (doc.full.clone(), doc.path.clone(), self.prefs.preview_edge());
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let img = Arc::new(io::downsized(&full, edge));
            let _ = tx.send(Msg::Repreviewed(path, img));
            ctx.request_repaint();
        });
    }

    // --- projects ------------------------------------------------------------

    fn unsaved(&self) -> bool {
        self.doc.is_some() && self.saved_params.as_ref() != Some(&self.params) && (self.project.is_some() || self.params != Params { seed: self.params.seed, ..Params::default() })
    }

    fn save_project(&mut self, path: PathBuf) {
        let Some(doc) = &self.doc else { return };
        match io::write_project(&path, &doc.path, &self.params) {
            Ok(()) => {
                let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                self.toast = Some((format!("Saved {name}"), path.parent().map(|d| d.to_path_buf()), Instant::now()));
                self.project = Some(path.clone());
                self.saved_params = Some(self.params.clone());
                self.remember_recent(path);
            }
            Err(e) => self.toast = Some((format!("Couldn't save: {e}"), None, Instant::now())),
        }
    }

    /// Ctrl+S: save in place, or ask where the first time (or always, with `as_new`).
    fn save(&mut self, as_new: bool, ctx: &egui::Context) {
        let Some(doc) = &self.doc else { return };
        if !as_new && let Some(p) = self.project.clone() {
            return self.save_project(p);
        }
        if self.dialog_open {
            return;
        }
        self.dialog_open = true;
        let stem = doc.path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "photo".into());
        let name = format!("{stem}.{}", io::PROJECT_EXT);
        let dir = self.project.as_ref().and_then(|p| p.parent()).or_else(|| doc.path.parent()).map(|p| p.to_path_buf());
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let mut dlg = rfd::FileDialog::new().set_title("Save Project").set_file_name(&name).add_filter("Still Project", &[io::PROJECT_EXT]);
            if let Some(d) = dir {
                dlg = dlg.set_directory(d);
            }
            let _ = tx.send(match dlg.save_file() {
                Some(p) => Msg::SaveProjectTo(p),
                None => Msg::DialogClosed,
            });
            ctx.request_repaint();
        });
    }

    // --- sharing looks -----------------------------------------------------

    fn export_looks(&mut self, looks: Vec<(String, Params)>, ctx: &egui::Context) {
        if self.dialog_open || looks.is_empty() {
            return;
        }
        self.dialog_open = true;
        let name = if looks.len() == 1 { io::look_file_name(&looks[0].0) } else { io::look_file_name("Still Presets") };
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let dlg = rfd::FileDialog::new()
                .set_title(if looks.len() == 1 { "Export Preset" } else { "Export Presets" })
                .set_file_name(&name)
                .add_filter("Still Preset", &[io::LOOK_EXT]);
            let msg = match dlg.save_file() {
                Some(mut p) => {
                    if !io::is_look_file(&p) {
                        p.set_extension(io::LOOK_EXT);
                    }
                    match io::write_looks(&p, &looks) {
                        Ok(()) => {
                            let what = if looks.len() == 1 { format!("“{}”", looks[0].0) } else { format!("{} presets", looks.len()) };
                            Msg::Info(format!("Exported {what}"), p.parent().map(|d| d.to_path_buf()))
                        }
                        Err(e) => Msg::Info(format!("Couldn't export: {e}"), None),
                    }
                }
                None => Msg::DialogClosed,
            };
            let _ = tx.send(msg);
            let _ = tx.send(Msg::DialogClosed);
            ctx.request_repaint();
        });
    }

    fn pick_looks_to_import(&mut self, ctx: &egui::Context) {
        if self.dialog_open {
            return;
        }
        self.dialog_open = true;
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let dlg = rfd::FileDialog::new().set_title("Import Presets").add_filter("Still Preset", &io::dialog_exts(io::LOOK_EXTS));
            match dlg.pick_files() {
                Some(paths) => {
                    let (looks, errs) = read_look_files(&paths);
                    let _ = tx.send(Msg::LooksImported(looks, errs));
                }
                None => {}
            }
            let _ = tx.send(Msg::DialogClosed);
            ctx.request_repaint();
        });
    }

    fn import_look_files(&mut self, paths: &[PathBuf]) {
        let (looks, errs) = read_look_files(paths);
        self.add_imported(looks, errs);
    }

    fn add_imported(&mut self, looks: Vec<(String, Params)>, errs: Vec<String>) {
        let n = looks.len();
        for (name, p) in looks {
            // keep names unique so nothing gets silently shadowed
            let taken = |s: &str, me: &Self| me.builtin.iter().chain(me.user_presets.iter()).any(|(n, _)| n.eq_ignore_ascii_case(s));
            let base = if name.is_empty() { "Imported".to_string() } else { name };
            let mut name = base.clone();
            let mut i = 2;
            while taken(&name, self) {
                name = format!("{base} {i}");
                i += 1;
            }
            self.user_presets.push((name, p));
        }
        if n > 0 {
            self.persist();
            self.request_thumbs();
            self.tab = 0;
        }
        let msg = match (n, errs.first()) {
            (0, Some(e)) => format!("Couldn't import: {e}"),
            (0, None) => return,
            (1, None) => "Imported 1 preset".to_string(),
            (n, None) => format!("Imported {n} presets"),
            (n, Some(_)) => format!("Imported {n} presets, {} file{} skipped", errs.len(), if errs.len() == 1 { "" } else { "s" }),
        };
        self.toast = Some((msg, None, Instant::now()));
    }

    fn open_path(&mut self, path: PathBuf, ctx: &egui::Context) {
        if io::is_project_file(&path) {
            match io::read_project(&path) {
                Ok((photo, params)) => {
                    self.pending_project = Some(params);
                    self.project = Some(path);
                    return self.open_path(photo, ctx);
                }
                Err(e) => {
                    self.toast = Some((format!("Couldn't open project: {e}"), None, Instant::now()));
                    return;
                }
            }
        }
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        self.loading = Some(path.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default());
        let edge = self.prefs.preview_edge();
        std::thread::spawn(move || {
            let r = io::load(&path, edge);
            let _ = tx.send(Msg::Loaded(r));
            ctx.request_repaint();
        });
    }

    /// Put a photo or project at the top of the Recent list on the start screen.
    fn remember_recent(&mut self, p: PathBuf) {
        let p = std::fs::canonicalize(&p).unwrap_or(p);
        self.recent.retain(|r| *r != p);
        self.recent.insert(0, p);
        self.recent.truncate(RECENT_MAX);
        self.persist();
    }

    fn pick_file(&mut self, ctx: &egui::Context) {
        if self.dialog_open {
            return;
        }
        self.dialog_open = true;
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        let dir = self.doc.as_ref().and_then(|d| d.path.parent().map(|p| p.to_path_buf()));
        std::thread::spawn(move || {
            let mut dlg = rfd::FileDialog::new()
                .set_title("Open Photo or Project")
                .add_filter("Photos & Projects", &{
                    let mut v = vec![io::PROJECT_EXT];
                    v.extend_from_slice(io::IMAGE_EXTS);
                    v.extend_from_slice(io::RAW_EXTS);
                    io::dialog_exts(&v)
                })
                .add_filter("Still Project", &io::dialog_exts(&[io::PROJECT_EXT]));
            if let Some(d) = dir {
                dlg = dlg.set_directory(d);
            }
            let _ = tx.send(match dlg.pick_file() {
                Some(p) => Msg::Picked(p),
                None => Msg::DialogClosed,
            });
            ctx.request_repaint();
        });
    }

    fn pick_export_path(&mut self, ctx: &egui::Context) {
        let Some(doc) = &self.doc else { return };
        if self.dialog_open {
            return;
        }
        self.dialog_open = true;
        let stem = doc.path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "photo".into());
        let name = format!("{stem}{}.{}", self.export.suffix, self.export.format.ext());
        let dir = doc.path.parent().map(|p| p.to_path_buf());
        let fmt = self.export.format;
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let mut dlg = rfd::FileDialog::new()
                .set_title("Export Photo")
                .set_file_name(&name)
                .add_filter(fmt.label(), &[fmt.ext()]);
            if let Some(d) = dir {
                dlg = dlg.set_directory(d);
            }
            let _ = tx.send(match dlg.save_file() {
                Some(p) => Msg::ExportTo(p),
                None => Msg::DialogClosed,
            });
            ctx.request_repaint();
        });
    }

    fn start_export(&mut self, mut path: PathBuf, ctx: &egui::Context) {
        let Some(doc) = &self.doc else { return };
        if path.extension().is_none() {
            path.set_extension(self.export.format.ext());
        }
        self.exporting = true;
        // Doc isn't Clone (it owns big buffers), so share what the exporter needs.
        let job_doc = doc.share();
        let params = self.params.clone();
        let settings = self.export.clone();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let r = io::export(&job_doc, &params, &settings, &path);
            let _ = tx.send(Msg::Exported(r));
            ctx.request_repaint();
        });
        self.persist();
    }

    fn all_looks(&self) -> Vec<(String, Params, bool)> {
        self.builtin
            .iter()
            .map(|(n, p)| (n.clone(), p.clone(), false))
            .chain(self.user_presets.iter().map(|(n, p)| (n.clone(), p.clone(), true)))
            .collect()
    }

    fn request_thumbs(&mut self) {
        if let Some(doc) = &self.doc {
            self.thumbs_ver += 1;
            let looks = self.all_looks().into_iter().map(|(_, p, _)| p).collect();
            let _ = self.jobs.send(Job::Thumbs { src: doc.thumb_src.clone(), looks, ver: self.thumbs_ver });
        }
    }

    // -----------------------------------------------------------------------

    fn poll(&mut self, ctx: &egui::Context) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Preview { generation, image, hist, ms, frame, overlay, scale, draft, true_px } => {
                    if generation >= self.shown_gen {
                        self.shown_gen = generation;
                        self.tex_frame = frame;
                        self.tex_scale = scale;
                        self.tex_true_px = true_px;
                        let opts = tex_options(true_px, self.prefs.pixel_view);
                        if !draft {
                            self.full_ms = ms;
                        }
                        self.overlay_tex = overlay.map(|o| match self.overlay_tex.take() {
                            Some(mut t) => {
                                t.set(o, egui::TextureOptions::LINEAR);
                                t
                            }
                            None => ctx.load_texture("mask_overlay", o, egui::TextureOptions::LINEAR),
                        });
                        self.last_image = Some(image.clone());
                        self.hist = hist;
                        self.render_ms = ms;
                        match &mut self.tex {
                            Some(t) => t.set(image, opts),
                            None => self.tex = Some(ctx.load_texture("preview", image, opts)),
                        }
                    }
                }
                Msg::Thumbs { ver, images } => {
                    if ver == self.thumbs_ver {
                        self.thumbs = images
                            .into_iter()
                            .enumerate()
                            .map(|(i, im)| ctx.load_texture(format!("thumb{i}"), im, egui::TextureOptions::LINEAR))
                            .collect();
                    }
                }
                Msg::Loaded(Ok(doc)) => {
                    self.loading = None;
                    self.photos = false;
                    self.hidden.clear();
                    self.target = Target::Photo;
                    self.orig_true_px = doc.preview.w as u32 == doc.full.width();
                    self.orig_tex = Some(ctx.load_texture("original", to_color_image(&doc.preview), tex_options(self.orig_true_px, self.prefs.pixel_view)));
                    // an animation starts playing
                    self.playing = doc.anim.is_some();
                    self.frame_shown_at = Instant::now();
                    let portrait = doc.preview.h > doc.preview.w;
                    self.doc = Some(doc);
                    self.tex = None;
                    self.last_sent = None;
                    self.detail_src = None;
                    self.detail_req = None;
                    // keep the current look (handy for batches) unless asked not to; reset geometry
                    if !self.prefs.keep_look {
                        self.params = Params { seed: self.params.seed, ..Params::default() };
                    }
                    let d = Params::default();
                    self.params.rotate = d.rotate;
                    self.params.flip_h = d.flip_h;
                    self.params.straighten = d.straighten;
                    self.params.aspect = d.aspect;
                    self.params.aspect_portrait = portrait;
                    self.params.crop = d.crop;
                    // masks belong to a particular photo
                    self.params.masks.clear();
                    self.params.layers.clear();
                    self.params.layer_groups.clear();
                    self.params.retouch.clear();
                    self.layer_sel = None;
                    self.mask_sel = None;
                    match self.pending_project.take() {
                        Some(p) => {
                            self.params = p;
                            self.saved_params = Some(self.params.clone());
                        }
                        None => {
                            self.project = None;
                            self.saved_params = None;
                        }
                    }
                    self.committed = self.params.clone();
                    self.undo.clear();
                    self.redo.clear();
                    if let Some(p) = self.project.clone().or_else(|| self.doc.as_ref().map(|d| d.path.clone())) {
                        self.remember_recent(p);
                    }
                    self.view = View { zoom: 1.0, pan: Vec2::ZERO, dragging: false };
                    self.request_thumbs();
                }
                Msg::Loaded(Err(e)) => {
                    self.loading = None;
                    self.pending_project = None;
                    self.toast = Some((format!("Couldn't open photo: {e}"), None, Instant::now()));
                }
                Msg::Picked(p) => {
                    self.dialog_open = false;
                    self.open_path(p, ctx);
                }
                Msg::ExportTo(p) => {
                    self.dialog_open = false;
                    self.start_export(p, ctx);
                }
                Msg::DialogClosed => self.dialog_open = false,
                Msg::LooksImported(looks, errs) => self.add_imported(looks, errs),
                Msg::LayerFiles(paths) => self.load_layers(paths, ctx),
                Msg::SaveProjectTo(mut p) => {
                    self.dialog_open = false;
                    if !io::is_project_file(&p) {
                        p.set_extension(io::PROJECT_EXT);
                    }
                    self.save_project(p);
                }
                Msg::LayerReady(r) => {
                    self.layers_loading = self.layers_loading.saturating_sub(1);
                    match r {
                        Ok((path, aspect)) => self.push_layer(path, aspect),
                        Err(e) => self.toast = Some((format!("Couldn't add photo: {e}"), None, Instant::now())),
                    }
                }
                Msg::Info(text, dir) => self.toast = Some((text, dir, Instant::now())),
                Msg::BrowseDir(d) => {
                    self.dialog_open = false;
                    self.browse_open(d, None);
                }
                Msg::BrowseLoaded { path, kind, view, thumb, hist, size } => {
                    let opts = egui::TextureOptions::LINEAR;
                    match thumb {
                        Some(t) => {
                            if !self.browse.thumbs.contains_key(&path) {
                                self.browse.thumbs.insert(path.clone(), ctx.load_texture("browse_thumb", t, opts));
                            }
                            self.browse.sizes.insert(path.clone(), size);
                        }
                        None => {
                            self.browse.failed.insert(path.clone());
                        }
                    }
                    if let Some(h) = hist {
                        self.browse.hists.insert(path.clone(), h);
                    }
                    if let Some(v) = view {
                        if kind == 2 {
                            // every pixel: only for the photo being looked at
                            if self.browse.cur.as_ref() == Some(&path) {
                                self.browse.full.clear();
                                self.browse.full.insert(path, ctx.load_texture("browse_full", v, egui::TextureOptions { mipmap_mode: Some(egui::TextureFilter::Linear), ..opts }));
                            }
                        } else if self.browse_nearby().contains(&path) {
                            // a big picture only matters while the photo is still near the current one
                            self.browse.views.insert(path, ctx.load_texture("browse_view", v, opts));
                        }
                    }
                }
                Msg::DetailReady(path, edge, img) => {
                    if self.doc.as_ref().map(|d| d.path == path).unwrap_or(false) && self.detail_req == Some(edge) {
                        self.detail_src = Some((path, edge, img));
                    }
                }
                Msg::Repreviewed(path, img) => {
                    if let Some(doc) = &mut self.doc
                        && doc.path == path
                    {
                        self.orig_true_px = img.w as u32 == doc.full.width();
                        self.orig_tex = Some(ctx.load_texture("original", to_color_image(&img), tex_options(self.orig_true_px, self.prefs.pixel_view)));
                        doc.preview = img;
                        self.last_sent = None;
                    }
                }
                Msg::UpdateChecked(r, manual) => match r {
                    Ok(Some(rel)) => {
                        let skipped = !manual && rel.version == self.prefs.skip_version;
                        if skipped {
                            self.update = Upd::Idle;
                        } else if self.prefs.auto_update && !manual && crate::update::can_self_update() && rel.asset.is_some() {
                            self.install_update(rel, ctx);
                        } else {
                            self.update = Upd::Available(rel);
                            self.update_hidden = false;
                        }
                    }
                    Ok(None) => self.update = if manual { Upd::UpToDate } else { Upd::Idle },
                    Err(e) => self.update = if manual { Upd::Failed(format!("Couldn't check for updates: {e}")) } else { Upd::Idle },
                },
                Msg::UpdateProgress(f) => {
                    if let Upd::Downloading(_, p) = &mut self.update {
                        *p = f;
                    }
                }
                Msg::UpdateInstalled(r) => {
                    let rel = match &self.update {
                        Upd::Downloading(rel, _) => Some(rel.clone()),
                        _ => None,
                    };
                    self.update = match (r, rel) {
                        (Ok(path), Some(rel)) => Upd::Ready(rel, path),
                        (Err(e), _) => Upd::Failed(format!("Couldn't install the update: {e}")),
                        (Ok(_), None) => Upd::Idle,
                    };
                    self.update_hidden = false;
                }
                Msg::PluginInstalled(r) => {
                    self.plugin_busy = false;
                    match r {
                        Ok(name) => {
                            self.plugin_link.clear();
                            self.reload_plugins(ctx);
                            if self.plugin_status.is_none() {
                                self.plugin_status = Some(format!("Installed {name}."));
                            }
                        }
                        Err(e) if e.is_empty() => self.plugin_status = None,
                        Err(e) => self.plugin_status = Some(format!("Couldn't install the plugin: {e}")),
                    }
                }
                Msg::FontImported(r) => {
                    self.dialog_open = false;
                    match r {
                        Ok(path) => {
                            self.fonts = None;
                            if let Some(i) = self.selected_layer()
                                && let Some(t) = self.params.layers[i].text.clone()
                            {
                                let new = crate::text::TextSpec { font: path.clone(), ..t };
                                self.set_text(i, new);
                            }
                            self.toast = Some((format!("Added font {}", crate::text::font_name(&path)), None, Instant::now()));
                        }
                        Err(e) => self.toast = Some((format!("Couldn't add the font: {e}"), None, Instant::now())),
                    }
                }
                Msg::Exported(r) => {
                    self.exporting = false;
                    match r {
                        Ok(p) => {
                            self.export_open = false;
                            let name = p.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
                            self.toast = Some((format!("Exported {name}"), p.parent().map(|d| d.to_path_buf()), Instant::now()));
                        }
                        Err(e) => self.toast = Some((format!("Export failed: {e}"), None, Instant::now())),
                    }
                }
            }
        }
    }

    /// While the Crop tab is open the canvas shows the whole frame with the crop as an overlay.
    fn crop_mode(&self) -> bool {
        self.doc.is_some() && TABS[self.tab].0 == Tab::Crop
    }

    /// Size of the rotated frame the crop rect is expressed in (preview pixels).
    fn frame_dims(&self) -> (f32, f32) {
        let Some(d) = &self.doc else { return (1.0, 1.0) };
        let (w, h) = (d.preview.w as f32, d.preview.h as f32);
        if self.params.rotate % 2 == 1 { (h, w) } else { (w, h) }
    }

    fn render_frame(&self) -> Frame {
        match TABS[self.tab].0 {
            Tab::Crop => Frame::Uncropped,
            Tab::Masks | Tab::Retouch | Tab::Layers => Frame::Unbordered,
            _ => Frame::Output,
        }
    }

    fn selected_mask(&self) -> Option<usize> {
        self.mask_sel.filter(|i| *i < self.params.masks.len())
    }

    /// The red mask overlay shows while shaping a mask (from adding or
    /// selecting it until its adjustments are touched), while O is held, or
    /// always when switched on.
    fn overlay_wanted(&self, ctx: &egui::Context) -> Option<(usize, u32)> {
        let i = self.selected_mask()?;
        if TABS[self.tab].0 != Tab::Masks {
            return None;
        }
        let text_focus = ctx.memory(|m| m.focused().is_some());
        let key = !text_focus && ctx.input(|inp| inp.key_down(egui::Key::O));
        // a mask with its own label colour shows its wash in that colour
        let rgb = label_rgb(self.params.masks[i].color).unwrap_or(OVERLAY_COLORS[self.prefs.overlay_color.min(2)]);
        (self.show_overlay || self.mask_drag.is_some() || self.overlay_hold || key).then_some((i, rgb))
    }

    fn send_preview(&mut self, ctx: &egui::Context) {
        // a clone stroke shows on the canvas as it's painted (`CloneLive`);
        // the picture renders once, when it's done
        if self.clone_painting {
            return;
        }
        let overlay = self.overlay_wanted(ctx);
        let Some(doc) = &self.doc else { return };
        let frame = self.render_frame();
        let mut params = self.params.clone();
        if frame == Frame::Uncropped {
            params.crop = pipeline::FULL_CROP;
        }
        if frame != Frame::Output {
            params.border = 0.0;
        }
        // sliders whose eye is off are left out of the preview; forget any that are back at default
        if !self.hidden.is_empty() {
            let stale: Vec<String> = self.hidden.iter().filter(|key| !hide_in(&mut params, key)).cloned().collect();
            for key in stale {
                self.hidden.remove(&key);
            }
        }
        // names and label colours don't change the picture
        for m in &mut params.masks {
            m.name.clear();
            m.color = 0;
        }
        params.layers = params.shown_layers().into_owned();
        params.layer_groups.clear();
        for l in &mut params.layers {
            l.name.clear();
            l.color = 0;
            l.locked = false;
            l.group = 0;
        }
        // While a slider or brush is held, slow renders are drafted at half size so
        // the preview keeps up; the full-size render follows on release. Not
        // while retouching: a clone stroke has to be judged on the sharp
        // picture, zoomed in, or there's nothing to see.
        let retouching = TABS[self.tab].0 == Tab::Retouch;
        let interacting = ctx.input(|i| i.pointer.any_down()) && self.full_ms > 45.0 && !retouching;

        // Zoomed in past the preview's resolution: render from a sharper source
        // once it's ready (built in the background, then reused while zoomed).
        let src_long = doc.preview.w.max(doc.preview.h) as f32;
        let full_long = doc.full.width().max(doc.full.height()) as f32;
        let want = (self.detail_need > src_long * 1.25 && full_long > src_long * 1.1).then(|| {
            let e = ((self.detail_need / 800.0).ceil() * 800.0).min(full_long).min(DETAIL_MAX as f32);
            e as u32
        });
        if (self.view.zoom - self.detail_zoom.0).abs() > 1e-4 {
            self.detail_zoom = (self.view.zoom, Instant::now());
        }
        let settle = std::time::Duration::from_millis(250);
        let zoom_settled = self.detail_zoom.1.elapsed() > settle;
        if want.is_some() && !zoom_settled {
            ctx.request_repaint_after(settle);
        }
        let mut detail = None;
        match want {
            Some(e) => match &self.detail_src {
                Some((path, edge, img)) if *path == doc.path && *edge == e => detail = Some(img.clone()),
                _ if self.detail_req != Some(e) && zoom_settled => {
                    self.detail_req = Some(e);
                    let (full, path, tx, ctx) = (doc.full.clone(), doc.path.clone(), self.tx.clone(), ctx.clone());
                    std::thread::spawn(move || {
                        let img = Arc::new(io::downsized(&full, e));
                        let _ = tx.send(Msg::DetailReady(path, e, img));
                        ctx.request_repaint();
                    });
                }
                _ => {}
            },
            None => {
                // zoomed back out: let the big source go
                self.detail_src = None;
                self.detail_req = None;
            }
        }
        let detail = detail.filter(|_| !interacting);
        let detail_edge = if detail.is_some() { want.unwrap_or(0) } else { 0 };

        if let Some((p, o, was_draft, de, f)) = &self.last_sent
            && *p == params
            && *o == overlay
            && *de == detail_edge
            && *f == frame
            && (!*was_draft || interacting)
        {
            return;
        }
        self.generation += 1;
        self.last_sent = Some((params.clone(), overlay, interacting, detail_edge, frame));
        self.sent_at = Some(Instant::now());
        let src = detail.unwrap_or_else(|| doc.preview.clone());
        let logical_w = doc.preview.w;
        let true_px = src.w as u32 == doc.full.width() && src.h as u32 == doc.full.height();
        let _ = self.jobs.send(Job::Preview { src, logical_w, params, generation: self.generation, frame, overlay, draft: interacting, true_px });
    }

    /// Snapshot the parameters into the undo stack once an interaction ends.
    fn commit_history(&mut self, ctx: &egui::Context) {
        let pointer_down = ctx.input(|i| i.pointer.any_down());
        if !pointer_down && self.params != self.committed {
            self.undo.push(std::mem::replace(&mut self.committed, self.params.clone()));
            if self.undo.len() > 200 {
                self.undo.remove(0);
            }
            self.redo.clear();
        }
    }

    fn do_undo(&mut self) {
        if let Some(p) = self.undo.pop() {
            self.redo.push(std::mem::replace(&mut self.params, p));
            self.committed = self.params.clone();
        }
    }

    fn do_redo(&mut self) {
        if let Some(p) = self.redo.pop() {
            self.undo.push(std::mem::replace(&mut self.params, p));
            self.committed = self.params.clone();
        }
    }

    fn shortcuts(&mut self, ctx: &egui::Context) {
        use egui::{Key, KeyboardShortcut, Modifiers};
        let text_focus = ctx.memory(|m| m.focused().is_some());
        let sc = |m: Modifiers, k: Key| ctx.input_mut(|i| i.consume_shortcut(&KeyboardShortcut::new(m, k)));
        if sc(Modifiers::COMMAND, Key::O) {
            self.pick_file(ctx);
        }
        if sc(Modifiers::COMMAND, Key::F) {
            self.settings_open = true;
            self.search_focus = true;
        }
        if self.photos {
            if sc(Modifiers::COMMAND, Key::Comma) {
                self.settings_open = !self.settings_open;
            }
            if self.settings_open && ctx.input(|i| i.key_pressed(Key::Escape)) {
                self.settings_open = false;
                self.persist();
            }
            if !text_focus && !self.settings_open {
                self.browse_keys(ctx);
            }
            return;
        }
        if self.doc.is_some() && sc(Modifiers::COMMAND | Modifiers::SHIFT, Key::S) {
            self.save(true, ctx);
        }
        if self.doc.is_some() && sc(Modifiers::COMMAND, Key::S) {
            self.save(false, ctx);
        }
        if self.doc.is_some() && sc(Modifiers::COMMAND, Key::E) {
            self.export_open = true;
        }
        // while typing (e.g. renaming a mask) undo belongs to the text field
        if !text_focus && (sc(Modifiers::COMMAND | Modifiers::SHIFT, Key::Z) || sc(Modifiers::COMMAND, Key::Y)) {
            self.do_redo();
        }
        if !text_focus && sc(Modifiers::COMMAND, Key::Z) {
            self.do_undo();
        }
        if sc(Modifiers::COMMAND, Key::Num0) {
            self.view.zoom = 1.0;
            self.view.pan = Vec2::ZERO;
        }
        if sc(Modifiers::COMMAND, Key::Comma) {
            self.settings_open = !self.settings_open;
        }
        if self.export_open && ctx.input(|i| i.key_pressed(Key::Escape)) {
            self.export_open = false;
        }
        if self.picking_hue && ctx.input(|i| i.key_pressed(Key::Escape)) {
            self.picking_hue = false;
        }
        if self.settings_open && ctx.input(|i| i.key_pressed(Key::Escape)) {
            self.settings_open = false;
            self.persist();
        }
        if !text_focus {
            for (i, key) in [Key::Num1, Key::Num2, Key::Num3, Key::Num4, Key::Num5, Key::Num6, Key::Num7, Key::Num8].into_iter().enumerate() {
                if ctx.input(|inp| inp.key_pressed(key) && inp.modifiers.is_none()) {
                    self.tab = i;
                }
            }
            if TABS[self.tab].0 == Tab::Layers
                && let Some(i) = self.selected_layer()
                && !self.params.layers[i].locked
                && ctx.input(|inp| inp.key_pressed(Key::Delete) || inp.key_pressed(Key::Backspace))
            {
                self.remove_layer(i);
            }
            // arrow keys nudge the selected layer by a screen pixel (Shift: ten)
            if TABS[self.tab].0 == Tab::Layers
                && let Some(i) = self.selected_layer()
                && !self.params.layers[i].locked
            {
                let f = self.mask_map(self.last_img_rect).frame();
                let step = if ctx.input(|inp| inp.modifiers.shift) { 10.0 } else { 1.0 };
                let mut d = Vec2::ZERO;
                for (key, v) in [(Key::ArrowLeft, vec2(-1.0, 0.0)), (Key::ArrowRight, vec2(1.0, 0.0)), (Key::ArrowUp, vec2(0.0, -1.0)), (Key::ArrowDown, vec2(0.0, 1.0))] {
                    if ctx.input(|inp| inp.key_pressed(key)) {
                        d += v * step;
                    }
                }
                if d != Vec2::ZERO && f.x > 0.0 && f.y > 0.0 {
                    let l = &mut self.params.layers[i];
                    l.x += d.x / f.x;
                    l.y += d.y / f.y;
                }
            }
            if TABS[self.tab].0 == Tab::Masks
                && let Some(i) = self.selected_mask()
            {
                if ctx.input(|inp| inp.key_pressed(Key::Delete) || inp.key_pressed(Key::Backspace)) {
                    self.remove_mask(i);
                }
                if ctx.input(|inp| inp.key_pressed(Key::OpenBracket)) {
                    self.brush_size = (self.brush_size - 0.05).max(0.0);
                }
                if ctx.input(|inp| inp.key_pressed(Key::CloseBracket)) {
                    self.brush_size = (self.brush_size + 0.05).min(1.0);
                }
            }
            if TABS[self.tab].0 == Tab::Retouch {
                if ctx.input(|inp| inp.key_pressed(Key::OpenBracket)) {
                    self.clone_size = (self.clone_size - 0.05).max(0.0);
                }
                if ctx.input(|inp| inp.key_pressed(Key::CloseBracket)) {
                    self.clone_size = (self.clone_size + 0.05).min(1.0);
                }
                if self.clone_pick_source && ctx.input(|inp| inp.key_pressed(Key::Escape)) {
                    self.clone_pick_source = false;
                }
            }
        }
    }

    /// Ctrl+V: an image on the clipboard (a screenshot, an image copied in a
    /// browser) or copied image files become layers; with no photo open, the
    /// first pasted file opens.
    fn handle_paste(&mut self, ctx: &egui::Context) {
        if ctx.memory(|m| m.focused().is_some()) {
            return;
        }
        let (images, texts): (Vec<Arc<egui::ColorImage>>, Vec<String>) = ctx.input(|i| {
            let mut im = Vec::new();
            let mut tx = Vec::new();
            for e in &i.events {
                match e {
                    egui::Event::PasteImage(img) => im.push(img.clone()),
                    egui::Event::Paste(t) => tx.push(t.clone()),
                    _ => {}
                }
            }
            (im, tx)
        });
        let files: Vec<PathBuf> = texts.iter().flat_map(|t| pasted_paths(t)).collect();
        if !files.is_empty() {
            if self.doc.is_some() {
                self.load_layers(files, ctx);
            } else if let Some(p) = files.into_iter().next() {
                self.open_path(p, ctx);
            }
            return;
        }
        let Some(img) = images.into_iter().next() else { return };
        // a layer is a file on disk so projects can find it again
        let dir = io::config_dir().join("pasted");
        let (tx, ctx2, has_doc) = (self.tx.clone(), ctx.clone(), self.doc.is_some());
        std::thread::spawn(move || {
            let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
            let path = dir.join(format!("pasted-{stamp}.png"));
            let rgba: Vec<u8> = img.pixels.iter().flat_map(|c| c.to_srgba_unmultiplied()).collect();
            let r = std::fs::create_dir_all(&dir).map_err(|e| e.to_string()).and_then(|_| {
                image::save_buffer(&path, &rgba, img.size[0] as u32, img.size[1] as u32, image::ExtendedColorType::Rgba8).map_err(|e| e.to_string())
            });
            let _ = match r {
                Ok(()) if has_doc => tx.send(Msg::LayerFiles(vec![path])),
                Ok(()) => tx.send(Msg::Picked(path)),
                Err(e) => tx.send(Msg::Info(format!("Couldn't paste the image: {e}"), None)),
            };
            ctx2.request_repaint();
        });
    }

    fn handle_drop(&mut self, ctx: &egui::Context) {
        let dropped: Vec<PathBuf> =
            ctx.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).filter(|p| !p.as_os_str().is_empty()).collect());
        if self.photos {
            // the browser goes through what was dropped: a folder, or a photo's folder
            if let Some(p) = dropped.into_iter().next() {
                if p.is_dir() {
                    self.browse_open(p, None);
                } else if let Some(d) = p.parent() {
                    self.browse_open(d.to_path_buf(), Some(p.clone()));
                }
            }
            return;
        }
        let (looks, photos): (Vec<PathBuf>, Vec<PathBuf>) = dropped.into_iter().partition(|p| io::is_look_file(p));
        if !looks.is_empty() {
            self.import_look_files(&looks);
        }
        if let Some(proj) = photos.iter().find(|p| io::is_project_file(p)).cloned() {
            self.open_path(proj, ctx);
        } else if self.doc.is_some() && !photos.is_empty() {
            // onto an open photo: place them on top as layers
            self.load_layers(photos, ctx);
        } else if let Some(p) = photos.into_iter().next() {
            self.open_path(p, ctx);
        }
    }
}

impl eframe::App for App {
    fn clear_color(&self, _v: &egui::Visuals) -> [f32; 4] {
        // with a floating sidebar the canvas colour runs under everything
        let c = if crate::glass::on().is_some_and(|t| t.floating_sidebar) { CANVAS_COLORS[self.prefs.canvas.min(2)] } else { k::WINDOW };
        [c.r() as f32 / 255.0, c.g() as f32 / 255.0, c.b() as f32 / 255.0, 1.0]
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll(&ctx);
        self.tick_animation(&ctx);
        self.shortcuts(&ctx);
        self.handle_drop(&ctx);
        self.handle_paste(&ctx);
        // a rename only lives as long as its list is on screen
        let list_shown = match self.renaming {
            Some((Rename::Mask(i), ..)) => TABS[self.tab].0 == Tab::Masks && i < self.params.masks.len(),
            Some((Rename::Layer(i), ..)) => TABS[self.tab].0 == Tab::Layers && i < self.params.layers.len(),
            Some((Rename::Group(id), ..)) => TABS[self.tab].0 == Tab::Layers && self.params.layer_groups.iter().any(|g| g.id == id),
            None => true,
        };
        if !list_shown || self.doc.is_none() {
            self.renaming = None;
        }

        let floating = crate::glass::on().is_some_and(|t| t.floating_sidebar);
        let behind = CANVAS_COLORS[self.prefs.canvas.min(2)];
        egui::Panel::top("toolbar")
            .exact_size(52.0)
            .frame(egui::Frame::NONE.fill(if floating { behind } else { k::WINDOW }).inner_margin(egui::Margin::symmetric(14, 0)))
            .show(ui, |ui| self.toolbar(ui));

        let photos = self.photos;
        egui::Panel::right("sidebar")
            .exact_size(if floating { 334.0 } else { 320.0 })
            .resizable(false)
            .frame(if floating {
                // a sheet of glass inset from the window, drawn by the theme
                egui::Frame::NONE.fill(behind).inner_margin(egui::Margin { left: 21, right: 21, top: 14, bottom: 14 })
            } else {
                egui::Frame::NONE.fill(k::SIDEBAR).inner_margin(egui::Margin { left: 14, right: 14, top: 14, bottom: 0 })
            })
            .show(ui, |ui| {
                crate::glass::sidebar_backdrop(ui);
                if photos { self.photos_sidebar(ui) } else { self.sidebar(ui) }
            });

        let canvas_bg = CANVAS_COLORS[self.prefs.canvas.min(2)];
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(canvas_bg))
            .show(ui, |ui| if photos { self.photos_view(ui) } else { self.canvas(ui) });

        self.export_sheet(&ctx);
        self.settings_sheet(&ctx);

        crate::glass::end_frame(&ctx);
        self.commit_history(&ctx);
        self.send_preview(&ctx);
    }

    fn on_exit(&mut self) {
        self.persist();
    }
}

// ---------------------------------------------------------------------------
// Toolbar
// ---------------------------------------------------------------------------

impl App {
    fn toolbar(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        let rect = ui.max_rect();
        // how far the buttons reach on each side, so the title can stay clear of them
        let (mut left_end, mut right_start) = (rect.left(), rect.right());
        let editing = !self.photos;
        ui.horizontal_centered(|ui| {
            // blue while the browser is showing; click again to go back to editing
            let (kind, tip) = if self.photos {
                (Btn::Primary, "Back to editing")
            } else {
                (Btn::Secondary, "Go through a folder of photos: mark the keepers, bin the rest")
            };
            if k::button(ui, "Photos", kind, true).on_hover_text(tip).clicked() {
                self.toggle_photos();
            }
            if k::button(ui, "Open", Btn::Secondary, true).on_hover_text("Ctrl+O: a photo or a .still project").clicked() {
                self.pick_file(&ctx);
            }
            let has_doc = self.doc.is_some() && editing;
            if k::button(ui, "Save", Btn::Plain, has_doc).on_hover_text("Ctrl+S: save the edit as a .still project (Ctrl+Shift+S: Save As)").clicked() {
                self.save(false, &ctx);
            }
            ui.add_space(4.0);
            if k::button(ui, "Undo", Btn::Plain, editing && !self.undo.is_empty()).on_hover_text("Ctrl+Z").clicked() {
                self.do_undo();
            }
            if k::button(ui, "Redo", Btn::Plain, editing && !self.redo.is_empty()).on_hover_text("Ctrl+Shift+Z").clicked() {
                self.do_redo();
            }
            left_end = ui.min_rect().right();

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if k::button(ui, "Export", Btn::Primary, has_doc).on_hover_text("Ctrl+E").clicked() {
                    self.export_open = true;
                }
                ui.add_space(2.0);
                if k::button(ui, "Settings", Btn::Plain, true).on_hover_text("Ctrl+,").clicked() {
                    self.settings_open = true;
                }
                if !editing {
                    right_start = ui.min_rect().left();
                    return;
                }
                let modified = self.params != Params { seed: self.params.seed, ..Params::default() };
                if k::button(ui, "Revert", Btn::Plain, has_doc && modified).on_hover_text("Reset all edits").clicked() {
                    self.params = Params { seed: self.params.seed, ..Params::default() };
                }
                right_start = ui.min_rect().left();
            });
        });

        // centred title, independent of the button widths
        let painter = ui.painter();
        let (title, sub) = match (&self.doc, &self.loading) {
            _ if self.photos => self.browse_title(),
            (_, Some(name)) => (name.clone(), "Opening…".to_string()),
            (Some(d), None) => {
                let mut sub = d.source_desc.clone();
                if let Some(p) = &self.project {
                    sub = format!("{} · {sub}", p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default());
                }
                if self.unsaved() {
                    sub.push_str(" · Edited");
                }
                (d.name.clone(), sub)
            }
            (None, None) => ("Still".to_string(), String::new()),
        };
        let cy = rect.center().y;
        // centred, and cut short with an ellipsis before it reaches a button
        let cx = rect.center().x;
        let max_w = 2.0 * (cx - left_end).min(right_start - cx) - 32.0;
        if max_w < 24.0 {
            return;
        }
        let full = elided(ui, &title, k::font_semibold(13.0), k::LABEL, max_w);
        let title_g = full.clone();
        let rows: Vec<Arc<egui::Galley>> =
            if sub.is_empty() { vec![title_g] } else { vec![title_g, elided(ui, &sub, k::font(11.0), k::LABEL3, max_w)] };
        let ys: &[f32] = if rows.len() == 1 { &[0.0] } else { &[-7.0, 9.0] };
        for (g, dy) in rows.into_iter().zip(ys) {
            let pos = pos2(cx - g.size().x / 2.0, cy + dy - g.size().y / 2.0);
            painter.galley(pos, g, k::LABEL);
        }
        if full.elided {
            // the whole name on hover
            let r = Rect::from_center_size(pos2(cx, cy - if sub.is_empty() { 0.0 } else { 7.0 }), full.size());
            ui.interact(r, Id::unique("toolbar_title"), Sense::hover()).on_hover_text(title);
        }
    }
}

// ---------------------------------------------------------------------------
// Photos browser
// ---------------------------------------------------------------------------

fn name_of(p: &std::path::Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
}

impl App {
    /// Switch between the browser and the editor. The browser re-reads its
    /// folder each time it opens, so new exports and outside changes show up.
    fn toggle_photos(&mut self) {
        self.photos = !self.photos;
        if !self.photos {
            return;
        }
        let dir = self.browse.dir.clone().or_else(|| self.doc.as_ref().and_then(|d| d.path.parent().map(|p| p.to_path_buf())));
        // start on the photo being edited when it's in this folder
        let select = self.doc.as_ref().map(|d| d.path.clone());
        if let Some(d) = dir {
            self.browse_open(d, select);
        }
    }

    fn pick_browse_dir(&mut self, ctx: &egui::Context) {
        if self.dialog_open {
            return;
        }
        self.dialog_open = true;
        let start = self.browse.dir.clone();
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let mut dlg = rfd::FileDialog::new().set_title("Choose a Folder of Photos");
            if let Some(d) = start {
                dlg = dlg.set_directory(d);
            }
            let _ = tx.send(match dlg.pick_folder() {
                Some(d) => Msg::BrowseDir(d),
                None => Msg::DialogClosed,
            });
            ctx.request_repaint();
        });
    }

    /// Read a folder's photos, keeping what's already loaded for files that
    /// haven't changed. `select` picks the photo to show when it's there.
    fn browse_open(&mut self, dir: PathBuf, select: Option<PathBuf>) {
        let files = match browse::list(&dir) {
            Ok(f) => f,
            Err(e) => {
                self.toast = Some((format!("Couldn't read the folder: {e}"), None, Instant::now()));
                return;
            }
        };
        let b = &mut self.browse;
        if b.dir.as_ref() != Some(&dir) {
            b.thumbs.clear();
            b.views.clear();
            b.full.clear();
            b.hists.clear();
            b.sizes.clear();
            b.failed.clear();
            b.cur = None;
            b.strip_x = 0.0;
        }
        let old: HashMap<PathBuf, Option<std::time::SystemTime>> = b.files.drain(..).collect();
        b.files = files
            .into_iter()
            .map(|p| {
                let t = std::fs::metadata(&p).and_then(|m| m.modified()).ok();
                // a file that changed (an export written again) gets reloaded
                if old.get(&p).is_some_and(|o| *o != t) {
                    b.forget(&p);
                }
                (p, t)
            })
            .collect();
        let have: HashSet<&PathBuf> = b.files.iter().map(|(p, _)| p).collect();
        b.thumbs.retain(|p, _| have.contains(p));
        b.views.retain(|p, _| have.contains(p));
        b.full.retain(|p, _| have.contains(p));
        b.hists.retain(|p, _| have.contains(p));
        b.sizes.retain(|p, _| have.contains(p));
        if let Some(s) = select.filter(|s| have.contains(s)) {
            b.cur = Some(s);
        }
        if b.cur.as_ref().is_some_and(|c| !have.contains(c)) {
            b.cur = None;
        }
        b.dir = Some(dir);
        b.reveal = true;
        b.want_key = None;
        self.browse_index();
        self.browse_settle(0);
        self.persist();
    }

    /// Which photos have an edited copy next to them.
    fn browse_index(&mut self) {
        let suffix = self.export.suffix.clone();
        self.browse.edited = self.browse.files.iter().filter_map(|(p, _)| browse::original_stem(p, &suffix)).collect();
    }

    /// Indices (into `files`) of the photos the filter shows.
    fn browse_visible(&self) -> Vec<usize> {
        let b = &self.browse;
        b.files.iter().enumerate().filter(|(_, (p, _))| b.show == 0 || browse::is_marked(p)).map(|(i, _)| i).collect()
    }

    fn browse_cur_pos(&self, vis: &[usize]) -> Option<usize> {
        let cur = self.browse.cur.as_ref()?;
        vis.iter().position(|&i| self.browse.files[i].0 == *cur)
    }

    /// Make sure a shown photo is selected: when the current one is gone or
    /// filtered out, take the one now at position `near`.
    fn browse_settle(&mut self, near: usize) {
        let vis = self.browse_visible();
        if self.browse_cur_pos(&vis).is_some() {
            return;
        }
        self.browse.cur = vis.get(near.min(vis.len().saturating_sub(1))).map(|&i| self.browse.files[i].0.clone());
        self.browse.reveal = true;
    }

    fn browse_step(&mut self, d: isize) {
        let vis = self.browse_visible();
        if vis.is_empty() {
            return;
        }
        let at = self.browse_cur_pos(&vis).unwrap_or(0) as isize;
        let to = (at + d).clamp(0, vis.len() as isize - 1) as usize;
        self.browse.cur = Some(self.browse.files[vis[to]].0.clone());
        self.browse.reveal = true;
    }

    /// The current photo and those either side of it, which keep their big picture.
    fn browse_nearby(&self) -> Vec<PathBuf> {
        let vis = self.browse_visible();
        let Some(at) = self.browse_cur_pos(&vis) else { return Vec::new() };
        let lo = at.saturating_sub(BROWSE_KEEP);
        let hi = (at + BROWSE_KEEP).min(vis.len() - 1);
        (lo..=hi).map(|i| self.browse.files[vis[i]].0.clone()).collect()
    }

    /// Tell the loaders what to load next: the current photo first, then its
    /// neighbours, then thumbnails outwards from it.
    fn browse_request(&mut self) {
        let b = &self.browse;
        let key = (b.cur.clone(), b.files.len(), b.show, b.thumbs.len() + b.views.len() + b.full.len() + b.failed.len(), b.want_full);
        if b.want_key.as_ref() == Some(&key) {
            return;
        }
        let vis = self.browse_visible();
        let near = self.browse_nearby();
        let b = &mut self.browse;
        b.views.retain(|p, _| near.contains(p));
        b.hists.retain(|p, _| near.contains(p));
        let cur = b.cur.clone();
        b.full.retain(|p, _| Some(p) == cur.as_ref());
        let at = b.cur.as_ref().and_then(|c| vis.iter().position(|&i| b.files[i].0 == *c)).unwrap_or(0);
        let mut want: Vec<LoadReq> = Vec::new();
        // zoomed in: every pixel of the current photo comes first
        if b.want_full
            && let Some(c) = cur.filter(|c| !b.full.contains_key(c) && !b.failed.contains(c))
        {
            want.push((c, 2));
        }
        // nearby big pictures, closest first
        let mut near_sorted = near.clone();
        let pos = |p: &PathBuf| vis.iter().position(|&i| b.files[i].0 == *p).unwrap_or(0);
        near_sorted.sort_by_key(|p| pos(p).abs_diff(at));
        for p in near_sorted {
            if !b.views.contains_key(&p) && !b.failed.contains(&p) {
                want.push((p, 1));
            }
        }
        // then thumbnails, spreading out from the current photo
        let mut order: Vec<usize> = (0..vis.len()).collect();
        order.sort_by_key(|&i| i.abs_diff(at));
        for i in order {
            let p = &b.files[vis[i]].0;
            if !b.thumbs.contains_key(p) && !b.failed.contains(p) && !want.iter().any(|(w, _)| w == p) {
                want.push((p.clone(), 0));
            }
        }
        let (m, cv) = &*b.queue;
        let mut q = m.lock().unwrap_or_else(|e| e.into_inner());
        q.want = want.into_iter().filter(|r| !q.busy.contains(r)).collect();
        drop(q);
        cv.notify_all();
        b.want_key = Some(key);
    }

    /// Mark or unmark the current photo by renaming it (`A_` in front).
    fn browse_toggle_mark(&mut self) {
        let Some(p) = self.browse.cur.clone() else { return };
        let vis = self.browse_visible();
        let at = self.browse_cur_pos(&vis).unwrap_or(0);
        let to = match browse::toggle_mark(&p) {
            Ok(to) => to,
            Err(e) => {
                self.toast = Some((format!("Couldn't rename {}: {e}", name_of(&p)), None, Instant::now()));
                return;
            }
        };
        let b = &mut self.browse;
        if let Some(f) = b.files.iter_mut().find(|(f, _)| *f == p) {
            f.0 = to.clone();
        }
        b.rename(&p, &to);
        b.cur = Some(to.clone());
        self.renamed(&p, &to);
        self.browse_index();
        // unmarking while showing only marked photos moves on to the next one
        self.browse_settle(at);
    }

    /// Keep the editor and the Recent list pointing at a photo the browser renamed.
    fn renamed(&mut self, from: &std::path::Path, to: &std::path::Path) {
        if let Some(d) = &mut self.doc
            && d.path == from
        {
            d.path = to.to_path_buf();
            d.name = name_of(to);
            self.detail_src = None;
            self.detail_req = None;
        }
        let canon = |p: &std::path::Path| p.parent().and_then(|d| std::fs::canonicalize(d).ok()).map(|d| d.join(name_of(p)));
        if let (Some(f), Some(t)) = (canon(from), canon(to)) {
            for r in &mut self.recent {
                if *r == f {
                    *r = t.clone();
                }
            }
            self.persist();
        }
    }

    fn browse_trash(&mut self) {
        let Some(p) = self.browse.cur.clone() else { return };
        let vis = self.browse_visible();
        let at = self.browse_cur_pos(&vis).unwrap_or(0);
        match browse::trash(&p) {
            Ok(()) => {
                let b = &mut self.browse;
                b.files.retain(|(f, _)| *f != p);
                b.forget(&p);
                b.cur = None;
                self.browse_index();
                self.browse_settle(at);
                self.toast = Some((format!("Moved {} to the Trash", name_of(&p)), None, Instant::now()));
            }
            Err(e) => self.toast = Some((format!("Couldn't move {} to the Trash: {e}", name_of(&p)), None, Instant::now())),
        }
    }

    /// Open the current photo in the editor (it stays as it is if it's already open).
    fn browse_edit(&mut self, ctx: &egui::Context) {
        let Some(p) = self.browse.cur.clone() else { return };
        self.photos = false;
        if self.doc.as_ref().map(|d| d.path != p).unwrap_or(true) {
            self.open_path(p, ctx);
        }
    }

    fn browse_keys(&mut self, ctx: &egui::Context) {
        use egui::Key;
        let pressed = |k: Key| ctx.input(|i| i.key_pressed(k) && !i.modifiers.command && !i.modifiers.alt);
        if pressed(Key::ArrowRight) || pressed(Key::ArrowDown) {
            self.browse_step(1);
        }
        if pressed(Key::ArrowLeft) || pressed(Key::ArrowUp) {
            self.browse_step(-1);
        }
        if pressed(Key::Home) {
            self.browse_step(isize::MIN / 2);
        }
        if pressed(Key::End) {
            self.browse_step(isize::MAX / 2);
        }
        if pressed(Key::M) {
            self.browse_toggle_mark();
        }
        // N sits next to M, so marking and binning stay under one hand
        if pressed(Key::N) || pressed(Key::Delete) || pressed(Key::Backspace) {
            self.browse_trash();
        }
        if pressed(Key::Enter) || pressed(Key::E) {
            self.browse_edit(ctx);
        }
    }

    fn browse_title(&self) -> (String, String) {
        let b = &self.browse;
        let Some(dir) = &b.dir else { return ("Photos".into(), String::new()) };
        let folder = name_of(dir);
        let vis = self.browse_visible();
        let marked = b.files.iter().filter(|(p, _)| browse::is_marked(p)).count();
        match (b.cur.as_ref(), self.browse_cur_pos(&vis)) {
            (Some(c), Some(at)) => (name_of(c), format!("{folder} · {} of {} · {marked} marked", at + 1, vis.len())),
            _ => (folder, format!("{} photos · {marked} marked", b.files.len())),
        }
    }

    fn photos_view(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        let rect = ui.max_rect();
        self.browse_request();
        let vis = self.browse_visible();
        if self.browse.dir.is_none() || vis.is_empty() {
            let msg = match &self.browse.dir {
                None => "Choose a folder to go through its photos.".to_string(),
                Some(d) if self.browse.files.is_empty() => format!("There are no photos in {}.", name_of(d)),
                Some(_) => "No marked photos yet. Press M on a photo to mark it.".to_string(),
            };
            let c = rect.center();
            ui.painter().text(c - vec2(0.0, 28.0), Align2::CENTER_CENTER, msg, k::font(14.0), k::LABEL2);
            let br = Rect::from_center_size(c + vec2(0.0, 12.0), vec2(160.0, 28.0));
            let mut child = ui.new_child(egui::UiBuilder::new().max_rect(br).layout(egui::Layout::top_down(egui::Align::Center)));
            if k::button(&mut child, "Choose Folder…", Btn::Primary, true).clicked() {
                self.pick_browse_dir(&ctx);
            }
            self.toast_view(ui, rect);
            return;
        }

        let strip_h = 104.0;
        let view_r = Rect::from_min_max(rect.min, pos2(rect.right(), rect.bottom() - strip_h));
        let strip_r = Rect::from_min_max(pos2(rect.left(), rect.bottom() - strip_h), rect.max);
        let painter = ui.painter_at(rect);
        let at = self.browse_cur_pos(&vis).unwrap_or(0);
        let cur = self.browse.files[vis[at]].0.clone();

        // the big picture (the thumbnail stands in while it loads)
        let resp = ui.interact(view_r, Id::unique("browse_view"), Sense::click_and_drag());
        if resp.double_clicked() {
            self.browse_edit(&ctx);
        }
        if self.browse.zoom_of.as_ref() != Some(&cur) {
            // another photo starts fitted
            self.browse.zoom = 1.0;
            self.browse.pan = Vec2::ZERO;
            self.browse.zoom_of = Some(cur.clone());
        }
        let b = &self.browse;
        let tex = b.full.get(&cur).or_else(|| b.views.get(&cur)).or_else(|| b.thumbs.get(&cur)).map(|t| (t.id(), t.size_vec2()));
        let area = view_r.shrink2(vec2(64.0, 24.0));
        if let Some((tid, s)) = tex {
            let f = (area.width() / s.x).min(area.height() / s.y);
            let fitted = s * f;
            // the photo's own pixels, for 100 % and the zoom limit
            let real = b.sizes.get(&cur).map(|z| vec2(z[0] as f32, z[1] as f32)).filter(|z| z.x > 0.0).unwrap_or(s);
            let one = real.x / fitted.x;
            let max_zoom = (one * BROWSE_MAX_PX).max(2.0);
            let (zoom_before, pan_before) = (b.zoom, b.pan);
            let mut zoom = b.zoom;
            let mut pan = b.pan;
            // wheel or pinch zooms around the pointer; Z flips between fit and 100 %
            let hover = resp.hover_pos();
            let mut factor = 1.0;
            if hover.is_some() {
                let (wheel, pinch) = ctx.input(|i| (i.smooth_scroll_delta.y, i.zoom_delta()));
                factor = (wheel * 0.0025).exp() * pinch;
            }
            let keys = ctx.input(|i| (!i.modifiers.command && i.key_pressed(egui::Key::Z), i.key_pressed(egui::Key::Num0), i.key_pressed(egui::Key::Plus) || i.key_pressed(egui::Key::Equals), i.key_pressed(egui::Key::Minus)));
            let mut target = None;
            if keys.0 {
                target = Some(if zoom > 1.01 { 1.0 } else { one.max(1.0) });
            }
            if keys.1 {
                target = Some(1.0);
            }
            if keys.2 {
                factor *= 1.5;
            }
            if keys.3 {
                factor /= 1.5;
            }
            let new_zoom = target.unwrap_or(zoom * factor).clamp(1.0, max_zoom);
            if (new_zoom - zoom).abs() > 1e-5 {
                // keep the point under the pointer (or the middle, from the keyboard) in place
                let anchor = hover.filter(|_| target.is_none()).unwrap_or(area.center()) - area.center();
                pan = anchor - (anchor - pan) * (new_zoom / zoom);
                zoom = new_zoom;
            }
            if resp.dragged() && zoom > 1.0 {
                pan += resp.drag_delta();
            }
            if resp.dragged() && zoom > 1.0 {
                ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
            } else if zoom > 1.0 && resp.hovered() {
                ctx.set_cursor_icon(egui::CursorIcon::Grab);
            }
            // keep the photo over the window: it never slides off
            let shown = fitted * zoom;
            let lim = ((shown - area.size()) * 0.5).max(Vec2::ZERO);
            pan = pan.clamp(-lim, lim);
            if zoom <= 1.0 {
                pan = Vec2::ZERO;
            }
            let b = &mut self.browse;
            b.zoom = zoom;
            b.pan = pan;
            // magnified past the big picture: load every pixel
            b.want_full = zoom > 1.0 && (b.full.contains_key(&cur) || shown.x > s.x * 1.05);
            if (zoom, pan) != (zoom_before, pan_before) {
                ctx.request_repaint();
            }
            let r = Rect::from_center_size(area.center() + pan, shown);
            painter.with_clip_rect(view_r).image(tid, r, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
            let r = r.intersect(view_r.shrink(8.0));
            // badges along the top-left corner of the picture
            let mut x = r.left() + 10.0;
            let mut badge = |text: &str, bg: Color32, fg: Color32| {
                let g = painter.layout_no_wrap(text.to_string(), k::font_semibold(12.0), fg);
                let br = Rect::from_min_size(pos2(x, r.top() + 10.0), vec2(g.size().x + 20.0, 24.0));
                painter.rect_filled(br, CornerRadius::same(12), bg);
                painter.galley(br.center() - g.size() / 2.0, g, fg);
                x = br.right() + 6.0;
            };
            if browse::is_marked(&cur) {
                badge("Marked", MARK_COLOR, Color32::BLACK);
            }
            let suffix = &self.export.suffix;
            if browse::is_edited_copy(&cur, suffix) {
                badge("Edited Copy", Color32::from_black_alpha(170), k::LABEL);
            } else if self.browse.edited.contains(&browse::plain_stem(&cur)) {
                badge("Edited", Color32::from_black_alpha(170), k::LABEL);
            }
            // how far in, while zoomed (100 % is the photo's own pixels)
            if zoom > 1.001 {
                let text = format!("{:.0} %", zoom / one * 100.0);
                let g = painter.layout_no_wrap(text, k::font_semibold(12.0), k::LABEL);
                let br = Rect::from_center_size(pos2(view_r.center().x, view_r.bottom() - 26.0), vec2(g.size().x + 24.0, 24.0));
                painter.rect_filled(br, CornerRadius::same(12), Color32::from_black_alpha(170));
                painter.galley(br.center() - g.size() / 2.0, g, k::LABEL);
            }
        } else {
            let text = if self.browse.failed.contains(&cur) { "Can't show this photo" } else { "Loading…" };
            painter.text(area.center(), Align2::CENTER_CENTER, text, k::font(13.0), k::LABEL3);
        }

        // the photo's histogram in the top-right corner (H hides it)
        if ctx.input(|i| i.key_pressed(egui::Key::H) && !i.modifiers.command) {
            self.browse.show_hist = !self.browse.show_hist;
        }
        if self.browse.show_hist
            && let Some(h) = self.browse.hists.get(&cur)
        {
            let hr = Rect::from_min_size(pos2(view_r.right() - 16.0 - 220.0, view_r.top() + 16.0), vec2(220.0, 72.0));
            painter.rect_filled(hr, CornerRadius::same(12), Color32::from_black_alpha(150));
            draw_histogram(&painter, hr, h, self.prefs.histogram);
        }

        // previous / next arrows at the sides
        for (d, x) in [(-1isize, view_r.left() + 32.0), (1, view_r.right() - 32.0)] {
            let enabled = if d < 0 { at > 0 } else { at + 1 < vis.len() };
            let r = Rect::from_center_size(pos2(x, view_r.center().y), vec2(40.0, 40.0));
            let a = ui.interact(r, Id::unique(("browse_arrow", d)), if enabled { Sense::click() } else { Sense::hover() });
            if !enabled {
                continue;
            }
            let bg = if a.hovered() { Color32::from_white_alpha(40) } else { Color32::from_white_alpha(14) };
            painter.circle_filled(r.center(), 20.0, bg);
            let (c, s) = (r.center(), d as f32 * 4.0);
            let st = Stroke::new(2.0, k::LABEL);
            painter.line_segment([c + vec2(-s, -8.0), c + vec2(s, 0.0)], st);
            painter.line_segment([c + vec2(s, 0.0), c + vec2(-s, 8.0)], st);
            if a.hovered() {
                ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            if a.clicked() {
                self.browse_step(d);
            }
        }

        self.filmstrip(ui, strip_r, &vis, at);
        self.toast_view(ui, rect);
    }

    /// A row of thumbnails along the bottom; scrolls with the wheel or a trackpad.
    fn filmstrip(&mut self, ui: &mut Ui, r: Rect, vis: &[usize], at: usize) {
        let ctx = ui.ctx().clone();
        let painter = ui.painter_at(r);
        painter.rect_filled(r, CornerRadius::ZERO, k::WINDOW);
        let (cell, gap, pad) = (vec2(112.0, 80.0), 6.0, 12.0);
        let pitch = cell.x + gap;
        let content = vis.len() as f32 * pitch - gap + pad * 2.0;
        let max_x = (content - r.width()).max(0.0);
        let bg = ui.interact(r, Id::unique("filmstrip"), Sense::hover());
        if bg.hovered() || ui.rect_contains_pointer(r) {
            let d = ui.input(|i| i.smooth_scroll_delta);
            self.browse.strip_x -= if d.x.abs() > d.y.abs() { d.x } else { d.y };
        }
        if self.browse.reveal {
            // keep the current photo in view with a photo's room either side
            let left = pad + at as f32 * pitch;
            let x = &mut self.browse.strip_x;
            if left - pitch < *x {
                *x = left - pitch;
            } else if left + cell.x + pitch > *x + r.width() {
                *x = left + cell.x + pitch - r.width();
            }
            self.browse.reveal = false;
        }
        self.browse.strip_x = self.browse.strip_x.clamp(0.0, max_x);
        let off = self.browse.strip_x;
        let top = r.center().y - cell.y / 2.0;
        let first = ((off - pad) / pitch).floor().max(0.0) as usize;
        let last = (((off + r.width()) / pitch).ceil() as usize + 1).min(vis.len());
        let mut pick = None;
        let mut edit = false;
        for (n, &i) in vis.iter().enumerate().take(last).skip(first) {
            let p = &self.browse.files[i].0;
            let cr = Rect::from_min_size(pos2(r.left() + pad + n as f32 * pitch - off, top), cell);
            let resp = ui.interact(cr, Id::unique(("film", p)), Sense::click());
            painter.rect_filled(cr, CornerRadius::same(6), k::CARD);
            if let Some(t) = self.browse.thumbs.get(p) {
                let s = t.size_vec2();
                let f = (cell.x / s.x).min(cell.y / s.y);
                let ir = Rect::from_center_size(cr.center(), s * f);
                painter.image(t.id(), ir, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
            } else if self.browse.failed.contains(p) {
                painter.text(cr.center(), Align2::CENTER_CENTER, "?", k::font(14.0), k::LABEL3);
            }
            if browse::is_marked(p) {
                let c = cr.right_top() + vec2(-11.0, 11.0);
                painter.circle_filled(c, 8.0, MARK_COLOR);
                painter.text(c, Align2::CENTER_CENTER, "A", k::font_semibold(10.0), Color32::BLACK);
            }
            if n == at {
                painter.rect_stroke(cr.expand(2.0), CornerRadius::same(8), Stroke::new(2.0, k::ACCENT), egui::StrokeKind::Outside);
            } else if resp.hovered() {
                painter.rect_stroke(cr, CornerRadius::same(6), Stroke::new(1.0, k::FILL_HI), egui::StrokeKind::Inside);
            }
            if resp.clicked() {
                pick = Some(p.clone());
            }
            if resp.double_clicked() {
                edit = true;
            }
            resp.on_hover_text(name_of(p));
        }
        if let Some(p) = pick {
            self.browse.cur = Some(p);
        }
        if edit {
            self.browse_edit(&ctx);
        }
    }

    fn photos_sidebar(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            group(ui, "Folder");
            match self.browse.dir.clone() {
                Some(d) => {
                    ui.label(egui::RichText::new(name_of(&d)).font(k::font_semibold(15.0)).color(k::LABEL));
                    k::caption(ui, &d.to_string_lossy());
                }
                None => k::caption(ui, "Choose a folder to go through its photos."),
            }
            ui.add_space(8.0);
            if k::button(ui, "Choose Folder…", Btn::Secondary, true).clicked() {
                self.pick_browse_dir(&ctx);
            }
            if self.browse.dir.is_some() {
                let marked = self.browse.files.iter().filter(|(p, _)| browse::is_marked(p)).count();
                let n = self.browse.files.len();
                ui.add_space(4.0);
                k::caption(ui, &format!("{n} photo{} · {marked} marked", if n == 1 { "" } else { "s" }));
            }
            ui.add_space(18.0);

            group(ui, "Show");
            let mut show = self.browse.show;
            if k::segmented(ui, "browse_show", &mut show, &["All", "Marked"]) {
                let vis = self.browse_visible();
                let at = self.browse_cur_pos(&vis).unwrap_or(0);
                self.browse.show = show;
                self.browse_settle(at);
                self.browse.reveal = true;
            }
            ui.add_space(18.0);

            if let Some(p) = self.browse.cur.clone() {
                group(ui, "Photo");
                ui.label(egui::RichText::new(name_of(&p)).font(k::font_semibold(13.0)).color(k::LABEL));
                let marked = browse::is_marked(&p);
                let suffix = self.export.suffix.clone();
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let tip = if marked { "M: take the A_ off its name" } else { "M: put A_ in front of its name" };
                    if k::button(ui, if marked { "Unmark" } else { "Mark" }, Btn::Secondary, true).on_hover_text(tip).clicked() {
                        self.browse_toggle_mark();
                    }
                    if k::button(ui, "Move to Trash", Btn::Secondary, true).on_hover_text("N or Delete: you can restore it from the Trash").clicked() {
                        self.browse_trash();
                    }
                });
                ui.add_space(8.0);
                if k::button(ui, "Edit Photo", Btn::Primary, true).on_hover_text("Enter").clicked() {
                    self.browse_edit(&ctx);
                }
                // notes go under the buttons so the buttons never move between photos
                ui.add_space(8.0);
                if marked {
                    k::caption(ui, &format!("Marked: its name starts with {}", browse::MARK));
                }
                if browse::is_edited_copy(&p, &suffix) {
                    k::caption(ui, "An edited copy exported from Still.");
                } else if self.browse.edited.contains(&browse::plain_stem(&p)) {
                    k::caption(ui, &format!("Has an edited copy (…{suffix}) in this folder."));
                }
                ui.add_space(18.0);
            }

            group(ui, "Keys");
            for (key, what) in [("← →", "Previous / next photo"), ("M", "Mark or unmark"), ("N / Delete", "Move to the Trash"), ("Enter", "Edit the photo")] {
                ui.horizontal(|ui| {
                    ui.add_sized([72.0, 18.0], egui::Label::new(egui::RichText::new(key).font(k::font_semibold(12.0)).color(k::LABEL2)));
                    ui.label(egui::RichText::new(what).size(12.0).color(k::LABEL2));
                });
            }
            ui.add_space(10.0);
            k::caption(ui, &format!("Marks are part of the file name, so they stay after closing Still and sort together in any file manager. Exports are named …{}.", self.export.suffix));
            ui.add_space(24.0);
        });
    }
}

// ---------------------------------------------------------------------------
// Canvas
// ---------------------------------------------------------------------------

/// Apple's momentum projection (scroll-view deceleration).
/// Which grip of the crop rect `r` sits under `p` (corners win over edges).
fn grip_at(r: Rect, p: Pos2) -> Option<Grip> {
    let t = 14.0;
    if !r.expand(t).contains(p) {
        return None;
    }
    let x = if (p.x - r.left()).abs() < t { -1 } else if (p.x - r.right()).abs() < t { 1 } else { 0 };
    let y = if (p.y - r.top()).abs() < t { -1 } else if (p.y - r.bottom()).abs() < t { 1 } else { 0 };
    if x == 0 && y == 0 {
        return r.contains(p).then_some(Grip::Move);
    }
    Some(Grip::Edge(x, y))
}

/// Apply a drag of `d` (normalised to the frame) to the crop `c`, honouring an
/// optional pixel aspect `ratio` on a `w × h` frame.
fn drag_crop(c: [f32; 4], g: Grip, d: Vec2, ratio: Option<f32>, w: f32, h: f32) -> [f32; 4] {
    let mut r = [c[0] * w, c[1] * h, c[2] * w, c[3] * h];
    let (dx, dy) = (d.x * w, d.y * h);
    let min = 0.04 * w.max(h);
    match (g, ratio) {
        (Grip::Move, _) => {
            let (cw, ch) = (r[2] - r[0], r[3] - r[1]);
            let x0 = (r[0] + dx).clamp(0.0, w - cw);
            let y0 = (r[1] + dy).clamp(0.0, h - ch);
            r = [x0, y0, x0 + cw, y0 + ch];
        }
        (Grip::Edge(mx, my), None) => {
            match mx {
                -1 => r[0] = (r[0] + dx).clamp(0.0, r[2] - min),
                1 => r[2] = (r[2] + dx).clamp(r[0] + min, w),
                _ => {}
            }
            match my {
                -1 => r[1] = (r[1] + dy).clamp(0.0, r[3] - min),
                1 => r[3] = (r[3] + dy).clamp(r[1] + min, h),
                _ => {}
            }
        }
        (Grip::Edge(mx, my), Some(q)) if mx != 0 && my != 0 => {
            // corner: the opposite corner stays put
            let (sx, sy) = (mx as f32, my as f32);
            let ax = if mx > 0 { r[0] } else { r[2] };
            let ay = if my > 0 { r[1] } else { r[3] };
            let px = if mx > 0 { r[2] } else { r[0] } + dx;
            let py = if my > 0 { r[3] } else { r[1] } + dy;
            let maxw = if mx > 0 { w - ax } else { ax };
            let maxh = if my > 0 { h - ay } else { ay };
            let cw = ((px - ax) * sx).max((py - ay) * sy * q).max(min).min(maxw).min(maxh * q);
            let ch = cw / q;
            let (x0, y0) = (if mx > 0 { ax } else { ax - cw }, if my > 0 { ay } else { ay - ch });
            r = [x0, y0, x0 + cw, y0 + ch];
        }
        (Grip::Edge(mx, 0), Some(q)) => {
            // side edge: grows symmetrically in the other axis
            let ax = if mx > 0 { r[0] } else { r[2] };
            let px = if mx > 0 { r[2] } else { r[0] } + dx;
            let maxw = if mx > 0 { w - ax } else { ax };
            let cw = ((px - ax) * mx as f32).max(min).min(maxw).min(h * q);
            let ch = cw / q;
            let cy = ((r[1] + r[3]) * 0.5).clamp(ch * 0.5, h - ch * 0.5);
            let x0 = if mx > 0 { ax } else { ax - cw };
            r = [x0, cy - ch * 0.5, x0 + cw, cy + ch * 0.5];
        }
        (Grip::Edge(_, my), Some(q)) => {
            let ay = if my > 0 { r[1] } else { r[3] };
            let py = if my > 0 { r[3] } else { r[1] } + dy;
            let maxh = if my > 0 { h - ay } else { ay };
            let ch = ((py - ay) * my as f32).max(min).min(maxh).min(w / q);
            let cw = ch * q;
            let cx = ((r[0] + r[2]) * 0.5).clamp(cw * 0.5, w - cw * 0.5);
            let y0 = if my > 0 { ay } else { ay - ch };
            r = [cx - cw * 0.5, y0, cx + cw * 0.5, y0 + ch];
        }
    }
    [r[0] / w, r[1] / h, r[2] / w, r[3] / h].map(|v| v.clamp(0.0, 1.0))
}

/// Where a click landed. Valid on the frame `clicked()` fires, unlike
/// `pointer.press_origin()`, which egui has already cleared by then.
fn click_pos(resp: &egui::Response) -> Option<Pos2> {
    resp.interact_pointer_pos()
}

/// Holding Space hands the drag back to panning.
fn space_or_zoom_pan(ctx: &egui::Context) -> bool {
    ctx.input(|i| i.key_down(egui::Key::Space))
}

fn project(velocity: f32, rate: f32) -> f32 {
    (velocity / 1000.0) * rate / (1.0 - rate)
}

fn rubberband(overshoot: f32, dim: f32) -> f32 {
    let c = 0.55;
    (overshoot * dim * c) / (dim + c * overshoot.abs())
}

impl App {
    fn canvas(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        let rect = ui.max_rect();
        let resp = ui.interact(rect, Id::unique("canvas"), Sense::click_and_drag());
        let painter = ui.painter_at(rect);
        let hovering_files = ctx.input(|i| !i.raw.hovered_files.is_empty());

        let Some(doc) = &self.doc else {
            self.empty_state(ui, rect, hovering_files);
            self.update_banner(ui, rect);
            return;
        };
        // the picture is shown at its real resolution (small images, pixel art)
        let native = doc.preview.w as u32 == doc.full.width();

        let compare_key = ctx.input(|i| i.key_down(egui::Key::Backslash));
        let compare_btn = ctx.data(|d| d.get_temp::<bool>(Id::unique("compare_btn")).unwrap_or(false));
        let compare = compare_key || compare_btn;

        let cropping = self.crop_mode() && !compare;
        let masking = TABS[self.tab].0 == Tab::Masks && !compare && self.selected_mask().is_some();
        let layering = TABS[self.tab].0 == Tab::Layers && !compare && !self.params.layers.is_empty();
        let retouching = TABS[self.tab].0 == Tab::Retouch && !compare;
        if cropping {
            self.view.zoom = 1.0;
            self.view.pan = Vec2::ZERO;
        }

        let tex = if compare { self.orig_tex.as_ref() } else { self.tex.as_ref() };
        let Some(tex) = tex.or(self.orig_tex.as_ref()) else { return };
        // a draft texture is smaller; lay it out at the full preview size
        let scale = if !compare && self.tex.is_some() { self.tex_scale } else { 1.0 };
        let (tex_id, tsize, tex_px) = (tex.id(), tex.size_vec2() * scale, tex.size());

        let pad = 36.0;
        let avail = rect.shrink(pad);
        let fit = (avail.width() / tsize.x).min(avail.height() / tsize.y);
        // small pictures fill the canvas in whole steps, so every pixel is the same size
        let fit = if native && self.prefs.pixel_view && fit > 1.0 { fit.floor() } else { fit.min(4.0) };
        let max_zoom = if self.prefs.pixel_view { 64.0 } else { 12.0 };

        // --- input: zoom (pinch / wheel) about the pointer ------------------
        let (scroll, pinch, hover_pos) = ctx.input(|i| (i.smooth_scroll_delta.y, i.zoom_delta(), i.pointer.hover_pos()));
        if resp.hovered() && !self.export_open && !cropping {
            let factor = pinch * (scroll * 0.0018).exp();
            if (factor - 1.0).abs() > 1e-4 {
                let old = self.view.zoom;
                let new = (old * factor).clamp(1.0, max_zoom);
                if let Some(p) = hover_pos {
                    let rel = p - rect.center();
                    self.view.pan = rel - (rel - self.view.pan) * (new / old);
                }
                self.view.zoom = new;
                if new <= 1.0001 {
                    self.view.pan = Vec2::ZERO;
                }
                let zid = Id::unique("zoom");
                k::spring_set(&ctx, zid, new, 0.0);
                k::spring_set(&ctx, Id::unique("panx"), self.view.pan.x, 0.0);
                k::spring_set(&ctx, Id::unique("pany"), self.view.pan.y, 0.0);
            }
        }
        // double-clicking a text layer edits its text instead of zooming
        let text_hit = (layering && resp.double_clicked())
            .then(|| click_pos(&resp))
            .flatten()
            .and_then(|o| {
                let map = self.mask_map(self.last_img_rect);
                (0..self.params.layers.len()).rev().find(|&i| self.layer_pickable(i) && layer_contains(&self.params.layers[i], &map, o))
            })
            .filter(|&i| self.params.layers[i].text.is_some());
        if let Some(i) = text_hit {
            self.layer_sel = Some(i);
            self.focus_text = true;
        } else if resp.double_clicked() && !cropping {
            if self.view.zoom > 1.01 {
                self.view.zoom = 1.0;
                self.view.pan = Vec2::ZERO;
            } else if let Some(p) = resp.interact_pointer_pos() {
                let new = 2.5;
                let rel = p - rect.center();
                self.view.pan = rel - rel * new;
                self.view.zoom = new;
            }
        }

        // bounds for panning at the target zoom
        let bounds = |zoom: f32| {
            let s = tsize * fit * zoom;
            vec2(((s.x - rect.width()) / 2.0 + pad).max(0.0), ((s.y - rect.height()) / 2.0 + pad).max(0.0))
        };

        // --- masks own the drag when it starts on a handle or with the brush
        let space_held = ctx.input(|i| i.key_down(egui::Key::Space));
        if masking && !space_held && self.tex_frame == Frame::Unbordered {
            let origin = ctx.input(|i| i.pointer.press_origin());
            if resp.drag_started()
                && let Some(o) = origin
            {
                self.mask_begin(o, &ctx);
            }
            // egui clears `press_origin` on the release frame, which is the frame a
            // click is reported on, so take the position from the response itself
            if resp.clicked()
                && let Some(o) = click_pos(&resp)
            {
                self.mask_click(o, &ctx);
            }
            if resp.secondary_clicked()
                && let Some(o) = click_pos(&resp)
            {
                self.mask_secondary_click(o);
            }
        }

        if layering && !space_held && self.tex_frame == Frame::Unbordered {
            if resp.drag_started()
                && let Some(o) = ctx.input(|i| i.pointer.press_origin())
            {
                self.layer_begin(o, &ctx);
            }
            if resp.clicked()
                && let Some(o) = click_pos(&resp)
            {
                self.layer_click(o);
            }
        }

        if retouching && !space_held && self.tex_frame == Frame::Unbordered {
            if resp.drag_started()
                && let Some(o) = ctx.input(|i| i.pointer.press_origin())
            {
                self.clone_begin(o, &ctx);
            }
            if resp.clicked()
                && let Some(o) = click_pos(&resp)
            {
                self.clone_click(o, &ctx);
            }
        }

        // --- drag to pan: 1:1, rubber-banded past the edges, momentum on release
        if resp.dragged() && self.view.zoom > 1.0 && self.mask_drag.is_none() && self.layer_drag.is_none() && !self.clone_painting {
            self.view.dragging = true;
            self.view.pan += resp.drag_delta();
        }
        let b = bounds(self.view.zoom);
        let mut shown_pan = self.view.pan;
        if self.view.dragging {
            for (v, lim, dim) in [(&mut shown_pan.x, b.x, rect.width()), (&mut shown_pan.y, b.y, rect.height())] {
                if v.abs() > lim {
                    let over = v.abs() - lim;
                    *v = v.signum() * (lim + rubberband(over, dim));
                }
            }
            k::spring_set(&ctx, Id::unique("panx"), shown_pan.x, 0.0);
            k::spring_set(&ctx, Id::unique("pany"), shown_pan.y, 0.0);
        }
        if resp.drag_stopped() && self.view.dragging {
            self.view.dragging = false;
            let v = ctx.input(|i| i.pointer.velocity());
            // project the resting point, then settle inside the bounds
            let target = shown_pan + vec2(project(v.x, 0.995), project(v.y, 0.995));
            self.view.pan = vec2(target.x.clamp(-b.x, b.x), target.y.clamp(-b.y, b.y));
            // hand the finger's velocity to the spring so there's no seam
            k::spring_set(&ctx, Id::unique("panx"), shown_pan.x, v.x);
            k::spring_set(&ctx, Id::unique("pany"), shown_pan.y, v.y);
        }
        if !self.view.dragging {
            self.view.pan = vec2(self.view.pan.x.clamp(-b.x, b.x), self.view.pan.y.clamp(-b.y, b.y));
        }

        let zoom = k::spring(&ctx, Id::unique("zoom"), self.view.zoom, 1.0, 0.35);
        let px = k::spring(&ctx, Id::unique("panx"), self.view.pan.x, 1.0, 0.45);
        let py = k::spring(&ctx, Id::unique("pany"), self.view.pan.y, 1.0, 0.45);

        // how many source pixels the long edge needs at the zoom we're heading to
        let src_long = self.doc.as_ref().map(|d| d.preview.w.max(d.preview.h) as f32).unwrap_or(0.0);
        self.detail_need = if cropping || compare { 0.0 } else { src_long * fit * self.view.zoom * ctx.pixels_per_point() };
        let size = tsize * fit * zoom;
        let img_rect = Rect::from_center_size(rect.center() + vec2(px, py), size);
        painter.image(tex_id, img_rect, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
        self.last_img_rect = img_rect;
        if crate::glass::on().is_some() {
            crate::glass::set_backdrop(&ctx, self.last_image.as_ref(), img_rect, rect, CANVAS_COLORS[self.prefs.canvas.min(2)]);
        }
        // like Paint: a grid between the real pixels once they're big
        let true_px = if compare || self.tex.is_none() { self.orig_true_px } else { self.tex_true_px };
        if self.prefs.pixel_view && self.prefs.pixel_grid && true_px {
            let [tw, th] = tex_px;
            let cell = img_rect.width() / tw.max(1) as f32;
            if cell >= 8.0 {
                let a = ((cell - 8.0) / 10.0).clamp(0.0, 1.0);
                let st = Stroke::new(1.0, Color32::from_rgba_unmultiplied(128, 128, 128, (18.0 + 42.0 * a) as u8));
                let vis = img_rect.intersect(rect);
                let i0 = ((vis.left() - img_rect.left()) / cell).floor().max(0.0) as usize;
                let i1 = (((vis.right() - img_rect.left()) / cell).ceil() as usize).min(tw);
                let j0 = ((vis.top() - img_rect.top()) / cell).floor().max(0.0) as usize;
                let j1 = (((vis.bottom() - img_rect.top()) / cell).ceil() as usize).min(th);
                for i in i0..=i1 {
                    let x = (img_rect.left() + i as f32 * cell).round() + 0.5;
                    painter.line_segment([pos2(x, vis.top()), pos2(x, vis.bottom())], st);
                }
                for j in j0..=j1 {
                    let y = (img_rect.top() + j as f32 * cell).round() + 0.5;
                    painter.line_segment([pos2(vis.left(), y), pos2(vis.right(), y)], st);
                }
            }
        }
        // the hand for panning goes first, so a tool's own cursor (colour
        // picker, brush, object crosshair) can replace it
        if self.view.zoom > 1.0 && (resp.hovered() || resp.dragged()) {
            ctx.set_cursor_icon(if resp.dragged() { egui::CursorIcon::Grabbing } else { egui::CursorIcon::Grab });
        }
        if masking
            && self.tex_frame == Frame::Unbordered
            && let Some(o) = &self.overlay_tex
        {
            painter.image(o.id(), img_rect, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
        }
        if cropping && self.tex_frame == Frame::Uncropped {
            self.crop_overlay(ui, &resp, rect, img_rect);
        } else if !cropping {
            let content = self.content_rect(img_rect);
            draw_guides(&ui.painter_at(img_rect), content, if self.guide_thirds { 1.0 } else { 0.0 }, self.guide_golden);
        }
        if masking && self.tex_frame == Frame::Unbordered {
            self.mask_overlay(ui, &resp, rect, img_rect);
        }
        if layering && self.tex_frame == Frame::Unbordered {
            self.layer_overlay(ui, &resp, rect, img_rect);
        }
        if retouching && self.tex_frame == Frame::Unbordered {
            self.clone_overlay(ui, &resp, rect, img_rect);
        }

        // status: a quiet activity indicator while a slow render is in flight
        let pending = self.generation != self.shown_gen;
        if pending && self.sent_at.map(|t| t.elapsed().as_millis() > 120).unwrap_or(false) {
            let c = pos2(rect.right() - 22.0, rect.top() + 22.0);
            let t = ctx.input(|i| i.time) as f32;
            for i in 0..8 {
                let a = i as f32 / 8.0 * std::f32::consts::TAU;
                let alpha = ((i as f32 / 8.0 + t * 1.2).fract() * 200.0) as u8;
                let d = vec2(a.cos(), a.sin());
                painter.line_segment([c + d * 4.0, c + d * 8.0], Stroke::new(2.0, Color32::from_white_alpha(alpha)));
            }
            ctx.request_repaint();
        }

        if compare {
            let r = Rect::from_center_size(pos2(rect.center().x, rect.top() + 26.0), vec2(80.0, 24.0));
            if !crate::glass::surface(&painter, r, 12.0, crate::glass::Surface::Hud, 1.0) {
                painter.rect_filled(r, CornerRadius::same(12), Color32::from_black_alpha(170));
            }
            painter.text(r.center(), Align2::CENTER_CENTER, "Original", k::font_semibold(12.0), k::LABEL);
        }

        self.canvas_hud(ui, rect, fit, zoom);
        self.frame_bar(ui, rect);
        self.update_banner(ui, rect);
        self.hidden_pill(ui, rect);
        self.toast_view(ui, rect);
        if hovering_files {
            self.drop_hint(ui, rect);
        }
    }

    /// Crop rectangle drawn over the full frame: drag corners / edges to resize,
    /// inside to move. Tracks the pointer 1:1 from where it was grabbed.
    fn crop_overlay(&mut self, ui: &mut Ui, resp: &egui::Response, clip: Rect, img: Rect) {
        let ctx = ui.ctx().clone();
        let (fw, fh) = self.frame_dims();
        let ratio = self.params.aspect.ratio(fw, fh, self.params.aspect_portrait);
        let to_screen = |c: [f32; 4]| Rect::from_min_max(img.lerp_inside(vec2(c[0], c[1])), img.lerp_inside(vec2(c[2], c[3])));

        // the horizon line's handles sit on top of the crop, so they win
        if resp.drag_started()
            && let Some(o) = ctx.input(|i| i.pointer.press_origin())
            && let Some(h) = self.horizon
            && let Some(id) = h.hit(img, o)
        {
            self.horizon_drag = Some((id, h, o));
        }
        if let Some((id, start, origin)) = self.horizon_drag {
            if let Some(p) = ctx.input(|i| i.pointer.latest_pos())
                && let Some(h) = &mut self.horizon
            {
                if id == 0 {
                    let d = p - origin;
                    h.c = [(start.c[0] + d.x / img.width()).clamp(0.0, 1.0), (start.c[1] + d.y / img.height()).clamp(0.0, 1.0)];
                } else {
                    let (c, _, _) = start.points(img);
                    let v = p - c;
                    let mut a = line_angle(v.y.atan2(v.x));
                    // settle onto level when close
                    if a.abs() < 0.4f32.to_radians() {
                        a = 0.0;
                    }
                    h.angle = a;
                }
            }
            if !resp.dragged() || resp.drag_stopped() {
                self.horizon_drag = None;
            }
        }
        if resp.drag_started()
            && self.horizon_drag.is_none()
            && let Some(o) = ctx.input(|i| i.pointer.press_origin())
            && let Some(g) = grip_at(to_screen(self.params.crop), o)
        {
            self.crop_drag = Some((g, self.params.crop, o));
        }
        if let Some((g, start, origin)) = self.crop_drag {
            if let Some(p) = ctx.input(|i| i.pointer.latest_pos()) {
                let d = p - origin;
                self.params.crop = drag_crop(start, g, vec2(d.x / img.width(), d.y / img.height()), ratio, fw, fh);
            }
            if !resp.dragged() || resp.drag_stopped() {
                self.crop_drag = None;
            }
        }
        let dragging = self.crop_drag.is_some();

        // displayed rect follows the model through critically damped springs,
        // so preset changes glide while direct drags stay glued to the pointer
        let ids = ["crop0", "crop1", "crop2", "crop3"].map(Id::unique);
        let mut shown = [0.0; 4];
        for i in 0..4 {
            shown[i] = if dragging {
                k::spring_set(&ctx, ids[i], self.params.crop[i], 0.0);
                self.params.crop[i]
            } else {
                k::spring(&ctx, ids[i], self.params.crop[i], 1.0, 0.32)
            };
        }
        let r = to_screen(shown);

        let over_canvas = resp.hovered() || resp.dragged();
        let hover = ctx.input(|i| i.pointer.hover_pos()).filter(|p| over_canvas && clip.contains(*p));
        let on_horizon = self.horizon_drag.is_some() || hover.zip(self.horizon).and_then(|(p, h)| h.hit(img, p)).is_some();
        let active = self.crop_drag.map(|d| d.0).or_else(|| hover.and_then(|h| grip_at(r, h)));
        if on_horizon {
            ctx.set_cursor_icon(if self.horizon_drag.is_some() { egui::CursorIcon::Grabbing } else { egui::CursorIcon::Grab });
        } else if let Some(g) = active {
            ctx.set_cursor_icon(match g {
                Grip::Move => if dragging { egui::CursorIcon::Grabbing } else { egui::CursorIcon::Grab },
                Grip::Edge(0, _) => egui::CursorIcon::ResizeVertical,
                Grip::Edge(_, 0) => egui::CursorIcon::ResizeHorizontal,
                Grip::Edge(x, y) if x == y => egui::CursorIcon::ResizeNwSe,
                Grip::Edge(_, _) => egui::CursorIcon::ResizeNeSw,
            });
        }

        let painter = ui.painter_at(clip);
        let shade = Color32::from_black_alpha(if dragging { 120 } else { 165 });
        for s in [
            Rect::from_min_max(img.min, pos2(img.max.x, r.min.y)),
            Rect::from_min_max(pos2(img.min.x, r.max.y), img.max),
            Rect::from_min_max(pos2(img.min.x, r.min.y), pos2(r.min.x, r.max.y)),
            Rect::from_min_max(pos2(r.max.x, r.min.y), pos2(img.max.x, r.max.y)),
        ] {
            painter.rect_filled(s, CornerRadius::ZERO, shade);
        }
        // rule of thirds: always there while cropping, brighter while adjusting
        let grid_a = k::spring(&ctx, Id::unique("crop_grid"), if dragging { 1.0 } else { 0.0 }, 1.0, 0.25);
        let thirds = if self.guide_thirds { 1.0 } else { 0.55 + grid_a * 0.45 };
        draw_guides(&painter, r, thirds, self.guide_golden);
        painter.rect_stroke(r, CornerRadius::ZERO, Stroke::new(1.0, Color32::from_white_alpha(210)), egui::StrokeKind::Inside);
        // corner brackets
        let (len, th) = (18.0f32.min(r.width() / 3.0).min(r.height() / 3.0), 3.0);
        let st = Stroke::new(th, Color32::WHITE);
        for (c, sx, sy) in [(r.left_top(), 1.0, 1.0), (r.right_top(), -1.0, 1.0), (r.left_bottom(), 1.0, -1.0), (r.right_bottom(), -1.0, -1.0)] {
            let c = c + vec2(sx * th / 2.0, sy * th / 2.0);
            painter.line_segment([c, c + vec2(sx * len, 0.0)], st);
            painter.line_segment([c, c + vec2(0.0, sy * len)], st);
        }
        // horizon line
        if let Some(h) = self.horizon {
            let (c, a, b) = h.points(img);
            let dir = (b - a).normalized() * (img.width() + img.height());
            let ip = ui.painter_at(img);
            let col = Color32::from_rgb(255, 214, 10);
            ip.line_segment([c - dir, c + dir], Stroke::new(3.0, Color32::from_black_alpha(90)));
            ip.line_segment([c - dir, c + dir], Stroke::new(1.5, col));
            let hot = hover.and_then(|p| h.hit(img, p)).or(self.horizon_drag.map(|d| d.0));
            for (id, q) in [(0u8, c), (1, a), (2, b)] {
                let rad = if id == 0 { 7.0 } else { 5.5 } + if hot == Some(id) { 1.5 } else { 0.0 };
                painter.circle_filled(q + vec2(0.0, 1.0), rad + 1.5, Color32::from_black_alpha(110));
                painter.circle_filled(q, rad, col);
                painter.circle_stroke(q, rad, Stroke::new(1.5, Color32::WHITE));
            }
            let label = format!("{:+.1}°", h.angle.to_degrees());
            let g = painter.layout_no_wrap(label, k::font_mono(11.0), k::LABEL);
            let pos = c + vec2(0.0, -22.0);
            let bg = Rect::from_center_size(pos, g.size() + vec2(14.0, 6.0));
            if !crate::glass::surface(&painter, bg, 9.0, crate::glass::Surface::Hud, 1.0) {
                painter.rect_filled(bg, CornerRadius::same(9), Color32::from_black_alpha(170));
            }
            painter.galley(bg.center() - g.size() / 2.0, g, k::LABEL);
        }

        // pixel size readout
        if dragging || hover.map(|h| r.contains(h)).unwrap_or(false) {
            if let Some(doc) = &self.doc {
                let (w, h) = (doc.full.width() as usize, doc.full.height() as usize);
                let (w, h) = if self.params.rotate % 2 == 1 { (h, w) } else { (w, h) };
                let (_, _, cw, ch) = pipeline::crop_px(w, h, self.params.crop);
                let label = format!("{cw} × {ch}");
                let pos = pos2(r.center().x, (r.top() - 16.0).max(img.top() + 14.0));
                let g = painter.layout_no_wrap(label, k::font_mono(11.5), k::LABEL);
                let bg = Rect::from_center_size(pos, g.size() + vec2(16.0, 6.0));
                if !crate::glass::surface(&painter, bg, 10.0, crate::glass::Surface::Hud, 1.0) {
                    painter.rect_filled(bg, CornerRadius::same(10), Color32::from_black_alpha(170));
                }
                painter.galley(bg.center() - g.size() / 2.0, g, k::LABEL);
            }
        }
    }

    /// The picture inside the preview, excluding any border.
    fn content_rect(&self, img: Rect) -> Rect {
        if self.tex_frame != Frame::Output || self.params.border_amount() <= 0.001 {
            return img;
        }
        let (fw, fh) = self.frame_dims();
        let (_, _, cw, ch) = pipeline::crop_px(fw as usize, fh as usize, self.params.crop);
        let b = (self.params.border_amount() * 0.12 * cw.min(ch) as f32).round();
        let fx = b / (cw as f32 + 2.0 * b) * img.width();
        let fy = b / (ch as f32 + 2.0 * b) * img.height();
        img.shrink2(vec2(fx, fy))
    }

    fn mask_map(&self, img: Rect) -> Map {
        Map { img, c: self.params.crop }
    }

    fn mask_begin(&mut self, o: Pos2, ctx: &egui::Context) {
        let Some(i) = self.selected_mask() else { return };
        if self.picking_hue {
            return;
        }
        let map = self.mask_map(self.last_img_rect);
        let erase = self.brush_erase ^ ctx.input(|inp| inp.modifiers.alt);
        let (radius, feather, flow) = (brush_radius(self.brush_size), self.brush_feather, self.brush_flow);
        self.overlay_hold = true;
        let m = &mut self.params.masks[i];
        match &mut m.shape {
            Shape::Brush { strokes } => {
                strokes.push(BrushStroke { pts: vec![map.s2n(o)], radius, feather, flow, erase });
                self.mask_drag = Some(MaskDrag::Paint);
            }
            shape => {
                let hit = mask_handles(shape, &map)
                    .into_iter()
                    .map(|(id, p)| (id, p, p.distance(o)))
                    .filter(|h| h.2 < 14.0)
                    .min_by(|a, b| a.2.total_cmp(&b.2));
                if let Some((id, p, _)) = hit {
                    self.mask_drag = Some(MaskDrag::Handle { id, offset: p - o, origin: o, start: shape.clone() });
                }
            }
        }
    }

    /// A click (no drag): a brush dab, or sampling a colour for the range.
    fn mask_click(&mut self, o: Pos2, ctx: &egui::Context) {
        let Some(i) = self.selected_mask() else { return };
        let img = self.last_img_rect;
        if self.picking_hue {
            self.picking_hue = false;
            if let Some(im) = &self.last_image
                && img.contains(o)
            {
                let u = ((o.x - img.left()) / img.width() * im.size[0] as f32) as usize;
                let v = ((o.y - img.top()) / img.height() * im.size[1] as f32) as usize;
                let c = im.pixels[v.min(im.size[1] - 1) * im.size[0] + u.min(im.size[0] - 1)];
                let (hue, sat) = masks::hue_sat([c.r() as f32 / 255.0, c.g() as f32 / 255.0, c.b() as f32 / 255.0]);
                let m = &mut self.params.masks[i];
                if sat > 0.02 {
                    m.hue = hue;
                }
                m.refine = Refine::Color;
                self.overlay_hold = true;
            }
            return;
        }
        if matches!(self.params.masks[i].shape, Shape::Brush { .. }) {
            self.mask_begin(o, ctx);
            self.mask_drag = None;
        }
        if img.contains(o) {
            // Alt flips between adding and removing
            let add = !(self.seed_remove ^ ctx.input(|inp| inp.modifiers.alt));
            let map = self.mask_map(img);
            let hit = seed_at(&self.params.masks[i].shape, &map, o);
            if let Shape::Object { seeds, .. } = &mut self.params.masks[i].shape {
                // clicking an existing point takes it away again
                match hit {
                    Some(h) => {
                        seeds.remove(h);
                    }
                    None => seeds.push(Seed { p: map.s2n(o), add }),
                }
                self.overlay_hold = true;
            }
        }
    }

    /// Right-click: remove the object-selection point under the pointer.
    fn mask_secondary_click(&mut self, o: Pos2) {
        let Some(i) = self.selected_mask() else { return };
        let map = self.mask_map(self.last_img_rect);
        if let Some(h) = seed_at(&self.params.masks[i].shape, &map, o)
            && let Shape::Object { seeds, .. } = &mut self.params.masks[i].shape
        {
            seeds.remove(h);
            self.overlay_hold = true;
        }
    }

    /// Handles for the selected mask, and the brush cursor.
    fn mask_overlay(&mut self, ui: &mut Ui, resp: &egui::Response, clip: Rect, img: Rect) {
        let ctx = ui.ctx().clone();
        let Some(i) = self.selected_mask() else { return };
        let map = self.mask_map(img);

        if let Some(d) = self.mask_drag.clone() {
            if let Some(p) = ctx.input(|inp| inp.pointer.latest_pos()) {
                let m = &mut self.params.masks[i];
                match d {
                    MaskDrag::Paint => {
                        if let Shape::Brush { strokes } = &mut m.shape
                            && let Some(st) = strokes.last_mut()
                        {
                            let last = map.n2s(*st.pts.last().unwrap_or(&[0.0, 0.0]));
                            if last.distance(p) > 2.0 {
                                st.pts.push(map.s2n(p));
                            }
                        }
                    }
                    MaskDrag::Handle { id, offset, origin, start } => {
                        m.shape = drag_handle(&start, id, p + offset, p - origin, &map);
                    }
                }
            }
            if !resp.dragged() || resp.drag_stopped() {
                self.mask_drag = None;
            }
        }

        let painter = ui.painter_at(clip);
        // only while the canvas itself is under the pointer, not a sheet or menu above it
        let over_canvas = resp.hovered() || resp.dragged();
        let hover = ctx.input(|inp| inp.pointer.hover_pos()).filter(|p| over_canvas && clip.contains(*p));
        if self.picking_hue {
            if hover.is_some() {
                ctx.set_cursor_icon(egui::CursorIcon::Crosshair);
            }
            return;
        }
        let m = &self.params.masks[i];
        let white = Color32::WHITE;
        let shadow = Color32::from_black_alpha(110);
        let line = |pts: Vec<Pos2>, w: f32, a: u8, closed: bool| {
            let mk = |pts: Vec<Pos2>, st: Stroke| if closed { egui::Shape::closed_line(pts, st) } else { egui::Shape::line(pts, st) };
            painter.add(mk(pts.clone(), Stroke::new(w + 1.5, Color32::from_black_alpha(a / 3))));
            painter.add(mk(pts, Stroke::new(w, Color32::from_white_alpha(a))));
        };
        match &m.shape {
            Shape::Linear { a, b } => {
                let (a, b) = (map.n2s(*a), map.n2s(*b));
                let d = (b - a).normalized();
                let n = vec2(-d.y, d.x) * 6000.0;
                let ip = ui.painter_at(img);
                for (p, w, al) in [(a, 1.5, 230u8), (b, 1.0, 150), (a + (b - a) * 0.5, 1.0, 70)] {
                    ip.line_segment([p - n, p + n], Stroke::new(w + 1.5, Color32::from_black_alpha(al / 3)));
                    ip.line_segment([p - n, p + n], Stroke::new(w, Color32::from_white_alpha(al)));
                }
                ip.line_segment([a, b], Stroke::new(1.0, Color32::from_white_alpha(90)));
            }
            Shape::Radial { c, rx, ry, angle, feather } => {
                let cs = map.n2s(*c);
                let l = map.long();
                let ellipse = |s: f32| -> Vec<Pos2> {
                    (0..96)
                        .map(|k| {
                            let t = k as f32 / 96.0 * std::f32::consts::TAU;
                            let v = vec2(rx * s * t.cos(), ry * s * t.sin()) * l;
                            cs + vec2(v.x * angle.cos() - v.y * angle.sin(), v.x * angle.sin() + v.y * angle.cos())
                        })
                        .collect()
                };
                line(ellipse(1.0), 1.5, 230, true);
                line(ellipse(1.0 - feather.clamp(0.01, 1.0)), 1.0, 110, true);
            }
            Shape::Brush { .. } => {
                if let Some(h) = hover.filter(|h| img.contains(*h)) {
                    let r = brush_radius(self.brush_size) * map.long();
                    let erase = self.brush_erase ^ ctx.input(|inp| inp.modifiers.alt);
                    painter.circle_stroke(h, r, Stroke::new(2.5, Color32::from_black_alpha(70)));
                    painter.circle_stroke(h, r, Stroke::new(1.2, white));
                    painter.circle_stroke(h, r * (1.0 - self.brush_feather), Stroke::new(1.0, Color32::from_white_alpha(90)));
                    // minus sign while erasing
                    let sign = if erase { "−" } else { "+" };
                    painter.text(h, Align2::CENTER_CENTER, sign, k::font(12.0), white);
                    if !space_or_zoom_pan(&ctx) {
                        ctx.set_cursor_icon(egui::CursorIcon::None);
                    }
                }
            }
            Shape::Everything => {}
            Shape::Object { seeds, .. } => {
                let under = hover.and_then(|h| seed_at(&m.shape, &map, h));
                for (si, sd) in seeds.iter().enumerate() {
                    let p = map.n2s(sd.p);
                    // the point under the pointer shows that a click removes it
                    let hot = under == Some(si);
                    let r = if hot { 9.0 } else { 7.0 };
                    painter.circle_filled(p + vec2(0.0, 1.0), r + 1.0, shadow);
                    let fill = if hot { Color32::from_rgb(60, 60, 64) } else if sd.add { k::ACCENT } else { Color32::from_rgb(255, 69, 58) };
                    painter.circle_filled(p, r, fill);
                    painter.circle_stroke(p, r, Stroke::new(1.5, white));
                    let glyph = if hot { "×" } else if sd.add { "+" } else { "−" };
                    painter.text(p, Align2::CENTER_CENTER, glyph, k::font_semibold(if hot { 13.0 } else { 11.0 }), white);
                }
                if let Some(h) = hover.filter(|h| img.contains(*h))
                    && !space_or_zoom_pan(&ctx)
                {
                    if under.is_some() {
                        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                    } else {
                        ctx.set_cursor_icon(egui::CursorIcon::Crosshair);
                        // a small + or − next to the crosshair shows what a click places
                        let add = !(self.seed_remove ^ ctx.input(|inp| inp.modifiers.alt));
                        let tag = h + vec2(14.0, 14.0);
                        painter.circle_filled(tag, 7.0, if add { k::ACCENT } else { Color32::from_rgb(255, 69, 58) });
                        painter.text(tag, Align2::CENTER_CENTER, if add { "+" } else { "−" }, k::font_semibold(11.0), white);
                    }
                }
            }
        }

        let active = match &self.mask_drag {
            Some(MaskDrag::Handle { id, .. }) => Some(*id),
            _ => None,
        };
        let hs = mask_handles(&m.shape, &map);
        let hovered = hover.and_then(|h| hs.iter().filter(|(_, p)| p.distance(h) < 14.0).min_by(|a, b| a.1.distance(h).total_cmp(&b.1.distance(h))).map(|x| x.0));
        for (id, p) in hs {
            let pin = id == 2 || id == 10;
            let big = active == Some(id) || hovered == Some(id);
            let r = if pin { 7.0 } else { 5.0 } + if big { 1.5 } else { 0.0 };
            painter.circle_filled(p + vec2(0.0, 1.0), r + 1.5, shadow);
            if pin {
                painter.circle_filled(p, r, k::ACCENT);
                painter.circle_stroke(p, r, Stroke::new(2.0, white));
            } else {
                painter.circle_filled(p, r, white);
            }
        }
        if active.is_some() {
            ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
        } else if hovered.is_some() {
            ctx.set_cursor_icon(egui::CursorIcon::Grab);
        }
    }

    // --- clone tool ------------------------------------------------------------

    /// Ctrl or Alt (or the sidebar button) turns a click into choosing the source.
    fn clone_wants_source(&self, ctx: &egui::Context) -> bool {
        self.clone_pick_source || ctx.input(|i| i.modifiers.command || i.modifiers.alt)
    }

    /// The photo's size (any resolution will do: strokes are normalised).
    fn photo_dims(&self) -> (f32, f32) {
        self.doc.as_ref().map(|d| (d.preview.w as f32, d.preview.h as f32)).unwrap_or((1.0, 1.0))
    }

    /// A frame point → the same spot on the photo, where clone strokes live.
    fn to_photo(&self, n: [f32; 2]) -> [f32; 2] {
        let (w, h) = self.photo_dims();
        pipeline::frame_to_photo(&self.params, w, h, n)
    }

    fn to_frame(&self, n: [f32; 2]) -> [f32; 2] {
        let (w, h) = self.photo_dims();
        pipeline::photo_to_frame(&self.params, w, h, n)
    }

    fn clone_set_source(&mut self, o: Pos2) {
        let map = self.mask_map(self.last_img_rect);
        self.clone_source = Some(map.s2n(o));
        self.clone_offset = None;
        self.clone_pick_source = false;
    }

    /// Start a stroke at `o` (or choose the source).
    fn clone_begin(&mut self, o: Pos2, ctx: &egui::Context) {
        if !self.last_img_rect.contains(o) {
            return;
        }
        if self.clone_wants_source(ctx) {
            self.clone_set_source(o);
            return;
        }
        let Some(src) = self.clone_source else {
            self.toast = Some(("Ctrl+click the spot to copy from first".into(), None, Instant::now()));
            return;
        };
        let map = self.mask_map(self.last_img_rect);
        // strokes are kept on the photo itself, so they turn and straighten with it
        let at = self.to_photo(map.s2n(o));
        let src = self.to_photo(src);
        // the first stroke fixes the distance between brush and source; later
        // strokes keep it, so the source travels with the brush
        let offset = *self.clone_offset.get_or_insert([src[0] - at[0], src[1] - at[1]]);
        let (w, h) = self.photo_dims();
        self.params.retouch.push(CloneStroke {
            pts: vec![at],
            radius: brush_radius(self.clone_size) * pipeline::frame_to_photo_len(&self.params, w, h),
            feather: self.clone_feather,
            opacity: self.clone_opacity,
            offset,
            photo: true,
        });
        self.clone_painting = true;
        self.clone_live_start(ctx, at, offset);
    }

    /// The stroke is done: its live preview stays until the render with it shows.
    fn clone_end(&mut self) {
        self.clone_painting = false;
        if let Some(l) = &mut self.clone_live
            && l.until.is_none()
        {
            // `send_preview` sends it next, as the next generation
            l.until = Some(self.generation + 1);
        }
    }

    /// Texture pixels of a photo point, on the preview shown now.
    fn clone_tex_px(&self, at: [f32; 2], size: [usize; 2]) -> [f32; 2] {
        let n = self.to_frame(at);
        let c = self.params.crop;
        [(n[0] - c[0]) / (c[2] - c[0]) * size[0] as f32, (n[1] - c[1]) / (c[3] - c[1]) * size[1] as f32]
    }

    /// Set up the live preview of a stroke starting at `at` (a photo point).
    fn clone_live_start(&mut self, ctx: &egui::Context, at: [f32; 2], offset: [f32; 2]) {
        let Some(shown) = self.last_image.clone() else { return };
        let size = shown.size;
        let c = self.params.crop;
        let long = (size[0] as f32 / (c[2] - c[0])).max(size[1] as f32 / (c[3] - c[1]));
        let r = (brush_radius(self.clone_size) * long).max(0.5);
        let p = self.clone_tex_px(at, size);
        let q = self.clone_tex_px([at[0] + offset[0], at[1] + offset[1]], size);
        let opts = tex_options(self.tex_true_px, self.prefs.pixel_view);
        let mut live = match self.clone_live.take() {
            // the last stroke hasn't rendered yet: paint over it, copying
            // from the picture with it, as the render will
            Some(mut l) if l.until.is_some_and(|g| self.shown_gen < g) && l.base.size == size => {
                l.bake();
                l
            }
            Some(mut l) if l.base.size == size => {
                l.clear(&shown, opts);
                l
            }
            _ => CloneLive::new(ctx, &shown, opts),
        };
        live.r = r;
        live.hard = r * (1.0 - self.clone_feather.clamp(0.0, 1.0));
        live.flow = self.clone_opacity.clamp(0.0, 1.0);
        live.d = [q[0] - p[0], q[1] - p[1]];
        live.carry = 0.0;
        live.until = None;
        self.clone_live = Some(live);
        if let Some(l) = &mut self.clone_live {
            l.dab_to(p, opts, true);
        }
    }

    /// A click without a drag: a single dab, or choosing the source.
    fn clone_click(&mut self, o: Pos2, ctx: &egui::Context) {
        if self.clone_wants_source(ctx) {
            if self.last_img_rect.contains(o) {
                self.clone_set_source(o);
            }
            return;
        }
        self.clone_begin(o, ctx);
        self.clone_end();
    }

    /// Extends the stroke being painted, and draws the brush and source circles.
    fn clone_overlay(&mut self, ui: &mut Ui, resp: &egui::Response, clip: Rect, img: Rect) {
        let ctx = ui.ctx().clone();
        let map = self.mask_map(img);
        if self.clone_painting {
            if let Some(p) = ctx.input(|i| i.pointer.latest_pos())
                && let Some(last) = self.params.retouch.last().and_then(|st| st.pts.last().copied())
                && map.n2s(self.to_frame(last)).distance(p) > 2.0
            {
                let n = self.to_photo(map.s2n(p));
                if let Some(st) = self.params.retouch.last_mut() {
                    st.pts.push(n);
                }
                let opts = tex_options(self.tex_true_px, self.prefs.pixel_view);
                if let Some(size) = self.clone_live.as_ref().map(|l| l.base.size) {
                    let at = self.clone_tex_px(n, size);
                    if let Some(l) = &mut self.clone_live {
                        l.dab_to(at, opts, false);
                    }
                }
            }
            if !resp.dragged() || resp.drag_stopped() {
                self.clone_end();
            }
        }
        // the stroke, until the render with it is up
        if let Some(l) = &self.clone_live {
            if self.clone_painting || l.until.is_some_and(|g| self.shown_gen < g) {
                let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
                ui.painter_at(clip).image(l.tex.id(), img, uv, Color32::WHITE);
            }
        }

        let painter = ui.painter_at(clip);
        let white = Color32::WHITE;
        let ring = |c: Pos2, r: f32, col: Color32| {
            painter.circle_stroke(c, r, Stroke::new(2.5, Color32::from_black_alpha(80)));
            painter.circle_stroke(c, r, Stroke::new(1.2, col));
        };
        let cross = |c: Pos2, col: Color32| {
            for d in [vec2(6.0, 0.0), vec2(0.0, 6.0)] {
                painter.line_segment([c - d, c + d], Stroke::new(2.5, Color32::from_black_alpha(80)));
                painter.line_segment([c - d, c + d], Stroke::new(1.2, col));
            }
        };
        let source_col = Color32::from_rgb(48, 209, 88);
        let r = brush_radius(self.clone_size) * map.long();
        let hover = ctx.input(|i| i.pointer.hover_pos()).filter(|p| clip.contains(*p) && img.contains(*p));

        // the source: where the brush copies from right now
        let source_at = |h: Option<Pos2>| -> Option<Pos2> {
            match (self.clone_offset, h, self.clone_source) {
                (Some(off), Some(h), _) => {
                    let at = self.to_photo(map.s2n(h));
                    Some(map.n2s(self.to_frame([at[0] + off[0], at[1] + off[1]])))
                }
                (None, _, Some(s)) => Some(map.n2s(s)),
                _ => None,
            }
        };
        let picking = self.clone_wants_source(&ctx);
        if let Some(s) = source_at(hover).filter(|_| !picking) {
            ring(s, r, source_col);
            cross(s, source_col);
        }
        if let Some(h) = hover {
            if space_or_zoom_pan(&ctx) {
                return;
            }
            if picking {
                ctx.set_cursor_icon(egui::CursorIcon::Crosshair);
                ring(h, r, source_col);
                painter.text(h + vec2(0.0, r + 12.0), Align2::CENTER_CENTER, "Copy from here", k::font(11.0), white);
            } else {
                ctx.set_cursor_icon(egui::CursorIcon::None);
                ring(h, r, white);
                ring(h, r * (1.0 - self.clone_feather), Color32::from_white_alpha(90));
                if self.clone_source.is_none() {
                    painter.text(h + vec2(0.0, r + 12.0), Align2::CENTER_CENTER, "Ctrl+click to choose a source", k::font(11.0), white);
                }
            }
        }
    }

    /// Floating capsule: hold-to-compare, zoom level, fit.
    fn canvas_hud(&mut self, ui: &mut Ui, rect: Rect, fit: f32, zoom: f32) {
        let ctx = ui.ctx().clone();
        let w = 236.0;
        let hud = Rect::from_center_size(pos2(rect.center().x, rect.bottom() - 34.0), vec2(w, 36.0));
        let painter = ui.painter_at(rect);
        // translucent material with a bright top edge
        if !crate::glass::surface(&painter, hud, 18.0, crate::glass::Surface::Hud, 1.0) {
            painter.rect_filled(hud.translate(vec2(0.0, 4.0)).expand(2.0), CornerRadius::same(20), Color32::from_black_alpha(60));
            painter.rect_filled(hud, CornerRadius::same(18), Color32::from_rgba_unmultiplied(38, 38, 42, 225));
            k::stroke_rect(ui, hud, 18, Color32::from_white_alpha(16));
        }

        let third = w / 3.0;
        // 1. Compare (press and hold)
        let r1 = Rect::from_min_size(hud.min, vec2(third, hud.height()));
        let c = ui.interact(r1, Id::unique("hud_compare"), Sense::click_and_drag());
        let held = c.is_pointer_button_down_on();
        ctx.data_mut(|d| d.insert_temp(Id::unique("compare_btn"), held));
        painter.text(
            r1.center(),
            Align2::CENTER_CENTER,
            "Compare",
            k::font(12.0),
            if held { k::ACCENT } else { k::LABEL },
        );
        c.on_hover_text("Hold to see the original  ( \\ )");

        // 2. zoom %
        let r2 = Rect::from_min_size(hud.min + vec2(third, 0.0), vec2(third, hud.height()));
        let ppp = ctx.pixels_per_point();
        let full_w = self.doc.as_ref().map(|d| d.full.width() as f32).unwrap_or(1.0);
        let prev_w = self.doc.as_ref().map(|d| d.preview.w as f32).unwrap_or(1.0);
        let pct = fit * zoom * ppp * prev_w / full_w * 100.0;
        painter.text(r2.center(), Align2::CENTER_CENTER, format!("{pct:.0}%"), k::font_mono(12.0), k::LABEL2);

        // 3. Fit
        let r3 = Rect::from_min_size(hud.min + vec2(2.0 * third, 0.0), vec2(third, hud.height()));
        let f = ui.interact(r3, Id::unique("hud_fit"), Sense::click());
        let col = if f.is_pointer_button_down_on() { k::LABEL3 } else if self.view.zoom > 1.0 { k::LABEL } else { k::LABEL3 };
        painter.text(r3.center(), Align2::CENTER_CENTER, "Fit", k::font(12.0), col);
        if f.clicked() {
            self.view.zoom = 1.0;
            self.view.pan = Vec2::ZERO;
        }
        for x in [hud.left() + third, hud.left() + 2.0 * third] {
            painter.line_segment([pos2(x, hud.top() + 10.0), pos2(x, hud.bottom() - 10.0)], Stroke::new(1.0, Color32::from_white_alpha(20)));
        }
    }

    /// Playback controls above the HUD for an animated GIF / WebP / PNG.
    fn frame_bar(&mut self, ui: &mut Ui, rect: Rect) {
        let ctx = ui.ctx().clone();
        let Some((frame, n)) = self.doc.as_ref().and_then(|d| d.anim.as_ref().map(|a| (d.frame, a.len()))) else { return };
        let w = 340.0;
        let bar = Rect::from_center_size(pos2(rect.center().x, rect.bottom() - 80.0), vec2(w, 34.0));
        let painter = ui.painter_at(rect);
        if !crate::glass::surface(&painter, bar, 17.0, crate::glass::Surface::Hud, 1.0) {
            painter.rect_filled(bar, CornerRadius::same(17), Color32::from_rgba_unmultiplied(38, 38, 42, 225));
            k::stroke_rect(ui, bar, 17, Color32::from_white_alpha(16));
        }
        let btn = |ui: &mut Ui, r: Rect, id: &str, label: &str, tip: &str| {
            let resp = ui.interact(r, Id::unique(id), Sense::click());
            let col = if resp.is_pointer_button_down_on() { k::LABEL3 } else if resp.hovered() { k::LABEL } else { k::LABEL2 };
            ui.painter().text(r.center(), Align2::CENTER_CENTER, label, k::font_semibold(12.0), col);
            resp.on_hover_text(tip).clicked()
        };
        let r_prev = Rect::from_min_size(bar.min + vec2(8.0, 0.0), vec2(30.0, bar.height()));
        let r_play = Rect::from_min_size(bar.min + vec2(38.0, 0.0), vec2(46.0, bar.height()));
        let r_next = Rect::from_min_size(bar.min + vec2(84.0, 0.0), vec2(30.0, bar.height()));
        if btn(ui, r_prev, "anim_prev", "‹", "Previous frame") {
            self.playing = false;
            self.goto_frame(frame + n - 1, &ctx);
        }
        if btn(ui, r_play, "anim_play", if self.playing { "Pause" } else { "Play" }, "Play or pause the animation") {
            self.playing = !self.playing;
            self.frame_shown_at = Instant::now();
        }
        if btn(ui, r_next, "anim_next", "›", "Next frame") {
            self.playing = false;
            self.goto_frame(frame + 1, &ctx);
        }
        // scrubber: one notch per frame
        let track = Rect::from_min_max(pos2(bar.left() + 124.0, bar.center().y - 2.0), pos2(bar.right() - 70.0, bar.center().y + 2.0));
        let hit = ui.interact(track.expand2(vec2(6.0, 12.0)), Id::unique("anim_scrub"), Sense::click_and_drag());
        if (hit.dragged() || hit.clicked())
            && let Some(p) = hit.interact_pointer_pos()
        {
            let t = ((p.x - track.left()) / track.width()).clamp(0.0, 1.0);
            self.playing = false;
            self.goto_frame((t * (n - 1) as f32).round() as usize, &ctx);
        }
        painter.rect_filled(track, CornerRadius::same(2), k::FILL);
        let x = track.left() + track.width() * frame as f32 / (n - 1).max(1) as f32;
        painter.rect_filled(Rect::from_min_max(track.min, pos2(x, track.max.y)), CornerRadius::same(2), Color32::from_gray(200));
        painter.circle_filled(pos2(x, track.center().y), if hit.hovered() || hit.dragged() { 6.5 } else { 5.5 }, Color32::WHITE);
        painter.text(pos2(bar.right() - 14.0, bar.center().y), Align2::RIGHT_CENTER, format!("{} / {n}", frame + 1), k::font_mono(11.5), k::LABEL2);
    }

    /// "A new version is available" and the progress of installing it.
    fn update_banner(&mut self, ui: &mut Ui, rect: Rect) {
        let ctx = ui.ctx().clone();
        if self.update_hidden {
            return;
        }
        let (title, detail): (String, String) = match &self.update {
            Upd::Available(r) => (format!("Still {} is available", r.version), format!("You have {}.", crate::update::CURRENT)),
            Upd::Downloading(r, f) => (format!("Downloading Still {}…", r.version), format!("{:.0}%", f * 100.0)),
            Upd::Ready(r, _) => (format!("Still {} is installed", r.version), "Restart to start using it.".into()),
            Upd::Failed(e) => ("Update didn't work".into(), e.clone()),
            _ => return,
        };
        let w = 330.0;
        let card = Rect::from_min_size(pos2(rect.left() + 16.0, rect.top() + 16.0), vec2(w, 92.0));
        let painter = ui.painter_at(rect);
        if !crate::glass::surface(&painter, card, 20.0, crate::glass::Surface::Card, 1.0) {
            painter.rect_filled(card.translate(vec2(0.0, 4.0)).expand(2.0), CornerRadius::same(16), Color32::from_black_alpha(60));
            painter.rect_filled(card, CornerRadius::same(14), Color32::from_rgba_unmultiplied(44, 44, 48, 240));
            k::stroke_rect(ui, card, 14, Color32::from_white_alpha(18));
        }
        painter.text(card.min + vec2(16.0, 20.0), Align2::LEFT_CENTER, title, k::font_semibold(13.0), k::LABEL);
        painter.text(card.min + vec2(16.0, 40.0), Align2::LEFT_CENTER, detail, k::font(12.0), k::LABEL2);
        let row = Rect::from_min_max(pos2(card.left() + 12.0, card.bottom() - 38.0), pos2(card.right() - 12.0, card.bottom() - 8.0));
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(row).layout(egui::Layout::left_to_right(egui::Align::Center)));
        child.spacing_mut().item_spacing.x = 4.0;
        match self.update.clone() {
            Upd::Available(rel) => {
                let can = crate::update::can_self_update() && rel.asset.is_some();
                if k::button(&mut child, if can { "Install" } else { "Download" }, Btn::Primary, true)
                    .on_hover_text(if can { "Download and install it; it starts on the next launch" } else { "Open the release page" })
                    .clicked()
                {
                    self.install_update(rel.clone(), &ctx);
                }
                if k::button(&mut child, "What's New", Btn::Plain, true).clicked() {
                    io::open_url(&rel.page);
                }
                if k::button(&mut child, "Skip", Btn::Plain, true).on_hover_text("Don't remind me about this version").clicked() {
                    self.prefs.skip_version = rel.version.clone();
                    self.update = Upd::Idle;
                    self.persist();
                }
                if k::button(&mut child, "Later", Btn::Plain, true).clicked() {
                    self.update_hidden = true;
                }
            }
            Upd::Downloading(_, f) => {
                let (bar, _) = child.allocate_exact_size(vec2(row.width() - 8.0, 6.0), Sense::hover());
                child.painter().rect_filled(bar, CornerRadius::same(3), k::FILL);
                child.painter().rect_filled(Rect::from_min_size(bar.min, vec2(bar.width() * f, bar.height())), CornerRadius::same(3), k::ACCENT);
            }
            Upd::Ready(_, path) => {
                if k::button(&mut child, "Restart Now", Btn::Primary, true).clicked() {
                    if self.unsaved() {
                        self.toast = Some(("Save your edit first (Ctrl+S), then restart".into(), None, Instant::now()));
                    } else {
                        match crate::update::relaunch(&path) {
                            Ok(()) => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                            Err(e) => self.toast = Some((format!("Couldn't restart: {e}"), None, Instant::now())),
                        }
                    }
                }
                if k::button(&mut child, "Later", Btn::Plain, true).clicked() {
                    self.update_hidden = true;
                }
            }
            Upd::Failed(_) => {
                if k::button(&mut child, "Open Releases", Btn::Secondary, true).on_hover_text("Download it by hand").clicked() {
                    io::open_url(&format!("https://github.com/{}/releases/latest", crate::update::REPO));
                }
                if k::button(&mut child, "Dismiss", Btn::Plain, true).clicked() {
                    self.update = Upd::Idle;
                }
            }
            _ => {}
        }
    }

    /// While changes are hidden with their eye, say so above the HUD, with a
    /// way to bring them all back.
    fn hidden_pill(&mut self, ui: &mut Ui, rect: Rect) {
        let n = self.hidden.len();
        if n == 0 {
            return;
        }
        let text = if n == 1 { "1 change hidden".to_string() } else { format!("{n} changes hidden") };
        let g = ui.painter().layout_no_wrap(text, k::font(12.0), k::LABEL);
        let link = ui.painter().layout_no_wrap("Show All".into(), k::font_semibold(12.0), k::ACCENT);
        let w = g.size().x + link.size().x + 44.0;
        // above the animation bar when there is one
        let y = if self.doc.as_ref().is_some_and(|d| d.anim.is_some()) { 124.0 } else { 82.0 };
        let pill = Rect::from_center_size(pos2(rect.center().x, rect.bottom() - y), vec2(w, 30.0));
        let painter = ui.painter_at(rect);
        if !crate::glass::surface(&painter, pill, 15.0, crate::glass::Surface::Hud, 1.0) {
            painter.rect_filled(pill, CornerRadius::same(15), Color32::from_rgba_unmultiplied(38, 38, 42, 225));
            k::stroke_rect(ui, pill, 15, k::ACCENT.gamma_multiply(0.45));
        }
        painter.galley(pos2(pill.left() + 14.0, pill.center().y - g.size().y / 2.0), g, k::LABEL);
        let lr = Rect::from_min_max(pos2(pill.right() - link.size().x - 18.0, pill.top()), pill.max);
        let resp = ui.interact(lr, Id::unique("hidden_show_all"), Sense::click());
        let col = if resp.is_pointer_button_down_on() { k::ACCENT.gamma_multiply(0.6) } else { k::ACCENT };
        painter.galley(pos2(lr.left() + 4.0, pill.center().y - link.size().y / 2.0), link, col);
        if resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        if resp.on_hover_text("Turn every eye back on").clicked() {
            self.hidden.clear();
        }
    }

    fn empty_state(&mut self, ui: &mut Ui, rect: Rect, hovering: bool) {
        let ctx = ui.ctx().clone();
        let painter = ui.painter_at(rect);
        let c = rect.center();
        if let Some(name) = &self.loading {
            painter.text(c, Align2::CENTER_CENTER, format!("Opening {name}…"), k::font(14.0), k::LABEL2);
            return;
        }
        let recent: Vec<PathBuf> = self.recent.iter().filter(|p| p.exists()).take(6).cloned().collect();
        // with a Recent list below, the card moves up to make room
        let list_h = if recent.is_empty() { 0.0 } else { 34.0 + recent.len() as f32 * 34.0 };
        let c = c - vec2(0.0, list_h / 2.0);
        let lift = k::spring(&ctx, Id::unique("drop_lift"), if hovering { 1.0 } else { 0.0 }, 1.0, 0.3);
        let card = Rect::from_center_size(c, vec2(380.0, 290.0) * (1.0 + lift * 0.03));
        let logo = self
            .logo
            .get_or_insert_with(|| {
                let img = image::load_from_memory(include_bytes!("../assets/icon-256.png")).map(|i| i.to_rgba8()).unwrap_or_default();
                let ci = egui::ColorImage::from_rgba_unmultiplied([img.width() as usize, img.height() as usize], img.as_raw());
                ctx.load_texture("logo", ci, egui::TextureOptions::LINEAR)
            })
            .id();
        painter.image(logo, Rect::from_center_size(c + vec2(0.0, -94.0), vec2(76.0, 76.0)), Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
        painter.rect_stroke(
            card,
            CornerRadius::same(20),
            Stroke::new(1.5, k::lerp_color(Color32::from_white_alpha(22), k::ACCENT, lift)),
            egui::StrokeKind::Inside,
        );
        painter.text(c + vec2(0.0, -28.0), Align2::CENTER_CENTER, "Still", k::font_semibold(30.0), k::LABEL);
        painter.text(
            c + vec2(0.0, 6.0),
            Align2::CENTER_CENTER,
            if hovering { "Release to open" } else { "Drop a photo here, or open one to begin." },
            k::font(13.0),
            k::LABEL2,
        );
        let btn_rect = Rect::from_center_size(c + vec2(0.0, 50.0), vec2(140.0, 30.0));
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(btn_rect).layout(egui::Layout::top_down(egui::Align::Center)));
        if k::button(&mut child, "Open Photo…", Btn::Primary, true).clicked() {
            self.pick_file(&ctx);
        }
        painter.text(
            c + vec2(0.0, 100.0),
            Align2::CENTER_CENTER,
            "RAW · JPEG · PNG · TIFF · WebP · GIF · EXR",
            k::font(11.0),
            k::LABEL3,
        );
        if !recent.is_empty() {
            self.recent_list(ui, &recent, pos2(c.x, card.bottom() + 18.0));
        }
        self.toast_view(ui, rect);
    }

    /// Recently opened files under the start card; click to open again.
    fn recent_list(&mut self, ui: &mut Ui, recent: &[PathBuf], top: Pos2) {
        let ctx = ui.ctx().clone();
        let w = 380.0;
        let painter = ui.painter().clone();
        let head = Rect::from_min_size(pos2(top.x - w / 2.0, top.y), vec2(w, 26.0));
        painter.text(pos2(head.left() + 12.0, head.center().y), Align2::LEFT_CENTER, "RECENT", k::font_semibold(11.0), k::LABEL3);
        let clear_r = Rect::from_min_max(pos2(head.right() - 60.0, head.top()), head.max);
        let clear = ui.interact(clear_r, Id::unique("recent_clear"), Sense::click());
        painter.text(pos2(head.right() - 12.0, head.center().y), Align2::RIGHT_CENTER, "Clear", k::font(11.0), if clear.hovered() { k::LABEL } else { k::LABEL3 });
        let mut open = None;
        let mut forget = None;
        for (n, p) in recent.iter().enumerate() {
            let r = Rect::from_min_size(pos2(head.left(), head.bottom() + 4.0 + n as f32 * 34.0), vec2(w, 32.0));
            let resp = ui.interact(r, Id::unique("recent_row").with(n), Sense::click());
            let bg = if resp.is_pointer_button_down_on() { k::FILL_HI } else if resp.hovered() { k::FILL } else { Color32::TRANSPARENT };
            painter.rect_filled(r, CornerRadius::same(8), bg);
            let name = p.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
            let dir = p.parent().map(|d| d.to_string_lossy().to_string()).unwrap_or_default();
            let kind = if io::is_project_file(p) { "Project" } else { "Photo" };
            let tag = painter.layout_no_wrap(kind.to_string(), k::font(11.0), k::LABEL3);
            let tag_x = r.right() - 12.0 - tag.size().x;
            painter.galley(pos2(tag_x, r.center().y - tag.size().y / 2.0), tag, k::LABEL3);
            let name_g = elided(ui, &name, k::font(13.0), k::LABEL, (tag_x - r.left() - 24.0) * 0.6);
            let name_w = name_g.size().x;
            painter.galley(pos2(r.left() + 12.0, r.center().y - name_g.size().y / 2.0), name_g, k::LABEL);
            let dir_g = elided(ui, &dir, k::font(11.0), k::LABEL3, tag_x - r.left() - 32.0 - name_w);
            painter.galley(pos2(r.left() + 20.0 + name_w, r.center().y - dir_g.size().y / 2.0), dir_g, k::LABEL3);
            let resp = resp.on_hover_text(p.to_string_lossy());
            if resp.clicked() {
                open = Some(p.clone());
            }
            resp.context_menu(|ui| {
                if ui.button("Remove from Recent").clicked() {
                    forget = Some(p.clone());
                }
            });
        }
        if let Some(p) = open {
            self.open_path(p, &ctx);
        }
        if let Some(p) = forget {
            self.recent.retain(|r| *r != p);
            self.persist();
        }
        if clear.clicked() {
            self.recent.clear();
            self.persist();
        }
    }

    fn drop_hint(&self, ui: &Ui, rect: Rect) {
        let r = rect.shrink(14.0);
        ui.painter().rect_filled(r, CornerRadius::same(16), k::ACCENT.gamma_multiply(0.08));
        ui.painter().rect_stroke(r, CornerRadius::same(16), Stroke::new(2.0, k::ACCENT), egui::StrokeKind::Inside);
        let project = ui.ctx().input(|i| i.raw.hovered_files.iter().any(|f| f.path.as_deref().map(io::is_project_file).unwrap_or(false)));
        let (title, sub) = if project {
            ("Drop to open the project", "")
        } else {
            ("Drop to add as a layer", "To edit a different photo instead, use Open (Ctrl+O).")
        };
        ui.painter().text(r.center() - vec2(0.0, 9.0), Align2::CENTER_CENTER, title, k::font_semibold(15.0), k::LABEL);
        ui.painter().text(r.center() + vec2(0.0, 13.0), Align2::CENTER_CENTER, sub, k::font(12.0), k::LABEL2);
    }

    fn toast_view(&mut self, ui: &mut Ui, rect: Rect) {
        let ctx = ui.ctx().clone();
        let Some((text, dir, at)) = self.toast.clone() else { return };
        let age = at.elapsed().as_secs_f32();
        let visible = age < 4.0;
        let t = k::spring(&ctx, Id::unique("toast"), if visible { 1.0 } else { 0.0 }, 1.0, 0.35);
        if !visible && t < 0.01 {
            self.toast = None;
            return;
        }
        ctx.request_repaint_after(std::time::Duration::from_millis(250));
        let galley = ui.painter().layout_no_wrap(text.clone(), k::font(13.0), k::LABEL);
        let extra = if dir.is_some() { 64.0 } else { 0.0 };
        let size = vec2(galley.size().x + 36.0 + extra, 38.0);
        // emerges from the top edge and returns the same way
        let center = pos2(rect.center().x, rect.top() + 34.0 - (1.0 - t) * 16.0);
        let r = Rect::from_center_size(center, size);
        let painter = ui.painter_at(rect);
        let a = (t * 255.0) as u8;
        if !crate::glass::surface(&painter, r, 19.0, crate::glass::Surface::Hud, t) {
            painter.rect_filled(r, CornerRadius::same(19), Color32::from_rgba_unmultiplied(44, 44, 48, (235.0 * t) as u8));
        }
        painter.galley(pos2(r.left() + 18.0, r.center().y - galley.size().y / 2.0), galley, Color32::from_white_alpha(a));
        if let Some(d) = dir {
            let lr = Rect::from_min_max(pos2(r.right() - extra - 6.0, r.top()), r.max);
            let resp = ui.interact(lr, Id::unique("toast_reveal"), Sense::click());
            painter.text(lr.center(), Align2::CENTER_CENTER, "Show", k::font_semibold(13.0), k::ACCENT.gamma_multiply(t));
            if resp.clicked() {
                io::reveal(&d);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Sidebar
// ---------------------------------------------------------------------------

/// What a preset keeps of an edit: not its masks, layers or retouching, nor
/// its noise reduction, which belongs to the photo (applying a preset keeps
/// the photo's own).
fn preset_of(p: &Params) -> Params {
    let d = Params::default();
    Params {
        masks: Vec::new(),
        layers: Vec::new(),
        retouch: Vec::new(),
        denoise_luma: d.denoise_luma,
        denoise_detail: d.denoise_detail,
        denoise_color: d.denoise_color,
        ..p.clone()
    }
}

macro_rules! modified {
    ($p:expr, $($f:ident),+) => {{ let d = Params::default(); false $( || $p.$f != d.$f )+ }};
}
macro_rules! reset {
    ($p:expr, $($f:ident),+) => {{ let d = Params::default(); $( $p.$f = d.$f; )+ }};
}

/// Leave the slider `key` (see [`Hider`]) out of `p`. False when there was
/// nothing to leave out, so the key can go.
fn hide_in(p: &mut Params, key: &str) -> bool {
    if let Some((layer, rest)) = key.strip_prefix('#').and_then(|r| r.split_once('.')) {
        let Some(l) = layer.parse::<usize>().ok().and_then(|i| p.layers.get_mut(i)) else { return false };
        return match rest.split_once('.') {
            Some(("adj", f)) => l.adj.reset_field(f),
            Some(("fx", f)) => l.fx.reset_field(f),
            _ => false,
        };
    }
    let Some((mask, rest)) = key.strip_prefix('@').and_then(|r| r.split_once('.')) else {
        return p.reset_field(key);
    };
    let Some(m) = mask.parse::<usize>().ok().and_then(|i| p.masks.get_mut(i)) else { return false };
    match rest.split_once('.') {
        Some(("adj", f)) => m.adj.reset_field(f),
        Some(("fx", f)) => m.fx.reset_field(f),
        _ => false,
    }
}

/// Hands out the eye on each slider: a change whose eye is off is left out
/// of the preview (never the export), to see the photo without it. Keys are
/// field names, "@3.adj.contrast" for mask 3's adjustments and "@3.fx.grain"
/// for its effects, and "#3.adj.contrast" and so on for layer 3's.
struct Hider<'a> {
    keys: &'a mut HashSet<String>,
    prefix: String,
}

impl<'a> Hider<'a> {
    /// `part` is "adj" or "fx": which of a mask's or layer's settings the sliders edit.
    fn new(keys: &'a mut HashSet<String>, target: Target, part: &str) -> Self {
        let prefix = match target {
            Target::Photo => String::new(),
            Target::Mask(i) => format!("@{i}.{part}."),
            Target::Layer(i) => format!("#{i}.{part}."),
        };
        Hider { keys, prefix }
    }

    #[allow(clippy::too_many_arguments)]
    fn slider(&mut self, ui: &mut Ui, field: &str, label: &str, v: &mut f32, range: std::ops::RangeInclusive<f32>, default: f32, fmt: Fmt) {
        let key = format!("{}{field}", self.prefix);
        let mut hidden = self.keys.contains(&key);
        let r = k::slider_ex(ui, label, v, range, default, fmt, Some(&mut hidden));
        // moving it again (or resetting it) brings it back
        if r.changed() || (*v - default).abs() <= 1e-4 {
            hidden = false;
        }
        if hidden {
            self.keys.insert(key);
        } else {
            self.keys.remove(&key);
        }
    }
}

/// A slider with an eye, named after its field.
macro_rules! eye {
    ($h:expr, $ui:expr, $p:ident . $f:ident, $label:expr, $range:expr, $def:expr, $fmt:expr) => {
        $h.slider($ui, stringify!($f), $label, &mut $p.$f, $range, $def, $fmt)
    };
}

/// Run a tab's controls on the whole photo's settings, or on a mask's or layer's own.
fn with_target(
    ui: &mut Ui,
    params: &mut Params,
    target: Target,
    hidden: &mut HashSet<String>,
    clip: &mut Option<u32>,
    f: fn(&mut Ui, &mut Params, &mut Hider, &mut Option<u32>),
) {
    let h = &mut Hider::new(hidden, target, "fx");
    let fx = match target {
        Target::Mask(i) => &mut params.masks[i].fx,
        Target::Layer(i) => &mut params.layers[i].fx,
        Target::Photo => return f(ui, params, h, clip),
    };
    let mut q = fx.params();
    f(ui, &mut q, h, clip);
    *fx = pipeline::MaskFx::read(&q);
}

/// The Adjust tab for the whole photo.
fn adjust_ui(ui: &mut Ui, p: &mut Params, h: &mut Hider) {
    if k::section(ui, "Light", modified!(p, exposure, contrast, highlights, shadows, whites, blacks, fade), |ui| {
        eye!(h, ui, p.exposure, "Exposure", -3.0..=3.0, 0.0, Fmt::Ev);
        eye!(h, ui, p.contrast, "Contrast", -1.0..=1.0, 0.0, Fmt::Signed);
        eye!(h, ui, p.highlights, "Highlights", -1.0..=1.0, 0.0, Fmt::Signed);
        eye!(h, ui, p.shadows, "Shadows", -1.0..=1.0, 0.0, Fmt::Signed);
        eye!(h, ui, p.whites, "Whites", -1.0..=1.0, 0.0, Fmt::Signed);
        eye!(h, ui, p.blacks, "Blacks", -1.0..=1.0, 0.0, Fmt::Signed);
        eye!(h, ui, p.fade, "Fade", 0.0..=1.0, 0.0, Fmt::Amount);
    }) {
        reset!(p, exposure, contrast, highlights, shadows, whites, blacks, fade);
    }

    if k::section(ui, "Color", modified!(p, temperature, tint, saturation, vibrance, mono), |ui| {
        eye!(h, ui, p.temperature, "Temperature", -1.0..=1.0, 0.0, Fmt::Signed);
        eye!(h, ui, p.tint, "Tint", -1.0..=1.0, 0.0, Fmt::Signed);
        eye!(h, ui, p.saturation, "Saturation", -1.0..=1.0, 0.0, Fmt::Signed);
        eye!(h, ui, p.vibrance, "Vibrance", -1.0..=1.0, 0.0, Fmt::Signed);
        k::switch_row(ui, "Black & White", &mut p.mono);
    }) {
        reset!(p, temperature, tint, saturation, vibrance, mono);
    }

    if k::section(ui, "Split Tone", modified!(p, shadow_hue, shadow_tone, highlight_hue, highlight_tone), |ui| {
        hue_strip(ui);
        eye!(h, ui, p.shadow_hue, "Shadow Hue", 0.0..=360.0, 200.0, Fmt::Deg);
        eye!(h, ui, p.shadow_tone, "Shadow Amount", 0.0..=1.0, 0.0, Fmt::Amount);
        eye!(h, ui, p.highlight_hue, "Highlight Hue", 0.0..=360.0, 35.0, Fmt::Deg);
        eye!(h, ui, p.highlight_tone, "Highlight Amount", 0.0..=1.0, 0.0, Fmt::Amount);
    }) {
        reset!(p, shadow_hue, shadow_tone, highlight_hue, highlight_tone);
    }

    if k::section(ui, "Detail", modified!(p, sharpen, softness), |ui| {
        eye!(h, ui, p.sharpen, "Sharpen", 0.0..=1.0, 0.0, Fmt::Amount);
        eye!(h, ui, p.softness, "Soften", 0.0..=1.0, 0.0, Fmt::Amount);
    }) {
        reset!(p, sharpen, softness);
    }
    if k::section(ui, "Noise Reduction", modified!(p, denoise_luma, denoise_detail, denoise_color), |ui| {
        eye!(h, ui, p.denoise_luma, "Luminance", 0.0..=1.0, 0.0, Fmt::Amount);
        // Detail tunes the luminance smoothing: nothing to tune without it
        ui.add_enabled_ui(p.denoise_luma > 0.0, |ui| {
            eye!(h, ui, p.denoise_detail, "Detail", 0.0..=1.0, 0.5, Fmt::Amount);
        });
        eye!(h, ui, p.denoise_color, "Color", 0.0..=1.0, 0.0, Fmt::Amount);
        k::caption(ui, "Measures the photo's own noise. Best judged zoomed in.");
    }) {
        reset!(p, denoise_luma, denoise_detail, denoise_color);
    }
}

/// The Adjust tab for one mask: the same sections, on the mask's own adjustments.
fn local_ui(ui: &mut Ui, a: &mut Local, h: &mut Hider) {
    let d = Local::default();
    macro_rules! lmod {
        ($($f:ident),+) => { false $( || a.$f != d.$f )+ };
    }
    macro_rules! lreset {
        ($($f:ident),+) => { $( a.$f = d.$f; )+ };
    }
    if k::section(ui, "Light", lmod!(exposure, contrast, highlights, shadows, whites, blacks, fade), |ui| {
        eye!(h, ui, a.exposure, "Exposure", -3.0..=3.0, 0.0, Fmt::Ev);
        eye!(h, ui, a.contrast, "Contrast", -1.0..=1.0, 0.0, Fmt::Signed);
        eye!(h, ui, a.highlights, "Highlights", -1.0..=1.0, 0.0, Fmt::Signed);
        eye!(h, ui, a.shadows, "Shadows", -1.0..=1.0, 0.0, Fmt::Signed);
        eye!(h, ui, a.whites, "Whites", -1.0..=1.0, 0.0, Fmt::Signed);
        eye!(h, ui, a.blacks, "Blacks", -1.0..=1.0, 0.0, Fmt::Signed);
        eye!(h, ui, a.fade, "Fade", 0.0..=1.0, 0.0, Fmt::Amount);
    }) {
        lreset!(exposure, contrast, highlights, shadows, whites, blacks, fade);
    }

    if k::section(ui, "Color", lmod!(temperature, tint, saturation, vibrance, mono), |ui| {
        eye!(h, ui, a.temperature, "Temperature", -1.0..=1.0, 0.0, Fmt::Signed);
        eye!(h, ui, a.tint, "Tint", -1.0..=1.0, 0.0, Fmt::Signed);
        eye!(h, ui, a.saturation, "Saturation", -1.0..=1.0, 0.0, Fmt::Signed);
        eye!(h, ui, a.vibrance, "Vibrance", -1.0..=1.0, 0.0, Fmt::Signed);
        k::switch_row(ui, "Black & White", &mut a.mono);
    }) {
        lreset!(temperature, tint, saturation, vibrance, mono);
    }

    if k::section(ui, "Split Tone", lmod!(shadow_hue, shadow_tone, highlight_hue, highlight_tone), |ui| {
        hue_strip(ui);
        eye!(h, ui, a.shadow_hue, "Shadow Hue", 0.0..=360.0, d.shadow_hue, Fmt::Deg);
        eye!(h, ui, a.shadow_tone, "Shadow Amount", 0.0..=1.0, 0.0, Fmt::Amount);
        eye!(h, ui, a.highlight_hue, "Highlight Hue", 0.0..=360.0, d.highlight_hue, Fmt::Deg);
        eye!(h, ui, a.highlight_tone, "Highlight Amount", 0.0..=1.0, 0.0, Fmt::Amount);
    }) {
        lreset!(shadow_hue, shadow_tone, highlight_hue, highlight_tone);
    }

    if k::section(ui, "Color Wash", lmod!(tone, tone_hue), |ui| {
        eye!(h, ui, a.tone, "Color", 0.0..=1.0, 0.0, Fmt::Amount);
        eye!(h, ui, a.tone_hue, "Color Hue", 0.0..=360.0, d.tone_hue, Fmt::Deg);
        hue_strip(ui);
    }) {
        lreset!(tone, tone_hue);
    }

    if k::section(ui, "Detail", lmod!(sharpness), |ui| {
        eye!(h, ui, a.sharpness, "Sharpness", -1.0..=1.0, 0.0, Fmt::Signed);
        k::caption(ui, "Right sharpens, left softens.");
    }) {
        lreset!(sharpness);
    }
}

fn effects_ui(ui: &mut Ui, p: &mut Params, h: &mut Hider, clip: &mut Option<u32>) {
    if k::section(ui, "Optics", modified!(p, bloom, bloom_radius, bloom_threshold, halation, aberration, vignette, vignette_feather), |ui| {
        eye!(h, ui, p.bloom, "Bloom", 0.0..=1.0, 0.0, Fmt::Amount);
        eye!(h, ui, p.bloom_radius, "Bloom Radius", 0.0..=1.0, 0.4, Fmt::Amount);
        eye!(h, ui, p.bloom_threshold, "Glow Threshold", 0.0..=1.0, 0.5, Fmt::Amount);
        eye!(h, ui, p.halation, "Halation", 0.0..=1.0, 0.0, Fmt::Amount);
        eye!(h, ui, p.aberration, "Chromatic Aberration", 0.0..=1.0, 0.0, Fmt::Amount);
        eye!(h, ui, p.vignette, "Vignette", -1.0..=1.0, 0.0, Fmt::Signed);
        eye!(h, ui, p.vignette_feather, "Vignette Feather", 0.0..=1.0, 0.6, Fmt::Amount);
    }) {
        reset!(p, bloom, bloom_radius, bloom_threshold, halation, aberration, vignette, vignette_feather);
    }

    if k::section(ui, "Astigmatism", modified!(p, astig, astig_length, astig_angle, astig_rays), |ui| {
        k::caption(ui, "Bright lights smear into streaks, like night lights seen through an astigmatic eye.");
        ui.add_space(2.0);
        eye!(h, ui, p.astig, "Amount", 0.0..=1.0, 0.0, Fmt::Amount);
        eye!(h, ui, p.astig_length, "Length", 0.0..=1.0, 0.4, Fmt::Amount);
        eye!(h, ui, p.astig_angle, "Angle", 0.0..=180.0, 90.0, Fmt::Deg);
        let mut r = (p.astig_rays.clamp(1, 3) - 1) as usize;
        if k::segmented(ui, "astig_rays", &mut r, &["Streak", "Cross", "Star"]) {
            p.astig_rays = r as u8 + 1;
        }
        ui.add_space(2.0);
        k::caption(ui, "Uses the Glow Threshold above to decide which lights streak.");
        ui.add_space(4.0);
    }) {
        reset!(p, astig, astig_length, astig_angle, astig_rays);
    }

    let main = p.seed;
    if k::section(ui, "Grain", modified!(p, grain, grain_size, grain_color, seed_grain), |ui| {
        eye!(h, ui, p.grain, "Amount", 0.0..=1.0, 0.0, Fmt::Amount);
        eye!(h, ui, p.grain_size, "Size", 0.0..=1.0, 0.35, Fmt::Amount);
        eye!(h, ui, p.grain_color, "Color", 0.0..=1.0, 0.0, Fmt::Amount);
        seed_row(ui, "seed_grain", &mut p.seed_grain, Some(main), clip);
        k::caption(ui, "The seed places the grain and the CCD noise.");
        ui.add_space(4.0);
    }) {
        reset!(p, grain, grain_size, grain_color, seed_grain);
    }

    if k::section(ui, "Sensor", modified!(p, sensor_noise, scanlines, scanline_spacing), |ui| {
        eye!(h, ui, p.sensor_noise, "CCD Noise", 0.0..=1.0, 0.0, Fmt::Amount);
        eye!(h, ui, p.scanlines, "Scanlines", 0.0..=1.0, 0.0, Fmt::Amount);
        eye!(h, ui, p.scanline_spacing, "Line Spacing", 0.0..=1.0, 0.3, Fmt::Amount);
    }) {
        reset!(p, sensor_noise, scanlines, scanline_spacing);
    }

    if k::section(ui, "Resolution", modified!(p, lowres, lowres_smooth), |ui| {
        eye!(h, ui, p.lowres, "Downsample", 0.0..=1.0, 0.0, Fmt::Amount);
        k::switch_row(ui, "Smooth Upscale", &mut p.lowres_smooth);
    }) {
        reset!(p, lowres, lowres_smooth);
    }

    if k::section(ui, "Posterize", modified!(p, posterize, dither), |ui| {
        eye!(h, ui, p.posterize, "Amount", 0.0..=1.0, 0.0, Fmt::Amount);
        k::switch_row(ui, "Ordered Dither", &mut p.dither);
    }) {
        reset!(p, posterize, dither);
    }
}

fn glitch_ui(ui: &mut Ui, p: &mut Params, h: &mut Hider, clip: &mut Option<u32>) {
    k::caption(ui, "Glitches and grain are placed by seeds. Every effect follows the main seed until you give it its own: type a number, roll a random one, or copy a seed from one effect and paste it into another.");
    ui.add_space(4.0);
    seed_row(ui, "seed_main", &mut p.seed, None, clip);
    ui.add_space(10.0);
    let main = p.seed;

    if k::section(ui, "Pixel Sort", modified!(p, sort_amount, sort_low, sort_high, sort_vertical, sort_reverse, seed_sort), |ui| {
        eye!(h, ui, p.sort_amount, "Amount", 0.0..=1.0, 0.0, Fmt::Amount);
        eye!(h, ui, p.sort_low, "Threshold Low", 0.0..=1.0, 0.45, Fmt::Amount);
        eye!(h, ui, p.sort_high, "Threshold High", 0.0..=1.0, 1.0, Fmt::Amount);
        k::switch_row(ui, "Vertical", &mut p.sort_vertical);
        k::switch_row(ui, "Reverse", &mut p.sort_reverse);
        seed_row(ui, "seed_sort", &mut p.seed_sort, Some(main), clip);
        ui.add_space(4.0);
    }) {
        reset!(p, sort_amount, sort_low, sort_high, sort_vertical, sort_reverse, seed_sort);
    }

    if k::section(ui, "Data Streaks", modified!(p, streaks, streak_width, seed_streaks), |ui| {
        eye!(h, ui, p.streaks, "Amount", 0.0..=1.0, 0.0, Fmt::Amount);
        eye!(h, ui, p.streak_width, "Width", 0.0..=1.0, 0.3, Fmt::Amount);
        seed_row(ui, "seed_streaks", &mut p.seed_streaks, Some(main), clip);
        ui.add_space(4.0);
    }) {
        reset!(p, streaks, streak_width, seed_streaks);
    }

    if k::section(ui, "Slice Shift", modified!(p, slices, slice_shift, seed_slices), |ui| {
        eye!(h, ui, p.slices, "Amount", 0.0..=1.0, 0.0, Fmt::Amount);
        eye!(h, ui, p.slice_shift, "Offset", 0.0..=1.0, 0.3, Fmt::Amount);
        seed_row(ui, "seed_slices", &mut p.seed_slices, Some(main), clip);
        ui.add_space(4.0);
    }) {
        reset!(p, slices, slice_shift, seed_slices);
    }

    if k::section(ui, "RGB Split", modified!(p, rgb_split, rgb_angle), |ui| {
        eye!(h, ui, p.rgb_split, "Distance", 0.0..=1.0, 0.0, Fmt::Amount);
        eye!(h, ui, p.rgb_angle, "Angle", 0.0..=360.0, 0.0, Fmt::Deg);
    }) {
        reset!(p, rgb_split, rgb_angle);
    }

    if k::section(ui, "Compression", modified!(p, blocks, block_size, seed_blocks), |ui| {
        eye!(h, ui, p.blocks, "Amount", 0.0..=1.0, 0.0, Fmt::Amount);
        eye!(h, ui, p.block_size, "Block Size", 0.0..=1.0, 0.3, Fmt::Amount);
        seed_row(ui, "seed_blocks", &mut p.seed_blocks, Some(main), clip);
        ui.add_space(4.0);
    }) {
        reset!(p, blocks, block_size, seed_blocks);
    }
}

impl App {
    fn sidebar(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        self.histogram(ui);
        ui.add_space(12.0);

        let prev = self.tab;
        // two rows of four: eight labels don't fit one segmented control
        let w = ui.available_width();
        let cw = (w - 6.0 * 3.0) / 4.0;
        for row in TABS.chunks(4).enumerate() {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                for (j, (_, label)) in row.1.iter().enumerate() {
                    let i = row.0 * 4 + j;
                    if k::chip(ui, vec2(cw, 28.0), label, self.tab == i).clicked() {
                        self.tab = i;
                    }
                }
            });
            ui.add_space(2.0);
        }
        // switching tabs is instant: no fade or slide
        if prev != self.tab {
            ctx.request_repaint();
        }
        ui.add_space(12.0);

        let has_doc = self.doc.is_some();
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            if !has_doc && TABS[self.tab].0 == Tab::Presets {
                k::caption(ui, "Open a photo to preview presets.");
            }
            match TABS[self.tab].0 {
                Tab::Presets => self.tab_presets(ui),
                Tab::Adjust => self.tab_adjust(ui),
                Tab::Masks => self.tab_masks(ui),
                Tab::Retouch => self.tab_retouch(ui),
                Tab::Layers => self.tab_layers(ui),
                Tab::Effects => self.tab_effects(ui),
                Tab::Glitch => self.tab_glitch(ui),
                Tab::Crop => self.tab_crop(ui),
            }
            ui.add_space(24.0);
        });
    }

    fn histogram(&self, ui: &mut Ui) {
        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 78.0), Sense::hover());
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, CornerRadius::same(12), k::CARD);
        if !draw_histogram(&painter, rect, &self.hist, self.prefs.histogram) {
            return;
        }
        if self.prefs.show_render_time {
            painter.text(
                pos2(rect.right() - 10.0, rect.top() + 8.0),
                Align2::RIGHT_TOP,
                format!("{:.0} ms", self.render_ms),
                k::font_mono(9.5),
                k::LABEL3,
            );
        }
    }
}

/// Bars of how many pixels there are at each brightness, left dark, right
/// bright, inside `rect`. `mode` 0 RGB, 1 luminance. False when there's no
/// histogram yet (a label is drawn instead).
fn draw_histogram(painter: &egui::Painter, rect: Rect, h: &Histogram, mode: usize) -> bool {
    {
        let inner = rect.shrink2(vec2(10.0, 10.0));
        if h.l.is_empty() {
            painter.text(rect.center(), Align2::CENTER_CENTER, "Histogram", k::font(11.0), k::LABEL3);
            return false;
        }
        let n = h.l.len();
        let bw = inner.width() / n as f32;
        let rgb = [
            (&h.r, Color32::from_rgba_unmultiplied(255, 69, 58, 90)),
            (&h.g, Color32::from_rgba_unmultiplied(48, 209, 88, 80)),
            (&h.b, Color32::from_rgba_unmultiplied(10, 132, 255, 100)),
            (&h.l, Color32::from_rgba_unmultiplied(235, 235, 245, 60)),
        ];
        let luma = [(&h.l, Color32::from_rgba_unmultiplied(235, 235, 245, 150))];
        let chans: &[(&Vec<f32>, Color32)] = if mode == 1 { &luma } else { &rgb };
        for &(vals, col) in chans {
            for (i, v) in vals.iter().enumerate() {
                let x = inner.left() + i as f32 * bw;
                let top = inner.bottom() - v * inner.height();
                painter.rect_filled(Rect::from_min_max(pos2(x, top), pos2(x + bw + 0.3, inner.bottom())), 0.0, col);
            }
        }
        true
    }
}

impl App {

    fn tab_presets(&mut self, ui: &mut Ui) {
        let looks = self.all_looks();
        let w = ui.available_width();
        let gap = 10.0;
        let tw = (w - gap) / 2.0;
        let mut apply = None;
        let mut delete = None;
        let mut overwrite = None;
        let mut export_one: Option<(String, Params)> = None;
        let builtin_n = self.builtin.len();

        for row in looks.chunks(2).enumerate() {
            let (ri, items) = row;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                for (ci, (name, look, user)) in items.iter().enumerate() {
                    let idx = ri * 2 + ci;
                    let th = tw * 0.72;
                    let (rect, resp) = ui.allocate_exact_size(vec2(tw, th + 22.0), Sense::click());
                    let img_r = Rect::from_min_size(rect.min, vec2(tw, th));
                    let pressed = resp.is_pointer_button_down_on();
                    let p = k::spring(ui.ctx(), resp.id.with("press"), if pressed { 1.0 } else { 0.0 }, 1.0, 0.2);
                    let img_r = img_r.shrink(p * 3.0);
                    let painter = ui.painter();
                    painter.rect_filled(img_r, CornerRadius::same(10), k::CARD);
                    if let Some(t) = self.thumbs.get(idx) {
                        // cover-fit the thumbnail into the tile
                        let ts = t.size_vec2();
                        let (ta, ra) = (ts.x / ts.y, img_r.width() / img_r.height());
                        let uv = if ta > ra {
                            let f = ra / ta;
                            Rect::from_min_max(pos2((1.0 - f) / 2.0, 0.0), pos2((1.0 + f) / 2.0, 1.0))
                        } else {
                            let f = ta / ra;
                            Rect::from_min_max(pos2(0.0, (1.0 - f) / 2.0), pos2(1.0, (1.0 + f) / 2.0))
                        };
                        // a rounded mesh, so the corners show whatever is behind the sidebar
                        painter.add(crate::glass::rounded_image(t.id(), img_r, uv, 10.0));
                    }
                    let selected = self.params == self.params.with_look_from(look);
                    if selected {
                        painter.rect_stroke(img_r.expand(2.0), CornerRadius::same(12), Stroke::new(2.0, k::LABEL), egui::StrokeKind::Outside);
                    } else if resp.hovered() {
                        painter.rect_stroke(img_r, CornerRadius::same(10), Stroke::new(1.0, Color32::from_white_alpha(40)), egui::StrokeKind::Inside);
                    }
                    painter.text(
                        pos2(rect.center().x, rect.bottom() - 8.0),
                        Align2::CENTER_CENTER,
                        name,
                        if selected { k::font_semibold(12.0) } else { k::font(12.0) },
                        if selected { k::LABEL } else { k::LABEL2 },
                    );
                    if resp.clicked() {
                        apply = Some(look.clone());
                    }
                    resp.context_menu(|ui| {
                        if ui.button("Export…").clicked() {
                            export_one = Some((name.clone(), look.clone()));
                            ui.close();
                        }
                        if *user {
                            if ui.button("Update with Current Edit").clicked() {
                                overwrite = Some(idx - builtin_n);
                                ui.close();
                            }
                            if ui.button("Delete Preset").clicked() {
                                delete = Some(idx - builtin_n);
                                ui.close();
                            }
                        }
                    });
                }
            });
            ui.add_space(8.0);
        }

        if let Some(look) = apply {
            self.params = self.params.with_look_from(&look);
        }
        let mut changed = false;
        if let Some(i) = overwrite {
            self.user_presets[i].1 = preset_of(&self.params);
            changed = true;
        }
        if let Some(i) = delete {
            self.user_presets.remove(i);
            changed = true;
        }

        ui.add_space(8.0);
        k::section(ui, "Save Preset", false, |ui| {
            k::caption(ui, "Saves every adjustment except crop, border, noise reduction, masks and layers.");
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let te = egui::TextEdit::singleline(&mut self.new_preset)
                    .hint_text("Name")
                    .desired_width(ui.available_width() - 70.0)
                    .margin(egui::Margin::symmetric(8, 5));
                let r = ui.add(te);
                let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                let ok = !self.new_preset.trim().is_empty();
                if (k::button(ui, "Save", Btn::Secondary, ok).clicked() || enter) && ok {
                    self.user_presets.push((self.new_preset.trim().to_string(), preset_of(&self.params)));
                    self.new_preset.clear();
                    changed = true;
                }
            });
            if !self.user_presets.is_empty() {
                k::caption(ui, "Right-click a saved preset to update, export or delete it.");
            }
        });

        let ctx = ui.ctx().clone();
        let mut import = false;
        let mut export_all = false;
        k::section(ui, "Share Presets", false, |ui| {
            k::caption(ui, "Presets are saved as small .stillpreset files. Send one to a friend; they can import it here or drop it onto the window.");
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if k::button(ui, "Import…", Btn::Secondary, true).clicked() {
                    import = true;
                }
                if k::button(ui, "Export My Presets…", Btn::Secondary, !self.user_presets.is_empty()).clicked() {
                    export_all = true;
                }
            });
            ui.add_space(2.0);
            k::caption(ui, "Only the preset is shared, never your photo, crop or masks.");
        });
        if import {
            self.pick_looks_to_import(&ctx);
        }
        if export_all {
            self.export_looks(self.user_presets.clone(), &ctx);
        }
        if let Some(one) = export_one {
            self.export_looks(vec![one], &ctx);
        }
        if changed {
            self.persist();
            self.request_thumbs();
        }
    }

    fn tab_adjust(&mut self, ui: &mut Ui) {
        let target = self.apply_to(ui, "adjust_to", "adjustments");
        let h = &mut Hider::new(&mut self.hidden, target, "adj");
        match target {
            Target::Mask(i) => local_ui(ui, &mut self.params.masks[i].adj, h),
            Target::Layer(i) => local_ui(ui, &mut self.params.layers[i].adj, h),
            Target::Photo => adjust_ui(ui, &mut self.params, h),
        }
    }

    /// "Apply To": edit the whole photo's settings, or one mask's or layer's
    /// own. The choice is shared by the Adjust, Effects and Glitch tabs.
    fn apply_to(&mut self, ui: &mut Ui, id: &str, what: &str) -> Target {
        let masks = &self.params.masks;
        let layers = &self.params.layers;
        self.target = match self.target {
            Target::Mask(i) if i >= masks.len() => Target::Photo,
            Target::Layer(i) if i >= layers.len() => Target::Photo,
            t => t,
        };
        let mut choice = self.target;
        let shown = short_name(&match choice {
            Target::Photo => "Whole Photo".to_string(),
            Target::Mask(i) => masks[i].name.clone(),
            Target::Layer(i) => layer_name(&layers[i]),
        });
        let row = ui.horizontal(|ui| {
            ui.set_min_height(30.0);
            let label = ui.label(egui::RichText::new("Apply To").color(k::LABEL2).size(13.0));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let combo = egui::ComboBox::from_id_salt(id).selected_text(shown).width(170.0).show_ui(ui, |ui| {
                    ui.selectable_value(&mut choice, Target::Photo, "Whole Photo");
                    if !masks.is_empty() {
                        ui.separator();
                        ui.label(egui::RichText::new("Masks").color(k::LABEL3).size(11.0));
                    }
                    for (i, m) in masks.iter().enumerate() {
                        ui.selectable_value(&mut choice, Target::Mask(i), short_name(&m.name));
                    }
                    if !layers.is_empty() {
                        ui.separator();
                        ui.label(egui::RichText::new("Layers").color(k::LABEL3).size(11.0));
                    }
                    // top of the stack first, as in the Layers tab
                    for (i, l) in layers.iter().enumerate().rev() {
                        ui.selectable_value(&mut choice, Target::Layer(i), short_name(&layer_name(l)));
                    }
                });
                let _ = combo.response.labelled_by(label.id);
            });
        });
        k::found(ui, row.response.rect, "Apply To");
        self.target = choice;
        let card = |ui: &mut Ui, col: Color32, name: &str, note: &str| {
            // a tinted card, so it's clear these sliders aren't the whole photo's
            egui::Frame::NONE
                .fill(col.gamma_multiply(0.14))
                .stroke(Stroke::new(1.0, col.gamma_multiply(0.5)))
                .corner_radius(CornerRadius::same(10))
                .inner_margin(egui::Margin::symmetric(10, 7))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        let (r, _) = ui.allocate_exact_size(vec2(10.0, 14.0), Sense::hover());
                        ui.painter().circle_filled(r.center(), 4.0, col);
                        // long names are cut to fit: a wider line would push the sidebar out of the window
                        ui.add(egui::Label::new(egui::RichText::new(format!("Editing {name}")).font(k::font_semibold(13.0))).truncate())
                            .on_hover_text(name);
                    });
                    k::caption(ui, note);
                });
        };
        match choice {
            Target::Photo if masks.is_empty() && layers.is_empty() => {
                k::caption(ui, &format!("To give part of the photo its own {what}, add a mask in the Masks tab first. Layers can have their own {what} too."));
            }
            Target::Photo => k::caption(ui, &format!("Choose a mask or a layer to give it its own {what}.")),
            Target::Mask(i) => {
                let m = &masks[i];
                let note = if m.enabled {
                    format!("These {what} only show inside this mask, on top of the whole photo's. Set Apply To back to Whole Photo to edit the rest.")
                } else {
                    format!("This mask is hidden, so its {what} don't show right now.")
                };
                card(ui, label_color(m.color).unwrap_or(k::ACCENT), &m.name, &note);
            }
            Target::Layer(i) => {
                let l = &layers[i];
                let note = if !l.visible {
                    format!("This layer is hidden, so its {what} don't show right now.")
                } else if l.graded && (l.behind || self.params.shown_layers()[i].graded) {
                    format!("These {what} change only this layer. The photo's own look still goes over it too (Apply Preset to Layer is on).")
                } else {
                    format!("These {what} change only this layer, which sits on top of the finished photo.")
                };
                card(ui, label_color(l.color).unwrap_or(k::ACCENT), &layer_name(l), &note);
            }
        }
        ui.add_space(8.0);
        choice
    }

    fn tab_effects(&mut self, ui: &mut Ui) {
        let target = self.apply_to(ui, "fx_to", "effects");
        with_target(ui, &mut self.params, target, &mut self.hidden, &mut self.seed_clip, effects_ui);
    }

    fn tab_glitch(&mut self, ui: &mut Ui) {
        let target = self.apply_to(ui, "glitch_to", "glitches");
        with_target(ui, &mut self.params, target, &mut self.hidden, &mut self.seed_clip, glitch_ui);
    }

    // --- layers --------------------------------------------------------------

    fn selected_layer(&self) -> Option<usize> {
        self.layer_sel.filter(|i| *i < self.params.layers.len())
    }

    fn pick_layer_photos(&mut self, ctx: &egui::Context) {
        if self.dialog_open {
            return;
        }
        self.dialog_open = true;
        let tx = self.tx.clone();
        let ctx2 = ctx.clone();
        let dir = self.doc.as_ref().and_then(|d| d.path.parent().map(|p| p.to_path_buf()));
        std::thread::spawn(move || {
            let mut dlg = rfd::FileDialog::new().set_title("Add Photos as Layers").add_filter("Images", &{
                let mut v = io::IMAGE_EXTS.to_vec();
                v.extend_from_slice(io::RAW_EXTS);
                io::dialog_exts(&v)
            });
            if let Some(d) = dir {
                dlg = dlg.set_directory(d);
            }
            let picked = dlg.pick_files().unwrap_or_default();
            let _ = tx.send(Msg::DialogClosed);
            if !picked.is_empty() {
                let _ = tx.send(Msg::LayerFiles(picked));
            }
            ctx2.request_repaint();
        });
    }

    /// Decode photos off the UI thread and add each as a layer when ready.
    fn load_layers(&mut self, paths: Vec<PathBuf>, ctx: &egui::Context) {
        // show where they land
        if !paths.is_empty()
            && let Some(i) = TABS.iter().position(|t| t.0 == Tab::Layers)
        {
            self.tab = i;
        }
        for path in paths {
            self.layers_loading += 1;
            let tx = self.tx.clone();
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let r = io::decode(&path).map(|img| {
                    let aspect = crate::layers::register(&path.to_string_lossy(), &img);
                    (path.clone(), aspect)
                });
                let _ = tx.send(Msg::LayerReady(r));
                ctx.request_repaint();
            });
        }
    }

    fn push_layer(&mut self, path: PathBuf, aspect: f32) {
        let (fw, fh) = self.frame_dims();
        let l = fw.max(fh);
        let c = self.params.crop;
        let (cw, ch) = ((c[2] - c[0]) * fw / l, (c[3] - c[1]) * fh / l);
        // fit inside the middle of the visible frame at about half its size
        let scale = (cw * 0.5).min(ch * 0.5 * aspect);
        let name = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "Photo".into());
        self.params.layers.push(Layer {
            name,
            path: path.to_string_lossy().to_string(),
            aspect,
            x: (c[0] + c[2]) * 0.5,
            y: (c[1] + c[3]) * 0.5,
            scale,
            ..Layer::default()
        });
        self.layer_sel = Some(self.params.layers.len() - 1);
        self.tab = TABS.iter().position(|t| t.0 == Tab::Layers).unwrap_or(self.tab);
    }

    /// A new text layer in the middle of the visible canvas.
    fn add_text_layer(&mut self) {
        let (fw, fh) = self.frame_dims();
        let long = fw.max(fh);
        let c = self.params.crop;
        let ch = (c[3] - c[1]) * fh / long;
        let spec = crate::text::TextSpec::default();
        let (w_em, h_em) = crate::text::measure(&spec);
        // letters about a tenth of the visible height
        let em = ch * 0.1;
        self.params.layers.push(Layer {
            name: text_name(&spec.text),
            aspect: (w_em / h_em.max(1e-3)).clamp(1e-3, 1e3),
            x: (c[0] + c[2]) * 0.5,
            y: (c[1] + c[3]) * 0.5,
            scale: w_em * em,
            // on top of the finished look, so grain and glitches leave it clean
            graded: false,
            text: Some(spec),
            ..Layer::default()
        });
        self.layer_sel = Some(self.params.layers.len() - 1);
        self.tab = TABS.iter().position(|t| t.0 == Tab::Layers).unwrap_or(self.tab);
        self.focus_text = true;
    }

    /// Change a text layer's text or style. The letters keep their size on
    /// the canvas: the layer grows and shrinks with the text.
    fn set_text(&mut self, i: usize, new: crate::text::TextSpec) {
        let Some(l) = self.params.layers.get_mut(i) else { return };
        let old = l.text.clone();
        if old.as_ref() == Some(&new) {
            return;
        }
        let (nw, nh) = crate::text::measure(&new);
        if let Some(o) = &old {
            let (ow, _) = crate::text::measure(o);
            if ow > 1e-4 && nw > 1e-4 {
                l.scale = (l.scale * nw / ow).clamp(1e-4, 1e4);
            }
        }
        l.aspect = (nw / nh.max(1e-4)).clamp(1e-3, 1e3);
        // the name follows the text until the layer is renamed
        if old.as_ref().map(|o| text_name(&o.text)) == Some(l.name.clone()) {
            l.name = text_name(&new.text);
        }
        l.text = Some(new);
    }

    fn pick_font(&mut self, ctx: &egui::Context) {
        if self.dialog_open {
            return;
        }
        self.dialog_open = true;
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let picked = rfd::FileDialog::new().set_title("Add a Font").add_filter("Fonts", &io::dialog_exts(crate::text::FONT_EXTS)).pick_file();
            let _ = tx.send(match picked {
                Some(p) => Msg::FontImported(crate::text::import_font(&p)),
                None => Msg::DialogClosed,
            });
            ctx.request_repaint();
        });
    }

    /// The text box, font and spacing of a text layer.
    fn text_sections(&mut self, ui: &mut Ui, i: usize) {
        let ctx = ui.ctx().clone();
        let Some(spec) = self.params.layers[i].text.clone() else { return };
        let mut t = spec.clone();
        let mut add_font = false;
        let d = crate::text::TextSpec::default();
        let focus = std::mem::take(&mut self.focus_text);
        if self.fonts.is_none() {
            self.fonts = Some(crate::text::font_choices());
        }
        let fonts = self.fonts.clone().unwrap_or_default();
        let filter = &mut self.font_filter;
        let typo_modified = t.font != d.font || t.weight != d.weight || t.italic != d.italic || t.align != d.align || t.tracking != d.tracking || t.leading != d.leading;
        if k::section(ui, "Text", typo_modified, |ui| {
            let te = egui::TextEdit::multiline(&mut t.text)
                .id(Id::unique("text_layer_box"))
                .desired_rows(3)
                .desired_width(f32::INFINITY)
                .font(k::font(14.0))
                .hint_text("Type here")
                .margin(egui::Margin::symmetric(8, 6));
            let r = ui.add(te);
            if focus {
                r.request_focus();
            }
            ui.add_space(6.0);
            field_label(ui, "Font");
            egui::ComboBox::from_id_salt("text_font")
                .selected_text(crate::text::font_name(&t.font))
                .width(ui.available_width())
                .height(360.0)
                .show_ui(ui, |ui| {
                    ui.add(egui::TextEdit::singleline(filter).hint_text("Search fonts").desired_width(f32::INFINITY));
                    let q = filter.to_lowercase();
                    let mut last = u8::MAX;
                    for f in fonts.iter().filter(|f| q.is_empty() || f.name.to_lowercase().contains(&q)).take(600) {
                        if f.source != last {
                            last = f.source;
                            ui.label(egui::RichText::new(["Built in", "Added in Still", "On this computer"][f.source.min(2) as usize]).size(11.0).color(k::LABEL3));
                        }
                        ui.selectable_value(&mut t.font, f.path.clone(), &f.name);
                    }
                });
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if k::button(ui, "Add Font…", Btn::Secondary, true).on_hover_text("Use a .ttf or .otf file; Still keeps a copy").clicked() {
                    add_font = true;
                }
                if !t.font.is_empty() && k::button(ui, "Built-in Font", Btn::Plain, true).clicked() {
                    t.font.clear();
                }
            });
            ui.add_space(4.0);
            k::slider(ui, "Weight", &mut t.weight, 100.0..=900.0, d.weight, Fmt::Px);
            k::slider(ui, "Italic", &mut t.italic, -1.0..=1.0, 0.0, Fmt::Signed);
            field_label(ui, "Align");
            let mut a = t.align.min(2) as usize;
            if k::segmented(ui, "text_align", &mut a, &["Left", "Center", "Right"]) {
                t.align = a as u8;
            }
            ui.add_space(6.0);
            k::slider(ui, "Letter Spacing", &mut t.tracking, -0.2..=1.0, 0.0, Fmt::Signed);
            k::slider(ui, "Line Height", &mut t.leading, 0.5..=3.0, d.leading, Fmt::Num);
            ui.add_space(2.0);
        }) {
            t = crate::text::TextSpec { text: t.text.clone(), fill: t.fill, gradient: t.gradient, fill2: t.fill2, gradient_angle: t.gradient_angle, outline: t.outline, outline_color: t.outline_color, shadow: t.shadow, shadow_color: t.shadow_color, shadow_distance: t.shadow_distance, shadow_angle: t.shadow_angle, shadow_blur: t.shadow_blur, shape: t.shape, bend: t.bend, waves: t.waves, ..d.clone() };
        }
        let color_modified = t.fill != d.fill || t.gradient || t.outline > 0.0 || t.shadow > 0.0;
        if k::section(ui, "Text Color", color_modified, |ui| {
            color_row(ui, "Fill", &mut t.fill);
            k::switch_row(ui, "Gradient", &mut t.gradient);
            if t.gradient {
                color_row(ui, "Second Color", &mut t.fill2);
                k::slider(ui, "Gradient Angle", &mut t.gradient_angle, 0.0..=360.0, d.gradient_angle, Fmt::Deg);
            }
            ui.add_space(4.0);
            k::slider(ui, "Outline", &mut t.outline, 0.0..=0.3, 0.0, Fmt::Amount);
            if t.outline > 0.0 {
                color_row(ui, "Outline Color", &mut t.outline_color);
            }
            ui.add_space(4.0);
            k::slider(ui, "Shadow", &mut t.shadow, 0.0..=1.0, 0.0, Fmt::Amount);
            if t.shadow > 0.0 {
                color_row(ui, "Shadow Color", &mut t.shadow_color);
                k::slider(ui, "Shadow Distance", &mut t.shadow_distance, 0.0..=0.5, d.shadow_distance, Fmt::Amount);
                k::slider(ui, "Shadow Angle", &mut t.shadow_angle, 0.0..=360.0, d.shadow_angle, Fmt::Deg);
                k::slider(ui, "Shadow Softness", &mut t.shadow_blur, 0.0..=0.3, d.shadow_blur, Fmt::Amount);
            }
            ui.add_space(2.0);
        }) {
            t.fill = d.fill;
            t.gradient = false;
            t.fill2 = d.fill2;
            t.gradient_angle = d.gradient_angle;
            t.outline = 0.0;
            t.outline_color = d.outline_color;
            t.shadow = 0.0;
            t.shadow_color = d.shadow_color;
            t.shadow_distance = d.shadow_distance;
            t.shadow_angle = d.shadow_angle;
            t.shadow_blur = d.shadow_blur;
        }
        if k::section(ui, "Text Shape", t.shape != 0, |ui| {
            let mut sh = t.shape.min(2) as usize;
            if k::segmented(ui, "text_shape", &mut sh, &["Straight", "Arc", "Wave"]) {
                t.shape = sh as u8;
            }
            ui.add_space(4.0);
            match t.shape {
                1 => {
                    k::slider(ui, "Bend", &mut t.bend, -1.0..=1.0, d.bend, Fmt::Signed);
                    k::caption(ui, "100 bends the line into half a circle; type 200 for a full circle, or a negative number to bend it the other way.");
                }
                2 => {
                    k::slider(ui, "Wave Height", &mut t.bend, -2.0..=2.0, d.bend, Fmt::Signed);
                    k::slider(ui, "Waves", &mut t.waves, 0.25..=6.0, d.waves, Fmt::Num);
                }
                _ => k::caption(ui, "Bend the line of text into an arc or a wave. For any other shape, use Perspective or Mesh under Transform."),
            }
            ui.add_space(2.0);
        }) {
            t.shape = 0;
            t.bend = d.bend;
            t.waves = d.waves;
        }
        if t != spec {
            self.set_text(i, t);
        }
        if add_font {
            self.pick_font(&ctx);
        }
    }

    /// Fit (false) or fill (true) the visible canvas with the selected layer.
    fn fit_layer(&mut self, i: usize, fill: bool) {
        let (fw, fh) = self.frame_dims();
        let long = fw.max(fh);
        let c = self.params.crop;
        let (cw, ch) = ((c[2] - c[0]) * fw / long, (c[3] - c[1]) * fh / long);
        let l = &mut self.params.layers[i];
        let (a, b) = (cw, ch * l.aspect);
        l.scale = if fill { a.max(b) } else { a.min(b) };
        l.stretch = 1.0;
        l.rotation = 0.0;
        l.x = (c[0] + c[2]) * 0.5;
        l.y = (c[1] + c[3]) * 0.5;
    }

    /// Stretch the layer so it touches every side of the visible canvas.
    fn stretch_layer(&mut self, i: usize) {
        let (fw, fh) = self.frame_dims();
        let long = fw.max(fh);
        let c = self.params.crop;
        let (cw, ch) = ((c[2] - c[0]) * fw / long, (c[3] - c[1]) * fh / long);
        let l = &mut self.params.layers[i];
        l.rotation = 0.0;
        l.scale = cw;
        l.stretch = ch * l.aspect / cw.max(1e-4);
        l.x = (c[0] + c[2]) * 0.5;
        l.y = (c[1] + c[3]) * 0.5;
    }

    fn layer_begin(&mut self, o: Pos2, ctx: &egui::Context) {
        let map = self.mask_map(self.last_img_rect);
        // bending: grab a perspective corner or a mesh point
        if self.warp_mode != 0
            && let Some(i) = self.selected_layer().filter(|&i| !self.params.layers[i].locked)
        {
            let l = &self.params.layers[i];
            let hit = warp_handles(l, &map, self.warp_mode)
                .into_iter()
                .enumerate()
                .map(|(k, p)| (k, p.distance(o)))
                .filter(|h| h.1 < 13.0)
                .min_by(|a, b| a.1.total_cmp(&b.1));
            if let Some((k, _)) = hit {
                self.warp_drag = Some((k, l.clone()));
                return;
            }
            if layer_contains(l, &map, o) {
                self.layer_drag = Some(LayerDrag { kind: 0, start: l.clone(), origin: o, anchor: Vec2::ZERO });
                return;
            }
        }
        // grab a handle of the selected layer first
        if let Some(i) = self.selected_layer().filter(|&i| !self.params.layers[i].locked && self.warp_mode == 0) {
            let l = &self.params.layers[i];
            let (_, corners, knob) = layer_frame(l, &map);
            let edge = layer_edges(l, &map).into_iter().find(|(_, p)| p.distance(o) < 12.0).map(|e| e.0);
            let kind = if knob.distance(o) < 14.0 {
                Some(2)
            } else if corners.iter().any(|c| c.distance(o) < 14.0) {
                Some(1)
            } else if edge.is_some() {
                edge
            } else if layer_contains(l, &map, o) {
                Some(0)
            } else {
                None
            };
            if let Some(kind) = kind {
                // scaling a layer stuck to a neighbour keeps the touching side in place
                let anchor = if kind == 1 && self.prefs.magnet && self.prefs.magnet_pivot {
                    crate::magnet::touching_anchor(layer_box(l, &map), &self.magnet_targets(i, &map), 1.5)
                } else {
                    Vec2::ZERO
                };
                self.layer_drag = Some(LayerDrag { kind, start: l.clone(), origin: o, anchor });
                return;
            }
        }
        // otherwise pick the topmost visible layer under the pointer and move it
        if let Some(i) = (0..self.params.layers.len()).rev().find(|&i| self.layer_pickable(i) && layer_contains(&self.params.layers[i], &map, o)) {
            self.layer_sel = Some(i);
            self.layer_drag = Some(LayerDrag { kind: 0, start: self.params.layers[i].clone(), origin: o, anchor: Vec2::ZERO });
        }
        let _ = ctx;
    }

    fn layer_click(&mut self, o: Pos2) {
        let map = self.mask_map(self.last_img_rect);
        let hit = (0..self.params.layers.len()).rev().find(|&i| self.layer_pickable(i) && layer_contains(&self.params.layers[i], &map, o));
        self.layer_sel = hit;
    }

    /// The other layers the magnet pulls layer `i` toward: every one that is shown.
    fn magnet_targets(&self, i: usize, map: &Map) -> Vec<crate::magnet::Box2> {
        let shown = self.params.shown_layers();
        shown.iter().enumerate().filter(|(j, l)| *j != i && l.visible && l.opacity > 0.001).map(|(_, l)| layer_box(l, map)).collect()
    }

    /// Can the layer be picked on the canvas? Not when hidden (itself or its group) or locked.
    fn layer_pickable(&self, i: usize) -> bool {
        let l = &self.params.layers[i];
        let group_shown = self.params.layer_groups.iter().find(|g| g.id == l.group).map(|g| g.visible).unwrap_or(true);
        l.visible && !l.locked && group_shown
    }

    /// Outline + handles for the selected layer, and live dragging.
    fn layer_overlay(&mut self, ui: &mut Ui, resp: &egui::Response, clip: Rect, img: Rect) {
        let ctx = ui.ctx().clone();
        let map = self.mask_map(img);
        if let Some((k, start)) = self.warp_drag.clone() {
            if let (Some(i), Some(p)) = (self.selected_layer(), ctx.input(|inp| inp.pointer.latest_pos())) {
                let q = screen_to_unit(&start, &map, p);
                let w = &mut self.params.layers[i].warp;
                match self.warp_mode {
                    1 if k < 4 => {
                        let base = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]][k];
                        w.corners[k] = [q[0] - base[0], q[1] - base[1]];
                    }
                    2 if k < w.mesh.len() => {
                        // the mesh moves points before the perspective: undo the perspective first
                        if let Some(inv) = crate::layers::Homography::square_to_quad(start.warp.quad()).invert() {
                            let r = inv.map(q[0], q[1]);
                            let rest = w.mesh_rest(k);
                            w.mesh[k] = [r[0] - rest[0], r[1] - rest[1]];
                        }
                    }
                    _ => {}
                }
            }
            if !resp.dragged() || resp.drag_stopped() {
                self.warp_drag = None;
            }
        }
        if let Some(d) = self.layer_drag.clone() {
            if let (Some(i), Some(p)) = (self.selected_layer(), ctx.input(|inp| inp.pointer.latest_pos())) {
                let (shift, no_snap) = ctx.input(|inp| (inp.modifiers.shift, inp.modifiers.command));
                let s = &d.start;
                let c = map.n2s([s.x, s.y]);
                let magnet = self.prefs.magnet && !no_snap;
                let pivot = self.prefs.magnet_pivot;
                let others = if magnet { self.magnet_targets(i, &map) } else { Vec::new() };
                let start_box = layer_box(s, &map);
                let l = &mut self.params.layers[i];
                let upright = (s.rotation.rem_euclid(90.0)).min(90.0 - s.rotation.rem_euclid(90.0)) < 0.01;
                self.snap_lines = (None, None);
                self.magnet_lines.clear();
                match d.kind {
                    0 => {
                        let dl = p - d.origin;
                        let mut nc = c + dl;
                        let mut rotation = s.rotation;
                        // the magnet pulls it flush against a neighbouring layer
                        let caught = magnet.then(|| crate::magnet::snap_move(crate::magnet::Box2 { c: nc, ..start_box }, &others, MAGNET_PX, pivot)).flatten();
                        if let Some(sn) = caught {
                            nc = sn.center;
                            if let Some(r) = sn.rot {
                                rotation = (r.to_degrees() + 180.0).rem_euclid(360.0) - 180.0;
                            }
                            self.magnet_lines = sn.lines;
                        } else if upright && !no_snap {
                            // snap edges and centre to the canvas sides and centre
                            let (w, h) = s.size(map.long());
                            let (hw, hh) = if (s.rotation.rem_euclid(180.0) - 90.0).abs() < 1.0 { (h / 2.0, w / 2.0) } else { (w / 2.0, h / 2.0) };
                            let xs = [img.left(), img.center().x, img.right()];
                            let ys = [img.top(), img.center().y, img.bottom()];
                            let cand_x = [(nc.x - hw, -hw), (nc.x, 0.0), (nc.x + hw, hw)];
                            let cand_y = [(nc.y - hh, -hh), (nc.y, 0.0), (nc.y + hh, hh)];
                            if let Some((t, off)) = cand_x.iter().filter_map(|(v, off)| snap(*v, &xs, 8.0).map(|t| (t, *off))).next() {
                                nc.x = t - off;
                                self.snap_lines.0 = Some(t);
                            }
                            if let Some((t, off)) = cand_y.iter().filter_map(|(v, off)| snap(*v, &ys, 8.0).map(|t| (t, *off))).next() {
                                nc.y = t - off;
                                self.snap_lines.1 = Some(t);
                            }
                        }
                        let n = map.s2n(nc);
                        l.x = n[0];
                        l.y = n[1];
                        l.rotation = rotation;
                    }
                    3..=6 => {
                        // stretch one side; the opposite side stays where it is
                        let (w0, h0) = s.size(map.long());
                        let (sn, co) = s.rotation.to_radians().sin_cos();
                        let (ax, ay) = (vec2(co, sn), vec2(-sn, co));
                        let (axis, sign, len0) = match d.kind {
                            3 => (ax, 1.0, w0),
                            4 => (ax, -1.0, w0),
                            5 => (ay, 1.0, h0),
                            _ => (ay, -1.0, h0),
                        };
                        let mut len = (len0 + (p - d.origin).dot(axis) * sign).max(4.0);
                        // the magnet pulls the moving side onto a neighbour's edge
                        let caught = magnet
                            .then(|| {
                                let edge = c + axis * sign * (len - len0 / 2.0);
                                let half = if d.kind <= 4 { vec2(len, h0) } else { vec2(w0, len) } * 0.5;
                                let b = crate::magnet::Box2 { c: c + axis * sign * (len - len0) / 2.0, half, rot: start_box.rot };
                                crate::magnet::snap_edge(edge, axis * sign, b, &others, MAGNET_PX)
                            })
                            .flatten();
                        if let Some((dd, line)) = caught {
                            len = (len + dd).max(4.0);
                            self.magnet_lines.push(line);
                        } else if upright && !no_snap {
                            // snap the moving side to the canvas sides when upright
                            let edge = c + axis * sign * (len - len0 / 2.0);
                            let horizontal = axis.x.abs() > 0.5;
                            let (v, targets) = if horizontal { (edge.x, [img.left(), img.center().x, img.right()]) } else { (edge.y, [img.top(), img.center().y, img.bottom()]) };
                            if let Some(t) = snap(v, &targets, 8.0) {
                                len += (t - v) * if horizontal { axis.x.signum() * sign } else { axis.y.signum() * sign };
                                if horizontal {
                                    self.snap_lines.0 = Some(t);
                                } else {
                                    self.snap_lines.1 = Some(t);
                                }
                            }
                        }
                        let nc = c + axis * sign * (len - len0) / 2.0;
                        let (nw, nh) = if d.kind <= 4 { (len, h0) } else { (w0, len) };
                        l.scale = (nw / map.long()).clamp(0.002, 20.0);
                        l.stretch = (nh / (nw / s.aspect.max(1e-3))).clamp(0.01, 100.0);
                        let n = map.s2n(nc);
                        l.x = n[0];
                        l.y = n[1];
                    }
                    1 => {
                        // scale about the centre, or about the side touching a neighbour
                        let (ax, ay) = start_box.axes();
                        let fixed = c + ax * (d.anchor.x * start_box.half.x) + ay * (d.anchor.y * start_box.half.y);
                        let r0 = (d.origin - fixed).length().max(1.0);
                        let mut k = (p - fixed).length() / r0;
                        if magnet && let Some((ks, line)) = crate::magnet::snap_scale(start_box, d.anchor, k, &others, MAGNET_PX) {
                            k = ks;
                            self.magnet_lines.push(line);
                        }
                        l.scale = (s.scale * k).clamp(0.005, 20.0);
                        let b = crate::magnet::scaled(start_box, d.anchor, l.scale / s.scale.max(1e-6));
                        let n = map.s2n(b.c);
                        l.x = n[0];
                        l.y = n[1];
                    }
                    _ => {
                        let a0 = (d.origin - c).y.atan2((d.origin - c).x);
                        let a1 = (p - c).y.atan2((p - c).x);
                        let mut deg = s.rotation + (a1 - a0).to_degrees();
                        deg = (deg + 180.0).rem_euclid(360.0) - 180.0;
                        if shift {
                            deg = (deg / 15.0).round() * 15.0;
                        } else if magnet && let Some(r) = crate::magnet::snap_rotation(deg.to_radians(), &others, 3f32.to_radians()) {
                            // line up with a neighbouring layer's angle
                            deg = (r.to_degrees() + 180.0).rem_euclid(360.0) - 180.0;
                        }
                        l.rotation = deg;
                    }
                }
            }
            if !resp.dragged() || resp.drag_stopped() {
                self.layer_drag = None;
                self.snap_lines = (None, None);
                self.magnet_lines.clear();
            }
        }

        let Some(i) = self.selected_layer() else { return };
        let l = &self.params.layers[i];
        let painter = ui.painter_at(clip);
        let (c, corners, knob) = layer_frame(l, &map);
        let shadow = Color32::from_black_alpha(110);
        let mut outline = corners.to_vec();
        outline.push(corners[0]);
        // the bent outline, when there is a bend
        let bent: Option<Vec<Pos2>> = (!l.warp.is_identity()).then(|| {
            let (s, co) = l.rotation.to_radians().sin_cos();
            let mut v: Vec<Pos2> = l.outline(map.long(), 16).into_iter().map(|q| c + vec2(q[0] * co - q[1] * s, q[0] * s + q[1] * co)).collect();
            v.push(v[0]);
            v
        });
        if l.is_cropped() && l.warp.is_identity() {
            // the part of the layer the crop keeps
            let (w, h) = l.size(map.long());
            let (s, co) = l.rotation.to_radians().sin_cos();
            let cr = l.crop_rect();
            let at = |u: f32, v: f32| {
                let (x, y) = ((u - 0.5) * w, (v - 0.5) * h);
                c + vec2(x * co - y * s, x * s + y * co)
            };
            let kept = vec![at(cr[0], cr[1]), at(cr[2], cr[1]), at(cr[2], cr[3]), at(cr[0], cr[3]), at(cr[0], cr[1])];
            painter.add(egui::Shape::line(kept.clone(), Stroke::new(3.0, Color32::from_black_alpha(70))));
            painter.add(egui::Shape::line(kept, Stroke::new(1.2, k::ACCENT)));
        }
        if l.locked {
            // a locked layer only shows where it is, without handles
            painter.add(egui::Shape::dashed_line(bent.as_ref().unwrap_or(&outline), Stroke::new(1.2, Color32::from_white_alpha(170)), 6.0, 4.0));
            return;
        }
        let over_canvas = resp.hovered() || resp.dragged();
        let hover = ctx.input(|inp| inp.pointer.hover_pos()).filter(|p| over_canvas && clip.contains(*p));
        if self.warp_mode != 0 {
            let line = bent.clone().unwrap_or_else(|| outline.clone());
            painter.add(egui::Shape::line(line.clone(), Stroke::new(3.0, Color32::from_black_alpha(70))));
            painter.add(egui::Shape::line(line, Stroke::new(1.2, Color32::WHITE)));
            let handles = warp_handles(l, &map, self.warp_mode);
            if self.warp_mode == 2 && l.warp.has_mesh() {
                // the mesh grid between its points
                let (cols, rows) = (l.warp.cols.max(1) as usize, l.warp.rows.max(1) as usize);
                let st = Stroke::new(1.0, Color32::from_rgba_unmultiplied(10, 132, 255, 200));
                for r in 0..=rows {
                    for cidx in 0..=cols {
                        let k = r * (cols + 1) + cidx;
                        if cidx < cols {
                            painter.line_segment([handles[k], handles[k + 1]], st);
                        }
                        if r < rows {
                            painter.line_segment([handles[k], handles[k + cols + 1]], st);
                        }
                    }
                }
            } else if self.warp_mode == 1 {
                let mut q = handles.clone();
                q.push(handles[0]);
                painter.add(egui::Shape::dashed_line(&q, Stroke::new(1.0, k::ACCENT), 5.0, 4.0));
            }
            let active = self.warp_drag.as_ref().map(|d| d.0);
            for (k, p) in handles.iter().enumerate() {
                let hot = active == Some(k) || hover.map(|h| h.distance(*p) < 13.0).unwrap_or(false);
                let r = if hot { 6.5 } else if self.warp_mode == 2 { 4.5 } else { 5.5 };
                painter.circle_filled(*p + vec2(0.0, 1.0), r + 1.5, shadow);
                painter.circle_filled(*p, r, Color32::WHITE);
                painter.circle_stroke(*p, r, Stroke::new(1.5, k::ACCENT));
            }
            if active.is_some() {
                ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
            } else if let Some(h) = hover {
                if handles.iter().any(|p| p.distance(h) < 13.0) {
                    ctx.set_cursor_icon(egui::CursorIcon::Crosshair);
                } else if layer_contains(l, &map, h) {
                    ctx.set_cursor_icon(egui::CursorIcon::Grab);
                }
            }
            return;
        }
        if let Some(b) = &bent {
            // bent: the outline as it is, and the frame that the handles act on
            painter.add(egui::Shape::line(b.clone(), Stroke::new(3.0, Color32::from_black_alpha(70))));
            painter.add(egui::Shape::line(b.clone(), Stroke::new(1.2, Color32::WHITE)));
            painter.add(egui::Shape::dashed_line(&outline, Stroke::new(1.0, Color32::from_white_alpha(150)), 5.0, 4.0));
        } else {
            painter.add(egui::Shape::line(outline.clone(), Stroke::new(3.0, Color32::from_black_alpha(70))));
            painter.add(egui::Shape::line(outline, Stroke::new(1.2, Color32::WHITE)));
        }
        let top_mid = corners[0] + (corners[1] - corners[0]) * 0.5;
        painter.line_segment([top_mid, knob], Stroke::new(1.2, Color32::from_white_alpha(200)));
        let active = self.layer_drag.as_ref().map(|d| d.kind);
        for p in corners {
            let big = active == Some(1) || hover.map(|h| h.distance(p) < 14.0).unwrap_or(false);
            let r = if big { 6.5 } else { 5.0 };
            painter.circle_filled(p + vec2(0.0, 1.0), r + 1.5, shadow);
            painter.circle_filled(p, r, Color32::WHITE);
        }
        for (kind, p) in layer_edges(l, &map) {
            let big = active == Some(kind) || hover.map(|h| h.distance(p) < 12.0).unwrap_or(false);
            let r = if big { 5.5 } else { 4.0 };
            painter.circle_filled(p + vec2(0.0, 1.0), r + 1.5, shadow);
            painter.circle_filled(p, r, Color32::WHITE);
            painter.circle_stroke(p, r, Stroke::new(1.0, k::ACCENT));
        }
        let guide = Stroke::new(1.0, Color32::from_rgb(255, 214, 10));
        if let Some(x) = self.snap_lines.0 {
            painter.line_segment([pos2(x, img.top()), pos2(x, img.bottom())], guide);
        }
        if let Some(y) = self.snap_lines.1 {
            painter.line_segment([pos2(img.left(), y), pos2(img.right(), y)], guide);
        }
        for line in &self.magnet_lines {
            painter.line_segment(*line, Stroke::new(1.5, Color32::from_rgb(255, 214, 10)));
        }
        let kb = active == Some(2) || hover.map(|h| h.distance(knob) < 14.0).unwrap_or(false);
        painter.circle_filled(knob + vec2(0.0, 1.0), 8.5, shadow);
        painter.circle_filled(knob, if kb { 8.0 } else { 7.0 }, k::ACCENT);
        painter.circle_stroke(knob, if kb { 8.0 } else { 7.0 }, Stroke::new(2.0, Color32::WHITE));
        let _ = c;
        // cursor feedback
        if let Some(kind) = active {
            ctx.set_cursor_icon(match kind {
                0 => egui::CursorIcon::Grabbing,
                1 => egui::CursorIcon::ResizeNwSe,
                3 | 4 => egui::CursorIcon::ResizeHorizontal,
                5 | 6 => egui::CursorIcon::ResizeVertical,
                _ => egui::CursorIcon::Alias,
            });
        } else if let Some(h) = hover {
            if let Some((kind, _)) = layer_edges(l, &map).into_iter().find(|(_, p)| p.distance(h) < 12.0) {
                ctx.set_cursor_icon(if kind <= 4 { egui::CursorIcon::ResizeHorizontal } else { egui::CursorIcon::ResizeVertical });
            } else if h.distance(knob) < 14.0 {
                ctx.set_cursor_icon(egui::CursorIcon::Alias);
            } else if corners.iter().any(|p| p.distance(h) < 14.0) {
                ctx.set_cursor_icon(egui::CursorIcon::ResizeNwSe);
            } else if layer_contains(l, &map, h) {
                ctx.set_cursor_icon(egui::CursorIcon::Grab);
            }
        }
        // live size readout while transforming
        if active.is_some() {
            let (w, h) = l.size(1.0);
            let label = if l.stretch != 1.0 {
                format!("{:.0} × {:.0}%  ·  {:.0}°", w * 100.0, h * 100.0, l.rotation)
            } else {
                format!("{:.0}%  ·  {:.0}°", l.scale * 100.0, l.rotation)
            };
            let g = painter.layout_no_wrap(label, k::font_mono(11.5), k::LABEL);
            let pos = pos2(img.center().x, img.top() + 18.0);
            let bg = Rect::from_center_size(pos, g.size() + vec2(16.0, 6.0));
            if !crate::glass::surface(&painter, bg, 10.0, crate::glass::Surface::Hud, 1.0) {
                painter.rect_filled(bg, CornerRadius::same(10), Color32::from_black_alpha(170));
            }
            painter.galley(bg.center() - g.size() / 2.0, g, k::LABEL);
        }
    }

    fn tab_layers(&mut self, ui: &mut Ui) {
        if self.doc.is_none() {
            k::caption(ui, "Open a photo first, then add more photos on top of it.");
            return;
        }
        let ctx = ui.ctx().clone();
        k::caption(ui, "Place other photos on the canvas. Drag to move, corners to scale, side handles to stretch, the blue knob to rotate. Edges snap to the canvas and, with the magnet, to other layers (hold Ctrl to place freely); arrow keys nudge. You can also drop photos onto the canvas or paste an image with Ctrl+V. Double-click a layer to rename it.");
        ui.add_space(8.0);
        let mut add_text = false;
        ui.horizontal(|ui| {
            if k::button(ui, "Add Photo…", Btn::Secondary, true).clicked() {
                self.pick_layer_photos(&ctx);
            }
            if k::button(ui, "Add Text", Btn::Secondary, true).on_hover_text("A text layer: any font, colour, outline, shadow, arc or wave").clicked() {
                add_text = true;
            }
            if self.layers_loading > 0 {
                ui.spinner();
            }
        });
        if add_text {
            self.add_text_layer();
        }
        ui.add_space(10.0);

        // keep each group's layers together, and the selection on the same layer
        let order = crate::layers::normalize_groups(&mut self.params.layers, &mut self.params.layer_groups);
        if let Some(s) = self.layer_sel {
            self.layer_sel = order.iter().position(|&o| o == s);
        }
        if order.iter().enumerate().any(|(n, &o)| n != o) {
            self.target = self.target.remap_layer(|t| order.iter().position(|&o| o == t));
            self.hidden.retain(|k| !k.starts_with('#'));
        }

        enum Act {
            Select(usize),
            Toggle(usize),
            Duplicate(usize),
            Up(usize),
            Down(usize),
            Delete(usize),
            /// layer, insert above this layer (None: bottom), group it lands in
            Move(usize, Option<usize>, u32),
            Rename(usize),
            Color(usize, u8),
            Lock(usize),
            NewGroup(usize),
            JoinGroup(usize, u32),
            GroupToggle(u32),
            GroupCollapse(u32),
            GroupRename(u32),
            GroupColor(u32, u8),
            Ungroup(u32),
            GroupDelete(u32),
        }
        /// A row of the list, top of the stack first.
        enum Entry {
            Group(usize),
            Layer(usize, bool),
        }
        let mut act = None;
        let mut renamed: Option<(Rename, Option<String>)> = None;
        let sel = self.selected_layer();
        let n = self.params.layers.len();
        let groups = self.params.layer_groups.clone();
        let mut entries = Vec::new();
        let mut seen: Vec<u32> = Vec::new();
        for i in (0..n).rev() {
            let g = self.params.layers[i].group;
            if g == 0 {
                entries.push(Entry::Layer(i, false));
                continue;
            }
            if seen.contains(&g) {
                continue;
            }
            seen.push(g);
            let Some(gi) = groups.iter().position(|x| x.id == g) else { continue };
            entries.push(Entry::Group(gi));
            if !groups[gi].collapsed {
                entries.extend((0..n).rev().filter(|&j| self.params.layers[j].group == g).map(|j| Entry::Layer(j, true)));
            }
        }
        // where each row sits, for dragging: (rect, layer, group the row belongs to, top member if a header)
        let mut rows: Vec<(Rect, Option<usize>, u32, Option<usize>)> = Vec::new();
        egui::Frame::NONE.fill(crate::glass::card()).corner_radius(CornerRadius::same(12)).inner_margin(egui::Margin::same(4)).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            for e in &entries {
                match *e {
                    Entry::Group(gi) => {
                        let g = &groups[gi];
                        let members = self.params.layers.iter().filter(|l| l.group == g.id).count();
                        let top = (0..n).rev().find(|&j| self.params.layers[j].group == g.id);
                        let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 30.0), Sense::click());
                        rows.push((r, None, 0, top));
                        let bg = if resp.is_pointer_button_down_on() { k::FILL_HI } else if resp.hovered() { k::FILL } else { Color32::TRANSPARENT };
                        ui.painter().rect_filled(r, CornerRadius::same(8), bg);
                        // disclosure triangle
                        let t = pos2(r.left() + 11.0, r.center().y);
                        let tri = if g.collapsed {
                            vec![t + vec2(-3.0, -5.0), t + vec2(4.0, 0.0), t + vec2(-3.0, 5.0)]
                        } else {
                            vec![t + vec2(-5.0, -3.0), t + vec2(5.0, -3.0), t + vec2(0.0, 4.0)]
                        };
                        ui.painter().add(egui::Shape::convex_polygon(tri, k::LABEL2, Stroke::NONE));
                        let dot = pos2(r.left() + 30.0, r.center().y);
                        let dresp = ui.interact(Rect::from_center_size(dot, vec2(22.0, 22.0)), ui.scope_id().with(("group_dot", g.id)), Sense::click());
                        let gc = label_color(g.color);
                        if g.visible {
                            ui.painter().circle_filled(dot, 5.0, gc.unwrap_or(k::LABEL2));
                        } else {
                            ui.painter().circle_stroke(dot, 5.0, Stroke::new(1.5, gc.unwrap_or(k::LABEL3)));
                        }
                        let dresp = dresp.on_hover_text(if g.visible { "Hide group" } else { "Show group" });
                        let col = if g.visible { k::LABEL } else { k::LABEL3 };
                        let name_r = Rect::from_min_max(pos2(r.left() + 18.0, r.top()), r.max);
                        match &mut self.renaming {
                            Some((Rename::Group(id), buf, focus)) if *id == g.id => match rename_field(ui, name_r, buf, focus) {
                                RenameOutcome::Editing => {}
                                RenameOutcome::Commit(s) => renamed = Some((Rename::Group(g.id), Some(s))),
                                RenameOutcome::Cancel => renamed = Some((Rename::Group(g.id), None)),
                            },
                            _ => {
                                let tag = ui.painter().layout_no_wrap(format!("{members} layer{}", if members == 1 { "" } else { "s" }), k::font(11.0), k::LABEL3);
                                let tag_x = r.right() - 10.0 - tag.size().x;
                                ui.painter().galley(pos2(tag_x, r.center().y - tag.size().y / 2.0), tag, k::LABEL3);
                                let name = elided(ui, &g.name, k::font_semibold(13.0), col, tag_x - 10.0 - (r.left() + 44.0));
                                ui.painter().galley(pos2(r.left() + 44.0, r.center().y - name.size().y / 2.0), name, col);
                                if resp.double_clicked() && !dresp.hovered() {
                                    act = Some(Act::GroupRename(g.id));
                                }
                            }
                        }
                        if dresp.clicked() {
                            act = Some(Act::GroupToggle(g.id));
                        } else if resp.clicked() && act.is_none() {
                            act = Some(Act::GroupCollapse(g.id));
                        }
                        resp.context_menu(|ui| {
                            if ui.button("Rename").clicked() {
                                act = Some(Act::GroupRename(g.id));
                            }
                            if let Some(c) = color_menu(ui, g.color) {
                                act = Some(Act::GroupColor(g.id, c));
                            }
                            ui.separator();
                            if ui.button("Ungroup").clicked() {
                                act = Some(Act::Ungroup(g.id));
                            }
                            if ui.button("Delete Group and Layers").clicked() {
                                act = Some(Act::GroupDelete(g.id));
                            }
                        });
                    }
                    Entry::Layer(i, indented) => {
                        let l = &self.params.layers[i];
                        let ind = if indented { 16.0 } else { 0.0 };
                        let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 34.0), Sense::click_and_drag());
                        rows.push((r, Some(i), l.group, None));
                        if resp.drag_started() && self.renaming.is_none() {
                            self.list_drag = Some(i);
                        }
                        let bg = if self.list_drag == Some(i) {
                            k::FILL_HI
                        } else if sel == Some(i) {
                            Color32::from_rgba_unmultiplied(10, 132, 255, 70)
                        } else if resp.is_pointer_button_down_on() {
                            k::FILL_HI
                        } else if resp.hovered() {
                            k::FILL
                        } else {
                            Color32::TRANSPARENT
                        };
                        let rr = Rect::from_min_max(pos2(r.left() + ind, r.top()), r.max);
                        ui.painter().rect_filled(rr, CornerRadius::same(8), bg);
                        let dot = pos2(rr.left() + 16.0, r.center().y);
                        let dresp = ui.interact(Rect::from_center_size(dot, vec2(24.0, 24.0)), ui.scope_id().with(("layer_dot", i)), Sense::click());
                        if l.visible {
                            ui.painter().circle_filled(dot, 5.0, label_color(l.color).unwrap_or(k::ACCENT));
                        } else {
                            ui.painter().circle_stroke(dot, 5.0, Stroke::new(1.5, label_color(l.color).unwrap_or(k::LABEL3)));
                        }
                        let col = if l.visible { k::LABEL } else { k::LABEL3 };
                        match &mut self.renaming {
                            Some((Rename::Layer(j), buf, focus)) if *j == i => match rename_field(ui, rr, buf, focus) {
                                RenameOutcome::Editing => {}
                                RenameOutcome::Commit(name) => renamed = Some((Rename::Layer(i), Some(name))),
                                RenameOutcome::Cancel => renamed = Some((Rename::Layer(i), None)),
                            },
                            _ => {
                                let tag = format!(
                                    "{}{}{}{}",
                                    if l.locked { "Locked · " } else { "" },
                                    if l.text.is_some() { "Text · " } else { "" },
                                    l.blend.label(),
                                    if l.opacity < 0.999 { format!(" · {:.0}%", l.opacity * 100.0) } else { String::new() }
                                );
                                let tag = ui.painter().layout_no_wrap(tag, k::font(11.0), k::LABEL3);
                                let tag_x = r.right() - 10.0 - tag.size().x;
                                ui.painter().galley(pos2(tag_x, r.center().y - tag.size().y / 2.0), tag, k::LABEL3);
                                let name = elided(ui, &l.name, k::font(13.0), col, tag_x - 10.0 - (rr.left() + 32.0));
                                let full = name.elided;
                                ui.painter().galley(pos2(rr.left() + 32.0, r.center().y - name.size().y / 2.0), name, col);
                                let resp = if full && self.list_drag.is_none() { resp.clone().on_hover_text(&l.name) } else { resp.clone() };
                                if resp.double_clicked() && !dresp.hovered() {
                                    act = Some(Act::Rename(i));
                                }
                            }
                        }
                        if dresp.clicked() {
                            act = Some(Act::Toggle(i));
                        } else if resp.clicked() && act.is_none() {
                            act = Some(Act::Select(i));
                        }
                        resp.context_menu(|ui| {
                            if ui.button("Rename").clicked() {
                                act = Some(Act::Rename(i));
                            }
                            if let Some(c) = color_menu(ui, l.color) {
                                act = Some(Act::Color(i, c));
                            }
                            if ui.button(if l.locked { "Unlock" } else { "Lock" }).clicked() {
                                act = Some(Act::Lock(i));
                            }
                            ui.menu_button("Group", |ui| {
                                if ui.button("New Group").clicked() {
                                    act = Some(Act::NewGroup(i));
                                    ui.close();
                                }
                                for g in groups.iter().filter(|g| g.id != l.group) {
                                    if ui.button(format!("Move to {}", g.name)).clicked() {
                                        act = Some(Act::JoinGroup(i, g.id));
                                        ui.close();
                                    }
                                }
                                if l.group != 0 && ui.button("Remove from Group").clicked() {
                                    act = Some(Act::JoinGroup(i, 0));
                                    ui.close();
                                }
                            });
                            ui.separator();
                            if ui.button("Duplicate").clicked() {
                                act = Some(Act::Duplicate(i));
                            }
                            if i + 1 < n && ui.button("Bring Forward").clicked() {
                                act = Some(Act::Up(i));
                            }
                            if i > 0 && ui.button("Send Backward").clicked() {
                                act = Some(Act::Down(i));
                            }
                            if ui.button("Delete").clicked() {
                                act = Some(Act::Delete(i));
                            }
                        });
                    }
                }
            }
            // drag a row up or down to restack; an accent line shows where it lands
            if let Some(from) = self.list_drag {
                let y = ui.ctx().input(|inp| inp.pointer.latest_pos()).map(|p| p.y).unwrap_or(0.0);
                let slot = rows.iter().position(|row| y < row.0.center().y).unwrap_or(rows.len());
                if let Some(line_y) = rows.get(slot).map(|row| row.0.top() - 1.0).or_else(|| rows.last().map(|row| row.0.bottom() + 1.0)) {
                    let (l, rr) = (rows[0].0.left() + 6.0, rows[0].0.right() - 6.0);
                    ui.painter().line_segment([pos2(l, line_y), pos2(rr, line_y)], Stroke::new(2.0, k::ACCENT));
                }
                if !ui.ctx().input(|inp| inp.pointer.any_down()) {
                    // above a layer: join its group; above a group header: sit just above that group
                    let (above, group) = match rows.get(slot) {
                        Some((_, Some(j), g, _)) => (Some(*j), *g),
                        Some((_, None, _, top)) => (*top, 0),
                        None => (None, 0),
                    };
                    if above != Some(from) {
                        act = Some(Act::Move(from, above, group));
                    }
                    self.list_drag = None;
                }
            }
            // the photo itself, always at the bottom
            let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 30.0), Sense::hover());
            ui.painter().text(pos2(r.left() + 32.0, r.center().y), Align2::LEFT_CENTER, "Photo", k::font(13.0), k::LABEL3);
            ui.painter().text(pos2(r.right() - 10.0, r.center().y), Align2::RIGHT_CENTER, "Background", k::font(11.0), k::LABEL3);
        });
        let next_id = self.params.layer_groups.iter().map(|g| g.id).max().unwrap_or(0) + 1;
        // Apply To follows its layer through restacking (hidden sliders are keyed by position)
        let restack = matches!(
            act,
            Some(Act::Duplicate(_) | Act::Up(_) | Act::Down(_) | Act::Delete(_) | Act::Move(..) | Act::GroupDelete(_))
        );
        self.target = match act {
            Some(Act::Duplicate(i)) => self.target.remap_layer(|t| Some(if t > i { t + 1 } else { t })),
            Some(Act::Up(i)) => self.target.remap_layer(|t| Some(if t == i { i + 1 } else if t == i + 1 { i } else { t })),
            Some(Act::Down(i)) => self.target.remap_layer(|t| Some(if t == i { i - 1 } else if t == i - 1 { i } else { t })),
            Some(Act::Delete(i)) => self.target.remap_layer(|t| if t == i { None } else if t > i { Some(t - 1) } else { Some(t) }),
            Some(Act::Move(from, above, _)) => {
                let len = self.params.layers.len();
                self.target.remap_layer(|t| {
                    let mut at = above.map(|a| a + 1).unwrap_or(0);
                    if at > from {
                        at -= 1;
                    }
                    let at = at.min(len - 1);
                    if t == from {
                        return Some(at);
                    }
                    let t = if t > from { t - 1 } else { t };
                    Some(if t >= at { t + 1 } else { t })
                })
            }
            Some(Act::GroupDelete(_)) => self.target.remap_layer(|_| None),
            _ => self.target,
        };
        if restack {
            self.hidden.retain(|k| !k.starts_with('#'));
        }
        let layers = &mut self.params.layers;
        let lgroups = &mut self.params.layer_groups;
        match act {
            Some(Act::Select(i)) => self.layer_sel = Some(i),
            Some(Act::Toggle(i)) => layers[i].visible = !layers[i].visible,
            Some(Act::Duplicate(i)) => {
                let mut l = layers[i].clone();
                l.name = format!("{} copy", l.name);
                l.x += 0.03;
                l.y += 0.03;
                layers.insert(i + 1, l);
                self.layer_sel = Some(i + 1);
            }
            Some(Act::Up(i)) => {
                layers.swap(i, i + 1);
                self.layer_sel = Some(i + 1);
            }
            Some(Act::Down(i)) => {
                layers.swap(i, i - 1);
                self.layer_sel = Some(i - 1);
            }
            Some(Act::Delete(i)) => {
                layers.remove(i);
                self.layer_sel = None;
            }
            Some(Act::Move(from, above, group)) => {
                let mut l = layers.remove(from);
                l.group = group;
                let mut at = above.map(|a| a + 1).unwrap_or(0);
                if at > from {
                    at -= 1;
                }
                let at = at.min(layers.len());
                layers.insert(at, l);
                self.layer_sel = Some(at);
            }
            Some(Act::Rename(i)) => self.renaming = Some((Rename::Layer(i), layers[i].name.clone(), true)),
            Some(Act::Color(i, c)) => layers[i].color = c,
            Some(Act::Lock(i)) => layers[i].locked = !layers[i].locked,
            Some(Act::NewGroup(i)) => {
                lgroups.push(crate::layers::LayerGroup { id: next_id, name: format!("Group {}", lgroups.len() + 1), ..Default::default() });
                layers[i].group = next_id;
                self.renaming = Some((Rename::Group(next_id), format!("Group {}", lgroups.len()), true));
            }
            Some(Act::JoinGroup(i, g)) => layers[i].group = g,
            Some(Act::GroupToggle(id)) => {
                if let Some(g) = lgroups.iter_mut().find(|g| g.id == id) {
                    g.visible = !g.visible;
                }
            }
            Some(Act::GroupCollapse(id)) => {
                if let Some(g) = lgroups.iter_mut().find(|g| g.id == id) {
                    g.collapsed = !g.collapsed;
                }
            }
            Some(Act::GroupRename(id)) => {
                let name = lgroups.iter().find(|g| g.id == id).map(|g| g.name.clone()).unwrap_or_default();
                self.renaming = Some((Rename::Group(id), name, true));
            }
            Some(Act::GroupColor(id, c)) => {
                if let Some(g) = lgroups.iter_mut().find(|g| g.id == id) {
                    g.color = c;
                }
            }
            Some(Act::Ungroup(id)) => {
                for l in layers.iter_mut().filter(|l| l.group == id) {
                    l.group = 0;
                }
            }
            Some(Act::GroupDelete(id)) => {
                layers.retain(|l| l.group != id);
                self.layer_sel = None;
            }
            None => {}
        }
        if let Some((target, name)) = renamed {
            if let Some(name) = name.filter(|n| !n.is_empty()) {
                match target {
                    Rename::Layer(i) => {
                        if let Some(l) = self.params.layers.get_mut(i) {
                            l.name = name;
                        }
                    }
                    Rename::Group(id) => {
                        if let Some(g) = self.params.layer_groups.iter_mut().find(|g| g.id == id) {
                            g.name = name;
                        }
                    }
                    Rename::Mask(_) => {}
                }
            }
            self.renaming = None;
        }
        let order = crate::layers::normalize_groups(&mut self.params.layers, &mut self.params.layer_groups);
        if let Some(s) = self.layer_sel {
            self.layer_sel = order.iter().position(|&o| o == s);
        }
        if order.iter().enumerate().any(|(n, &o)| n != o) {
            self.target = self.target.remap_layer(|t| order.iter().position(|&o| o == t));
            self.hidden.retain(|k| !k.starts_with('#'));
        }
        if n > 0 {
            k::caption(ui, "Drag layers in the list to restack them. Right-click a layer to lock it or put it in a group.");
        }
        ui.add_space(10.0);

        let Some(i) = self.selected_layer() else {
            if n > 0 {
                k::caption(ui, "Select a layer to edit it.");
            }
            return;
        };
        if self.params.layers[i].locked {
            k::caption(ui, "This layer is locked, so it can't be moved or changed.");
            ui.add_space(4.0);
            if k::button(ui, "Unlock", Btn::Secondary, true).clicked() {
                self.params.layers[i].locked = false;
            }
            return;
        }
        if self.params.layers[i].text.is_some() {
            self.text_sections(ui, i);
        }
        let mut fit = None;
        let mut stretch_full = false;
        let has_cutout = self.params.masks.iter().any(|m| m.enabled && m.transparent);
        // A layer with Apply Preset on still skips the preset when it's stacked
        // above one that has it off: the list order wins (layers::on_top_from).
        let preset_skipped_for: Option<String> = {
            let shown = self.params.shown_layers();
            let l = &self.params.layers[i];
            (l.graded && !l.behind && !shown[i].graded)
                .then(|| crate::layers::on_top_from(&shown).map(|at| layer_name(&self.params.layers[at])))
                .flatten()
        };
        if self.warp_mode == 2 && !self.params.layers[i].warp.has_mesh() {
            self.params.layers[i].warp.set_grid(3, 3);
        }
        let warp_mode = &mut self.warp_mode;
        let magnet_before = (self.prefs.magnet, self.prefs.magnet_pivot);
        let l = &mut self.params.layers[i];
        let prefs = &mut self.prefs;
        let d = Layer::default();
        if k::section(ui, "Blending", l.opacity < 1.0 || l.blend != Blend::Normal || !l.graded || l.behind || preset_skipped_for.is_some(), |ui| {
            k::slider(ui, "Opacity", &mut l.opacity, 0.0..=1.0, 1.0, Fmt::Amount);
            ui.add_space(2.0);
            let w = ui.available_width();
            let cw = (w - 12.0) / 3.0;
            for row in Blend::ALL.chunks(3) {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    for b in row {
                        if k::chip(ui, vec2(cw, 28.0), b.label(), l.blend == *b).clicked() {
                            l.blend = *b;
                        }
                    }
                });
                ui.add_space(2.0);
            }
            ui.add_space(2.0);
            k::switch_row(ui, "Apply Preset to Layer", &mut l.graded);
            k::caption(ui, "On: the layer is graded with the photo. Off: it sits on top of the finished edit, good for light leaks and textures (try Screen).");
            if let Some(name) = &preset_skipped_for {
                ui.add_space(2.0);
                k::caption(ui, &format!("Skipped here: this layer is stacked above \"{name}\", which has it off, so it's drawn on top of the finished edit too. Move it below \"{name}\" to grade it."));
            }
            ui.add_space(4.0);
            k::switch_row(ui, "Behind Photo", &mut l.behind);
            if l.behind && !has_cutout {
                k::caption(ui, "Nothing is cut out of the photo yet, so this layer is hidden. Cut out an area in the Masks tab (Cut Out → Make Transparent) to let it show through.");
            } else {
                k::caption(ui, "Puts the layer under the photo, where it shows through areas cut out with a mask. Use it to replace a sky or background.");
            }
            ui.add_space(4.0);
        }) {
            l.opacity = d.opacity;
            l.blend = d.blend;
            l.graded = d.graded;
            l.behind = d.behind;
        }
        if k::section(ui, "Transform", l.rotation != 0.0 || l.flip || l.stretch != 1.0 || !l.warp.is_identity(), |ui| {
            field_label(ui, "Handles");
            let mut m = (*warp_mode).min(2) as usize;
            if k::segmented(ui, "warp_mode", &mut m, &["Transform", "Perspective", "Mesh"]) {
                *warp_mode = m as u8;
                if m == 2 && !l.warp.has_mesh() {
                    l.warp.set_grid(3, 3);
                }
            }
            ui.add_space(2.0);
            k::caption(ui, match *warp_mode {
                1 => "Drag the four corners to put the layer in perspective: tilt it back, lay it on a wall or a screen.",
                2 => "Drag the points of the mesh to bend the layer into any shape. Perspective and mesh work together.",
                _ => "Drag to move, corners to scale, side handles to stretch, the blue knob to turn.",
            });
            if *warp_mode == 2 {
                let mut cols = l.warp.cols.max(1) as f32;
                let mut rows = l.warp.rows.max(1) as f32;
                k::slider(ui, "Mesh Columns", &mut cols, 1.0..=8.0, 3.0, Fmt::Px);
                k::slider(ui, "Mesh Rows", &mut rows, 1.0..=8.0, 3.0, Fmt::Px);
                let (c, r) = (cols.round().clamp(1.0, 12.0) as u8, rows.round().clamp(1.0, 12.0) as u8);
                if (c, r) != (l.warp.cols, l.warp.rows) {
                    l.warp.set_grid(c, r);
                }
            }
            if !l.warp.is_identity() && k::button(ui, "Reset Bend", Btn::Plain, true).on_hover_text("Undo the perspective and mesh").clicked() {
                let (cols, rows, mesh) = (l.warp.cols, l.warp.rows, l.warp.has_mesh());
                l.warp = crate::layers::Warp::default();
                if mesh {
                    l.warp.set_grid(cols, rows);
                }
            }
            ui.add_space(6.0);
            k::slider(ui, "Position X", &mut l.x, -0.5..=1.5, 0.5, Fmt::Signed);
            k::slider(ui, "Position Y", &mut l.y, -0.5..=1.5, 0.5, Fmt::Signed);
            let mut pct = l.scale * 100.0;
            k::slider(ui, "Size (% of long edge)", &mut pct, 1.0..=300.0, 50.0, Fmt::Px);
            l.scale = pct / 100.0;
            k::slider(ui, "Stretch Vertically", &mut l.stretch, 0.1..=4.0, 1.0, Fmt::Amount);
            k::slider(ui, "Rotation", &mut l.rotation, -180.0..=180.0, 0.0, Fmt::Deg);
            k::switch_row(ui, "Flip Horizontal", &mut l.flip);
            ui.add_space(4.0);
            k::switch_row(ui, "Magnet", &mut prefs.magnet);
            k::caption(ui, "Pulls the layer flush against other layers as you move, scale, stretch or turn it. Hold Ctrl to place freely.");
            if prefs.magnet {
                k::switch_row(ui, "Auto Pivot", &mut prefs.magnet_pivot);
                k::caption(ui, "The layer turns to match the one it snaps to, and scaling keeps the side touching it in place.");
            }
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if k::button(ui, "Fit", Btn::Secondary, true).clicked() {
                    fit = Some(false);
                }
                if k::button(ui, "Fill", Btn::Secondary, true).clicked() {
                    fit = Some(true);
                }
                if k::button(ui, "Stretch", Btn::Secondary, true).on_hover_text("Stretch to every side of the canvas").clicked() {
                    stretch_full = true;
                }
            });
            ui.add_space(4.0);
        }) {
            l.rotation = 0.0;
            l.flip = false;
            l.stretch = 1.0;
            l.warp = crate::layers::Warp::default();
        }
        let l = &mut self.params.layers[i];
        if k::section(ui, "Crop", l.is_cropped(), |ui| {
            k::caption(ui, "Cut the layer down to part of itself. What stays keeps its place on the canvas.");
            ui.add_space(4.0);
            let mut cut = [l.crop[0], l.crop[1], 1.0 - l.crop[2], 1.0 - l.crop[3]];
            for (v, name) in cut.iter_mut().zip(["Left", "Top", "Right", "Bottom"]) {
                k::slider(ui, name, v, 0.0..=1.0, 0.0, Fmt::Amount);
            }
            // a side can't pass the opposite one
            cut[0] = cut[0].clamp(0.0, 0.99 - cut[2].clamp(0.0, 0.99));
            cut[1] = cut[1].clamp(0.0, 0.99 - cut[3].clamp(0.0, 0.99));
            cut[2] = cut[2].clamp(0.0, 0.99 - cut[0]);
            cut[3] = cut[3].clamp(0.0, 0.99 - cut[1]);
            l.crop = [cut[0], cut[1], 1.0 - cut[2], 1.0 - cut[3]];
            ui.add_space(4.0);
        }) {
            l.crop = crate::layers::FULL;
        }
        let l = &mut self.params.layers[i];
        let mut open_in = None;
        if k::section(ui, "Adjust, Effects & Glitch", l.has_look(), |ui| {
            k::caption(ui, "Give this layer its own exposure, colour, effects and glitches. They change only the layer, not the photo under it.");
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                for (label, tab) in [("Adjust", Tab::Adjust), ("Effects", Tab::Effects), ("Glitch", Tab::Glitch)] {
                    if k::button(ui, label, Btn::Secondary, true).on_hover_text(format!("Open the {label} tab with Apply To set to this layer")).clicked() {
                        open_in = Some(tab);
                    }
                }
            });
            ui.add_space(4.0);
        }) {
            l.adj = Default::default();
            l.fx = Default::default();
        }
        if let Some(tab) = open_in {
            self.target = Target::Layer(i);
            self.tab = TABS.iter().position(|t| t.0 == tab).unwrap_or(self.tab);
        }
        if (self.prefs.magnet, self.prefs.magnet_pivot) != magnet_before {
            self.persist();
        }
        if let Some(fill) = fit {
            self.fit_layer(i, fill);
        }
        if stretch_full {
            self.stretch_layer(i);
        }
        ui.add_space(4.0);
        if k::button(ui, "Delete Layer", Btn::Plain, true).clicked() {
            self.remove_layer(i);
        }
    }

    /// Delete layer `i`, keeping Apply To on the same layer (or the whole photo).
    fn remove_layer(&mut self, i: usize) {
        self.params.layers.remove(i);
        self.layer_sel = None;
        self.target = self.target.remap_layer(|t| if t == i { None } else if t > i { Some(t - 1) } else { Some(t) });
        // hidden sliders of layers are keyed by position
        self.hidden.retain(|k| !k.starts_with('#'));
    }

    fn add_mask(&mut self, kind: u8) {
        let c = self.params.crop;
        let (fw, fh) = self.frame_dims();
        let l = fw.max(fh);
        let (cx, cy) = ((c[0] + c[2]) * 0.5, (c[1] + c[3]) * 0.5);
        let (cw, ch) = ((c[2] - c[0]) * fw / l, (c[3] - c[1]) * fh / l);
        let (shape, refine, name) = match kind {
            0 => (Shape::Linear { a: [cx, c[1] + (c[3] - c[1]) * 0.08], b: [cx, c[1] + (c[3] - c[1]) * 0.5] }, Refine::None, "Linear"),
            1 => (Shape::Radial { c: [cx, cy], rx: cw * 0.28, ry: ch * 0.32, angle: 0.0, feather: 0.6 }, Refine::None, "Radial"),
            2 => (Shape::Brush { strokes: Vec::new() }, Refine::None, "Brush"),
            3 => (Shape::Everything, Refine::Luminance, "Luminance"),
            5 => (Shape::Object { seeds: Vec::new(), threshold: 0.25, connected: true, smooth: 0.3, feather: 0.15 }, Refine::None, "Object"),
            _ => (Shape::Everything, Refine::Color, "Color"),
        };
        let n = self.params.masks.iter().filter(|m| m.name.starts_with(name)).count() + 1;
        self.params.masks.push(Mask { name: format!("{name} {n}"), shape, refine, ..Mask::default() });
        self.mask_sel = Some(self.params.masks.len() - 1);
        self.overlay_hold = true;
        self.picking_hue = false;
    }

    /// Delete mask `i`, keeping Apply To on the same mask (or the whole photo).
    fn remove_mask(&mut self, i: usize) {
        self.params.masks.remove(i);
        self.mask_sel = None;
        self.target = self.target.remap_mask(|t| if t == i { None } else if t > i { Some(t - 1) } else { Some(t) });
        // hidden sliders of masks are keyed by position
        self.hidden.retain(|k| !k.starts_with('@'));
    }

    fn tab_masks(&mut self, ui: &mut Ui) {
        if self.doc.is_none() {
            k::caption(ui, "Open a photo to add masks.");
            return;
        }
        k::caption(ui, "Masks adjust part of the photo. Add one, shape it on the canvas, then adjust.");
        ui.add_space(8.0);

        // --- add -----------------------------------------------------------
        let w = ui.available_width();
        let mut add = None;
        for row in [&[("Linear", 0u8), ("Radial", 1), ("Brush", 2)][..], &[("Object", 5), ("Luminance", 3), ("Color", 4)][..]] {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let cw = (w - 6.0 * (row.len() - 1) as f32) / row.len() as f32;
                for (label, kind) in row {
                    if k::chip(ui, vec2(cw, 30.0), &format!("+ {label}"), false).clicked() {
                        add = Some(*kind);
                    }
                }
            });
            ui.add_space(2.0);
        }
        if let Some(kind) = add {
            self.add_mask(kind);
        }
        ui.add_space(10.0);

        // --- list ----------------------------------------------------------
        if self.params.masks.is_empty() {
            k::caption(ui, "No masks yet.");
            return;
        }
        enum Act {
            Select(usize),
            Toggle(usize),
            Duplicate(usize),
            Invert(usize),
            Up(usize),
            Down(usize),
            Delete(usize),
            Rename(usize),
            Color(usize, u8),
        }
        let mut act = None;
        let mut renamed = None;
        let sel = self.selected_mask();
        let n = self.params.masks.len();
        egui::Frame::NONE.fill(crate::glass::card()).corner_radius(CornerRadius::same(12)).inner_margin(egui::Margin::same(4)).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            for (i, m) in self.params.masks.iter().enumerate() {
                let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 34.0), Sense::click());
                let pressed = resp.is_pointer_button_down_on();
                let bg = if sel == Some(i) {
                    Color32::from_rgba_unmultiplied(10, 132, 255, 70)
                } else if pressed {
                    k::FILL_HI
                } else if resp.hovered() {
                    k::FILL
                } else {
                    Color32::TRANSPARENT
                };
                ui.painter().rect_filled(r, CornerRadius::same(8), bg);
                // visibility dot
                let dot = pos2(r.left() + 16.0, r.center().y);
                let dot_r = Rect::from_center_size(dot, vec2(24.0, 24.0));
                let dresp = ui.interact(dot_r, ui.scope_id().with(("mask_dot", i)), Sense::click());
                let dot_col = label_color(m.color).unwrap_or(k::ACCENT);
                if m.enabled {
                    ui.painter().circle_filled(dot, 5.0, dot_col);
                } else {
                    ui.painter().circle_stroke(dot, 5.0, Stroke::new(1.5, label_color(m.color).unwrap_or(k::LABEL3)));
                }
                let dresp = dresp.on_hover_text(if m.enabled { "Hide mask" } else { "Show mask" });
                let col = if m.enabled { k::LABEL } else { k::LABEL3 };
                match &mut self.renaming {
                    Some((Rename::Mask(j), buf, focus)) if *j == i => match rename_field(ui, r, buf, focus) {
                        RenameOutcome::Editing => {}
                        RenameOutcome::Commit(name) => renamed = Some((i, Some(name))),
                        RenameOutcome::Cancel => renamed = Some((i, None)),
                    },
                    _ => {
                        let mut uses: Vec<&str> = Vec::new();
                        if m.invert {
                            uses.push("Inverted");
                        }
                        if m.transparent {
                            uses.push("Cut Out");
                        }
                        if !m.adj.is_identity() {
                            uses.push("Edited");
                        }
                        if m.fx.has_effects() || m.fx.has_glow() {
                            uses.push("Effects");
                        }
                        if m.fx.has_glitch() {
                            uses.push("Glitch");
                        }
                        let tag = if uses.is_empty() { "No edits".to_string() } else { uses.join(" · ") };
                        let tag = ui.painter().layout_no_wrap(tag, k::font(11.0), k::LABEL3);
                        let tag_x = r.right() - 10.0 - tag.size().x;
                        ui.painter().galley(pos2(tag_x, r.center().y - tag.size().y / 2.0), tag, k::LABEL3);
                        let name = elided(ui, &m.name, k::font(13.0), col, tag_x - 10.0 - (r.left() + 32.0));
                        let full = name.elided;
                        ui.painter().galley(pos2(r.left() + 32.0, r.center().y - name.size().y / 2.0), name, col);
                        let resp = if full { resp.clone().on_hover_text(&m.name) } else { resp.clone() };
                        if resp.double_clicked() && !dresp.hovered() {
                            act = Some(Act::Rename(i));
                        }
                    }
                }
                if dresp.clicked() {
                    act = Some(Act::Toggle(i));
                } else if resp.clicked() && act.is_none() {
                    act = Some(Act::Select(i));
                }
                resp.context_menu(|ui| {
                    if ui.button("Rename").clicked() {
                        act = Some(Act::Rename(i));
                    }
                    if let Some(c) = color_menu(ui, m.color) {
                        act = Some(Act::Color(i, c));
                    }
                    ui.separator();
                    if ui.button("Duplicate").clicked() {
                        act = Some(Act::Duplicate(i));
                    }
                    if ui.button("Invert").clicked() {
                        act = Some(Act::Invert(i));
                    }
                    if i > 0 && ui.button("Move Up").clicked() {
                        act = Some(Act::Up(i));
                    }
                    if i + 1 < n && ui.button("Move Down").clicked() {
                        act = Some(Act::Down(i));
                    }
                    if ui.button("Delete").clicked() {
                        act = Some(Act::Delete(i));
                    }
                });
            }
        });
        // the list changes shape: hidden sliders of masks are keyed by position
        if matches!(act, Some(Act::Duplicate(_) | Act::Up(_) | Act::Down(_) | Act::Delete(_))) {
            self.hidden.retain(|k| !k.starts_with('@'));
        }
        let masks = &mut self.params.masks;
        match act {
            Some(Act::Select(i)) => {
                if self.mask_sel != Some(i) {
                    self.overlay_hold = true;
                }
                self.mask_sel = Some(i);
                self.picking_hue = false;
            }
            Some(Act::Toggle(i)) => masks[i].enabled = !masks[i].enabled,
            Some(Act::Duplicate(i)) => {
                let mut m = masks[i].clone();
                m.name = format!("{} copy", m.name);
                masks.insert(i + 1, m);
                self.mask_sel = Some(i + 1);
                self.target = self.target.remap_mask(|t| Some(if t > i { t + 1 } else { t }));
            }
            Some(Act::Invert(i)) => masks[i].invert = !masks[i].invert,
            Some(Act::Up(i)) => {
                masks.swap(i, i - 1);
                self.mask_sel = Some(i - 1);
                self.target = self.target.remap_mask(|t| Some(if t == i { i - 1 } else if t == i - 1 { i } else { t }));
            }
            Some(Act::Down(i)) => {
                masks.swap(i, i + 1);
                self.mask_sel = Some(i + 1);
                self.target = self.target.remap_mask(|t| Some(if t == i { i + 1 } else if t == i + 1 { i } else { t }));
            }
            Some(Act::Delete(i)) => self.remove_mask(i),
            Some(Act::Rename(i)) => self.renaming = Some((Rename::Mask(i), masks[i].name.clone(), true)),
            Some(Act::Color(i, c)) => masks[i].color = c,
            None => {}
        }
        if let Some((i, name)) = renamed {
            if let Some(name) = name.filter(|n| !n.is_empty())
                && let Some(m) = self.params.masks.get_mut(i)
            {
                m.name = name;
            }
            self.renaming = None;
        }
        k::caption(ui, "Double-click a mask to rename it; right-click for colour and more. Masks apply top to bottom.");
        ui.add_space(10.0);

        // --- selected mask ---------------------------------------------------
        let Some(i) = self.selected_mask() else {
            k::caption(ui, "Select a mask to edit it.");
            return;
        };
        let m = &mut self.params.masks[i];

        if k::section(ui, "Shape", m.invert || m.amount < 1.0, |ui| {
            match &mut m.shape {
                Shape::Linear { .. } => {
                    k::caption(ui, "Drag the end points on the photo; the effect fades from the first line to the second. Drag the blue pin to move it.");
                }
                Shape::Radial { feather, .. } => {
                    k::caption(ui, "Drag the blue pin to move, the white handles to resize and rotate.");
                    ui.add_space(4.0);
                    k::slider(ui, "Feather", feather, 0.0..=1.0, 0.6, Fmt::Amount);
                }
                Shape::Brush { strokes } => {
                    let mut idx = self.brush_erase as usize;
                    if k::segmented(ui, "brush_mode", &mut idx, &["Paint", "Erase"]) {
                        self.brush_erase = idx == 1;
                    }
                    ui.add_space(4.0);
                    k::slider(ui, "Size", &mut self.brush_size, 0.0..=1.0, 0.45, Fmt::Amount);
                    k::slider(ui, "Feather", &mut self.brush_feather, 0.0..=1.0, 0.6, Fmt::Amount);
                    k::slider(ui, "Flow", &mut self.brush_flow, 0.05..=1.0, 1.0, Fmt::Amount);
                    ui.horizontal(|ui| {
                        k::caption(ui, &format!("{} stroke{}", strokes.len(), if strokes.len() == 1 { "" } else { "s" }));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if k::button(ui, "Clear", Btn::Plain, !strokes.is_empty()).clicked() {
                                strokes.clear();
                            }
                        });
                    });
                    k::caption(ui, "Paint on the photo. Hold Alt to erase, [ and ] to resize, Space to pan.");
                }
                Shape::Everything => {
                    k::caption(ui, "Covers the whole photo, narrowed by the range below.");
                }
                Shape::Object { seeds, threshold, connected, smooth, feather } => {
                    k::caption(ui, "Click the subject on the photo. + points add to the selection, − points mark where it should not go.");
                    ui.add_space(4.0);
                    let mut mi = self.seed_remove as usize;
                    if k::segmented(ui, "obj_points", &mut mi, &["+ Add", "− Remove"]) {
                        self.seed_remove = mi == 1;
                    }
                    k::caption(ui, "Alt+click places the other kind. Click a point (or right-click it) to delete it.");
                    ui.add_space(4.0);
                    let before = (*threshold, *connected, *smooth);
                    k::slider(ui, "Threshold", threshold, 0.0..=1.0, 0.25, Fmt::Amount);
                    let mut ci = (!*connected) as usize;
                    if k::segmented(ui, "obj_mode", &mut ci, &["Connected", "Anywhere"]) {
                        *connected = ci == 0;
                    }
                    ui.add_space(4.0);
                    k::slider(ui, "Smooth Edges", smooth, 0.0..=1.0, 0.3, Fmt::Amount);
                    k::slider(ui, "Feather", feather, 0.0..=1.0, 0.15, Fmt::Amount);
                    if before != (*threshold, *connected, *smooth) {
                        self.overlay_hold = true;
                    }
                    ui.horizontal(|ui| {
                        k::caption(ui, &format!("{} point{}", seeds.len(), if seeds.len() == 1 { "" } else { "s" }));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if k::button(ui, "Clear", Btn::Plain, !seeds.is_empty()).clicked() {
                                seeds.clear();
                            }
                            if k::button(ui, "Undo Point", Btn::Plain, !seeds.is_empty()).clicked() {
                                seeds.pop();
                            }
                        });
                    });
                    k::caption(ui, "Connected follows the object to its edges; Anywhere picks up the same colour all over.");
                }
            }
            ui.add_space(4.0);
            k::slider(ui, "Amount", &mut m.amount, 0.0..=1.0, 1.0, Fmt::Amount);
            k::switch_row(ui, "Invert", &mut m.invert);
            // reflects what's on screen: switching it off also ends the hold
            let mut visible = self.show_overlay || self.overlay_hold;
            if k::switch_row(ui, "Show Overlay", &mut visible).changed() {
                self.show_overlay = visible;
                self.overlay_hold = false;
            }
            k::caption(ui, "The red overlay stays up while you shape the mask and hides when you adjust. Hold O to peek.");
            ui.add_space(4.0);
        }) {
            m.invert = false;
            m.amount = 1.0;
        }

        let d = Mask::default();
        let range_mod = m.refine != Refine::None;
        if k::section(ui, "Range", range_mod, |ui| {
            let mut idx = match m.refine {
                Refine::None => 0,
                Refine::Luminance => 1,
                Refine::Color => 2,
            };
            if k::segmented(ui, "mask_refine", &mut idx, &["All", "Luminance", "Color"]) {
                m.refine = [Refine::None, Refine::Luminance, Refine::Color][idx];
                self.overlay_hold = true;
            }
            ui.add_space(4.0);
            match m.refine {
                Refine::None => k::caption(ui, "Limit the mask to a band of brightness or a colour."),
                Refine::Luminance => {
                    k::slider(ui, "From", &mut m.lum_low, 0.0..=1.0, d.lum_low, Fmt::Amount);
                    k::slider(ui, "To", &mut m.lum_high, 0.0..=1.0, d.lum_high, Fmt::Amount);
                    k::slider(ui, "Smoothness", &mut m.lum_soft, 0.0..=0.5, d.lum_soft, Fmt::Amount);
                }
                Refine::Color => {
                    k::slider(ui, "Hue", &mut m.hue, 0.0..=360.0, d.hue, Fmt::Deg);
                    hue_strip(ui);
                    k::slider(ui, "Range", &mut m.hue_range, 0.0..=180.0, d.hue_range, Fmt::Deg);
                    k::slider(ui, "Smoothness", &mut m.hue_soft, 0.0..=90.0, d.hue_soft, Fmt::Deg);
                    ui.add_space(2.0);
                    // turns blue while it waits for a click on the photo
                    let (label, kind) = if self.picking_hue { ("Click a Colour on the Photo…", Btn::Primary) } else { ("Pick from Photo", Btn::Secondary) };
                    if k::button(ui, label, kind, true).clicked() {
                        self.picking_hue = !self.picking_hue;
                    }
                    if self.picking_hue {
                        k::caption(ui, "Esc cancels.");
                    }
                }
            }
            ui.add_space(4.0);
        }) {
            m.refine = Refine::None;
            m.lum_low = d.lum_low;
            m.lum_high = d.lum_high;
            m.lum_soft = d.lum_soft;
            m.hue = d.hue;
            m.hue_range = d.hue_range;
            m.hue_soft = d.hue_soft;
        }

        if k::section(ui, "Cut Out", m.transparent, |ui| {
            k::switch_row(ui, "Make Transparent", &mut m.transparent);
            k::caption(ui, "Removes this area from the picture. To remove a background, select the subject, turn on Invert, then this.");
            k::caption(ui, "Export as PNG, TIFF or WebP to keep the transparency. JPEG fills it with white.");
            ui.add_space(4.0);
        }) {
            m.transparent = false;
        }

        let a = &mut m.adj;
        let adj_before = a.clone();
        let h = &mut Hider::new(&mut self.hidden, Target::Mask(i), "adj");
        let mut open_in = None;
        let reset_adj = k::section(ui, "Adjustments", !a.is_identity(), |ui| {
            eye!(h, ui, a.exposure, "Exposure", -2.0..=2.0, 0.0, Fmt::Ev);
            eye!(h, ui, a.contrast, "Contrast", -1.0..=1.0, 0.0, Fmt::Signed);
            eye!(h, ui, a.highlights, "Highlights", -1.0..=1.0, 0.0, Fmt::Signed);
            eye!(h, ui, a.shadows, "Shadows", -1.0..=1.0, 0.0, Fmt::Signed);
            eye!(h, ui, a.temperature, "Temperature", -1.0..=1.0, 0.0, Fmt::Signed);
            eye!(h, ui, a.tint, "Tint", -1.0..=1.0, 0.0, Fmt::Signed);
            eye!(h, ui, a.saturation, "Saturation", -1.0..=1.0, 0.0, Fmt::Signed);
            eye!(h, ui, a.sharpness, "Sharpness", -1.0..=1.0, 0.0, Fmt::Signed);
            eye!(h, ui, a.tone, "Color", 0.0..=1.0, 0.0, Fmt::Amount);
            if a.tone > 0.0 {
                eye!(h, ui, a.tone_hue, "Color Hue", 0.0..=360.0, 35.0, Fmt::Deg);
                hue_strip(ui);
            }
            ui.add_space(6.0);
            k::caption(ui, "More for this mask (whites, blacks, fade, split tone, effects, glitches):");
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                for (label, tab) in [("Adjust", Tab::Adjust), ("Effects", Tab::Effects), ("Glitch", Tab::Glitch)] {
                    if k::button(ui, label, Btn::Secondary, true).on_hover_text(format!("Open the {label} tab with Apply To set to this mask")).clicked() {
                        open_in = Some(tab);
                    }
                }
            });
            ui.add_space(4.0);
        });
        if reset_adj {
            *a = Local::default();
        }
        // adjusting means the shape is done: let the picture show through
        if *a != adj_before {
            self.overlay_hold = false;
        }
        if let Some(tab) = open_in {
            self.target = Target::Mask(i);
            self.tab = TABS.iter().position(|t| t.0 == tab).unwrap_or(self.tab);
            self.overlay_hold = false;
        }

        ui.add_space(4.0);
        if k::button(ui, "Delete Mask", Btn::Plain, true).clicked() {
            self.remove_mask(i);
        }
    }

    fn tab_retouch(&mut self, ui: &mut Ui) {
        if self.doc.is_none() {
            k::caption(ui, "Open a photo to retouch it.");
            return;
        }
        k::caption(ui, "Paint over something to cover it with another part of the photo.");
        ui.add_space(8.0);
        k::section(ui, "Clone", false, |ui| {
            k::caption(ui, "1. Ctrl+click the spot to copy from (or use the button).");
            k::caption(ui, "2. Paint over what you want to remove. The green circle shows what is being copied, and it follows the brush at the same distance.");
            ui.add_space(6.0);
            // the button grows while waiting for the click, so the status sits below it
            let (label, kind) = if self.clone_pick_source { ("Click Where to Copy From…", Btn::Primary) } else { ("Choose Source", Btn::Secondary) };
            if k::button(ui, label, kind, true).clicked() {
                self.clone_pick_source = !self.clone_pick_source;
            }
            k::caption(
                ui,
                match (self.clone_pick_source, self.clone_source.is_some()) {
                    (true, _) => "Esc cancels.",
                    (false, true) => "Source set. Ctrl+click again to choose another.",
                    (false, false) => "No source yet.",
                },
            );
            ui.add_space(6.0);
            k::slider(ui, "Size", &mut self.clone_size, 0.0..=1.0, 0.35, Fmt::Amount);
            k::slider(ui, "Feather", &mut self.clone_feather, 0.0..=1.0, 0.5, Fmt::Amount);
            k::slider(ui, "Opacity", &mut self.clone_opacity, 0.05..=1.0, 1.0, Fmt::Amount);
            let n = self.params.retouch.len();
            ui.horizontal(|ui| {
                k::caption(ui, &format!("{n} stroke{}", if n == 1 { "" } else { "s" }));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if k::button(ui, "Clear", Btn::Plain, n > 0).clicked() {
                        self.params.retouch.clear();
                    }
                    if k::button(ui, "Undo Stroke", Btn::Plain, n > 0).clicked() {
                        self.params.retouch.pop();
                    }
                });
            });
            k::caption(ui, "[ and ] resize the brush. Hold Space to pan.");
            ui.add_space(4.0);
        });
    }

    fn tab_crop(&mut self, ui: &mut Ui) {
        let (fw, fh) = self.frame_dims();
        let p = &mut self.params;
        k::caption(ui, "Drag the corners or edges on the photo. Leave this tab to see the result.");
        ui.add_space(6.0);
        if k::section(ui, "Crop", modified!(p, aspect, crop) || p.crop != pipeline::FULL_CROP, |ui| {
            let w = ui.available_width();
            let cw = (w - 12.0) / 3.0;
            let mut refit = false;
            for row in Aspect::ALL.chunks(3) {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    for a in row {
                        let sel = p.aspect == *a;
                        let (r, resp) = ui.allocate_exact_size(vec2(cw, 30.0), Sense::click());
                        let pressed = resp.is_pointer_button_down_on();
                        let bg = if sel {
                            Color32::from_rgb(99, 99, 104)
                        } else if pressed {
                            k::FILL_HI
                        } else {
                            k::FILL
                        };
                        ui.painter().rect_filled(r, CornerRadius::same(8), bg);
                        ui.painter().text(
                            r.center(),
                            Align2::CENTER_CENTER,
                            a.label(p.aspect_portrait),
                            if sel { k::font_semibold(12.0) } else { k::font(12.0) },
                            if sel { k::LABEL } else { k::LABEL2 },
                        );
                        if resp.clicked() {
                            p.aspect = *a;
                            refit = true;
                        }
                    }
                });
                ui.add_space(2.0);
            }
            if p.aspect.orientable() {
                ui.add_space(4.0);
                let mut idx = p.aspect_portrait as usize;
                if k::segmented(ui, "crop_orient", &mut idx, &["Landscape", "Portrait"]) {
                    p.aspect_portrait = idx == 1;
                    refit = true;
                }
            }
            if refit && let Some(r) = p.aspect.ratio(fw, fh, p.aspect_portrait) {
                p.crop = pipeline::fit_ratio(p.crop, r, fw, fh);
            }
            ui.add_space(4.0);
        }) {
            p.crop = pipeline::FULL_CROP;
            p.aspect = Aspect::Free;
        }

        if k::section(ui, "Orientation", modified!(p, rotate, flip_h, straighten), |ui| {
            k::slider(ui, "Straighten", &mut p.straighten, -45.0..=45.0, 0.0, Fmt::Deg);
            ui.add_space(4.0);
            let mut line_on = self.horizon.is_some();
            if k::switch_row(ui, "Horizon Line", &mut line_on).changed() {
                self.horizon = line_on.then_some(Horizon { c: [0.5, 0.5], angle: 0.0 });
            }
            if let Some(h) = &mut self.horizon {
                k::caption(ui, "Drag the middle of the yellow line to move it up or down, and its ends to tilt it. Lay it along the horizon, or at any angle you want level, then press Level Photo.");
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let tilted = h.angle.abs() > 0.01f32.to_radians();
                    if k::button(ui, "Level Photo", Btn::Primary, tilted).clicked() {
                        // turning the photo by the line's tilt brings the line level
                        p.straighten = (p.straighten - h.angle.to_degrees()).clamp(-45.0, 45.0);
                        h.angle = 0.0;
                    }
                    if k::button(ui, "Reset Line", Btn::Plain, *h != Horizon { c: [0.5, 0.5], angle: 0.0 }).clicked() {
                        *h = Horizon { c: [0.5, 0.5], angle: 0.0 };
                    }
                });
            }
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                // the crop rotates with the photo
                if k::button(ui, "Rotate Left", Btn::Secondary, true).clicked() {
                    p.rotate = (p.rotate + 3) % 4;
                    let c = p.crop;
                    p.crop = [c[1], 1.0 - c[2], c[3], 1.0 - c[0]];
                    p.aspect_portrait = !p.aspect_portrait;
                }
                if k::button(ui, "Rotate Right", Btn::Secondary, true).clicked() {
                    p.rotate = (p.rotate + 1) % 4;
                    let c = p.crop;
                    p.crop = [1.0 - c[3], c[0], 1.0 - c[1], c[2]];
                    p.aspect_portrait = !p.aspect_portrait;
                }
            });
            ui.add_space(4.0);
            if k::switch_row(ui, "Flip Horizontal", &mut p.flip_h).changed() {
                let c = p.crop;
                p.crop = [1.0 - c[2], c[1], 1.0 - c[0], c[3]];
            }
        }) {
            reset!(p, rotate, flip_h, straighten);
        }

        if k::section(ui, "Border", modified!(p, border, border_white), |ui| {
            k::slider(ui, "Width", &mut p.border, 0.0..=1.0, 0.0, Fmt::Amount);
            let mut idx = if p.border_white { 0 } else { 1 };
            if k::segmented(ui, "border_col", &mut idx, &["White", "Black"]) {
                p.border_white = idx == 0;
            }
            ui.add_space(4.0);
        }) {
            reset!(p, border, border_white);
        }

        let guides_on = self.guide_thirds || self.guide_golden;
        if k::section(ui, "Guides", guides_on, |ui| {
            let a = k::switch_row(ui, "Rule of Thirds", &mut self.guide_thirds).changed();
            let b = k::switch_row(ui, "Golden Ratio", &mut self.guide_golden).changed();
            if a || b {
                self.persist();
            }
            k::caption(ui, "The rule-of-thirds grid always shows while cropping. These switches show guides in every tab. Guides are never exported.");
            ui.add_space(4.0);
        }) {
            self.guide_thirds = false;
            self.guide_golden = false;
            self.persist();
        }
    }
}

fn hue_strip(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 6.0), Sense::hover());
    let r = Rect::from_min_max(pos2(rect.left() + 2.0, rect.top()), pos2(rect.right() - 2.0, rect.bottom()));
    let mut mesh = egui::Mesh::default();
    let n = 36;
    for i in 0..=n {
        let t = i as f32 / n as f32;
        let x = r.left() + t * r.width();
        let c = egui::ecolor::Hsva::new(t, 0.65, 0.9, 1.0);
        let col: Color32 = c.into();
        mesh.colored_vertex(pos2(x, r.top()), col);
        mesh.colored_vertex(pos2(x, r.bottom()), col);
        if i > 0 {
            let b = (i as u32) * 2;
            mesh.add_triangle(b - 2, b - 1, b);
            mesh.add_triangle(b - 1, b, b + 1);
        }
    }
    ui.painter().add(egui::Shape::mesh(mesh));
    ui.add_space(2.0);
}

// ---------------------------------------------------------------------------
// Export sheet
// ---------------------------------------------------------------------------

impl App {
    fn export_sheet(&mut self, ctx: &egui::Context) {
        let n_hidden = self.hidden.len();
        let t = k::spring(ctx, Id::unique("sheet"), if self.export_open { 1.0 } else { 0.0 }, 1.0, 0.32);
        if t < 0.005 {
            return;
        }
        let Some(doc) = &self.doc else { return };
        let screen = ctx.content_rect();

        // scrim: dims the work behind and catches clicks
        egui::Area::new(Id::unique("scrim"))
            .order(egui::Order::Foreground)
            .fixed_pos(screen.min)
            .show(ctx, |ui| {
                let resp = ui.allocate_rect(screen, Sense::click());
                ui.painter().rect_filled(screen, 0.0, Color32::from_black_alpha((130.0 * t) as u8));
                if resp.clicked() && !self.exporting {
                    self.export_open = false;
                }
            });

        let width = 440.0;
        // the sheet descends from the toolbar and returns the same way
        let top = screen.top() + 64.0 - (1.0 - t) * 28.0;
        let (full_w, full_h) = (doc.full.width(), doc.full.height());
        let scale = self.export.scale_for(full_w, full_h);
        let (ow, oh) = pipeline::output_size(
            (full_w as f32 * scale).round() as usize,
            (full_h as f32 * scale).round() as usize,
            &self.params,
        );
        let has_icc = doc.icc.is_some();
        let has_exif = doc.exif.is_some();
        let frames = doc.anim.as_ref().map(|a| a.len());
        let long_max = (full_w.max(full_h) as f32 * 2.0).max(1000.0);
        let mut do_export = false;
        let mut cancel = false;

        egui::Area::new(Id::unique("export_sheet"))
            .order(egui::Order::Tooltip)
            .fixed_pos(pos2(screen.center().x - width / 2.0, top))
            .show(ctx, |ui| {
                ui.multiply_opacity(t);
                egui::Frame::NONE
                    .fill(crate::glass::area_backdrop(ui, 16.0, Color32::from_rgb(34, 34, 37)))
                    .corner_radius(CornerRadius::same(16))
                    .stroke(Stroke::new(1.0, Color32::from_white_alpha(18)))
                    .shadow(egui::Shadow { offset: [0, 18], blur: 50, spread: 0, color: Color32::from_black_alpha(140) })
                    .inner_margin(egui::Margin::same(20))
                    .show(ui, |ui| {
                        ui.set_width(width - 40.0);
                        ui.label(egui::RichText::new("Export").font(k::font_semibold(17.0)));
                        ui.label(egui::RichText::new(&doc.name).size(12.0).color(k::LABEL3));
                        ui.add_space(14.0);

                        let s = &mut self.export;
                        field_label(ui, "Format");
                        let mut fi = Format::ALL.iter().position(|f| *f == s.format).unwrap_or(0);
                        if k::segmented(ui, "fmt", &mut fi, &["JPEG", "PNG", "TIFF", "WebP", "GIF"]) {
                            s.format = Format::ALL[fi];
                        }
                        if frames.is_some() && s.format != Format::Gif {
                            k::caption(ui, "Only the frame on screen is exported. Choose GIF to export the whole animation.");
                        }
                        ui.add_space(8.0);
                        match s.format {
                            Format::Jpeg => {
                                k::slider(ui, "Quality", &mut s.quality, 0.5..=1.0, 0.92, Fmt::Amount);
                            }
                            Format::Png | Format::Tiff => {
                                field_label(ui, "Bit Depth");
                                let mut d = s.depth16 as usize;
                                if k::segmented(ui, "depth", &mut d, &["8-bit", "16-bit"]) {
                                    s.depth16 = d == 1;
                                }
                                ui.add_space(8.0);
                            }
                            Format::Webp => {
                                k::caption(ui, "Lossless, 8-bit.");
                                ui.add_space(8.0);
                            }
                            Format::Gif => {
                                match frames {
                                    Some(n) => {
                                        k::caption(ui, &format!("Animated: all {n} frames, with the edit applied to each, looping."));
                                        k::switch_row(ui, "New Seed Every Frame", &mut s.reseed_frames);
                                        k::caption(ui, "Grain and glitches change from frame to frame, so they flicker like film.");
                                    }
                                    None => k::caption(ui, "256 colours per frame. Cut-out areas stay transparent."),
                                }
                                ui.add_space(4.0);
                                field_label(ui, "Colors");
                                let mut q = match s.gif_speed {
                                    0..=4 => 0,
                                    5..=15 => 1,
                                    _ => 2,
                                };
                                if k::segmented(ui, "gif_q", &mut q, &["Best", "Balanced", "Fast"]) {
                                    s.gif_speed = [1, 10, 25][q];
                                }
                                ui.add_space(8.0);
                            }
                        }

                        field_label(ui, "Size");
                        k::segmented(ui, "size", &mut s.size_mode, &["Original", "Long Edge", "Percent"]);
                        ui.add_space(4.0);
                        match s.size_mode {
                            1 => {
                                k::slider(ui, "Long Edge (px)", &mut s.long_edge, 256.0..=long_max, 3000.0, Fmt::Px);
                                s.long_edge = s.long_edge.round();
                            }
                            2 => {
                                k::slider(ui, "Scale (%)", &mut s.percent, 0.1..=2.0, 1.0, Fmt::Amount);
                            }
                            _ => {}
                        }
                        ui.add_space(8.0);

                        field_label(ui, "Output Sharpening");
                        k::segmented(ui, "sharp", &mut s.sharpen, &["Off", "Low", "Standard", "High"]);
                        ui.add_space(10.0);

                        let mut meta = s.keep_metadata && s.format.supports_metadata() && has_exif;
                        ui.add_enabled_ui(s.format.supports_metadata() && has_exif, |ui| {
                            if k::switch_row(ui, "Keep EXIF Metadata", &mut meta).changed() {
                                s.keep_metadata = meta;
                            }
                        });
                        let mut icc = s.keep_icc && has_icc && s.format != Format::Webp;
                        ui.add_enabled_ui(has_icc && s.format != Format::Webp, |ui| {
                            if k::switch_row(ui, "Embed Color Profile", &mut icc).changed() {
                                s.keep_icc = icc;
                            }
                        });
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("File Suffix").size(13.0).color(k::LABEL2));
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.add(
                                    egui::TextEdit::singleline(&mut s.suffix)
                                        .desired_width(150.0)
                                        .margin(egui::Margin::symmetric(8, 4)),
                                );
                            });
                        });

                        ui.add_space(14.0);
                        let (sep, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
                        ui.painter().rect_filled(sep, 0.0, k::SEPARATOR);
                        ui.add_space(10.0);

                        let depth = if s.format.supports_16() && s.depth16 { "16-bit" } else { "8-bit" };
                        let detail = match s.format {
                            Format::Jpeg => format!("JPEG {}", (s.quality * 100.0).round()),
                            Format::Gif => format!("GIF · {} frame{}", frames.unwrap_or(1), if frames.unwrap_or(1) == 1 { "" } else { "s" }),
                            f => format!("{} {depth}", f.label()),
                        };
                        let profile = if icc { "embedded profile" } else { "sRGB" };
                        ui.label(
                            egui::RichText::new(format!("{ow} × {oh} px  ·  {detail}  ·  {profile}"))
                                .font(k::font_mono(11.5))
                                .color(k::LABEL2),
                        );
                        ui.add_space(14.0);
                        if n_hidden > 0 {
                            k::caption(ui, &format!(
                                "{} hidden in the preview (eye off). The export includes {}.",
                                if n_hidden == 1 { "One change is".to_string() } else { format!("{n_hidden} changes are") },
                                if n_hidden == 1 { "it" } else { "them" }
                            ));
                            ui.add_space(8.0);
                        }

                        ui.horizontal(|ui| {
                            if self.exporting {
                                ui.spinner();
                                ui.label(egui::RichText::new("Exporting…").color(k::LABEL2));
                            }
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if k::button(ui, "Export…", Btn::Primary, !self.exporting).clicked() {
                                    do_export = true;
                                }
                                if k::button(ui, "Cancel", Btn::Secondary, !self.exporting).clicked() {
                                    cancel = true;
                                }
                            });
                        });
                    });
            });

        if cancel {
            self.export_open = false;
            self.persist();
        }
        if do_export {
            self.pick_export_path(ctx);
        }
    }
}

impl App {
    /// The search at the top of Settings: type what you're after, and it
    /// lists where those controls are. Returns the one picked.
    fn search_field(&mut self, ui: &mut Ui) -> Option<&'static Place> {
        let label = ui.label(egui::RichText::new("Find a Control").size(12.0).color(k::LABEL2));
        ui.add_space(2.0);
        let field = egui::TextEdit::singleline(&mut self.search)
            .hint_text("e.g. vignette, white balance, grain")
            .desired_width(f32::INFINITY)
            .margin(vec2(10.0, 6.0))
            .show(ui);
        let field = Response::clone(&field.response).labelled_by(label.id);
        if self.search_focus {
            field.request_focus();
            self.search_focus = false;
        }
        let enter = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        if self.search.trim().is_empty() {
            k::caption(ui, "Ctrl+F opens this from anywhere.");
            return None;
        }
        let hits = search::search(&self.search, cfg!(target_os = "linux"));
        if hits.is_empty() {
            ui.add_space(4.0);
            k::caption(ui, "Nothing by that name. Try another word, like light, blur or noise.");
            return None;
        }
        let mut picked = enter.then(|| hits[0]);
        ui.add_space(4.0);
        egui::Frame::NONE.fill(crate::glass::card()).corner_radius(CornerRadius::same(12)).inner_margin(egui::Margin::same(4)).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            for (n, place) in hits.iter().take(7).enumerate() {
                let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 32.0), Sense::click());
                let bg = if resp.is_pointer_button_down_on() {
                    k::FILL_HI
                } else if resp.hovered() || (n == 0 && field.has_focus()) {
                    k::FILL
                } else {
                    Color32::TRANSPARENT
                };
                ui.painter().rect_filled(r, CornerRadius::same(8), bg);
                let where_ = ui.painter().layout_no_wrap(place.path(), k::font(11.5), k::LABEL3);
                let wx = r.right() - 10.0 - where_.size().x;
                ui.painter().galley(pos2(wx, r.center().y - where_.size().y / 2.0), where_, k::LABEL3);
                let name = elided(ui, place.label, k::font(13.0), k::LABEL, wx - r.left() - 20.0);
                ui.painter().galley(pos2(r.left() + 10.0, r.center().y - name.size().y / 2.0), name, k::LABEL);
                if resp.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                if resp.clicked() {
                    picked = Some(place);
                }
            }
        });
        if hits.len() > 7 {
            k::caption(ui, &format!("and {} more: type a little more to narrow it down.", hits.len() - 7));
        }
        picked
    }

    /// Show where a control is: open its tab (and section) and ring it.
    fn go_to(&mut self, place: &'static Place, ctx: &egui::Context) {
        let mut msg = format!("{}: {}", place.label, place.path());
        match place.at {
            search::Where::Tab(name) => {
                self.settings_open = false;
                self.photos = false;
                if let Some(i) = TABS.iter().position(|t| t.1 == name) {
                    self.tab = i;
                }
                let tab = TABS[self.tab].0;
                let blocked = if self.doc.is_none() && tab != Tab::Presets {
                    "Open a photo first."
                } else if !place.note.is_empty()
                    && ((tab == Tab::Masks && self.selected_mask().is_none()) || (tab == Tab::Layers && self.selected_layer().is_none()))
                {
                    place.note
                } else {
                    ""
                };
                if !blocked.is_empty() {
                    msg = format!("{msg}. {blocked}");
                } else if tab == Tab::Adjust && self.target != Target::Photo && [place.label, place.section].contains(&"Noise Reduction") {
                    // a mask's own Adjust has no noise reduction: it is the whole photo's
                    self.target = Target::Photo;
                    msg = format!("{msg}. Apply To is now Whole Photo");
                }
                k::find(ctx, place.section, place.label);
            }
            search::Where::Settings => {
                // already in Settings: ring it there
                k::find(ctx, place.section, place.label);
                return;
            }
            search::Where::Toolbar => {
                self.settings_open = false;
                k::find(ctx, "", place.label);
            }
            search::Where::Export => {
                self.settings_open = false;
                if self.doc.is_some() {
                    self.export_open = true;
                    k::find(ctx, "", place.label);
                } else {
                    msg = format!("{msg}. Open a photo first.");
                }
            }
            search::Where::Canvas => {
                self.settings_open = false;
                if !place.note.is_empty() {
                    msg = format!("{msg}. {}", place.note);
                }
            }
        }
        self.toast = Some((msg, None, Instant::now()));
    }

    fn settings_sheet(&mut self, ctx: &egui::Context) {
        let t = k::spring(ctx, Id::unique("settings_t"), if self.settings_open { 1.0 } else { 0.0 }, 1.0, 0.32);
        if t < 0.005 {
            return;
        }
        let screen = ctx.content_rect();
        let mut close = false;
        egui::Area::new(Id::unique("settings_scrim"))
            .order(egui::Order::Foreground)
            .fixed_pos(screen.min)
            .show(ctx, |ui| {
                let resp = ui.allocate_rect(screen, Sense::click());
                ui.painter().rect_filled(screen, 0.0, Color32::from_black_alpha((130.0 * t) as u8));
                if resp.clicked() {
                    close = true;
                }
            });

        let width = 460.0;
        let top = screen.top() + 64.0 - (1.0 - t) * 28.0;
        let before = self.prefs.clone();
        let (mut import, mut export_all, mut reveal) = (false, false, false);
        let mut check_now = false;
        let mut show_update: Option<crate::update::Release> = None;
        let mut goto = None;
        let mut plugin_action = None;
        let max_h = (screen.height() - 90.0).max(300.0);

        egui::Area::new(Id::unique("settings_sheet"))
            .order(egui::Order::Tooltip)
            .fixed_pos(pos2(screen.center().x - width / 2.0, top))
            .show(ctx, |ui| {
                ui.multiply_opacity(t);
                egui::Frame::NONE
                    .fill(crate::glass::area_backdrop(ui, 16.0, Color32::from_rgb(34, 34, 37)))
                    .corner_radius(CornerRadius::same(16))
                    .stroke(Stroke::new(1.0, Color32::from_white_alpha(18)))
                    .shadow(egui::Shadow { offset: [0, 18], blur: 50, spread: 0, color: Color32::from_black_alpha(140) })
                    .inner_margin(egui::Margin::same(20))
                    .show(ui, |ui| {
                        ui.set_width(width - 40.0);
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("Settings").font(k::font_semibold(17.0)));
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if k::button(ui, "Done", Btn::Primary, true).clicked() {
                                    close = true;
                                }
                            });
                        });
                        ui.add_space(10.0);
                        goto = self.search_field(ui);
                        ui.add_space(10.0);
                        egui::ScrollArea::vertical().max_height(max_h - 70.0).min_scrolled_height((max_h - 70.0).min(620.0)).auto_shrink([false, true]).show(ui, |ui| {
                            let p = &mut self.prefs;
                            group(ui, "Preview");
                            field_label(ui, "Quality");
                            k::segmented(ui, "pref_q", &mut p.preview_quality, &["Fast", "Balanced", "Detailed"]);
                            ui.add_space(2.0);
                            k::caption(ui, &format!(
                                "Edits are previewed at {} px on the long edge. Detailed is sharper when zoomed but slower; export always renders full resolution.",
                                p.preview_edge()
                            ));
                            ui.add_space(12.0);

                            group(ui, "Appearance");
                            field_label(ui, "Canvas");
                            k::segmented(ui, "pref_canvas", &mut p.canvas, &["Black", "Graphite", "Gray"]);
                            ui.add_space(8.0);
                            field_label(ui, "Mask Overlay");
                            k::segmented(ui, "pref_overlay", &mut p.overlay_color, &["Red", "Green", "Blue"]);
                            ui.add_space(8.0);
                            field_label(ui, "Histogram");
                            k::segmented(ui, "pref_hist", &mut p.histogram, &["RGB", "Luminance"]);
                            ui.add_space(6.0);
                            k::switch_row(ui, "Show Render Time", &mut p.show_render_time);
                            ui.add_space(12.0);

                            group(ui, "Pixels");
                            k::switch_row(ui, "Pixel View", &mut p.pixel_view);
                            k::caption(ui, "Zoomed in on a picture's real pixels (a 32 × 32 sprite, a screenshot, pixel art), show each pixel as a sharp square, like Paint, instead of smoothing it. Small pictures also fill the canvas in whole steps.");
                            if p.pixel_view {
                                k::switch_row(ui, "Pixel Grid", &mut p.pixel_grid);
                                k::caption(ui, "Lines between the pixels once each one is at least 8 screen pixels big.");
                            }
                            ui.add_space(12.0);

                            group(ui, "Guides");
                            k::switch_row(ui, "Rule of Thirds", &mut self.guide_thirds);
                            k::switch_row(ui, "Golden Ratio", &mut self.guide_golden);
                            ui.add_space(12.0);

                            group(ui, "Workflow");
                            k::switch_row(ui, "Keep Preset When Opening a Photo", &mut self.prefs.keep_look);
                            k::caption(ui, "On: the next photo opens with your current preset and adjustments, handy for a series. Off: every photo starts clean.");
                            ui.add_space(12.0);

                            // the Flatpak only gets an X11 (XWayland) window, so there is nothing to choose
                            if cfg!(target_os = "linux") && std::env::var_os("FLATPAK_ID").is_none() {
                                group(ui, "System");
                                k::switch_row(ui, "Native Wayland", &mut self.prefs.native_wayland);
                                k::caption(ui, "Off (default): Still runs through XWayland, so you can drag photos onto the window. On: native Wayland, but drag and drop won't work. Applies after a restart.");
                                ui.add_space(12.0);
                            }

                            group(ui, "Plugins");
                            k::caption(ui, "Themes and preset packs made by anyone. Paste a link to a plugin's GitHub repository, or import a folder that has a still-plugin.json.");
                            ui.horizontal(|ui| {
                                let w = (ui.available_width() - 96.0).max(80.0);
                                let field = ui.add_sized([w, 28.0], egui::TextEdit::singleline(&mut self.plugin_link).hint_text("github.com/someone/still-plugin"));
                                let ready = !self.plugin_busy && !self.plugin_link.trim().is_empty();
                                let go = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                                if (k::button(ui, if self.plugin_busy { "Installing…" } else { "Install" }, Btn::Primary, ready).clicked() || go) && ready {
                                    plugin_action = Some(PluginAction::Install);
                                }
                            });
                            for (i, p) in self.plugins.iter().enumerate() {
                                let m = &p.manifest;
                                let mut on = p.enabled;
                                let kind = if p.has_theme() { "Theme" } else { "Presets" };
                                if k::switch_row(ui, &format!("{} · {kind}", m.name), &mut on).changed() {
                                    plugin_action = Some(PluginAction::Toggle(i, on));
                                }
                                let mut about = Vec::new();
                                if !m.version.is_empty() {
                                    about.push(format!("Version {}", m.version));
                                }
                                if !m.author.is_empty() {
                                    about.push(format!("by {}", m.author));
                                }
                                if !m.description.is_empty() {
                                    about.push(m.description.clone());
                                }
                                if !about.is_empty() {
                                    k::caption(ui, &about.join(" · "));
                                }
                                ui.horizontal(|ui| {
                                    if p.source.is_some() && k::button(ui, "Update", Btn::Plain, !self.plugin_busy).on_hover_text(p.source.clone().unwrap_or_default()).clicked() {
                                        plugin_action = Some(PluginAction::Update(i));
                                    }
                                    if k::button(ui, "Remove", Btn::Plain, true).clicked() {
                                        plugin_action = Some(PluginAction::Remove(i));
                                    }
                                });
                            }
                            ui.horizontal(|ui| {
                                if k::button(ui, "Import Folder…", Btn::Secondary, !self.plugin_busy).clicked() {
                                    plugin_action = Some(PluginAction::ImportFolder);
                                }
                                if k::button(ui, "Show Plugins Folder", Btn::Plain, true).clicked() {
                                    plugin_action = Some(PluginAction::Reveal);
                                }
                            });
                            if let Some(s) = &self.plugin_status {
                                k::caption(ui, s);
                            }
                            ui.add_space(12.0);

                            group(ui, "Presets");
                            ui.horizontal(|ui| {
                                if k::button(ui, "Import Presets…", Btn::Secondary, true).clicked() {
                                    import = true;
                                }
                                if k::button(ui, "Export My Presets…", Btn::Secondary, !self.user_presets.is_empty()).clicked() {
                                    export_all = true;
                                }
                            });
                            ui.add_space(12.0);

                            group(ui, "Updates");
                            if let Some(pm) = crate::update::package_manager() {
                                k::caption(ui, &format!("Still {} was installed with {pm}, so {pm} updates it.", crate::update::CURRENT));
                                ui.add_space(12.0);
                            } else {
                                k::switch_row(ui, "Check for Updates", &mut self.prefs.check_updates);
                                k::caption(ui, "When Still starts, it asks GitHub whether a newer version is out and tells you.");
                                k::switch_row(ui, "Install Updates Automatically", &mut self.prefs.auto_update);
                                k::caption(ui, if crate::update::can_self_update() {
                                    "A new version downloads in the background and replaces this one; it starts the next time you open Still."
                                } else {
                                    "This copy was built from source, so it can't replace itself: you'll get a notice and a link to the download instead."
                                });
                                ui.horizontal(|ui| {
                                    let busy = matches!(self.update, Upd::Checking | Upd::Downloading(..));
                                    if k::button(ui, "Check Now", Btn::Secondary, !busy).clicked() {
                                        check_now = true;
                                    }
                                    let status = match &self.update {
                                        Upd::Checking => "Checking…".to_string(),
                                        Upd::UpToDate => format!("Still {} is the latest version.", crate::update::CURRENT),
                                        Upd::Available(r) => format!("Still {} is available.", r.version),
                                        Upd::Downloading(r, f) => format!("Downloading {}… {:.0}%", r.version, f * 100.0),
                                        Upd::Ready(r, _) => format!("Still {} is installed; restart to use it.", r.version),
                                        Upd::Failed(e) => e.clone(),
                                        Upd::Idle => String::new(),
                                    };
                                    ui.label(egui::RichText::new(status).size(12.0).color(k::LABEL2));
                                });
                                if let Upd::Available(r) = &self.update
                                    && k::button(ui, "Show Update", Btn::Plain, true).clicked()
                                {
                                    show_update = Some(r.clone());
                                }
                                ui.add_space(12.0);
                            }

                            group(ui, "About");
                            k::caption(ui, &format!("Still {} · settings in {}", env!("CARGO_PKG_VERSION"), io::config_dir().display()));
                            if k::button(ui, "Show Settings Folder", Btn::Plain, true).clicked() {
                                reveal = true;
                            }
                        });
                    });
            });

        if self.prefs != before {
            self.apply_prefs();
            if self.prefs.preview_quality != before.preview_quality {
                self.rebuild_preview(ctx);
            }
            if self.prefs.pixel_view != before.pixel_view {
                // re-make the textures with the other filtering
                self.last_sent = None;
                if let Some(doc) = &self.doc {
                    self.orig_tex = Some(ctx.load_texture("original", to_color_image(&doc.preview), tex_options(self.orig_true_px, self.prefs.pixel_view)));
                }
            }
            self.persist();
        }
        if let Some(place) = goto {
            self.go_to(place, ctx);
        }
        if check_now {
            self.check_updates(ctx, true);
        }
        if let Some(a) = plugin_action {
            self.plugin_action(a, ctx);
        }
        if show_update.is_some() {
            self.update_hidden = false;
            self.settings_open = false;
        }
        if import {
            self.settings_open = false;
            self.pick_looks_to_import(ctx);
        }
        if export_all {
            self.export_looks(self.user_presets.clone(), ctx);
        }
        if reveal {
            let dir = io::config_dir();
            let _ = std::fs::create_dir_all(&dir);
            io::reveal(&dir);
        }
        if close {
            self.settings_open = false;
            self.persist();
        }
    }
}

/// Image files named by pasted text: plain paths or `file://` URIs, one per line.
fn pasted_paths(text: &str) -> Vec<PathBuf> {
    text.lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| {
            let p = match l.strip_prefix("file://") {
                // file:///home/… on Unix, file:///C:/… on Windows
                Some(rest) => {
                    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
                    let decoded = percent_decode(rest);
                    if cfg!(windows) { decoded.trim_start_matches('/').to_string() } else { decoded }
                }
                None => l.to_string(),
            };
            let p = PathBuf::from(p);
            (p.is_file() && io::is_openable(&p)).then_some(p)
        })
        .collect()
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(v) = u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("zz"), 16)
        {
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Label colours for masks and layers; index 0 means no colour.
const LABELS: [(&str, u32); 7] = [
    ("Red", 0xFF453A),
    ("Orange", 0xFF9F0A),
    ("Yellow", 0xFFD60A),
    ("Green", 0x30D158),
    ("Blue", 0x0A84FF),
    ("Purple", 0xBF5AF2),
    ("Gray", 0x98989D),
];

fn label_rgb(c: u8) -> Option<u32> {
    (c as usize).checked_sub(1).and_then(|i| LABELS.get(i)).map(|l| l.1)
}

/// A name cut short for a menu, so a long file name can't widen the sidebar.
fn short_name(name: &str) -> String {
    const MAX: usize = 22;
    if name.chars().count() <= MAX { name.to_string() } else { format!("{}…", name.chars().take(MAX - 1).collect::<String>().trim_end()) }
}

/// A layer's name as menus show it.
fn layer_name(l: &Layer) -> String {
    if l.name.trim().is_empty() { "Layer".into() } else { l.name.clone() }
}

fn label_color(c: u8) -> Option<Color32> {
    label_rgb(c).map(|v| Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8))
}

/// Single-line text cut to `max_w` with an ellipsis.
fn elided(ui: &Ui, text: &str, font: egui::FontId, color: Color32, max_w: f32) -> Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::simple_singleline(text.to_string(), font, color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(max_w.max(12.0));
    ui.painter().layout_job(job)
}

/// "Change Color" submenu for a list row's context menu; returns the picked label.
fn color_menu(ui: &mut Ui, current: u8) -> Option<u8> {
    let mut pick = None;
    ui.menu_button("Change Color", |ui| {
        for c in 0..=LABELS.len() as u8 {
            let name = if c == 0 { "None" } else { LABELS[c as usize - 1].0 };
            let (r, resp) = ui.allocate_exact_size(vec2(130.0, 24.0), Sense::click());
            if resp.hovered() {
                ui.painter().rect_filled(r, CornerRadius::same(5), k::FILL_HI);
            }
            let dot = pos2(r.left() + 12.0, r.center().y);
            match label_color(c) {
                Some(col) => ui.painter().circle_filled(dot, 5.5, col),
                None => ui.painter().circle_stroke(dot, 5.0, Stroke::new(1.2, k::LABEL3)),
            };
            ui.painter().text(pos2(r.left() + 26.0, r.center().y), Align2::LEFT_CENTER, name, k::font(13.0), k::LABEL);
            if current == c {
                ui.painter().text(pos2(r.right() - 8.0, r.center().y), Align2::RIGHT_CENTER, "✓", k::font(12.0), k::LABEL2);
            }
            if resp.clicked() {
                pick = Some(c);
                ui.close();
            }
        }
    });
    pick
}

/// Which list row is being renamed.
#[derive(Clone, Copy, PartialEq)]
enum Rename {
    Mask(usize),
    Layer(usize),
    Group(u32),
}

/// What happened to an inline rename this frame.
enum RenameOutcome {
    Editing,
    Commit(String),
    Cancel,
}

/// The text field over a row's name while renaming it.
fn rename_field(ui: &mut Ui, r: Rect, buf: &mut String, focus: &mut bool) -> RenameOutcome {
    let tr = Rect::from_min_max(pos2(r.left() + 26.0, r.top() + 4.0), pos2(r.right() - 6.0, r.bottom() - 4.0));
    let te = ui.put(tr, egui::TextEdit::singleline(buf).font(k::font(13.0)).margin(egui::Margin::symmetric(5, 3)).char_limit(80));
    if *focus {
        te.request_focus();
        *focus = false;
    }
    if te.lost_focus() {
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            RenameOutcome::Cancel
        } else {
            RenameOutcome::Commit(buf.trim().to_string())
        }
    } else {
        RenameOutcome::Editing
    }
}

/// A labelled colour swatch that opens a colour picker.
fn color_row(ui: &mut Ui, label: &str, c: &mut [u8; 4]) {
    ui.horizontal(|ui| {
        ui.set_min_height(30.0);
        ui.label(egui::RichText::new(label).color(k::LABEL2).size(13.0));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let mut col = Color32::from_rgba_unmultiplied(c[0], c[1], c[2], c[3]);
            if egui::color_picker::color_edit_button_srgba(ui, &mut col, egui::color_picker::Alpha::OnlyBlend).changed() {
                *c = col.to_srgba_unmultiplied();
            }
            ui.label(egui::RichText::new(format!("#{:02X}{:02X}{:02X}", c[0], c[1], c[2])).font(k::font_mono(11.5)).color(k::LABEL3));
        });
    });
}

/// A seed: type one, roll a random one, copy it, paste one copied elsewhere.
/// With `main` (an effect's own seed), 0 means "follow the main seed", shown
/// greyed with its value; giving it any number pins the effect to that.
fn seed_row(ui: &mut Ui, id: &str, seed: &mut u32, main: Option<u32>, clip: &mut Option<u32>) {
    let follows = main.is_some() && *seed == 0;
    let shown = if follows { main.unwrap_or(0) } else { *seed };
    let fid = ui.make_persistent_id(("seed_field", id));
    // label and number on one line, the buttons under them (the sidebar is narrow)
    ui.horizontal(|ui| {
        ui.set_min_height(30.0);
        ui.label(egui::RichText::new(if main.is_some() { "Seed" } else { "Main Seed" }).size(13.0).color(k::LABEL2));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let mut buf = ui.data(|d| d.get_temp::<String>(fid)).unwrap_or_else(|| shown.to_string());
            let te = egui::TextEdit::singleline(&mut buf)
                .id(fid.with("te"))
                .font(k::font_mono(12.0))
                .text_color(if follows { k::LABEL3 } else { k::LABEL })
                .align(egui::Align2::RIGHT_CENTER)
                .desired_width(110.0)
                .margin(egui::Margin::symmetric(6, 4));
            let r = ui.add(te).on_hover_text(if follows { "Follows the main seed. Type a number to give this effect its own." } else { "Type any whole number" });
            if r.has_focus() {
                ui.data_mut(|d| d.insert_temp(fid, buf.clone()));
            }
            if r.lost_focus() {
                ui.data_mut(|d| d.remove::<String>(fid));
                let digits: String = buf.chars().filter(|c| c.is_ascii_digit()).collect();
                if let Ok(v) = digits.parse::<u64>() {
                    // for an effect, 0 means "follow the main seed"
                    *seed = (v % (u32::MAX as u64 + 1)) as u32;
                }
            }
            if follows {
                ui.label(egui::RichText::new("main").size(11.0).color(k::LABEL3));
            } else if main.is_some() && k::button(ui, "Use Main", Btn::Plain, true).on_hover_text("Follow the main seed again").clicked() {
                *seed = 0;
            }
        });
    });
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let paste = clip.filter(|v| *v != shown);
            if k::button(ui, "Paste", Btn::Plain, paste.is_some())
                .on_hover_text(match clip {
                    Some(v) => format!("Use the copied seed {v}"),
                    None => "Copy a seed first".into(),
                })
                .clicked()
                && let Some(v) = paste
            {
                *seed = v;
            }
            if k::button(ui, "Copy", Btn::Plain, true).on_hover_text("Copy this seed (also to the clipboard)").clicked() {
                *clip = Some(shown);
                ui.ctx().copy_text(shown.to_string());
            }
            if k::button(ui, if main.is_some() { "Random" } else { "Shuffle" }, Btn::Secondary, true).on_hover_text("A new random seed").clicked() {
                *seed = random_seed();
            }
        });
    });
}

/// A small uppercase group heading inside a sheet.
fn group(ui: &mut Ui, title: &str) {
    ui.label(egui::RichText::new(title.to_uppercase()).font(k::font_semibold(11.0)).color(k::LABEL3));
    ui.add_space(4.0);
}

fn read_look_files(paths: &[PathBuf]) -> (Vec<(String, Params)>, Vec<String>) {
    let mut looks = Vec::new();
    let mut errs = Vec::new();
    for p in paths {
        match io::read_looks(p) {
            Ok(mut l) => looks.append(&mut l),
            Err(e) => errs.push(format!("{}: {e}", p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default())),
        }
    }
    (looks, errs)
}

fn field_label(ui: &mut Ui, text: &str) {
    let r = ui.label(egui::RichText::new(text).size(12.0).color(k::LABEL2)).rect;
    // the search rings the label with the control under it
    k::found(ui, Rect::from_min_size(r.min, vec2(ui.available_width(), 50.0)), text);
    ui.add_space(2.0);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ratio(c: [f32; 4], w: f32, h: f32) -> f32 {
        (c[2] - c[0]) * w / ((c[3] - c[1]) * h)
    }

    #[test]
    fn corner_drag_keeps_ratio_and_stays_inside() {
        let (w, h) = (1800.0, 1350.0);
        let c = pipeline::fit_ratio(pipeline::FULL_CROP, 1.0, w, h);
        assert!((ratio(c, w, h) - 1.0).abs() < 1e-3);
        for d in [vec2(-0.3, 0.1), vec2(0.5, 0.5), vec2(-2.0, -2.0), vec2(0.05, -0.4)] {
            for g in [Grip::Edge(1, 1), Grip::Edge(-1, -1), Grip::Edge(1, 0), Grip::Edge(0, -1), Grip::Move] {
                let r = drag_crop(c, g, d, Some(1.0), w, h);
                assert!((ratio(r, w, h) - 1.0).abs() < 1e-2, "{g:?} {d:?} {r:?}");
                assert!(r.iter().all(|v| (0.0..=1.0).contains(v)));
                assert!(r[2] > r[0] && r[3] > r[1]);
            }
        }
    }

    #[test]
    fn free_drag_and_rotation() {
        let c = drag_crop(pipeline::FULL_CROP, Grip::Edge(-1, 0), vec2(0.25, 0.0), None, 100.0, 100.0);
        assert_eq!(c, [0.25, 0.0, 1.0, 1.0]);
        // rotating right then left returns the same rect
        let r = [1.0 - c[3], c[0], 1.0 - c[1], c[2]];
        let back = [r[1], 1.0 - r[2], r[3], 1.0 - r[0]];
        assert_eq!(back, c);
    }

    /// Drive egui with a real press + release and check the click position
    /// is available on the frame the click is reported.
    #[test]
    fn click_position_survives_release_frame() {
        let ctx = egui::Context::default();
        let at = pos2(120.0, 80.0);
        let mut seen = None;
        let mut origin_on_click = Some(Pos2::ZERO);
        let frames = [
            vec![egui::Event::PointerMoved(at)],
            vec![egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed: true, modifiers: Default::default() }],
            vec![egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed: false, modifiers: Default::default() }],
            vec![],
        ];
        for events in frames {
            let input = egui::RawInput { events, screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(400.0, 300.0))), ..Default::default() };
            let mut out = ctx.run_ui(input, |ui| {
                let resp = ui.interact(ui.max_rect(), Id::unique("click_test"), Sense::click_and_drag());
                if resp.clicked() {
                    seen = click_pos(&resp);
                    origin_on_click = ui.input(|i| i.pointer.press_origin());
                }
            });
            // nothing renders here; drop the font texture upload egui asks for
            out.textures_delta.clear();
        }
        assert_eq!(seen, Some(at), "click position must be known when the click fires");
        assert_eq!(origin_on_click, None, "press_origin is gone on the click frame (the original bug)");
    }

    // ------------------------------------------------------------------
    // End-to-end: the real app, driven with real pointer events.
    // ------------------------------------------------------------------

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("still-e2e-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn test_photo(dir: &std::path::Path) -> PathBuf {
        let img = image::RgbImage::from_fn(900, 600, |x, y| image::Rgb([(x / 4) as u8, (y / 3) as u8, 120]));
        let p = dir.join("photo.png");
        img.save(&p).unwrap();
        p
    }

    fn test_layer_png(dir: &std::path::Path) -> PathBuf {
        let img = image::RgbaImage::from_pixel(200, 100, image::Rgba([250, 160, 30, 255]));
        let p = dir.join("layer.png");
        img.save(&p).unwrap();
        p
    }

    /// Step the app until `done` holds (background threads need real time).
    fn settle(h: &mut egui_kittest::Harness<'_, App>, done: impl Fn(&App) -> bool) {
        for _ in 0..600 {
            h.step();
            if done(h.state()) {
                h.step();
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let a = h.state();
        panic!("app never settled: doc {} frame {:?} gen {}/{} rect {:?} tab {}", a.doc.is_some(), a.tex_frame, a.shown_gen, a.generation, a.last_img_rect, a.tab);
    }

    fn rendered(a: &App) -> bool {
        a.generation > 0 && a.shown_gen == a.generation && a.last_img_rect.is_positive()
    }

    fn drag(h: &mut egui_kittest::Harness<'_, App>, from: Pos2, to: Pos2) {
        h.hover_at(from);
        h.step();
        h.drag_at(from);
        h.step();
        for k in 1..=12 {
            h.hover_at(from + (to - from) * (k as f32 / 12.0));
            h.step();
        }
        h.drop_at(to);
        h.step();
    }

    fn open_with_layer(tag: &str) -> egui_kittest::Harness<'static, App> {
        let dir = temp_dir(tag);
        let photo = test_photo(&dir);
        let layer = test_layer_png(&dir);
        let mut h = egui_kittest::Harness::builder().with_size(vec2(1400.0, 900.0)).build_eframe(move |cc| App::new(cc, Some(photo)));
        settle(&mut h, |a| a.doc.is_some());
        h.state_mut().load_layers(vec![layer], &egui::Context::default());
        settle(&mut h, |a| !a.params.layers.is_empty());
        settle(&mut h, |a| a.tex_frame == Frame::Unbordered && rendered(a));
        h
    }

    #[test]
    fn e2e_animated_gif_plays_and_steps_frames() {
        use image::codecs::gif::{GifEncoder, Repeat};
        let dir = temp_dir("gif");
        let gif = dir.join("anim.gif");
        {
            let mut enc = GifEncoder::new(std::fs::File::create(&gif).unwrap());
            enc.set_repeat(Repeat::Infinite).unwrap();
            for c in [[250u8, 10, 10, 255], [10, 250, 10, 255], [10, 10, 250, 255]] {
                let img = image::RgbaImage::from_pixel(48, 32, image::Rgba(c));
                enc.encode_frame(image::Frame::from_parts(img, 0, 0, image::Delay::from_numer_denom_ms(40, 1))).unwrap();
            }
        }
        let mut h = egui_kittest::Harness::builder().with_size(vec2(1400.0, 900.0)).build_eframe(move |cc| App::new(cc, Some(gif)));
        settle(&mut h, |a| a.doc.is_some());
        assert!(h.state().playing, "an animation starts playing");
        assert_eq!(h.state().doc.as_ref().unwrap().anim.as_ref().unwrap().len(), 3);
        // it moves on by itself
        settle(&mut h, |a| a.doc.as_ref().map(|d| d.frame != 0).unwrap_or(false));
        // stepping by hand stops playback and shows that frame
        h.state_mut().playing = false;
        let ctx = h.ctx.clone();
        h.state_mut().goto_frame(2, &ctx);
        let d = h.state().doc.as_ref().unwrap();
        assert_eq!(d.frame, 2);
        assert!(d.preview.px[0][2] > 0.9 && d.preview.px[0][0] < 0.2, "the blue frame is the source");
        settle(&mut h, rendered);
        let img = h.state().last_image.clone().unwrap();
        let px = img.pixels[img.size[0] * 3 + 3];
        assert!(px.b() > 200 && px.r() < 60, "the blue frame was rendered: {px:?}");
        // small: shown as real pixels, in whole steps
        settle(&mut h, rendered);
        assert!(h.state().tex_true_px, "the preview is the picture's own pixels");
    }

    #[test]
    fn e2e_typing_a_slider_value_beyond_its_range() {
        let dir = temp_dir("typed");
        let photo = test_photo(&dir);
        let mut h = egui_kittest::Harness::builder().with_size(vec2(1400.0, 900.0)).build_eframe(move |cc| App::new(cc, Some(photo)));
        settle(&mut h, |a| a.doc.is_some());
        settle(&mut h, rendered);
        // the Exposure readout sits at the right end of the first slider in Adjust (below Apply To)
        click(&mut h, pos2(1360.0, 377.0), egui::Modifiers::NONE);
        h.event(egui::Event::Text("9,5".into()));
        h.step();
        h.key_press(egui::Key::Enter);
        h.step();
        h.step();
        assert_eq!(h.state().params.exposure, 9.5, "typed past the slider's +3 end");
        // Escape leaves the value alone
        click(&mut h, pos2(1360.0, 377.0), egui::Modifiers::NONE);
        h.event(egui::Event::Text("1".into()));
        h.step();
        h.key_press(egui::Key::Escape);
        h.step();
        h.step();
        assert_eq!(h.state().params.exposure, 9.5);
        settle(&mut h, rendered);
    }

    #[test]
    fn e2e_text_layer_keeps_its_letter_size_while_typing() {
        let mut h = open_with_layer("text");
        h.state_mut().add_text_layer();
        let i = h.state().params.layers.len() - 1;
        let (s0, a0) = (h.state().params.layers[i].scale, h.state().params.layers[i].aspect);
        assert_eq!(h.state().params.layers[i].name, "Text");
        let mut t = h.state().params.layers[i].text.clone().unwrap();
        t.text = "Text Text".into();
        h.state_mut().set_text(i, t);
        let l = &h.state().params.layers[i];
        assert!(l.scale > s0 * 1.6, "the layer widened with the text: {} vs {s0}", l.scale);
        assert!(l.aspect > a0 * 1.6);
        assert_eq!(l.name, "Text Text", "the name follows the text");
        // letters stay the same height on the canvas
        let (h0, h1) = (s0 / a0, l.scale / l.aspect);
        assert!((h0 - h1).abs() / h0 < 0.05, "height {h0} vs {h1}");
        settle(&mut h, rendered);
    }

    #[test]
    fn e2e_perspective_corner_drag_bends_the_layer() {
        let mut h = open_with_layer("warp");
        let tab = TABS.iter().position(|t| t.0 == Tab::Layers).unwrap();
        h.state_mut().tab = tab;
        h.state_mut().layer_sel = Some(0);
        h.state_mut().warp_mode = 1;
        h.step();
        let map = h.state().mask_map(h.state().last_img_rect);
        let corner = warp_handles(&h.state().params.layers[0], &map, 1)[1];
        drag(&mut h, corner, corner + vec2(-30.0, 25.0));
        let w = &h.state().params.layers[0].warp;
        assert!(w.corners[1][0] < -0.05 && w.corners[1][1] > 0.05, "top-right corner moved in and down: {:?}", w.corners[1]);
        assert!(w.corners[0] == [0.0, 0.0], "the others stay");
        // inside the trapezoid still picks the layer; the cut-away corner doesn't
        let map = h.state().mask_map(h.state().last_img_rect);
        let l = &h.state().params.layers[0];
        assert!(layer_contains(l, &map, unit_to_screen(l, &map, [0.5, 0.5])));
        assert!(!layer_contains(l, &map, unit_to_screen(l, &map, [0.98, 0.02])));
    }

    #[test]
    fn e2e_photos_browser_marks_steps_and_edits() {
        let dir = temp_dir("browse");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (i, n) in ["IMG_1.png", "IMG_2.png", "IMG_10.png"].iter().enumerate() {
            image::RgbImage::from_pixel(300, 200, image::Rgb([60 * i as u8, 90, 140])).save(dir.join(n)).unwrap();
        }
        std::fs::write(dir.join("IMG_1.png.xmp"), b"sidecar").unwrap();
        let mut h = egui_kittest::Harness::builder().with_size(vec2(1400.0, 900.0)).build_eframe(move |cc| App::new(cc, None));
        h.step();
        h.state_mut().photos = true;
        h.state_mut().browse_open(dir.clone(), None);
        settle(&mut h, |a| a.browse.thumbs.len() == 3 && !a.browse.views.is_empty());
        assert_eq!(h.state().browse.cur.as_deref(), Some(dir.join("IMG_1.png").as_path()), "starts on the first photo");

        // M marks it: the file (and its sidecar) get A_ in front
        h.key_press(egui::Key::M);
        h.step();
        assert!(dir.join("A_IMG_1.png").exists() && !dir.join("IMG_1.png").exists());
        assert!(dir.join("A_IMG_1.png.xmp").exists(), "the sidecar follows");
        assert_eq!(h.state().browse.cur.as_deref(), Some(dir.join("A_IMG_1.png").as_path()));
        assert!(h.state().browse.thumbs.contains_key(&dir.join("A_IMG_1.png")), "the thumbnail stays");

        // → goes to the next photo in shooting order (2 before 10)
        h.key_press(egui::Key::ArrowRight);
        h.step();
        assert_eq!(h.state().browse.cur.as_deref(), Some(dir.join("IMG_2.png").as_path()));

        // N (next to M) bins it and moves on to the next photo
        h.key_press(egui::Key::N);
        h.step();
        assert!(!dir.join("IMG_2.png").exists(), "N moves the photo to the Trash");
        assert_eq!(h.state().browse.cur.as_deref(), Some(dir.join("IMG_10.png").as_path()));

        // only marked photos: the selection moves to the marked one
        h.state_mut().browse.show = 1;
        h.state_mut().browse_settle(0);
        h.step();
        assert_eq!(h.state().browse_visible().len(), 1);
        assert_eq!(h.state().browse.cur.as_deref(), Some(dir.join("A_IMG_1.png").as_path()));

        // reopening the folder (as after restarting) still knows what's marked
        h.state_mut().browse_open(dir.clone(), None);
        assert_eq!(h.state().browse.files.iter().filter(|(p, _)| browse::is_marked(p)).count(), 1);

        // Enter opens it in the editor
        h.key_press(egui::Key::Enter);
        h.step();
        assert!(!h.state().photos, "back in the editor");
        settle(&mut h, |a| a.doc.is_some());
        assert_eq!(h.state().doc.as_ref().unwrap().path, dir.join("A_IMG_1.png"));

        // exports are named after the photo with -edited
        assert_eq!(h.state().export.suffix, "-edited");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn e2e_layer_moves_after_adding() {
        let mut h = open_with_layer("move");
        let (x0, y0) = (h.state().params.layers[0].x, h.state().params.layers[0].y);
        let map = h.state().mask_map(h.state().last_img_rect);
        let c = map.n2s([x0, y0]);
        drag(&mut h, c, c + vec2(120.0, 60.0));
        let l = &h.state().params.layers[0];
        assert!(l.x > x0 + 0.05 && l.y > y0 + 0.05, "layer did not move: {x0},{y0} -> {},{}", l.x, l.y);

        // deselect, then drag it again: picking it up by clicking on it must work too
        h.state_mut().layer_sel = None;
        h.step();
        let (x1, y1) = (h.state().params.layers[0].x, h.state().params.layers[0].y);
        let c = map.n2s([x1, y1]);
        drag(&mut h, c, c - vec2(80.0, 0.0));
        let l = &h.state().params.layers[0];
        assert!(l.x < x1 - 0.03, "second move failed: {x1} -> {}", l.x);
        assert!((l.y - y1).abs() < 0.01);
    }

    #[test]
    fn e2e_stretch_and_snap_to_canvas_sides() {
        let mut h = open_with_layer("stretch");
        let img = h.state().last_img_rect;
        let map = h.state().mask_map(img);
        let before = h.state().params.layers[0].clone();
        let (w0, h0) = before.size(map.long());
        // grab the right-hand stretch handle and pull it 100 px outwards
        let right = layer_edges(&before, &map)[0].1;
        let left_before = right.x - w0;
        drag(&mut h, right, right + vec2(100.0, 0.0));
        let l = h.state().params.layers[0].clone();
        let (w1, h1) = l.size(map.long());
        assert!((w1 - (w0 + 100.0)).abs() < 2.0, "width {w0} -> {w1}");
        assert!((h1 - h0).abs() < 1.0, "height should not change: {h0} -> {h1}");
        let left_after = map.n2s([l.x, l.y]).x - w1 / 2.0;
        assert!((left_after - left_before).abs() < 1.0, "opposite side must stay put");

        // drag the right side to within a few pixels of the canvas edge: it snaps exactly
        let right = layer_edges(&l, &map)[0].1;
        let target = pos2(img.right() - 5.0, right.y);
        drag(&mut h, right, target);
        let l = h.state().params.layers[0].clone();
        let (w2, _) = l.size(map.long());
        let right_edge = map.n2s([l.x, l.y]).x + w2 / 2.0;
        assert!((right_edge - img.right()).abs() < 0.5, "should snap to the canvas side: {right_edge} vs {}", img.right());

        // Stretch fills every side of the canvas
        h.state_mut().stretch_layer(0);
        let l = h.state().params.layers[0].clone();
        let (w3, h3) = l.size(map.long());
        let c = map.n2s([l.x, l.y]);
        assert!((c.x - w3 / 2.0 - img.left()).abs() < 1.0 && (c.x + w3 / 2.0 - img.right()).abs() < 1.0);
        assert!((c.y - h3 / 2.0 - img.top()).abs() < 1.0 && (c.y + h3 / 2.0 - img.bottom()).abs() < 1.0);
    }

    #[test]
    fn e2e_magnet_pulls_layers_together() {
        let mut h = open_with_layer("magnet");
        {
            let a = h.state_mut();
            a.prefs.magnet = true;
            a.prefs.magnet_pivot = false;
            let mut b = a.params.layers[0].clone();
            a.params.layers[0].x = 0.3;
            a.params.layers[0].y = 0.5;
            a.params.layers[0].scale = 0.2;
            b.x = 0.75;
            b.y = 0.52;
            b.scale = 0.12;
            a.params.layers.push(b);
            a.layer_sel = Some(1);
        }
        h.step();
        let img = h.state().last_img_rect;
        let map = h.state().mask_map(img);
        let right_of = |l: &Layer| map.n2s([l.x, l.y]).x + l.size(map.long()).0 / 2.0;
        let left_of = |l: &Layer| map.n2s([l.x, l.y]).x - l.size(map.long()).0 / 2.0;
        let a_right = right_of(&h.state().params.layers[0]);

        // drag B so its left side ends 6 px short of A's right side: pulled flush
        let b = h.state().params.layers[1].clone();
        let from = map.n2s([b.x, b.y]);
        let to = from + vec2(a_right + 6.0 - left_of(&b), 0.0);
        drag(&mut h, from, to);
        let b = h.state().params.layers[1].clone();
        assert!((left_of(&b) - a_right).abs() < 0.5, "flush: {} vs {a_right}", left_of(&b));

        // with Ctrl held, the magnet lets go
        h.state_mut().params.layers[1].x += 0.1;
        let b = h.state().params.layers[1].clone();
        let from = map.n2s([b.x, b.y]);
        let to = from + vec2(a_right + 6.0 - left_of(&b), 0.0);
        h.event(egui::Event::ModifiersChanged(egui::Modifiers::COMMAND));
        drag(&mut h, from, to);
        h.event(egui::Event::ModifiersChanged(egui::Modifiers::NONE));
        h.step();
        let b = h.state().params.layers[1].clone();
        assert!((left_of(&b) - (a_right + 6.0)).abs() < 1.0, "Ctrl places freely: {}", left_of(&b));

        // auto pivot: a slightly turned layer turns square to its neighbour when caught
        h.state_mut().prefs.magnet_pivot = true;
        h.state_mut().params.layers[1].rotation = 7.0;
        h.state_mut().params.layers[1].x += 0.1;
        h.step();
        let b = h.state().params.layers[1].clone();
        let from = map.n2s([b.x, b.y]);
        let to = from + vec2(a_right + 5.0 - left_of(&b), 0.0);
        drag(&mut h, from, to);
        let b = h.state().params.layers[1].clone();
        assert!(b.rotation.abs() < 1e-3, "turned to match: {}", b.rotation);
        assert!((left_of(&b) - a_right).abs() < 0.5, "and flush: {} vs {a_right}", left_of(&b));

        // auto pivot: scaling keeps the side touching the neighbour in place
        let (_, corners, _) = layer_frame(&b, &map);
        let w0 = b.size(map.long()).0;
        drag(&mut h, corners[2], corners[2] + vec2(60.0, 40.0));
        let b = h.state().params.layers[1].clone();
        assert!(b.size(map.long()).0 > w0 + 20.0, "it grew");
        assert!((left_of(&b) - a_right).abs() < 0.5, "the touching side stayed: {} vs {a_right}", left_of(&b));
    }

    #[test]
    fn e2e_project_save_and_reopen() {
        let mut h = open_with_layer("project");
        h.state_mut().add_mask(1);
        h.state_mut().params.masks[0].adj.exposure = 0.7;
        h.state_mut().params.layers[0].stretch = 1.7;
        h.state_mut().params.crop = [0.1, 0.1, 0.9, 0.85];
        h.step();
        assert!(h.state().unsaved());
        let proj = temp_dir("project").join("edit.still");
        h.state_mut().save_project(proj.clone());
        h.step();
        assert!(!h.state().unsaved(), "saving clears the edited marker");
        let edit = h.state().params.clone();

        // a fresh app opening the project gets the photo and the whole edit back
        let p2 = proj.clone();
        let mut h2 = egui_kittest::Harness::builder().with_size(vec2(1400.0, 900.0)).build_eframe(move |cc| App::new(cc, Some(p2)));
        settle(&mut h2, |a| a.doc.is_some());
        assert_eq!(h2.state().params, edit);
        assert_eq!(h2.state().project.as_deref(), Some(proj.as_path()));
        assert!(!h2.state().unsaved());
    }

    #[derive(Debug)]
    struct TestDrop(PathBuf);
    impl egui::DroppedFile for TestDrop {
        fn path(&self) -> &std::path::Path {
            &self.0
        }
        fn bytes(&self) -> Result<Vec<u8>, String> {
            std::fs::read(&self.0).map_err(|e| e.to_string())
        }
    }

    #[test]
    fn e2e_dropped_photo_becomes_a_layer() {
        let dir = temp_dir("drop");
        let photo = test_photo(&dir);
        let layer = test_layer_png(&dir);
        let mut h = egui_kittest::Harness::builder().with_size(vec2(1400.0, 900.0)).build_eframe(move |cc| App::new(cc, None));
        h.step();
        // dropped on the empty window: opens the photo
        h.input_mut().dropped_files.push(Arc::new(TestDrop(photo)));
        settle(&mut h, |a| a.doc.is_some());
        assert!(h.state().params.layers.is_empty());
        // dropped on an open photo, from any tab: placed on top as a layer
        h.state_mut().tab = 1;
        h.input_mut().dropped_files.push(Arc::new(TestDrop(layer)));
        settle(&mut h, |a| !a.params.layers.is_empty());
        assert!(TABS[h.state().tab].0 == Tab::Layers);
        assert_eq!(h.state().doc.as_ref().unwrap().name, "photo.png", "the photo stays open");
    }

    #[test]
    fn e2e_rename_and_colour_skip_the_render() {
        let mut h = open_with_layer("rename");
        h.state_mut().tab = TABS.iter().position(|t| t.0 == Tab::Masks).unwrap();
        h.state_mut().add_mask(1);
        h.state_mut().overlay_hold = false;
        settle(&mut h, |a| a.tex_frame == Frame::Unbordered && rendered(a));
        settle(&mut h, rendered);
        let generation = h.state().generation;

        h.state_mut().renaming = Some((Rename::Mask(0), String::new(), true));
        h.step();
        h.event(egui::Event::Text("Sky".into()));
        h.step();
        h.key_press(egui::Key::Enter);
        h.step();
        h.step();
        assert_eq!(h.state().params.masks[0].name, "Sky");
        assert!(h.state().renaming.is_none());

        // renaming with an empty name keeps the old one
        h.state_mut().renaming = Some((Rename::Mask(0), String::new(), true));
        h.step();
        h.key_press(egui::Key::Enter);
        h.step();
        h.step();
        assert_eq!(h.state().params.masks[0].name, "Sky");

        h.state_mut().params.masks[0].color = 3;
        h.state_mut().params.layers[0].name = "Sun flare".into();
        h.state_mut().params.layers[0].color = 5;
        h.step();
        h.step();
        assert_eq!(h.state().generation, generation, "names and colours must not re-render the photo");
    }

    #[test]
    fn pasted_text_finds_image_files() {
        let dir = temp_dir("paste-text");
        let photo = test_photo(&dir);
        let spaced = dir.join("my photo.png");
        std::fs::copy(&photo, &spaced).unwrap();
        let text = format!("file://{}\n{}\nnot a file\nfile://{}", photo.display(), dir.join("missing.png").display(), spaced.display().to_string().replace(' ', "%20"));
        let found = pasted_paths(&text);
        if !cfg!(windows) {
            assert_eq!(found, vec![photo, spaced]);
        }
    }

    #[test]
    fn e2e_paste_image_lock_and_group() {
        let mut h = open_with_layer("paste");
        h.state_mut().tab = 1;
        let img = egui::ColorImage::new([40, 30], vec![Color32::from_rgb(10, 200, 30); 1200]);
        h.event(egui::Event::PasteImage(Arc::new(img)));
        settle(&mut h, |a| a.params.layers.len() == 2);
        assert!(TABS[h.state().tab].0 == Tab::Layers);
        assert!(std::path::Path::new(&h.state().params.layers[1].path).is_file(), "pasted image is kept on disk");
        let _ = std::fs::remove_file(&h.state().params.layers[1].path);

        // a locked layer can't be picked on the canvas; clicks fall through to the one below
        settle(&mut h, rendered);
        let map = h.state().mask_map(h.state().last_img_rect);
        for l in &mut h.state_mut().params.layers {
            l.x = 0.5;
            l.y = 0.5;
        }
        h.state_mut().params.layers[1].locked = true;
        h.state_mut().layer_click(map.n2s([0.5, 0.5]));
        assert_eq!(h.state().layer_sel, Some(0));

        // groups: a hidden group's layers can't be picked either
        h.state_mut().params.layer_groups.push(crate::layers::LayerGroup { id: 7, visible: false, ..Default::default() });
        h.state_mut().params.layers[0].group = 7;
        h.state_mut().layer_click(map.n2s([0.5, 0.5]));
        assert_eq!(h.state().layer_sel, None);
        h.step();
        h.step();
    }

    #[test]
    fn e2e_recent_files_and_sharper_zoom() {
        let dir = temp_dir("detail");
        let big = image::RgbImage::from_fn(3000, 2000, |x, y| image::Rgb([(x % 256) as u8, (y % 256) as u8, 90]));
        let path = dir.join("big.png");
        big.save(&path).unwrap();
        let p2 = path.clone();
        let mut h = egui_kittest::Harness::builder().with_size(vec2(1400.0, 900.0)).build_eframe(move |cc| App::new(cc, Some(p2)));
        settle(&mut h, |a| a.doc.is_some());
        assert_eq!(h.state().recent.first(), Some(&std::fs::canonicalize(&path).unwrap()));
        settle(&mut h, rendered);
        let preview_w = h.state().doc.as_ref().unwrap().preview.w;
        let shown = |a: &App| a.tex.as_ref().map(|t| t.size()[0]).unwrap_or(0);
        assert_eq!(shown(h.state()), preview_w);
        // zoom in far: once settled, the texture comes from a sharper source but lays out the same
        h.state_mut().view.zoom = 6.0;
        let r0 = h.state().last_img_rect;
        settle(&mut h, |a| shown(a) > preview_w && rendered(a));
        assert!(h.state().tex_scale < 1.0);
        let _ = r0;
        // and back out: the normal preview returns
        h.state_mut().view.zoom = 1.0;
        settle(&mut h, |a| shown(a) == preview_w && rendered(a));
        assert!(h.state().detail_src.is_none());
    }

    fn click(h: &mut egui_kittest::Harness<'_, App>, at: Pos2, modifiers: egui::Modifiers) {
        h.hover_at(at);
        h.step();
        h.event_modifiers(egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed: true, modifiers }, modifiers);
        h.step();
        h.event_modifiers(egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed: false, modifiers }, modifiers);
        h.step();
        h.step();
    }

    fn open_on(tag: &str, tab: Tab) -> egui_kittest::Harness<'static, App> {
        let dir = temp_dir(tag);
        let photo = test_photo(&dir);
        let mut h = egui_kittest::Harness::builder().with_size(vec2(1400.0, 900.0)).build_eframe(move |cc| App::new(cc, Some(photo)));
        settle(&mut h, |a| a.doc.is_some());
        h.state_mut().tab = TABS.iter().position(|t| t.0 == tab).unwrap();
        let want = if tab == Tab::Crop { Frame::Uncropped } else { Frame::Unbordered };
        settle(&mut h, move |a| a.tex_frame == want && rendered(a));
        h
    }

    #[test]
    fn e2e_colour_picker_keeps_its_crosshair_when_zoomed() {
        let mut h = open_on("picker", Tab::Masks);
        h.state_mut().add_mask(4);
        h.state_mut().picking_hue = true;
        h.state_mut().view.zoom = 2.5;
        for _ in 0..30 {
            h.step();
        }
        let c = h.state().last_img_rect.center();
        h.hover_at(c);
        h.step();
        h.step();
        assert_eq!(h.output().platform_output.cursor_icon, egui::CursorIcon::Crosshair);
    }

    #[test]
    fn e2e_object_points_add_remove_and_delete() {
        let mut h = open_on("object", Tab::Masks);
        h.state_mut().add_mask(5);
        h.step();
        let r = h.state().last_img_rect;
        let (a, b) = (r.lerp_inside(vec2(0.3, 0.5)), r.lerp_inside(vec2(0.7, 0.5)));
        let seeds = |h: &egui_kittest::Harness<'_, App>| match &h.state().params.masks[0].shape {
            Shape::Object { seeds, .. } => seeds.clone(),
            _ => unreachable!(),
        };
        click(&mut h, a, egui::Modifiers::NONE);
        assert_eq!(seeds(&h).len(), 1);
        assert!(seeds(&h)[0].add);
        // − mode places a point that marks where the selection should not go
        h.state_mut().seed_remove = true;
        click(&mut h, b, egui::Modifiers::NONE);
        assert_eq!(seeds(&h).len(), 2);
        assert!(!seeds(&h)[1].add);
        // clicking a point deletes it
        click(&mut h, a, egui::Modifiers::NONE);
        let left = seeds(&h);
        assert_eq!(left.len(), 1);
        assert!(!left[0].add, "the + point was removed, the − point stays");
    }

    #[test]
    fn e2e_eye_hides_a_change_from_the_preview_only() {
        use egui_kittest::kittest::Queryable;
        let mut h = open_on("eye", Tab::Masks);
        h.state_mut().tab = TABS.iter().position(|t| t.0 == Tab::Adjust).unwrap();
        settle(&mut h, |a| a.tex_frame == Frame::Output && rendered(a));
        h.state_mut().params.contrast = 0.6;
        settle(&mut h, |a| a.last_sent.as_ref().is_some_and(|s| s.0.contrast == 0.6) && rendered(a));
        // the eye only shows on a slider that's been moved
        assert!(h.query_by_label("Hide Exposure").is_none());
        h.get_by_label("Hide Contrast").click();
        settle(&mut h, |a| a.last_sent.as_ref().is_some_and(|s| s.0.contrast == 0.0) && rendered(a));
        assert_eq!(h.state().params.contrast, 0.6, "the edit itself is kept for the export");
        assert!(h.state().hidden.contains("contrast"));
        h.get_by_label("Show Contrast").click();
        settle(&mut h, |a| a.last_sent.as_ref().is_some_and(|s| s.0.contrast == 0.6));
        assert!(h.state().hidden.is_empty());
    }

    #[test]
    fn e2e_apply_to_gives_a_mask_its_own_settings() {
        use egui_kittest::kittest::Queryable;
        let mut h = open_on("applyto", Tab::Masks);
        h.state_mut().tab = TABS.iter().position(|t| t.0 == Tab::Effects).unwrap();
        settle(&mut h, |a| a.tex_frame == Frame::Output && rendered(a));
        h.state_mut().add_mask(1);
        h.state_mut().target = Target::Mask(0);
        h.state_mut().params.masks[0].fx.vignette = 0.5;
        h.step();
        h.step();
        // the sliders now edit the mask: its eye hides the mask's vignette, not the photo's
        h.get_by_label("Hide Vignette").click();
        h.step();
        h.step();
        assert!(h.state().hidden.contains("@0.fx.vignette"), "{:?}", h.state().hidden);
        settle(&mut h, |a| a.last_sent.as_ref().is_some_and(|s| s.0.masks[0].fx.vignette == 0.0));
        assert_eq!(h.state().params.vignette, 0.0);
        assert_eq!(h.state().params.masks[0].fx.vignette, 0.5);
        // Adjust shares the choice, and edits the mask's own adjustments
        h.state_mut().tab = TABS.iter().position(|t| t.0 == Tab::Adjust).unwrap();
        h.state_mut().params.masks[0].adj.fade = 0.4;
        h.step();
        h.step();
        h.get_by_label("Hide Fade").click();
        h.step();
        h.step();
        assert!(h.state().hidden.contains("@0.adj.fade"));
        // deleting the mask puts Apply To back on the whole photo
        h.state_mut().remove_mask(0);
        h.step();
        assert_eq!(h.state().target, Target::Photo);
        assert!(h.state().hidden.is_empty());
    }

    #[test]
    fn e2e_apply_to_gives_a_layer_its_own_settings() {
        use egui_kittest::kittest::Queryable;
        let mut h = open_with_layer("layerlook");
        h.state_mut().tab = TABS.iter().position(|t| t.0 == Tab::Adjust).unwrap();
        h.state_mut().target = Target::Layer(0);
        h.step();
        h.step();
        // the card says what's being edited
        assert!(h.query_by_label_contains("Editing ").is_some());
        // the sliders edit the layer: its eye hides the layer's exposure, not the photo's
        h.state_mut().params.layers[0].adj.exposure = 1.0;
        h.step();
        h.step();
        h.get_by_label("Hide Exposure").click();
        h.step();
        h.step();
        assert!(h.state().hidden.contains("#0.adj.exposure"), "{:?}", h.state().hidden);
        settle(&mut h, |a| a.last_sent.as_ref().is_some_and(|s| s.0.layers[0].adj.exposure == 0.0));
        assert_eq!(h.state().params.exposure, 0.0);
        assert_eq!(h.state().params.layers[0].adj.exposure, 1.0);
        // Effects shares the choice
        h.state_mut().tab = TABS.iter().position(|t| t.0 == Tab::Effects).unwrap();
        h.state_mut().params.layers[0].fx.vignette = 0.5;
        h.step();
        h.step();
        h.get_by_label("Hide Vignette").click();
        h.step();
        h.step();
        assert!(h.state().hidden.contains("#0.fx.vignette"));
        assert_eq!(h.state().params.vignette, 0.0);
        // deleting the layer puts Apply To back on the whole photo
        h.state_mut().remove_layer(0);
        h.step();
        assert_eq!(h.state().target, Target::Photo);
        assert!(!h.state().hidden.iter().any(|k| k.starts_with('#')));
    }

    #[test]
    fn e2e_a_long_layer_name_keeps_the_sidebar() {
        // a long name once widened the Apply To card until the sidebar fell out of the window
        let dir = temp_dir("longname");
        let photo = test_photo(&dir);
        let layer = dir.join(format!("{}.png", "a_very_long_layer_file_name_".repeat(6)));
        std::fs::copy(test_layer_png(&dir), &layer).unwrap();
        let mut h = egui_kittest::Harness::builder().with_size(vec2(1400.0, 900.0)).build_eframe(move |cc| App::new(cc, Some(photo)));
        settle(&mut h, |a| a.doc.is_some());
        h.state_mut().load_layers(vec![layer], &egui::Context::default());
        settle(&mut h, |a| !a.params.layers.is_empty());
        h.state_mut().tab = TABS.iter().position(|t| t.0 == Tab::Adjust).unwrap();
        h.state_mut().target = Target::Layer(0);
        for _ in 0..10 {
            h.step();
        }
        let canvas = h.state().last_img_rect;
        assert!(canvas.right() < 1400.0 - 250.0, "the canvas took the sidebar's place: {canvas:?}");
        assert!(short_name(&"x".repeat(40)).chars().count() <= 22);
    }

    #[test]
    fn e2e_search_jumps_to_the_control() {
        let mut h = open_on("search", Tab::Masks);
        h.state_mut().tab = TABS.iter().position(|t| t.0 == Tab::Adjust).unwrap();
        settle(&mut h, |a| a.tex_frame == Frame::Output && rendered(a));
        h.state_mut().settings_open = true;
        h.state_mut().search = "vinette".into();
        h.step();
        let place = search::search(&h.state().search, true)[0];
        assert_eq!(place.label, "Vignette");
        let ctx = h.ctx.clone();
        h.state_mut().go_to(place, &ctx);
        h.step();
        let a = h.state();
        assert!(TABS[a.tab].0 == Tab::Effects);
        assert!(!a.settings_open);
        assert!(a.toast.as_ref().is_some_and(|t| t.0.contains("Effects › Optics")), "{:?}", a.toast);
    }

    #[test]
    fn e2e_noise_reduction_previews_hides_and_is_found() {
        use egui_kittest::kittest::Queryable;
        let mut h = open_on("denoise", Tab::Masks);
        h.state_mut().tab = TABS.iter().position(|t| t.0 == Tab::Adjust).unwrap();
        settle(&mut h, |a| a.tex_frame == Frame::Output && rendered(a));
        h.state_mut().params.denoise_luma = 0.7;
        h.state_mut().params.denoise_color = 0.5;
        settle(&mut h, |a| a.last_sent.as_ref().is_some_and(|s| s.0.denoise_luma == 0.7) && rendered(a));
        // its eye (below the fold here, so set as a click would) leaves
        // luminance out of the preview only, colour staying on
        assert!(h.query_by_label("Hide Luminance").is_some());
        h.state_mut().hidden.insert("denoise_luma".into());
        settle(&mut h, |a| a.last_sent.as_ref().is_some_and(|s| s.0.denoise_luma == 0.0 && s.0.denoise_color == 0.5) && rendered(a));
        assert_eq!(h.state().params.denoise_luma, 0.7, "the export keeps it");
        // a preset leaves the photo's noise reduction alone
        let look = h.state().builtin[0].1.clone();
        let p = h.state().params.with_look_from(&look);
        assert_eq!((p.denoise_luma, p.denoise_color), (0.7, 0.5));
        assert_eq!(preset_of(&h.state().params).denoise_luma, 0.0);
        // and the search finds it, even from a mask's own Adjust, which lacks it
        h.state_mut().add_mask(1);
        h.state_mut().target = Target::Mask(0);
        h.step();
        // (Luminance is still hidden from above, so its eye offers to show it)
        assert!(h.query_by_label("Show Luminance").is_none());
        let place = search::search("denoise", true)[0];
        assert_eq!(place.label, "Noise Reduction");
        let ctx = h.ctx.clone();
        h.state_mut().go_to(place, &ctx);
        h.step();
        assert!(TABS[h.state().tab].0 == Tab::Adjust);
        assert_eq!(h.state().target, Target::Photo);
        assert!(h.state().toast.as_ref().is_some_and(|t| t.0.contains("Whole Photo")), "{:?}", h.state().toast);
        assert!(h.query_by_label("Show Luminance").is_some());
    }

    #[test]
    fn e2e_overlay_stays_until_adjusting() {
        let mut h = open_on("overlay", Tab::Masks);
        h.state_mut().add_mask(1);
        std::thread::sleep(std::time::Duration::from_millis(1800));
        h.step();
        let ctx = egui::Context::default();
        assert!(h.state().overlay_wanted(&ctx).is_some(), "still showing long after adding");
        h.state_mut().overlay_hold = false; // what touching an adjustment does
        assert!(h.state().overlay_wanted(&ctx).is_none());
    }

    #[test]
    fn e2e_clone_tool_copies_from_the_source() {
        let mut h = open_on("clone", Tab::Retouch);
        let r = h.state().last_img_rect;
        let (src, dst) = (r.lerp_inside(vec2(0.8, 0.3)), r.lerp_inside(vec2(0.2, 0.6)));
        // Ctrl+click picks the source
        click(&mut h, src, egui::Modifiers::COMMAND);
        assert!(h.state().clone_source.is_some());
        assert!(h.state().params.retouch.is_empty());
        drag(&mut h, dst, dst + vec2(60.0, 0.0));
        let st = &h.state().params.retouch;
        assert_eq!(st.len(), 1);
        assert!(st[0].pts.len() > 3);
        let map = h.state().mask_map(r);
        let (ns, nd) = (map.s2n(src), map.s2n(dst));
        assert!((st[0].offset[0] - (ns[0] - nd[0])).abs() < 0.01 && (st[0].offset[1] - (ns[1] - nd[1])).abs() < 0.01);
        // the rendered preview changed where it was painted: the test photo's red
        // grows to the right, so copying from the right makes the spot redder
        settle(&mut h, rendered);
        let im = h.state().last_image.clone().unwrap();
        let at = |p: Pos2| {
            let u = ((p.x - r.left()) / r.width() * im.size[0] as f32) as usize;
            let v = ((p.y - r.top()) / r.height() * im.size[1] as f32) as usize;
            im.pixels[v * im.size[0] + u]
        };
        let painted = at(dst + vec2(30.0, 0.0));
        let below = at(dst + vec2(30.0, 120.0));
        assert!(painted.r() as i32 > below.r() as i32 + 60, "painted {painted:?} vs untouched {below:?}");
    }

    /// While a clone stroke is painted it shows on the canvas at once, with
    /// no render in between; the render that follows looks the same.
    #[test]
    fn e2e_clone_stroke_shows_while_painting() {
        let mut h = open_on("clone_live", Tab::Retouch);
        let r = h.state().last_img_rect;
        let (src, dst) = (r.lerp_inside(vec2(0.8, 0.3)), r.lerp_inside(vec2(0.2, 0.6)));
        click(&mut h, src, egui::Modifiers::COMMAND);
        settle(&mut h, rendered);
        let to = dst + vec2(60.0, 0.0);
        h.hover_at(dst);
        h.step();
        h.drag_at(dst);
        h.step();
        let gen0 = h.state().generation;
        for k in 1..=12 {
            h.hover_at(dst + (to - dst) * (k as f32 / 12.0));
            h.step();
        }
        let pick = |im: &egui::ColorImage, p: Pos2| {
            let u = ((p.x - r.left()) / r.width() * im.size[0] as f32) as usize;
            let v = ((p.y - r.top()) / r.height() * im.size[1] as f32) as usize;
            im.pixels[v * im.size[0] + u]
        };
        {
            let a = h.state();
            assert_eq!(a.generation, gen0, "no render while painting");
            let live = a.clone_live.as_ref().expect("the stroke is drawn live");
            let base = a.last_image.clone().unwrap();
            let (painted, plain) = (pick(&live.out, dst + vec2(30.0, 0.0)), pick(&base, dst + vec2(30.0, 0.0)));
            assert!(painted.r() as i32 > plain.r() as i32 + 60, "live {painted:?} vs before {plain:?}");
            assert_eq!(pick(&live.out, dst + vec2(30.0, 120.0)).a(), 0, "nothing drawn off the stroke");
        }
        h.drop_at(to);
        h.step();
        settle(&mut h, |a| rendered(a) && a.clone_live.as_ref().and_then(|l| l.until).is_some_and(|g| a.shown_gen >= g));
        let a = h.state();
        let (live, im) = (pick(&a.clone_live.as_ref().unwrap().out, dst + vec2(30.0, 0.0)), pick(&a.last_image.clone().unwrap(), dst + vec2(30.0, 0.0)));
        assert!((live.r() as i32 - im.r() as i32).abs() < 16 && (live.g() as i32 - im.g() as i32).abs() < 16, "live {live:?} vs rendered {im:?}");
    }

    #[test]
    fn e2e_horizon_line_tilts_and_levels() {
        let mut h = open_on("horizon", Tab::Crop);
        h.state_mut().horizon = Some(Horizon { c: [0.5, 0.5], angle: 0.0 });
        h.step();
        let img = h.state().last_img_rect;
        let (_, _, end) = h.state().horizon.unwrap().points(img);
        drag(&mut h, end, end + vec2(0.0, 40.0));
        let a = h.state().horizon.unwrap().angle;
        assert!(a.to_degrees() > 5.0, "dragging the right end down tilts the line: {}", a.to_degrees());
        assert_eq!(h.state().params.crop, pipeline::FULL_CROP, "the crop did not move");
        // the middle moves it up and down
        let (c, _, _) = h.state().horizon.unwrap().points(img);
        drag(&mut h, c, c - vec2(0.0, 80.0));
        assert!(h.state().horizon.unwrap().c[1] < 0.45);
    }

    /// Renders the README screenshots into `assets/screenshots/` with Still's
    /// own look (an empty settings folder, so no theme plugin is on).
    /// `STILL_SHOWCASE` names a folder with `editor.jpg`, `adjust.jpg`,
    /// `glitch.jpg` and a `photos/` folder of photos to browse.
    /// Run: `STILL_SHOWCASE=dir cargo test --release showcase -- --ignored`
    #[test]
    #[ignore]
    fn showcase() {
        let src = PathBuf::from(std::env::var("STILL_SHOWCASE").expect("STILL_SHOWCASE"));
        let cfg = temp_dir("showcase-config");
        // SAFETY: the only test running (it's ignored unless asked for by name)
        unsafe { std::env::set_var("XDG_CONFIG_HOME", &cfg) };
        let out = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets/screenshots");
        std::fs::create_dir_all(&out).unwrap();
        let save = |h: &mut egui_kittest::Harness<'_, App>, name: &str| {
            for _ in 0..20 {
                h.step();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            let img = image::DynamicImage::ImageRgba8(h.render().unwrap()).to_rgb8();
            let f = std::fs::File::create(out.join(name)).unwrap();
            image::codecs::jpeg::JpegEncoder::new_with_quality(f, 90)
                .encode_image(&img)
                .unwrap();
        };
        let open = |photo: PathBuf, tab: Tab, preset: &str| {
            let mut h = egui_kittest::Harness::builder()
                .with_size(vec2(1440.0, 900.0))
                .with_pixels_per_point(1.5)
                .wgpu()
                .build_eframe(move |cc| App::new(cc, Some(photo)));
            settle(&mut h, |a| a.doc.is_some());
            let look = h
                .state()
                .builtin
                .iter()
                .find(|(n, _)| n == preset)
                .unwrap()
                .1
                .clone();
            let a = h.state_mut();
            a.params = a.params.with_look_from(&look);
            a.tab = TABS.iter().position(|t| t.0 == tab).unwrap();
            for _ in 0..10 {
                h.step();
            }
            settle(&mut h, rendered);
            h
        };

        // camera-style names and a plain folder, since the title bar and the
        // Photos sidebar show them
        let work = std::env::temp_dir().join("Photos").join("Highlands");
        let _ = std::fs::remove_dir_all(&work);
        std::fs::create_dir_all(&work).unwrap();
        let copy = |from: &str, to: &str| {
            let p = work.join(to);
            std::fs::copy(src.join(from), &p).unwrap();
            p
        };
        let mut h = open(copy("editor.jpg", "DSC_0412.jpg"), Tab::Presets, "Overcast");
        save(&mut h, "presets.jpg");
        let mut h = open(copy("adjust.jpg", "DSC_1187.jpg"), Tab::Adjust, "Matte");
        save(&mut h, "adjust.jpg");
        let mut h = open(copy("glitch.jpg", "DSC_2203.jpg"), Tab::Glitch, "Sorted");
        save(&mut h, "glitch.jpg");

        let _ = std::fs::remove_dir_all(&work);
        std::fs::create_dir_all(&work).unwrap();
        let mut names: Vec<_> = std::fs::read_dir(src.join("photos"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        for n in &names {
            std::fs::copy(src.join("photos").join(n), work.join(n)).unwrap();
        }
        let first = work.join(&names[0]);
        let mut h = open(first.clone(), Tab::Presets, "Original");
        h.state_mut().photos = true;
        h.state_mut().browse_open(work.clone(), Some(first));
        for _ in 0..300 {
            h.step();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        save(&mut h, "photos.jpg");
    }
}
