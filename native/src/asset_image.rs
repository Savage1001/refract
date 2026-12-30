use gpui::RenderImage;
use image::{
    AnimationDecoder, Frame, Frames, ImageDecoder, ImageFormat, ImageReader, Limits, RgbaImage,
    codecs::{gif::GifDecoder, png::PngDecoder, webp::WebPDecoder},
    imageops::FilterType,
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
pub(super) fn decode_pdf_bmp(
    bytes: impl AsRef<[u8]>,
    width: u32,
    height: u32,
) -> io::Result<Arc<RenderImage>> {
    let bytes = bytes.as_ref();
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "Invalid PDF BMP image");
    if width == 0 || height == 0 {
        return Err(invalid());
    }
    check_dimensions((width, height))?;
    // BITMAPFILEHEADER (14 bytes) plus at least BITMAPINFOHEADER (40).
    if bytes.len() < 54 || &bytes[0..2] != b"BM" {
        return Err(invalid());
    }
    let data_offset = le_u32(bytes, 10) as usize;
    let dib_size = le_u32(bytes, 14);
    let raw_width = le_i32(bytes, 18);
    let raw_height = le_i32(bytes, 22);
    let planes = le_u16(bytes, 26);
    let bits_per_pixel = le_u16(bytes, 28);
    let compression = le_u32(bytes, 30);
    // Anything beyond the uncompressed 24/32bpp layout WinRT emits (a core
    // header, palette, or RLE compression) goes through the BMP decoder
    // instead; either way there is no compression format to inflate.
    if dib_size < 40 || raw_width <= 0 || raw_height == 0 || planes != 1 || compression != 0 {
        return decode_pdf_bmp_fallback(bytes, width, height);
    }
    let bytes_per_pixel: u32 = match bits_per_pixel {
        24 => 3,
        32 => 4,
        _ => return decode_pdf_bmp_fallback(bytes, width, height),
    };
    let source_width = raw_width as u32;
    let source_height = raw_height.unsigned_abs();
    check_dimensions((source_width, source_height))?;
    let top_down = raw_height < 0;
    let row_stride = (u64::from(source_width) * u64::from(bytes_per_pixel)).div_ceil(4) * 4;
    let pixel_bytes = row_stride
        .checked_mul(u64::from(source_height))
        .ok_or_else(invalid)?;
    let header_end = 14u64 + u64::from(dib_size);
    let end = (data_offset as u64)
        .checked_add(pixel_bytes)
        .ok_or_else(invalid)?;
    if (data_offset as u64) < header_end || end > bytes.len() as u64 {
        return Err(invalid());
    }
    // Rows are bottom-up unless the height is negative. Copy them into
    // top-down BGRA, GPUI's render order, adding alpha for 24bpp images
    // and treating a zero alpha byte as opaque (WinRT's BMP writer can
    // leave it reserved, and PDF pages render opaque).
    let stride = row_stride as usize;
    let bgra = if bytes_per_pixel == 4 {
        // Convert directly from the WinRT buffer into the final allocation.
        // Both row directions have contiguous, unpadded BGRA pixels. Copy
        // each row in full then patch reserved zero alpha in L1 cache; for
        // large pages, parallelize across cores so first-touch page faults
        // and copies overlap.
        let src = &bytes[data_offset..end as usize];
        let total_bytes = pixel_bytes as usize;
        let row_count = source_height as usize;
        let mut pixels = vec![0u8; total_bytes];
        let copy_row = |row_idx: usize, dst_row: &mut [u8]| {
            let src_row_idx = if top_down {
                row_idx
            } else {
                row_count - 1 - row_idx
            };
            let start = src_row_idx * stride;
            dst_row.copy_from_slice(&src[start..start + stride]);
            fix_bgra_alpha_row(dst_row);
        };
        if total_bytes >= 4 * 1024 * 1024 {
            use rayon::prelude::*;
            let band_rows = 64usize;
            let band_bytes = band_rows * stride;
            pixels
                .par_chunks_mut(band_bytes)
                .enumerate()
                .for_each(|(band_idx, band)| {
                    let base_row = band_idx * band_rows;
                    for (offset, dst_row) in band.chunks_exact_mut(stride).enumerate() {
                        copy_row(base_row + offset, dst_row);
                    }
                });
        } else {
            for (row_idx, dst_row) in pixels.chunks_exact_mut(stride).enumerate() {
                copy_row(row_idx, dst_row);
            }
        }
        pixels
    } else {
        let mut pixels = Vec::with_capacity(source_width as usize * source_height as usize * 4);
        for row in 0..source_height {
            let source_row = if top_down {
                row
            } else {
                source_height - 1 - row
            };
            let start = data_offset + source_row as usize * stride;
            let row = &bytes[start..start + source_width as usize * 3];
            for &[b, g, r] in row.as_chunks::<3>().0 {
                pixels.extend_from_slice(&[b, g, r, 255]);
            }
        }
        pixels
    };
    let buffer = RgbaImage::from_raw(source_width, source_height, bgra).ok_or_else(invalid)?;
    // Thumbnail filtering averages channels independently. Keep the BGRA
    // order even when WinRT's second attempt still exceeds the target.
    if source_width > width || source_height > height {
        let image = image::DynamicImage::ImageRgba8(buffer).thumbnail(width, height);
        return Ok(frame_image_bgra(image.into_rgba8()));
    }
    Ok(frame_image_bgra(buffer))
}

