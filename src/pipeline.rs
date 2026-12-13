//! The image pipeline. Everything is resolution-independent: spatial
//! parameters are expressed in "units", where one unit is 1/1000 of the
//! image's long edge. That way the small preview and the full-size export
//! look the same.

use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

pub type Px = [f32; 3];

#[derive(Clone)]
pub struct Img {
    pub w: usize,
    pub h: usize,
    pub px: Vec<Px>,
    /// The opacity of a source picture that has transparency (a PNG with a
    /// transparent background), 1 = opaque. Only a source carries it: the
    /// render turns it into its own alpha, like a cut-out.
    pub alpha: Option<Arc<Vec<f32>>>,
}

impl Img {
    pub fn new(w: usize, h: usize) -> Self {
        Self { w, h, px: vec![[0.0; 3]; w * h], alpha: None }
    }

    pub fn from_rgb32f(img: &image::Rgb32FImage) -> Self {
        let (w, h) = (img.width() as usize, img.height() as usize);
        let px = img.as_raw().chunks_exact(3).map(|c| [c[0], c[1], c[2]]).collect();
        Self { w, h, px, alpha: None }
    }

    /// A decoded picture, keeping its transparency when it has any.
    pub fn from_dynamic(img: &image::DynamicImage) -> Self {
        if !img.color().has_alpha() {
            return Self::from_rgb32f(&img.to_rgb32f());
        }
        let rgba = img.to_rgba32f();
        let (w, h) = (rgba.width() as usize, rgba.height() as usize);
        let (mut px, mut alpha) = (Vec::with_capacity(w * h), Vec::with_capacity(w * h));
        for c in rgba.as_raw().chunks_exact(4) {
            px.push([c[0], c[1], c[2]]);
            alpha.push(c[3].clamp(0.0, 1.0));
        }
        // a fully opaque picture saved with an alpha channel is just opaque
        let alpha = alpha.iter().any(|&a| a < 1.0).then(|| Arc::new(alpha));
        Self { w, h, px, alpha }
    }

    /// The source's opacity as a grey picture, so it can go through the same
    /// geometry as the colours.
    fn alpha_img(&self) -> Option<Img> {
        let a = self.alpha.as_ref()?;
        Some(Img { w: self.w, h: self.h, px: a.iter().map(|&v| [v; 3]).collect(), alpha: None })
    }

    fn unit(&self) -> f32 {
        self.w.max(self.h) as f32 / 1000.0
    }

    #[inline]
    fn get(&self, x: isize, y: isize) -> Px {
        let x = x.clamp(0, self.w as isize - 1) as usize;
        let y = y.clamp(0, self.h as isize - 1) as usize;
        self.px[y * self.w + x]
    }

    /// Bilinear sample, clamped at the edges.
    #[inline]
    pub(crate) fn sample(&self, x: f32, y: f32) -> Px {
        let x = x - 0.5;
        let y = y - 0.5;
        let x0 = x.floor();
        let y0 = y.floor();
        let fx = x - x0;
        let fy = y - y0;
        let (x0, y0) = (x0 as isize, y0 as isize);
        let a = self.get(x0, y0);
        let b = self.get(x0 + 1, y0);
        let c = self.get(x0, y0 + 1);
        let d = self.get(x0 + 1, y0 + 1);
        let mut o = [0.0; 3];
        for i in 0..3 {
            let top = a[i] + (b[i] - a[i]) * fx;
            let bot = c[i] + (d[i] - c[i]) * fx;
            o[i] = top + (bot - top) * fy;
        }
        o
    }

    fn transpose(&self) -> Img {
        let (w, h) = (self.w, self.h);
        let mut out = Img::new(h, w);
        out.px.par_chunks_mut(h).enumerate().for_each(|(x, col)| {
            for (y, p) in col.iter_mut().enumerate() {
                *p = self.px[y * w + x];
            }
        });
        out
    }
}

// ---------------------------------------------------------------------------
// Parameters
// ---------------------------------------------------------------------------

/// Crop aspect constraint. Variant names are kept stable for saved settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Aspect {
    #[default]
    Free,
    Original,
    Square,
    Portrait45,
    Classic32,
    Four3,
    Wide169,
    Cinema239,
    XPan,
}

impl Aspect {
    pub const ALL: [Aspect; 9] = [
        Aspect::Free,
        Aspect::Original,
        Aspect::Square,
        Aspect::Portrait45,
        Aspect::Classic32,
        Aspect::Four3,
        Aspect::Wide169,
        Aspect::Cinema239,
        Aspect::XPan,
    ];
    /// Whether the portrait / landscape switch means anything for this ratio.
    pub fn orientable(self) -> bool {
        !matches!(self, Aspect::Free | Aspect::Original | Aspect::Square)
    }
    pub fn label(self, portrait: bool) -> &'static str {
        match (self, portrait) {
            (Aspect::Free, _) => "Free",
            (Aspect::Original, _) => "Original",
            (Aspect::Square, _) => "Square",
            (Aspect::Portrait45, false) => "5:4",
            (Aspect::Portrait45, true) => "4:5",
            (Aspect::Classic32, false) => "3:2",
            (Aspect::Classic32, true) => "2:3",
            (Aspect::Four3, false) => "4:3",
            (Aspect::Four3, true) => "3:4",
            (Aspect::Wide169, false) => "16:9",
            (Aspect::Wide169, true) => "9:16",
            (Aspect::Cinema239, false) => "2.39:1",
            (Aspect::Cinema239, true) => "1:2.39",
            (Aspect::XPan, false) => "XPan",
            (Aspect::XPan, true) => "XPan ↕",
        }
    }
    /// Width / height in pixels for a frame of `w × h`; `None` means unconstrained.
    pub fn ratio(self, w: f32, h: f32, portrait: bool) -> Option<f32> {
        let r = match self {
            Aspect::Free => return None,
            Aspect::Original => return Some(w / h),
            Aspect::Square => return Some(1.0),
            Aspect::Portrait45 => 5.0 / 4.0,
            Aspect::Classic32 => 1.5,
            Aspect::Four3 => 4.0 / 3.0,
            Aspect::Wide169 => 16.0 / 9.0,
            Aspect::Cinema239 => 2.39,
            Aspect::XPan => 65.0 / 24.0,
        };
        Some(if portrait { 1.0 / r } else { r })
    }
}

/// The largest rect of pixel ratio `r` (w/h) centred on `c` that fits the unit frame.
pub fn fit_ratio(c: [f32; 4], r: f32, w: f32, h: f32) -> [f32; 4] {
    let (cx, cy) = ((c[0] + c[2]) * 0.5, (c[1] + c[3]) * 0.5);
    // in frame pixels
    let (mut cw, mut ch) = if w / h > r { (h * r, h) } else { (w, w / r) };
    // keep it no larger than needed to cover the current crop's area
    let cur = ((c[2] - c[0]) * w * (c[3] - c[1]) * h).max(1.0);
    let s = (cur / (cw * ch)).sqrt().min(1.0).max(0.35);
    cw *= s;
    ch *= s;
    let (nw, nh) = (cw / w, ch / h);
    let x0 = (cx - nw * 0.5).clamp(0.0, 1.0 - nw);
    let y0 = (cy - nh * 0.5).clamp(0.0, 1.0 - nh);
    [x0, y0, x0 + nw, y0 + nh]
}

pub const FULL_CROP: [f32; 4] = [0.0, 0.0, 1.0, 1.0];

