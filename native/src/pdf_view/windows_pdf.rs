use super::{PageRequest, RasterizedPage, io};
use crate::asset_image;
use refract_native::{
    pdf_raster::{MAX_PDF_PAGES, PageSize, page_layout},
    tex::{PreviewFile, RetainedPdf},
};
use std::{
    path::Path,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU32, Ordering},
        mpsc,
    },
    thread,
};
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

#[cfg(test)]
const RPC_E_CHANGED_MODE: HRESULT = HRESULT(0x8001_0106u32 as i32);
/// `BITMAPFILEHEADER` (14 bytes) plus `BITMAPINFOHEADER` (40 bytes). WinRT
/// may emit a larger V4/V5 DIB header, but the fields probed below live in
/// the first 54 bytes of either layout.
const BMP_HEADER_LEN: usize = 54;
const SCALE_MILLI: u64 = 1000;

/// Observed WinRT HiDPI scaling (actual / requested), scaled by 1000 so
/// 1500 means the renderer returned 1.5x the destination size. Zero means
/// no oversized render has been observed yet.
static WINRT_DPI_SCALE_MILLI: AtomicU32 = AtomicU32::new(0);
static PDF_WORKER: OnceLock<Mutex<Option<mpsc::Sender<PdfJob>>>> = OnceLock::new();

/// Identity of a retained PDF, by allocation rather than content: cloning
/// the inner `Arc` keeps the allocation (and its address) alive for as long
/// as the cached document is retained, and a hit requires the exact same
/// allocation the document was opened from.
#[derive(Clone)]
enum RetainedKey {
    Bytes(Arc<Vec<u8>>),
    File(Arc<PreviewFile>),
}

impl RetainedKey {
    fn from_retained(document: &RetainedPdf) -> Self {
        match document {
            RetainedPdf::Bytes(bytes) => Self::Bytes(bytes.clone()),
            RetainedPdf::File(file) => Self::File(file.clone()),
        }
    }

    fn matches(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Bytes(left), Self::Bytes(right)) => Arc::ptr_eq(left, right),
            (Self::File(left), Self::File(right)) => Arc::ptr_eq(left, right),
            _ => false,
        }
    }

    fn retained(&self) -> RetainedPdf {
        match self {
            Self::Bytes(bytes) => RetainedPdf::Bytes(bytes.clone()),
            Self::File(file) => RetainedPdf::File(file.clone()),
        }
    }
}

/// A `PdfDocument` opened on the PDF worker thread. The source stream is
/// retained alongside a stream-loaded document, which may need it to stay
/// alive for the document's lifetime.
struct CachedDocument {
    key: RetainedKey,
    document: PdfDocument,
    _stream: Option<InMemoryRandomAccessStream>,
}

enum PdfJob {
    PageSizes {
        key: RetainedKey,
        reply: mpsc::Sender<io::Result<Vec<PageSize>>>,
    },
    Render {
        key: RetainedKey,
        request: PageRequest,
        reply: mpsc::Sender<io::Result<RasterizedPage>>,
    },
}

pub(super) fn read_page_sizes(document: &RetainedPdf) -> io::Result<Vec<PageSize>> {
    let (reply, result) = mpsc::channel();
    dispatch(PdfJob::PageSizes {
        key: RetainedKey::from_retained(document),
        reply,
    })?;
    result
        .recv()
        .map_err(|_| io::Error::other("The Windows PDF worker stopped unexpectedly."))?
}

pub(super) fn raster_retained_pdf(
    document: &RetainedPdf,
    request: PageRequest,
) -> io::Result<RasterizedPage> {
    let (reply, result) = mpsc::channel();
    dispatch(PdfJob::Render {
        key: RetainedKey::from_retained(document),
        request,
        reply,
    })?;
    result
        .recv()
        .map_err(|_| io::Error::other("The Windows PDF worker stopped unexpectedly."))?
}

fn dispatch(job: PdfJob) -> io::Result<()> {
    let worker = PDF_WORKER.get_or_init(|| Mutex::new(None));
    let sender = {
        let mut guard = worker
            .lock()
            .map_err(|_| io::Error::other("The Windows PDF worker is unavailable."))?;
        match guard.as_ref() {
            Some(sender) => sender.clone(),
            None => {
                let sender = spawn_pdf_worker()?;
                *guard = Some(sender.clone());
                sender
            }
        }
    };
    match sender.send(job) {
        Ok(()) => Ok(()),
        // The worker died before taking the job. Drop that sender so the
        // next call respawns a worker, and retry this job once on it.
        Err(mpsc::SendError(job)) => {
            let mut guard = worker
                .lock()
                .map_err(|_| io::Error::other("The Windows PDF worker is unavailable."))?;
            let replacement = spawn_pdf_worker()?;
            *guard = Some(replacement.clone());
            drop(guard);
            replacement
                .send(job)
                .map_err(|_| io::Error::other("The Windows PDF worker stopped unexpectedly."))
        }
    }
}