#[cfg(windows)]
fn fix_bgra_alpha_row(row: &mut [u8]) {
    const ALPHA_MASK: u64 = 0xFF00_0000_FF00_0000;
    let (pairs, rem) = row.as_chunks_mut::<8>();
    for pair in pairs {
        let v = u64::from_le_bytes(*pair);
        let alpha = v & ALPHA_MASK;
        if alpha == ALPHA_MASK {
            continue;
        }
        if (alpha & 0xFF00_0000) == 0 {
            pair[3] = 255;
        }
        if (alpha & 0xFF00_0000_0000_0000) == 0 {
            pair[7] = 255;
        }
    }
    for pixel in rem.as_chunks_mut::<4>().0 {
        if pixel[3] == 0 {
            pixel[3] = 255;
        }
    }
}

#[cfg(windows)]
fn decode_pdf_bmp_fallback(bytes: &[u8], width: u32, height: u32) -> io::Result<Arc<RenderImage>> {
    let mut reader = ImageReader::with_format(Cursor::new(bytes), ImageFormat::Bmp);
    reader.limits(limits());
    let decoder = reader.into_decoder().map_err(io::Error::other)?;
    let (decoded_width, decoded_height) = decoder.dimensions();
    check_dimensions((decoded_width, decoded_height))?;
    let image = image::DynamicImage::from_decoder(decoder).map_err(io::Error::other)?;
    let image = if decoded_width > width || decoded_height > height {
        image.thumbnail(width, height)
    } else {
        image
    };
    Ok(frame_image(image.into_rgba8()))
}

#[cfg(windows)]
fn le_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

#[cfg(windows)]
fn le_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

#[cfg(windows)]
fn le_i32(bytes: &[u8], offset: usize) -> i32 {
    i32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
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
        Some(side) => return Ok(frame_image(thumbnail_buffer(image, side))),
        None => image,
    };
    Ok(frame_image(image.into_rgba8()))
}

/// Downscale for a thumbnail preview. Triangle is the cheap proper
/// filter and is adequate at sidebar thumbnail sizes, unlike the
/// heavier Lanczos/Catmull-Rom filters meant for full-size previews.
/// Never upscale: an image that already fits is returned as-is.
fn thumbnail_buffer(image: image::DynamicImage, side: u32) -> RgbaImage {
    if image.width() <= side && image.height() <= side {
        return image.into_rgba8();
    }
    image.resize(side, side, FilterType::Triangle).into_rgba8()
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
            let buffer =
                thumbnail_buffer(image::DynamicImage::ImageRgba8(frame.into_buffer()), side);
            frame = Frame::from_parts(buffer, 0, 0, delay);
        }
        to_render_order(frame.buffer_mut());
        decoded.push(frame);
        if thumbnail_side.is_some() {
            // Thumbnails are static previews; the full-size decode keeps
            // the animation. Never decode (or downscale) past the first
            // frame just to draw a sidebar-sized icon.
            break;
        }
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

