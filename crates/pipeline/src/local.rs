//! Spatial operations: Texture, Clarity, Dehaze, Glow, sharpening, colour
//! noise reduction, vignette and grain. They run on encoded (Melissa) values, with
//! radii given in pixels of the full-size image and scaled to the image
//! actually being processed.

use rayon::prelude::*;
use raw::Image;

use crate::tone::midtones;

/// ProPhoto luminance weights (Y row of ProPhoto → XYZ).
const LUMA: [f32; 3] = [0.288_040, 0.711_874, 0.000_086];

#[inline]
pub fn luma(p: [f32; 3]) -> f32 {
    LUMA[0] * p[0] + LUMA[1] * p[1] + LUMA[2] * p[2]
}

pub use crate::edge::blur;

fn plane(img: &Image, f: impl Fn([f32; 3]) -> f32 + Sync) -> Vec<f32> {
    img.pixels.par_iter().map(|p| f(*p)).collect()
}

/// Texture (fine detail) and Clarity (larger-scale local contrast), both
/// −100..100: the luma difference from an edge-aware base, boosted or
/// reduced, mostly in the midtones. The base is a guided filter
/// ([`crate::edge`]): along strong edges it follows the edge, so the
/// difference stays small there and no halo is drawn (a Gaussian base, used
/// before, outlined every strong edge). Radii are relative to the image
/// size, so previews and full-size renders match.
pub fn local_contrast(img: &mut Image, texture: f32, clarity: f32) {
    let (w, h) = (img.width, img.height);
    let long = w.max(h) as f32;
    let y = plane(img, luma);
    let mut delta = vec![0.0f32; y.len()];
    // (amount, window radius, ε): ε sets which steps count as edges (a
    // step much larger than √ε stays in the base).
    for (amount, r, eps) in [(texture, (long * 0.0025).max(1.0), 0.004), (clarity, long * 0.02, 0.01)] {
        if amount == 0.0 {
            continue;
        }
        let r = r.round() as usize;
        let base = crate::edge::guided_self_fast(&y, w, h, r, eps, (r / 4).max(1));
        let k = amount / 100.0 * 0.8;
        delta.par_iter_mut().zip(&y).zip(&base).for_each(|((d, &v), &b)| *d += k * (v - b) * midtones(v));
    }
    img.pixels.par_iter_mut().zip(&delta).for_each(|(p, d)| *p = p.map(|c| c + d));
}

/// Dehaze (−100..100) with the dark channel prior (He, Sun and Tang, 2009),
/// on Melissa values:
///
/// - the *dark channel* is the darkest channel over a window (1.5% of the
///   long edge): haze-free scenes have one almost everywhere, haze lifts it;
/// - the *airlight* `A` is the mean colour of the 0.1% of pixels where the
///   dark channel is highest;
/// - the transmission `t = 1 − 0.95·dark(I/A)` is refined with a guided
///   filter on the luma ([`crate::edge`]), so it follows the edges instead
///   of the window's blocks;
/// - positive amounts recover `J = (I − A)/max(t′, 0.1) + A`, with
///   `t′ = 1 − amount·(1 − t)`; negative ones add haze where there is
///   already some (low `t`) more than elsewhere.
pub fn dehaze(img: &mut Image, amount: f32) {
    let (w, h) = (img.width, img.height);
    if amount == 0.0 || w == 0 || h == 0 {
        return;
    }
    let a = (amount / 100.0).clamp(-1.0, 1.0);
    let long = w.max(h) as f32;
    let r = (long * 0.015).round().max(1.0) as usize;

    let darkest = plane(img, |p| p[0].min(p[1]).min(p[2]));
    let dark = crate::edge::min_filter(&darkest, w, h, r);
    let airlight = airlight(img, &dark);
    let normalised = plane(img, |p| (0..3).map(|c| p[c] / airlight[c]).fold(f32::MAX, f32::min));
    let dark_n = crate::edge::min_filter(&normalised, w, h, r);
    let raw_t: Vec<f32> = dark_n.par_iter().map(|d| 1.0 - 0.95 * d.clamp(0.0, 1.0)).collect();
    // Refined at a quarter of the window: the transmission is smooth.
    let step = (r / 2).max(1);
    let y = plane(img, luma);
    let (ys, sw, sh) = crate::edge::downsample(&y, w, h, step);
    let (ts, _, _) = crate::edge::downsample(&raw_t, w, h, step);
    let refined = crate::edge::guided(&ys, &ts, sw, sh, (4 * r / step).max(1), 1e-3);
    let t = crate::edge::upsample(&refined, sw, sh, w, h, step);

    img.pixels.par_iter_mut().zip(&t).for_each(|(p, &t)| {
        let t = t.clamp(0.0, 1.0);
        *p = std::array::from_fn(|c| {
            let (v, al) = (p[c], airlight[c]);
            let out = if a > 0.0 {
                let tt = (1.0 - a * (1.0 - t)).max(0.1);
                (v - al) / tt + al
            } else {
                let k = -a * (0.25 + 0.5 * (1.0 - t));
                v + (al - v) * k
            };
            out.clamp(0.0, 1.0)
        });
    });
}

