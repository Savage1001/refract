use super::RasterizedPage;
use crate::asset_image;
use image::RgbaImage;
use refract_native::{
    pdf_raster::{PageRequest, PageSize, links::PdfLink, portable, text::TextPage},
    tex::RetainedPdf,
};
use std::io;

pub(super) use portable::forget_cached_documents;

/// Page sizes and links from one parse of the document (see
/// `portable::read_retained_document`).
pub(super) fn read_document_metadata(
    document: &RetainedPdf,
) -> (io::Result<Vec<PageSize>>, Vec<Vec<PdfLink>>) {
    match portable::read_retained_document(document) {
        Ok((sizes, links)) => (Ok(sizes), links),
        Err(error) => (Err(error), Vec::new()),
    }
}

/// Viewport page renders abort when superseded while queued, so a busy
/// worker never rasterizes a page the preview has moved past.
pub(super) fn raster_retained_pdf(
    document: &RetainedPdf,
    request: PageRequest,
) -> io::Result<RasterizedPage> {
    build_frame(portable::render_retained_cancellable(document, request)?)
}

/// Asset page renders must survive the preview superseding its document,
/// so they never abort for staleness.
pub(super) fn raster_retained_pdf_uncancellable(
    document: &RetainedPdf,
    request: PageRequest,
) -> io::Result<RasterizedPage> {
    build_frame(portable::render_retained(document, request)?)
}

/// Portable renders never abort on a cache forget (a superseded job
/// renders through a scoped parse), so the uncancellable entry point
/// is the same render.
pub(super) fn raster_retained_pdf_uncancellable(
    document: &RetainedPdf,
    request: PageRequest,
) -> io::Result<RasterizedPage> {
    raster_retained_pdf(document, request)
}

/// Page text from the same cached parsed document as the metadata and
/// renders above (see `portable::read_retained_text`).
pub(super) fn read_retained_text(document: &RetainedPdf, index: u32) -> io::Result<TextPage> {
    portable::read_retained_text(document, index)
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
