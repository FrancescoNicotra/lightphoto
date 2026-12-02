//! Building blocks of the spatial filters: box and Gaussian blurs (exact
//! for small radii), separable convolution, the
//! edge-aware **guided filter** (He, Sun and Tang, 2010; the fast version
//! of 2015 computes its coefficients at a lower resolution), a min filter
//! and resampling of single planes.
//!
//! A guided filter of a plane by itself is a local linear fit
//! `q = a·I + b` over windows of radius `r`, with `a = σ²/(σ² + ε)`: where
//! the plane varies much more than `ε` (an edge) `a ≈ 1` and the output
//! follows it, where it varies less (texture, noise) `a ≈ 0` and the output
//! is the local mean. Used as the *base* of a base/detail split, it keeps
//! strong edges in the base, so changing the base or the detail does not
//! draw halos along them.

use rayon::prelude::*;

/// Approximate Gaussian blur of one plane: three box blurs per axis.
pub fn blur(plane: &[f32], w: usize, h: usize, sigma: f32) -> Vec<f32> {
    if sigma < 0.3 || w == 0 || h == 0 {
        return plane.to_vec();
    }
    // Box width giving the requested sigma after three passes.
    let r = (((12.0 * sigma * sigma / 3.0 + 1.0).sqrt() - 1.0) / 2.0).round().max(1.0) as usize;
    let mut a = plane.to_vec();
    let mut tmp = vec![0.0f32; w * h];
    for _ in 0..3 {
        box_pass(&mut a, &mut tmp, w, h, r);
    }
    a
}

/// Gaussian blur with the requested sigma. Small sigmas use the exact
/// kernel (three box blurs cannot go below about 1.4 px); large ones the
/// faster box approximation, [`blur`].
pub fn gauss(plane: &[f32], w: usize, h: usize, sigma: f32) -> Vec<f32> {
    if sigma < 0.2 || w == 0 || h == 0 {
        return plane.to_vec();
    }
    if sigma > 2.5 {
        return blur(plane, w, h, sigma);
    }
    let r = (3.0 * sigma).ceil() as isize;
    let mut kernel: Vec<f32> = (-r..=r).map(|i| (-(i * i) as f32 / (2.0 * sigma * sigma)).exp()).collect();
    let sum: f32 = kernel.iter().sum();
    kernel.iter_mut().for_each(|k| *k /= sum);
    let taps: Vec<(isize, f32)> = (-r..=r).zip(kernel).collect();
    separable(plane, w, h, &taps)
}

/// Convolves rows and columns with the same taps (offset, weight); edges clamp.
pub fn separable(plane: &[f32], w: usize, h: usize, taps: &[(isize, f32)]) -> Vec<f32> {
    let mut a = vec![0.0f32; w * h];
    let mut t = vec![0.0f32; w * h];
    conv_rows(plane, &mut a, w, taps);
    transpose(&a, &mut t, w, h);
    conv_rows(&t, &mut a, h, taps);
    transpose(&a, &mut t, h, w);
    t
}

fn conv_rows(src: &[f32], dst: &mut [f32], w: usize, taps: &[(isize, f32)]) {
    let reach = taps.iter().map(|t| t.0.unsigned_abs()).max().unwrap_or(0);
    dst.par_chunks_mut(w).zip(src.par_chunks(w)).for_each(|(out, row)| {
        for (x, o) in out.iter_mut().enumerate() {
            *o = if x >= reach && x + reach < w {
                taps.iter().map(|&(d, k)| row[(x as isize + d) as usize] * k).sum()
            } else {
                taps.iter().map(|&(d, k)| row[(x as isize + d).clamp(0, w as isize - 1) as usize] * k).sum()
            };
        }
    });
}

/// Mean over the (2r+1)² window around each pixel, edges clamped.
pub fn box_mean(plane: &[f32], w: usize, h: usize, r: usize) -> Vec<f32> {
    let mut a = plane.to_vec();
    if r == 0 || w == 0 || h == 0 {
        return a;
    }
    let mut tmp = vec![0.0f32; w * h];
    box_pass(&mut a, &mut tmp, w, h, r);
    a
}

/// One box blur along both axes, in place in `a`.
fn box_pass(a: &mut [f32], tmp: &mut [f32], w: usize, h: usize, r: usize) {
    box_rows(a, tmp, w, r);
    transpose(tmp, a, w, h);
    box_rows(a, tmp, h, r);
    transpose(tmp, a, h, w);
}

