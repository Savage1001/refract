use super::{PageRequest, RasterizedPage, io};
use crate::asset_image;
use refract_native::{
    pdf_raster::{PageSize, page_layout},
    tex::RetainedPdf,
};
use std::{path::Path, sync::Arc, thread};
use windows::{
    Data::Pdf::{PdfDocument, PdfPage, PdfPageRenderOptions},
    Graphics::Imaging::BitmapEncoder,
    Storage::{
        StorageFile,
        Streams::{DataReader, DataWriter, InMemoryRandomAccessStream},
    },
    Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize},
    core::{HRESULT, HSTRING},
};

const RPC_E_CHANGED_MODE: HRESULT = HRESULT(0x8001_0106u32 as i32);

pub(super) fn read_page_sizes(document: &RetainedPdf) -> io::Result<Vec<PageSize>> {
    with_pdf(document, page_sizes)
}

fn page_sizes(pdf: &PdfDocument) -> io::Result<Vec<PageSize>> {
    let read = || -> windows::core::Result<Vec<PageSize>> {
        (0..pdf.PageCount()?)
            .map(|index| {
                let size = pdf.GetPage(index)?.Size()?;
                Ok(PageSize {
                    width: f64::from(size.Width) * 72. / 96.,
                    height: f64::from(size.Height) * 72. / 96.,
                })
            })
            .collect()
    };
    read().map_err(io::Error::other)
}

pub(crate) fn render_asset_page(bytes: Arc<Vec<u8>>, index: u32) -> io::Result<RasterizedPage> {
    raster_pdf_bytes(bytes, PageRequest::project_file(index))
}

pub(crate) fn raster_pdf_bytes(
    bytes: Arc<Vec<u8>>,
    request: PageRequest,
) -> io::Result<RasterizedPage> {
    raster_retained_pdf(&RetainedPdf::Bytes(bytes), request)
}

pub(super) fn raster_retained_pdf(
    document: &RetainedPdf,
    request: PageRequest,
) -> io::Result<RasterizedPage> {
    with_pdf(document, |document| {
        render_document(document, request)
            .map_err(|error| io::Error::other(format!("Couldn’t render PDF page. {error}")))
    })
}

fn with_pdf<T: Send>(
    document: &RetainedPdf,
    operation: impl FnOnce(&PdfDocument) -> io::Result<T> + Send,
) -> io::Result<T> {
    with_mta(|| match document {
        RetainedPdf::Bytes(bytes) => {
            let (_stream, pdf) = open_stream(bytes).map_err(io::Error::other)?;
            operation(&pdf)
        }
        RetainedPdf::File(file) => operation(&open_file(file.path())?),
    })
}

fn open_file(path: &Path) -> io::Result<PdfDocument> {
    // WinRT requires an absolute Windows path with backslashes.
    let path = dunce::canonicalize(path)?;
    let path = HSTRING::from(path.as_os_str());
    let load = || -> windows::core::Result<PdfDocument> {
        let file = StorageFile::GetFileFromPathAsync(&path)?.get()?;
        PdfDocument::LoadFromFileAsync(&file)?.get()
    };
    load().map_err(io::Error::other)
}

fn open_stream(bytes: &[u8]) -> windows::core::Result<(InMemoryRandomAccessStream, PdfDocument)> {
    let stream = InMemoryRandomAccessStream::new()?;
    let writer = DataWriter::CreateDataWriter(&stream.GetOutputStreamAt(0)?)?;
    writer.WriteBytes(bytes)?;
    if writer.StoreAsync()?.get()? as usize != bytes.len() {
        return Err(windows::core::Error::new(
            HRESULT(0x80070026_u32 as i32),
            "The input PDF stream is incomplete.",
        ));
    }
    writer.DetachStream()?;
    stream.Seek(0)?;
    let document = PdfDocument::LoadFromStreamAsync(&stream)?.get()?;
    Ok((stream, document))
}

