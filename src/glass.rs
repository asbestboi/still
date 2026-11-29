//! The glass material: what a theme plugin with `"material": "glass"` draws.
//!
//! The material is drawn as egui meshes, so it works on any renderer:
//! - a small, blurred, saturated copy of the photo is kept as a texture
//!   (the "backdrop"); glass over the canvas samples it, which reads as
//!   frosted glass over the real photo;
//! - each piece of glass is a stack of rings that follow its rounded outline,
//!   dense at the rim; near the rim the backdrop is sampled further in, which
//!   is the lens-like refraction of a domed edge (as in kwin-effects-glass:
//!   rounded-rect SDF, concave bevel profile, rim specular);
//! - a tint, a lift of light, a directional specular rim and a soft shadow
//!   are blended on top, and controls swell and glow under the pointer with
//!   bouncy springs.
//!
//! Everything here is off unless the enabled theme asks for glass
//! (`crate::plugins::theme()`); the numbers below are the defaults a theme
//! file can override.

use crate::ui_kit::{self as k, Btn};
use egui::{
    Align2, Color32, ColorImage, CornerRadius, Id, Mesh, Painter, Pos2, Rect, Response, Sense, Shape, TextureHandle,
    TextureId, Ui, Vec2, epaint::Vertex, pos2, vec2,
};
use std::sync::Arc;

/// The current theme, when it draws with glass.
pub fn on() -> Option<Arc<crate::theme::Theme>> {
    crate::plugins::theme().filter(|t| t.glass)
}

/// Grouped cards: the theme's card colour on glass, Still's own otherwise.
pub fn card() -> Color32 {
    on().map_or(k::CARD, |t| t.card)
}

#[derive(Clone, Copy)]
pub enum Surface {
    /// bars, badges and toasts over the photo
    Hud,
    /// like Hud, a little more solid (cards with text)
    Card,
}

/// Draw a floating surface over the canvas with the theme's glass.
/// Returns false (and draws nothing) when the theme isn't glass.
pub fn surface(painter: &Painter, rect: Rect, radius: f32, s: Surface, opacity: f32) -> bool {
    let Some(t) = on() else { return false };
    let look = match s {
        Surface::Hud => t.hud,
        Surface::Card => Look { tint_a: (t.hud.tint_a + 0.3).min(1.0), ..t.hud },
    };
    panel(painter, rect, radius, look.opacity(opacity));
    true
}

/// Grouped cards on glass: a breath of white instead of an opaque grey.
pub const CARD: Color32 = Color32::from_rgba_premultiplied(15, 15, 16, 15);

// ---------------------------------------------------------------------------
// The look of a piece of glass
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
pub struct Look {
    /// colour mixed over what is behind, and how much of it
    pub tint: [u8; 3],
    pub tint_a: f32,
    /// light added everywhere (glass is brighter than what's behind it)
    pub lift: f32,
    /// strength of the thin specular rim
    pub rim: f32,
    /// how far (points) the rim bends the backdrop
    pub refract: f32,
    /// width of the bevel (points)
    pub bevel: f32,
    /// > 1 magnifies what is behind (a lens)
    pub zoom: f32,
    pub shadow: f32,
    pub opacity: f32,
    /// a pool of light (pressed / hovered pointer), strength 0..1
    pub glow_at: Option<Pos2>,
    pub glow: f32,
    /// sample the photo mirrored past the canvas edge (Apple's background
    /// extension under a sidebar), with this opacity
    pub extend: f32,
}

impl Look {
    /// Floating controls over the photo: HUD, bars, toasts.
    pub const HUD: Look = Look {
        tint: [24, 24, 28],
        tint_a: 0.34,
        lift: 0.075,
        rim: 0.75,
        refract: 9.0,
        bevel: 12.0,
        zoom: 1.0,
        shadow: 0.30,
        opacity: 1.0,
        glow_at: None,
        glow: 0.0,
        extend: 0.0,
    };
    /// Toolbar buttons and other everyday controls.
    pub const REGULAR: Look = Look { tint: [70, 70, 78], tint_a: 0.42, lift: 0.05, rim: 0.7, refract: 6.0, bevel: 9.0, shadow: 0.22, ..Look::HUD };
    /// Almost colourless: only the rim and a little light give it away.
    pub const CLEAR: Look = Look { tint: [255, 255, 255], tint_a: 0.0, lift: 0.032, rim: 0.62, refract: 6.0, bevel: 9.0, shadow: 0.12, ..Look::HUD };
    /// The big sidebar panel.
    pub const SIDEBAR: Look = Look {
        tint: [26, 26, 30],
        tint_a: 0.58,
        lift: 0.028,
        rim: 0.5,
        refract: 14.0,
        bevel: 18.0,
        shadow: 0.38,
        extend: 0.32,
        ..Look::HUD
    };
    /// Sheets (export, settings).
    pub const SHEET: Look = Look { tint: [30, 30, 34], tint_a: 0.72, lift: 0.04, rim: 0.6, refract: 14.0, bevel: 18.0, shadow: 0.0, ..Look::HUD };