/// Mean colour of the pixels with the highest 0.1% of the dark channel.
fn airlight(img: &Image, dark: &[f32]) -> [f32; 3] {
    let n = (dark.len() / 1000).max(1);
    let mut sorted = dark.to_vec();
    let k = sorted.len() - n;
    let (_, &mut threshold, _) = sorted.select_nth_unstable_by(k, f32::total_cmp);
    let (mut sum, mut count) = ([0.0f64; 3], 0usize);
    for (p, &d) in img.pixels.iter().zip(dark) {
        if d >= threshold {
            (0..3).for_each(|c| sum[c] += p[c] as f64);
            count += 1;
        }
    }
    sum.map(|s| ((s / count.max(1) as f64) as f32).max(0.05))
}

/// Glow (0..100): light from the bright parts of the picture spreads softly
/// around them, as through a diffusion filter. In linear light, the pixels
/// above the midtones (weighted smoothly by their luma) are blurred at two
/// scales (1.2% and 4% of the long edge, on a reduced copy: the result is
/// smooth) and added back with a screen blend, `1 − (1 − v)(1 − k·g)`,
/// which never goes past white. The glow keeps the colour of the light it
/// comes from.
pub fn glow(img: &mut Image, amount: f32) {
    let (w, h) = (img.width, img.height);
    if amount <= 0.0 || w == 0 || h == 0 {
        return;
    }
    let k = (amount / 100.0).min(1.0) * 0.9;
    let long = w.max(h) as f32;
    let (s1, s2) = (long * 0.012, long * 0.04);
    let step = ((s1 / 3.0) as usize).max(1);
    // The bright part of each channel, in linear light.
    let bright: Vec<[f32; 3]> = img
        .pixels
        .par_iter()
        .map(|&e| {
            let weight = smoothstep(0.45, 0.95, luma(e));
            e.map(|c| crate::gamma::eotf(c.clamp(0.0, 1.0)) * weight)
        })
        .collect();
    let spread: Vec<Vec<f32>> = (0..3)
        .map(|c| {
            let channel: Vec<f32> = bright.par_iter().map(|p| p[c]).collect();
            let (small, sw, sh) = crate::edge::downsample(&channel, w, h, step);
            let near = blur(&small, sw, sh, s1 / step as f32);
            let far = blur(&small, sw, sh, s2 / step as f32);
            let mixed: Vec<f32> = near.iter().zip(&far).map(|(a, b)| 0.5 * a + 0.5 * b).collect();
            crate::edge::upsample(&mixed, sw, sh, w, h, step)
        })
        .collect();
    img.pixels.par_iter_mut().enumerate().for_each(|(i, p)| {
        *p = std::array::from_fn(|c| {
            let v = crate::gamma::eotf(p[c].clamp(0.0, 1.0));
            let g = (k * spread[c][i]).clamp(0.0, 1.0);
            crate::gamma::oetf(1.0 - (1.0 - v) * (1.0 - g))
        });
    });
}

