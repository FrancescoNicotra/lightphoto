//! The Detail panel: noise reduction and sharpening.
//!
//! **Noise reduction** runs first, on linear data before any tone work, so
//! exposure and curves do not change what counts as noise. The image is
//! taken to a square-root domain, where sensor noise is roughly uniform (a
//! variance-stabilising transform, as darktable's profiled denoise does),
//! split into luma and two chroma planes, and each plane into wavelet scales
//! (à trous, B3 spline). Each coefficient is scaled by a local Wiener gain:
//! the variance around it, minus what noise alone would give, over that
//! variance (Mıhçak et al., 1999). Flat areas are smoothed, texture and
//! edges keep most of their detail, which a fixed threshold cannot do.
//! There are no per-camera noise profiles: the level is
//! measured once per photo, at the highest resolution at hand and in its
//! smoothest areas ([`measure`]), and scaled for reduced previews, so a
//! preview is denoised like the full-size image it stands for.
//!
//! **Sharpening** runs after the tone curves, on Melissa luma. As in Camera
//! Raw, Detail moves between two methods: an unsharp mask with halo
//! suppression at low values and Richardson–Lucy deconvolution at high ones
//! (the split is Adobe's, the maths is ours). Masking keeps it to edges.
//!
//! Radii and scales are given for the full-size photo; `px` is the size of
//! the image being processed relative to it.

use rayon::prelude::*;
use raw::color::{srgb_eotf, srgb_oetf};
use raw::Image;

use crate::edge::{gauss, separable};
use crate::local::luma;

// ---------------------------------------------------------------------------
// Wavelets

/// One à trous smoothing step: the B3 spline kernel with holes of `step`.
fn atrous_smooth(plane: &[f32], w: usize, h: usize, step: usize) -> Vec<f32> {
    let s = step as isize;
    let taps = [(-2 * s, 1.0 / 16.0), (-s, 4.0 / 16.0), (0, 6.0 / 16.0), (s, 4.0 / 16.0), (2 * s, 1.0 / 16.0)];
    separable(plane, w, h, &taps)
}

/// Standard deviation of unit white noise in each à trous scale (2D, B3
/// spline; Starck & Murtagh).
const NOISE_NORM: [f32; 7] = [0.889, 0.200, 0.086, 0.041, 0.020, 0.010, 0.005];

/// Robust noise estimate from wavelet coefficients: median absolute value
/// over 0.6745, on a subsample.
fn mad_sigma(coeffs: &[f32]) -> f32 {
    let stride = (coeffs.len() / 200_000).max(1);
    let mut v: Vec<f32> = coeffs.iter().step_by(stride).map(|c| c.abs()).collect();
    if v.is_empty() {
        return 0.0;
    }
    let mid = v.len() / 2;
    let (_, m, _) = v.select_nth_unstable_by(mid, f32::total_cmp);
    *m / 0.6745
}

/// Local Wiener gains for one wavelet scale: `v` is the local mean of the
/// squared coefficients and `noise_var` what noise alone contributes.
/// From the third scale on, the blur is wide and the result smooth: it is
/// computed on a copy reduced by half the scale's step and interpolated
/// back (most of colour noise reduction's time went into these blurs).
fn wiener(coeffs: &[f32], w: usize, h: usize, step: usize) -> Vec<f32> {
    let sq: Vec<f32> = coeffs.par_iter().map(|c| c * c).collect();
    let sigma = 1.5 * step as f32;
    if step >= 4 {
        let f = step / 2;
        let (small, sw, sh) = crate::edge::downsample(&sq, w, h, f);
        let blurred = gauss(&small, sw, sh, sigma / f as f32);
        return crate::edge::upsample(&blurred, sw, sh, w, h, f);
    }
    gauss(&sq, w, h, sigma)
}

#[inline]
fn gain(v: f32, noise_var: f32) -> f32 {
    ((v - noise_var) / v.max(1e-12)).max(0.0)
}

fn smoothstep(a: f32, b: f32, x: f32) -> f32 {
    let t = ((x - a) / (b - a).max(1e-9)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

// ---------------------------------------------------------------------------
// Noise reduction

/// Lightroom's noise reduction sliders, all 0..100.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Noise {
    pub luminance: f32,
    /// Higher keeps more fine detail (and more fine noise).
    pub luminance_detail: f32,
    /// Higher keeps more large-scale contrast (and more mottling).
    pub luminance_contrast: f32,
    pub color: f32,
    /// Higher protects colour along edges.
    pub color_detail: f32,
    /// Higher removes more low-frequency colour blotches.
    pub color_smoothness: f32,
}

/// Noise standard deviation per full-size pixel, in the square-root domain,
/// for luma and the two colour differences.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct NoiseLevel {
    pub luma: f32,
    pub chroma: [f32; 2],
}

