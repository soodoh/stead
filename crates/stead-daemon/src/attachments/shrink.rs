//! Shrinks, orients, and converts image Attachments before sending them to a Harness.
//!
//! Only the bytes handed to the adapter change; the stored original is never modified.

use std::borrow::Cow;
use std::fmt;
use std::io::Cursor;
use std::thread;

use image::codecs::jpeg::JpegEncoder;
use image::codecs::webp::WebPEncoder;
use image::imageops::FilterType;
use image::metadata::Orientation;
use image::{
    DynamicImage, ExtendedColorType, ImageDecoder, ImageFormat, ImageReader, Limits, RgbImage,
};

/// The maximum length of the longer side of a sent image, in pixels.
pub(crate) const MAX_SIDE: u32 = 2048;

/// The target maximum encoded size of a sent image, in bytes (~3.5 MB, safely below 5 MB once
/// base64-encoded).
pub(crate) const MAX_IMAGE_BYTES: usize = 3_500_000;

/// Maximum width or height accepted when decoding an image, to bound memory before allocation.
const MAX_DECODE_SIDE: u32 = 16_384;

/// Maximum decoded pixel buffer size in bytes (256 MiB), to reject decompression bombs.
const MAX_DECODE_BYTES: u64 = 256 * 1024 * 1024;

/// Minimum long side when stepping down dimensions after the lowest JPEG quality still exceeds
/// [`MAX_IMAGE_BYTES`].
const MIN_FALLBACK_SIDE: u32 = 64;

/// JPEG qualities tried in order when fitting an image within [`MAX_IMAGE_BYTES`].
const JPEG_QUALITIES: &[u8] = &[85, 75, 65, 55, 45, 35, 25, 15];

/// Downsampling filter used when resizing images to fit [`MAX_SIDE`].
const RESIZE_FILTER: FilterType = FilterType::CatmullRom;

/// An image ready to be passed to a Harness adapter.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ShrunkImage {
    /// The media type of [`Self::bytes`].
    pub(crate) media_type: &'static str,
    /// The encoded image bytes.
    pub(crate) bytes: Vec<u8>,
}

/// Why an image could not be decoded or encoded for a Harness.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ShrinkError {
    message: String,
}

impl ShrinkError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for ShrinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

/// Whether `media_type` is an image format that this module decodes and prepares.
pub(crate) fn is_supported(media_type: &str) -> bool {
    format_for(media_type).is_some()
}

fn format_for(media_type: &str) -> Option<(ImageFormat, &'static str)> {
    Some(match media_type {
        "image/png" => (ImageFormat::Png, "image/png"),
        "image/jpeg" => (ImageFormat::Jpeg, "image/jpeg"),
        "image/gif" => (ImageFormat::Gif, "image/gif"),
        "image/webp" => (ImageFormat::WebP, "image/webp"),
        "image/tiff" => (ImageFormat::Tiff, "image/tiff"),
        "image/bmp" => (ImageFormat::Bmp, "image/bmp"),
        _ => return None,
    })
}

/// Decodes `bytes` as `media_type` on a dedicated `steady-image` worker thread (outside any DB
/// lock; `Runner` itself runs on a per-Thread OS thread rather than a shared async runtime) with
/// bounded memory, applies EXIF orientation, shrinks to fit within [`MAX_SIDE`] and
/// [`MAX_IMAGE_BYTES`], and converts TIFF/BMP (or oversized PNG/WebP/GIF) to a format Harnesses
/// accept. Unsupported formats (such as AVIF and HEIC, whose decoders require native C codecs)
/// return an error so the caller sends the original path with a notice.
pub(crate) fn shrink(media_type: &str, bytes: Vec<u8>) -> Result<ShrunkImage, ShrinkError> {
    let Some((format, canonical)) = format_for(media_type) else {
        return Err(ShrinkError::new(format!(
            "unsupported image type: {media_type}"
        )));
    };
    let handle = thread::Builder::new()
        .name("steady-image".to_owned())
        .spawn(move || shrink_sync(format, canonical, bytes))
        .map_err(|error| ShrinkError::new(format!("couldn't start image decoder: {error}")))?;
    handle
        .join()
        .map_err(|_| ShrinkError::new("image decoder panicked"))?
}