fn spawn_pdf_worker() -> io::Result<mpsc::Sender<PdfJob>> {
    let (sender, receiver) = mpsc::channel();
    thread::Builder::new()
        .name("refract-pdf-mta".into())
        .spawn(move || pdf_worker_loop(receiver))
        .map_err(io::Error::other)?;
    Ok(sender)
}

/// Owns the cached open document. Every `PdfDocument` is opened, used, and
/// dropped on this one MTA thread, so no WinRT object crosses apartments
/// and page renders reuse the open document until the retained PDF changes.
fn pdf_worker_loop(receiver: mpsc::Receiver<PdfJob>) {
    let apartment = match Apartment::initialize() {
        Ok(apartment) => apartment,
        Err(error) => {
            while let Ok(job) = receiver.recv() {
                let message = format!("Could not initialize the Windows PDF worker. {error}");
                match job {
                    PdfJob::PageSizes { reply, .. } => {
                        let _ = reply.send(Err(io::Error::other(message.clone())));
                    }
                    PdfJob::Render { reply, .. } => {
                        let _ = reply.send(Err(io::Error::other(message)));
                    }
                }
            }
            return;
        }
    };
    let _apartment = apartment;
    let mut cache: Option<CachedDocument> = None;
    while let Ok(job) = receiver.recv() {
        match job {
            PdfJob::PageSizes { key, reply } => {
                let _ = reply.send(with_cached_document(&mut cache, key, page_sizes));
            }
            PdfJob::Render {
                key,
                request,
                reply,
            } => {
                let result = with_cached_document(&mut cache, key, |document| {
                    render_document(document, request).map_err(|error| {
                        io::Error::other(format!("Couldn’t render PDF page. {error}"))
                    })
                });
                let _ = reply.send(result);
            }
        }
    }
    // The channel closed: `cache` (and its stream) drop here, on the
    // apartment thread that opened them.
}

fn with_cached_document<T>(
    cache: &mut Option<CachedDocument>,
    key: RetainedKey,
    operation: impl FnOnce(&PdfDocument) -> io::Result<T>,
) -> io::Result<T> {
    if cache
        .as_ref()
        .is_none_or(|cached| !cached.key.matches(&key))
    {
        // Drop the previous document before opening its replacement, so a
        // failed open never leaves the wrong document cached.
        *cache = None;
        let opened = match key.retained() {
            RetainedPdf::Bytes(bytes) => {
                let (stream, document) = open_stream(&bytes).map_err(io::Error::other)?;
                CachedDocument {
                    key,
                    document,
                    _stream: Some(stream),
                }
            }
            RetainedPdf::File(file) => CachedDocument {
                key,
                document: open_file(file.path())?,
                _stream: None,
            },
        };
        *cache = Some(opened);
    }
    operation(&cache.as_ref().expect("cache was just populated").document)
}

fn page_sizes(pdf: &PdfDocument) -> io::Result<Vec<PageSize>> {
    let count = pdf.PageCount().map_err(io::Error::other)?;
    if count as usize > MAX_PDF_PAGES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "The PDF has too many pages to preview.",
        ));
    }
    let read = || -> windows::core::Result<Vec<PageSize>> {
        (0..count)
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
    let bmp = render_bounded_bmp(pixels_wide, pixels_high, |width, height| {
        render_bmp_stream(&page, width, height)
    })?;
    Ok(RasterizedPage {
        current,
        count,
        width: layout.width,
        height: layout.height,
        image: asset_image::decode_pdf_bmp(bmp, pixels_wide, pixels_high)?,
    })
}

fn render_bounded_bmp(
    width: u32,
    height: u32,
    render: impl FnMut(u32, u32) -> windows::core::Result<InMemoryRandomAccessStream>,
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    render_bounded_bmp_with_scale(width, height, &WINRT_DPI_SCALE_MILLI, render)
}