    pub fn opacity(self, o: f32) -> Look {
        Look { opacity: self.opacity * o.clamp(0.0, 1.0), ..self }
    }
    pub fn tinted(self, c: Color32, a: f32) -> Look {
        Look { tint: [c.r(), c.g(), c.b()], tint_a: a, ..self }
    }
}

// ---------------------------------------------------------------------------
// Backdrop: a blurred copy of the photo on the canvas
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Backdrop {
    tex: TextureHandle,
    key: (usize, i32),
    /// texels of the photo, without the transparent border
    tw: f32,
    th: f32,
    pad: f32,
    img: Rect,
    canvas: Rect,
    bg: Color32,
    frame: u64,
}

fn backdrop_id() -> Id {
    Id::unique("liquid_glass_backdrop")
}

fn backdrop(ctx: &egui::Context) -> Option<Backdrop> {
    let b = ctx.data(|d| d.get_temp::<Backdrop>(backdrop_id()))?;
    // painted this frame or the one before (panels are laid out before the canvas)
    (b.frame + 1 >= ctx.cumulative_frame_nr()).then_some(b)
}

/// Called by the canvas once it knows where the photo is on screen.
pub fn set_backdrop(ctx: &egui::Context, image: Option<&Arc<ColorImage>>, img: Rect, canvas: Rect, bg: Color32) {
    let Some(image) = image else {
        ctx.data_mut(|d| d.remove::<Backdrop>(backdrop_id()));
        return;
    };
    let [iw, ih] = image.size;
    if iw == 0 || ih == 0 || !img.is_positive() {
        return;
    }
    // about one texel every three points on screen, in quarter-octave steps
    let want = (img.width().max(img.height()) / 3.0).clamp(24.0, 420.0);
    let bucket = (want.log2() * 4.0).round() as i32;
    let key = (Arc::as_ptr(image) as usize, bucket);
    let frame = ctx.cumulative_frame_nr();
    let old = ctx.data(|d| d.get_temp::<Backdrop>(backdrop_id()));
    if let Some(mut b) = old.clone().filter(|b| b.key == key) {
        b.img = img;
        b.canvas = canvas;
        b.bg = bg;
        b.frame = frame;
        ctx.data_mut(|d| d.insert_temp(backdrop_id(), b));
        return;
    }
    let long = 2f32.powf(bucket as f32 / 4.0);
    let s = long / iw.max(ih) as f32;
    let (tw, th) = (((iw as f32 * s).round() as usize).max(4), ((ih as f32 * s).round() as usize).max(4));
    let (pixels, w, h, pad) = blurred(image, tw, th);
    let ci = ColorImage::new([w, h], pixels);
    let tex = match old {
        Some(b) => {
            let mut t = b.tex;
            t.set(ci, egui::TextureOptions::LINEAR);
            t
        }
        None => ctx.load_texture("liquid_glass_backdrop", ci, egui::TextureOptions::LINEAR),
    };
    let b = Backdrop { tex, key, tw: tw as f32, th: th as f32, pad: pad as f32, img, canvas, bg, frame };
    ctx.data_mut(|d| d.insert_temp(backdrop_id(), b));
}

/// Downscale, saturate a little, and blur with a transparent border so the
/// photo's edge fades softly into the canvas.
fn blurred(src: &ColorImage, tw: usize, th: usize) -> (Vec<Color32>, usize, usize, usize) {
    const R: usize = 3; // box radius in texels, three passes ≈ gaussian
    let pad = 3 * R + 2;
    let (w, h) = (tw + 2 * pad, th + 2 * pad);
    let [iw, ih] = src.size;
    let mut buf = vec![[0f32; 4]; w * h];
    // stratified 4×4 samples per texel
    const S: usize = 4;
    for y in 0..th {
        for x in 0..tw {
            let mut acc = [0f32; 4];
            for sy in 0..S {
                for sx in 0..S {
                    let fx = (x as f32 + (sx as f32 + 0.5) / S as f32) / tw as f32;
                    let fy = (y as f32 + (sy as f32 + 0.5) / S as f32) / th as f32;
                    let px = ((fx * iw as f32) as usize).min(iw - 1);
                    let py = ((fy * ih as f32) as usize).min(ih - 1);
                    let c = src.pixels[py * iw + px];
                    acc[0] += c.r() as f32;
                    acc[1] += c.g() as f32;
                    acc[2] += c.b() as f32;
                    acc[3] += c.a() as f32;
                }
            }
            let n = (S * S) as f32;
            let (r, g, b, a) = (acc[0] / n, acc[1] / n, acc[2] / n, acc[3] / n);
            // vibrancy: a touch more saturation and light, like the KWin glass
            let l = 0.2126 * r + 0.7152 * g + 0.0722 * b;
            let sat = 1.28;
            let br = 1.05;
            let f = |c: f32| ((l + (c - l) * sat) * br).clamp(0.0, a.max(1.0));
            buf[(y + pad) * w + x + pad] = [f(r), f(g), f(b), a];
        }
    }
    let mut tmp = vec![[0f32; 4]; w * h];
    for _ in 0..3 {
        box_pass(&buf, &mut tmp, w, h, R, true);
        box_pass(&tmp, &mut buf, w, h, R, false);
    }
    let px = buf
        .iter()
        .map(|c| {
            let a = c[3].clamp(0.0, 255.0);
            Color32::from_rgba_premultiplied(c[0].min(a) as u8, c[1].min(a) as u8, c[2].min(a) as u8, a as u8)
        })
        .collect();
    (px, w, h, pad)
}