/// Running-sum box filter of radius `r` along rows of width `w`; edges clamp.
fn box_rows(src: &[f32], dst: &mut [f32], w: usize, r: usize) {
    let norm = 1.0 / (2 * r + 1) as f32;
    dst.par_chunks_mut(w).zip(src.par_chunks(w)).for_each(|(out, row)| {
        let at = |i: isize| row[i.clamp(0, w as isize - 1) as usize];
        // f64 sums: long rows of large values drift in f32.
        let mut sum: f64 = (-(r as isize)..=r as isize).map(|i| at(i) as f64).sum();
        for (x, o) in out.iter_mut().enumerate() {
            *o = (sum * norm as f64) as f32;
            let x = x as isize;
            sum += (at(x + r as isize + 1) - at(x - r as isize)) as f64;
        }
    });
}

fn transpose(src: &[f32], dst: &mut [f32], w: usize, h: usize) {
    dst.par_chunks_mut(h).enumerate().for_each(|(x, col)| {
        for (y, v) in col.iter_mut().enumerate() {
            *v = src[y * w + x];
        }
    });
}

/// Guided filter of `src` with guide `guide` (both `w`×`h`), window radius
/// `r` pixels, regularisation `eps` (in squared units of the guide).
pub fn guided(guide: &[f32], src: &[f32], w: usize, h: usize, r: usize, eps: f32) -> Vec<f32> {
    let (a, b) = coefficients(guide, src, w, h, r, eps);
    guide.par_iter().zip(a.par_iter().zip(&b)).map(|(&i, (&a, &b))| a * i + b).collect()
}

/// The averaged linear coefficients (a, b) of the guided filter.
fn coefficients(guide: &[f32], src: &[f32], w: usize, h: usize, r: usize, eps: f32) -> (Vec<f32>, Vec<f32>) {
    let mean_i = box_mean(guide, w, h, r);
    let mean_p = box_mean(src, w, h, r);
    let ii: Vec<f32> = guide.par_iter().map(|v| v * v).collect();
    let ip: Vec<f32> = guide.par_iter().zip(src).map(|(i, p)| i * p).collect();
    let corr_ii = box_mean(&ii, w, h, r);
    let corr_ip = box_mean(&ip, w, h, r);
    let (a, b): (Vec<f32>, Vec<f32>) = (0..w * h)
        .into_par_iter()
        .map(|k| {
            let var = (corr_ii[k] - mean_i[k] * mean_i[k]).max(0.0);
            let cov = corr_ip[k] - mean_i[k] * mean_p[k];
            let a = cov / (var + eps);
            (a, mean_p[k] - a * mean_i[k])
        })
        .unzip();
    (box_mean(&a, w, h, r), box_mean(&b, w, h, r))
}

/// Fast guided filter of a plane by itself: the coefficients are computed
/// on a copy reduced `step` times and interpolated back, so the cost hardly
/// depends on the radius. `r` is in full-resolution pixels.
pub fn guided_self_fast(plane: &[f32], w: usize, h: usize, r: usize, eps: f32, step: usize) -> Vec<f32> {
    let step = step.clamp(1, r.max(1));
    if step == 1 {
        return guided(plane, plane, w, h, r, eps);
    }
    let (small, sw, sh) = downsample(plane, w, h, step);
    let rs = (r / step).max(1);
    let (a, b) = coefficients(&small, &small, sw, sh, rs, eps);
    let (a, b) = (upsample(&a, sw, sh, w, h, step), upsample(&b, sw, sh, w, h, step));
    plane.par_iter().zip(a.par_iter().zip(&b)).map(|(&i, (&a, &b))| a * i + b).collect()
}

/// Mean of each `step`×`step` cell (partial cells at the edges).
pub fn downsample(plane: &[f32], w: usize, h: usize, step: usize) -> (Vec<f32>, usize, usize) {
    let (sw, sh) = (w.div_ceil(step), h.div_ceil(step));
    let out = (0..sw * sh)
        .into_par_iter()
        .map(|i| {
            let (cx, cy) = (i % sw * step, i / sw * step);
            let (mut sum, mut n) = (0.0f32, 0u32);
            for y in cy..(cy + step).min(h) {
                for x in cx..(cx + step).min(w) {
                    sum += plane[y * w + x];
                    n += 1;
                }
            }
            sum / n as f32
        })
        .collect();
    (out, sw, sh)
}

/// Bilinear interpolation of a [`downsample`]d plane back to `w`×`h`.
pub fn upsample(small: &[f32], sw: usize, sh: usize, w: usize, h: usize, step: usize) -> Vec<f32> {
    let coord = |v: usize, n: usize| -> (usize, usize, f32) {
        let g = ((v as f32 + 0.5) / step as f32 - 0.5).clamp(0.0, (n - 1) as f32);
        let i = g as usize;
        (i, (i + 1).min(n - 1), g - i as f32)
    };
    let mut out = vec![0.0f32; w * h];
    out.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        let (y0, y1, fy) = coord(y, sh);
        for (x, o) in row.iter_mut().enumerate() {
            let (x0, x1, fx) = coord(x, sw);
            let top = small[y0 * sw + x0] * (1.0 - fx) + small[y0 * sw + x1] * fx;
            let bottom = small[y1 * sw + x0] * (1.0 - fx) + small[y1 * sw + x1] * fx;
            *o = top * (1.0 - fy) + bottom * fy;
        }
    });
    out
}

