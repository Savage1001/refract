use crate::asset_image::frame_image;
use gpui::{Pixels, RenderImage, px};
use image::RgbaImage;
use katex_native::{Color, katex::KatexContext, layout, raster::rasterize};
use std::sync::Arc;

const SCALE: f64 = 2.0;

#[derive(Clone)]
pub(super) struct MathImage {
    pub image: Arc<RenderImage>,
    pub width: Pixels,
    pub height: Pixels,
    pub depth: Pixels,
}

pub(super) fn render(
    context: &KatexContext,
    tex: &str,
    display: bool,
    font_size: f64,
    color: u32,
) -> Option<MathImage> {
    let layout = layout(context, tex, display).ok()?;
    let font = font_size * SCALE;
    let width = layout.width * font;
    let height = (layout.height + layout.depth) * font;
    if !(0.0..=4096.0).contains(&width) || !(0.0..=1024.0).contains(&height) {
        return None;
    }
    let [_, r, g, b] = color.to_be_bytes();
    let pixels = rasterize(&layout, font, Color { r, g, b, a: 255 })?;
    let buffer = RgbaImage::from_raw(pixels.width, pixels.height, pixels.rgba)?;
    Some(MathImage {
        image: frame_image(buffer),
        width: px(pixels.width as f32 / SCALE as f32),
        height: px(pixels.height as f32 / SCALE as f32),
        depth: px((layout.depth * font_size) as f32),
    })
}