fn render_document(
    document: &PdfDocument,
    request: PageRequest,
) -> Result<RasterizedPage, Box<dyn std::error::Error>> {
    let count = document.PageCount()?;
    if count == 0 {
        return Err("The PDF has no pages.".into());
    }
    let current = request.index.min(count - 1);
    let page = document.GetPage(current)?;
    let size = page.Size()?;
    let point_width = f64::from(size.Width) * 72. / 96.;
    let point_height = f64::from(size.Height) * 72. / 96.;
    let layout = page_layout(point_width, point_height, request)?;
    let pixels_wide = layout.pixel_width;
    let pixels_high = layout.pixel_height;
    let png = render_bounded_png(pixels_wide, pixels_high, |width, height| {
        render_png_stream(&page, width, height)
    })?;
    Ok(RasterizedPage {
        current,
        count,
        width: layout.width,
        height: layout.height,
        image: asset_image::decode_pdf_png(png, pixels_wide, pixels_high)?,
    })
}

fn render_bounded_png(
    width: u32,
    height: u32,
    mut render: impl FnMut(u32, u32) -> windows::core::Result<InMemoryRandomAccessStream>,
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let (mut requested_width, mut requested_height) = (width, height);
    for retry in [false, true] {
        let target = render(requested_width, requested_height)?;
        let stream = target.GetInputStreamAt(0)?;
        let data = DataReader::CreateDataReader(&stream)?;
        let mut header = [0; 24];
        if data.LoadAsync(header.len() as u32)?.get()? != header.len() as u32 {
            return Err("The PDF page image is incomplete.".into());
        }
        data.ReadBytes(&mut header)?;
        if !header.starts_with(b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR") {
            return Err("The PDF page did not render as a PNG.".into());
        }
        let actual_width = u32::from_be_bytes([header[16], header[17], header[18], header[19]]);
        let actual_height = u32::from_be_bytes([header[20], header[21], header[22], header[23]]);
        if actual_width == 0 || actual_height == 0 {
            return Err("The rendered PDF page has invalid dimensions.".into());
        }
        if !retry && (actual_width > width || actual_height > height) {
            // Use the observed scaling, since WinRT can return a larger PNG on high-DPI systems.
            requested_width = ((u64::from(width) * u64::from(width)) / u64::from(actual_width))
                .clamp(1, u64::from(width)) as u32;
            requested_height = ((u64::from(height) * u64::from(height)) / u64::from(actual_height))
                .clamp(1, u64::from(height)) as u32;
            continue;
        }
        let bytes = target.Size()?;
        if bytes > u64::from(width) * u64::from(height) * 4 + 1024 * 1024 {
            return Err("The rendered PDF page image exceeds the preview size limit.".into());
        }
        let remaining = (bytes - header.len() as u64) as u32;
        if data.LoadAsync(remaining)?.get()? != remaining {
            return Err("The PDF page image is incomplete.".into());
        }
        let mut png = vec![0; bytes as usize];
        png[..header.len()].copy_from_slice(&header);
        data.ReadBytes(&mut png[header.len()..])?;
        return Ok(png);
    }
    unreachable!("the second render either returns the PNG or reports an error")
}

fn render_png_stream(
    page: &PdfPage,
    width: u32,
    height: u32,
) -> windows::core::Result<InMemoryRandomAccessStream> {
    let target = InMemoryRandomAccessStream::new()?;
    let settings = PdfPageRenderOptions::new()?;
    settings.SetDestinationWidth(width)?;
    settings.SetDestinationHeight(height)?;
    settings.SetBitmapEncoderId(BitmapEncoder::PngEncoderId()?)?;
    page.RenderWithOptionsToStreamAsync(&target, &settings)?
        .get()?;

    Ok(target)
}

struct Apartment;

fn with_mta<T: Send>(operation: impl FnOnce() -> io::Result<T> + Send) -> io::Result<T> {
    match Apartment::initialize() {
        Ok(_apartment) => operation(),
        // WinRT's synchronous waits require an MTA. Leave an existing apartment intact.
        Err(error) if error.code() == RPC_E_CHANGED_MODE => thread::scope(|scope| {
            thread::Builder::new()
                .name("refract-pdf".into())
                .spawn_scoped(scope, move || {
                    let _apartment = Apartment::initialize().map_err(io::Error::other)?;
                    operation()
                })?
                .join()
                .map_err(|_| io::Error::other("The Windows PDF worker stopped unexpectedly."))?
        }),
        Err(error) => Err(io::Error::other(error)),
    }
}

