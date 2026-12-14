//! Decode within limits on pixels as well as compressed bytes. A diff
//! displays each side in a box at most 480 × 220 points. Retain enough
//! resolution for high-DPI displays, with the original size for captions.

use std::io::Cursor;
use std::sync::Arc;

use gpui::RenderImage;
use image::{
    codecs::{gif::GifDecoder, webp::WebPDecoder},
    AnimationDecoder, DynamicImage, Frame, ImageDecoder, ImageError, ImageFormat, ImageReader,
    Limits, Rgba, RgbaImage,
};

use super::{image_io, Decoded, Format, Picture, Undrawable};

pub(super) const PREVIEW_SIDE: u32 = 2048;
const MAX_SIDE: u32 = 16_384;
const MAX_PIXELS: u64 = 24 << 20;
const MAX_FRAME_BYTES: u64 = 128 << 20;
const MAX_PLAYBACK_BYTES: usize = 32 << 20;
const MAX_FRAMES: usize = 256;

pub(super) fn dimensions((width, height): (u32, u32)) -> Result<(), Undrawable> {
    if width == 0 || height == 0 {
        Err(Undrawable::Corrupt)
    } else if width.max(height) > MAX_SIDE || u64::from(width) * u64::from(height) > MAX_PIXELS {
        Err(Undrawable::Dimensions)
    } else {
        Ok(())
    }
}

fn limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(MAX_FRAME_BYTES);
    limits
}

impl From<ImageError> for Undrawable {
    fn from(error: ImageError) -> Self {
        match error {
            ImageError::Limits(_) => Self::Dimensions,
            _ => Self::Corrupt,
        }
    }
}

impl Picture {
    pub(super) fn decode(&self) -> Result<Decoded, Undrawable> {
        let bytes = self.bytes.as_ref();
        match self.format {
            Format::System(uti) => {
                let (png, original) = image_io::png(bytes, uti)?;
                let mut output = still(&png, ImageFormat::Png)?;
                output.original = original;
                Ok(output)
            }
            Format::Raster(ImageFormat::Gif) => animation(GifDecoder::new(Cursor::new(bytes))?),
            Format::Raster(ImageFormat::WebP) => {
                let mut webp = WebPDecoder::new(Cursor::new(bytes))?;
                if webp.has_animation() {
                    let _ = webp.set_background_color(Rgba([0; 4]));
                    animation(webp)
                } else {
                    webp.set_limits(limits())?;
                    single(webp)
                }
            }
            Format::Raster(format) => still(bytes, format),
        }
    }
}

fn still(bytes: &[u8], format: ImageFormat) -> Result<Decoded, Undrawable> {
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(limits());
    single(reader.into_decoder()?)
}

fn single(mut decoder: impl ImageDecoder) -> Result<Decoded, Undrawable> {
    dimensions(decoder.dimensions())?;
    if decoder.total_bytes() > MAX_FRAME_BYTES {
        return Err(Undrawable::Dimensions);
    }
    let orientation = decoder.orientation()?;
    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    let original = (image.width(), image.height());
    let frame = Frame::new(scaled(image));
    Ok(finish(vec![frame], original, false))
}

fn scaled(image: DynamicImage) -> RgbaImage {
    if image.width().max(image.height()) > PREVIEW_SIDE {
        image.thumbnail(PREVIEW_SIDE, PREVIEW_SIDE).into_rgba8()
    } else {
        image.into_rgba8()
    }
}

fn animation<'a>(
    mut decoder: impl ImageDecoder + AnimationDecoder<'a>,
) -> Result<Decoded, Undrawable> {
    let original = decoder.dimensions();
    dimensions(original)?;
    decoder.set_limits(limits())?;
    // Large canvases require several compositing buffers for playback.
    // Even one displayed frame is useful, with the fallback labelled.
    if u64::from(original.0) * u64::from(original.1) * 4 > MAX_PLAYBACK_BYTES as u64 {
        let mut result = single(decoder)?;
        result.first_only = true;
        return Ok(result);
    }
    collect_frames(decoder.into_frames(), original, MAX_PLAYBACK_BYTES)
}

fn collect_frames(
    frames: impl Iterator<Item = image::ImageResult<Frame>>,
    original: (u32, u32),
    mut remaining: usize,
) -> Result<Decoded, Undrawable> {
    let mut kept = Vec::new();
    let mut first_only = false;
    for frame in frames {
        let frame = frame?;
        if frame.buffer().dimensions() != original {
            return Err(Undrawable::Corrupt);
        }
        // Charge full canvas bytes, even when retaining smaller previews,
        // to also bound the work on highly compressed animations.
        if kept.len() == MAX_FRAMES || frame.buffer().len() > remaining {
            kept.truncate(1);
            first_only = true;
            break;
        }
        remaining -= frame.buffer().len();
        let delay = frame.delay();
        let pixels = scaled(DynamicImage::ImageRgba8(frame.into_buffer()));
        kept.push(Frame::from_parts(pixels, 0, 0, delay));
    }
    if kept.is_empty() {
        return Err(Undrawable::Corrupt);
    }
    Ok(finish(kept, original, first_only))
}

