//! `RustImageBackend` internals (spec §16.1, D19): pure-`image` decode → resize
//! (triangle filter) → encode PNG/JPEG/WebP, plus LQIP/blur placeholders.
//!
//! Documented scope decisions (Task 9):
//! - WebP uses the `image` crate's **lossless-only** encoder. If a future/alternate
//!   build rejects an encode, we fall back to PNG, set `result.format` to the actual
//!   output format (PNG) and append a warning diagnostic with code `AST-WEBP`.
//! - AVIF encode is real: `?format=avif` encodes via `ravif` (pure Rust) behind
//!   the crate's non-default `avif` feature. Failures under the feature surface
//!   as `AST-AVIF` diagnostics with the ravif error (BUG-14); WITHOUT the
//!   feature the AVIF capability is refused loudly — the same `AST-AVIF` code
//!   names the missing feature and the response carries the WebP/PNG fallback
//!   with `result.format` stating the actual output (the WebP arm's shape).
//! - Placeholder pipeline: resize to 16px wide (aspect preserved), JPEG; `Blur` adds
//!   two extra blur passes (`imageops::blur`, σ=2) — the classic LQIP look.
//! - `fast_image_resize`, `ravif`, `webp`, `oxipng` per §16.1 are backend-swap items,
//!   same as libvips (D19); the default backend stays dependency-minimal.

use crate::{
    Diagnostic, ImageBackend, ImageFormat, ImageRequest, ImageResult, PlaceholderKind, Result, err,
};
use blake3::Hasher;
use image::ImageEncoder as _;
use image::imageops::FilterType;
use std::io::Cursor;

/// Placeholder width in px (§16.1 LQIP convention).
const PLACEHOLDER_WIDTH: u32 = 16;

impl ImageBackend for crate::RustImageBackend {
    fn process(&self, req: ImageRequest) -> Result<ImageResult> {
        let img = image::load_from_memory(&req.source)
            .map_err(|e| err("AST-IMG", format!("failed to decode source image: {e}")))?;
        let (ow, oh) = (img.width(), img.height());
        let (tw, th) = target_dims(ow, oh, req.width, req.height);

        let rgba = if (tw, th) == (ow, oh) {
            img.to_rgba8()
        } else {
            image::imageops::resize(&img.to_rgba8(), tw, th, FilterType::Triangle)
        };
        let (fw, fh) = (rgba.width(), rgba.height());
        let placeholder = req.placeholder.map(|kind| make_placeholder(&rgba, kind));

        let (bytes, format, diagnostics) = encode(&rgba, req.format, req.quality)?;
        let cache_key = cache_key(&req, fw, fh);

        Ok(ImageResult {
            bytes,
            format,
            width: fw,
            height: fh,
            placeholder,
            cache_key,
            diagnostics,
        })
    }
}

/// Width wins when both are set (aspect preserved, §16.1 "intrinsic dimensions").
fn target_dims(ow: u32, oh: u32, width: Option<u32>, height: Option<u32>) -> (u32, u32) {
    let (w, h) = match (width, height) {
        // Integer form of round(oh*w/ow) (half-up, as f64::round does for
        // positives) — avoids the float casts entirely; dims are u32 so
        // the u64 products cannot overflow for real images.
        (Some(w), _) => (
            w,
            u32::try_from((u64::from(oh) * u64::from(w) + u64::from(ow) / 2) / u64::from(ow))
                .unwrap_or(u32::MAX),
        ),
        (None, Some(h)) => (
            u32::try_from((u64::from(ow) * u64::from(h) + u64::from(oh) / 2) / u64::from(oh))
                .unwrap_or(u32::MAX),
            h,
        ),
        (None, None) => (ow, oh),
    };
    (w.max(1), h.max(1))
}