/// Pixel rect (x, y, w, h) for a normalised crop on a `w × h` frame.
pub fn crop_px(w: usize, h: usize, c: [f32; 4]) -> (usize, usize, usize, usize) {
    let x0 = ((c[0].clamp(0.0, 1.0) * w as f32).round() as usize).min(w - 1);
    let y0 = ((c[1].clamp(0.0, 1.0) * h as f32).round() as usize).min(h - 1);
    let x1 = ((c[2].clamp(0.0, 1.0) * w as f32).round() as usize).clamp(x0 + 1, w);
    let y1 = ((c[3].clamp(0.0, 1.0) * h as f32).round() as usize).clamp(y0 + 1, h);
    (x0, y0, x1 - x0, y1 - y0)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Params {
    // Geometry
    pub rotate: u8,
    pub flip_h: bool,
    pub straighten: f32,
    pub aspect: Aspect,
    pub aspect_portrait: bool,
    /// Normalised crop rect (x0, y0, x1, y1) on the rotated, straightened frame.
    pub crop: [f32; 4],

    // Light
    pub exposure: f32,
    pub contrast: f32,
    pub highlights: f32,
    pub shadows: f32,
    pub whites: f32,
    pub blacks: f32,
    pub fade: f32,

    // Color
    pub temperature: f32,
    pub tint: f32,
    pub saturation: f32,
    pub vibrance: f32,
    pub mono: bool,
    pub shadow_hue: f32,
    pub shadow_tone: f32,
    pub highlight_hue: f32,
    pub highlight_tone: f32,

    // Noise reduction (see `denoise`): the photo's own noise, so it belongs to
    // the photo like the crop does, and a preset never brings or takes it.
    pub denoise_luma: f32,
    /// 0.5 is neutral; higher keeps more fine texture (and grain).
    pub denoise_detail: f32,
    pub denoise_color: f32,

    // Optics
    pub bloom: f32,
    pub bloom_radius: f32,
    pub bloom_threshold: f32,
    /// Astigmatism: bright lights smear into streaks or star rays.
    pub astig: f32,
    pub astig_length: f32,
    pub astig_angle: f32,
    /// 1 line, 2 cross, 3 star
    pub astig_rays: u8,
    pub halation: f32,
    pub aberration: f32,
    pub softness: f32,
    pub sharpen: f32,
    pub vignette: f32,
    pub vignette_feather: f32,

    // Texture
    pub grain: f32,
    pub grain_size: f32,
    pub grain_color: f32,
    pub sensor_noise: f32,
    pub scanlines: f32,
    pub scanline_spacing: f32,
    pub posterize: f32,
    pub dither: bool,
    pub lowres: f32,
    pub lowres_smooth: bool,

    // Glitch
    pub sort_amount: f32,
    pub sort_low: f32,
    pub sort_high: f32,
    pub sort_vertical: bool,
    pub sort_reverse: bool,
    pub streaks: f32,
    pub streak_width: f32,
    pub slices: f32,
    pub slice_shift: f32,
    pub rgb_split: f32,
    pub rgb_angle: f32,
    pub blocks: f32,
    pub block_size: f32,

    // Frame
    pub border: f32,
    pub border_white: bool,

    pub seed: u32,
    /// Seeds of the seeded effects. 0 follows `seed`, so one Shuffle moves
    /// them all; any other value pins that effect to its own arrangement.
    pub seed_sort: u32,
    pub seed_streaks: u32,
    pub seed_slices: u32,
    pub seed_blocks: u32,
    /// Film grain and CCD noise.
    pub seed_grain: u32,

    /// Local adjustments, applied in order.
    pub masks: Vec<crate::masks::Mask>,

    /// Photos placed on the canvas, bottom to top.
    pub layers: Vec<crate::layers::Layer>,
    /// Folders in the layer list.
    pub layer_groups: Vec<crate::layers::LayerGroup>,

    /// Clone-tool strokes, painted onto the frame before anything else.
    pub retouch: Vec<crate::retouch::CloneStroke>,
}

impl Default for Params {
    fn default() -> Self {
        Self {
            rotate: 0,
            flip_h: false,
            straighten: 0.0,
            aspect: Aspect::Free,
            aspect_portrait: false,
            crop: FULL_CROP,
            exposure: 0.0,
            contrast: 0.0,
            highlights: 0.0,
            shadows: 0.0,
            whites: 0.0,
            blacks: 0.0,
            fade: 0.0,
            temperature: 0.0,
            tint: 0.0,
            saturation: 0.0,
            vibrance: 0.0,
            mono: false,
            shadow_hue: 200.0,
            shadow_tone: 0.0,
            highlight_hue: 35.0,
            highlight_tone: 0.0,
            denoise_luma: 0.0,
            denoise_detail: 0.5,
            denoise_color: 0.0,
            bloom: 0.0,
            bloom_radius: 0.4,
            bloom_threshold: 0.5,
            astig: 0.0,
            astig_length: 0.4,
            astig_angle: 90.0,
            astig_rays: 1,
            halation: 0.0,
            aberration: 0.0,
            softness: 0.0,
            sharpen: 0.0,
            vignette: 0.0,
            vignette_feather: 0.6,
            grain: 0.0,
            grain_size: 0.35,
            grain_color: 0.0,
            sensor_noise: 0.0,
            scanlines: 0.0,
            scanline_spacing: 0.3,
            posterize: 0.0,
            dither: true,
            lowres: 0.0,
            lowres_smooth: false,
            sort_amount: 0.0,
            sort_low: 0.45,
            sort_high: 1.0,
            sort_vertical: true,
            sort_reverse: false,
            streaks: 0.0,
            streak_width: 0.3,
            slices: 0.0,
            slice_shift: 0.3,
            rgb_split: 0.0,
            rgb_angle: 0.0,
            blocks: 0.0,
            block_size: 0.3,
            border: 0.0,
            border_white: true,
            seed: 1,
            seed_sort: 0,
            seed_streaks: 0,
            seed_slices: 0,
            seed_blocks: 0,
            seed_grain: 0,
            masks: Vec::new(),
            layers: Vec::new(),
            layer_groups: Vec::new(),
            retouch: Vec::new(),
        }
    }
}

impl Params {
    /// Copy only the "look" from another set of params, keeping geometry,
    /// frame and noise reduction.
    pub fn with_look_from(&self, look: &Params) -> Params {
        let mut p = look.clone();
        p.rotate = self.rotate;
        p.flip_h = self.flip_h;
        p.straighten = self.straighten;
        p.aspect = self.aspect;
        p.aspect_portrait = self.aspect_portrait;
        p.crop = self.crop;
        p.border = self.border;
        p.border_white = self.border_white;
        p.denoise_luma = self.denoise_luma;
        p.denoise_detail = self.denoise_detail;
        p.denoise_color = self.denoise_color;
        p.masks = self.masks.clone();
        p.layers = self.layers.clone();
        p.layer_groups = self.layer_groups.clone();
        p.retouch = self.retouch.clone();
        p
    }

    /// The seed an effect actually uses: its own, or the main one when it follows it.
    pub fn seed_of(&self, own: u32) -> u32 {
        if own == 0 { self.seed } else { own }
    }

    /// The same edit with every seed moved on by `step` (a new arrangement of
    /// grain and glitches, e.g. for each frame of an animation).
    pub fn reseeded(&self, step: u32) -> Params {
        let bump = |s: u32| if s == 0 { 0 } else { s.wrapping_add(step.wrapping_mul(7919)).max(1) };
        let mut masks = self.masks.clone();
        // masks' own effects get a new arrangement too
        for m in &mut masks {
            let f = &mut m.fx;
            f.seed = f.seed.wrapping_add(step.wrapping_mul(7919)).max(1);
            for s in [&mut f.seed_sort, &mut f.seed_streaks, &mut f.seed_slices, &mut f.seed_blocks, &mut f.seed_grain] {
                *s = bump(*s);
            }
        }
        Params {
            seed: self.seed.wrapping_add(step.wrapping_mul(7919)).max(1),
            seed_sort: bump(self.seed_sort),
            seed_streaks: bump(self.seed_streaks),
            seed_slices: bump(self.seed_slices),
            seed_blocks: bump(self.seed_blocks),
            seed_grain: bump(self.seed_grain),
            masks,
            ..self.clone()
        }
    }

    /// The border width as a fraction used for rendering. Typed values may go
    /// far past the slider; this keeps the output a sane size.
    pub fn border_amount(&self) -> f32 {
        if self.border.is_finite() { self.border.clamp(0.0, 3.0) } else { 0.0 }
    }

    /// Put one slider back to its default (by field name), e.g. to preview
    /// the picture without it.
    /// Returns whether it changed anything.
    pub fn reset_field(&mut self, name: &str) -> bool {
        let d = Params::default();
        macro_rules! fields {
            ($($f:ident),*) => {
                match name {
                    $(stringify!($f) => std::mem::replace(&mut self.$f, d.$f) != d.$f,)*
                    _ => false,
                }
            };
        }
        fields!(
            exposure, contrast, highlights, shadows, whites, blacks, fade, temperature, tint, saturation, vibrance, mono, shadow_hue,
            shadow_tone, highlight_hue, highlight_tone, sharpen, softness, bloom, bloom_radius, bloom_threshold, astig, astig_length,
            astig_angle, astig_rays, halation, aberration, vignette, vignette_feather, grain, grain_size, grain_color, sensor_noise,
            scanlines, scanline_spacing, posterize, dither, lowres, lowres_smooth, sort_amount, sort_low, sort_high, sort_vertical,
            sort_reverse, streaks, streak_width, slices, slice_shift, rgb_split, rgb_angle, blocks, block_size, straighten, border,
            denoise_luma, denoise_detail, denoise_color
        )
    }

    /// Bring an edit from an older version up to date. Older projects could
    /// limit the whole Effects (or Glitch) tab to one mask; that mask now
    /// carries those settings as its own.
    pub fn migrate(&mut self) {
        for i in 0..self.masks.len() {
            let (fx, gl, on) = (self.masks[i].effects, self.masks[i].glitch, self.masks[i].enabled);
            let mut mfx = self.masks[i].fx.clone();
            if fx && on {
                mfx.take_effects(self);
            }
            if gl && on {
                mfx.take_glitch(self);
            }
            let m = &mut self.masks[i];
            m.fx = mfx;
            m.effects = false;
            m.glitch = false;
        }
    }

    /// The noise reduction to run, if any. Settings that come out the same
    /// compare equal (Detail does nothing without Luminance), so the cache
    /// keeps them as one.
    pub fn denoise(&self) -> Option<crate::denoise::Amounts> {
        let on = |v: f32| if v.is_finite() && v > 0.001 { v } else { 0.0 };
        let (luma, color) = (on(self.denoise_luma), on(self.denoise_color));
        let detail = if luma > 0.0 && self.denoise_detail.is_finite() { self.denoise_detail } else { 0.5 };
        let a = crate::denoise::Amounts { luma, detail, color };
        a.any().then_some(a)
    }

    /// The layers as they render: members of a hidden group count as hidden,
    /// and layers stacked above one that skips the preset skip it too, so
    /// the list order is the drawing order (see `layers::on_top_from`).
    pub fn shown_layers(&self) -> std::borrow::Cow<'_, [crate::layers::Layer]> {
        use crate::layers::{as_drawn, on_top_from};
        let hidden: Vec<u32> = self.layer_groups.iter().filter(|g| !g.visible).map(|g| g.id).collect();
        let regrade = |v: &[crate::layers::Layer]| on_top_from(v).is_some_and(|at| v[at..].iter().any(|l| l.graded && !l.behind));
        if hidden.is_empty() && !regrade(&self.layers) {
            return std::borrow::Cow::Borrowed(&self.layers);
        }
        let mut v = self.layers.clone();
        for l in &mut v {
            if hidden.contains(&l.group) {
                l.visible = false;
            }
        }
        as_drawn(&mut v);
        std::borrow::Cow::Owned(v)
    }
}

/// Declares [`MaskFx`]: a mask's own copy of the Effects and Glitch settings,
/// with the same names, types and defaults as in [`Params`].
macro_rules! mask_fx {
    (effects: [$($e:ident: $et:ty),* $(,)?], glitch: [$($g:ident: $gt:ty),* $(,)?]) => {
        /// A mask's own Effects and Glitch settings. They show only inside the
        /// mask, on top of whatever the whole photo has.
        #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
        #[serde(default)]
        pub struct MaskFx {
            $(pub $e: $et,)*
            $(pub $g: $gt,)*
        }

        impl Default for MaskFx {
            fn default() -> Self {
                MaskFx::read(&Params::default())
            }
        }

        impl MaskFx {
            /// The effect settings of `p`.
            pub fn read(p: &Params) -> Self {
                MaskFx { $($e: p.$e,)* $($g: p.$g,)* }
            }
            /// Write these settings into `p`, leaving the rest of it alone.
            pub fn write(&self, p: &mut Params) {
                $(p.$e = self.$e;)*
                $(p.$g = self.$g;)*
            }
            /// Move the Effects tab's settings from `p` to here, leaving `p` without effects.
            pub fn take_effects(&mut self, p: &mut Params) {
                let d = Params::default();
                $(self.$e = std::mem::replace(&mut p.$e, d.$e);)*
            }
            /// Move the Glitch tab's settings from `p` to here, leaving `p` without glitches.
            pub fn take_glitch(&mut self, p: &mut Params) {
                let d = Params::default();
                $(self.$g = std::mem::replace(&mut p.$g, d.$g);)*
            }
        }
    };
}

mask_fx!(
    effects: [
        bloom: f32, bloom_radius: f32, bloom_threshold: f32, astig: f32, astig_length: f32, astig_angle: f32, astig_rays: u8,
        halation: f32, aberration: f32, vignette: f32, vignette_feather: f32, grain: f32, grain_size: f32, grain_color: f32,
        sensor_noise: f32, scanlines: f32, scanline_spacing: f32, posterize: f32, dither: bool, lowres: f32, lowres_smooth: bool,
        seed_grain: u32,
    ],
    glitch: [
        seed: u32, sort_amount: f32, sort_low: f32, sort_high: f32, sort_vertical: bool, sort_reverse: bool, streaks: f32,
        streak_width: f32, slices: f32, slice_shift: f32, rgb_split: f32, rgb_angle: f32, blocks: f32, block_size: f32,
        seed_sort: u32, seed_streaks: u32, seed_slices: u32, seed_blocks: u32,
    ]
);

impl MaskFx {
    pub fn is_default(&self) -> bool {
        *self == MaskFx::default()
    }
    /// The settings as a full set of params, for the effect passes.
    pub fn params(&self) -> Params {
        let mut p = Params::default();
        self.write(&mut p);
        p
    }
    /// Returns whether it changed anything.
    pub fn reset_field(&mut self, name: &str) -> bool {
        let mut p = self.params();
        let changed = p.reset_field(name);
        *self = MaskFx::read(&p);
        changed
    }
    pub fn has_glow(&self) -> bool {
        has_glow(&self.params())
    }
    /// Anything from the Effects tab besides the glow (which runs earlier).
    pub fn has_effects(&self) -> bool {
        has_late_effects(&self.params())
    }
    pub fn has_glitch(&self) -> bool {
        has_glitch(&self.params())
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

#[inline]
fn hash(x: u32, y: u32, seed: u32) -> u32 {
    let mut h = x.wrapping_mul(0x8da6_b343) ^ y.wrapping_mul(0xd816_3841) ^ seed.wrapping_mul(0xcb1a_b31f);
    h ^= h >> 15;
    h = h.wrapping_mul(0x2c1b_3c6d);
    h ^= h >> 12;
    h = h.wrapping_mul(0x297a_2d39);
    h ^= h >> 15;
    h
}

#[inline]
fn hashf(x: u32, y: u32, seed: u32) -> f32 {
    (hash(x, y, seed) >> 8) as f32 / (1u32 << 24) as f32
}

/// Small deterministic RNG for scattering glitch elements.
struct Rng(u64);
impl Rng {
    fn new(seed: u32, salt: u32) -> Self {
        Rng((seed as u64) << 32 | salt as u64 | 1)
    }
    fn next(&mut self) -> f32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 40) as f32 / (1u64 << 24) as f32
    }
    fn range(&mut self, a: f32, b: f32) -> f32 {
        a + (b - a) * self.next()
    }
}

#[inline]
pub(crate) fn luma(p: Px) -> f32 {
    0.2126 * p[0] + 0.7152 * p[1] + 0.0722 * p[2]
}

#[inline]
pub(crate) fn smoothstep(a: f32, b: f32, x: f32) -> f32 {
    let t = ((x - a) / (b - a)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[inline]
pub(crate) fn to_linear(c: f32) -> f32 {
    if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
}

#[inline]
pub(crate) fn to_srgb(c: f32) -> f32 {
    let c = c.max(0.0);
    if c <= 0.003_130_8 { c * 12.92 } else { 1.055 * c.powf(1.0 / 2.4) - 0.055 }
}

pub(crate) fn hue_rgb(hue_deg: f32) -> Px {
    let h = (hue_deg.rem_euclid(360.0)) / 60.0;
    let x = 1.0 - (h % 2.0 - 1.0).abs();
    match h as u32 {
        0 => [1.0, x, 0.0],
        1 => [x, 1.0, 0.0],
        2 => [0.0, 1.0, x],
        3 => [0.0, x, 1.0],
        4 => [x, 0.0, 1.0],
        _ => [1.0, 0.0, x],
    }
}

/// One horizontal box-blur pass with a running sum.
fn box_blur_rows(img: &mut Img, r: usize) {
    if r == 0 {
        return;
    }
    let w = img.w;
    let norm = 1.0 / (2 * r + 1) as f32;
    img.px.par_chunks_mut(w).for_each(|row| {
        let src: Vec<Px> = row.to_vec();
        let at = |i: isize| src[i.clamp(0, w as isize - 1) as usize];
        let mut acc = [0.0f32; 3];
        for i in -(r as isize)..=(r as isize) {
            let p = at(i);
            for c in 0..3 {
                acc[c] += p[c];
            }
        }
        for x in 0..w {
            for c in 0..3 {
                row[x][c] = acc[c] * norm;
            }
            let add = at(x as isize + r as isize + 1);
            let sub = at(x as isize - r as isize);
            for c in 0..3 {
                acc[c] += add[c] - sub[c];
            }
        }
    });
}

/// Approximate gaussian blur (3 box passes in each direction).
pub fn blur(img: &Img, sigma: f32) -> Img {
    if sigma < 0.3 {
        return img.clone();
    }
    // Box radius for 3 passes approximating the given sigma.
    let r = ((sigma * sigma + 1.0).sqrt() * 0.95).round().max(1.0) as usize;
    // Very large radii: blur a downscaled copy and upsample (cheap and smooth).
    let factor = (r / 24).max(1);
    let mut work = if factor > 1 { downscale(img, factor) } else { img.clone() };
    let rr = (r / factor).max(1);
    for _ in 0..3 {
        box_blur_rows(&mut work, rr);
    }
    let mut t = work.transpose();
    for _ in 0..3 {
        box_blur_rows(&mut t, rr);
    }
    let work = t.transpose();
    if factor > 1 { upscale_to(&work, img.w, img.h) } else { work }
}

fn downscale(img: &Img, f: usize) -> Img {
    let w = (img.w / f).max(1);
    let h = (img.h / f).max(1);
    let mut out = Img::new(w, h);
    out.px.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        for (x, p) in row.iter_mut().enumerate() {
            let mut acc = [0.0; 3];
            let mut n = 0.0;
            for yy in y * f..((y + 1) * f).min(img.h) {
                for xx in x * f..((x + 1) * f).min(img.w) {
                    let s = img.px[yy * img.w + xx];
                    for c in 0..3 {
                        acc[c] += s[c];
                    }
                    n += 1.0;
                }
            }
            *p = [acc[0] / n, acc[1] / n, acc[2] / n];
        }
    });
    if let Some(a) = img.alpha_img() {
        out.alpha = Some(Arc::new(downscale(&a, f).px.iter().map(|p| p[0]).collect()));
    }
    out
}