/// Like `frame_image`, for a buffer whose bytes are already in GPUI's
/// BGRA render order (the direct PDF BMP and SVG paths) and must not
/// be swapped. Unconditional because the SVG path uses it on every
/// platform, not only Windows.
pub(crate) fn frame_image_bgra(buffer: RgbaImage) -> Arc<RenderImage> {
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
    // Emit GPUI's BGRA render order directly so the image needs no
    // second pass swapping R and B (`frame_image`).
    let bgra: Vec<_> = pixmap
        .pixels()
        .iter()
        .flat_map(|pixel| {
            let pixel = pixel.demultiply();
            [pixel.blue(), pixel.green(), pixel.red(), pixel.alpha()]
        })
        .collect();
    let buffer = RgbaImage::from_raw(pixmap.width(), pixmap.height(), bgra)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Invalid SVG bitmap"))?;
    Ok(frame_image_bgra(buffer))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Delay, Rgba, codecs::gif::GifEncoder};

    #[test]
    fn thumbnail_decodes_only_the_first_frame() {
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
        let thumbnail = decode_thumbnail(bytes.clone(), ImageKind::Gif, 64).unwrap();
        assert_eq!(thumbnail.frame_count(), 1);
        assert_eq!(thumbnail.size(0).width.0, 64);
        assert_eq!(thumbnail.size(0).height.0, 32);
        assert_eq!(thumbnail.delay(0).numer_denom_ms(), (120, 1));
        assert_eq!(thumbnail.as_bytes(0).unwrap()[..4], [0, 0, 255, 255]);

        // The full-size decode still keeps the animation.
        let full = decode(bytes, ImageKind::Gif).unwrap();
        assert_eq!(full.frame_count(), 2);
        assert_eq!(full.delay(1).numer_denom_ms(), (250, 1));
        assert_eq!(full.as_bytes(1).unwrap()[..4], [0, 255, 0, 255]);
    }

    #[test]
    fn thumbnail_animation_never_polls_past_the_first_frame() {
        let first = Frame::from_parts(
            RgbaImage::from_pixel(128, 64, Rgba([255, 0, 0, 255])),
            0,
            0,
            Delay::from_numer_denom_ms(120, 1),
        );
        let frames = Frames::new(Box::new(
            std::iter::once(Ok::<_, image::ImageError>(first)).chain(std::iter::repeat_with(
                || panic!("thumbnail decoding polled past the first frame"),
            )),
        ));
        let thumbnail = animation(frames, Some(64)).unwrap();
        assert_eq!(thumbnail.frame_count(), 1);
        assert_eq!(thumbnail.size(0).width.0, 64);
        assert_eq!(thumbnail.size(0).height.0, 32);
        assert_eq!(thumbnail.as_bytes(0).unwrap()[..4], [0, 0, 255, 255]);
    }

    #[test]
    fn renders_svg_pixels_directly_in_bgra_order() {
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="2" height="1"><rect width="1" height="1" fill="#ff0000"/><rect x="1" width="1" height="1" fill="#0000ff"/></svg>"##;
        let image = decode(svg.to_vec(), ImageKind::Svg).unwrap();
        // Red then blue, in GPUI's BGRA render order.
        assert_eq!(image.as_bytes(0).unwrap(), [0, 0, 255, 255, 255, 0, 0, 255]);
    }

    #[cfg(windows)]
    fn bmp_bytes(width: u32, height: i32, bits_per_pixel: u16, pixels: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0; 54];
        bytes[0] = b'B';
        bytes[1] = b'M';
        bytes[2..6].copy_from_slice(&((54 + pixels.len()) as u32).to_le_bytes());
        bytes[10..14].copy_from_slice(&54u32.to_le_bytes());
        bytes[14..18].copy_from_slice(&40u32.to_le_bytes());
        bytes[18..22].copy_from_slice(&width.to_le_bytes());
        bytes[22..26].copy_from_slice(&height.to_le_bytes());
        bytes[26..28].copy_from_slice(&1u16.to_le_bytes());
        bytes[28..30].copy_from_slice(&bits_per_pixel.to_le_bytes());
        bytes.extend_from_slice(pixels);
        bytes
    }

    #[test]
    #[cfg(windows)]
    fn converts_pdf_bmp_rows_directly_to_bgra() {
        // 32bpp, top-down (negative height): red, green / blue, white with
        // a reserved zero alpha byte that must become opaque.
        let top_down = bmp_bytes(
            2,
            -2,
            32,
            &[
                0, 0, 255, 255, // red in BGR(A)
                0, 255, 0, 255, // green
                255, 0, 0, 255, // blue
                255, 255, 255, 0, // white, reserved alpha
            ],
        );
        let image = decode_pdf_bmp(top_down, 2, 2).unwrap();
        assert_eq!((image.size(0).width.0, image.size(0).height.0), (2, 2));
        assert_eq!(
            image.as_bytes(0).unwrap(),
            [
                0, 0, 255, 255, 0, 255, 0, 255, 255, 0, 0, 255, 255, 255, 255, 255
            ]
        );

        // Bottom-up with an odd row count, including nonzero alpha.
        let rows = bmp_bytes(1, 3, 32, &[1, 2, 3, 0, 4, 5, 6, 128, 7, 8, 9, 255]);
        let image = decode_pdf_bmp(rows, 1, 3).unwrap();
        assert_eq!(
            image.as_bytes(0).unwrap(),
            [7, 8, 9, 255, 4, 5, 6, 128, 1, 2, 3, 255]
        );
        // 24bpp with a padded row stride: stored blue, red in BGR must
        // become BGRA blue, red with an opaque alpha channel added.
        let bottom_up = bmp_bytes(2, 1, 24, &[255, 0, 0, 0, 0, 255, 0, 0]);
        let image = decode_pdf_bmp(bottom_up, 2, 1).unwrap();
        assert_eq!(image.as_bytes(0).unwrap(), [255, 0, 0, 255, 0, 0, 255, 255]);
    }

    #[test]
    #[cfg(windows)]
    fn downscales_oversized_pdf_bmp_in_bgra_order() {
        // Distinct colors + mixed zero/opaque alpha: zero alpha must become
        // opaque before thumbnail averaging so the downscaled alpha stays 255.
        let bmp = bmp_bytes(
            2,
            2,
            32,
            &[
                50, 60, 70, 255, 50, 60, 70, 255, // bottom row
                10, 20, 30, 0, 10, 20, 30, 0, // top row
            ],
        );
        let image = decode_pdf_bmp(bmp, 1, 1).unwrap();
        assert_eq!((image.size(0).width.0, image.size(0).height.0), (1, 1));
        assert_eq!(image.as_bytes(0).unwrap(), [30, 40, 50, 255]);
    }

    #[test]
    #[cfg(windows)]
    fn validates_pixel_bounds_before_moving_pdf_rows() {
        let mut bytes = bmp_bytes(1, 2, 32, &[1, 2, 3, 0, 4, 5, 6, 200]);
        // A V5 header extends beyond the standard 54-byte prefix.
        bytes[14..18].copy_from_slice(&124u32.to_le_bytes());
        assert!(decode_pdf_bmp(bytes.clone(), 1, 2).is_err());
        bytes.splice(54..54, [0; 84]);
        bytes[2..6].copy_from_slice(&146u32.to_le_bytes());
        bytes[10..14].copy_from_slice(&138u32.to_le_bytes());
        let image = decode_pdf_bmp(bytes.clone(), 1, 2).unwrap();
        assert_eq!(image.as_bytes(0).unwrap(), [4, 5, 6, 200, 1, 2, 3, 255]);
        bytes.pop();
        assert!(decode_pdf_bmp(bytes, 1, 2).is_err());
    }

    #[test]
    fn thumbnail_buffer_never_upscales_small_images() {
        let small =
            image::DynamicImage::ImageRgba8(RgbaImage::from_pixel(32, 16, Rgba([255, 0, 0, 255])));
        let buffer = thumbnail_buffer(small, 64);
        assert_eq!(buffer.dimensions(), (32, 16));
        assert_eq!(buffer.as_raw()[..4], [255, 0, 0, 255]);

        let large =
            image::DynamicImage::ImageRgba8(RgbaImage::from_pixel(128, 64, Rgba([255, 0, 0, 255])));
        let buffer = thumbnail_buffer(large, 64);
        assert_eq!(buffer.dimensions(), (64, 32));
    }
}