/// Minimum over the (2r+1)² window (separable, monotonic queue: O(1) per
/// pixel whatever the radius).
pub fn min_filter(plane: &[f32], w: usize, h: usize, r: usize) -> Vec<f32> {
    if r == 0 || w == 0 || h == 0 {
        return plane.to_vec();
    }
    let rows = |src: &[f32], dst: &mut [f32], w: usize| {
        dst.par_chunks_mut(w).zip(src.par_chunks(w)).for_each(|(out, row)| {
            let mut q: std::collections::VecDeque<usize> = std::collections::VecDeque::new();
            let mut next = 0usize;
            for (x, o) in out.iter_mut().enumerate() {
                while next < w && next <= x + r {
                    while q.back().is_some_and(|&j| row[j] >= row[next]) {
                        q.pop_back();
                    }
                    q.push_back(next);
                    next += 1;
                }
                while q.front().is_some_and(|&j| j + r < x) {
                    q.pop_front();
                }
                *o = row[*q.front().expect("window is never empty")];
            }
        });
    };
    let mut a = vec![0.0f32; w * h];
    let mut b = vec![0.0f32; w * h];
    rows(plane, &mut a, w);
    transpose(&a, &mut b, w, h);
    rows(&b, &mut a, h);
    transpose(&a, &mut b, h, w);
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flat_planes_stay_flat() {
        let (w, h) = (37, 23);
        let p = vec![0.42f32; w * h];
        for out in [blur(&p, w, h, 3.0), box_mean(&p, w, h, 4), guided(&p, &p, w, h, 5, 0.01), guided_self_fast(&p, w, h, 8, 0.01, 4)] {
            assert!(out.iter().all(|v| (v - 0.42).abs() < 1e-5));
        }
    }

    /// A noisy step: the guided filter smooths the noise on either side but
    /// keeps the step sharp; a blur of the same radius spreads it.
    #[test]
    fn guided_filter_keeps_edges_and_removes_texture() {
        let (w, h) = (120, 40);
        let noise = |x: usize, y: usize| ((x * 7919 + y * 104_729) % 97) as f32 / 97.0 - 0.5;
        let p: Vec<f32> = (0..w * h).map(|i| if i % w < 60 { 0.2 } else { 0.8 } + 0.02 * noise(i % w, i / w)).collect();
        for q in [guided(&p, &p, w, h, 8, 0.01), guided_self_fast(&p, w, h, 8, 0.01, 4)] {
            let row = |x: usize| (0..h).map(|y| q[y * w + x]).sum::<f32>() / h as f32;
            // Next to the step each side keeps its level.
            assert!((row(57) - 0.2).abs() < 0.03 && (row(62) - 0.8).abs() < 0.03, "{} {}", row(57), row(62));
            // Far from it the texture is gone.
            let far: Vec<f32> = (0..h).map(|y| q[y * w + 20]).collect();
            let spread = far.iter().fold(0.0f32, |m, v| m.max((v - 0.2).abs()));
            assert!(spread < 0.006, "{spread}");
        }
        let b = blur(&p, w, h, 8.0);
        assert!(b[20 * w + 57] > 0.3, "a blur spreads the step");
    }

    #[test]
    fn min_filter_matches_brute_force() {
        let (w, h, r) = (31, 17, 3);
        let p: Vec<f32> = (0..w * h).map(|i| ((i * 37) % 101) as f32).collect();
        let fast = min_filter(&p, w, h, r);
        for y in 0..h {
            for x in 0..w {
                let mut m = f32::MAX;
                for yy in y.saturating_sub(r)..(y + r + 1).min(h) {
                    for xx in x.saturating_sub(r)..(x + r + 1).min(w) {
                        m = m.min(p[yy * w + xx]);
                    }
                }
                assert_eq!(fast[y * w + x], m, "({x}, {y})");
            }
        }
    }

    #[test]
    fn downsample_and_upsample_keep_smooth_planes() {
        let (w, h) = (64, 48);
        let p: Vec<f32> = (0..w * h).map(|i| (i % w) as f32 * 0.01 + (i / w) as f32 * 0.02).collect();
        let (s, sw, sh) = downsample(&p, w, h, 4);
        let back = upsample(&s, sw, sh, w, h, 4);
        // Linear ramps come back exactly away from the borders.
        for y in 4..h - 4 {
            for x in 4..w - 4 {
                assert!((back[y * w + x] - p[y * w + x]).abs() < 1e-4);
            }
        }
    }
}