fn upscale_to(img: &Img, w: usize, h: usize) -> Img {
    let sx = img.w as f32 / w as f32;
    let sy = img.h as f32 / h as f32;
    let mut out = Img::new(w, h);
    out.px.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        for (x, p) in row.iter_mut().enumerate() {
            *p = img.sample((x as f32 + 0.5) * sx, (y as f32 + 0.5) * sy);
        }
    });
    out
}

/// Astigmatic smearing of highlights: each bright point is spread along `rays`
/// lines through it (1 = a single streak, 2 = a cross, 3+ = a star), fading
/// with distance. Red reaches a little further than blue, like real dispersion.
fn light_streaks(bright: &Img, len: f32, angle: f32, rays: u8) -> Img {
    // long streaks are traced on a smaller copy and scaled back up
    let f = ((len / 36.0).floor() as usize).max(1);
    let work = if f > 1 { downscale(bright, f) } else { bright.clone() };
    let l = len / f as f32;
    let taps = (l.ceil() as i32).max(2);
    let weights: Vec<f32> = (-taps..=taps).map(|k| (-3.0 * (k.abs() as f32) / taps as f32).exp()).collect();
    let norm = 1.0 / weights.iter().sum::<f32>();
    let dirs: Vec<(f32, f32)> = (0..rays).map(|r| {
        let a = angle + r as f32 * std::f32::consts::PI / rays as f32;
        (a.cos(), a.sin())
    }).collect();
    let spread = [1.08f32, 1.0, 0.92];
    let mut out = Img::new(work.w, work.h);
    out.px.par_chunks_mut(work.w).enumerate().for_each(|(y, row)| {
        for (x, o) in row.iter_mut().enumerate() {
            let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
            let mut acc = [0.0f32; 3];
            for &(dx, dy) in &dirs {
                for (i, k) in (-taps..=taps).enumerate() {
                    let w = weights[i];
                    for c in 0..3 {
                        let d = k as f32 * spread[c];
                        acc[c] += work.sample(fx + dx * d, fy + dy * d)[c] * w;
                    }
                }
            }
            *o = acc.map(|v| v * norm);
        }
    });
    if f > 1 { upscale_to(&out, bright.w, bright.h) } else { out }
}

/// Luminance at quantile `q` (0..1), from a sparse sample of the image.
fn percentile_luma(img: &Img, q: f32) -> f32 {
    let step = (img.px.len() / 40_000).max(1);
    let mut l: Vec<f32> = img.px.iter().step_by(step).map(|p| luma(*p)).collect();
    if l.is_empty() {
        return 1.0;
    }
    let k = ((l.len() - 1) as f32 * q) as usize;
    *l.select_nth_unstable_by(k, |a, b| a.total_cmp(b)).1
}

// ---------------------------------------------------------------------------
// Geometry
// ---------------------------------------------------------------------------

/// Rotate, flip, straighten and crop; also returns where the crop sits in the
/// frame so masks can be mapped onto the result.
fn geometry(src: &Img, p: &Params) -> (Img, crate::masks::Space) {
    geometry_from(src, p, None)
}

/// `geometry`, given `retouched`: `src` with the photo's own retouching
/// already painted on (the preview keeps it between renders).
fn geometry_from(src: &Img, p: &Params, retouched: Option<&Img>) -> (Img, crate::masks::Space) {
    // the photo's own retouching goes first, so it turns with the photo
    let painted = (retouched.is_none() && p.retouch.iter().any(|s| s.photo)).then(|| {
        let mut s = src.clone();
        crate::retouch::apply(&mut s, &p.retouch, true);
        s
    });
    let mut img = rotate90(retouched.or(painted.as_ref()).unwrap_or(src), p.rotate % 4);
    if p.flip_h {
        img.px.par_chunks_mut(img.w).for_each(|row| row.reverse());
    }
    if p.straighten.abs() > 0.01 {
        img = straighten(&img, p.straighten.to_radians());
    }
    if p.retouch.iter().any(|s| !s.photo) {
        crate::retouch::apply(&mut img, &p.retouch, false);
    }
    let (ox, oy, _, _) = crop_px(img.w, img.h, p.crop);
    let space = crate::masks::Space { fw: img.w as f32, fh: img.h as f32, ox: ox as f32, oy: oy as f32 };
    (crop(img, p.crop), space)
}

/// How much `straighten` enlarges the picture so it still fills the frame.
fn straighten_zoom(w: f32, h: f32, deg: f32) -> f32 {
    let a = deg.to_radians();
    let (s, c) = (a.abs().sin(), a.abs().cos());
    ((w * c + h * s) / w).max((w * s + h * c) / h)
}

/// A point of the turned, flipped and straightened frame (normalised) →
/// the same spot on the photo itself (normalised), for a photo of `w` × `h`.
pub fn frame_to_photo(p: &Params, w: f32, h: f32, n: [f32; 2]) -> [f32; 2] {
    let t = p.rotate % 4;
    let (fw, fh) = if t % 2 == 1 { (h, w) } else { (w, h) };
    let mut q = n;
    if p.straighten.abs() > 0.01 {
        let zoom = straighten_zoom(fw, fh, p.straighten);
        let (sa, ca) = (-p.straighten.to_radians()).sin_cos();
        let (dx, dy) = ((n[0] - 0.5) * fw / zoom, (n[1] - 0.5) * fh / zoom);
        q = [(0.5 * fw + dx * ca - dy * sa) / fw, (0.5 * fh + dx * sa + dy * ca) / fh];
    }
    if p.flip_h {
        q[0] = 1.0 - q[0];
    }
    match t {
        1 => [q[1], 1.0 - q[0]],
        2 => [1.0 - q[0], 1.0 - q[1]],
        3 => [1.0 - q[1], q[0]],
        _ => q,
    }
}

/// The inverse of `frame_to_photo`.
pub fn photo_to_frame(p: &Params, w: f32, h: f32, n: [f32; 2]) -> [f32; 2] {
    let t = p.rotate % 4;
    let (fw, fh) = if t % 2 == 1 { (h, w) } else { (w, h) };
    let mut q = match t {
        1 => [1.0 - n[1], n[0]],
        2 => [1.0 - n[0], 1.0 - n[1]],
        3 => [n[1], 1.0 - n[0]],
        _ => n,
    };
    if p.flip_h {
        q[0] = 1.0 - q[0];
    }
    if p.straighten.abs() > 0.01 {
        let zoom = straighten_zoom(fw, fh, p.straighten);
        let (sa, ca) = p.straighten.to_radians().sin_cos();
        let (dx, dy) = ((q[0] - 0.5) * fw, (q[1] - 0.5) * fh);
        q = [(0.5 * fw + (dx * ca - dy * sa) * zoom) / fw, (0.5 * fh + (dx * sa + dy * ca) * zoom) / fh];
    }
    q
}

/// Long-edge units on the frame → on the photo (straightening enlarges it).
pub fn frame_to_photo_len(p: &Params, w: f32, h: f32) -> f32 {
    if p.straighten.abs() <= 0.01 {
        return 1.0;
    }
    let (fw, fh) = if p.rotate % 2 == 1 { (h, w) } else { (w, h) };
    1.0 / straighten_zoom(fw, fh, p.straighten)
}

fn rotate90(src: &Img, turns: u8) -> Img {
    match turns {
        0 => src.clone(),
        2 => {
            let mut o = src.clone();
            o.px.reverse();
            o
        }
        _ => {
            // transpose then flip horizontally (cw) or vertically (ccw)
            let mut t = src.transpose();
            if turns == 1 {
                t.px.par_chunks_mut(t.w).for_each(|row| row.reverse());
            } else {
                let w = t.w;
                let rows: Vec<Vec<Px>> = t.px.chunks(w).rev().map(|r| r.to_vec()).collect();
                t.px = rows.concat();
            }
            t
        }
    }
}

fn straighten(img: &Img, a: f32) -> Img {
    let (w, h) = (img.w as f32, img.h as f32);
    // zoom needed so the rotated image still covers the whole frame
    let zoom = straighten_zoom(w, h, a.to_degrees());
    let (cx, cy) = (w / 2.0, h / 2.0);
    let (sa, ca) = ((-a).sin(), (-a).cos());
    let mut out = Img::new(img.w, img.h);
    out.px.par_chunks_mut(img.w).enumerate().for_each(|(y, row)| {
        for (x, p) in row.iter_mut().enumerate() {
            let dx = (x as f32 + 0.5 - cx) / zoom;
            let dy = (y as f32 + 0.5 - cy) / zoom;
            let sx = cx + dx * ca - dy * sa;
            let sy = cy + dx * sa + dy * ca;
            *p = img.sample(sx, sy);
        }
    });
    out
}

fn crop(img: Img, c: [f32; 4]) -> Img {
    if c == FULL_CROP {
        return img;
    }
    let (ox, oy, cw, ch) = crop_px(img.w, img.h, c);
    let mut out = Img::new(cw, ch);
    out.px.par_chunks_mut(cw).enumerate().for_each(|(y, row)| {
        let s = (y + oy) * img.w + ox;
        row.copy_from_slice(&img.px[s..s + cw]);
    });
    out
}

/// Render at a lower resolution and blow it back up: blocky (nearest) or soft (bilinear).
/// The target size is relative to the long edge, so preview and export match.
fn low_res(img: &Img, p: &Params) -> Img {
    let long = img.w.max(img.h) as f32;
    let target = (1600f32.ln() * (1.0 - p.lowres) + 24f32.ln() * p.lowres).exp();
    let f = (long / target).max(1.0);
    if f < 1.05 {
        return img.clone();
    }
    let tw = ((img.w as f32 / f).round() as usize).max(1);
    let th = ((img.h as f32 / f).round() as usize).max(1);
    // area average into the small image
    let mut small = Img::new(tw, th);
    small.px.par_chunks_mut(tw).enumerate().for_each(|(y, row)| {
        let y0 = y * img.h / th;
        let y1 = ((y + 1) * img.h / th).max(y0 + 1);
        for (x, o) in row.iter_mut().enumerate() {
            let x0 = x * img.w / tw;
            let x1 = ((x + 1) * img.w / tw).max(x0 + 1);
            let mut acc = [0.0; 3];
            for yy in y0..y1 {
                for s in &img.px[yy * img.w + x0..yy * img.w + x1] {
                    for c in 0..3 {
                        acc[c] += s[c];
                    }
                }
            }
            let n = ((y1 - y0) * (x1 - x0)) as f32;
            *o = [acc[0] / n, acc[1] / n, acc[2] / n];
        }
    });
    if p.lowres_smooth {
        return upscale_to(&small, img.w, img.h);
    }
    let mut out = Img::new(img.w, img.h);
    out.px.par_chunks_mut(img.w).enumerate().for_each(|(y, row)| {
        let sy = (y * th / img.h).min(th - 1);
        for (x, o) in row.iter_mut().enumerate() {
            *o = small.px[sy * tw + (x * tw / img.w).min(tw - 1)];
        }
    });
    out
}

// ---------------------------------------------------------------------------
// The full pipeline
// ---------------------------------------------------------------------------

/// The render alone, for tests that only look at the colours.
#[cfg(test)]
pub fn process(src: &Img, p: &Params) -> Img {
    process_ext(src, p, None).img
}

/// A finished render.
pub struct Rendered {
    pub img: Img,
    /// Opacity of the mask asked for, for drawing it on screen.
    pub overlay: Option<Vec<f32>>,
    /// Opacity of the picture (1 = opaque) when masks cut areas out.
    pub alpha: Option<Vec<f32>>,
}

/// Blend `img` back toward `before` outside the area `a`.
fn keep_inside(img: &mut Img, before: &Img, a: &[f32]) {
    img.px.par_iter_mut().zip(before.px.par_iter()).zip(a.par_iter()).for_each(|((px, b), &w)| {
        for c in 0..3 {
            px[c] = b[c] + (px[c] - b[c]) * w;
        }
    });
}

