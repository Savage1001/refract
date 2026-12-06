use super::{MAX_PDF_PAGES, PageLayout, PageRequest, PageSize, page_layout};
use crate::tex::RetainedPdf;
use hayro::{
    RenderCache, RenderSettings,
    hayro_interpret::{InterpreterSettings, util::TransformExt},
    hayro_syntax::{Pdf, PdfData},
    kurbo::Affine,
    render_into,
    vello_cpu::{
        Pixmap, RasterizerSettings, RenderContext, Resources, TargetInit,
        color::palette::css::WHITE, peniko::ImageAlphaType,
    },
};
use std::{io, panic::AssertUnwindSafe};

pub struct Page {
    pub current: u32,
    pub count: u32,
    pub layout: PageLayout,
    pub rgba: Vec<u8>,
}

pub fn read_retained_page_sizes(document: &RetainedPdf) -> io::Result<Vec<PageSize>> {
    read_page_sizes_from_data(document.pdf_data()?)
}

fn read_page_sizes_from_data(data: PdfData) -> io::Result<Vec<PageSize>> {
    // The mapped or buffered input is immutable. Parser state is local to the operation.
    std::panic::catch_unwind(AssertUnwindSafe(move || read_sizes(data))).unwrap_or_else(|_| {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Couldn’t open PDF.",
        ))
    })
}

fn read_sizes(data: PdfData) -> io::Result<Vec<PageSize>> {
    let pdf = open_pdf(data)?;
    if pdf.pages().len() > MAX_PDF_PAGES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "The PDF has too many pages to preview.",
        ));
    }
    Ok(pdf
        .pages()
        .iter()
        .map(|page| {
            let (width, height) = page.render_dimensions();
            PageSize {
                width: f64::from(width),
                height: f64::from(height),
            }
        })
        .collect())
}

pub fn render_retained(document: &RetainedPdf, request: PageRequest) -> io::Result<Page> {
    render_data(document.pdf_data()?, request)
}

fn render_data(data: PdfData, request: PageRequest) -> io::Result<Page> {
    // The mapped or buffered input is immutable. Parser state is local to the operation.
    std::panic::catch_unwind(AssertUnwindSafe(move || render(data, request))).unwrap_or_else(|_| {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Couldn’t render this PDF page.",
        ))
    })
}

fn open_pdf(data: PdfData) -> io::Result<Pdf> {
    Pdf::new(data).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Couldn’t open PDF. {error:?}"),
        )
    })
}

fn render(data: PdfData, request: PageRequest) -> io::Result<Page> {
    let pdf = open_pdf(data)?;
    let pages = pdf.pages();
    let count = u32::try_from(pages.len()).map_err(io::Error::other)?;
    if count == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "The PDF has no pages.",
        ));
    }
    let current = request.index.min(count - 1);
    let page = &pages[current as usize];
    let (point_width, point_height) = page.render_dimensions();
    let (point_width, point_height) = (f64::from(point_width), f64::from(point_height));
    let layout = page_layout(point_width, point_height, request)?;
    let width = layout.pixel_width as u16;
    let height = layout.pixel_height as u16;
    let transform = Affine::scale_non_uniform(
        f64::from(width) / point_width,
        f64::from(height) / point_height,
    ) * page.initial_transform(true).to_kurbo();
    let mut context = RenderContext::new(width, height);
    render_into(
        page,
        &RenderCache::new(),
        &InterpreterSettings::default(),
        &RenderSettings::default(),
        &mut context,
        transform,
    );
    context.flush();
    let mut pixmap = Pixmap::new(width, height);
    context.render_with(
        &mut pixmap,
        &mut Resources::default(),
        RasterizerSettings {
            target_init: TargetInit::Clear(WHITE),
            ..Default::default()
        },
    );
    Ok(Page {
        current,
        count,
        layout,
        rgba: pixmap.take_rgba8(ImageAlphaType::Alpha),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tex::disk_pdf_fixture;
    use std::sync::Arc;

    fn fixture() -> Arc<Vec<u8>> {
        let content = "1 0 0 rg\n10 20 100 190 re f\n";
        let objects: [String; _] = [
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 200] /Resources << >> /Contents 5 0 R >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /CropBox [10 20 110 210] /Rotate 90 /Resources << >> /Contents 5 0 R >>".into(),
            format!("<< /Length {} >>\nstream\n{content}endstream", content.len()),
        ];
        Arc::new(crate::pdf_test_fixture::document(&objects))
    }

    #[test]
    fn renders_the_requested_page_with_crop_and_rotation() {
        let pdf = fixture();
        let disk = disk_pdf_fixture(pdf.as_slice()).unwrap();
        let sizes = read_retained_page_sizes(&disk).unwrap();
        assert_eq!(sizes.len(), 2);
        assert_eq!((sizes[0].width, sizes[0].height), (400., 200.));
        assert_eq!((sizes[1].width, sizes[1].height), (190., 100.));
        let first =
            render_retained(&RetainedPdf::Bytes(pdf), PageRequest::project_file(0)).unwrap();
        assert_eq!((first.current, first.count), (0, 2));
        assert_eq!((first.layout.width, first.layout.height), (400., 200.));
        assert_eq!(&first.rgba[..4], &[255, 255, 255, 255]);
        let last = render_retained(&disk, PageRequest::project_file(99)).unwrap();
        assert_eq!((last.current, last.count), (1, 2));
        assert_eq!((last.layout.width, last.layout.height), (190., 100.));
        let (width, height) = (last.layout.pixel_width, last.layout.pixel_height);
        let center = ((height / 2 * width + width / 2) * 4) as usize;
        assert_eq!(&last.rgba[center..center + 4], &[255, 0, 0, 255]);
        assert!(
            render_retained(
                &RetainedPdf::Bytes(Arc::new(b"not a PDF".to_vec())),
                PageRequest::project_file(0)
            )
            .is_err()
        );
    }
}