/// Square-root domain planes: luma (R + 2G + B)/4, R − G and B − G.
fn planes(pixels: &[[f32; 3]]) -> [Vec<f32>; 3] {
    let enc: Vec<[f32; 3]> = pixels.par_iter().map(|p| p.map(|v| v.max(0.0).sqrt())).collect();
    [
        enc.par_iter().map(|e| (e[0] + 2.0 * e[1] + e[2]) * 0.25).collect(),
        enc.par_iter().map(|e| e[0] - e[1]).collect(),
        enc.par_iter().map(|e| e[2] - e[1]).collect(),
    ]
}

/// [`planes`] without threads, for small tiles.
fn planes_seq(pixels: &[[f32; 3]]) -> [Vec<f32>; 3] {
    let enc: Vec<[f32; 3]> = pixels.iter().map(|p| p.map(|v| v.max(0.0).sqrt())).collect();
    [
        enc.iter().map(|e| (e[0] + 2.0 * e[1] + e[2]) * 0.25).collect(),
        enc.iter().map(|e| e[0] - e[1]).collect(),
        enc.iter().map(|e| e[2] - e[1]).collect(),
    ]
}

/// The first à trous step (B3 spline) without threads, for small tiles.
fn atrous_smooth_seq(plane: &[f32], w: usize, h: usize) -> Vec<f32> {
    const K: [f32; 5] = [1.0 / 16.0, 4.0 / 16.0, 6.0 / 16.0, 4.0 / 16.0, 1.0 / 16.0];
    let at = |v: isize, n: usize| v.clamp(0, n as isize - 1) as usize;
    let mut rows = vec![0.0f32; w * h];
    for y in 0..h {
        for x in 0..w {
            rows[y * w + x] = (0..5).map(|i| K[i] * plane[y * w + at(x as isize + i as isize - 2, w)]).sum();
        }
    }
    let mut out = vec![0.0f32; w * h];
    for y in 0..h {
        for x in 0..w {
            out[y * w + x] = (0..5).map(|i| K[i] * rows[at(y as isize + i as isize - 2, h) * w + x]).sum();
        }
    }
    out
}

/// Measures the noise of a linear image that is `px` times the full size.
/// Up to 12×12 tiles spread over the image are measured separately (median
/// absolute deviation of the finest wavelet scale) and a low quantile is
/// kept: textured tiles overestimate, smooth ones give the noise floor.
/// Averaging pixels to reduce an image lowers white noise by the same
/// factor, hence the division by `px`.
pub fn measure(img: &Image, px: f32) -> NoiseLevel {
    const TILE: usize = 48;
    let (nx, ny) = ((img.width / TILE).min(12), (img.height / TILE).min(12));
    if nx == 0 || ny == 0 {
        return NoiseLevel::default();
    }
    // Tiles in parallel; inside a tile everything is small and sequential.
    let per_tile: Vec<Option<[f32; 3]>> = (0..nx * ny)
        .into_par_iter()
        .map(|t| {
            let (tx, ty) = (t % nx, t / nx);
            // Tile centres evenly spread, away from the borders.
            let x0 = (img.width - TILE) * (2 * tx + 1) / (2 * nx);
            let y0 = (img.height - TILE) * (2 * ty + 1) / (2 * ny);
            let tile: Vec<[f32; 3]> = (0..TILE).flat_map(|y| (0..TILE).map(move |x| (x, y))).map(|(x, y)| img.get(x0 + x, y0 + y)).collect();
            let p = planes_seq(&tile);
            let mean = p[0].iter().sum::<f32>() / p[0].len() as f32;
            // Black and blown tiles have no honest noise.
            if !(0.05..0.97).contains(&mean) {
                return None;
            }
            Some(std::array::from_fn(|c| {
                let smooth = atrous_smooth_seq(&p[c], TILE, TILE);
                let d: Vec<f32> = p[c].iter().zip(&smooth).map(|(a, b)| a - b).collect();
                mad_sigma(&d) / NOISE_NORM[0]
            }))
        })
        .collect();
    let mut found: [Vec<f32>; 3] = Default::default();
    for t in per_tile.into_iter().flatten() {
        (0..3).for_each(|c| found[c].push(t[c]));
    }
    let quantile = |v: &mut Vec<f32>| {
        if v.is_empty() {
            return 0.0;
        }
        v.sort_by(f32::total_cmp);
        v[v.len() / 10] / px.clamp(1e-3, 1.0)
    };
    let [y, c1, c2] = &mut found;
    NoiseLevel { luma: quantile(y), chroma: [quantile(c1), quantile(c2)] }
}

