use anyhow::{Context, Result};
use image::{
    codecs::{
        jpeg::JpegEncoder,
        png::{CompressionType, FilterType as PngFilter, PngEncoder},
    },
    imageops::{self, FilterType},
    metadata::Orientation,
    DynamicImage, ExtendedColorType, ImageDecoder, ImageEncoder, ImageReader, RgbImage, RgbaImage,
};
use std::path::Path;

use super::format_bytes;

const MIN_QUALITY: u8 = 10;
const MAX_QUALITY: u8 = 95;
const SCALE_STEP: f64 = 0.75;
const MIN_DIMENSION: u32 = 32;

pub struct Encoded {
    pub bytes: Vec<u8>,
    /// "jpg" for opaque images, "png" for images with real transparency.
    pub ext: &'static str,
}

pub fn compress_file(path: &Path, target: usize) -> Result<Encoded> {
    let mut decoder = ImageReader::open(path)
        .with_context(|| format!("Cannot open {}", path.display()))?
        .with_guessed_format()?
        .into_decoder()
        .context("Cannot decode image")?;
    // Re-encoding drops EXIF, so bake the rotation into the pixels.
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut img = DynamicImage::from_decoder(decoder).context("Cannot decode image")?;
    img.apply_orientation(orientation);
    compress_image(&img, target)
}

pub fn compress_image(img: &DynamicImage, target: usize) -> Result<Encoded> {
    if has_transparency(img) {
        shrink_png(&img.to_rgba8(), target)
    } else {
        shrink_jpeg(&img.to_rgb8(), target)
    }
}

fn has_transparency(img: &DynamicImage) -> bool {
    img.color().has_alpha() && img.to_rgba8().pixels().any(|p| p[3] < 255)
}

fn scaled_dims(w: u32, h: u32, scale: f64) -> (u32, u32) {
    (
        ((w as f64) * scale).round().max(1.0) as u32,
        ((h as f64) * scale).round().max(1.0) as u32,
    )
}

fn floor_error(
    kind: &str,
    orig: (u32, u32),
    target: usize,
    last_attempt: Option<(u32, u32, usize)>,
) -> anyhow::Error {
    let target_str = format_bytes(target as u64);
    match last_attempt {
        Some((w, h, bytes)) => anyhow::anyhow!(
            "Could not shrink {kind} ({}x{}) under {target_str}: minimum {MIN_DIMENSION}px resolution floor reached (smallest attempt at {w}x{h} was {})",
            orig.0,
            orig.1,
            format_bytes(bytes as u64),
        ),
        None => anyhow::anyhow!(
            "Could not shrink {kind} ({}x{}) under {target_str}: image is already below the {MIN_DIMENSION}px minimum dimension floor",
            orig.0,
            orig.1,
        ),
    }
}

fn shrink_jpeg(rgb: &RgbImage, target: usize) -> Result<Encoded> {
    let (ow, oh) = rgb.dimensions();
    let mut scale = 1.0_f64;
    let mut last_attempt = None;
    loop {
        let (w, h) = scaled_dims(ow, oh, scale);
        if w < MIN_DIMENSION || h < MIN_DIMENSION {
            return Err(floor_error("JPEG", (ow, oh), target, last_attempt));
        }
        let resized;
        let current: &RgbImage = if scale == 1.0 {
            rgb
        } else {
            resized = imageops::resize(rgb, w, h, FilterType::Lanczos3);
            &resized
        };
        match search_quality(current, target)? {
            QualitySearch::Fit(bytes) => return Ok(Encoded { bytes, ext: "jpg" }),
            QualitySearch::TooLarge(min_bytes) => last_attempt = Some((w, h, min_bytes)),
        }
        scale *= SCALE_STEP;
    }
}

enum QualitySearch {
    Fit(Vec<u8>),
    TooLarge(usize),
}

/// Binary search for the highest quality in 10..=95 that fits (at most 7 encodes).
/// Everything stays in memory.
fn search_quality(img: &RgbImage, target: usize) -> Result<QualitySearch> {
    let (mut lo, mut hi) = (MIN_QUALITY, MAX_QUALITY);
    let mut best = None;
    let mut smallest_seen = usize::MAX;
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        let bytes = encode_jpeg(img, mid)?;
        smallest_seen = smallest_seen.min(bytes.len());
        if bytes.len() <= target {
            best = Some(bytes);
            lo = mid + 1;
        } else {
            hi = mid - 1; // mid >= 10, no underflow
        }
    }
    Ok(match best {
        Some(bytes) => QualitySearch::Fit(bytes),
        None => QualitySearch::TooLarge(smallest_seen),
    })
}