fn smoothstep(a: f32, b: f32, x: f32) -> f32 {
    let t = ((x - a) / (b - a)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Unsharp mask on luma. `amount` is Sharpening 0..150, `radius` 0.5..3 px,
/// `detail` 0..100 (low values limit halos), `masking` 0..100 (high values
/// only sharpen edges).
pub fn sharpen(img: &mut Image, amount: f32, radius: f32, detail: f32, masking: f32, px: f32) {
    let sigma = radius * px;
    if amount <= 0.0 || sigma < 0.3 {
        return;
    }
    let (w, h) = (img.width, img.height);
    let y = plane(img, luma);
    let base = blur(&y, w, h, sigma);
    let k = amount / 100.0 * 1.2;
    let limit = 0.02 + detail / 100.0 * 0.2;
    let edge_threshold = masking / 100.0 * 0.08;
    let deltas: Vec<f32> = (0..w * h)
        .into_par_iter()
        .map(|i| {
            let d = (y[i] - base[i]).clamp(-limit, limit);
            let mask = if edge_threshold > 0.0 {
                let (x, yy) = (i % w, i / w);
                let gx = base[yy * w + (x + 1).min(w - 1)] - base[yy * w + x.saturating_sub(1)];
                let gy = base[(yy + 1).min(h - 1) * w + x] - base[yy.saturating_sub(1) * w + x];
                let g = gx.hypot(gy) / sigma.max(1.0);
                ((g - edge_threshold) / 0.02).clamp(0.0, 1.0)
            } else {
                1.0
            };
            k * d * mask
        })
        .collect();
    img.pixels.par_iter_mut().zip(&deltas).for_each(|(p, d)| *p = p.map(|c| c + d));
}

/// Colour noise reduction (0..100): blurs chroma, keeps luma. One channel
/// at a time, so only a few planes are alive at once.
pub fn color_nr(img: &mut Image, amount: f32, px: f32) {
    let sigma = amount / 100.0 * 6.0 * px;
    if sigma < 0.5 {
        return;
    }
    let (w, h) = (img.width, img.height);
    // Luma is taken once, before any channel changes; each channel then
    // only reads itself, so it can be replaced in place.
    let y = plane(img, luma);
    for c in 0..3 {
        let ch: Vec<f32> = img.pixels.par_iter().zip(&y).map(|(p, y)| p[c] - y).collect();
        let blurred = blur(&ch, w, h, sigma);
        drop(ch);
        img.pixels.par_iter_mut().zip(&blurred).zip(&y).for_each(|((p, b), y)| p[c] = y + b);
    }
}

/// Post-crop vignette. `amount` −100..100 (negative darkens), `midpoint`,
/// `roundness` −100..100 and `feather` 0..100 as in Lightroom.
pub fn vignette(img: &mut Image, amount: f32, midpoint: f32, roundness: f32, feather: f32) {
    if amount == 0.0 {
        return;
    }
    let (w, h) = (img.width as f32, img.height as f32);
    // Roundness 0 follows the frame, +100 is a circle, −100 almost a rectangle.
    let p = 2.0 * 2f32.powf(-roundness.min(0.0) / 100.0);
    let circle = roundness.max(0.0) / 100.0;
    let (sx, sy) = if w > h { (1.0, 1.0 - circle * (1.0 - h / w)) } else { (1.0 - circle * (1.0 - w / h), 1.0) };
    let mid = 0.3 + midpoint / 100.0 * 0.7;
    let soft = 0.05 + feather / 100.0 * 0.6;
    let k = amount / 100.0;
    let width = img.width;
    img.pixels.par_chunks_mut(width).enumerate().for_each(|(y, row)| {
        let ny = ((y as f32 + 0.5) / h * 2.0 - 1.0) / sy;
        for (x, px) in row.iter_mut().enumerate() {
            let nx = ((x as f32 + 0.5) / w * 2.0 - 1.0) / sx;
            let d = (nx.abs().powf(p) + ny.abs().powf(p)).powf(1.0 / p);
            let t = ((d - (mid - soft)) / (2.0 * soft)).clamp(0.0, 1.0);
            let mask = t * t * (3.0 - 2.0 * t);
            let gain = if k < 0.0 { 1.0 + k * mask } else { 1.0 };
            *px = px.map(|v| v * gain + if k > 0.0 { (1.0 - v) * k * mask } else { 0.0 });
        }
    });
}

/// Film grain: smooth value noise in luma, two octaves mixed by `roughness`
/// (Lightroom's Frequency), strongest in the midtones. Deterministic for a
/// given seed. `size` is in pixels of this image.
pub fn grain(img: &mut Image, amount: f32, size: f32, roughness: f32, seed: u32) {
    if amount <= 0.0 {
        return;
    }
    let cell = 0.6 + size / 100.0 * 3.0;
    let fine = roughness / 100.0;
    let strength = amount / 100.0 * 0.06;
    let width = img.width;
    img.pixels.par_chunks_mut(width).enumerate().for_each(|(y, row)| {
        for (x, p) in row.iter_mut().enumerate() {
            let (fx, fy) = (x as f32 / cell, y as f32 / cell);
            let coarse = value_noise(fx, fy, seed);
            let detail = value_noise(fx * 2.3, fy * 2.3, seed ^ 0x9E37_79B9);
            let n = (coarse * (1.0 - fine * 0.5) + detail * fine) * strength;
            let w = 0.25 + midtones(luma(*p));
            *p = p.map(|v| v + n * w);
        }
    });
}

fn hash(x: i32, y: i32, seed: u32) -> f32 {
    let mut h = (x as u32).wrapping_mul(0x8DA6_B343) ^ (y as u32).wrapping_mul(0xD816_3841) ^ seed.wrapping_mul(0xCB1A_B31F);
    h ^= h >> 13;
    h = h.wrapping_mul(0x5bd1_e995);
    h ^= h >> 15;
    (h & 0xFFFF) as f32 / 32767.5 - 1.0
}

/// Smoothly interpolated lattice noise in −1..1.
fn value_noise(x: f32, y: f32, seed: u32) -> f32 {
    let (x0, y0) = (x.floor(), y.floor());
    let (tx, ty) = (x - x0, y - y0);
    let (sx, sy) = (tx * tx * (3.0 - 2.0 * tx), ty * ty * (3.0 - 2.0 * ty));
    let (ix, iy) = (x0 as i32, y0 as i32);
    let top = hash(ix, iy, seed) * (1.0 - sx) + hash(ix + 1, iy, seed) * sx;
    let bottom = hash(ix, iy + 1, seed) * (1.0 - sx) + hash(ix + 1, iy + 1, seed) * sx;
    top * (1.0 - sy) + bottom * sy
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blur_preserves_flat_and_mean() {
        let flat = vec![0.4f32; 40 * 30];
        assert!(blur(&flat, 40, 30, 3.0).iter().all(|v| (v - 0.4).abs() < 1e-5));
        let ramp: Vec<f32> = (0..40 * 30).map(|i| (i % 40) as f32 / 40.0).collect();
        let b = blur(&ramp, 40, 30, 2.0);
        // Interior of a linear ramp is unchanged by a symmetric blur.
        assert!((b[15 * 40 + 20] - ramp[15 * 40 + 20]).abs() < 1e-4);
    }

    #[test]
    fn flat_image_is_unchanged_by_local_ops() {
        let mut img = Image::from_fn(50, 40, |_, _| [0.5, 0.4, 0.3]);
        let orig = img.clone();
        local_contrast(&mut img, 50.0, 50.0);
        sharpen(&mut img, 80.0, 1.0, 50.0, 0.0, 1.0);
        color_nr(&mut img, 50.0, 1.0);
        for (a, b) in img.pixels.iter().zip(&orig.pixels) {
            assert!(a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-4), "{a:?} vs {b:?}");
        }
    }

    /// Clarity +100 next to a strong edge (dark trunk against a bright
    /// sky, both textured): the texture gains contrast, the edge gets no
    /// rim. With the former Gaussian base, the sky next to the trunk rose
    /// by about 0.1 and the trunk sank by as much.
    #[test]
    fn clarity_draws_no_halo_along_a_strong_edge() {
        let (w, h) = (600, 120);
        let tex = |x: usize, y: usize| 0.02 * (((x / 3 + y / 3) % 2) as f32 * 2.0 - 1.0);
        let scene = Image::from_fn(w, h, |x, y| [if x < 300 { 0.2 } else { 0.8 } + tex(x, y); 3]);
        let mut out = scene.clone();
        local_contrast(&mut out, 0.0, 100.0);
        let mean = |img: &Image, x0: usize, x1: usize| {
            let mut s = 0.0;
            for y in 0..h {
                for x in x0..x1 {
                    s += img.get(x, y)[0];
                }
            }
            s / ((x1 - x0) * h) as f32
        };
        // Bands of 6 px on each side of the edge keep their mean level.
        let rim_dark = mean(&out, 294, 300) - mean(&scene, 294, 300);
        let rim_bright = mean(&out, 300, 306) - mean(&scene, 300, 306);
        assert!(rim_dark.abs() < 0.02 && rim_bright.abs() < 0.02, "{rim_dark} {rim_bright}");
        // Away from the edge the texture is boosted.
        let contrast = |img: &Image| (img.get(150, 60)[0] - img.get(153, 60)[0]).abs();
        assert!(contrast(&out) > 1.3 * contrast(&scene), "{} {}", contrast(&out), contrast(&scene));
    }

    /// A hazy scene (dark and bright patches mixed with a grey veil):
    /// positive Dehaze takes the veil away, negative adds to it; flat
    /// images stay as they are.
    #[test]
    fn dehaze_removes_and_adds_a_veil() {
        let veil = 0.6;
        let clear = |x: usize, y: usize| -> [f32; 3] {
            if (x / 20 + y / 20).is_multiple_of(2) {
                [0.05, 0.1, 0.05]
            } else {
                [0.7, 0.5, 0.3]
            }
        };
        let hazy = Image::from_fn(200, 160, |x, y| clear(x, y).map(|c| c * (1.0 - 0.5) + veil * 0.5));
        let spread = |img: &Image| {
            let (lo, hi) = img.pixels.iter().map(|p| luma(*p)).fold((f32::MAX, f32::MIN), |(a, b), v| (a.min(v), b.max(v)));
            hi - lo
        };
        let mut less = hazy.clone();
        dehaze(&mut less, 60.0);
        let mut more = hazy.clone();
        dehaze(&mut more, -60.0);
        assert!(spread(&less) > 1.3 * spread(&hazy), "{} {}", spread(&less), spread(&hazy));
        assert!(spread(&more) < 0.9 * spread(&hazy), "{} {}", spread(&more), spread(&hazy));
        // The dark patches get darker, i.e. closer to their clear value.
        assert!(luma(less.get(10, 10)) < luma(hazy.get(10, 10)));
        assert_eq!(less.width, hazy.width);
    }

    /// Glow spreads light from a bright spot into the dark around it, more
    /// near it than far away, keeps its colour and never goes past white.
    #[test]
    fn glow_spreads_light_around_bright_areas() {
        let (w, h) = (300, 200);
        let img = Image::from_fn(w, h, |x, y| {
            let d = ((x as f32 - 150.0).powi(2) + (y as f32 - 100.0).powi(2)).sqrt();
            if d < 12.0 { [1.0, 0.8, 0.5] } else { [0.15; 3] }
        });
        let mut out = img.clone();
        glow(&mut out, 100.0);
        let lift = |x: usize, y: usize| luma(out.get(x, y)) - luma(img.get(x, y));
        assert!(lift(170, 100) > 0.02, "near: {}", lift(170, 100));
        assert!(lift(170, 100) > 3.0 * lift(290, 190).max(0.0), "near {} far {}", lift(170, 100), lift(290, 190));
        // Warm light makes a warm glow.
        let p = out.get(170, 100);
        assert!(p[0] > p[2], "{p:?}");
        assert!(out.pixels.iter().all(|p| p.iter().all(|&c| c <= 1.0 + 1e-6)));
        // Nothing bright: nothing changes; Glow 0 is a no-op.
        let mut dark = Image::from_fn(50, 50, |_, _| [0.2; 3]);
        glow(&mut dark, 100.0);
        assert!(dark.pixels.iter().all(|p| (p[0] - 0.2).abs() < 1e-4));
        let mut same = img.clone();
        glow(&mut same, 0.0);
        assert_eq!(same, img);
    }

    #[test]
    fn grain_is_deterministic_and_zero_mean() {
        let mut a = Image::from_fn(200, 200, |_, _| [0.5; 3]);
        let mut b = a.clone();
        grain(&mut a, 50.0, 25.0, 50.0, 7);
        grain(&mut b, 50.0, 25.0, 50.0, 7);
        assert_eq!(a, b);
        let mean = a.pixels.iter().map(|p| p[0]).sum::<f32>() / a.pixels.len() as f32;
        assert!((mean - 0.5).abs() < 0.01, "{mean}");
        assert!(a.pixels.iter().any(|p| (p[0] - 0.5).abs() > 0.01));
    }

    #[test]
    fn vignette_darkens_corners_only() {
        let mut img = Image::from_fn(60, 40, |_, _| [0.5; 3]);
        vignette(&mut img, -60.0, 50.0, 0.0, 50.0);
        assert!(img.get(0, 0)[0] < 0.35);
        assert!((img.get(30, 20)[0] - 0.5).abs() < 1e-3);
    }
}
