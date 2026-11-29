//! Retouching by hand: the clone tool paints pixels copied from another part
//! of the photo, which is how a stray object is painted out.
//!
//! Strokes are stored in normalised coordinates of the photo itself, before
//! it is turned, flipped, straightened or cropped, and run on the whole
//! photo. So a retouched spot stays on what it covered when the photo is
//! turned or straightened later, a stroke can copy from outside the crop, and
//! it renders the same at any size. (Projects from before kept strokes in the
//! turned and straightened frame; those still run there.)

use crate::masks::{BrushStroke, Space, stamp_stroke};
use crate::pipeline::Img;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CloneStroke {
    /// Where the stroke was painted.
    pub pts: Vec<[f32; 2]>,
    /// Radius in long-edge units.
    pub radius: f32,
    /// 0 = hard edge, 1 = fully soft.
    pub feather: f32,
    pub opacity: f32,
    /// Source minus destination: each painted point copies from `p + offset`.
    pub offset: [f32; 2],
    /// Stored in the photo's own coordinates (see the module notes); false
    /// for strokes from older projects, which are in the frame's.
    #[serde(default)]
    pub photo: bool,
}

/// Paint the strokes that `photo` picks (the photo's own, or older frame
/// strokes), in order, onto the whole image.
pub fn apply(img: &mut Img, strokes: &[CloneStroke], photo: bool) {
    let (w, h) = (img.w, img.h);
    for st in strokes.iter().filter(|s| s.photo == photo) {
        if st.pts.is_empty() {
            continue;
        }
        // only the stroke's own box is touched
        let l = w.max(h) as f32;
        let r = (st.radius * l).max(0.5) + 1.0;
        let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for p in &st.pts {
            let (x, y) = (p[0] * w as f32, p[1] * h as f32);
            x0 = x0.min(x - r);
            y0 = y0.min(y - r);
            x1 = x1.max(x + r);
            y1 = y1.max(y + r);
        }
        let bx0 = x0.floor().max(0.0) as usize;
        let by0 = y0.floor().max(0.0) as usize;
        let bx1 = (x1.ceil().max(0.0) as usize).min(w);
        let by1 = (y1.ceil().max(0.0) as usize).min(h);
        if bx1 <= bx0 || by1 <= by0 {
            continue;
        }
        let (bw, bh) = (bx1 - bx0, by1 - by0);
        let sp = Space { fw: w as f32, fh: h as f32, ox: bx0 as f32, oy: by0 as f32 };
        let dab = BrushStroke { pts: st.pts.clone(), radius: st.radius, feather: st.feather, flow: st.opacity, erase: false };
        let mut a = vec![0.0f32; bw * bh];
        stamp_stroke(&mut a, bw, bh, &dab, &sp);
        // copy from the picture as it was before this stroke, so a stroke
        // never smears its own pixels along
        let (dx, dy) = (st.offset[0] * w as f32, st.offset[1] * h as f32);
        let src: &Img = img;
        let copied: Vec<Option<[f32; 3]>> = a
            .par_iter()
            .enumerate()
            .map(|(i, &al)| {
                (al > 1e-4).then(|| {
                    let (x, y) = (bx0 + i % bw, by0 + i / bw);
                    src.sample(x as f32 + 0.5 + dx, y as f32 + 0.5 + dy)
                })
            })
            .collect();
        for y in 0..bh {
            let row = &mut img.px[(by0 + y) * w + bx0..(by0 + y) * w + bx1];
            for (x, px) in row.iter_mut().enumerate() {
                let i = y * bw + x;
                if let Some(s) = copied[i] {
                    let al = a[i];
                    for c in 0..3 {
                        px[c] += (s[c] - px[c]) * al;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_from_the_offset_and_leaves_the_rest() {
        // left half black, right half white; clone white over a spot on the left
        let (w, h) = (100usize, 50usize);
        let px = (0..w * h).map(|i| if i % w < 50 { [0.0; 3] } else { [1.0; 3] }).collect();
        let mut img = Img { w, h, px, alpha: None };
        let st = CloneStroke { pts: vec![[0.2, 0.5]], radius: 0.05, feather: 0.0, opacity: 1.0, offset: [0.5, 0.0], photo: true };
        apply(&mut img, &[st], true);
        assert!(img.px[25 * w + 20][0] > 0.99, "painted spot copies white");
        assert!(img.px[25 * w + 40][0] < 0.01, "outside the brush stays black");
        assert!(img.px[25 * w + 70][0] > 0.99, "the source is untouched");
    }
}