fn encode_jpeg(img: &RgbImage, quality: u8) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    JpegEncoder::new_with_quality(&mut buf, quality).encode(
        img.as_raw(),
        img.width(),
        img.height(),
        ExtendedColorType::Rgb8,
    )?;
    Ok(buf)
}

/// Transparent images stay PNG (the `image` crate's WebP encoder is lossless-only,
/// so it wouldn't help). PNG has no quality knob, so we only downscale.
fn shrink_png(rgba: &RgbaImage, target: usize) -> Result<Encoded> {
    let (ow, oh) = rgba.dimensions();
    let mut scale = 1.0_f64;
    let mut last_attempt = None;
    loop {
        let (w, h) = scaled_dims(ow, oh, scale);
        if w < MIN_DIMENSION || h < MIN_DIMENSION {
            return Err(floor_error("transparent PNG", (ow, oh), target, last_attempt));
        }
        let resized;
        let current: &RgbaImage = if scale == 1.0 {
            rgba
        } else {
            resized = imageops::resize(rgba, w, h, FilterType::Lanczos3);
            &resized
        };
        let mut buf = Vec::new();
        PngEncoder::new_with_quality(&mut buf, CompressionType::Best, PngFilter::Adaptive)
            .write_image(current.as_raw(), w, h, ExtendedColorType::Rgba8)?;
        if buf.len() <= target {
            return Ok(Encoded { bytes: buf, ext: "png" });
        }
        last_attempt = Some((w, h, buf.len()));
        scale *= SCALE_STEP;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, Rgba};

    fn noisy_rgb(w: u32, h: u32) -> DynamicImage {
        let mut state = 0x1234_5678_u32;
        DynamicImage::ImageRgb8(RgbImage::from_fn(w, h, |x, y| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let n = (state >> 24) as u8;
            Rgb([n, n.wrapping_add((x / 4) as u8), n.wrapping_add((y / 4) as u8)])
        }))
    }

    #[test]
    fn large_noisy_image_shrinks_under_target() {
        let img = noisy_rgb(1600, 1200); // incompressible: forces quality search AND downscaling
        let target = 150_000;
        let out = compress_image(&img, target).unwrap();
        assert!(out.bytes.len() <= target, "got {} bytes", out.bytes.len());
        assert_eq!(out.ext, "jpg");
        let decoded = image::load_from_memory(&out.bytes).unwrap();
        assert!(decoded.width() <= 1600 && decoded.height() <= 1200);
    }

    #[test]
    fn compressible_image_keeps_dimensions() {
        let img = DynamicImage::ImageRgb8(RgbImage::from_fn(800, 600, |x, y| {
            Rgb([(x / 4) as u8, (y / 3) as u8, 128])
        }));
        let out = compress_image(&img, 500_000).unwrap();
        assert!(out.bytes.len() <= 500_000);
        let decoded = image::load_from_memory(&out.bytes).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (800, 600));
    }

    #[test]
    fn transparent_image_stays_png_and_fits() {
        let mut state = 99_u32;
        let img = DynamicImage::ImageRgba8(RgbaImage::from_fn(700, 700, |x, _| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let n = (state >> 24) as u8;
            Rgba([n, n, n, if x < 350 { 0 } else { 255 }])
        }));
        let target = 300_000;
        let out = compress_image(&img, target).unwrap();
        assert_eq!(out.ext, "png");
        assert!(out.bytes.len() <= target);
        assert!(image::load_from_memory(&out.bytes).unwrap().color().has_alpha());
    }

    #[test]
    fn bmp_file_and_exif_orientation_work() {
        let dir = std::env::temp_dir().join(format!("fts_img_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let bmp_path = dir.join("test.bmp");
        let img = noisy_rgb(400, 200);
        img.save(&bmp_path).unwrap();

        let out = compress_file(&bmp_path, 50_000).unwrap();
        assert_eq!(out.ext, "jpg");
        assert!(out.bytes.len() <= 50_000);

        let mut rotated = noisy_rgb(400, 200);
        rotated.apply_orientation(Orientation::Rotate90);
        assert_eq!((rotated.width(), rotated.height()), (200, 400));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn impossible_tiny_target_errors_cleanly() {
        let img = noisy_rgb(200, 200);
        let err = compress_image(&img, 100).err().unwrap().to_string();
        assert!(err.contains("minimum 32px resolution floor"), "unexpected error: {err}");
    }
}
