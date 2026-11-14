//! Local Highlights and Shadows.
//!
//! Two parts:
//!
//! - **Local curve**, on Melissa values, where the global curve used to be
//!   (after Contrast, before Whites/Blacks): the same curve, fitted against
//!   Lightroom, but evaluated on an edge-aware *base* instead of on each
//!   pixel. The base is a guided filter of the luma ([`crate::edge`],
//!   radius 2% of the long edge): on even areas it equals the pixel and the
//!   result is the global curve's, while fine detail rides on top of the
//!   change instead of being flattened by it, and strong edges stay in the
//!   base, so there are no halos along them. Each channel reads the base
//!   plus its own offset from the luma, so even colours change exactly as
//!   with the global curve.
//! - **Recovery** (raw files, negative Highlights), in scene-linear light
//!   before the shoulder: the base log luminance above half of the clip
//!   point is compressed, which brings highlights reconstructed above 1.0
//!   (`raw::highlights`) back into view. Rendered images (≤ 1) are left to
//!   the local curve.
//!
//! A linear-light curve throughout was tried first: keeping the channel
//! ratios, lifted shadows came out more saturated than Lightroom's (ΔE 5.5
//! instead of 2.8 on the "Dreamy" reference).

use rayon::prelude::*;
use raw::Image;

use crate::edge;
use crate::local::luma;

/// Base radius, as a fraction of the long edge.
const RADIUS: f32 = 0.02;
/// Guided filter regularisation on Melissa luma (σ ≈ 0.1).
const EPS: f32 = 0.01;
/// Guided filter regularisation on log₂ luminance, in stops².
const EPS_LOG: f32 = 0.2;
/// Recovery acts above this base level (log₂ of half the clip point).
const RECOVERY_FROM: f32 = -1.0;
/// Share of the stops above [`RECOVERY_FROM`] taken away at Highlights −100.
const RECOVERY: f32 = 0.7;

/// Highlights and Shadows, −100..100.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LocalTone {
    pub highlights: f32,
    pub shadows: f32,
}

impl LocalTone {
    pub fn is_identity(&self) -> bool {
        self.highlights == 0.0 && self.shadows == 0.0
    }

    /// The change of a Melissa value whose base is `v` (the curve fitted
    /// against Lightroom, formerly part of the global Basic curve).
    pub fn delta(&self, v: f32) -> f32 {
        let v = v.clamp(0.0, 1.0);
        // v·(1−v)³ peaks at 0.25, v³·(1−v) at 0.75; both normalised to 1.
        let shadows = v * (1.0 - v).powi(3) / 0.1055;
        let highlights = v.powi(3) * (1.0 - v) / 0.1055;
        self.highlights / 100.0 * 0.02 * highlights + self.shadows / 100.0 * 0.15 * shadows
    }

    /// The local curve on one pixel taken as its own base (for LUT export
    /// and the point-wise pipeline).
    pub fn point(&self, e: [f32; 3]) -> [f32; 3] {
        e.map(|c| c + self.delta(c))
    }

    /// The local curve on Melissa `img`.
    pub fn apply(&self, img: &mut Image) {
        if self.is_identity() || img.pixels.is_empty() {
            return;
        }
        let (w, h) = (img.width, img.height);
        let y: Vec<f32> = img.pixels.par_iter().map(|&p| luma(p)).collect();
        let r = radius(w, h);
        let base = edge::guided_self_fast(&y, w, h, r, EPS, (r / 4).max(1));
        img.pixels.par_iter_mut().zip(y.par_iter().zip(&base)).for_each(|(p, (&y, &b))| {
            // Each channel: the base plus the channel's offset from the luma.
            *p = p.map(|c| c + self.delta(b + c - y));
        });
    }

    /// Base change in stops for recovery, at base level `b` (log₂ Y).
    fn recovery(&self, b: f32) -> f32 {
        if self.highlights >= 0.0 || b <= RECOVERY_FROM {
            return 0.0;
        }
        self.highlights / 100.0 * RECOVERY * (b - RECOVERY_FROM)
    }