fn box_pass(src: &[[f32; 4]], dst: &mut [[f32; 4]], w: usize, h: usize, r: usize, horizontal: bool) {
    let (n, m) = if horizontal { (h, w) } else { (w, h) };
    let at = |i: usize, j: usize| if horizontal { i * w + j } else { j * w + i };
    let norm = 1.0 / (2 * r + 1) as f32;
    for i in 0..n {
        let mut acc = [0f32; 4];
        // window [j-r, j+r], zero outside
        for j in 0..=r.min(m - 1) {
            let c = src[at(i, j)];
            for k in 0..4 {
                acc[k] += c[k];
            }
        }
        for j in 0..m {
            let o = &mut dst[at(i, j)];
            for k in 0..4 {
                o[k] = acc[k] * norm;
            }
            if j + r + 1 < m {
                let c = src[at(i, j + r + 1)];
                for k in 0..4 {
                    acc[k] += c[k];
                }
            }
            if j >= r {
                let c = src[at(i, j - r)];
                for k in 0..4 {
                    acc[k] -= c[k];
                }
            }
        }
    }
}

impl Backdrop {
    fn uv(&self, q: Pos2) -> Pos2 {
        let u = (self.pad + (q.x - self.img.left()) / self.img.width() * self.tw) / (self.tw + 2.0 * self.pad);
        let v = (self.pad + (q.y - self.img.top()) / self.img.height() * self.th) / (self.th + 2.0 * self.pad);
        pos2(u, v)
    }
}

// ---------------------------------------------------------------------------
// Geometry: rings that follow a rounded rectangle
// ---------------------------------------------------------------------------

struct Ring {
    d: f32,
    pts: Vec<(Pos2, Vec2)>,
}

/// Points of the outline inset by `d` (negative: outset), with outward normals.
/// Every ring has the same number of points, so neighbours join as strips.
fn ring(rect: Rect, r: f32, d: f32, k: usize, mx: usize, my: usize) -> Ring {
    let hw = rect.width() / 2.0;
    let hh = rect.height() / 2.0;
    let d_clamped = d.min(hw.min(hh));
    let rr = Rect::from_center_size(rect.center(), vec2((hw - d_clamped) * 2.0, (hh - d_clamped) * 2.0).max(Vec2::ZERO));
    let rad = (r - d).clamp(0.0, (rr.width().min(rr.height())) / 2.0);
    let corners = [
        (pos2(rr.left() + rad, rr.top() + rad), std::f32::consts::PI),
        (pos2(rr.right() - rad, rr.top() + rad), 1.5 * std::f32::consts::PI),
        (pos2(rr.right() - rad, rr.bottom() - rad), 0.0),
        (pos2(rr.left() + rad, rr.bottom() - rad), 0.5 * std::f32::consts::PI),
    ];
    let edge_n = [vec2(0.0, -1.0), vec2(1.0, 0.0), vec2(0.0, 1.0), vec2(-1.0, 0.0)];
    let mut pts = Vec::with_capacity(4 * (k + 1) + 2 * (mx + my));
    for (ci, (c, a0)) in corners.iter().enumerate() {
        for i in 0..=k {
            let a = a0 + i as f32 / k as f32 * std::f32::consts::FRAC_PI_2;
            let n = vec2(a.cos(), a.sin());
            pts.push((*c + n * rad, n));
        }
        // straight edge to the next corner
        let (next, na0) = corners[(ci + 1) % 4];
        let from = *c + vec2((a0 + std::f32::consts::FRAC_PI_2).cos(), (a0 + std::f32::consts::FRAC_PI_2).sin()) * rad;
        let to = next + vec2(na0.cos(), na0.sin()) * rad;
        let m = if ci % 2 == 0 { mx } else { my };
        for i in 1..=m {
            let t = i as f32 / (m + 1) as f32;
            pts.push((from + (to - from) * t, edge_n[ci]));
        }
    }
    Ring { d, pts }
}

fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// The concave bevel profile of kwin-effects-glass: 1 at the rim, falling
/// quickly towards the inside.
fn concave(d: f32, bevel: f32) -> f32 {
    let e = 1.0 - (d / bevel.max(0.1)).clamp(0.0, 1.0);
    1.0 - (1.0 - smoothstep(0.0, 1.0, e).powf(2.2)).max(0.0).sqrt()
}

fn rings_for(rect: Rect, r: f32, look: &Look, dense: bool) -> (Vec<Ring>, f32) {
    let half = (rect.width().min(rect.height()) / 2.0).max(0.5);
    let bevel = look.bevel.min(half * 0.85).max(1.0);
    let mut ds = vec![-0.6, 0.55, 1.3, 2.3];
    let n = 6;
    for i in 1..=n {
        let d = 2.3 + (bevel - 2.3).max(0.0) * (i as f32 / n as f32).powf(1.5);
        if d > *ds.last().unwrap() + 0.3 && d < half {
            ds.push(d);
        }
    }
    let step = if dense { 7.0 } else { (half / 3.0).max(12.0) };
    let mut d = ds.last().copied().unwrap_or(0.0) + step;
    while d < half - 0.5 {
        ds.push(d);
        d += step;
    }
    ds.retain(|d| *d < half);
    ds.push(half);
    let k = ((r * 0.6).ceil() as usize).clamp(3, 12);
    let seg = if dense { 14.0 } else { 40.0 };
    let mx = ((rect.width() - 2.0 * r).max(0.0) / seg) as usize;
    let my = ((rect.height() - 2.0 * r).max(0.0) / seg) as usize;
    (ds.into_iter().map(|d| ring(rect, r, d, k, mx, my)).collect(), bevel)
}

fn strips(mesh: &mut Mesh, rings: usize, per: usize) {
    for i in 0..rings.saturating_sub(1) {
        let a = (i * per) as u32;
        let b = ((i + 1) * per) as u32;
        for j in 0..per as u32 {
            let jn = (j + 1) % per as u32;
            mesh.add_triangle(a + j, a + jn, b + jn);
            mesh.add_triangle(a + j, b + jn, b + j);
        }
    }
}

// ---------------------------------------------------------------------------
// Drawing glass
// ---------------------------------------------------------------------------