/// The glow a set of effect settings adds to a linear-light picture
/// (bloom, halation, astigmatism), or None when it adds none.
fn glow(img: &Img, p: &Params, u: f32) -> Option<Img> {
    if !has_glow(p) {
        return None;
    }
    // The glow comes from the photo's own highlights: the threshold is relative
    // to its bright end, so a dull daylight frame or a flat RAW still blooms.
    let hi = percentile_luma(img, 0.97).max(0.02);
    let t = hi * (0.25 + p.bloom_threshold * 0.85);
    let knee = (hi - t).max(hi * 0.25);
    let norm = 1.0 / hi.max(0.25);
    let mut bright = img.clone();
    bright.px.par_iter_mut().for_each(|px| {
        let m = smoothstep(t, t + knee, luma(*px)) * norm;
        for c in 0..3 {
            px[c] *= m;
        }
    });
    let bloom = (p.bloom > 0.001).then(|| blur(&bright, (8.0 + p.bloom_radius * 60.0) * u));
    let hal = (p.halation > 0.001).then(|| blur(&bright, 9.0 * u));
    let astig = (p.astig > 0.001).then(|| light_streaks(&bright, (20.0 + p.astig_length * 380.0) * u, p.astig_angle.to_radians(), p.astig_rays.clamp(1, 4)));
    let tint = [1.0, 0.22, 0.06];
    let mut out = Img::new(img.w, img.h);
    out.px.par_iter_mut().enumerate().for_each(|(i, px)| {
        if let Some(b) = &bloom {
            for c in 0..3 {
                px[c] += b.px[i][c] * p.bloom * 0.9;
            }
        }
        if let Some(a) = &astig {
            for c in 0..3 {
                px[c] += a.px[i][c] * p.astig * 3.5;
            }
        }
        if let Some(h) = &hal {
            // only the light that bleeds *past* the highlight edge
            let l = (luma(h.px[i]) - luma(bright.px[i]) * 0.6).max(0.0);
            for c in 0..3 {
                px[c] += l * tint[c] * p.halation * 3.0;
            }
        }
    });
    Some(out)
}

/// The look: exposure, white balance and glow in linear light, then tone and
/// colour. `glows` are masks' own glow settings, each with the mask's area.
fn look(img: &mut Img, p: &Params, u: f32, glows: &[(Params, Vec<f32>)]) {
    // --- Linear-light stage: exposure, white balance, bloom, halation -------
    let gain = 2f32.powf(p.exposure.clamp(-30.0, 30.0));
    let wb = [
        (1.0 + p.temperature * 0.30) * (1.0 + p.tint * 0.10),
        1.0 - p.tint * 0.18,
        (1.0 - p.temperature * 0.30) * (1.0 + p.tint * 0.10),
    ];
    img.px.par_iter_mut().for_each(|px| {
        for c in 0..3 {
            px[c] = to_linear(px[c]) * gain * wb[c];
        }
    });

    // every glow comes from the picture as it is here, so they don't feed each other
    let whole = glow(img, p, u);
    let local: Vec<(Img, &Vec<f32>)> = glows.iter().filter_map(|(q, a)| glow(img, q, u).map(|g| (g, a))).collect();
    if let Some(g) = &whole {
        img.px.par_iter_mut().zip(g.px.par_iter()).for_each(|(px, g)| {
            for c in 0..3 {
                px[c] += g[c];
            }
        });
    }
    for (g, a) in &local {
        img.px.par_iter_mut().zip(g.px.par_iter()).zip(a.par_iter()).for_each(|((px, g), &w)| {
            for c in 0..3 {
                px[c] += g[c] * w;
            }
        });
    }

    // --- Display-referred stage: tone & colour ----------------------------
    let bp = -p.blacks * 0.08;
    let wp = 1.0 - p.whites * 0.2;
    let k = (p.contrast * 1.1).exp();
    let fade_lo = p.fade * 0.22;
    let fade_hi = 1.0 - p.fade * 0.06;
    let sh_col = hue_rgb(p.shadow_hue);
    let hi_col = hue_rgb(p.highlight_hue);
    let sh_l = luma(sh_col);
    let hi_l = luma(hi_col);

    img.px.par_iter_mut().for_each(|px| {
        let mut c = [to_srgb(px[0]), to_srgb(px[1]), to_srgb(px[2])];

        // black / white points
        if bp != 0.0 || wp != 1.0 {
            for v in &mut c {
                *v = (*v - bp) / (wp - bp);
            }
        }

        // highlights / shadows (luminance-preserving hue)
        if p.shadows != 0.0 || p.highlights != 0.0 {
            let l = luma(c).clamp(0.0, 1.5);
            let s_mask = (1.0 - l).max(0.0).powi(2) * l.min(1.0) * 4.0;
            let h_mask = l.min(1.0).powi(2) * (1.0 - l.min(1.0)) * 4.0 + (l - 1.0).max(0.0);
            let nl = l + p.shadows * 0.3 * s_mask + p.highlights * 0.35 * h_mask;
            if l > 1e-4 {
                let r = (nl / l).max(0.0);
                for v in &mut c {
                    *v *= r;
                }
            } else {
                for v in &mut c {
                    *v += nl.max(0.0);
                }
            }
        }

        // contrast: symmetric power curve around mid grey
        if p.contrast != 0.0 {
            for v in &mut c {
                let x = v.clamp(0.0, 1.0);
                *v = if x < 0.5 { 0.5 * (2.0 * x).powf(k) } else { 1.0 - 0.5 * (2.0 * (1.0 - x)).powf(k) };
            }
        }

        // saturation & vibrance
        let l = luma(c);
        if p.saturation != 0.0 || p.vibrance != 0.0 {
            let mx = c[0].max(c[1]).max(c[2]);
            let mn = c[0].min(c[1]).min(c[2]);
            let sat = (mx - mn).clamp(0.0, 1.0);
            let f = (1.0 + p.saturation) * (1.0 + p.vibrance * (1.0 - sat).powi(2));
            for v in &mut c {
                *v = l + (*v - l) * f.max(0.0);
            }
        }
        if p.mono {
            c = [l, l, l];
        }

        // split toning
        if p.shadow_tone > 0.0 || p.highlight_tone > 0.0 {
            let l = luma(c).clamp(0.0, 1.0);
            let ws = (1.0 - l).powi(2) * p.shadow_tone * 0.35;
            let wh = l.powi(2) * p.highlight_tone * 0.35;
            for i in 0..3 {
                c[i] += (sh_col[i] - sh_l) * ws + (hi_col[i] - hi_l) * wh;
            }
        }

        // fade / matte
        if p.fade != 0.0 {
            for v in &mut c {
                *v = fade_lo + v.clamp(0.0, 1.0) * (fade_hi - fade_lo);
            }
        }

        for v in &mut c {
            *v = v.clamp(0.0, 1.0);
        }
        *px = c;
    });
}

/// The expensive first part of a render: geometry, retouching, layers under
/// the look, and the look itself. The preview keeps it between renders.
struct Stage {
    img: Img,
    space: crate::masks::Space,
    /// When layers are in the picture, masks are judged on the photo alone
    /// and already applied here; otherwise they still run on `img`.
    judged: Option<Judged>,
    /// The photo's own opacity (and any layers that fill it), when the
    /// source is transparent and masks are still to run.
    alpha: Option<Vec<f32>>,
}

#[derive(Clone)]
struct Judged {
    fx: MaskEffects,
    overlay: Option<Vec<f32>>,
    cut: Option<Vec<f32>>,
}

/// Masks' own effect settings, each with the mask's area.
type MaskEffects = Vec<(Params, Vec<f32>)>;

pub(crate) fn has_glow(p: &Params) -> bool {
    p.bloom > 0.001 || p.halation > 0.001 || p.astig > 0.001
}

fn has_glitch(p: &Params) -> bool {
    p.blocks > 0.001 || p.sort_amount > 0.001 || p.slices > 0.001 || p.streaks > 0.001 || p.rgb_split > 0.001
}

/// Effects tab settings that run after the masks (everything but the glow).
fn has_late_effects(p: &Params) -> bool {
    p.lowres > 0.001
        || p.aberration > 0.001
        || p.posterize > 0.001
        || p.scanlines > 0.001
        || p.sensor_noise > 0.001
        || p.grain > 0.001
        || p.vignette.abs() > 0.001
}

/// The areas of the masks whose own settings `pick` says are in use, judged on `img`.
fn mask_effects(img: &Img, p: &Params, space: &crate::masks::Space, pick: fn(&MaskFx) -> bool) -> MaskEffects {
    p.masks
        .iter()
        .filter(|m| m.enabled && pick(&m.fx))
        .map(|m| (m.fx.params(), crate::masks::alpha(img, m, space)))
        .collect()
}

fn late_fx(f: &MaskFx) -> bool {
    f.has_effects() || f.has_glitch()
}

/// Masks are judged on the photo alone whenever layers are in the picture.
fn judged_first(p: &Params) -> bool {
    !p.masks.is_empty() && p.shown_layers().iter().any(|l| l.visible && l.opacity > 0.001)
}

/// Two opacities over each other: what's left is where both are.
fn both(a: Option<Vec<f32>>, b: Option<Vec<f32>>) -> Option<Vec<f32>> {
    match (a, b) {
        (Some(mut a), Some(b)) => {
            a.par_iter_mut().zip(b.par_iter()).for_each(|(a, b)| *a *= b);
            Some(a)
        }
        (a, b) => a.or(b),
    }
}

fn base(src: &Img, p: &Params, overlay: Option<usize>) -> Stage {
    base_from(src, p, overlay, None)
}

/// `base`, with the photo's own retouching already done (see `geometry_from`).
fn base_from(src: &Img, p: &Params, overlay: Option<usize>, retouched: Option<&Img>) -> Stage {
    let (photo, space) = geometry_from(src, p, retouched);
    // a transparent source stays transparent: its opacity is turned, cropped
    // and retouched along with the photo, and then acts like a cut-out
    let photo_alpha = src.alpha_img().map(|a| geometry(&a, p).0.px.iter().map(|p| p[0].clamp(0.0, 1.0)).collect::<Vec<f32>>());
    let u = photo.unit();
    let layers = p.shown_layers();
    // the glow is added before the tone stage, so masks' own glow is judged on the photo as it comes in
    let glows = |img: &Img| mask_effects(img, p, &space, MaskFx::has_glow);

    if judged_first(p) {
        // Masks are judged on the photo alone, so moving a layer never changes
        // a selection, and a cut-out removes only the photo.
        let glow_a = glows(&photo);
        let mut judge = photo.clone();
        look(&mut judge, p, u, &glow_a);
        let areas = crate::masks::apply(&mut judge, &p.masks, &space, u, overlay);
        let fx = mask_effects(&judge, p, &space, late_fx);
        drop(judge);
        let mut img = photo;
        let mut cut = both(areas.cutout.clone(), photo_alpha);
        if let Some(a) = &mut cut {
            // layers placed behind the photo show through what was cut out
            crate::layers::composite_behind(&mut img, a, &layers, true, &space);
        }
        crate::layers::composite(&mut img, &layers, true, &space, cut.as_deref_mut());
        look(&mut img, p, u, &glow_a);
        crate::masks::adjust_with(&mut img, &p.masks, &areas, u);
        return Stage { img, space, judged: Some(Judged { fx, overlay: areas.overlay, cut }), alpha: None };
    }
    // no layers (or no masks): everything is judged on the picture itself
    let mut img = photo;
    let mut alpha = photo_alpha;
    if !layers.is_empty() {
        if let Some(a) = &mut alpha {
            crate::layers::composite_behind(&mut img, a, &layers, true, &space);
        }
        crate::layers::composite(&mut img, &layers, true, &space, alpha.as_deref_mut());
    }
    let glow_a = glows(&img);
    look(&mut img, p, u, &glow_a);
    Stage { img, space, judged: None, alpha }
}

/// Masks (unless already judged) and everything after them.
fn from_stage(mut img: Img, space: &crate::masks::Space, judged: Option<Judged>, alpha: Option<Vec<f32>>, p: &Params, overlay: Option<usize>) -> Rendered {
    let u = img.unit();
    match judged {
        Some(j) => finish(img, p, u, space, &j.fx, j.overlay, j.cut),
        None => {
            let areas = if p.masks.is_empty() { Default::default() } else { crate::masks::apply(&mut img, &p.masks, space, u, overlay) };
            let fx = mask_effects(&img, p, space, late_fx);
            finish(img, p, u, space, &fx, areas.overlay, both(areas.cutout, alpha))
        }
    }
}

/// Full render; also returns the opacity of mask `overlay` for on-screen display.
pub fn process_ext(src: &Img, p: &Params, overlay: Option<usize>) -> Rendered {
    // Noise reduction comes first, on the photo as it was shot: before
    // straightening resamples the noise and the tone curves reshape it.
    let clean = p.denoise().map(|a| Img { alpha: src.alpha.clone(), ..crate::denoise::denoise(src, a) });
    let s = base(clean.as_ref().unwrap_or(src), p, overlay);
    from_stage(s.img, &s.space, s.judged, s.alpha, p, overlay)
}

