//! Themes, as shipped by plugins (`"theme": "theme.json"` in the manifest).
//!
//! ```json
//! {
//!   "material": "glass",
//!   "sidebar": { "floating": true, "radius": 22 },
//!   "card": "#FFFFFF0F",
//!   "press": { "swell": 0.06, "bounce": 0.58 },
//!   "surfaces": {
//!     "hud":     { "tint": "#18181C", "tint_alpha": 0.34, "lift": 0.075, "rim": 0.75 },
//!     "control": { ... }, "clear": { ... }, "sidebar": { ... }, "sheet": { ... }
//!   }
//! }
//! ```
//!
//! Every field is optional. `material` is `"glass"` (Liquid-Glass-like
//! surfaces, drawn by `glass.rs`) or `"flat"` (Still's own look). Surfaces:
//! `hud` (bars and badges over the photo), `control` (buttons), `clear`
//! (plain buttons, segmented tracks), `sidebar`, `sheet` (Export, Settings).
//! Each surface takes `tint` (#RRGGBB), `tint_alpha`, `lift` (added light),
//! `rim` (specular edge), `refract` and `bevel` (points), `shadow`, and for
//! the sidebar `extend` (how much of the photo shows through it).

use crate::glass::Look;
use egui::Color32;
use serde::Deserialize;

#[derive(Clone)]
pub struct Theme {
    pub glass: bool,
    pub floating_sidebar: bool,
    pub sidebar_radius: f32,
    pub hud: Look,
    pub control: Look,
    pub clear: Look,
    pub sidebar: Look,
    pub sheet: Look,
    pub card: Color32,
    pub swell: f32,
    pub bounce: f32,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct File {
    material: Option<String>,
    sidebar: Option<SidebarFile>,
    card: Option<String>,
    press: Option<PressFile>,
    #[serde(default)]
    surfaces: SurfacesFile,
    // free text for people reading the file
    #[serde(default, rename = "_comment")]
    _comment: Option<serde_json::Value>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct SidebarFile {
    floating: Option<bool>,
    radius: Option<f32>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct PressFile {
    swell: Option<f32>,
    bounce: Option<f32>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct SurfacesFile {
    hud: Option<LookFile>,
    control: Option<LookFile>,
    clear: Option<LookFile>,
    sidebar: Option<LookFile>,
    sheet: Option<LookFile>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct LookFile {
    tint: Option<String>,
    tint_alpha: Option<f32>,
    lift: Option<f32>,
    rim: Option<f32>,
    refract: Option<f32>,
    bevel: Option<f32>,
    shadow: Option<f32>,
    extend: Option<f32>,
}

/// "#RRGGBB" or "#RRGGBBAA".
pub fn parse_color(s: &str) -> Result<Color32, String> {
    let h = s.trim().trim_start_matches('#');
    let byte = |i: usize| u8::from_str_radix(h.get(i..i + 2).ok_or("")?, 16).map_err(|_| "");
    let c = match h.len() {
        6 => byte(0).and_then(|r| Ok(Color32::from_rgb(r, byte(2)?, byte(4)?))),
        8 => byte(0).and_then(|r| Ok(Color32::from_rgba_unmultiplied(r, byte(2)?, byte(4)?, byte(6)?))),
        _ => Err(""),
    };
    c.map_err(|_| format!("\"{s}\" isn't a colour like #1C1C1E"))
}

fn unit(v: Option<f32>, d: f32, max: f32) -> f32 {
    v.filter(|x| x.is_finite()).map(|x| x.clamp(0.0, max)).unwrap_or(d)
}

impl LookFile {
    fn over(&self, base: Look) -> Result<Look, String> {
        let tint = match &self.tint {
            Some(t) => {
                let c = parse_color(t)?;
                [c.r(), c.g(), c.b()]
            }
            None => base.tint,
        };
        Ok(Look {
            tint,
            tint_a: unit(self.tint_alpha, base.tint_a, 1.0),
            lift: unit(self.lift, base.lift, 1.0),
            rim: unit(self.rim, base.rim, 2.0),
            refract: unit(self.refract, base.refract, 40.0),
            bevel: unit(self.bevel, base.bevel, 60.0),
            shadow: unit(self.shadow, base.shadow, 1.0),
            extend: unit(self.extend, base.extend, 1.0),
            ..base
        })
    }
}

pub fn parse(bytes: &[u8]) -> Result<Theme, String> {
    let f: File = serde_json::from_slice(bytes).map_err(|e| format!("theme: {e}"))?;
    let glass = match f.material.as_deref() {
        None | Some("glass") => true,
        Some("flat") => false,
        Some(m) => return Err(format!("theme: unknown material \"{m}\" (glass or flat)")),
    };
    let s = &f.surfaces;
    let look = |l: &Option<LookFile>, base: Look| l.as_ref().map_or(Ok(base), |l| l.over(base));
    let sidebar = f.sidebar.unwrap_or_default();
    let press = f.press.unwrap_or_default();
    Ok(Theme {
        glass,
        floating_sidebar: glass && sidebar.floating.unwrap_or(true),
        sidebar_radius: unit(sidebar.radius, 22.0, 40.0),
        hud: look(&s.hud, Look::HUD)?,
        control: look(&s.control, Look::REGULAR)?,
        clear: look(&s.clear, Look::CLEAR)?,
        sidebar: look(&s.sidebar, Look::SIDEBAR)?,
        sheet: look(&s.sheet, Look::SHEET)?,
        card: match &f.card {
            Some(c) => parse_color(c)?,
            None => crate::glass::CARD,
        },
        swell: unit(press.swell, 0.06, 0.3),
        bounce: unit(press.bounce, 0.58, 1.0).max(0.2),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colours() {
        assert_eq!(parse_color("#0A84FF").unwrap(), Color32::from_rgb(10, 132, 255));
        assert_eq!(parse_color("FFFFFF00").unwrap().a(), 0);
        assert!(parse_color("#12345").is_err());
        assert!(parse_color("#GG0000").is_err());
    }

    #[test]
    fn themes() {
        let t = parse(br#"{}"#).unwrap();
        assert!(t.glass && t.floating_sidebar);
        let t = parse(br##"{"material":"glass","surfaces":{"hud":{"tint":"#102030","rim":0.2}}}"##).unwrap();
        assert_eq!(t.hud.tint, [16, 32, 48]);
        assert_eq!(t.hud.rim, 0.2);
        assert!(!parse(br#"{"material":"flat"}"#).unwrap().glass);
        assert!(parse(br#"{"material":"wood"}"#).is_err());
        assert!(parse(br#"{"surfaces":{"hud":{"blur":3}}}"#).is_err(), "typos are reported");
    }
}