/// All the shapes of one piece of glass.
/// `layer`: glass only sees the photo when drawn on the window's own layer,
/// not from inside a sheet or popup that floats above it.
pub fn glass_shapes(ctx: &egui::Context, rect: Rect, radius: f32, look: Look, layer: egui::LayerId) -> Vec<Shape> {
    let dense = false;
    let mut out = Vec::new();
    if !rect.is_positive() || look.opacity <= 0.003 {
        return out;
    }
    let r = radius.min(rect.width().min(rect.height()) / 2.0);
    let o = look.opacity;

    if look.shadow > 0.0 {
        let a = (look.shadow * o * 255.0) as u8;
        let s = egui::Shadow { offset: [0, 4], blur: 18, spread: 0, color: Color32::from_black_alpha(a / 2) };
        out.push(Shape::Rect(s.as_shape(rect, CornerRadius::same(r.round() as u8))));
        let s = egui::Shadow { offset: [0, 1], blur: 3, spread: 0, color: Color32::from_black_alpha(a / 3) };
        out.push(Shape::Rect(s.as_shape(rect, CornerRadius::same(r.round() as u8))));
    }

    let (rings, bevel) = rings_for(rect, r, &look, dense || look.glow_at.is_some());
    let per = rings[0].pts.len();
    let feather = |d: f32| ((d + 0.6) / 1.15).clamp(0.0, 1.0);
    let center = rect.center();

    // the photo, frosted and bent at the rim
    let bd = backdrop(ctx).filter(|_| layer.order == egui::Order::Background);
    let direct = bd.as_ref().filter(|b| b.canvas.intersects(rect) && b.img.expand(30.0).intersects(rect));
    if let Some(b) = direct {
        let mut base = Mesh::default();
        let mut photo = Mesh::with_texture(b.tex.id());
        for ring in &rings {
            let f = feather(ring.d) * o;
            let c = concave(ring.d, bevel);
            for (p, n) in &ring.pts {
                let q = *p - *n * c * look.refract;
                let q = center + (q - center) / look.zoom;
                base.vertices.push(Vertex { pos: *p, uv: egui::epaint::WHITE_UV, color: b.bg.gamma_multiply(f) });
                photo.vertices.push(Vertex { pos: *p, uv: b.uv(q), color: Color32::from_white_alpha((f * 255.0) as u8) });
            }
        }
        strips(&mut base, rings.len(), per);
        strips(&mut photo, rings.len(), per);
        out.push(Shape::mesh(base));
        out.push(Shape::mesh(photo));
    } else if let Some(b) = bd.as_ref().filter(|b| look.extend > 0.0 && rect.left() >= b.canvas.right() - 1.0) {
        // background extension: the canvas mirrored past its right edge
        let mut photo = Mesh::with_texture(b.tex.id());
        let edge = b.canvas.right();
        for ring in &rings {
            let f = feather(ring.d) * o * look.extend;
            let c = concave(ring.d, bevel);
            for (p, n) in &ring.pts {
                let q = *p - *n * c * look.refract;
                let q = pos2(edge - (q.x - edge), q.y);
                photo.vertices.push(Vertex { pos: *p, uv: b.uv(q), color: Color32::from_white_alpha((f * 255.0) as u8) });
            }
        }
        strips(&mut photo, rings.len(), per);
        out.push(Shape::mesh(photo));
    }

    // tint, light, rim
    let light_dir = vec2(-0.5, -1.0).normalized();
    let glow_sigma = (rect.height().max(rect.width() * 0.35)) * 0.7;
    let mut top = Mesh::default();
    for ring in &rings {
        let f = feather(ring.d) * o;
        let c = concave(ring.d, bevel);
        // thin specular line just inside the edge
        let band = if ring.d <= 0.0 { 0.0 } else if ring.d < 1.0 { 1.0 } else if ring.d < 2.0 { 0.22 } else { 0.0 };
        for (p, n) in &ring.pts {
            let facing = n.dot(light_dir).max(0.0).powf(2.0);
            let back = (-n.dot(light_dir)).max(0.0).powf(2.0);
            let rim = look.rim * band * (0.07 + 0.93 * facing + 0.45 * back);
            let bevel_light = 0.10 * c;
            let ty = ((p.y - rect.top()) / rect.height()).clamp(0.0, 1.0);
            let sheen = 0.045 * (1.0 - ty);
            let glow = look.glow_at.map_or(0.0, |g| look.glow * (-(*p - g).length_sq() / (2.0 * glow_sigma * glow_sigma)).exp());
            let light = (look.lift + rim + bevel_light + sheen + glow).min(1.0);
            let a = look.tint_a;
            let rgb = |t: u8| ((t as f32 * a + 255.0 * light) * f).min(255.0) as u8;
            let col = Color32::from_rgba_premultiplied(rgb(look.tint[0]), rgb(look.tint[1]), rgb(look.tint[2]), (a * f * 255.0) as u8);
            top.vertices.push(Vertex { pos: *p, uv: egui::epaint::WHITE_UV, color: col });
        }
    }
    strips(&mut top, rings.len(), per);
    out.push(Shape::mesh(top));
    out
}

/// A piece of glass with no interaction.
pub fn panel(painter: &Painter, rect: Rect, radius: f32, look: Look) {
    let shapes = glass_shapes(painter.ctx(), rect, radius, look, painter.layer_id());
    painter.extend(shapes);
}

/// The sidebar sits on a floating sheet of glass, inset from the window.
pub fn sidebar_backdrop(ui: &mut Ui) {
    let Some(t) = on().filter(|t| t.floating_sidebar) else { return };
    let inner = ui.max_rect();
    let r = Rect::from_min_max(inner.min - vec2(13.0, 12.0), inner.max + vec2(13.0, 6.0));
    let painter = ui.painter().with_clip_rect(r.expand(30.0));
    panel(&painter, r, t.sidebar_radius, t.sidebar);
}

// ---------------------------------------------------------------------------
// Glass under an Area whose size is only known once it's laid out (sheets)
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct Pending(Vec<(egui::LayerId, egui::layers::ShapeIdx, f32, f32)>);

fn pending_id() -> Id {
    Id::unique("liquid_glass_pending")
}

/// Use as an Area frame's fill: with a glass theme, keeps a slot for the
/// glass (filled in at the end of the frame); otherwise returns `flat`.
pub fn area_backdrop(ui: &mut Ui, radius: f32, flat: Color32) -> Color32 {
    if on().is_none() {
        return flat;
    }
    let idx = ui.painter().add(Shape::Noop);
    let layer = ui.layer_id();
    let opacity = ui.opacity();
    ui.ctx().data_mut(|d| d.get_temp_mut_or_default::<Pending>(pending_id()).0.push((layer, idx, radius, opacity)));
    Color32::TRANSPARENT
}

pub fn end_frame(ctx: &egui::Context) {
    let Some(t) = on() else { return };
    let list = ctx.data_mut(|d| std::mem::take(&mut d.get_temp_mut_or_default::<Pending>(pending_id()).0));
    for (layer, idx, radius, opacity) in list {
        let Some(rect) = ctx.memory(|m| m.area_rect(layer.id)) else { continue };
        let painter = Painter::new(ctx.clone(), layer, rect.expand(60.0));
        let shapes = glass_shapes(ctx, rect, radius, t.sheet.opacity(opacity), egui::LayerId::background());
        painter.set(idx, Shape::Vec(shapes));
    }
}