fn render_bounded_bmp_with_scale(
    width: u32,
    height: u32,
    scale_cache: &AtomicU32,
    mut render: impl FnMut(u32, u32) -> windows::core::Result<InMemoryRandomAccessStream>,
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    // A cached HiDPI ratio makes the first attempt land on the size the
    // retry below used to discover, so HiDPI pages render only once. The
    // retry stays as the fallback when the renderer still overshoots.
    let (mut requested_width, mut requested_height) =
        pre_scaled_dimensions(width, height, scale_cache.load(Ordering::Relaxed));
    for retry in [false, true] {
        let target = render(requested_width, requested_height)?;
        let total = target.Size()?;
        if total < BMP_HEADER_LEN as u64 {
            return Err("The PDF page image is incomplete.".into());
        }
        let stream = target.GetInputStreamAt(0)?;
        let data = DataReader::CreateDataReader(&stream)?;
        let mut header = [0; BMP_HEADER_LEN];
        if data.LoadAsync(header.len() as u32)?.get()? != header.len() as u32 {
            return Err("The PDF page image is incomplete.".into());
        }
        data.ReadBytes(&mut header)?;
        if &header[0..2] != b"BM" || u32::from_le_bytes(header[14..18].try_into().unwrap()) < 40 {
            return Err("The PDF page did not render as a BMP.".into());
        }
        let raw_width = i32::from_le_bytes(header[18..22].try_into().unwrap());
        let raw_height = i32::from_le_bytes(header[22..26].try_into().unwrap());
        let Some(actual_width) = u32::try_from(raw_width).ok().filter(|w| *w > 0) else {
            return Err("The rendered PDF page has invalid dimensions.".into());
        };
        let Some(actual_height) = Some(raw_height.unsigned_abs()).filter(|h| *h > 0) else {
            return Err("The rendered PDF page has invalid dimensions.".into());
        };
        if !retry && (actual_width > width || actual_height > height) {
            // Use the observed scaling, since WinRT can return a larger
            // bitmap on high-DPI systems, and remember it for later pages.
            observe_winrt_scale(
                scale_cache,
                requested_width,
                requested_height,
                actual_width,
                actual_height,
            );
            requested_width = ((u64::from(width) * u64::from(width)) / u64::from(actual_width))
                .clamp(1, u64::from(width)) as u32;
            requested_height = ((u64::from(height) * u64::from(height)) / u64::from(actual_height))
                .clamp(1, u64::from(height)) as u32;
            continue;
        }
        if total > u64::from(width) * u64::from(height) * 4 + 1024 * 1024 {
            return Err("The rendered PDF page image exceeds the preview size limit.".into());
        }
        let remaining = (total - header.len() as u64) as u32;
        if data.LoadAsync(remaining)?.get()? != remaining {
            return Err("The PDF page image is incomplete.".into());
        }
        let mut bmp = vec![0; total as usize];
        bmp[..header.len()].copy_from_slice(&header);
        data.ReadBytes(&mut bmp[header.len()..])?;
        return Ok(bmp);
    }
    unreachable!("the second render either returns the BMP or reports an error")
}

/// Destination dimensions for a first render attempt under a cached scale:
/// the size WinRT will scale back up to roughly the requested pixels.
fn pre_scaled_dimensions(width: u32, height: u32, scale_milli: u32) -> (u32, u32) {
    if scale_milli as u64 <= SCALE_MILLI {
        return (width, height);
    }
    let scale = u64::from(scale_milli);
    let pre_scale = |target: u32| {
        ((u64::from(target) * SCALE_MILLI) / scale).clamp(1, u64::from(target)) as u32
    };
    (pre_scale(width), pre_scale(height))
}

/// Records the ratio a render actually came back at (per axis, keeping the
/// larger so both axes land at or under target on the next page).
fn observe_winrt_scale(
    scale_cache: &AtomicU32,
    requested_width: u32,
    requested_height: u32,
    actual_width: u32,
    actual_height: u32,
) {
    let ratio = |requested: u32, actual: u32| {
        (u64::from(actual) * SCALE_MILLI / u64::from(requested.max(1))) as u32
    };
    let observed = ratio(requested_width, actual_width).max(ratio(requested_height, actual_height));
    if observed as u64 > SCALE_MILLI {
        scale_cache.fetch_max(observed, Ordering::Relaxed);
    }
}

fn render_bmp_stream(
    page: &PdfPage,
    width: u32,
    height: u32,
) -> windows::core::Result<InMemoryRandomAccessStream> {
    let target = InMemoryRandomAccessStream::new()?;
    let settings = PdfPageRenderOptions::new()?;
    settings.SetDestinationWidth(width)?;
    settings.SetDestinationHeight(height)?;
    // BMP is uncompressed: no zlib encode here and no PNG decode later.
    settings.SetBitmapEncoderId(BitmapEncoder::BmpEncoderId()?)?;
    page.RenderWithOptionsToStreamAsync(&target, &settings)?
        .get()?;

    Ok(target)
}