/// Number of wavelet scales at full size.
const LUMA_SCALES: usize = 5;
const CHROMA_SCALES: usize = 6;

/// Reduces noise in a linear image that is `px` times the full size, given
/// the photo's noise level.
pub fn denoise(img: &mut Image, n: &Noise, px: f32, level: NoiseLevel) {
    if (n.luminance <= 0.0 && n.color <= 0.0) || img.width < 8 || img.height < 8 {
        return;
    }
    let (w, h) = (img.width, img.height);
    // A reduced image has lost its finest scales: its first scale is the
    // full-size scale number `shift`.
    let shift = (1.0 / px.clamp(1.0 / 64.0, 1.0)).log2().round() as usize;

    let [y, c1, c2] = planes(&img.pixels);
    // White noise shrinks with the image.
    let scale = px.clamp(1e-3, 1.0);
    let sigma_y = level.luma * scale;
    let sigma_c = level.chroma.map(|s| s * scale);

    let (c1, c2) = if n.color > 0.0 {
        let scales = CHROMA_SCALES.saturating_sub(shift).max(1);
        let chroma = Chroma { n, sigma_y, sigma_c };
        chroma.pyramid([c1, c2], &y, w, h, shift, scales)
    } else {
        (c1, c2)
    };

    let mut y = y;
    if n.luminance > 0.0 {
        let scales = LUMA_SCALES.saturating_sub(shift).max(1).min(NOISE_NORM.len() - shift.min(NOISE_NORM.len() - 1));
        // Scale by scale, so only a few planes are alive at once.
        let mut y_out = vec![0.0f32; w * h];
        for k in 0..scales {
            let full_scale = k + shift;
            let step = 1usize << k;
            if step * 2 >= w.min(h) || full_scale >= NOISE_NORM.len() {
                break;
            }
            let y_next = atrous_smooth(&y, w, h, step);
            let mut wy: Vec<f32> = y.par_iter().zip(&y_next).map(|(a, b)| a - b).collect();
            // Luminance 50 is the plain Wiener filter; Detail and Contrast
            // scale the noise assumed in the fine and coarse scales.
            let noise_y = sigma_y * NOISE_NORM[full_scale];
            let detail = if full_scale <= 1 { 1.5 - n.luminance_detail / 100.0 } else { 1.0 };
            let contrast = if full_scale >= 2 { 1.0 - 0.7 * n.luminance_contrast / 100.0 } else { 1.0 };
            let noise_var = (n.luminance / 50.0 * detail * contrast * noise_y).powi(2);
            let v = wiener(&wy, w, h, step);
            wy.par_iter_mut().zip(&v).for_each(|(c, v)| *c *= gain(*v, noise_var));
            y_out.par_iter_mut().zip(&wy).for_each(|(o, c)| *o += c);
            y = y_next;
        }
        y.par_iter_mut().zip(&y_out).for_each(|(r, o)| *r += o);
    }

    img.pixels.par_iter_mut().enumerate().for_each(|(i, p)| {
        let (a, b) = (c1[i], c2[i]);
        let g = y[i] - (a + b) * 0.25;
        *p = [g + a, g, g + b].map(|v| {
            let v = v.max(0.0);
            v * v
        });
    });
}

/// Colour noise reduction, as a pyramid: the finest scale is filtered at
/// the resolution at hand, and the smooth remainder is reduced by two,
/// filtered the same way one scale coarser, and only its *change* is
/// interpolated back. Coarse colour noise (the blotches) is smooth, so
/// little is lost, and the cost is about 4/3 of one scale instead of one
/// per scale at full resolution (colour noise reduction, on by default for
/// raw files, used to take most of a preview's time).
struct Chroma<'a> {
    n: &'a Noise,
    /// Noise of luma and of the two colour differences, at the image's
    /// first scale's resolution.
    sigma_y: f32,
    sigma_c: [f32; 2],
}