    /// Recovery of the light above the clip point, on scene-linear `img`
    /// (raw files).
    pub fn recover(&self, img: &mut Image) {
        if self.highlights >= 0.0 || img.pixels.is_empty() {
            return;
        }
        let log_y = |p: [f32; 3]| luma(p).max(1.0 / 65536.0).log2();
        // Nothing above the threshold: nothing to do (and no filtering).
        if !img.pixels.par_iter().any(|&p| log_y(p) > RECOVERY_FROM) {
            return;
        }
        let (w, h) = (img.width, img.height);
        let l: Vec<f32> = img.pixels.par_iter().map(|&p| log_y(p)).collect();
        let r = radius(w, h);
        let base = edge::guided_self_fast(&l, w, h, r, EPS_LOG, (r / 4).max(1));
        img.pixels.par_iter_mut().zip(&base).for_each(|(p, &b)| {
            let d = self.recovery(b);
            if d != 0.0 {
                let g = d.exp2();
                *p = p.map(|c| c * g);
            }
        });
    }

    /// Recovery on one pixel taken as its own base.
    pub fn recover_point(&self, p: [f32; 3]) -> [f32; 3] {
        let d = self.recovery(luma(p).max(1.0 / 65536.0).log2());
        if d == 0.0 {
            p
        } else {
            p.map(|c| c * d.exp2())
        }
    }
}

fn radius(w: usize, h: usize) -> usize {
    (w.max(h) as f32 * RADIUS).round().max(2.0) as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    /// On an even area the local curve is the global one, channel by
    /// channel.
    #[test]
    fn even_areas_get_the_global_curve() {
        let t = LocalTone { highlights: -40.0, shadows: 60.0 };
        for p in [[0.2, 0.25, 0.3], [0.7, 0.8, 0.75], [0.5, 0.5, 0.5]] {
            let mut img = Image::from_fn(64, 48, |_, _| p);
            t.apply(&mut img);
            let expected = t.point(p);
            let got = img.get(30, 20);
            assert!((0..3).all(|c| (got[c] - expected[c]).abs() < 1e-4), "{got:?} vs {expected:?}");
        }
    }

    /// A dark building against a bright sky: lifting the shadows lifts the
    /// building evenly up to its edge (no dark rim), the sky barely moves,
    /// and the building's texture keeps its contrast.
    #[test]
    fn no_halo_along_a_strong_edge() {
        let (w, h) = (400, 100);
        let texture = |x: usize, y: usize| 0.03 * (((x * 13 + y * 7) % 5) as f32 / 4.0 - 0.5);
        let scene = Image::from_fn(w, h, |x, y| [if x < 200 { 0.2 } else { 0.85 } + texture(x, y); 3]);
        let mut out = scene.clone();
        let t = LocalTone { highlights: 0.0, shadows: 100.0 };
        t.apply(&mut out);
        let lift = |x: usize| (0..h).map(|y| out.get(x, y)[0] - scene.get(x, y)[0]).sum::<f32>() / h as f32;
        let expected = t.delta(0.2);
        assert!((lift(50) - expected).abs() < 0.005, "{} vs {expected}", lift(50));
        assert!((lift(197) - expected).abs() < 0.01, "at the edge {} vs {expected}", lift(197));
        assert!((lift(203) - t.delta(0.85)).abs() < 0.01, "sky {}", lift(203));
        // Texture: the difference between neighbours inside the building is
        // kept (a global curve would scale it by its slope).
        let d = |img: &Image| img.get(100, 50)[0] - img.get(101, 50)[0];
        assert!((d(&out) - d(&scene)).abs() < 0.2 * d(&scene).abs() + 1e-4, "{} vs {}", d(&out), d(&scene));
    }

    #[test]
    fn negative_highlights_pull_back_light_above_the_clip_point() {
        let t = LocalTone { highlights: -100.0, shadows: 0.0 };
        let sky = t.recover_point([1.5; 3])[0];
        assert!(sky < 0.75 && sky > 0.5, "{sky}");
        // Below half of the clip point nothing changes; tones keep their order.
        assert_eq!(t.recover_point([0.4; 3]), [0.4; 3]);
        assert!(t.recover_point([2.0; 3])[0] > t.recover_point([1.5; 3])[0]);
        // Positive Highlights do not recover.
        assert_eq!(LocalTone { highlights: 50.0, shadows: 0.0 }.recover_point([1.5; 3]), [1.5; 3]);
        // The whole-image version agrees on an even area.
        let mut img = Image::from_fn(40, 30, |_, _| [1.5; 3]);
        t.recover(&mut img);
        assert!((img.get(20, 15)[0] - sky).abs() < 1e-3);
    }
}