impl Apartment {
    fn initialize() -> windows::core::Result<Self> {
        // Rendering runs on a background thread. Balance each successful initialization.
        unsafe { RoInitialize(RO_INIT_MULTITHREADED) }?;
        Ok(Self)
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        // The apartment guard stays on the thread that initialized it.
        unsafe { RoUninitialize() };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn retries_an_oversized_winrt_bitmap_without_opening_a_window() {
        let width = 1388;
        let height = 1797;
        let mut requests = Vec::new();
        let png = with_mta(|| {
            render_bounded_png(width, height, |width, height| {
                requests.push((width, height));
                let stream = InMemoryRandomAccessStream::new()?;
                let writer = DataWriter::CreateDataWriter(&stream.GetOutputStreamAt(0)?)?;
                let mut header = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec();
                header.extend_from_slice(&(2 * width).to_be_bytes());
                header.extend_from_slice(&(2 * height).to_be_bytes());
                // The size probe reads only the header. A sentinel checks that the
                // rest of the retried stream is preserved for the decoder.
                header.push(42);
                writer.WriteBytes(&header)?;
                writer.StoreAsync()?.get()?;
                writer.DetachStream()?;
                Ok(stream)
            })
            .map_err(|error| io::Error::other(error.to_string()))
        })
        .unwrap();
        assert_eq!(requests, [(1388, 1797), (694, 898)]);
        assert_eq!(&png[16..20], &width.to_be_bytes());
        assert_eq!(&png[20..24], &(height - 1).to_be_bytes());
        assert_eq!(png[24], 42);
    }

    #[test]
    fn renders_and_fits_a_page_without_opening_a_window() {
        let mut pdf = b"%PDF-1.4\n".to_vec();
        let stream = "0.2 0.4 0.7 rg\n10 30 170 100 re f\n";
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] /Resources << >> /Contents 5 0 R >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 300] /Resources << >> /Contents 5 0 R >>".into(),
            format!("<< /Length {} >>\nstream\n{stream}endstream", stream.len()),
        ];
        let mut offsets = Vec::new();
        for (index, object) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            writeln!(pdf, "{} 0 obj\n{object}\nendobj", index + 1).unwrap();
        }
        let xref = pdf.len();
        write!(pdf, "xref\n0 6\n0000000000 65535 f \n").unwrap();
        for offset in offsets {
            writeln!(pdf, "{offset:010} 00000 n ").unwrap();
        }
        writeln!(
            pdf,
            "trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF"
        )
        .unwrap();
        let pdf = Arc::new(pdf);
        let disk = tempfile::Builder::new()
            .suffix(".pdf")
            .tempfile()
            .unwrap()
            .into_temp_path();
        std::fs::write(&disk, pdf.as_slice()).unwrap();
        let memory_sizes = read_page_sizes(&RetainedPdf::Bytes(pdf.clone())).unwrap();
        let disk_sizes = with_mta(|| page_sizes(&open_file(&disk)?)).unwrap();
        for sizes in [memory_sizes, disk_sizes] {
            assert_eq!(sizes.len(), 2);
            for (size, (width, height)) in sizes.iter().zip([(300., 200.), (200., 300.)]) {
                assert!((size.width - width).abs() < 0.01);
                assert!((size.height - height).abs() < 0.01);
            }
        }
        let frame = raster_pdf_bytes(
            pdf.clone(),
            PageRequest {
                index: 5,
                width: Some(320.),
                height: Some(300.),
                display_scale: 1.,
                pixel_budget: refract_native::pdf_raster::MAX_RASTER_PIXELS,
            },
        )
        .unwrap();
        assert_eq!(frame.current, 1);
        assert_eq!(frame.count, 2);
        assert!((frame.width - 200.).abs() < 0.01);
        assert!((frame.height - 300.).abs() < 0.01);
        assert_eq!(frame.image.as_bytes(0).unwrap().len(), 250 * 375 * 4);
        let asset = render_asset_page(pdf, 1).unwrap();
        assert_eq!((asset.current, asset.count), (1, 2));
        assert!((asset.width - 200.).abs() < 0.01);
        assert_eq!(asset.image.as_bytes(0).unwrap().len(), 300 * 450 * 4);
        let disk_frame = with_mta(|| {
            render_document(&open_file(&disk)?, PageRequest::project_file(1))
                .map_err(|error| io::Error::other(error.to_string()))
        })
        .unwrap();
        assert_eq!((disk_frame.current, disk_frame.count), (1, 2));
        assert_eq!(disk_frame.image.as_bytes(0), asset.image.as_bytes(0));
    }
}
