use super::RasterizedPage;
use crate::asset_image;
use image::RgbaImage;
use refract_native::{
    pdf_raster::{PageRequest, portable},
    tex::RetainedPdf,
};
use std::io;

pub(super) use portable::{forget_cached_documents, read_retained_page_sizes as read_page_sizes};

pub(super) fn raster_retained_pdf(
    document: &RetainedPdf,
    request: PageRequest,
) -> io::Result<RasterizedPage> {
    build_frame(portable::render_retained(document, request)?)
}

fn build_frame(page: portable::Page) -> io::Result<RasterizedPage> {
    let layout = page.layout;
    let buffer = RgbaImage::from_raw(layout.pixel_width, layout.pixel_height, page.rgba)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "The PDF page bitmap is incomplete.",
            )
        })?;
    Ok(RasterizedPage {
        current: page.current,
        count: page.count,
        width: layout.width,
        height: layout.height,
        image: asset_image::frame_image(buffer),
    })
}
