use gpui::RenderImage;
use image::{
    AnimationDecoder, Frame, Frames, ImageDecoder, ImageFormat, ImageReader, Limits, RgbaImage,
    codecs::{gif::GifDecoder, png::PngDecoder, webp::WebPDecoder},
};
use refract_native::file_preview::ImageKind;
use std::{
    io::{self, Cursor},
    sync::{Arc, LazyLock},
};

const MAX_IMAGE_SIDE: u32 = 8192;
const MAX_PIXEL_BYTES: u64 = 64 * 1024 * 1024;
const MAX_ANIMATION_FRAMES: usize = 2000;

pub(super) fn decode(bytes: Vec<u8>, kind: ImageKind) -> io::Result<Arc<RenderImage>> {
    decode_image(bytes, kind, None)
}

#[cfg(windows)]
pub(super) fn decode_pdf_png(
    bytes: Vec<u8>,
    width: u32,
    height: u32,
) -> io::Result<Arc<RenderImage>> {
    let mut reader = ImageReader::with_format(Cursor::new(bytes), ImageFormat::Png);
    reader.limits(limits());
    let decoder = reader.into_decoder().map_err(io::Error::other)?;
    let (decoded_width, decoded_height) = decoder.dimensions();
    check_dimensions((decoded_width, decoded_height))?;
    let image = image::DynamicImage::from_decoder(decoder).map_err(io::Error::other)?;
    // WinRT's output dimensions can differ from the requested raster size.
    let image = if decoded_width > width || decoded_height > height {
        image.thumbnail(width, height)
    } else {
        image
    };
    Ok(frame_image(image.into_rgba8()))
}

pub(super) fn decode_thumbnail(
    bytes: Vec<u8>,
    kind: ImageKind,
    side: u32,
) -> io::Result<Arc<RenderImage>> {
    decode_image(bytes, kind, Some(side))
}

fn decode_image(
    bytes: Vec<u8>,
    kind: ImageKind,
    thumbnail_side: Option<u32>,
) -> io::Result<Arc<RenderImage>> {
    let cursor = Cursor::new(bytes.as_slice());
    let format = match kind {
        ImageKind::Svg => return render_svg(&bytes, thumbnail_side),
        ImageKind::Gif => {
            let mut gif = GifDecoder::new(cursor).map_err(io::Error::other)?;
            check_dimensions(gif.dimensions())?;
            gif.set_limits(limits()).map_err(io::Error::other)?;
            return animation(gif.into_frames(), thumbnail_side);
        }
        ImageKind::WebP => {
            let mut webp = WebPDecoder::new(cursor).map_err(io::Error::other)?;
            check_dimensions(webp.dimensions())?;
            webp.set_limits(limits()).map_err(io::Error::other)?;
            if webp.has_animation() {
                return animation(webp.into_frames(), thumbnail_side);
            }
            return decode_still(webp, thumbnail_side);
        }
        ImageKind::Png => {
            let mut png = PngDecoder::new(cursor).map_err(io::Error::other)?;
            check_dimensions(png.dimensions())?;
            png.set_limits(limits()).map_err(io::Error::other)?;
            if png.is_apng().map_err(io::Error::other)? {
                let png = png.apng().map_err(io::Error::other)?;
                return animation(png.into_frames(), thumbnail_side);
            }
            return decode_still(png, thumbnail_side);
        }
        ImageKind::Bmp => ImageFormat::Bmp,
        ImageKind::Jpeg => ImageFormat::Jpeg,
    };
    let mut reader = ImageReader::with_format(cursor, format);
    reader.limits(limits());
    decode_still(
        reader.into_decoder().map_err(io::Error::other)?,
        thumbnail_side,
    )
}

fn decode_still(
    mut decoder: impl ImageDecoder,
    thumbnail_side: Option<u32>,
) -> io::Result<Arc<RenderImage>> {
    check_dimensions(decoder.dimensions())?;
    let orientation = decoder.orientation().map_err(io::Error::other)?;
    let mut image = image::DynamicImage::from_decoder(decoder).map_err(io::Error::other)?;
    image.apply_orientation(orientation);
    let image = match thumbnail_side {
        Some(side) => image.thumbnail(side, side),
        None => image,
    };
    Ok(frame_image(image.into_rgba8()))
}

fn limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_SIDE);
    limits.max_image_height = Some(MAX_IMAGE_SIDE);
    limits.max_alloc = Some(MAX_PIXEL_BYTES);
    limits
}

fn check_dimensions((width, height): (u32, u32)) -> io::Result<u64> {
    let bytes = u64::from(width.min(MAX_IMAGE_SIDE)) * u64::from(height.min(MAX_IMAGE_SIDE)) * 4;
    if width > MAX_IMAGE_SIDE || height > MAX_IMAGE_SIDE || bytes == 0 || bytes > MAX_PIXEL_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Image dimensions exceed the preview limit",
        ));
    }
    Ok(bytes)
}