// ---------------------------------------------------------------------------
// Style
// ---------------------------------------------------------------------------

/// Popups and widgets that egui draws itself, to sit with the glass.
pub fn style(ctx: &egui::Context) {
    if on().is_none() {
        return;
    }
    ctx.all_styles_mut(|style| {
        let v = &mut style.visuals;
        v.window_fill = Color32::from_rgba_premultiplied(34, 34, 38, 246);
        v.window_stroke = egui::Stroke::new(1.0, Color32::from_white_alpha(30));
        v.window_corner_radius = CornerRadius::same(18);
        v.menu_corner_radius = CornerRadius::same(14);
        v.popup_shadow = egui::Shadow { offset: [0, 10], blur: 34, spread: 0, color: Color32::from_black_alpha(120) };
        v.window_shadow = v.popup_shadow;
        for w in [&mut v.widgets.inactive, &mut v.widgets.hovered, &mut v.widgets.active, &mut v.widgets.open] {
            w.corner_radius = CornerRadius::same(10);
        }
        v.widgets.inactive.weak_bg_fill = Color32::from_white_alpha(20);
        v.widgets.inactive.bg_fill = Color32::from_white_alpha(20);
        v.widgets.hovered.weak_bg_fill = Color32::from_white_alpha(34);
        v.widgets.hovered.bg_fill = Color32::from_white_alpha(34);
        v.widgets.active.weak_bg_fill = Color32::from_white_alpha(46);
        v.widgets.active.bg_fill = Color32::from_white_alpha(46);
        v.extreme_bg_color = Color32::from_black_alpha(90);
    });
}

// ---------------------------------------------------------------------------
// Controls
// ---------------------------------------------------------------------------

/// Press feedback shared by the controls: a bouncy swell and a pool of light
/// under the pointer. Returns (scale 0..~1.1, light).
fn liquid_press(ui: &Ui, id: Id, resp: &Response, enabled: bool) -> (f32, f32) {
    let bounce = on().map_or(0.58, |t| t.bounce);
    let pressed = enabled && resp.is_pointer_button_down_on();
    let hovered = enabled && resp.hovered();
    // under-damped: it overshoots and settles, like a drop of liquid
    let p = k::spring(ui.ctx(), id.with("glass_p"), if pressed { 1.0 } else { 0.0 }, bounce, 0.34);
    let h = k::spring(ui.ctx(), id.with("glass_h"), if hovered { 1.0 } else { 0.0 }, 1.0, 0.2);
    (p, h)
}

fn swell(rect: Rect, p: f32, by: f32) -> Rect {
    let s = 1.0 + by * p;
    Rect::from_center_size(rect.center(), rect.size() * s + Vec2::splat(by * 10.0 * p.max(0.0)))
}

/// Pull the glass a little towards a pointer dragging away from it.
fn stretch(ui: &Ui, rect: Rect, p: f32) -> Rect {
    let Some(ptr) = ui.ctx().pointer_latest_pos() else { return rect };
    let d = ptr - rect.center();
    let pull = vec2(d.x.clamp(-1.0, 1.0) * (d.x.abs() - rect.width() / 2.0).max(0.0).min(40.0), d.y.clamp(-1.0, 1.0) * (d.y.abs() - rect.height() / 2.0).max(0.0).min(40.0)) * 0.08 * p.clamp(0.0, 1.0);
    rect.translate(pull * 0.6).expand2(pull.abs() * 0.4)
}

pub fn button(ui: &mut Ui, text: &str, kind: Btn, enabled: bool) -> Response {
    let t = on().expect("glass theme");
    let f = if kind == Btn::Primary { k::font_semibold(13.0) } else { k::font(13.0) };
    let galley = ui.painter().layout_no_wrap(text.to_string(), f.clone(), k::LABEL);
    let pad = if kind == Btn::Plain { 12.0 } else { 15.0 };
    let size = vec2(galley.size().x + pad * 2.0, 30.0);
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(size, sense);
    k::found(ui, rect, text);
    let (p, h) = liquid_press(ui, resp.id, &resp, enabled);
    let pressed = enabled && resp.is_pointer_button_down_on();
    let r = stretch(ui, swell(rect, p, t.swell), if pressed { p } else { 0.0 });
    let pointer = ui.ctx().pointer_latest_pos();
    let mut look = match kind {
        Btn::Primary => t.control.tinted(k::ACCENT, 0.86),
        Btn::Secondary => t.control,
        Btn::Plain => t.clear,
    };
    look.lift += 0.035 * h;
    if enabled && (pressed || h > 0.01) {
        look.glow_at = pointer;
        look.glow = 0.07 * h + 0.22 * p.max(0.0);
    }
    if !enabled {
        look = look.opacity(0.45);
    }
    let painter = ui.painter();
    painter.extend(glass_shapes(ui.ctx(), r, r.height() / 2.0, look, ui.layer_id()));
    let fg = if !enabled {
        k::LABEL3
    } else if kind == Btn::Primary {
        Color32::WHITE
    } else {
        k::LABEL
    };
    // the label swells with the glass
    let scale = r.height() / rect.height();
    if (scale - 1.0).abs() > 0.004 {
        let g = painter.layout_no_wrap(text.to_string(), egui::FontId::new(f.size * scale, f.family), fg);
        painter.galley(r.center() - g.size() / 2.0, g, fg);
    } else {
        painter.galley(r.center() - galley.size() / 2.0, galley, fg);
    }
    if enabled && resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp
}