struct Apartment;

#[cfg(test)]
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
    use super::super::{raster_pdf_bytes, render_asset_page};
    use super::*;
    use std::sync::Arc;

    /// A BMP stream sized at twice the requested dimensions, as a HiDPI
    /// WinRT render comes back, with one sentinel byte after the header.
    fn oversized_bmp_stream(
        width: u32,
        height: u32,
    ) -> windows::core::Result<InMemoryRandomAccessStream> {
        let stream = InMemoryRandomAccessStream::new()?;
        let writer = DataWriter::CreateDataWriter(&stream.GetOutputStreamAt(0)?)?;
        let mut header = vec![0; BMP_HEADER_LEN];
        header[0] = b'B';
        header[1] = b'M';
        header[2..6].copy_from_slice(&((BMP_HEADER_LEN + 1) as u32).to_le_bytes());
        header[10..14].copy_from_slice(&(BMP_HEADER_LEN as u32).to_le_bytes());
        header[14..18].copy_from_slice(&40u32.to_le_bytes());
        header[18..22].copy_from_slice(&(2 * width).to_le_bytes());
        header[22..26].copy_from_slice(&(2 * height).to_le_bytes());
        header[26..28].copy_from_slice(&1u16.to_le_bytes());
        header[28..30].copy_from_slice(&32u16.to_le_bytes());
        // The size probe reads only the header. A sentinel checks that the
        // rest of the retried stream is preserved for the decoder.
        header.push(42);
        writer.WriteBytes(&header)?;
        writer.StoreAsync()?.get()?;
        writer.DetachStream()?;
        Ok(stream)
    }

    #[test]
    fn retries_an_oversized_winrt_bitmap_without_opening_a_window() {
        let width = 1388;
        let height = 1797;
        // Isolated scale cache: the retry under test must start uncached.
        let scale = AtomicU32::new(0);
        let mut requests = Vec::new();
        let bmp = with_mta(|| {
            render_bounded_bmp_with_scale(width, height, &scale, |width, height| {
                requests.push((width, height));
                oversized_bmp_stream(width, height)
            })
            .map_err(|error| io::Error::other(error.to_string()))
        })
        .unwrap();
        assert_eq!(requests, [(1388, 1797), (694, 898)]);
        assert_eq!(&bmp[18..22], &width.to_le_bytes());
        assert_eq!(&bmp[22..26], &(height - 1).to_le_bytes());
        assert_eq!(bmp[BMP_HEADER_LEN], 42);
        // The oversized probe teaches the cache the 2x ratio.
        assert_eq!(scale.load(Ordering::Relaxed), 2000);
    }

    #[test]
    fn caches_the_observed_winrt_dpi_scale_for_the_next_page() {
        let width = 1388;
        let height = 1797;
        let scale = AtomicU32::new(0);
        let (first_requests, second_requests, bmp) = with_mta(|| {
            let mut first_requests = Vec::new();
            render_bounded_bmp_with_scale(width, height, &scale, |width, height| {
                first_requests.push((width, height));
                oversized_bmp_stream(width, height)
            })
            .map_err(|error| io::Error::other(error.to_string()))?;
            let mut second_requests = Vec::new();
            let bmp = render_bounded_bmp_with_scale(width, height, &scale, |width, height| {
                second_requests.push((width, height));
                oversized_bmp_stream(width, height)
            })
            .map_err(|error| io::Error::other(error.to_string()))?;
            Ok((first_requests, second_requests, bmp))
        })
        .unwrap();
        // First page: full-size attempt, oversized probe, scaled retry.
        assert_eq!(first_requests, [(1388, 1797), (694, 898)]);
        // Second page: the cached 2x ratio pre-scales the first attempt,
        // so a single render lands on the requested size.
        assert_eq!(second_requests, [(694, 898)]);
        assert_eq!(&bmp[18..22], &width.to_le_bytes());
        assert_eq!(&bmp[22..26], &(height - 1).to_le_bytes());
        assert_eq!(bmp[BMP_HEADER_LEN], 42);
        assert_eq!(scale.load(Ordering::Relaxed), 2000);
    }

    #[test]
    fn renders_and_fits_a_page_without_opening_a_window() {
        let stream = "0.2 0.4 0.7 rg\n10 30 170 100 re f\n";
        let objects: [String; _] = [
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] /Resources << >> /Contents 5 0 R >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 300] /Resources << >> /Contents 5 0 R >>".into(),
            format!("<< /Length {} >>\nstream\n{stream}endstream", stream.len()),
        ];
        let pdf = Arc::new(crate::pdf_test_fixture::document(&objects));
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