fn encode(
    rgba: &image::RgbaImage,
    format: ImageFormat,
    quality: u8,
) -> Result<(Vec<u8>, ImageFormat, Vec<Diagnostic>)> {
    let (w, h) = (rgba.width(), rgba.height());
    match format {
        ImageFormat::Png => {
            let mut cursor = Cursor::new(Vec::new());
            image::codecs::png::PngEncoder::new(&mut cursor)
                .write_image(rgba.as_raw(), w, h, image::ExtendedColorType::Rgba8)
                .map_err(|e| err("AST-IMG", format!("png encode failed: {e}")))?;
            Ok((cursor.into_inner(), ImageFormat::Png, Vec::new()))
        }
        ImageFormat::Jpeg => {
            let q = quality.clamp(1, 100);
            let rgb = image::DynamicImage::ImageRgba8(rgba.clone()).to_rgb8();
            let mut cursor = Cursor::new(Vec::new());
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut cursor, q)
                .encode(
                    rgb.as_raw(),
                    rgb.width(),
                    rgb.height(),
                    image::ExtendedColorType::Rgb8,
                )
                .map_err(|e| err("AST-IMG", format!("jpeg encode failed: {e}")))?;
            Ok((cursor.into_inner(), ImageFormat::Jpeg, Vec::new()))
        }
        ImageFormat::Webp => {
            let mut cursor = Cursor::new(Vec::new());
            let enc = image::codecs::webp::WebPEncoder::new_lossless(&mut cursor);
            match enc.encode(rgba.as_raw(), w, h, image::ExtendedColorType::Rgba8) {
                Ok(()) => Ok((cursor.into_inner(), ImageFormat::Webp, Vec::new())),
                Err(e) => {
                    // Documented fallback: report the requested-format failure with
                    // `AST-WEBP`, return PNG bytes, `format` = actual output (Png).
                    let png = encode_png_fallback(rgba)?;
                    let diag = Diagnostic::warning(
                        "AST-WEBP",
                        format!(
                            "webp encode unavailable in this image build; emitted PNG instead: {e}"
                        ),
                    );
                    Ok((png, ImageFormat::Png, vec![diag]))
                }
            }
        }
        ImageFormat::Avif => {
            // M1 (capability matrix): the ravif encoder rides the non-default
            // `avif` feature. Without it the AVIF capability is refused
            // loudly — the `AST-AVIF` diagnostic names the missing feature —
            // and the response carries the next available encoding with
            // `result.format` stating the actual output: the same documented
            // fallback shape as the WebP arm above.
            #[cfg(not(feature = "avif"))]
            {
                let _ = quality; // the encoder speed knob rides the `avif` feature
                let diag = Diagnostic::warning(
                    "AST-AVIF",
                    "AVIF output requires the `avif` feature (rebuild with `cargo build --features avif`); emitted WebP instead",
                );
                let mut cursor = Cursor::new(Vec::new());
                let enc = image::codecs::webp::WebPEncoder::new_lossless(&mut cursor);
                match enc.encode(rgba.as_raw(), w, h, image::ExtendedColorType::Rgba8) {
                    Ok(()) => Ok((cursor.into_inner(), ImageFormat::Webp, vec![diag])),
                    Err(e) => {
                        // The documented last resort: PNG bytes, actual format stated.
                        let png = encode_png_fallback(rgba)?;
                        Ok((
                            png,
                            ImageFormat::Png,
                            vec![
                                diag,
                                Diagnostic::warning(
                                    "AST-WEBP",
                                    format!(
                                        "webp encode unavailable in this image build; emitted PNG instead: {e}"
                                    ),
                                ),
                            ],
                        ))
                    }
                }
            }
            #[cfg(feature = "avif")]
            {
                let bytes = encode_avif(rgba, quality)?;
                Ok((bytes, ImageFormat::Avif, Vec::new()))
            }
        }
    }
}

/// AVIF encode via `ravif` (spec §16.1: real AVIF output with the pure-Rust stack).
/// The `image` crate gives us RGBA8; ravif wants `Img<&[RGBA8]>`.
///
/// Speed is the `images.avifSpeed` config knob (§V2-C09, default 6 —
/// ravif's documented middle rate); the caller (the images endpoint's job
/// model) threads the config value through. Behind the crate's `avif`
/// feature (the rav1e/nasm chain).
#[cfg(feature = "avif")]
fn encode_avif(rgba: &image::RgbaImage, quality: u8) -> Result<Vec<u8>> {
    encode_avif_at_speed(rgba, quality, DEFAULT_AVIF_SPEED)
}