fn decode_limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DECODE_SIDE);
    limits.max_image_height = Some(MAX_DECODE_SIDE);
    limits.max_alloc = Some(MAX_DECODE_BYTES);
    limits
}

fn shrink_sync(
    format: ImageFormat,
    canonical: &'static str,
    bytes: Vec<u8>,
) -> Result<ShrunkImage, ShrinkError> {
    let mut reader = ImageReader::with_format(Cursor::new(&bytes), format);
    reader.limits(decode_limits());
    let mut decoder = reader
        .into_decoder()
        .map_err(|error| ShrinkError::new(error.to_string()))?;
    let (width, height) = decoder.dimensions();
    if width == 0 || height == 0 {
        return Err(ShrinkError::new("image has empty dimensions"));
    }
    if width > MAX_DECODE_SIDE || height > MAX_DECODE_SIDE {
        return Err(ShrinkError::new("image dimensions exceed decode limit"));
    }
    if decoder.total_bytes() > MAX_DECODE_BYTES {
        return Err(ShrinkError::new("image exceeds decode memory limit"));
    }
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut image =
        DynamicImage::from_decoder(decoder).map_err(|error| ShrinkError::new(error.to_string()))?;
    let fits_size =
        image.width() <= MAX_SIDE && image.height() <= MAX_SIDE && bytes.len() <= MAX_IMAGE_BYTES;
    if orientation == Orientation::NoTransforms
        && fits_size
        && !matches!(format, ImageFormat::Tiff | ImageFormat::Bmp)
    {
        return Ok(ShrunkImage {
            media_type: canonical,
            bytes,
        });
    }
    if orientation != Orientation::NoTransforms {
        image.apply_orientation(orientation);
    }
    if image.width() > MAX_SIDE || image.height() > MAX_SIDE {
        image = image.resize(MAX_SIDE, MAX_SIDE, RESIZE_FILTER);
    }
    let (encoded_type, encoded) = match format {
        ImageFormat::Jpeg => return encode_as_jpeg(&image),
        ImageFormat::WebP => ("image/webp", encode_webp(&image)?),
        ImageFormat::Png | ImageFormat::Gif | ImageFormat::Tiff | ImageFormat::Bmp => {
            ("image/png", encode_png(&image)?)
        }
        other => {
            return Err(ShrinkError::new(format!(
                "unsupported image format: {other:?}"
            )));
        }
    };
    if encoded.len() <= MAX_IMAGE_BYTES {
        Ok(ShrunkImage {
            media_type: encoded_type,
            bytes: encoded,
        })
    } else {
        encode_as_jpeg(&image)
    }
}

fn encode_png(image: &DynamicImage) -> Result<Vec<u8>, ShrinkError> {
    let normalized = match image {
        DynamicImage::ImageRgb32F(_) => Cow::Owned(DynamicImage::ImageRgb8(image.to_rgb8())),
        DynamicImage::ImageRgba32F(_) => Cow::Owned(DynamicImage::ImageRgba8(image.to_rgba8())),
        other => Cow::Borrowed(other),
    };
    let mut out = Vec::new();
    normalized
        .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
        .map_err(|error| ShrinkError::new(error.to_string()))?;
    Ok(out)
}

fn encode_webp(image: &DynamicImage) -> Result<Vec<u8>, ShrinkError> {
    let mut out = Vec::new();
    let encoder = WebPEncoder::new_lossless(&mut out);
    let result = if image.color().has_alpha() {
        let rgba = image.to_rgba8();
        encoder.encode(
            rgba.as_raw(),
            rgba.width(),
            rgba.height(),
            ExtendedColorType::Rgba8,
        )
    } else {
        let rgb = image.to_rgb8();
        encoder.encode(
            rgb.as_raw(),
            rgb.width(),
            rgb.height(),
            ExtendedColorType::Rgb8,
        )
    };
    result.map_err(|error| ShrinkError::new(error.to_string()))?;
    Ok(out)
}