pub fn segmented(ui: &mut Ui, id_salt: &str, selected: &mut usize, labels: &[&str]) -> bool {
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(width, 30.0), Sense::hover());
    let id = ui.scope_id().with(id_salt);
    let n = labels.len().max(1);
    let inset = 2.5;
    let seg_w = (rect.width() - 2.0 * inset) / n as f32;
    let mut changed = false;
    for l in labels {
        k::found(ui, rect, l);
    }
    let ctx = ui.ctx().clone();
    let painter = ui.painter_at(rect.expand(8.0));
    let theme = on().expect("glass theme");
    panel(&painter, rect, rect.height() / 2.0, Look { shadow: 0.0, ..theme.clear });

    // the thumb is a drop of glass: it swells into a clear lens while it travels
    let x = k::spring(&ctx, id.with("thumb"), *selected as f32, 0.72, 0.36);
    let travel = ((x - *selected as f32).abs() * 2.2).clamp(0.0, 1.0);
    let mut any_pressed = None;
    let mut rs = Vec::with_capacity(n);
    for i in 0..labels.len() {
        let r = Rect::from_min_size(pos2(rect.left() + inset + i as f32 * seg_w, rect.top()), vec2(seg_w, rect.height()));
        let resp = ui.interact(r, id.with(i), Sense::click());
        if resp.is_pointer_button_down_on() {
            any_pressed = Some(i);
        }
        if resp.clicked() && *selected != i {
            *selected = i;
            changed = true;
        }
        if resp.hovered() {
            ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        rs.push(r);
    }
    let press = k::spring(&ctx, id.with("press"), if any_pressed == Some(*selected) { 1.0 } else { 0.0 }, 0.58, 0.3);
    let lens = travel.max(press * 0.6);
    let base = Rect::from_min_size(pos2(rect.left() + inset + x * seg_w, rect.top() + inset), vec2(seg_w, rect.height() - 2.0 * inset));
    let thumb = Rect::from_center_size(base.center(), base.size() + vec2(8.0 * lens, 9.0 * lens));
    let look = Look {
        tint: [255, 255, 255],
        tint_a: 0.17 * (1.0 - lens),
        lift: 0.03 + 0.03 * (1.0 - lens),
        rim: 0.7 + 0.25 * lens,
        shadow: 0.18 + 0.2 * lens,
        zoom: 1.0 + 0.12 * lens,
        ..theme.control
    };
    painter.extend(glass_shapes(&ctx, thumb, thumb.height() / 2.0, look, ui.layer_id()));

    for (i, l) in labels.iter().enumerate() {
        let r = rs[i];
        let sel = i == *selected;
        let color = if sel { k::LABEL } else if any_pressed == Some(i) { k::LABEL3 } else { k::LABEL2 };
        let size = if seg_w < 46.0 { 11.0 } else { 12.0 };
        painter.text(r.center(), Align2::CENTER_CENTER, *l, if sel { k::font_semibold(size) } else { k::font(size) }, color);
    }
    changed
}