/// Remembers the first stage of the last renders, so edits that only touch
/// detail, glitch, texture, vignette, top layers or the border (and, without
/// layers, masks and the mask overlay) skip geometry, exposure, colour and bloom.
#[derive(Default)]
pub struct StageCache {
    /// (source, key) → stage. Two slots: draft and full preview.
    slots: Vec<(Arc<Img>, StageKey, Arc<Stage>)>,
    /// (source, noise reduction) → the cleaned source, which the stages
    /// above then start from. A few, so switching it off and on is instant.
    clean: Vec<(Arc<Img>, crate::denoise::Amounts, Arc<Img>)>,
    /// (source, strokes) → the source with those clone strokes painted on:
    /// all but the newest, so painting one more stroke (or changing the
    /// newest) only paints that one.
    retouch: Option<(Arc<Img>, Vec<crate::retouch::CloneStroke>, Arc<Img>)>,
}

/// The source with the photo's own clone strokes painted on, starting from
/// the cached earlier strokes when they still match. `None` without any.
fn retouched(src: &Arc<Img>, p: &Params, cache: &mut StageCache) -> Option<Arc<Img>> {
    let strokes: Vec<_> = p.retouch.iter().filter(|s| s.photo).cloned().collect();
    let n = strokes.len();
    if n == 0 {
        return None;
    }
    let (mut from, mut done) = (src.clone(), 0);
    if let Some((s, k, img)) = &cache.retouch
        && Arc::ptr_eq(s, src)
        && k.len() <= n
        && strokes.starts_with(k)
    {
        if k.len() == n {
            return Some(img.clone());
        }
        (from, done) = (img.clone(), k.len());
    }
    if done < n - 1 {
        let mut img = (*from).clone();
        crate::retouch::apply(&mut img, &strokes[done..n - 1], true);
        from = Arc::new(img);
        cache.retouch = Some((src.clone(), strokes[..n - 1].to_vec(), from.clone()));
    }
    let mut img = (*from).clone();
    crate::retouch::apply(&mut img, &strokes[n - 1..], true);
    Some(Arc::new(img))
}

/// The source with its noise reduced, from the cache when it's there.
fn cleaned(src: &Arc<Img>, p: &Params, cache: &mut StageCache) -> Arc<Img> {
    let Some(a) = p.denoise() else { return src.clone() };
    if let Some((_, _, img)) = cache.clean.iter().find(|(s, k, _)| Arc::ptr_eq(s, src) && *k == a) {
        return img.clone();
    }
    let img = Arc::new(Img { alpha: src.alpha.clone(), ..crate::denoise::denoise(src, a) });
    cache.clean.push((src.clone(), a, img.clone()));
    if cache.clean.len() > 3 {
        cache.clean.remove(0);
    }
    img
}

type StageKey = (Params, bool, Option<usize>);

/// Only what `base` reads; everything else at its default.
fn stage_key(p: &Params, overlay: Option<usize>) -> StageKey {
    let judged = judged_first(p);
    let masks = if judged {
        p.masks.clone()
    } else {
        // only masks with their own glow reach into the first stage
        p.masks.iter().filter(|m| m.enabled && m.fx.has_glow()).cloned().collect()
    };
    let key = Params {
        rotate: p.rotate,
        flip_h: p.flip_h,
        straighten: p.straighten,
        crop: p.crop,
        exposure: p.exposure,
        contrast: p.contrast,
        highlights: p.highlights,
        shadows: p.shadows,
        whites: p.whites,
        blacks: p.blacks,
        fade: p.fade,
        temperature: p.temperature,
        tint: p.tint,
        saturation: p.saturation,
        vibrance: p.vibrance,
        mono: p.mono,
        shadow_hue: p.shadow_hue,
        shadow_tone: p.shadow_tone,
        highlight_hue: p.highlight_hue,
        highlight_tone: p.highlight_tone,
        bloom: p.bloom,
        bloom_radius: p.bloom_radius,
        bloom_threshold: p.bloom_threshold,
        astig: p.astig,
        astig_length: p.astig_length,
        astig_angle: p.astig_angle,
        astig_rays: p.astig_rays,
        halation: p.halation,
        layers: p.shown_layers().iter().filter(|l| l.graded && l.visible).cloned().collect(),
        retouch: p.retouch.clone(),
        masks,
        ..Params::default()
    };
    (key, judged, if judged { overlay } else { None })
}

/// `process_ext`, reusing the cached first stage when it still applies.
pub fn process_cached(src: &Arc<Img>, p: &Params, overlay: Option<usize>, cache: &mut StageCache) -> Rendered {
    // a new noise reduction is a new source as far as the stage goes
    let src = &cleaned(src, p, cache);
    let key = stage_key(p, overlay);
    let hit = cache.slots.iter().position(|(s, k, _)| Arc::ptr_eq(s, src) && *k == key);
    let stage = match hit {
        Some(i) => cache.slots[i].2.clone(),
        None => {
            let pre = retouched(src, p, cache);
            let stage = Arc::new(base_from(src, p, overlay, pre.as_deref()));
            cache.slots.retain(|(s, _, _)| !Arc::ptr_eq(s, src));
            cache.slots.push((src.clone(), key, stage.clone()));
            if cache.slots.len() > 2 {
                cache.slots.remove(0);
            }
            stage
        }
    };
    let judged = stage.judged.clone();
    from_stage(stage.img.clone(), &stage.space, judged, stage.alpha.clone(), p, overlay)
}

/// Half-size copy of a preview, for fast drafts while a slider is dragged.
pub fn half(img: &Img) -> Img {
    downscale(img, 2)
}

/// Everything after the look and the masks: detail, effects, glitches, the
/// layers on top, and the border. `fx` are masks' own effect settings, each
/// with the mask's area. `alpha` is the picture's opacity, if any of it was
/// cut out.
fn finish(
    mut img: Img,
    p: &Params,
    u: f32,
    space: &crate::masks::Space,
    fx: &[(Params, Vec<f32>)],
    overlay: Option<Vec<f32>>,
    mut alpha: Option<Vec<f32>>,
) -> Rendered {
    // --- Detail ------------------------------------------------------------
    if p.softness > 0.001 {
        let b = blur(&img, p.softness * 6.0 * u);
        let a = p.softness.min(1.0);
        img.px.par_iter_mut().zip(b.px.par_iter()).for_each(|(px, b)| {
            for c in 0..3 {
                px[c] += (b[c] - px[c]) * a;
            }
        });
    }
    if p.sharpen > 0.001 {
        let b = blur(&img, (0.7 * u).max(0.8));
        img.px.par_iter_mut().zip(b.px.par_iter()).for_each(|(px, b)| {
            for c in 0..3 {
                px[c] = (px[c] + (px[c] - b[c]) * p.sharpen * 2.0).clamp(0.0, 1.0);
            }
        });
    }

    // --- Effects and glitches: the whole photo's, then each mask's own -----
    effects(&mut img, p, u);
    for (q, a) in fx {
        let before = img.clone();
        effects(&mut img, q, u);
        keep_inside(&mut img, &before, a);
    }

    // --- Layers placed on top of the finished look ---------------------------
    if !p.layers.is_empty() {
        crate::layers::composite(&mut img, &p.shown_layers(), false, space, alpha.as_deref_mut());
        if let Some(a) = &mut alpha {
            crate::layers::composite_behind(&mut img, a, &p.shown_layers(), false, space);
        }
    }

    // --- Frame -------------------------------------------------------------
    if p.border_amount() > 0.001 {
        let (iw, ih) = (img.w, img.h);
        img = border(&img, p);
        // the border itself is always opaque
        alpha = alpha.map(|a| pad_alpha(&a, iw, ih, img.w, img.h));
    }
    Rendered { img, overlay, alpha }
}

/// A layer's own look, on its straight (not premultiplied) display colours:
/// its adjustments, then its glow and the rest of its effects and glitches.
/// Sizes are relative to the layer, so they look alike at any resolution.
pub(crate) fn layer_look(img: &mut Img, adj: &crate::masks::Local, fx: &MaskFx) {
    let u = img.unit();
    if !adj.is_identity() {
        crate::masks::adjust_all(img, adj, u);
    }
    let p = fx.params();
    if has_glow(&p) {
        img.px.par_iter_mut().for_each(|px| *px = px.map(to_linear));
        if let Some(g) = glow(img, &p, u) {
            img.px.par_iter_mut().zip(g.px.par_iter()).for_each(|(px, g)| {
                for c in 0..3 {
                    px[c] += g[c];
                }
            });
        }
        img.px.par_iter_mut().for_each(|px| *px = px.map(|v| to_srgb(v).clamp(0.0, 1.0)));
    }
    if has_late_effects(&p) || has_glitch(&p) {
        effects(img, &p, u);
    }
}

/// The Effects and Glitch tabs after the glow: resolution, glitches,
/// channel shifts, texture and vignette.
fn effects(img: &mut Img, p: &Params, u: f32) {
    // --- Resolution --------------------------------------------------------
    if p.lowres > 0.001 {
        *img = low_res(img, p);
    }

    // --- Glitch ------------------------------------------------------------
    if p.blocks > 0.001 {
        blocks(img, p, u);
    }
    if p.sort_amount > 0.001 {
        pixel_sort(img, p);
    }
    if p.slices > 0.001 {
        slices(img, p, u);
    }
    if p.streaks > 0.001 {
        streaks(img, p, u);
    }
    // RGB split (Glitch) and aberration (Effects) share one pass
    if p.rgb_split > 0.001 || p.aberration > 0.001 {
        *img = channel_shift(img, p.rgb_split, p.rgb_angle, p.aberration, u);
    }

    // --- Texture -----------------------------------------------------------
    if p.posterize > 0.001 || p.scanlines > 0.001 || p.sensor_noise > 0.001 || p.grain > 0.001 {
        texture(img, p, u);
    }

    // --- Vignette ----------------------------------------------------------
    if p.vignette.abs() > 0.001 {
        vignette(img, p);
    }
}

/// Centre a `w × h` opacity map in a fully opaque `ow × oh` one.
fn pad_alpha(a: &[f32], w: usize, h: usize, ow: usize, oh: usize) -> Vec<f32> {
    let (bx, by) = ((ow - w) / 2, (oh - h) / 2);
    let mut out = vec![1.0; ow * oh];
    for y in 0..h {
        out[(y + by) * ow + bx..(y + by) * ow + bx + w].copy_from_slice(&a[y * w..(y + 1) * w]);
    }
    out
}

fn blocks(img: &mut Img, p: &Params, u: f32) {
    let bs = ((4.0 + p.block_size * 60.0) * u).round().max(2.0) as usize;
    let (w, h) = (img.w, img.h);
    let bw = w.div_ceil(bs);
    let bh = h.div_ceil(bs);
    // choose blocks, clustered in horizontal runs like real stream corruption
    let mut chosen = vec![false; bw * bh];
    let mut rng = Rng::new(p.seed_of(p.seed_blocks), 77);
    // typed amounts can be huge: past a few passes over every block nothing changes
    let runs = ((p.blocks * p.blocks * (bw * bh) as f32 * 0.08).ceil().max(0.0) as usize).min(bw * bh * 3);
    for _ in 0..runs {
        let by = (rng.next() * bh as f32) as usize;
        let bx = (rng.next() * bw as f32) as usize;
        let len = 1 + (rng.next() * rng.next() * bw as f32 * 0.5) as usize;
        for i in 0..len {
            if bx + i < bw {
                chosen[by.min(bh - 1) * bw + bx + i] = true;
            }
        }
    }
    let src = img.clone();
    img.px.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        let by = y / bs;
        for bx in 0..bw {
            if !chosen[by * bw + bx] {
                continue;
            }
            let (x0, y0) = (bx * bs, by * bs);
            let x1 = (x0 + bs).min(w);
            let y1 = (y0 + bs).min(h);
            // average of the block (computed per row: cheap enough, keeps it parallel)
            let mut acc = [0.0; 3];
            let mut n = 0.0;
            for yy in (y0..y1).step_by(2) {
                for xx in (x0..x1).step_by(2) {
                    let s = src.px[yy * w + xx];
                    for c in 0..3 {
                        acc[c] += s[c];
                    }
                    n += 1.0;
                }
            }
            let avg = [acc[0] / n, acc[1] / n, acc[2] / n];
            // a hint of the low-frequency gradient so it reads as compression
            let ty = (y - y0) as f32 / bs as f32 - 0.5;
            for x in x0..x1 {
                let tx = (x - x0) as f32 / bs as f32 - 0.5;
                let s = src.px[y * w + x];
                for c in 0..3 {
                    let q = avg[c] + (s[c] - avg[c]) * 0.15 + (tx + ty) * 0.02;
                    row[x][c] = (q * 12.0).round() / 12.0;
                }
            }
        }
    });
}

