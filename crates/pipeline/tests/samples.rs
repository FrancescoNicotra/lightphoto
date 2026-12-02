//! The "Dreamy days in spring" preset on the GX80 sample (see the
//! `test-samples` crate: the full files in samples/pixls when present, else
//! the versioned crops in samples/ci).
//!
//! - P1010041.RW2: the RAW, from raw.pixls.us (CC0);
//! - P1010041-camera.jpg: its embedded camera JPEG (`lumen-cli preview`);
//! - P1010041-camera-lightroom-dreamy.jpg: that JPEG with the preset applied
//!   in Lightroom 12 for iOS, exported as sRGB JPEG at full size.

use pipeline::{Pipeline, RenderOptions, SourceKind};
use raw::{DecodeOptions, Image, Photo};
use test_samples::{require, Set};
use xmp::{DevelopSettings, Preset};

const PRESET: &str = "Dreamy days in spring.xmp";

/// Mean and standard deviation of luma, and mean blue − red, on sRGB values.
fn stats(img: &Image) -> (f64, f64, f64) {
    let m = raw::color::to_f32(&raw::color::prophoto_to_srgb());
    let px: Vec<[f32; 3]> = img.pixels.iter().map(|p| raw::color::apply(&m, *p).map(|v| raw::color::srgb_oetf(v.clamp(0.0, 1.0)))).collect();
    let n = px.len() as f64;
    let luma: Vec<f64> = px.iter().map(|p| 0.2126 * p[0] as f64 + 0.7152 * p[1] as f64 + 0.0722 * p[2] as f64).collect();
    let mean = luma.iter().sum::<f64>() / n;
    let sd = (luma.iter().map(|l| (l - mean).powi(2)).sum::<f64>() / n).sqrt();
    let cool = px.iter().map(|p| (p[2] - p[0]) as f64).sum::<f64>() / n;
    (mean, sd, cool)
}

#[test]
fn dreamy_preset_is_brighter_and_warmer() {
    let sample = test_samples::gx80();
    let preset = Preset::load(require(PRESET)).unwrap();
    let photo = Photo::load(&sample.raw, &DecodeOptions { half_size: true, ..Default::default() }).unwrap();
    let opts = RenderOptions { max_size: Some(800), ..Default::default() };

    let plain = Pipeline::new(&DevelopSettings::default(), SourceKind::Raw).render(&photo, &opts);
    let dreamy_pipeline = Pipeline::new(&preset.settings, SourceKind::Raw);
    let dreamy = dreamy_pipeline.render(&photo, &opts);
    let size = match sample.set {
        Set::Full => (800, 601),
        Set::Ci => (512, 384), // half size, smaller than 800
    };
    assert_eq!((dreamy.width, dreamy.height), size);
    assert!(dreamy.pixels.iter().flatten().all(|v| (0.0..=1.0).contains(v)));

    let (l0, sd0, cool0) = stats(&plain);
    let (l1, sd1, cool1) = stats(&dreamy);
    eprintln!("plain L {l0:.3} sd {sd0:.3} b-r {cool0:+.3}; dreamy L {l1:.3} sd {sd1:.3} b-r {cool1:+.3}");
    // Shadows +50 and the master curve lift the midtones.
    assert!(l1 > l0, "brightness {l0} -> {l1}");
    // 5600 K custom white balance vs ~4900 K as shot, plus a yellow midtone grade.
    assert!(cool1 < cool0 - 0.02, "warmth {cool0} -> {cool1}");
    assert!(!dreamy_pipeline.warnings.is_empty());
}

#[test]
fn preview_and_full_size_agree() {
    let sample = test_samples::gx80();
    let preset = Preset::load(require(PRESET)).unwrap();
    let photo = Photo::load(&sample.raw, &DecodeOptions { half_size: true, ..Default::default() }).unwrap();
    let p = Pipeline::new(&preset.settings, SourceKind::Raw);
    let small = p.render(&photo, &RenderOptions { max_size: Some(400), ..Default::default() });
    let full = p.render(&photo, &RenderOptions::default()).downscale(400);
    let (a, b) = (stats(&small), stats(&full));
    assert!((a.0 - b.0).abs() < 0.01 && (a.1 - b.1).abs() < 0.01 && (a.2 - b.2).abs() < 0.01, "{a:?} vs {b:?}");
}

/// Mean ΔE2000 between two linear ProPhoto images of the same size.
fn mean_delta_e(a: &Image, b: &Image) -> f64 {
    use raw::color;
    let to_xyz = color::to_f32(&color::mul(&color::rgb_to_xyz(color::SRGB_PRIMARIES, color::D65), &color::prophoto_to_srgb()));
    let lab = |p: [f32; 3]| color::to_lab(color::apply(&to_xyz, p).map(|v| v.max(0.0)));
    let sum: f64 = a.pixels.iter().zip(&b.pixels).map(|(p, q)| color::delta_e2000(lab(*p), lab(*q)) as f64).sum();
    sum / a.pixels.len() as f64
}