pub fn switch(ui: &mut Ui, on: &mut bool) -> Response {
    let (rect, mut resp) = ui.allocate_exact_size(vec2(40.0, 24.0), Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    let ctx = ui.ctx().clone();
    let t = k::spring(&ctx, resp.id, if *on { 1.0 } else { 0.0 }, 0.8, 0.32);
    let pressed = resp.is_pointer_button_down_on();
    let p = k::spring(&ctx, resp.id.with("lens"), if pressed { 1.0 } else { 0.0 }, 0.62, 0.3);
    let painter = ui.painter_at(rect.expand(10.0));
    let off = Color32::from_rgba_unmultiplied(120, 120, 128, 82);
    let track = k::lerp_color(off, k::ACCENT, t);
    painter.rect_filled(rect, CornerRadius::same(12), track);
    // inner shade at the top of the track
    painter.rect_stroke(rect, CornerRadius::same(12), egui::Stroke::new(1.0, Color32::from_black_alpha(30)), egui::StrokeKind::Inside);

    // knob: a white pill; held, it turns into a clear lens bigger than the track
    let kw = 24.0 + 10.0 * p;
    let kh = 20.0 + 10.0 * p;
    let x = rect.left() + 2.0 + kw / 2.0 - 5.0 * p + t * (rect.width() - 4.0 - kw + 10.0 * p);
    let knob = Rect::from_center_size(pos2(x, rect.center().y), vec2(kw, kh));
    let white = (1.0 - p.clamp(0.0, 1.0) * 0.92).clamp(0.0, 1.0);
    painter.extend(glass_shapes(
        &ctx,
        knob,
        kh / 2.0,
        Look { tint: [255, 255, 255], tint_a: white, lift: 0.02, rim: 0.9, shadow: 0.35, zoom: 1.0 + 0.2 * p, ..Look::CLEAR },
        ui.layer_id(),
    ));
    if resp.hovered() {
        ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp
}

/// The slider's knob: a white pill that turns into a clear lens while dragged.
pub fn slider_knob(ui: &Ui, id: Id, c: Pos2, active: bool, hover: f32, hidden: bool) {
    let ctx = ui.ctx();
    let p = k::spring(ctx, id.with("glass_knob"), if active { 1.0 } else { 0.0 }, 0.6, 0.3);
    let w = 22.0 + 12.0 * p + hover;
    let h = 14.0 + 10.0 * p + hover * 0.5;
    let r = Rect::from_center_size(c, vec2(w, h));
    let white = if hidden { 0.55 } else { 1.0 } * (1.0 - 0.9 * p.clamp(0.0, 1.0));
    let tint = if hidden { [150, 150, 150] } else { [255, 255, 255] };
    let look = Look { tint, tint_a: white.clamp(0.0, 1.0), lift: 0.02, rim: 0.9, shadow: 0.4, zoom: 1.0 + 0.2 * p, ..Look::CLEAR };
    ui.painter().extend(glass_shapes(ctx, r, h / 2.0, look, ui.layer_id()));
}

pub fn chip(ui: &mut Ui, size: Vec2, label: &str, selected: bool) -> Response {
    let (r, resp) = ui.allocate_exact_size(size, Sense::click());
    k::found(ui, r, label);
    let (p, h) = liquid_press(ui, resp.id, &resp, true);
    let t = on().expect("glass theme");
    let g = swell(r, p, t.swell * 0.8);
    let mut look = if selected { t.control.tinted(Color32::WHITE, 0.2) } else { Look { shadow: 0.0, ..t.clear } };
    look.lift += 0.03 * h;
    if resp.is_pointer_button_down_on() || h > 0.01 {
        look.glow_at = ui.ctx().pointer_latest_pos();
        look.glow = 0.06 * h + 0.2 * p.max(0.0);
    }
    let rad = (g.height() / 2.0).min(12.0);
    ui.painter().extend(glass_shapes(ui.ctx(), g, rad, look, ui.layer_id()));
    ui.painter().text(
        g.center(),
        Align2::CENTER_CENTER,
        label,
        if selected { k::font_semibold(12.0) } else { k::font(12.0) },
        if selected { k::LABEL } else { k::LABEL2 },
    );
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    resp
}

/// An image with properly rounded corners (instead of painting over them).
pub fn rounded_image(tex: TextureId, rect: Rect, uv: Rect, radius: f32) -> Shape {
    let rings = [ring(rect, radius, 0.0, 8, 0, 0), ring(rect, radius, rect.width().min(rect.height()) / 2.0, 8, 0, 0)];
    let mut mesh = Mesh::with_texture(tex);
    for ring in &rings {
        for (p, _) in &ring.pts {
            let t = vec2((p.x - rect.left()) / rect.width(), (p.y - rect.top()) / rect.height());
            mesh.vertices.push(Vertex { pos: *p, uv: uv.min + t * uv.size(), color: Color32::WHITE });
        }
    }
    let per = rings[0].pts.len();
    strips(&mut mesh, 2, per);
    Shape::mesh(mesh)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rings_line_up() {
        let r = Rect::from_min_size(pos2(10.0, 10.0), vec2(120.0, 30.0));
        let (rings, _) = rings_for(r, 15.0, &Look::REGULAR, true);
        let n = rings[0].pts.len();
        assert!(rings.iter().all(|r| r.pts.len() == n));
        // the last ring collapses onto the middle line
        assert!(rings.last().unwrap().pts.iter().all(|(p, _)| (p.y - r.center().y).abs() < 1e-3));
    }

    #[test]
    fn blur_keeps_a_transparent_border() {
        let img = ColorImage::new([40, 40], vec![Color32::RED; 1600]);
        let (px, w, h, pad) = blurred(&img, 40, 40);
        assert_eq!(px.len(), w * h);
        assert_eq!(px[0].a(), 0);
        assert!(px[(pad + 20) * w + pad + 20].a() > 250);
    }
}