impl Chroma<'_> {
    /// `c` and luma `y` at size `w`×`h`; its first wavelet scale is the
    /// full-size scale `full_scale`; `scales` scales to do from here.
    fn pyramid(&self, c: [Vec<f32>; 2], y: &[f32], w: usize, h: usize, full_scale: usize, scales: usize) -> (Vec<f32>, Vec<f32>) {
        let [c1, c2] = c;
        if scales == 0 || w.min(h) < 8 || full_scale >= NOISE_NORM.len() {
            return (c1, c2);
        }
        let n = self.n;
        let norm = NOISE_NORM[full_scale];
        let y_next = atrous_smooth(y, w, h, 1);
        let wy: Vec<f32> = y.par_iter().zip(&y_next).map(|(a, b)| a - b).collect();
        let noise_y = self.sigma_y * norm;
        let edge_keep = n.color_detail / 100.0;
        // Colour 25 (the default) is the plain Wiener filter.
        let strength = (n.color / 25.0).powi(2);
        // Coarse scales carry the blotches Smoothness is about.
        let smooth = if full_scale >= 3 { (n.color_smoothness / 50.0).powi(2) } else { 1.0 };

        let mut detail = Vec::with_capacity(2);
        let mut rest = Vec::with_capacity(2);
        for (c, sigma) in [(c1, self.sigma_c[0]), (c2, self.sigma_c[1])] {
            let next = atrous_smooth(&c, w, h, 1);
            let wc: Vec<f32> = c.par_iter().zip(&next).map(|(a, b)| a - b).collect();
            let v = wiener(&wc, w, h, 1);
            let noise_var = strength * smooth * (sigma * norm).powi(2);
            let kept: Vec<f32> = wc
                .par_iter()
                .zip(&v)
                .zip(&wy)
                .map(|((c, v), ly)| {
                    // Where luma has a real edge, colour is allowed to change too.
                    let keep = edge_keep * smoothstep(3.0 * noise_y, 8.0 * noise_y, ly.abs());
                    c * gain(*v, noise_var * (1.0 - keep))
                })
                .collect();
            detail.push(kept);
            rest.push(next);
        }
        let [mut r1, mut r2]: [Vec<f32>; 2] = rest.try_into().expect("two planes");
        if scales > 1 && w.min(h) >= 16 {
            // The coarser scales on a half-size copy of the smooth rest.
            let (h1, sw, sh) = crate::edge::downsample(&r1, w, h, 2);
            let (h2, _, _) = crate::edge::downsample(&r2, w, h, 2);
            let (hy, _, _) = crate::edge::downsample(&y_next, w, h, 2);
            let (d1, d2) = self.pyramid([h1.clone(), h2.clone()], &hy, sw, sh, full_scale + 1, scales - 1);
            for (r, (done, before)) in [(&mut r1, (d1, h1)), (&mut r2, (d2, h2))] {
                let change: Vec<f32> = done.iter().zip(&before).map(|(a, b)| a - b).collect();
                let up = crate::edge::upsample(&change, sw, sh, w, h, 2);
                r.par_iter_mut().zip(&up).for_each(|(v, u)| *v += u);
            }
        }
        let [d1, d2]: [Vec<f32>; 2] = detail.try_into().expect("two planes");
        r1.par_iter_mut().zip(&d1).for_each(|(v, d)| *v += d);
        r2.par_iter_mut().zip(&d2).for_each(|(v, d)| *v += d);
        (r1, r2)
    }
}

// ---------------------------------------------------------------------------
// Sharpening

/// Lightroom's sharpening sliders.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sharpen {
    /// 0..150.
    pub amount: f32,
    /// 0.5..3 px at full size.
    pub radius: f32,
    /// 0..100: halo suppression below 25–50, deconvolution toward 100.
    pub detail: f32,
    /// 0..100: 0 sharpens everything, high values only the edges.
    pub masking: f32,
}

const RL_ITERATIONS: usize = 6;
/// How much of the deconvolved difference Amount 100 applies.
const RL_GAIN: f32 = 1.5;

/// Where sharpening applies (1) and where it is held back (0), for an image
/// in Melissa encoding: the picture Lightroom shows with Alt on Masking.
pub fn sharpen_mask(img: &Image, masking: f32, px: f32) -> Vec<f32> {
    let y: Vec<f32> = img.pixels.par_iter().map(|p| luma(*p)).collect();
    edge_mask(&y, img.width, img.height, masking, px)
}