fn animation(frames: Frames<'_>, thumbnail_side: Option<u32>) -> io::Result<Arc<RenderImage>> {
    let mut decoded = Vec::new();
    let mut total = 0;
    for frame in frames {
        let mut frame = frame.map_err(io::Error::other)?;
        total += check_dimensions(frame.buffer().dimensions())?;
        if total > MAX_PIXEL_BYTES || decoded.len() == MAX_ANIMATION_FRAMES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Image animation exceeds the preview limit",
            ));
        }
        if let Some(side) = thumbnail_side {
            let delay = frame.delay();
            let buffer = image::DynamicImage::ImageRgba8(frame.into_buffer())
                .thumbnail(side, side)
                .into_rgba8();
            frame = Frame::from_parts(buffer, 0, 0, delay);
        }
        to_render_order(frame.buffer_mut());
        decoded.push(frame);
    }
    if decoded.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Image contains no frames",
        ));
    }
    Ok(Arc::new(RenderImage::new(decoded)))
}

pub(super) fn frame_image(mut buffer: RgbaImage) -> Arc<RenderImage> {
    to_render_order(&mut buffer);
    Arc::new(RenderImage::new([Frame::new(buffer)]))
}

fn to_render_order(buffer: &mut RgbaImage) {
    for pixel in buffer.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
}

fn render_svg(bytes: &[u8], thumbnail_side: Option<u32>) -> io::Result<Arc<RenderImage>> {
    use resvg::usvg;

    static FONTS: LazyLock<Arc<usvg::fontdb::Database>> = LazyLock::new(|| {
        let mut fonts = usvg::fontdb::Database::new();
        fonts.load_system_fonts();
        Arc::new(fonts)
    });
    let options = usvg::Options {
        image_href_resolver: usvg::ImageHrefResolver {
            resolve_string: Box::new(|_, _| None),
            ..Default::default()
        },
        fontdb: FONTS.clone(),
        ..Default::default()
    };
    let tree = usvg::Tree::from_data(bytes, &options).map_err(io::Error::other)?;
    let longest = tree.size().width().max(tree.size().height());
    let scale = match thumbnail_side {
        Some(side) => side as f32 / longest,
        None => 1.0_f32.min(4096. / longest),
    };
    render_svg_tree(&tree, scale)
}

pub(super) fn render_svg_icon(bytes: &[u8], pixels: f32) -> io::Result<Arc<RenderImage>> {
    let tree =
        resvg::usvg::Tree::from_data(bytes, &Default::default()).map_err(io::Error::other)?;
    render_svg_tree(
        &tree,
        pixels / tree.size().width().max(tree.size().height()),
    )
}

fn render_svg_tree(tree: &resvg::usvg::Tree, scale: f32) -> io::Result<Arc<RenderImage>> {
    use resvg::tiny_skia;

    let width = tree.size().width();
    let height = tree.size().height();
    let mut pixmap = tiny_skia::Pixmap::new(
        (width * scale).ceil() as u32,
        (height * scale).ceil() as u32,
    )
    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Invalid SVG dimensions"))?;
    resvg::render(
        tree,
        tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    let rgba: Vec<_> = pixmap
        .pixels()
        .iter()
        .flat_map(|pixel| {
            let pixel = pixel.demultiply();
            [pixel.red(), pixel.green(), pixel.blue(), pixel.alpha()]
        })
        .collect();
    let buffer = RgbaImage::from_raw(pixmap.width(), pixmap.height(), rgba)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Invalid SVG bitmap"))?;
    Ok(frame_image(buffer))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Delay, Rgba, codecs::gif::GifEncoder};

    #[test]
    fn scales_thumbnail_frames_without_losing_animation() {
        let mut bytes = Vec::new();
        {
            let mut encoder = GifEncoder::new(&mut bytes);
            for (pixel, milliseconds) in [([255, 0, 0, 255], 120), ([0, 255, 0, 255], 250)] {
                encoder
                    .encode_frame(Frame::from_parts(
                        RgbaImage::from_pixel(128, 64, Rgba(pixel)),
                        0,
                        0,
                        Delay::from_numer_denom_ms(milliseconds, 1),
                    ))
                    .unwrap();
            }
        }
        let thumbnail = decode_thumbnail(bytes, ImageKind::Gif, 64).unwrap();
        assert_eq!(thumbnail.frame_count(), 2);
        assert_eq!(thumbnail.size(0).width.0, 64);
        assert_eq!(thumbnail.size(0).height.0, 32);
        assert_eq!(thumbnail.delay(0).numer_denom_ms(), (120, 1));
        assert_eq!(thumbnail.delay(1).numer_denom_ms(), (250, 1));
        assert_eq!(thumbnail.as_bytes(0).unwrap()[..4], [0, 0, 255, 255]);
        assert_eq!(thumbnail.as_bytes(1).unwrap()[..4], [0, 255, 0, 255]);
    }
}
