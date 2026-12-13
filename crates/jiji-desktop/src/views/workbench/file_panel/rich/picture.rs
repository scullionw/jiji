use std::io::Cursor;
use std::sync::{Arc, OnceLock};

use gpui::RenderImage;
use image::{Frame, ImageReader, Limits, RgbaImage};
use resvg::{tiny_skia, usvg};

use super::MAX_BYTES;

const WIDTH: u32 = 2048;
const HEIGHT: u32 = 1536;

pub(super) fn read(bytes: &[u8], svg: bool) -> Option<Arc<RenderImage>> {
    let mut rgba = if svg { vector(bytes)? } else { raster(bytes)? };
    for p in rgba.pixels_mut() {
        p.0.swap(0, 2);
    }
    Some(Arc::new(RenderImage::new([Frame::new(rgba)])))
}

fn raster(bytes: &[u8]) -> Option<RgbaImage> {
    let reader = || {
        ImageReader::new(Cursor::new(bytes))
            .with_guessed_format()
            .ok()
    };
    let (width, height) = reader()?.into_dimensions().ok()?;
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > 16_777_216 {
        return None;
    }
    let mut reader = reader()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(16384);
    limits.max_image_height = Some(16384);
    limits.max_alloc = Some(96 * 1024 * 1024);
    reader.limits(limits);
    let image = reader.decode().ok()?;
    Some(if width > WIDTH || height > HEIGHT {
        image.thumbnail(WIDTH, HEIGHT).into_rgba8()
    } else {
        image.into_rgba8()
    })
}

fn vector(bytes: &[u8]) -> Option<RgbaImage> {
    if bytes.len() > MAX_BYTES / 2 {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    let xml = roxmltree::Document::parse_with_options(
        text,
        roxmltree::ParsingOptions {
            nodes_limit: 10_000,
            allow_dtd: false,
            ..Default::default()
        },
    )
    .ok()?;
    // Restrict recursive references and effects before the rasterizer runs.
    // A small document can otherwise request an enormous intermediate image.
    let mut has_text = false;
    for node in xml.descendants().filter(|n| n.is_element()) {
        if node.ancestors().take(65).count() > 64 {
            return None;
        }
        match node.tag_name().name() {
            "use" | "filter" | "pattern" | "mask" | "foreignObject" | "script" | "image"
            | "marker" => return None,
            "text" => has_text = true,
            _ => {}
        }
    }
    let mut options = usvg::Options {
        image_href_resolver: usvg::ImageHrefResolver {
            resolve_string: Box::new(|_, _| None),
            resolve_data: Box::new(|_, _, _| None),
        },
        ..usvg::Options::default()
    };
    if has_text {
        static FONTS: OnceLock<Arc<usvg::fontdb::Database>> = OnceLock::new();
        options.fontdb = FONTS
            .get_or_init(|| {
                let mut fonts = usvg::fontdb::Database::new();
                fonts.load_system_fonts();
                Arc::new(fonts)
            })
            .clone();
    }
    let tree = usvg::Tree::from_str(text, &options).ok()?;
    let size = tree.size();
    let scale = (WIDTH as f32 / size.width())
        .min(HEIGHT as f32 / size.height())
        .min(3.);
    let w = (size.width() * scale).ceil().clamp(1., WIDTH as f32) as u32;
    let h = (size.height() * scale).ceil().clamp(1., HEIGHT as f32) as u32;
    let mut pixels = tiny_skia::Pixmap::new(w, h)?;
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(scale, scale),
        &mut pixels.as_mut(),
    );
    let rgba = pixels
        .pixels()
        .iter()
        .flat_map(|p| {
            let c = p.demultiply();
            [c.red(), c.green(), c.blue(), c.alpha()]
        })
        .collect();
    RgbaImage::from_raw(w, h, rgba)
}