/// The `images.avifSpeed` default (§V2-C09): ravif's documented middle rate.
#[cfg(feature = "avif")]
pub(crate) const DEFAULT_AVIF_SPEED: u8 = 6;

/// [`encode_avif`] with the config-selected encoder speed (1..=10; the
/// config layer validates the range, `CFG-AVIF`).
#[cfg(feature = "avif")]
pub(crate) fn encode_avif_at_speed(
    rgba: &image::RgbaImage,
    quality: u8,
    speed: u8,
) -> Result<Vec<u8>> {
    use ravif::{Encoder, Img, RGBA8};
    let (w, h) = (rgba.width() as usize, rgba.height() as usize);
    let pixels: Vec<RGBA8> = rgba
        .pixels()
        .map(|p| RGBA8::new(p[0], p[1], p[2], p[3]))
        .collect();
    let img = Img::new(pixels.as_slice(), w, h);
    let q = quality.clamp(1, 100) as f32;
    let encoded = Encoder::new()
        .with_quality(q)
        .with_speed(speed.clamp(1, 10))
        .encode_rgba(img)
        .map_err(|e| err("AST-AVIF", format!("ravif encode failed: {e}")))?;
    Ok(encoded.avif_file)
}

fn encode_png_fallback(rgba: &image::RgbaImage) -> Result<Vec<u8>> {
    let mut cursor = Cursor::new(Vec::new());
    image::codecs::png::PngEncoder::new(&mut cursor)
        .write_image(
            rgba.as_raw(),
            rgba.width(),
            rgba.height(),
            image::ExtendedColorType::Rgba8,
        )
        .map_err(|e| err("AST-IMG", format!("png fallback encode failed: {e}")))?;
    Ok(cursor.into_inner())
}

fn make_placeholder(rgba: &image::RgbaImage, kind: PlaceholderKind) -> String {
    let (ow, oh) = (rgba.width(), rgba.height());
    let w = PLACEHOLDER_WIDTH.min(ow).max(1);
    let h = u32::try_from((u64::from(oh) * u64::from(w) + u64::from(ow) / 2) / u64::from(ow))
        .unwrap_or(u32::MAX)
        .max(1);
    let mut small = image::imageops::resize(rgba, w, h, FilterType::Triangle);
    if kind == PlaceholderKind::Blur {
        // Two blur passes (σ=2) ≈ the classic box-blur LQIP smear.
        small = image::imageops::blur(&small, 2.0);
        small = image::imageops::blur(&small, 2.0);
    }
    let rgb = image::DynamicImage::ImageRgba8(small).to_rgb8();
    let mut cursor = Cursor::new(Vec::new());
    // Tiny image; encode cannot realistically fail, but fall back to empty payload
    // rather than panicking.
    let ok = image::codecs::jpeg::JpegEncoder::new(&mut cursor)
        .encode(
            rgb.as_raw(),
            rgb.width(),
            rgb.height(),
            image::ExtendedColorType::Rgb8,
        )
        .is_ok();
    if !ok {
        return String::new();
    }
    format!(
        "data:image/jpeg;base64,{}",
        base64_encode(&cursor.into_inner())
    )
}

fn cache_key(req: &ImageRequest, out_w: u32, out_h: u32) -> String {
    let mut h = Hasher::new();
    h.update(&req.source);
    h.update(req.source_format.mime().as_bytes());
    h.update(&req.width.unwrap_or(0).to_le_bytes());
    h.update(&req.height.unwrap_or(0).to_le_bytes());
    h.update(req.format.mime().as_bytes());
    h.update(&[
        req.quality,
        match req.placeholder {
            None => 0u8,
            Some(PlaceholderKind::Lqip) => 1,
            Some(PlaceholderKind::Blur) => 2,
        },
    ]);
    h.update(&out_w.to_le_bytes());
    h.update(&out_h.to_le_bytes());
    let hex = h.finalize().to_hex().to_string();
    hex[..16].to_string()
}

/// Minimal standard base64 (RFC 4648, padded) — avoids adding a base64 dependency.
fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(TABLE[(n >> 18 & 63) as usize] as char);
        out.push(TABLE[(n >> 12 & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(n >> 6 & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}