/// The whole preset against Lightroom itself. Grain is random in both, so
/// the images are compared at a quarter of their size (480 px for the whole
/// frame), where it averages out.
#[test]
fn matches_lightroom_on_the_camera_jpeg() {
    let sample = test_samples::gx80();
    let preset = Preset::load(require(PRESET)).unwrap();
    let photo = Photo::load(&sample.camera_jpeg, &DecodeOptions::default()).unwrap();
    let size = photo.data.width.max(photo.data.height) / 4;
    let ours = Pipeline::new(&preset.settings, SourceKind::of(&photo)).render(&photo, &RenderOptions::default()).downscale(size);
    let lightroom = Photo::load(&sample.lightroom_dreamy, &DecodeOptions::default()).unwrap().to_working(None).downscale(size);
    assert_eq!((ours.width, ours.height), (lightroom.width, lightroom.height));
    let de = mean_delta_e(&ours, &lightroom);
    eprintln!("mean ΔE2000 vs Lightroom at {size} px ({:?}): {de:.2}", sample.set);
    // Measured: 2.86 on the whole frame, 3.13 on the crop (mostly water and
    // foliage, where our HSL and grading differ most).
    let limit = match sample.set {
        Set::Full => 3.0,
        Set::Ci => 3.3,
    };
    assert!(de < limit, "{de}");
}

/// Noise reduction on a real photo with known added noise (luminance and
/// colour, uniform in the square-root domain, as sensor noise roughly is):
/// the result must be clearly closer to the clean photo than the noisy one.
/// Set `LUMEN_TEST_OUT` to a folder to save the three images for a look.
#[test]
fn denoise_recovers_a_noisy_photo() {
    use pipeline::detail::{denoise, measure, Noise};
    let clean = Photo::load(test_samples::gx80().camera_jpeg, &DecodeOptions::default()).unwrap().to_working(None);
    let hash = |i: usize, k: u32| {
        let mut x = (i as u32).wrapping_mul(0x9E37_79B9) ^ k.wrapping_mul(0x85EB_CA6B);
        x ^= x >> 15;
        x = x.wrapping_mul(0x2C1B_3C6D);
        x ^= x >> 12;
        (x & 0xFFFF) as f32 / 32767.5 - 1.0
    };
    let mut noisy = clean.clone();
    for (i, p) in noisy.pixels.iter_mut().enumerate() {
        let common = hash(i, 1) * 0.05;
        *p = std::array::from_fn(|c| (p[c].max(0.0).sqrt() + common + hash(i, 2 + c as u32) * 0.04).max(0.0).powi(2));
    }
    let mut out = noisy.clone();
    let n = Noise { luminance: 50.0, luminance_detail: 50.0, luminance_contrast: 0.0, color: 50.0, color_detail: 50.0, color_smoothness: 50.0 };
    denoise(&mut out, &n, 1.0, measure(&noisy, 1.0));

    // PSNR on square-root values, close to how the eye weighs the error.
    let psnr = |img: &Image| {
        let mse = img.pixels.iter().zip(&clean.pixels).flat_map(|(a, b)| (0..3).map(move |c| (a[c].max(0.0).sqrt() - b[c].max(0.0).sqrt()).powi(2) as f64)).sum::<f64>()
            / (img.pixels.len() * 3) as f64;
        -10.0 * mse.log10()
    };
    let (before, after) = (psnr(&noisy), psnr(&out));
    eprintln!("PSNR noisy {before:.2} dB, denoised {after:.2} dB");
    // Foliage everywhere is a hard case: fine texture at the noise's level.
    assert!(after > before + 2.0, "{before} -> {after}");

    if let Some(dir) = std::env::var_os("LUMEN_TEST_OUT") {
        let (w, h) = (480.min(clean.width), 360.min(clean.height));
        let (x0, y0) = ((clean.width - w) / 2, (clean.height - h) / 2);
        for (name, img) in [("clean", &clean), ("noisy", &noisy), ("denoised", &out)] {
            let crop = img.crop(x0, y0, w, h);
            let buf = raw::encode_srgb8(&crop, 0.0);
            let path = std::path::PathBuf::from(&dir).join(format!("nr-{name}.png"));
            image::RgbImage::from_raw(crop.width as u32, crop.height as u32, buf).unwrap().save(path).unwrap();
        }
    }
}