fn edge_mask(y: &[f32], w: usize, h: usize, masking: f32, px: f32) -> Vec<f32> {
    if masking <= 0.0 {
        return vec![1.0; w * h];
    }
    let smooth = gauss(y, w, h, (1.2 * px).max(0.6));
    let m = masking / 100.0;
    // Gradient per full-size pixel that starts to count as an edge.
    let threshold = m * m * 0.03 / px.max(1e-3);
    (0..w * h)
        .into_par_iter()
        .map(|i| {
            let (x, yy) = (i % w, i / w);
            let gx = smooth[yy * w + (x + 1).min(w - 1)] - smooth[yy * w + x.saturating_sub(1)];
            let gy = smooth[(yy + 1).min(h - 1) * w + x] - smooth[yy.saturating_sub(1) * w + x];
            smoothstep(threshold, threshold * 2.0 + 0.002, gx.hypot(gy) * 0.5)
        })
        .collect()
}

/// Sharpens an image in Melissa encoding.
pub fn sharpen(img: &mut Image, s: &Sharpen, px: f32) {
    let sigma = s.radius * px;
    if s.amount <= 0.0 || sigma < 0.25 || img.width < 4 || img.height < 4 {
        return;
    }
    let (w, h) = (img.width, img.height);
    let y: Vec<f32> = img.pixels.par_iter().map(|p| luma(*p)).collect();
    let k = s.amount / 100.0;
    let deconv = ((s.detail - 25.0) / 75.0).clamp(0.0, 1.0);

    // Unsharp mask; low Detail limits how far a pixel may move, which is
    // what keeps halos off strong edges.
    let base = gauss(&y, w, h, sigma);
    let suppress = (1.0 - s.detail / 50.0).clamp(0.0, 1.0);
    let limit = 0.25 + (0.03 - 0.25) * suppress;
    let mut delta: Vec<f32> = y.par_iter().zip(&base).map(|(a, b)| (1.0 - deconv) * k * 1.6 * limit * ((a - b) / limit).tanh()).collect();

    if deconv > 0.0 {
        // Richardson–Lucy on linear luminance, Gaussian point spread.
        let lin: Vec<f32> = y.par_iter().map(|v| srgb_eotf(v.clamp(0.0, 1.0))).collect();
        let psf = sigma;
        let mut est = lin.clone();
        for _ in 0..RL_ITERATIONS {
            let blurred = gauss(&est, w, h, psf);
            let ratio: Vec<f32> = lin.par_iter().zip(&blurred).map(|(a, b)| a / (b + 1e-4)).collect();
            let corr = gauss(&ratio, w, h, psf);
            est.par_iter_mut().zip(&corr).for_each(|(e, c)| *e *= c);
        }
        delta.par_iter_mut().zip(&est).zip(&y).for_each(|((d, e), y)| *d += deconv * k * RL_GAIN * (srgb_oetf(e.clamp(0.0, 1.0)) - y));
    }

    let mask = edge_mask(&y, w, h, s.masking, px);
    img.pixels.par_iter_mut().zip(&delta).zip(&mask).for_each(|((p, d), m)| *p = p.map(|c| c + d * m));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic noise in −1..1 with a roughly triangular distribution.
    fn noise(i: usize, seed: u32) -> f32 {
        let h = |k: u32| {
            let mut x = (i as u32).wrapping_mul(0x9E37_79B9) ^ k.wrapping_mul(0x85EB_CA6B) ^ seed;
            x ^= x >> 15;
            x = x.wrapping_mul(0x2C1B_3C6D);
            x ^= x >> 12;
            (x & 0xFFFF) as f32 / 65535.0
        };
        h(1) + h(2) - 1.0
    }

    fn std_dev(v: impl Iterator<Item = f32>) -> f32 {
        let v: Vec<f32> = v.collect();
        let m = v.iter().sum::<f32>() / v.len() as f32;
        (v.iter().map(|x| (x - m).powi(2)).sum::<f32>() / v.len() as f32).sqrt()
    }

    const OFF: Noise = Noise { luminance: 0.0, luminance_detail: 50.0, luminance_contrast: 0.0, color: 0.0, color_detail: 50.0, color_smoothness: 50.0 };

    #[test]
    fn gaussian_has_the_requested_sigma() {
        for sigma in [0.5f32, 1.0, 2.0] {
            let (w, h) = (41, 41);
            let mut p = vec![0.0f32; w * h];
            p[20 * w + 20] = 1.0;
            let g = gauss(&p, w, h, sigma);
            assert!((g.iter().sum::<f32>() - 1.0).abs() < 1e-4);
            let var: f32 = (0..w).map(|x| (x as f32 - 20.0).powi(2) * (0..h).map(|y| g[y * w + x]).sum::<f32>()).sum();
            // The sampled kernel is a little wider than the continuous one at 0.5 px.
            assert!((var.sqrt() - sigma).abs() < 0.08, "{sigma}: {}", var.sqrt());
        }
    }

    #[test]
    fn wavelet_scales_add_back_to_the_image() {
        let (w, h) = (64, 48);
        let img: Vec<f32> = (0..w * h).map(|i| ((i % w) as f32 * 0.3).sin() + noise(i, 1) * 0.2).collect();
        let mut c = img.clone();
        let mut sum = vec![0.0f32; w * h];
        for k in 0..4 {
            let next = atrous_smooth(&c, w, h, 1 << k);
            sum.iter_mut().zip(&c).zip(&next).for_each(|((s, a), b)| *s += a - b);
            c = next;
        }
        assert!(sum.iter().zip(&c).zip(&img).all(|((s, r), o)| (s + r - o).abs() < 1e-5));
    }

    #[test]
    fn measures_white_noise_and_ignores_texture() {
        let (w, h) = (256, 256);
        let sigma = 0.02;
        // noise() has standard deviation 1/√6; squaring undoes the square root.
        let grey = |i: usize| (0.5 + noise(i, 3) * sigma * 6f32.sqrt()).powi(2);
        let flat = Image::from_fn(w, h, |x, y| [grey(y * w + x); 3]);
        let level = measure(&flat, 1.0);
        assert!((level.luma - sigma).abs() < sigma * 0.2, "{level:?}");
        assert!(level.chroma[0] < sigma * 0.1);
        // Half the frame covered in strong texture: the estimate holds.
        let mixed = Image::from_fn(w, h, |x, y| {
            let t = if x < w / 2 { 0.15 * ((x * 7 + y * 13) % 5) as f32 / 5.0 } else { 0.0 };
            [grey(y * w + x) + t; 3]
        });
        let with_texture = measure(&mixed, 1.0);
        assert!((with_texture.luma - sigma).abs() < sigma * 0.3, "{with_texture:?}");
        // A half-size copy reports the same full-size level.
        let half = measure(&flat.downscale(128), 0.5);
        assert!((half.luma - sigma).abs() < sigma * 0.3, "{half:?}");
    }

    /// A reduced preview cannot match full-size denoising exactly: its noise
    /// is already averaged out, so faint detail survives there that full
    /// size smooths away (hence "judge Detail at 100%"). It must still move
    /// toward the full-size result rather than away from it.
    #[test]
    fn previews_move_toward_the_full_size_result() {
        let (w, h) = (512, 384);
        let img = Image::from_fn(w, h, |x, y| {
            let base = 0.2 + 0.3 * (x as f32 / w as f32) + 0.05 * ((x / 16 + y / 16) % 2) as f32;
            [(base.sqrt() + noise(y * w + x, 4) * 0.03).powi(2); 3]
        });
        let n = Noise { luminance: 60.0, color: 50.0, ..OFF };
        let level = measure(&img, 1.0);
        let mut full = img.clone();
        denoise(&mut full, &n, 1.0, level);
        let reference = full.downscale(128);
        let untouched = img.downscale(128);
        let mut preview = untouched.clone();
        denoise(&mut preview, &n, 0.25, level);
        let dist = |a: &Image, b: &Image| a.pixels.iter().zip(&b.pixels).map(|(p, q)| (p[1] - q[1]).abs()).sum::<f32>() / a.pixels.len() as f32;
        assert!(dist(&preview, &reference) < dist(&untouched, &reference), "{} vs {}", dist(&preview, &reference), dist(&untouched, &reference));
    }

    #[test]
    fn off_is_identity() {
        let mut img = Image::from_fn(40, 30, |x, y| [x as f32 / 40.0, y as f32 / 30.0, 0.3]);
        let orig = img.clone();
        denoise(&mut img, &OFF, 1.0, NoiseLevel::default());
        assert_eq!(img, orig);
        sharpen(&mut img, &Sharpen { amount: 0.0, radius: 1.0, detail: 25.0, masking: 0.0 }, 1.0);
        assert_eq!(img, orig);
    }

    /// A grey field with a vertical step, plus noise that is uniform in the
    /// square-root domain, as sensor noise roughly is.
    fn noisy_step(w: usize, h: usize, amp: f32, chroma: bool) -> (Image, Image) {
        let clean = Image::from_fn(w, h, |x, _| if x < w / 2 { [0.10; 3] } else { [0.40; 3] });
        let mut noisy = clean.clone();
        let add = |v: f32, n: f32| (v.sqrt() + n * amp).powi(2);
        for (i, p) in noisy.pixels.iter_mut().enumerate() {
            if chroma {
                *p = [add(p[0], noise(i, 11)), p[1], add(p[2], noise(i, 12))];
            } else {
                let n = noise(i, 7);
                *p = p.map(|v| add(v, n));
            }
        }
        (clean, noisy)
    }

    #[test]
    fn luminance_denoise_removes_noise_and_keeps_edges() {
        let (w, h) = (160, 120);
        let (clean, noisy) = noisy_step(w, h, 0.03, false);
        let mut out = noisy.clone();
        denoise(&mut out, &Noise { luminance: 60.0, ..OFF }, 1.0, measure(&noisy, 1.0));
        let flat = |img: &Image| std_dev((10..60).flat_map(|y| (10..60).map(move |x| (x, y))).map(|(x, y)| img.get(x, y)[1]));
        assert!(flat(&out) < flat(&noisy) * 0.4, "{} -> {}", flat(&noisy), flat(&out));
        // The step keeps its height and stays sharp.
        let row = h / 2;
        let step = out.get(w / 2 + 3, row)[1] - out.get(w / 2 - 4, row)[1];
        assert!((step - 0.30).abs() < 0.03, "{step}");
        let err = |img: &Image| img.pixels.iter().zip(&clean.pixels).map(|(a, b)| (a[1] - b[1]).powi(2)).sum::<f32>();
        assert!(err(&out) < err(&noisy) * 0.35);
    }

    #[test]
    fn more_detail_keeps_more_fine_structure() {
        let (w, h) = (128, 128);
        let img = Image::from_fn(w, h, |x, y| {
            let i = y * w + x;
            [0.25 + 0.03 * ((x + y) % 2) as f32 + noise(i, 5) * 0.02; 3]
        });
        let fine = |detail: f32| {
            let mut o = img.clone();
            denoise(&mut o, &Noise { luminance: 50.0, luminance_detail: detail, ..OFF }, 1.0, NoiseLevel { luma: 0.02, chroma: [0.0; 2] });
            std_dev(o.pixels.iter().map(|p| p[1]))
        };
        assert!(fine(100.0) > fine(0.0) * 1.2, "{} vs {}", fine(100.0), fine(0.0));
    }

    #[test]
    fn colour_denoise_removes_chroma_noise_only() {
        let (w, h) = (160, 120);
        let (_, noisy) = noisy_step(w, h, 0.03, true);
        let mut out = noisy.clone();
        denoise(&mut out, &Noise { color: 50.0, ..OFF }, 1.0, measure(&noisy, 1.0));
        let chroma = |img: &Image| std_dev((10..60).flat_map(|y| (10..60).map(move |x| (x, y))).map(|(x, y)| img.get(x, y)[0] - img.get(x, y)[1]));
        assert!(chroma(&out) < chroma(&noisy) * 0.3, "{} -> {}", chroma(&noisy), chroma(&out));
        let luma_of = |p: [f32; 3]| (p[0].sqrt() + 2.0 * p[1].sqrt() + p[2].sqrt()) * 0.25;
        let moved = out.pixels.iter().zip(&noisy.pixels).map(|(a, b)| (luma_of(*a) - luma_of(*b)).abs()).fold(0.0, f32::max);
        assert!(moved < 1e-4, "{moved}");
    }

    #[test]
    fn colour_detail_protects_colour_along_edges() {
        let (w, h) = (120, 96);
        // A faint tint starts exactly where the lightness changes. Strong
        // colour edges survive on their own; this one is at noise level.
        let img = Image::from_fn(w, h, |x, y| {
            let i = y * w + x;
            let base: [f32; 3] = if x < w / 2 { [0.20, 0.20, 0.20] } else { [0.43, 0.40, 0.40] };
            [(base[0].sqrt() + noise(i, 21) * 0.03).powi(2), base[1], (base[2].sqrt() + noise(i, 22) * 0.03).powi(2)]
        });
        let level = measure(&img, 1.0);
        let tint_at_edge = |detail: f32| {
            let mut o = img.clone();
            denoise(&mut o, &Noise { color: 100.0, color_detail: detail, ..OFF }, 1.0, level);
            // Red minus green just right of the edge; 0.03 if nothing bled.
            (0..h).map(|y| o.get(w / 2, y)[0] - o.get(w / 2, y)[1]).sum::<f32>() / h as f32
        };
        assert!(tint_at_edge(100.0) > tint_at_edge(0.0) + 0.002, "{} vs {}", tint_at_edge(100.0), tint_at_edge(0.0));
    }

    fn soft_edge(w: usize, h: usize) -> Image {
        let mut img = Image::from_fn(w, h, |x, _| if x < w / 2 { [0.3; 3] } else { [0.6; 3] });
        let y: Vec<f32> = img.pixels.iter().map(|p| p[1]).collect();
        let b = gauss(&y, w, h, 1.2);
        img.pixels.iter_mut().zip(b).for_each(|(p, v)| *p = [v; 3]);
        img
    }

    fn edge_slope(img: &Image) -> f32 {
        let (w, row) = (img.width, img.height / 2);
        img.get(w / 2, row)[1] - img.get(w / 2 - 1, row)[1]
    }

    fn overshoot(img: &Image) -> f32 {
        let row = img.height / 2;
        (0..img.width).map(|x| img.get(x, row)[1]).fold(0.0, f32::max) - 0.6
    }

    #[test]
    fn sharpening_steepens_edges_and_detail_controls_halos() {
        let img = soft_edge(64, 32);
        let run = |detail: f32| {
            let mut o = img.clone();
            sharpen(&mut o, &Sharpen { amount: 100.0, radius: 1.0, detail, masking: 0.0 }, 1.0);
            o
        };
        let (low, mid, high) = (run(0.0), run(25.0), run(100.0));
        for o in [&low, &mid, &high] {
            assert!(edge_slope(o) > edge_slope(&img) * 1.15, "{} vs {}", edge_slope(o), edge_slope(&img));
        }
        // Halo suppression at Detail 0, the strongest edge at 100.
        assert!(overshoot(&low) < overshoot(&mid), "{} vs {}", overshoot(&low), overshoot(&mid));
        assert!(edge_slope(&high) > edge_slope(&mid));
        // Flat areas are untouched.
        assert!((high.get(5, 5)[1] - 0.3).abs() < 1e-3);
    }

    #[test]
    fn radius_changes_the_result_below_one_pixel() {
        let img = soft_edge(64, 32);
        let run = |radius: f32| {
            let mut o = img.clone();
            sharpen(&mut o, &Sharpen { amount: 100.0, radius, detail: 25.0, masking: 0.0 }, 1.0);
            edge_slope(&o)
        };
        assert!((run(0.5) - run(1.5)).abs() > 0.005, "{} vs {}", run(0.5), run(1.5));
    }

    #[test]
    fn masking_spares_noise_and_keeps_edges() {
        let (w, h) = (96, 64);
        let mut img = soft_edge(w, h);
        for (i, p) in img.pixels.iter_mut().enumerate() {
            let n = noise(i, 9) * 0.004;
            *p = p.map(|v| v + n);
        }
        let s = Sharpen { amount: 120.0, radius: 1.0, detail: 25.0, masking: 80.0 };
        let mask = sharpen_mask(&img, s.masking, 1.0);
        assert!(mask[10 * w + 10] < 0.05, "flat {}", mask[10 * w + 10]);
        assert!(mask[(h / 2) * w + w / 2] > 0.9, "edge {}", mask[(h / 2) * w + w / 2]);
        assert!(sharpen_mask(&img, 0.0, 1.0).iter().all(|m| *m == 1.0));

        let mut masked = img.clone();
        sharpen(&mut masked, &s, 1.0);
        let mut plain = img.clone();
        sharpen(&mut plain, &Sharpen { masking: 0.0, ..s }, 1.0);
        let flat = |o: &Image| std_dev((4..24).flat_map(|y| (4..24).map(move |x| (x, y))).map(|(x, y)| o.get(x, y)[1]));
        assert!(flat(&masked) < flat(&plain) * 0.8, "{} vs {}", flat(&masked), flat(&plain));
        assert!(edge_slope(&masked) > edge_slope(&img) * 1.15);
    }
}