fn finish(mut frames: Vec<Frame>, original: (u32, u32), first_only: bool) -> Decoded {
    // GPUI expects BGRA. Determine whether to paint a checkerboard
    // during the same pass, including frames with a transparent background.
    let mut opaque = true;
    for frame in &mut frames {
        for pixel in frame.buffer_mut().pixels_mut() {
            pixel.0.swap(0, 2);
            opaque &= pixel.0[3] == u8::MAX;
        }
    }
    Decoded {
        image: Arc::new(RenderImage::new(frames)),
        opaque,
        original,
        first_only,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_preserve_a_still_instead_of_looping_an_incomplete_animation() {
        let frame = Frame::new(RgbaImage::from_pixel(2, 2, Rgba([12, 45, 234, 128])));
        let mut read = 0;
        let frames = std::iter::repeat_with(|| {
            read += 1;
            Ok(frame.clone())
        });
        let sample = collect_frames(frames, (2, 2), 32).unwrap();
        assert_eq!(read, 3);
        assert!(sample.first_only);
        assert!(!sample.opaque);
        assert_eq!(sample.image.frame_count(), 1);
        assert_eq!(&sample.image.as_bytes(0).unwrap()[..4], &[234, 45, 12, 128]);
        let frames = std::iter::repeat_with(|| Ok(frame.clone()));
        let sample = collect_frames(frames, (2, 2), MAX_PLAYBACK_BYTES).unwrap();
        assert!(sample.first_only);
        assert_eq!(sample.image.frame_count(), 1);
    }

    #[test]
    fn orientation_and_color_survive_the_conversion_to_gpui_pixels() {
        use image::{ImageEncoder as _, RgbImage};

        let original = RgbImage::from_pixel(8, 16, image::Rgb([220, 80, 10]));
        let mut jpeg = Vec::new();
        let mut encoder = image::codecs::jpeg::JpegEncoder::new(&mut jpeg);
        // Little-endian TIFF with a single EXIF orientation tag, 90° clockwise.
        encoder
            .set_exif_metadata(
                b"II\x2a\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0".to_vec(),
            )
            .unwrap();
        encoder.encode_image(&original).unwrap();
        let picture = still(&jpeg, ImageFormat::Jpeg).unwrap();
        assert_eq!(picture.original, (16, 8));
        let frame = picture.image.size(0);
        assert_eq!((frame.width.0, frame.height.0), (16, 8));
        #[cfg(target_os = "macos")]
        {
            let (png, size) = image_io::png(&jpeg, "public.jpeg").unwrap();
            assert_eq!(size, (16, 8));
            assert_eq!(still(&png, ImageFormat::Png).unwrap().original, size);
        }
        for format in [ImageFormat::Tiff, ImageFormat::WebP, ImageFormat::Bmp] {
            let mut bytes = Cursor::new(Vec::new());
            original.write_to(&mut bytes, format).unwrap();
            let decoded = Picture::new(Format::Raster(format), bytes.into_inner())
                .decode()
                .unwrap();
            assert!(decoded.opaque);
            assert_eq!(decoded.original, (8, 16));
            assert_eq!(
                &decoded.image.as_bytes(0).unwrap()[..4],
                &[10, 80, 220, 255]
            );
        }
    }

    #[test]
    fn dimensions_survive_thumbnailing_and_oversized_sources_are_rejected() {
        let mut png = Cursor::new(Vec::new());
        RgbaImage::new(4096, 64)
            .write_to(&mut png, ImageFormat::Png)
            .unwrap();
        let scaled = still(png.get_ref(), ImageFormat::Png).unwrap();
        assert_eq!(scaled.original, (4096, 64));
        let size = scaled.image.size(0);
        assert_eq!((size.width.0, size.height.0), (2048, 32));
        assert!(!scaled.first_only);
        assert_eq!(dimensions((8192, 8192)), Err(Undrawable::Dimensions));
        assert_eq!(dimensions((0, 1)), Err(Undrawable::Corrupt));
        // Just the logical screen in the header, before reading any frames.
        let mut gif = include_bytes!("../fixtures/anim.gif").to_vec();
        gif[6..10].fill(0xff);
        assert_eq!(
            Picture::new(Format::Raster(ImageFormat::Gif), gif)
                .decode()
                .err(),
            Some(Undrawable::Dimensions)
        );
    }
}