fn pixel_sort(img: &mut Img, p: &Params) {
    let mut work = if p.sort_vertical { img.transpose() } else { img.clone() };
    let (w, lo, hi) = (work.w, p.sort_low.min(p.sort_high), p.sort_high.max(p.sort_low));
    let density = p.sort_amount;
    let seed = p.seed_of(p.seed_sort);
    let rev = p.sort_reverse;
    work.px.par_chunks_mut(w).enumerate().for_each(|(line, row)| {
        // lines are picked in small coherent bands so the result stays calm
        let band = (line as u32) / 3;
        if hashf(band, 11, seed) > density {
            return;
        }
        let mut x = 0;
        while x < w {
            let l = luma(row[x]);
            if l >= lo && l <= hi {
                let start = x;
                while x < w && {
                    let l = luma(row[x]);
                    l >= lo && l <= hi
                } {
                    x += 1;
                }
                let span = &mut row[start..x];
                span.sort_by(|a, b| luma(*a).total_cmp(&luma(*b)));
                if rev {
                    span.reverse();
                }
            } else {
                x += 1;
            }
        }
    });
    *img = if p.sort_vertical { work.transpose() } else { work };
}

fn slices(img: &mut Img, p: &Params, u: f32) {
    let n = ((p.slices * 14.0).ceil().max(0.0) as usize).min(4000);
    let mut rng = Rng::new(p.seed_of(p.seed_slices), 31);
    let w = img.w;
    for _ in 0..n {
        let y0 = (rng.next() * img.h as f32) as usize;
        let hgt = ((rng.range(2.0, 40.0) * rng.next()) * u).max(1.0) as usize;
        let off = (rng.range(-1.0, 1.0) * p.slice_shift * w as f32 * 0.12) as isize;
        for y in y0..(y0 + hgt).min(img.h) {
            let row = &mut img.px[y * w..(y + 1) * w];
            let off = off.rem_euclid(w as isize) as usize;
            row.rotate_right(off);
        }
    }
}

fn streaks(img: &mut Img, p: &Params, u: f32) {
    let n = ((p.streaks * 6.0).ceil().max(0.0) as usize).min(400);
    let seed = p.seed_of(p.seed_streaks);
    let mut rng = Rng::new(seed, 5);
    let (w, h) = (img.w, img.h);
    for s in 0..n {
        let bw = ((2.0 + p.streak_width * 30.0) * u * rng.range(0.5, 1.3)).max(1.0) as usize;
        let x0 = (rng.next() * (w.saturating_sub(bw)) as f32) as usize;
        let y_start = (rng.next() * rng.next() * h as f32 * 0.5) as usize;
        let y_end = (y_start + (rng.range(0.45, 1.0) * h as f32) as usize).min(h);
        // segments: each repeats one source row, with a slight colour cast
        let mut y = y_start;
        let mut seg = 0u32;
        while y < y_end {
            let len = ((rng.range(4.0, 60.0) * rng.next()) * u).max(1.0) as usize;
            // smear a row from elsewhere in the frame, so displaced content shows through
            let src_row = if rng.next() < 0.7 { (rng.next() * h as f32) as usize % h } else { y };
            // mostly faithful smears; an occasional segment drifts red or green
            let cast = if hashf(seg, s as u32 + 9, seed) < 0.18 {
                if rng.next() < 0.5 { [1.25, 0.9, 0.9] } else { [0.9, 1.15, 0.92] }
            } else {
                [1.0, 1.0, 1.0]
            };
            let dark = hashf(seg, s as u32, seed) < 0.06;
            for yy in y..(y + len).min(y_end) {
                for x in x0..(x0 + bw).min(w) {
                    // per-column jitter of the source column, like a broken readout
                    let jx = if hashf(x as u32, seg, seed) < 0.2 { x.saturating_sub(1) } else { x };
                    let mut c = img.px[src_row * w + jx];
                    for i in 0..3 {
                        c[i] = (c[i] * cast[i]).clamp(0.0, 1.0);
                        if dark {
                            c[i] *= 0.25;
                        }
                    }
                    img.px[yy * w + x] = c;
                }
            }
            y += len;
            seg += 1;
        }
    }
}

fn channel_shift(img: &Img, split: f32, angle: f32, aberration: f32, u: f32) -> Img {
    let a = angle.to_radians();
    let d = split * 12.0 * u;
    let (dx, dy) = (a.cos() * d, a.sin() * d);
    let k = aberration * 0.016;
    let (cx, cy) = (img.w as f32 / 2.0, img.h as f32 / 2.0);
    let mut out = Img::new(img.w, img.h);
    out.px.par_chunks_mut(img.w).enumerate().for_each(|(y, row)| {
        for (x, o) in row.iter_mut().enumerate() {
            let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
            let (rx, ry) = (cx + (fx - cx) * (1.0 + k) + dx, cy + (fy - cy) * (1.0 + k) + dy);
            let (bx, by) = (cx + (fx - cx) * (1.0 - k) - dx, cy + (fy - cy) * (1.0 - k) - dy);
            let g = img.px[y * img.w + x][1];
            *o = [img.sample(rx, ry)[0], g, img.sample(bx, by)[2]];
        }
    });
    out
}

const BAYER4: [f32; 16] = [0., 8., 2., 10., 12., 4., 14., 6., 3., 11., 1., 9., 15., 7., 13., 5.];

fn texture(img: &mut Img, p: &Params, u: f32) {
    let do_post = p.posterize > 0.001;
    let do_scan = p.scanlines > 0.001;
    let do_noise = p.sensor_noise > 0.001;
    let do_grain = p.grain > 0.001;
    if !(do_post || do_scan || do_noise || do_grain) {
        return;
    }
    let levels = 2.0 + (1.0 - p.posterize).powi(2) * 30.0;
    let period = ((1.5 + p.scanline_spacing * 8.0) * u).max(2.0);
    let gsize = ((0.4 + p.grain_size * 3.0) * u).max(0.6);
    let nsize = (0.9 * u).max(1.0);
    let seed = p.seed_of(p.seed_grain);
    let w = img.w;

    // value noise sampled on a lattice of `size` pixels
    let vnoise = move |x: f32, y: f32, size: f32, salt: u32| -> f32 {
        let (gx, gy) = (x / size, y / size);
        let (x0, y0) = (gx.floor(), gy.floor());
        let (fx, fy) = (gx - x0, gy - y0);
        let (fx, fy) = (fx * fx * (3.0 - 2.0 * fx), fy * fy * (3.0 - 2.0 * fy));
        let (ix, iy) = (x0 as i32 as u32, y0 as i32 as u32);
        let n = |a: u32, b: u32| {
            // sum of two uniforms -> softer, more film-like distribution
            hashf(a, b, seed ^ salt) + hashf(a, b, seed.wrapping_add(salt).wrapping_mul(3)) - 1.0
        };
        let a = n(ix, iy);
        let b = n(ix + 1, iy);
        let c = n(ix, iy + 1);
        let d = n(ix + 1, iy + 1);
        let t = a + (b - a) * fx;
        let bt = c + (d - c) * fx;
        t + (bt - t) * fy
    };

    img.px.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        let fy = y as f32;
        let scan = if do_scan {
            1.0 - p.scanlines * 0.45 * (0.5 + 0.5 * (std::f32::consts::TAU * fy / period).cos())
        } else {
            1.0
        };
        for (x, px) in row.iter_mut().enumerate() {
            let fx = x as f32;
            let mut c = *px;
            let l = luma(c).clamp(0.0, 1.0);
            if do_noise {
                let amt = p.sensor_noise * 0.16 * (0.35 + (1.0 - l));
                for i in 0..3 {
                    c[i] += vnoise(fx, fy, nsize, 100 + i as u32) * amt;
                }
            }
            if do_grain {
                let amt = p.grain * 0.15 * (0.3 + 3.0 * l * (1.0 - l));
                let g = vnoise(fx, fy, gsize, 1);
                for i in 0..3 {
                    let cg = if p.grain_color > 0.0 { vnoise(fx, fy, gsize, 2 + i as u32) } else { 0.0 };
                    c[i] += (g * (1.0 - p.grain_color) + cg * p.grain_color) * amt;
                }
            }
            for v in &mut c {
                *v *= scan;
            }
            if do_post {
                let t = if p.dither { BAYER4[(y % 4) * 4 + x % 4] / 16.0 - 0.47 } else { 0.0 };
                for v in &mut c {
                    *v = ((*v * (levels - 1.0) + t).round() / (levels - 1.0)).clamp(0.0, 1.0);
                }
            }
            for v in &mut c {
                *v = v.clamp(0.0, 1.0);
            }
            *px = c;
        }
    });
}

fn vignette(img: &mut Img, p: &Params) {
    let (w, h) = (img.w as f32, img.h as f32);
    let (cx, cy) = (w / 2.0, h / 2.0);
    let norm = (cx * cx + cy * cy).sqrt();
    let inner = 1.0 - p.vignette_feather.clamp(0.05, 1.0);
    img.px.par_chunks_mut(img.w).enumerate().for_each(|(y, row)| {
        for (x, px) in row.iter_mut().enumerate() {
            let dx = (x as f32 - cx) / norm;
            let dy = (y as f32 - cy) / norm;
            let d = (dx * dx + dy * dy).sqrt() * 1.0;
            let m = smoothstep(inner * 0.7, 1.05, d);
            for v in px.iter_mut() {
                if p.vignette > 0.0 {
                    *v *= 1.0 - p.vignette * m;
                } else {
                    *v += (1.0 - *v) * (-p.vignette) * m;
                }
            }
        }
    });
}

fn border(img: &Img, p: &Params) -> Img {
    let b = (p.border_amount() * 0.12 * img.w.min(img.h) as f32).round() as usize;
    let col = if p.border_white { [0.96, 0.96, 0.95] } else { [0.02, 0.02, 0.02] };
    let (w, h) = (img.w + 2 * b, img.h + 2 * b);
    let mut out = Img { w, h, px: vec![col; w * h], alpha: None };
    out.px.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        if y >= b && y < b + img.h {
            let sy = y - b;
            row[b..b + img.w].copy_from_slice(&img.px[sy * img.w..(sy + 1) * img.w]);
        }
    });
    out
}

/// Size of the processed result for a source of `w × h`, without rendering it.
pub fn output_size(w: usize, h: usize, p: &Params) -> (usize, usize) {
    let (mut w, mut h) = if p.rotate % 2 == 1 { (h, w) } else { (w, h) };
    let (_, _, cw, ch) = crop_px(w, h, p.crop);
    (w, h) = (cw, ch);
    if p.border_amount() > 0.001 {
        let b = (p.border_amount() * 0.12 * w.min(h) as f32).round() as usize;
        w += 2 * b;
        h += 2 * b;
    }
    (w, h)
}

// ---------------------------------------------------------------------------
// Analysis
// ---------------------------------------------------------------------------

pub const HIST_BINS: usize = 128;

#[derive(Clone, Default)]
pub struct Histogram {
    pub r: Vec<f32>,
    pub g: Vec<f32>,
    pub b: Vec<f32>,
    pub l: Vec<f32>,
}

pub fn histogram(img: &Img) -> Histogram {
    let mut r = vec![0u32; HIST_BINS];
    let mut g = vec![0u32; HIST_BINS];
    let mut b = vec![0u32; HIST_BINS];
    let mut l = vec![0u32; HIST_BINS];
    let bin = |v: f32| ((v.clamp(0.0, 1.0) * (HIST_BINS - 1) as f32).round()) as usize;
    for p in img.px.iter().step_by(2) {
        r[bin(p[0])] += 1;
        g[bin(p[1])] += 1;
        b[bin(p[2])] += 1;
        l[bin(luma(*p))] += 1;
    }
    // normalise against a robust peak so a single spike doesn't flatten the rest
    let norm = |v: Vec<u32>| -> Vec<f32> {
        let mut s: Vec<u32> = v.clone();
        s.sort_unstable();
        let peak = s[HIST_BINS - 3].max(1) as f32;
        v.into_iter().map(|x| (x as f32 / peak).min(1.0).sqrt()).collect()
    };
    Histogram { r: norm(r), g: norm(g), b: norm(b), l: norm(l) }
}

/// Sharpening applied once at output resolution.
pub fn output_sharpen(img: &mut Img, amount: f32) {
    if amount <= 0.0 {
        return;
    }
    let b = blur(img, 0.8);
    img.px.par_iter_mut().zip(b.px.par_iter()).for_each(|(px, b)| {
        for c in 0..3 {
            px[c] = (px[c] + (px[c] - b[c]) * amount).clamp(0.0, 1.0);
        }
    });
}

// ---------------------------------------------------------------------------
// Presets
// ---------------------------------------------------------------------------