fn encode_as_jpeg(image: &DynamicImage) -> Result<ShrunkImage, ShrinkError> {
    let mut rgb = to_rgb_on_white(image);
    let mut last_len = 0;
    loop {
        for &quality in JPEG_QUALITIES {
            let mut out = Vec::new();
            let mut encoder = JpegEncoder::new_with_quality(&mut out, quality);
            encoder
                .encode_image(&rgb)
                .map_err(|error| ShrinkError::new(error.to_string()))?;
            if out.len() <= MAX_IMAGE_BYTES {
                return Ok(ShrunkImage {
                    media_type: "image/jpeg",
                    bytes: out,
                });
            }
            last_len = out.len();
        }
        let long_side = rgb.width().max(rgb.height());
        if long_side <= MIN_FALLBACK_SIDE {
            return Err(ShrinkError::new(format!(
                "image stays above {MAX_IMAGE_BYTES} bytes ({last_len} bytes)"
            )));
        }
        let next_side = (long_side * 3 / 4).max(MIN_FALLBACK_SIDE);
        rgb = DynamicImage::ImageRgb8(rgb)
            .resize(next_side, next_side, RESIZE_FILTER)
            .into_rgb8();
    }
}

/// Converts `image` to 8-bit RGB, compositing any alpha channel over white.
fn to_rgb_on_white(image: &DynamicImage) -> RgbImage {
    if !image.color().has_alpha() {
        return image.to_rgb8();
    }
    let rgba = image.to_rgba8();
    RgbImage::from_fn(rgba.width(), rgba.height(), |x, y| {
        let [r, g, b, a] = rgba.get_pixel(x, y).0;
        let alpha = u16::from(a);
        let blend = |channel: u8| -> u8 {
            ((u16::from(channel) * alpha + 255 * (255 - alpha) + 127) / 255) as u8
        };
        image::Rgb([blend(r), blend(g), blend(b)])
    })
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use image::codecs::png::PngEncoder;
    use image::{
        ExtendedColorType, ImageDecoder, ImageEncoder, ImageFormat, ImageReader, Rgb, RgbImage,
        Rgba, RgbaImage,
    };

    use super::*;

    fn encode_rgba(img: &RgbaImage, format: ImageFormat) -> Vec<u8> {
        let mut out = Vec::new();
        img.write_to(&mut Cursor::new(&mut out), format).unwrap();
        out
    }

    fn encode_rgb(img: &RgbImage, format: ImageFormat) -> Vec<u8> {
        let mut out = Vec::new();
        img.write_to(&mut Cursor::new(&mut out), format).unwrap();
        out
    }

    fn noise_rgba(width: u32, height: u32) -> RgbaImage {
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        RgbaImage::from_fn(width, height, |_, _| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let bytes = state.to_le_bytes();
            Rgba([bytes[0], bytes[1], bytes[2], 255])
        })
    }

    /// Minimal little-endian TIFF EXIF payload with a single Orientation tag.
    fn exif_orientation_tiff(orientation: u16) -> Vec<u8> {
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II");
        tiff.extend_from_slice(&0x002A_u16.to_le_bytes());
        tiff.extend_from_slice(&8_u32.to_le_bytes());
        tiff.extend_from_slice(&1_u16.to_le_bytes());
        tiff.extend_from_slice(&0x0112_u16.to_le_bytes()); // Orientation
        tiff.extend_from_slice(&3_u16.to_le_bytes()); // SHORT
        tiff.extend_from_slice(&1_u32.to_le_bytes()); // count = 1
        tiff.extend_from_slice(&orientation.to_le_bytes());
        tiff.extend_from_slice(&[0, 0]);
        tiff.extend_from_slice(&0_u32.to_le_bytes()); // next IFD = 0
        tiff
    }

    /// Inserts an APP1 EXIF segment with `orientation` right after the JPEG SOI marker.
    fn jpeg_with_orientation(img: &RgbImage, orientation: u16) -> Vec<u8> {
        let raw = encode_rgb(img, ImageFormat::Jpeg);
        assert_eq!(&raw[..2], b"\xFF\xD8");
        let tiff = exif_orientation_tiff(orientation);
        let payload_len = 2 + 6 + tiff.len();
        let mut out = Vec::with_capacity(raw.len() + payload_len + 2);
        out.extend_from_slice(&raw[..2]);
        out.extend_from_slice(&[0xFF, 0xE1]);
        out.extend_from_slice(&(u16::try_from(payload_len).unwrap()).to_be_bytes());
        out.extend_from_slice(b"Exif\0\0");
        out.extend_from_slice(&tiff);
        out.extend_from_slice(&raw[2..]);
        out
    }

    /// IEEE 802.3 CRC-32 for PNG chunks.
    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc: u32 = !0;
        for &byte in bytes {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }

    /// Builds a valid minimal PNG with an `eXIf` chunk carrying `orientation`.
    fn png_with_orientation(img: &RgbaImage, orientation: u16) -> Vec<u8> {
        let mut raw = Vec::new();
        PngEncoder::new(&mut raw)
            .write_image(
                img.as_raw(),
                img.width(),
                img.height(),
                ExtendedColorType::Rgba8,
            )
            .unwrap();
        let tiff = exif_orientation_tiff(orientation);
        let mut chunk = Vec::with_capacity(4 + tiff.len());
        chunk.extend_from_slice(b"eXIf");
        chunk.extend_from_slice(&tiff);
        let crc = crc32(&chunk);
        // Insert right after signature (8) + IHDR chunk (25).
        let at = 33;
        let mut out = Vec::with_capacity(raw.len() + 12 + tiff.len());
        out.extend_from_slice(&raw[..at]);
        out.extend_from_slice(&(u32::try_from(tiff.len()).unwrap()).to_be_bytes());
        out.extend_from_slice(&chunk);
        out.extend_from_slice(&crc.to_be_bytes());
        out.extend_from_slice(&raw[at..]);
        out
    }

    /// Builds a valid minimal PNG header with arbitrary declared dimensions (no large allocation).
    fn png_with_dimensions(width: u32, height: u32) -> Vec<u8> {
        let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut ihdr = Vec::with_capacity(17);
        ihdr.extend_from_slice(b"IHDR");
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // 8-bit RGBA
        let crc = crc32(&ihdr);
        out.extend_from_slice(&13_u32.to_be_bytes());
        out.extend_from_slice(&ihdr);
        out.extend_from_slice(&crc.to_be_bytes());
        out.extend_from_slice(&0_u32.to_be_bytes());
        out.extend_from_slice(b"IEND\xae\x42\x60\x82");
        out
    }

    fn orientation_of(bytes: &[u8], format: ImageFormat) -> Orientation {
        let mut decoder = ImageReader::with_format(Cursor::new(bytes), format)
            .into_decoder()
            .unwrap();
        decoder.orientation().unwrap()
    }

    #[test]
    fn small_png_stays_png_and_keeps_its_size() {
        let img = RgbaImage::from_pixel(12, 8, Rgba([10, 20, 30, 255]));
        let input = encode_rgba(&img, ImageFormat::Png);

        let shrunk = shrink("image/png", input.clone()).unwrap();

        assert_eq!(shrunk.media_type, "image/png");
        assert_eq!(shrunk.bytes, input);
        let decoded = image::load_from_memory(&shrunk.bytes).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (12, 8));
    }

    #[test]
    fn oversized_images_cap_long_side_at_2048_preserving_aspect() {
        let landscape = RgbaImage::from_pixel(3000, 1500, Rgba([40, 80, 120, 255]));
        let out = shrink("image/png", encode_rgba(&landscape, ImageFormat::Png)).unwrap();
        assert_eq!(out.media_type, "image/png");
        let decoded = image::load_from_memory(&out.bytes).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (2048, 1024));

        let portrait = RgbaImage::from_pixel(1500, 3000, Rgba([120, 80, 40, 255]));
        let out = shrink("image/png", encode_rgba(&portrait, ImageFormat::Png)).unwrap();
        assert_eq!(out.media_type, "image/png");
        let decoded = image::load_from_memory(&out.bytes).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (1024, 2048));

        let exact = RgbaImage::from_pixel(2048, 1024, Rgba([10, 20, 30, 255]));
        let exact_bytes = encode_rgba(&exact, ImageFormat::Png);
        let out = shrink("image/png", exact_bytes.clone()).unwrap();
        assert_eq!(out.bytes, exact_bytes);
    }

    #[test]
    fn png_over_size_limit_becomes_jpeg_with_alpha_over_white() {
        let mut noisy = noise_rgba(1200, 1200);
        // Make top-left corner fully transparent so JPEG compositing over white is verified.
        noisy.put_pixel(0, 0, Rgba([0, 0, 0, 0]));
        let input = encode_rgba(&noisy, ImageFormat::Png);
        assert!(input.len() > MAX_IMAGE_BYTES);

        let out = shrink("image/png", input).unwrap();

        assert_eq!(out.media_type, "image/jpeg");
        assert!(out.bytes.len() <= MAX_IMAGE_BYTES);
        let decoded = image::load_from_memory_with_format(&out.bytes, ImageFormat::Jpeg).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (1200, 1200));
        let corner = decoded.to_rgb8().get_pixel(0, 0).0;
        assert!(
            corner.iter().all(|&c| c > 235),
            "transparent pixel should composite over white, got {corner:?}"
        );
    }

    #[test]
    fn jpeg_small_stays_unchanged_and_large_shrinks_within_both_limits() {
        let small = RgbImage::from_pixel(16, 10, Rgb([200, 100, 50]));
        let small_bytes = encode_rgb(&small, ImageFormat::Jpeg);
        let out = shrink("image/jpeg", small_bytes.clone()).unwrap();
        assert_eq!(out.media_type, "image/jpeg");
        assert_eq!(out.bytes, small_bytes);

        let wide = RgbImage::from_pixel(3000, 1500, Rgb([10, 90, 180]));
        let out = shrink("image/jpeg", encode_rgb(&wide, ImageFormat::Jpeg)).unwrap();
        assert_eq!(out.media_type, "image/jpeg");
        assert!(out.bytes.len() <= MAX_IMAGE_BYTES);
        let decoded = image::load_from_memory_with_format(&out.bytes, ImageFormat::Jpeg).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (2048, 1024));

        // High-entropy 2048×2048 JPEG at quality 100 exceeds 3.5 MB and steps down quality.
        let noisy_rgba = noise_rgba(2048, 2048);
        let noisy_rgb = DynamicImage::ImageRgba8(noisy_rgba).into_rgb8();
        let mut big_jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut big_jpeg, 100)
            .encode_image(&noisy_rgb)
            .unwrap();
        assert!(big_jpeg.len() > MAX_IMAGE_BYTES);
        let out = shrink("image/jpeg", big_jpeg).unwrap();
        assert_eq!(out.media_type, "image/jpeg");
        assert!(out.bytes.len() <= MAX_IMAGE_BYTES);
    }

    #[test]
    fn tiff_and_bmp_are_converted_and_fit_both_limits() {
        let img = RgbaImage::from_pixel(20, 10, Rgba([30, 140, 220, 255]));
        let wide = RgbaImage::from_pixel(2400, 1200, Rgba([30, 140, 220, 255]));
        for (media_type, format) in [
            ("image/tiff", ImageFormat::Tiff),
            ("image/bmp", ImageFormat::Bmp),
        ] {
            let out = shrink(media_type, encode_rgba(&img, format)).unwrap();
            assert_eq!(out.media_type, "image/png", "{media_type}");
            let decoded =
                image::load_from_memory_with_format(&out.bytes, ImageFormat::Png).unwrap();
            assert_eq!((decoded.width(), decoded.height()), (20, 10));

            let out = shrink(media_type, encode_rgba(&wide, format)).unwrap();
            assert_eq!(out.media_type, "image/png", "{media_type}");
            let decoded =
                image::load_from_memory_with_format(&out.bytes, ImageFormat::Png).unwrap();
            assert_eq!((decoded.width(), decoded.height()), (2048, 1024));
        }

        // High-entropy BMP whose PNG conversion exceeds 3.5 MB falls back to JPEG.
        let noisy = noise_rgba(1200, 1200);
        let out = shrink("image/bmp", encode_rgba(&noisy, ImageFormat::Bmp)).unwrap();
        assert_eq!(out.media_type, "image/jpeg");
        assert!(out.bytes.len() <= MAX_IMAGE_BYTES);
    }

    #[test]
    fn gif_and_webp_preserve_small_and_shrink_large() {
        let small = RgbaImage::from_pixel(16, 12, Rgba([20, 180, 90, 255]));
        let small_gif = encode_rgba(&small, ImageFormat::Gif);
        let out = shrink("image/gif", small_gif.clone()).unwrap();
        assert_eq!(out.media_type, "image/gif");
        assert_eq!(out.bytes, small_gif);

        let small_webp = encode_rgba(&small, ImageFormat::WebP);
        let out = shrink("image/webp", small_webp.clone()).unwrap();
        assert_eq!(out.media_type, "image/webp");
        assert_eq!(out.bytes, small_webp);

        let wide = RgbaImage::from_pixel(2400, 1200, Rgba([20, 180, 90, 255]));
        let out = shrink("image/gif", encode_rgba(&wide, ImageFormat::Gif)).unwrap();
        assert_eq!(out.media_type, "image/png");
        let decoded = image::load_from_memory(&out.bytes).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (2048, 1024));

        let out = shrink("image/webp", encode_rgba(&wide, ImageFormat::WebP)).unwrap();
        assert_eq!(out.media_type, "image/webp");
        let decoded = image::load_from_memory(&out.bytes).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (2048, 1024));

        // High-entropy WebP exceeding 3.5 MB falls back to JPEG.
        let noisy_webp = encode_rgba(&noise_rgba(1200, 1200), ImageFormat::WebP);
        assert!(noisy_webp.len() > MAX_IMAGE_BYTES);
        let out = shrink("image/webp", noisy_webp).unwrap();
        assert_eq!(out.media_type, "image/jpeg");
        assert!(out.bytes.len() <= MAX_IMAGE_BYTES);
    }

    #[test]
    fn exif_orientation_is_applied_and_cleared_for_jpeg_and_png() {
        // 16×8 image: top-left quadrant red, everything else blue (big enough for JPEG blocks).
        let base_rgb = RgbImage::from_fn(16, 8, |x, y| {
            if x < 8 && y < 4 {
                Rgb([255, 0, 0])
            } else {
                Rgb([0, 0, 255])
            }
        });
        // Orientation 6 = Rotate 90° CW: (16, 8) becomes (8, 16), top-left moves to top-right.
        let oriented_jpeg = jpeg_with_orientation(&base_rgb, 6);
        let out = shrink("image/jpeg", oriented_jpeg).unwrap();
        assert_eq!(out.media_type, "image/jpeg");
        assert_eq!(
            orientation_of(&out.bytes, ImageFormat::Jpeg),
            Orientation::NoTransforms
        );
        let decoded = image::load_from_memory_with_format(&out.bytes, ImageFormat::Jpeg)
            .unwrap()
            .to_rgb8();
        assert_eq!((decoded.width(), decoded.height()), (8, 16));
        let top_right = decoded.get_pixel(6, 2).0;
        let top_left = decoded.get_pixel(1, 2).0;
        assert!(top_right[0] > 180 && top_right[2] < 80, "{top_right:?}");
        assert!(top_left[2] > 180 && top_left[0] < 80, "{top_left:?}");

        let base_rgba = RgbaImage::from_fn(16, 8, |x, y| {
            if x < 8 && y < 4 {
                Rgba([255, 0, 0, 255])
            } else {
                Rgba([0, 0, 255, 255])
            }
        });
        let oriented_png = png_with_orientation(&base_rgba, 6);
        let out = shrink("image/png", oriented_png).unwrap();
        assert_eq!(out.media_type, "image/png");
        assert_eq!(
            orientation_of(&out.bytes, ImageFormat::Png),
            Orientation::NoTransforms
        );
        let decoded = image::load_from_memory_with_format(&out.bytes, ImageFormat::Png)
            .unwrap()
            .to_rgba8();
        assert_eq!((decoded.width(), decoded.height()), (8, 16));
        assert_eq!(decoded.get_pixel(6, 2).0, [255, 0, 0, 255]);
        assert_eq!(decoded.get_pixel(1, 2).0, [0, 0, 255, 255]);
    }

    #[test]
    fn corrupt_and_bomb_images_return_errors() {
        let corrupt =
            b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x03\0\0\0\x02\x08\x06\0\0\0\x01".to_vec();
        assert!(shrink("image/png", corrupt).is_err());

        // Exceeds MAX_DECODE_SIDE.
        assert!(shrink("image/png", png_with_dimensions(MAX_DECODE_SIDE + 1, 1)).is_err());

        // Within MAX_DECODE_SIDE (9000×9000) but RGBA = 324 MiB > MAX_DECODE_BYTES (256 MiB).
        assert!(shrink("image/png", png_with_dimensions(9_000, 9_000)).is_err());

        // Unsupported image format.
        assert!(shrink("image/avif", b"ftypavif".to_vec()).is_err());
        assert!(!is_supported("image/avif"));
        assert!(!is_supported("image/heic"));
        assert!(is_supported("image/tiff"));
        assert!(is_supported("image/bmp"));
    }
}
