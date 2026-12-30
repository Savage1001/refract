use super::RasterizedPage;
use crate::asset_image;
use image::RgbaImage;
use refract_native::{
    pdf_raster::{PageRequest, PageSize, links::PdfLink, portable, text::TextPage},
    tex::RetainedPdf,
};
use std::io;

pub(super) use portable::forget_cached_documents;

/// The portable workers' live cache generation, captured when the
/// viewport schedules background work (see
/// `portable::read_retained_document_at`).
pub(super) fn cache_generation() -> u64 {
    portable::cache_generation()
}

/// Page sizes and links from one parse of the document (see
/// `portable::read_retained_document_at`).
pub(super) fn read_document_metadata(
    document: &RetainedPdf,
    generation: u64,
) -> (io::Result<Vec<PageSize>>, Vec<Vec<PdfLink>>) {
    match portable::read_retained_document_at(document, generation) {
        Ok((sizes, links)) => (Ok(sizes), links),
        Err(error) => (Err(error), Vec::new()),
    }
}

/// Preview render at a previously captured cache generation (see
/// `portable::cache_generation`): the captured generation is passed
/// all the way through `portable::render_retained_cancellable_at` into
/// the worker's queued-job check, so a render superseded while it
/// waited in the background pool is answered `Interrupted` instead of
/// dispatching at the live generation and re-caching the old document
/// (see `raster_retained_pdf_uncancellable` for the opposite policy).
/// No check-then-recapture happens here: a forget landing after the
/// capture is caught by the worker because the job still carries the
/// captured generation.
pub(super) fn raster_retained_pdf_at_generation(
    document: &RetainedPdf,
    request: PageRequest,
    generation: u64,
) -> io::Result<RasterizedPage> {
    build_frame(portable::render_retained_cancellable_at(
        document, request, generation,
    )?)
}

pub(super) fn raster_retained_pdf_cancellable(
    document: &RetainedPdf,
    request: PageRequest,
    generation: u64,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> io::Result<RasterizedPage> {
    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "superseded"));
    }
    raster_retained_pdf_at_generation(document, request, generation)
}

/// Asset page renders must survive the preview superseding its document,
/// so they never abort for staleness.
pub(super) fn raster_retained_pdf_uncancellable(
    document: &RetainedPdf,
    request: PageRequest,
) -> io::Result<RasterizedPage> {
    build_frame(portable::render_retained(document, request)?)
}

/// Page text from the same cached parsed document as the metadata and
/// renders above (see `portable::read_retained_text_at`).
pub(super) fn read_retained_text(
    document: &RetainedPdf,
    index: u32,
    generation: u64,
) -> io::Result<TextPage> {
    portable::read_retained_text_at(document, index, generation)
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