pub fn builtin_presets() -> Vec<(String, Params)> {
    let d = Params::default;
    let mut v: Vec<(String, Params)> = Vec::new();

    v.push(("Original".into(), d()));

    v.push(("Overcast".into(), Params {
        temperature: -0.22,
        contrast: -0.12,
        fade: 0.35,
        saturation: -0.35,
        highlights: -0.25,
        shadow_tone: 0.35,
        shadow_hue: 195.0,
        grain: 0.22,
        ..d()
    }));

    v.push(("Camcorder".into(), Params {
        sharpen: 0.55,
        sensor_noise: 0.35,
        aberration: 0.35,
        highlights: -0.35,
        shadows: 0.15,
        saturation: -0.18,
        temperature: -0.12,
        scanlines: 0.12,
        vignette: 0.18,
        ..d()
    }));

    v.push(("Night CCD".into(), Params {
        exposure: -0.35,
        contrast: 0.35,
        blacks: -0.3,
        temperature: -0.2,
        sensor_noise: 0.6,
        halation: 0.35,
        bloom: 0.2,
        grain: 0.3,
        vignette: 0.3,
        ..d()
    }));

    v.push(("Streak".into(), Params {
        sharpen: 0.4,
        sensor_noise: 0.25,
        aberration: 0.25,
        saturation: -0.2,
        temperature: -0.15,
        highlights: -0.2,
        streaks: 0.17,
        streak_width: 0.25,
        seed: 7,
        ..d()
    }));

    v.push(("Silver".into(), Params {
        mono: true,
        contrast: 0.3,
        fade: 0.12,
        grain: 0.45,
        grain_size: 0.45,
        highlight_tone: 0.12,
        highlight_hue: 40.0,
        vignette: 0.2,
        ..d()
    }));

    v.push(("Bleach".into(), Params {
        saturation: -0.55,
        contrast: 0.45,
        highlights: -0.2,
        fade: 0.08,
        sharpen: 0.25,
        ..d()
    }));

    v.push(("Red Room".into(), Params {
        halation: 0.6,
        bloom: 0.25,
        temperature: 0.25,
        tint: 0.12,
        contrast: 0.2,
        highlight_tone: 0.3,
        highlight_hue: 8.0,
        grain: 0.2,
        ..d()
    }));

    v.push(("Sorted".into(), Params {
        sort_amount: 0.3,
        sort_low: 0.5,
        sort_high: 1.0,
        contrast: 0.15,
        saturation: -0.25,
        ..d()
    }));

    v.push(("Signal".into(), Params {
        rgb_split: 0.25,
        slices: 0.35,
        slice_shift: 0.2,
        scanlines: 0.2,
        saturation: -0.3,
        temperature: -0.15,
        fade: 0.15,
        ..d()
    }));

    v.push(("Matte".into(), Params {
        fade: 0.5,
        contrast: -0.15,
        saturation: -0.2,
        vibrance: 0.15,
        shadow_tone: 0.25,
        shadow_hue: 210.0,
        highlight_tone: 0.15,
        highlight_hue: 30.0,
        ..d()
    }));

    // City 17 key art: teal-cyan haze in the shadows, warm skin and the orange
    // suit standing out against it, a cold backlight glow and a heavy frame.
    v.push(("City 17".into(), Params {
        exposure: -0.12,
        contrast: 0.4,
        blacks: -0.22,
        highlights: -0.2,
        shadows: 0.08,
        temperature: -0.08,
        tint: -0.28,
        saturation: -0.32,
        vibrance: 0.2,
        shadow_tone: 0.85,
        shadow_hue: 178.0,
        highlight_tone: 0.3,
        highlight_hue: 30.0,
        bloom: 0.3,
        bloom_radius: 0.6,
        bloom_threshold: 0.6,
        sharpen: 0.3,
        fade: 0.06,
        grain: 0.08,
        vignette: 0.42,
        vignette_feather: 0.75,
        ..d()
    }));

    // Muted, sickly olive-ochre haze: everything looks like it's seen through dust and fever.
    v.push(("Pathologic".into(), Params {
        exposure: -0.15,
        temperature: 0.45,
        tint: -0.4,
        saturation: -0.6,
        contrast: -0.15,
        highlights: -0.35,
        fade: 0.3,
        shadow_tone: 0.6,
        shadow_hue: 70.0,
        highlight_tone: 0.75,
        highlight_hue: 55.0,
        softness: 0.25,
        lowres: 0.35,
        lowres_smooth: true,
        vignette: 0.4,
        vignette_feather: 0.8,
        grain: 0.12,
        ..d()
    }));

    // Night-time city at 640×480: crushed blacks, cold steel teal, chunky texels.
    v.push(("Deus Ex".into(), Params {
        exposure: -0.75,
        contrast: 0.35,
        blacks: -0.35,
        highlights: -0.3,
        temperature: -0.15,
        tint: -0.12,
        saturation: -0.6,
        shadow_tone: 0.6,
        shadow_hue: 170.0,
        highlight_tone: 0.25,
        highlight_hue: 190.0,
        lowres: 0.5,
        lowres_smooth: false,
        posterize: 0.12,
        dither: false,
        vignette: 0.3,
        ..d()
    }));

    // Battlefield filter: drained olive-sepia, hard contrast, heavy film grain.
    v.push(("MGS4".into(), Params {
        saturation: -0.75,
        contrast: 0.45,
        highlights: -0.15,
        blacks: -0.1,
        temperature: 0.35,
        tint: -0.35,
        shadow_tone: 0.55,
        shadow_hue: 75.0,
        highlight_tone: 0.75,
        highlight_hue: 55.0,
        bloom: 0.15,
        bloom_radius: 0.5,
        grain: 0.55,
        grain_size: 0.4,
        sharpen: 0.2,
        vignette: 0.3,
        ..d()
    }));

    v
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::masks::{Mask, Shape};

    #[test]
    fn frame_and_photo_points_map_both_ways() {
        for rotate in 0..4u8 {
            for flip_h in [false, true] {
                for straighten in [0.0, 7.5, -20.0] {
                    let p = Params { rotate, flip_h, straighten, ..Params::default() };
                    for n in [[0.3, 0.6], [0.9, 0.1], [0.5, 0.5]] {
                        let back = photo_to_frame(&p, 300.0, 200.0, frame_to_photo(&p, 300.0, 200.0, n));
                        assert!((back[0] - n[0]).abs() < 1e-4 && (back[1] - n[1]).abs() < 1e-4, "{rotate} {flip_h} {straighten} {n:?} → {back:?}");
                    }
                }
            }
        }
        // a quarter turn clockwise: the photo's top-left ends up top-right
        let p = Params { rotate: 1, ..Params::default() };
        let f = photo_to_frame(&p, 300.0, 200.0, [0.0, 0.0]);
        assert!((f[0] - 1.0).abs() < 1e-6 && f[1].abs() < 1e-6);
    }

    #[test]
    fn retouching_turns_with_the_photo() {
        // a white spot cloned onto a black left half stays on the same part of
        // the photo after the photo is turned and straightened
        let (w, h) = (120usize, 80usize);
        let px = (0..w * h).map(|i| if i % w < 60 { [0.0; 3] } else { [1.0; 3] }).collect();
        let src = Img { w, h, px, alpha: None };
        let st = crate::retouch::CloneStroke { pts: vec![[0.25, 0.5]], radius: 0.06, feather: 0.0, opacity: 1.0, offset: [0.5, 0.0], photo: true };
        for (rotate, straighten) in [(0u8, 0.0f32), (1, 0.0), (3, 10.0)] {
            let p = Params { rotate, straighten, retouch: vec![st.clone()], ..Params::default() };
            let (img, _) = geometry(&src, &p);
            let f = photo_to_frame(&p, w as f32, h as f32, [0.25, 0.5]);
            let at = img.px[(f[1] * img.h as f32) as usize * img.w + (f[0] * img.w as f32) as usize];
            assert!(at[0] > 0.95, "rotate {rotate}, straighten {straighten}: {at:?}");
            // and the black half next to it is still black
            let o = photo_to_frame(&p, w as f32, h as f32, [0.4, 0.5]);
            let near = img.px[(o[1] * img.h as f32) as usize * img.w + (o[0] * img.w as f32) as usize];
            assert!(near[0] < 0.05, "rotate {rotate}: {near:?}");
        }
    }

    fn grey(w: usize, h: usize) -> Img {
        Img { w, h, px: vec![[0.5; 3]; w * h], alpha: None }
    }

    /// A radial mask over the left part of the frame.
    fn left_spot() -> Mask {
        Mask { shape: Shape::Radial { c: [0.25, 0.5], rx: 0.12, ry: 0.12, angle: 0.0, feather: 0.05 }, ..Mask::default() }
    }

    #[test]
    fn effects_can_be_limited_to_a_mask() {
        let src = grey(200, 100);
        let mut m = left_spot();
        m.fx.grain = 1.0;
        let p = Params { masks: vec![m], ..Params::default() };
        let out = process(&src, &p);
        let spread = |x0: usize, x1: usize| {
            let v: Vec<f32> = (40..60).flat_map(|y| (x0..x1).map(move |x| (x, y))).map(|(x, y)| out.px[y * 200 + x][0]).collect();
            v.iter().cloned().fold(f32::MIN, f32::max) - v.iter().cloned().fold(f32::MAX, f32::min)
        };
        assert!(spread(40, 60) > 0.05, "grain inside the mask");
        assert!(spread(150, 170) < 1e-4, "no grain outside it");
        // without the mask the same grain covers everything
        let all = process(&src, &Params { grain: 1.0, ..Params::default() });
        assert!((150..170).any(|x| (all.px[50 * 200 + x][0] - 0.5).abs() > 0.02));
    }

    /// Two masks, two different effects: each shows only inside its own mask.
    #[test]
    fn each_mask_has_its_own_effects() {
        let src = grey(200, 100);
        let mut left = left_spot();
        left.fx.grain = 1.0;
        let mut right = Mask { shape: Shape::Radial { c: [0.8, 0.5], rx: 0.06, ry: 0.06, angle: 0.0, feather: 0.1 }, ..Mask::default() };
        right.fx.posterize = 1.0;
        right.fx.dither = false;
        right.fx.vignette = 0.0;
        right.adj.exposure = 0.0;
        let out = process(&src, &Params { masks: vec![left, right], exposure: 0.15, ..Params::default() });
        let spread = |x0: usize, x1: usize| {
            let v: Vec<f32> = (45..55).flat_map(|y| (x0..x1).map(move |x| (x, y))).map(|(x, y)| out.px[y * 200 + x][0]).collect();
            v.iter().cloned().fold(f32::MIN, f32::max) - v.iter().cloned().fold(f32::MAX, f32::min)
        };
        assert!(spread(45, 55) > 0.05, "grain in the left mask");
        assert!(spread(155, 165) < 1e-4, "no grain in the right one");
        // posterized to a few levels inside the right mask, untouched in between
        let plain = process(&src, &Params { exposure: 0.15, ..Params::default() });
        assert!((out.px[50 * 200 + 160][0] - plain.px[50 * 200 + 160][0]).abs() > 0.01, "posterized on the right");
        assert_eq!(out.px[50 * 200 + 100], plain.px[50 * 200 + 100], "nothing between the masks");
    }

    #[test]
    fn whole_photo_effects_still_cover_everything_with_masks_around() {
        let src = grey(200, 100);
        let mut m = left_spot();
        m.fx.grain = 1.0;
        let out = process(&src, &Params { vignette: 0.8, masks: vec![m], ..Params::default() });
        let plain = process(&src, &Params::default());
        assert!(out.px[2 * 200 + 198][0] < plain.px[2 * 200 + 198][0] - 0.05, "the whole photo's vignette darkens the far corner");
    }

    /// Projects from before per-mask effects: the Effects tab limited to a
    /// mask becomes that mask's own effects.
    #[test]
    fn old_projects_move_limited_effects_onto_the_mask() {
        let src = grey(200, 100);
        let mut p = Params { grain: 1.0, sort_amount: 0.5, masks: vec![Mask { effects: true, ..left_spot() }], ..Params::default() };
        p.migrate();
        assert_eq!(p.grain, 0.0);
        assert_eq!(p.masks[0].fx.grain, 1.0);
        assert!(!p.masks[0].effects);
        // the glitch tab wasn't limited, so it stays on the whole photo
        assert_eq!(p.sort_amount, 0.5);
        assert_eq!(p.masks[0].fx.sort_amount, 0.0);
        let out = process(&src, &Params { sort_amount: 0.0, ..p });
        assert!((150..170).all(|x| (out.px[50 * 200 + x][0] - 0.5).abs() < 1e-4), "no grain outside");
        // a hidden mask used to mean the whole photo: nothing moves
        let mut q = Params { grain: 1.0, masks: vec![Mask { effects: true, enabled: false, ..left_spot() }], ..Params::default() };
        q.migrate();
        assert_eq!(q.grain, 1.0);
        // and the old flags aren't written any more
        let json = serde_json::to_string(&q.masks[0]).unwrap();
        assert!(!json.contains("\"effects\"") && !json.contains("\"fx\""), "{json}");
    }

    #[test]
    fn reset_field_leaves_out_one_slider() {
        let mut p = Params { contrast: 0.5, exposure: 0.3, ..Params::default() };
        assert!(p.reset_field("contrast"));
        assert_eq!((p.contrast, p.exposure), (0.0, 0.3));
        assert!(!p.reset_field("contrast"), "nothing left to reset");
        assert!(!p.reset_field("no_such_field"));
        let mut fx = MaskFx { grain: 0.4, ..Default::default() };
        assert!(fx.reset_field("grain") && fx.grain == 0.0);
    }

    /// A mask's Adjust settings match the whole photo's Adjust tab.
    #[test]
    fn mask_adjust_matches_the_whole_photo() {
        let src = gradient(64, 48);
        let everywhere = Mask { shape: Shape::Everything, ..Mask::default() };
        for (global, local) in [
            (Params { whites: 0.5, ..Params::default() }, crate::masks::Local { whites: 0.5, ..Default::default() }),
            (Params { fade: 0.6, ..Params::default() }, crate::masks::Local { fade: 0.6, ..Default::default() }),
            (Params { vibrance: 0.7, ..Params::default() }, crate::masks::Local { vibrance: 0.7, ..Default::default() }),
            (Params { mono: true, ..Params::default() }, crate::masks::Local { mono: true, ..Default::default() }),
            (Params { shadow_tone: 0.8, ..Params::default() }, crate::masks::Local { shadow_tone: 0.8, ..Default::default() }),
        ] {
            let a = process(&src, &global);
            let b = process(&src, &Params { masks: vec![Mask { adj: local.clone(), ..everywhere.clone() }], ..Params::default() });
            let worst = a.px.iter().zip(&b.px).map(|(x, y)| (0..3).map(|c| (x[c] - y[c]).abs()).fold(0.0, f32::max)).fold(0.0, f32::max);
            assert!(worst < 0.01, "{local:?}: off by {worst}");
        }
    }

    #[test]
    fn transparent_masks_cut_the_picture_out() {
        let src = grey(200, 100);
        let p = Params { masks: vec![Mask { transparent: true, ..left_spot() }], ..Params::default() };
        let r = process_ext(&src, &p, None);
        let a = r.alpha.expect("a cut-out gives an alpha channel");
        assert!(a[50 * 200 + 50] < 0.01);
        assert!(a[50 * 200 + 160] > 0.99);
        // the border stays opaque and the alpha grows with it
        let r = process_ext(&src, &Params { border: 0.5, ..p.clone() }, None);
        let a = r.alpha.unwrap();
        assert_eq!(a.len(), r.img.w * r.img.h);
        assert!(a[0] > 0.99);
        // no cut-out, no alpha
        assert!(process_ext(&src, &Params::default(), None).alpha.is_none());
    }

    #[test]
    fn levelling_by_the_line_angle_makes_it_horizontal() {
        // a bright line tilted by +8° on screen (down to the right)
        let (w, h) = (400usize, 300usize);
        let t = 8f32.to_radians().tan();
        let px = (0..w * h)
            .map(|i| {
                let (x, y) = ((i % w) as f32, (i / w) as f32);
                let ly = 150.0 + (x - 200.0) * t;
                if (y - ly).abs() < 2.0 { [1.0; 3] } else { [0.0; 3] }
            })
            .collect();
        let src = Img { w, h, px, alpha: None };
        // what the Level Photo button does: straighten by minus the tilt
        let out = process(&src, &Params { straighten: -8.0, ..Params::default() });
        let row_of_line = |x: usize| (0..out.h).max_by(|&a, &b| out.px[a * out.w + x][0].total_cmp(&out.px[b * out.w + x][0])).unwrap();
        let (l, r) = (row_of_line(120), row_of_line(280));
        assert!((l as i32 - r as i32).abs() <= 2, "line rows {l} and {r} should match");
    }

    fn solid_layer(name: &str, rgba: [u8; 4]) -> String {
        let path = format!("test://{name}");
        crate::layers::register(&path, &image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(8, 8, image::Rgba(rgba))));
        path
    }

    /// Left half blue "sky", right half orange "subject"; the sky is selected
    /// with an Object mask and cut out.
    fn sky_and_subject() -> (Img, Params) {
        let (w, h) = (200usize, 100usize);
        let px = (0..w * h).map(|i| if i % w < 100 { [0.45, 0.65, 0.9] } else { [0.9, 0.5, 0.1] }).collect();
        let seeds = vec![crate::masks::Seed { p: [0.2, 0.5], add: true }];
        let shape = Shape::Object { seeds, threshold: 0.25, connected: true, smooth: 0.0, feather: 0.0 };
        let p = Params { masks: vec![Mask { shape, transparent: true, ..Mask::default() }], ..Params::default() };
        (Img { w, h, px, alpha: None }, p)
    }

    #[test]
    fn layers_never_change_or_get_cut_by_a_mask() {
        let (src, mut p) = sky_and_subject();
        let alone = process_ext(&src, &p, None).alpha.unwrap();
        assert!(alone[50 * 200 + 20] < 0.01 && alone[50 * 200 + 150] > 0.99);
        // a sky-blue layer over the subject, right next to the cut-out sky, and
        // another one covering the clicked point itself
        let blue = solid_layer("pipeline-blue", [115, 166, 230, 255]);
        let over_subject = crate::layers::Layer { path: blue.clone(), aspect: 1.0, x: 0.75, y: 0.5, scale: 0.2, ..Default::default() };
        let over_seed = crate::layers::Layer { path: blue, aspect: 1.0, x: 0.2, y: 0.5, scale: 0.1, ..Default::default() };
        p.layers = vec![over_subject, over_seed];
        let r = process_ext(&src, &p, None);
        let a = r.alpha.unwrap();
        assert!(a[50 * 200 + 150] > 0.99, "the layer over the subject is not cut out");
        assert!(a[50 * 200 + 40] > 0.99, "the layer over the clicked point is not cut out");
        assert!(a[50 * 200 + 5] < 0.01, "the rest of the sky stays cut out");
        assert!(a[50 * 200 + 190] > 0.99, "the subject stays");
    }

    #[test]
    fn layers_behind_the_photo_fill_what_was_cut_out() {
        let (src, mut p) = sky_and_subject();
        let green = solid_layer("pipeline-green", [0, 255, 0, 255]);
        p.layers = vec![crate::layers::Layer { path: green, aspect: 2.0, scale: 1.0, behind: true, ..Default::default() }];
        let r = process_ext(&src, &p, None);
        let a = r.alpha.unwrap();
        assert!(a.iter().all(|&v| v > 0.99), "the frame is filled again");
        let sky = r.img.px[50 * 200 + 20];
        assert!(sky[1] > 0.9 && sky[0] < 0.1, "the new background shows where the sky was: {sky:?}");
        let subject = r.img.px[50 * 200 + 160];
        assert!(subject[0] > 0.8 && subject[1] < 0.6, "the subject stays in front: {subject:?}");
        // with nothing cut out, a layer behind the photo is hidden
        let plain = Params { masks: Vec::new(), ..p.clone() };
        let r = process_ext(&src, &plain, None);
        assert!(r.alpha.is_none());
        assert_eq!(r.img.px[50 * 200 + 20], process(&src, &Params::default()).px[50 * 200 + 20]);
    }

    /// The list order is the drawing order: a graded layer stacked above one
    /// that skips the preset is drawn over it (and skips the preset too).
    #[test]
    fn a_graded_layer_above_an_ungraded_one_covers_it() {
        use crate::layers::Layer;
        let red = solid_layer("pipeline-order-red", [255, 0, 0, 255]);
        let blue = solid_layer("pipeline-order-blue", [0, 0, 255, 255]);
        let src = Img { w: 64, h: 64, px: vec![[0.5, 0.5, 0.5]; 64 * 64], alpha: None };
        let under = Layer { path: red, aspect: 1.0, scale: 1.0, graded: false, ..Default::default() };
        let over = Layer { path: blue, aspect: 1.0, scale: 1.0, graded: true, ..Default::default() };
        let mut p = Params { layers: vec![under.clone(), over.clone()], ..Params::default() };
        let px = process(&src, &p).px[32 * 64 + 32];
        assert!(px[2] > 0.9 && px[0] < 0.1, "the upper (graded) layer shows: {px:?}");
        // and the other way round
        p.layers = vec![over, under];
        let px = process(&src, &p).px[32 * 64 + 32];
        assert!(px[0] > 0.9 && px[2] < 0.1, "the upper (ungraded) layer shows: {px:?}");
    }

    fn gradient(w: usize, h: usize) -> Img {
        let mut img = Img::new(w, h);
        for (i, p) in img.px.iter_mut().enumerate() {
            let (x, y) = ((i % w) as f32 / w as f32, (i / w) as f32 / h as f32);
            *p = [x, y, (x + y) * 0.5];
        }
        img
    }

    /// Cached and uncached renders agree through misses and hits, with and
    /// without layers (whose masks are judged in the cached stage).
    #[test]
    fn effects_follow_the_main_seed_until_given_their_own() {
        let src = gradient(160, 100);
        let base = Params { slices: 0.8, slice_shift: 0.8, grain: 0.6, ..Params::default() };
        let a = process(&src, &base);
        // a different main seed moves everything that follows it
        let b = process(&src, &Params { seed: 99, ..base.clone() });
        assert_ne!(a.px, b.px);
        // pinning both effects to the old main seed brings the old picture back
        let pinned = Params { seed: 99, seed_slices: 1, seed_grain: 1, ..base.clone() };
        assert_eq!(process(&src, &pinned).px, a.px);
        // reseeding gives a new arrangement, and pinned seeds move too
        assert_ne!(process(&src, &pinned.reseeded(1)).px, a.px);
        assert_eq!(base.reseeded(0), base);
    }

    #[test]
    fn typed_extremes_render_without_running_away() {
        let src = gradient(120, 80);
        let wild = Params {
            exposure: 1e6,
            border: 1e6,
            blocks: 1e6,
            slices: 1e7,
            streaks: 1e7,
            bloom: 50.0,
            bloom_radius: 1e5,
            astig: 3.0,
            astig_length: 1e6,
            lowres: 40.0,
            grain_size: -50.0,
            ..Params::default()
        };
        let t = std::time::Instant::now();
        let out = process(&src, &wild);
        assert!(t.elapsed().as_secs_f32() < 20.0);
        // the border is capped, so the picture stays a sane size
        assert!(out.w <= 120 * 3 && out.h <= 80 * 3, "{} x {}", out.w, out.h);
        assert!(out.px.iter().all(|p| p.iter().all(|v| (0.0..=1.0).contains(v))), "every value is a real colour");
    }

    /// Painting strokes one after another, growing the newest, undoing and
    /// redoing reuses the earlier strokes, and renders like from scratch.
    #[test]
    fn cached_retouching_matches_uncached() {
        let src = Arc::new(gradient(80, 60));
        let mut cache = StageCache::default();
        let mut p = Params { rotate: 1, straighten: 3.0, ..Params::default() };
        let stroke = |x: f32| crate::retouch::CloneStroke { pts: vec![[x, 0.5]], radius: 0.05, feather: 0.5, opacity: 0.8, offset: [0.1, 0.2], photo: true };
        let check = |p: &Params, cache: &mut StageCache| {
            assert_eq!(process_cached(&src, p, None, cache).img.px, process_ext(&src, p, None).img.px, "{} strokes", p.retouch.len());
        };
        for i in 0..4 {
            p.retouch.push(stroke(0.2 + i as f32 * 0.15));
            check(&p, &mut cache);
            p.retouch.last_mut().unwrap().pts.push([0.3 + i as f32 * 0.15, 0.6]);
            check(&p, &mut cache);
        }
        let last = p.retouch.pop().unwrap();
        check(&p, &mut cache);
        p.retouch.push(last);
        check(&p, &mut cache);
        p.retouch.remove(0);
        check(&p, &mut cache);
    }

    #[test]
    fn cached_render_matches_uncached() {
        let src = Arc::new(gradient(64, 48));
        let red = solid_layer("cache-red", [255, 0, 0, 255]);
        for layered in [false, true] {
            let mut cache = StageCache::default();
            let mut p = Params { exposure: 0.4, bloom: 0.5, contrast: 0.3, ..Params::default() };
            p.masks.push(Mask { shape: Shape::Radial { c: [0.5, 0.5], rx: 0.2, ry: 0.2, angle: 0.0, feather: 0.5 }, ..Default::default() });
            if layered {
                p.layers.push(crate::layers::Layer { path: red.clone(), aspect: 1.0, x: 0.2, y: 0.3, scale: 0.2, ..Default::default() });
            }
            for step in 0..9 {
                match step {
                    1 => p.vignette = 0.5,
                    2 => p.masks[0].adj.exposure = 1.0,
                    3 => p.masks[0].fx.bloom = 0.6,
                    5 => p.masks[0].fx.grain = 0.5,
                    4 => p.exposure = -0.2,
                    6 => p.denoise_luma = 0.5,
                    7 => p.denoise_color = 0.7,
                    8 => p.denoise_luma = 0.0,
                    _ => {}
                }
                let a = process_cached(&src, &p, Some(0), &mut cache);
                let b = process_ext(&src, &p, Some(0));
                assert_eq!(a.img.px, b.img.px, "layered {layered}, step {step}");
                assert_eq!(a.overlay, b.overlay, "layered {layered}, step {step}");
                assert_eq!(a.alpha, b.alpha, "layered {layered}, step {step}");
            }
        }
    }

    #[test]
    fn hidden_group_hides_its_layers() {
        let src = gradient(40, 30);
        let red = solid_layer("group-red", [255, 0, 0, 255]);
        let layer = crate::layers::Layer { path: red, scale: 1.5, group: 4, ..Default::default() };
        let mut p = Params { layers: vec![layer], ..Params::default() };
        p.layer_groups.push(crate::layers::LayerGroup { id: 4, ..Default::default() });
        let shown = process(&src, &p);
        p.layer_groups[0].visible = false;
        let hidden = process(&src, &p);
        let plain = process(&src, &Params::default());
        assert!(shown.px != plain.px);
        assert!(hidden.px == plain.px);
    }
}
