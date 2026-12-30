use super::{PageRequest, RasterizedPage, io};
use crate::asset_image;
use hayro_syntax::Pdf;
use refract_native::{
    pdf_raster::{
        MAX_PDF_PAGES, PageSize,
        links::{PdfLink, document_links_from_pdf},
        page_layout,
        text::{TextPage, page_text_from_pdf},
    },
    tex::{PreviewFile, RetainedPdf},
};
use std::{
    path::Path,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU32, AtomicU64, Ordering},
        mpsc,
    },
    thread,
};
use windows::{
    Data::Pdf::{PdfDocument, PdfPage, PdfPageRenderOptions},
    Graphics::Imaging::BitmapEncoder,
    Storage::{
        StorageFile,
        Streams::{Buffer, DataReader, DataWriter, InMemoryRandomAccessStream, InputStreamOptions},
    },
    Win32::System::WinRT::{
        IBufferByteAccess, RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize,
    },
    core::{HRESULT, HSTRING, Interface},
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

/// Bumped every time the cached documents are forgotten. Render and
/// hayro jobs carry the generation from dispatch time; a queued job
/// whose generation has been superseded is answered without invoking
/// WinRT, or through a scoped hayro parse that caches nothing.
static CACHE_GENERATION: AtomicU64 = AtomicU64::new(0);
static PDF_WORKER: OnceLock<Mutex<Option<mpsc::Sender<PdfJob>>>> = OnceLock::new();
/// Shared queue for the 2-thread Windows MTA render pool. Real app preview
/// scheduling submits up to 4 concurrent `RenderPage` jobs; two MTA workers
/// overlap WinRT rasterization and BMP decode without oversubscribing.
const PDF_RENDER_WORKERS: usize = 2;
struct RenderPool {
    state: Mutex<RenderPoolState>,
    available: std::sync::Condvar,
}
struct RenderPoolState {
    jobs: std::collections::VecDeque<PdfJob>,
    alive_workers: usize,
}
static PDF_RENDER_POOL: OnceLock<Arc<RenderPool>> = OnceLock::new();

/// Dedicated hayro worker for links and page text. WinRT owns rendering
/// and page geometry, but it cannot share its parsed document with the
/// hayro parser, so this worker keeps one parsed `hayro_syntax::Pdf`
/// warm and serves every links/text read for the current document
/// instead of re-parsing the PDF per page.
static HAYRO_WORKER: OnceLock<Mutex<Option<mpsc::Sender<HayroJob>>>> = OnceLock::new();

/// Number of hayro parses performed by the hayro worker, including
/// scoped parses for superseded jobs. Test-only proof that repeated
/// reads reuse a single parse (the tests counting it hold
/// `pdf_worker_test_lock`, like every other shared-worker test).
#[cfg(test)]
static HAYRO_PARSE_COUNT: AtomicU64 = AtomicU64::new(0);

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
    generation: u64,
    document: PdfDocument,
    _stream: Option<InMemoryRandomAccessStream>,
}

enum PdfJob {
    PageSizes {
        key: RetainedKey,
        generation: u64,
        reply: mpsc::Sender<io::Result<Vec<PageSize>>>,
    },
    Render {
        key: RetainedKey,
        generation: u64,
        /// Preview renders abort when superseded; thumbnail/asset
        /// renders pass `false` so an unrelated preview forget cannot
        /// cancel them (they render scoped instead; see
        /// `with_cached_document`).
        abort_if_superseded: bool,
        /// Per-request scroll/eviction cancellation flag checked before
        /// invoking WinRT so scrolled-past pages are skipped immediately.
        cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
        request: PageRequest,
        reply: mpsc::Sender<io::Result<RasterizedPage>>,
    },
    Forget {
        generation: u64,
    },
    /// Test-only gate: signals `started`, then blocks the worker until
    /// `release` yields, so a test can queue jobs behind a known-busy
    /// worker instead of relying on how long a render takes.
    #[cfg(test)]
    Gate {
        started: mpsc::Sender<()>,
        release: mpsc::Receiver<()>,
        reply: mpsc::Sender<()>,
    },
}

/// A hayro-parsed document kept warm on the hayro worker thread. The
/// `RetainedKey` keeps the source allocation (bytes or mapped file)
/// alive for as long as the parse is cached.
struct CachedHayroPdf {
    key: RetainedKey,
    generation: u64,
    pdf: Pdf,
}

enum HayroJob {
    Links {
        key: RetainedKey,
        generation: u64,
        reply: mpsc::Sender<io::Result<Vec<Vec<PdfLink>>>>,
    },
    Text {
        key: RetainedKey,
        generation: u64,
        index: u32,
        reply: mpsc::Sender<io::Result<TextPage>>,
    },
    Forget {
        generation: u64,
    },
}

#[cfg(test)]
pub(super) fn read_page_sizes(document: &RetainedPdf) -> io::Result<Vec<PageSize>> {
    read_page_sizes_at_generation(document, cache_generation())
}

/// Page sizes at a previously captured cache generation (see
/// `cache_generation`): a read superseded while it waited to dispatch is
/// answered scoped instead of re-caching its document under the new
/// generation.
pub(super) fn read_page_sizes_at_generation(
    document: &RetainedPdf,
    generation: u64,
) -> io::Result<Vec<PageSize>> {
    let (reply, result) = mpsc::channel();
    dispatch_pool(PdfJob::PageSizes {
        key: RetainedKey::from_retained(document),
        generation,
        reply,
    })?;
    result
        .recv()
        .map_err(|_| io::Error::other("The Windows PDF worker stopped unexpectedly."))?
}

#[cfg(test)]
pub(super) fn raster_retained_pdf(
    document: &RetainedPdf,
    request: PageRequest,
) -> io::Result<RasterizedPage> {
    raster_retained_pdf_at_generation(document, request, cache_generation())
}

/// Preview render at a previously captured cache generation: superseded
/// while it waited in the background pool, it is answered `Interrupted`
/// (see `raster_retained_pdf_uncancellable` for the opposite policy)
/// instead of entering the worker at the new generation.
pub(super) fn raster_retained_pdf_at_generation(
    document: &RetainedPdf,
    request: PageRequest,
    generation: u64,
) -> io::Result<RasterizedPage> {
    dispatch_render(document, request, true, generation, None)
}

pub(super) fn raster_retained_pdf_cancellable(
    document: &RetainedPdf,
    request: PageRequest,
    generation: u64,
    cancel: Arc<std::sync::atomic::AtomicBool>,
) -> io::Result<RasterizedPage> {
    dispatch_render(document, request, true, generation, Some(cancel))
}

/// Like `raster_retained_pdf`, but a cache forget does not abort the
/// render: a superseded job renders through a scoped document instead
/// of replying `Interrupted`. For thumbnails and asset previews, whose
/// lifecycle is independent of the preview pane's forgets.
pub(super) fn raster_retained_pdf_uncancellable(
    document: &RetainedPdf,
    request: PageRequest,
) -> io::Result<RasterizedPage> {
    dispatch_render(document, request, false, cache_generation(), None)
}

fn dispatch_render(
    document: &RetainedPdf,
    request: PageRequest,
    abort_if_superseded: bool,
    generation: u64,
    cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
) -> io::Result<RasterizedPage> {
    if abort_if_superseded
        && cancel
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
    {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "superseded"));
    }
    let (reply, result) = mpsc::channel();
    dispatch_pool(PdfJob::Render {
        key: RetainedKey::from_retained(document),
        generation,
        abort_if_superseded,
        cancel,
        request,
        reply,
    })?;
    result
        .recv()
        .map_err(|_| io::Error::other("The Windows PDF worker stopped unexpectedly."))?
}

/// The shared cache generation, captured when the viewport schedules
/// background work and carried through the hayro reads below, so a
/// read queued before a forget cannot re-cache the superseded
/// document under the new generation (a metadata read in particular
/// must capture it before its WinRT size read, not after).
pub(super) fn cache_generation() -> u64 {
    CACHE_GENERATION.load(Ordering::Acquire)
}

/// Text of one page from the hayro worker's cached parse, so lazy
/// per-page extraction reuses the document already parsed for links
/// instead of re-parsing the whole PDF for every page.
pub(super) fn read_retained_text(
    document: &RetainedPdf,
    index: u32,
    generation: u64,
) -> io::Result<TextPage> {
    let (reply, result) = mpsc::channel();
    dispatch_hayro(HayroJob::Text {
        key: RetainedKey::from_retained(document),
        generation,
        index,
        reply,
    })?;
    result
        .recv()
        .map_err(|_| io::Error::other("The Windows hayro PDF worker stopped unexpectedly."))?
}

/// Links from the hayro worker's cached parse (see `read_retained_text`).
pub(super) fn read_cached_links(
    document: &RetainedPdf,
    generation: u64,
) -> io::Result<Vec<Vec<PdfLink>>> {
    let (reply, result) = mpsc::channel();
    dispatch_hayro(HayroJob::Links {
        key: RetainedKey::from_retained(document),
        generation,
        reply,
    })?;
    result
        .recv()
        .map_err(|_| io::Error::other("The Windows hayro PDF worker stopped unexpectedly."))?
}

/// Supersedes both workers' cached documents without blocking the
/// caller: bump the shared cache generation so queued renders and
/// hayro reads are skipped or answered scoped, and queue fire-and-
/// forget forgets for each worker to drop its cached document (and
/// the retained-PDF/stream references it holds) on its own thread.
/// Each cached document's `RetainedKey` keeps the retained PDF (for a
/// file-backed document, its `PreviewFile` and temp file) alive until
/// that drop runs, so callers may release their own reference
/// immediately. A no-op send when no worker has started yet:
/// forgetting must not start one just to clear an empty cache.
/// Callers on project close/tab-suspend/replace use this before releasing
/// the retained PDF or moving focus to another tab.
pub(super) fn forget_cached_documents() {
    let generation = CACHE_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    if let Some(worker) = PDF_WORKER.get() {
        forget_worker(worker, generation);
    }
    if let Some(pool) = PDF_RENDER_POOL.get() {
        // Idle render workers check CACHE_GENERATION on wake and drop their
        // cached PdfDocument + scratch buffer immediately.
        let _state = pool.state.lock().unwrap_or_else(|p| p.into_inner());
        drop(_state);
        pool.available.notify_all();
    }
    if let Some(worker) = HAYRO_WORKER.get() {
        forget_hayro_worker(worker, generation);
    }
}

fn render_pool() -> Arc<RenderPool> {
    PDF_RENDER_POOL
        .get_or_init(|| {
            Arc::new(RenderPool {
                state: Mutex::new(RenderPoolState {
                    jobs: std::collections::VecDeque::new(),
                    alive_workers: 0,
                }),
                available: std::sync::Condvar::new(),
            })
        })
        .clone()
}

fn ensure_render_pool_started() -> io::Result<Arc<RenderPool>> {
    let pool = render_pool();
    let mut state = pool.state.lock().unwrap_or_else(|p| p.into_inner());
    while state.alive_workers < PDF_RENDER_WORKERS {
        let index = state.alive_workers;
        let worker_pool = pool.clone();
        thread::Builder::new()
            .name(format!("refract-pdf-render-{index}"))
            .spawn(move || {
                pdf_render_pool_worker(worker_pool, &CACHE_GENERATION, &DOCUMENT_OPEN_COUNT)
            })
            .map_err(io::Error::other)?;
        state.alive_workers += 1;
    }
    drop(state);
    Ok(pool)
}

fn dispatch_pool(job: PdfJob) -> io::Result<()> {
    let pool = ensure_render_pool_started()?;
    {
        let mut state = pool.state.lock().unwrap_or_else(|p| p.into_inner());
        state.jobs.push_back(job);
    }
    pool.available.notify_one();
    Ok(())
}

struct RenderWorkerGuard(Arc<RenderPool>);

impl Drop for RenderWorkerGuard {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap_or_else(|p| p.into_inner());
        state.alive_workers = state.alive_workers.saturating_sub(1);
        // If the last live worker exits (e.g. panic or RoInitialize failure)
        // while callers are waiting, drain and fail queued jobs instead of
        // hanging receivers indefinitely.
        if state.alive_workers == 0 {
            let msg = "The Windows PDF worker stopped unexpectedly.";
            while let Some(job) = state.jobs.pop_front() {
                match job {
                    PdfJob::Render { reply, .. } => {
                        let _ = reply.send(Err(io::Error::other(msg)));
                    }
                    PdfJob::PageSizes { reply, .. } => {
                        let _ = reply.send(Err(io::Error::other(msg)));
                    }
                    PdfJob::Forget { .. } => {}
                    #[cfg(test)]
                    PdfJob::Gate { started, reply, .. } => {
                        let _ = started.send(());
                        let _ = reply.send(());
                    }
                }
            }
        }
    }
}

fn pdf_render_pool_worker(
    pool: Arc<RenderPool>,
    cache_generation: &AtomicU64,
    open_count: &AtomicU64,
) {
    let _guard = RenderWorkerGuard(pool.clone());
    let apartment = match Apartment::initialize() {
        Ok(apartment) => apartment,
        Err(error) => {
            // Drain currently queued jobs with an explicit error and exit so
            // RenderWorkerGuard decrements alive_workers instead of poisoning
            // a pool slot forever.
            let message = format!("Could not initialize the Windows PDF render worker. {error}");
            let mut state = pool.state.lock().unwrap_or_else(|p| p.into_inner());
            while let Some(job) = state.jobs.pop_front() {
                match job {
                    PdfJob::Render { reply, .. } => {
                        let _ = reply.send(Err(io::Error::other(message.clone())));
                    }
                    PdfJob::PageSizes { reply, .. } => {
                        let _ = reply.send(Err(io::Error::other(message.clone())));
                    }
                    PdfJob::Forget { .. } => {}
                    #[cfg(test)]
                    PdfJob::Gate { started, reply, .. } => {
                        let _ = started.send(());
                        let _ = reply.send(());
                    }
                }
            }
            return;
        }
    };
    let _apartment = apartment;
    let mut cache: Option<CachedDocument> = None;
    let mut scratch: Option<RenderScratch> = None;
    let mut last_observed_generation = cache_generation.load(Ordering::Acquire);
    loop {
        let live_gen = cache_generation.load(Ordering::Acquire);
        if live_gen > last_observed_generation {
            last_observed_generation = live_gen;
            if cache
                .as_ref()
                .is_some_and(|cached| cached.generation < live_gen)
            {
                cache = None;
            }
            if let Some(scratch) = &mut scratch {
                scratch.clear_buffer();
                let _ = scratch.reset_stream();
            }
        }
        let job = {
            let mut state = pool.state.lock().unwrap_or_else(|p| p.into_inner());
            loop {
                if let Some(job) = state.jobs.pop_front() {
                    break Some(job);
                }
                if cache_generation.load(Ordering::Acquire) > last_observed_generation {
                    break None;
                }
                state = pool
                    .available
                    .wait(state)
                    .unwrap_or_else(|p| p.into_inner());
            }
        };
        let Some(job) = job else {
            continue;
        };
        match job {
            PdfJob::Render {
                key,
                generation,
                abort_if_superseded,
                cancel,
                request,
                reply,
            } => {
                if abort_if_superseded
                    && (generation < cache_generation.load(Ordering::Acquire)
                        || cancel
                            .as_ref()
                            .is_some_and(|flag| flag.load(Ordering::Relaxed)))
                {
                    let _ = reply.send(Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "superseded",
                    )));
                    continue;
                }
                let result = with_cached_document(
                    &mut cache,
                    key,
                    generation,
                    cache_generation,
                    open_count,
                    |document| {
                        render_document_with_scratch(document, request, &mut scratch).map_err(
                            |error| io::Error::other(format!("Couldn’t render PDF page. {error}")),
                        )
                    },
                );
                let _ = reply.send(result);
            }
            PdfJob::PageSizes {
                key,
                generation,
                reply,
            } => {
                let _ = reply.send(with_cached_document(
                    &mut cache,
                    key,
                    generation,
                    cache_generation,
                    open_count,
                    page_sizes,
                ));
            }
            PdfJob::Forget { generation } => {
                if cache
                    .as_ref()
                    .is_some_and(|cached| cached.generation < generation)
                {
                    cache = None;
                }
                if generation > last_observed_generation {
                    last_observed_generation = generation;
                    if let Some(scratch) = &mut scratch {
                        scratch.clear_buffer();
                        let _ = scratch.reset_stream();
                    }
                }
            }
            #[cfg(test)]
            PdfJob::Gate {
                started,
                release,
                reply,
            } => {
                let _ = started.send(());
                let _ = release.recv();
                let _ = reply.send(());
            }
        }
    }
}

fn forget_hayro_worker(worker: &Mutex<Option<mpsc::Sender<HayroJob>>>, generation: u64) {
    let sender = {
        let Ok(guard) = worker.lock() else {
            return;
        };
        let Some(sender) = guard.as_ref() else {
            return;
        };
        sender.clone()
    };
    // Fire-and-forget: a dead worker dropped its cache while unwinding.
    let _ = sender.send(HayroJob::Forget { generation });
}

fn forget_worker(worker: &Mutex<Option<mpsc::Sender<PdfJob>>>, generation: u64) {
    let sender = {
        let Ok(guard) = worker.lock() else {
            return;
        };
        let Some(sender) = guard.as_ref() else {
            return;
        };
        sender.clone()
    };
    // Fire-and-forget: the caller (often the UI thread) must not wait
    // behind renders queued ahead of this forget. A dead worker dropped
    // its cache while unwinding, so a failed send is moot.
    let _ = sender.send(PdfJob::Forget { generation });
}

#[cfg(test)]
fn ensure_pdf_worker_started() -> io::Result<mpsc::Sender<PdfJob>> {
    let worker = PDF_WORKER.get_or_init(|| Mutex::new(None));
    let mut guard = worker
        .lock()
        .map_err(|_| io::Error::other("The Windows PDF worker is unavailable."))?;
    match guard.as_ref() {
        Some(sender) => Ok(sender.clone()),
        None => {
            let sender = spawn_pdf_worker()?;
            *guard = Some(sender.clone());
            Ok(sender)
        }
    }
}

#[cfg(test)]
fn dispatch(job: PdfJob) -> io::Result<()> {
    let worker = PDF_WORKER.get_or_init(|| Mutex::new(None));
    let sender = ensure_pdf_worker_started()?;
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

#[cfg(test)]
fn spawn_pdf_worker() -> io::Result<mpsc::Sender<PdfJob>> {
    let (sender, receiver) = mpsc::channel();
    thread::Builder::new()
        .name("refract-pdf-mta".into())
        .spawn(move || pdf_worker_loop(receiver, &CACHE_GENERATION, &DOCUMENT_OPEN_COUNT))
        .map_err(io::Error::other)?;
    Ok(sender)
}

fn ensure_hayro_worker_started() -> io::Result<mpsc::Sender<HayroJob>> {
    let worker = HAYRO_WORKER.get_or_init(|| Mutex::new(None));
    let mut guard = worker
        .lock()
        .map_err(|_| io::Error::other("The Windows hayro PDF worker is unavailable."))?;
    match guard.as_ref() {
        Some(sender) => Ok(sender.clone()),
        None => {
            let sender = spawn_hayro_worker()?;
            *guard = Some(sender.clone());
            Ok(sender)
        }
    }
}

fn dispatch_hayro(job: HayroJob) -> io::Result<()> {
    let worker = HAYRO_WORKER.get_or_init(|| Mutex::new(None));
    let sender = ensure_hayro_worker_started()?;
    match sender.send(job) {
        Ok(()) => Ok(()),
        // The worker died before taking the job. Drop that sender so the
        // next call respawns a worker, and retry this job once on it.
        Err(mpsc::SendError(job)) => {
            let mut guard = worker
                .lock()
                .map_err(|_| io::Error::other("The Windows hayro PDF worker is unavailable."))?;
            let replacement = spawn_hayro_worker()?;
            *guard = Some(replacement.clone());
            drop(guard);
            replacement
                .send(job)
                .map_err(|_| io::Error::other("The Windows hayro PDF worker stopped unexpectedly."))
        }
    }
}

fn spawn_hayro_worker() -> io::Result<mpsc::Sender<HayroJob>> {
    let (sender, receiver) = mpsc::channel();
    thread::Builder::new()
        .name("refract-pdf-hayro".into())
        .spawn(move || hayro_worker_loop(receiver, &CACHE_GENERATION))
        .map_err(io::Error::other)?;
    Ok(sender)
}

/// Owns the one cached hayro parse. Links and per-page text both run
/// here against that parse, so neither re-opens the PDF; a job for a
/// different document (or a `Forget`) drops the parse before its
/// replacement is opened. Hayro is pure Rust, so this thread needs no
/// COM apartment.
fn hayro_worker_loop(receiver: mpsc::Receiver<HayroJob>, cache_generation: &AtomicU64) {
    let mut cache: Option<CachedHayroPdf> = None;
    while let Ok(job) = receiver.recv() {
        match job {
            HayroJob::Links {
                key,
                generation,
                reply,
            } => {
                let result =
                    with_cached_pdf(&mut cache, key, generation, cache_generation, |pdf| {
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            document_links_from_pdf(pdf)
                        }))
                        .map_err(|_| {
                            io::Error::new(
                                io::ErrorKind::InvalidData,
                                "Could not read links from the PDF",
                            )
                        })
                    });
                let _ = reply.send(result);
            }
            HayroJob::Text {
                key,
                generation,
                index,
                reply,
            } => {
                let result =
                    with_cached_pdf(&mut cache, key, generation, cache_generation, |pdf| {
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            page_text_from_pdf(pdf, index)
                        }))
                        .unwrap_or_else(|_| {
                            Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "Could not read text from the PDF",
                            ))
                        })
                    });
                let _ = reply.send(result);
            }
            HayroJob::Forget { generation } => {
                // Clear only a parse cached before this forget: a
                // delayed Forget can arrive after a read at the new
                // generation already reopened the cache, and that
                // newer parse must survive. Dropping `cache` here
                // releases the parsed document and the
                // retained-PDF/mapped-file references it holds.
                if cache
                    .as_ref()
                    .is_some_and(|cached| cached.generation < generation)
                {
                    cache = None;
                }
            }
        }
    }
    // The channel closed: `cache` drops here, on the thread that made it.
}

fn with_cached_pdf<T>(
    cache: &mut Option<CachedHayroPdf>,
    key: RetainedKey,
    generation: u64,
    cache_generation: &AtomicU64,
    operation: impl FnOnce(&Pdf) -> io::Result<T>,
) -> io::Result<T> {
    if generation < cache_generation.load(Ordering::Acquire) {
        // Superseded while queued (the live-generation check also
        // covers a worker that had not started when the forget
        // landed): parse into a scoped local and cache nothing,
        // leaving the current document untouched.
        let pdf = parse_hayro_pdf(&key)?;
        return operation(&pdf);
    }
    // A hit needs the same document at this job's generation: a
    // same-key entry parsed before the generation advanced is stale
    // (the pending Forget would clear it anyway), so parse at the
    // job's generation and let the entry survive that Forget.
    if cache
        .as_ref()
        .is_none_or(|cached| !cached.key.matches(&key) || cached.generation != generation)
    {
        // Drop the previous parse before opening its replacement, so a
        // failed open never leaves the wrong document cached.
        *cache = None;
        let pdf = parse_hayro_pdf(&key)?;
        *cache = Some(CachedHayroPdf {
            key,
            generation,
            pdf,
        });
    }
    operation(&cache.as_ref().expect("cache was just populated").pdf)
}

fn parse_hayro_pdf(key: &RetainedKey) -> io::Result<Pdf> {
    let data = key.retained().pdf_data()?;
    #[cfg(test)]
    HAYRO_PARSE_COUNT.fetch_add(1, Ordering::SeqCst);
    // The backing data is immutable and this parse is local to the
    // hayro worker thread.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        Pdf::new(data).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Couldn’t open PDF. {error:?}"),
            )
        })
    }))
    .unwrap_or_else(|_| {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Couldn’t open PDF.",
        ))
    })
}

/// Maximum idle WinRT scratch BMP buffer retained per PDF worker thread.
const MAX_SCRATCH_BUFFER_BYTES: u32 = 24 * 1024 * 1024;

/// Reusable WinRT stream, render options (with cached BMP encoder ID), and
/// readback buffer owned by a single MTA worker thread. Reusing them avoids
/// per-page COM activation and multi-megabyte OS virtual allocations.
struct RenderScratch {
    stream: InMemoryRandomAccessStream,
    options: PdfPageRenderOptions,
    buffer: Option<(Buffer, u32)>,
}

impl RenderScratch {
    fn new() -> windows::core::Result<Self> {
        let stream = InMemoryRandomAccessStream::new()?;
        let options = PdfPageRenderOptions::new()?;
        // BMP is uncompressed: no zlib encode here and no PNG decode later.
        options.SetBitmapEncoderId(BitmapEncoder::BmpEncoderId()?)?;
        Ok(Self {
            stream,
            options,
            buffer: None,
        })
    }

    fn reset_stream(&self) -> windows::core::Result<()> {
        self.stream.SetSize(0)?;
        self.stream.Seek(0)
    }

    fn read_buffer(&mut self, len: u32) -> windows::core::Result<Buffer> {
        if let Some((buf, cap)) = &self.buffer
            && *cap >= len
        {
            buf.SetLength(0)?;
            return Ok(buf.clone());
        }
        let buf = Buffer::Create(len)?;
        if len <= MAX_SCRATCH_BUFFER_BYTES {
            self.buffer = Some((buf.clone(), len));
        }
        Ok(buf)
    }

    fn clear_buffer(&mut self) {
        self.buffer = None;
    }
}

/// Owns the cached open document. Every `PdfDocument` is opened, used, and
/// dropped on this one MTA thread, so no WinRT object crosses apartments
/// and page renders reuse the open document until the retained PDF changes.
#[cfg(test)]
fn pdf_worker_loop(
    receiver: mpsc::Receiver<PdfJob>,
    cache_generation: &AtomicU64,
    open_count: &AtomicU64,
) {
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
                    PdfJob::Forget { .. } => {}
                    #[cfg(test)]
                    PdfJob::Gate { started, reply, .. } => {
                        let _ = started.send(());
                        let _ = reply.send(());
                    }
                }
            }
            return;
        }
    };
    let _apartment = apartment;
    let mut cache: Option<CachedDocument> = None;
    let mut scratch: Option<RenderScratch> = None;
    while let Ok(job) = receiver.recv() {
        match job {
            PdfJob::PageSizes {
                key,
                generation,
                reply,
            } => {
                let _ = reply.send(with_cached_document(
                    &mut cache,
                    key,
                    generation,
                    cache_generation,
                    open_count,
                    page_sizes,
                ));
            }
            PdfJob::Render {
                key,
                generation,
                abort_if_superseded,
                cancel,
                request,
                reply,
            } => {
                if abort_if_superseded
                    && (generation < cache_generation.load(Ordering::Acquire)
                        || cancel
                            .as_ref()
                            .is_some_and(|flag| flag.load(Ordering::Relaxed)))
                {
                    // Superseded while queued (a forget bumped the
                    // generation or the user scrolled past this page):
                    // answer without invoking WinRT or touching the cache.
                    let _ = reply.send(Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "superseded",
                    )));
                    continue;
                }
                let result = with_cached_document(
                    &mut cache,
                    key,
                    generation,
                    cache_generation,
                    open_count,
                    |document| {
                        render_document_with_scratch(document, request, &mut scratch).map_err(
                            |error| io::Error::other(format!("Couldn’t render PDF page. {error}")),
                        )
                    },
                );
                let _ = reply.send(result);
            }
            #[cfg(test)]
            PdfJob::Gate {
                started,
                release,
                reply,
            } => {
                let _ = started.send(());
                let _ = release.recv();
                let _ = reply.send(());
            }
            PdfJob::Forget { generation } => {
                // Clear only a document cached before this forget: a
                // delayed Forget send can arrive after a render at the
                // new generation already reopened the cache, and that
                // newer document must survive. Dropping `cache` here
                // releases the PdfDocument, its source stream, and the
                // retained-PDF reference on the apartment thread that
                // opened them.
                if cache
                    .as_ref()
                    .is_some_and(|cached| cached.generation < generation)
                {
                    cache = None;
                    if let Some(scratch) = &mut scratch {
                        scratch.clear_buffer();
                        let _ = scratch.reset_stream();
                    }
                }
            }
        }
    }
    // The channel closed: `cache` (and its stream) drop here, on the
    // apartment thread that opened them.
}

fn with_cached_document<T>(
    cache: &mut Option<CachedDocument>,
    key: RetainedKey,
    generation: u64,
    cache_generation: &AtomicU64,
    open_count: &AtomicU64,
    operation: impl FnOnce(&PdfDocument) -> io::Result<T>,
) -> io::Result<T> {
    if generation < cache_generation.load(Ordering::Acquire) {
        // Superseded while queued: open a scoped document for this job
        // alone and leave the cache untouched, so a stale job cannot
        // evict or replace the current document. (Abortable renders
        // are answered `Interrupted` by the worker loop before
        // reaching here; uncancellable renders and page-size reads
        // still need their answer.)
        let scoped = open_document(key, generation, open_count)?;
        return operation(&scoped.document);
    }
    // A hit needs the same document at this job's generation: a
    // same-key entry opened before the generation advanced is stale
    // (the pending Forget would clear it anyway), so reopen at the
    // job's generation and let the entry survive that Forget.
    if cache
        .as_ref()
        .is_none_or(|cached| !cached.key.matches(&key) || cached.generation != generation)
    {
        // Drop the previous document before opening its replacement, so a
        // failed open never leaves the wrong document cached.
        *cache = None;
        *cache = Some(open_document(key, generation, open_count)?);
    }
    operation(&cache.as_ref().expect("cache was just populated").document)
}

/// Documents opened by the shared worker, incremented per open so
/// tests can distinguish a cache hit from a reopen. A dedicated test
/// worker passes its own counter instead (see
/// `delayed_forget_keeps_the_entry_cached_at_its_generation`).
static DOCUMENT_OPEN_COUNT: AtomicU64 = AtomicU64::new(0);

fn open_document(
    key: RetainedKey,
    generation: u64,
    open_count: &AtomicU64,
) -> io::Result<CachedDocument> {
    open_count.fetch_add(1, Ordering::SeqCst);
    match key.retained() {
        RetainedPdf::Bytes(bytes) => {
            let (stream, document) = open_stream(&bytes).map_err(io::Error::other)?;
            Ok(CachedDocument {
                key,
                generation,
                document,
                _stream: Some(stream),
            })
        }
        RetainedPdf::File(file) => Ok(CachedDocument {
            key,
            generation,
            document: open_file(file.path())?,
            _stream: None,
        }),
    }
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

#[cfg(test)]
fn render_document(
    document: &PdfDocument,
    request: PageRequest,
) -> Result<RasterizedPage, Box<dyn std::error::Error>> {
    render_document_with_scratch(document, request, &mut None)
}

fn render_document_with_scratch(
    document: &PdfDocument,
    request: PageRequest,
    scratch: &mut Option<RenderScratch>,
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
    if scratch.is_none() {
        *scratch = Some(RenderScratch::new()?);
    }
    let scratch_ref = scratch.as_mut().expect("scratch was just initialized");
    let result = with_bounded_bmp_scratch(
        pixels_wide,
        pixels_high,
        &WINRT_DPI_SCALE_MILLI,
        scratch_ref,
        &page,
        |bytes| asset_image::decode_pdf_bmp(bytes, pixels_wide, pixels_high),
    );
    let image = match result {
        Ok(image) => image?,
        Err(error) => {
            // Drop potentially corrupted WinRT stream/options so the next
            // render on this worker starts clean.
            *scratch = None;
            return Err(error);
        }
    };
    Ok(RasterizedPage {
        current,
        count,
        width: layout.width,
        height: layout.height,
        image,
    })
}

fn with_bounded_bmp_scratch<T>(
    width: u32,
    height: u32,
    scale_cache: &AtomicU32,
    scratch: &mut RenderScratch,
    page: &PdfPage,
    decode: impl FnOnce(&[u8]) -> T,
) -> Result<T, Box<dyn std::error::Error>> {
    let max_bytes = u64::from(width) * u64::from(height) * 4 + 1024 * 1024;
    let (mut requested_width, mut requested_height) =
        pre_scaled_dimensions(width, height, scale_cache.load(Ordering::Relaxed));
    for retry in [false, true] {
        scratch.reset_stream()?;
        scratch.options.SetDestinationWidth(requested_width)?;
        scratch.options.SetDestinationHeight(requested_height)?;
        page.RenderWithOptionsToStreamAsync(&scratch.stream, &scratch.options)?
            .get()?;
        let total = scratch.stream.Size()?;
        if total < BMP_HEADER_LEN as u64 {
            return Err("The PDF page image is incomplete.".into());
        }
        // When the output is already within the hard byte cap, read the whole
        // BMP into the reusable buffer in a single WinRT call (skipping the
        // extra DataReader + LoadAsync header round trip).
        if total <= max_bytes {
            let len = u32::try_from(total)?;
            let read_target = scratch.read_buffer(len)?;
            let buffer = scratch
                .stream
                .GetInputStreamAt(0)?
                .ReadAsync(&read_target, len, InputStreamOptions::None)?
                .get()?;
            if buffer.Length()? != len {
                return Err("The PDF page image is incomplete.".into());
            }
            let access = buffer.cast::<IBufferByteAccess>()?;
            // SAFETY: this private, fully loaded buffer stays alive and unchanged
            // through header validation and decode.
            let ptr = unsafe { access.Buffer()? };
            if ptr.is_null() || total > isize::MAX as u64 {
                return Err("Invalid PDF page buffer.".into());
            }
            let bytes = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
            let (actual_width, actual_height) = parse_bmp_header(&bytes[..BMP_HEADER_LEN])?;
            observe_winrt_scale(
                scale_cache,
                requested_width,
                requested_height,
                actual_width,
                actual_height,
            );
            if !retry && (actual_width > width || actual_height > height) {
                (requested_width, requested_height) = retry_dimensions(
                    width,
                    height,
                    requested_width,
                    requested_height,
                    actual_width,
                    actual_height,
                );
                continue;
            }
            return Ok(decode(bytes));
        }
        // Oversized output (likely HiDPI overshoot on first try): probe only
        // the 54-byte header before rejecting or retrying.
        let istream = scratch.stream.GetInputStreamAt(0)?;
        let data = DataReader::CreateDataReader(&istream)?;
        let mut header = [0; BMP_HEADER_LEN];
        if data.LoadAsync(header.len() as u32)?.get()? != header.len() as u32 {
            return Err("The PDF page image is incomplete.".into());
        }
        data.ReadBytes(&mut header)?;
        let (actual_width, actual_height) = parse_bmp_header(&header)?;
        observe_winrt_scale(
            scale_cache,
            requested_width,
            requested_height,
            actual_width,
            actual_height,
        );
        if !retry && (actual_width > width || actual_height > height) {
            (requested_width, requested_height) = retry_dimensions(
                width,
                height,
                requested_width,
                requested_height,
                actual_width,
                actual_height,
            );
            continue;
        }
        return Err("The rendered PDF page image exceeds the preview size limit.".into());
    }
    unreachable!("the second render either returns the BMP or reports an error")
}

fn parse_bmp_header(header: &[u8]) -> Result<(u32, u32), Box<dyn std::error::Error>> {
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
    Ok((actual_width, actual_height))
}

#[cfg(test)]
fn render_bounded_bmp_with_scale(
    width: u32,
    height: u32,
    scale_cache: &AtomicU32,
    render: impl FnMut(u32, u32) -> windows::core::Result<InMemoryRandomAccessStream>,
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    with_bounded_bmp(width, height, scale_cache, render, <[u8]>::to_vec)
}

#[cfg(test)]
fn with_bounded_bmp<T>(
    width: u32,
    height: u32,
    scale_cache: &AtomicU32,
    mut render: impl FnMut(u32, u32) -> windows::core::Result<InMemoryRandomAccessStream>,
    decode: impl FnOnce(&[u8]) -> T,
) -> Result<T, Box<dyn std::error::Error>> {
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
        // Learn from every render, not only overshoots: moving a window
        // to a lower-DPI monitor shows up here as a smaller ratio (the
        // pre-scaled request comes back at or under target), and storing
        // it outright — increase or decrease — tracks the transition and
        // stops later pages rendering undersized under a stale ratio.
        observe_winrt_scale(
            scale_cache,
            requested_width,
            requested_height,
            actual_width,
            actual_height,
        );
        if !retry && (actual_width > width || actual_height > height) {
            // Use the observed scaling, since WinRT can return a larger
            // bitmap on high-DPI systems, and remember it for later pages.
            (requested_width, requested_height) = retry_dimensions(
                width,
                height,
                requested_width,
                requested_height,
                actual_width,
                actual_height,
            );
            continue;
        }
        if total > u64::from(width) * u64::from(height) * 4 + 1024 * 1024 {
            return Err("The rendered PDF page image exceeds the preview size limit.".into());
        }
        // Read from offset zero so the decoder can borrow the complete BMP.
        let len = u32::try_from(total)?;
        let buffer = target
            .GetInputStreamAt(0)?
            .ReadAsync(&Buffer::Create(len)?, len, InputStreamOptions::None)?
            .get()?;
        if buffer.Length()? != len {
            return Err("The PDF page image is incomplete.".into());
        }
        let access = buffer.cast::<IBufferByteAccess>()?;
        // SAFETY: this private, fully loaded buffer stays alive and unchanged
        // through decode. The callback cannot retain the borrowed slice.
        let ptr = unsafe { access.Buffer()? };
        if ptr.is_null() || total > isize::MAX as u64 {
            return Err("Invalid PDF page buffer.".into());
        }
        return Ok(decode(unsafe {
            std::slice::from_raw_parts(ptr, len as usize)
        }));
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

/// The next destination size after an oversized render: the target scaled
/// by observed/requested, i.e. `target * requested / actual` per axis (the
/// same value as `target * target / actual` only when the oversized attempt
/// was itself unscaled). Clamped to the target on both ends.
fn retry_dimensions(
    width: u32,
    height: u32,
    requested_width: u32,
    requested_height: u32,
    actual_width: u32,
    actual_height: u32,
) -> (u32, u32) {
    let scale_back = |target: u32, requested: u32, actual: u32| {
        let target = u64::from(target.max(1));
        ((target * u64::from(requested)) / u64::from(actual.max(1))).clamp(1, target) as u32
    };
    (
        scale_back(width, requested_width, actual_width),
        scale_back(height, requested_height, actual_height),
    )
}

/// Records the ratio a render actually came back at (per axis, keeping the
/// larger so both axes land at or under target on the next page), stored
/// outright so a move to a lower-DPI monitor lowers the cached ratio too
/// instead of leaving later pages pre-scaled undersized. A ratio at or
/// under 1:1 is stored as 1000 (no scaling).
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
    scale_cache.store(observed.max(SCALE_MILLI as u32), Ordering::Relaxed);
}

#[cfg(test)]
#[allow(dead_code)]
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
    // Anchor the worker's MTA apartment for the process lifetime first.
    // The forget is fire-and-forget, so acknowledge it with a blocking
    // read queued behind it: its reply proves the worker initialized its
    // apartment and processed the forget before this thread enters WinRT.
    // The empty document simply fails to open; the reply is irrelevant.
    // Without an anchor, a short-lived test thread that initialises and
    // tears down its own apartment can be the last MTA thread out, and a
    // later WinRT activation on the worker thread crashes in the runtime.
    // (Tests calling this hold `forget_test_lock`, so the forget below
    // cannot land inside another worker test's generation assertions.)
    if ensure_pdf_worker_started().is_ok() {
        forget_cached_documents();
        let _ = read_page_sizes(&RetainedPdf::Bytes(Arc::new(Vec::new())));
    }
    match Apartment::initialize() {
        Ok(apartment) => {
            let result = operation();
            // Do not drop the guard: RoUninitialize on a short-lived test
            // thread followed by WinRT activation on the PDF worker thread
            // in the same process crashes in the WinRT runtime. Test
            // threads are ephemeral; leak the (already balanced-on-exit)
            // initialisation instead.
            std::mem::forget(apartment);
            result
        }
        // WinRT's synchronous waits require an MTA. Leave an existing apartment intact.
        Err(error) if error.code() == RPC_E_CHANGED_MODE => thread::scope(|scope| {
            thread::Builder::new()
                .name("refract-pdf".into())
                .spawn_scoped(scope, move || {
                    let apartment = Apartment::initialize().map_err(io::Error::other)?;
                    let result = operation();
                    std::mem::forget(apartment);
                    result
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

    /// The shared worker test lock (see `pdf_view::pdf_worker_test_lock`):
    /// every test submitting jobs to this worker takes it, so a forget
    /// or an open in one cannot race another's assertions.
    fn forget_test_lock() -> std::sync::MutexGuard<'static, ()> {
        super::super::pdf_worker_test_lock()
    }

    /// A BMP stream whose actual dimensions are `numerator/denominator`
    /// times the requested ones, as a WinRT render on a scaled display
    /// comes back, with one sentinel byte after the header.
    fn scaled_bmp_stream(
        width: u32,
        height: u32,
        numerator: u32,
        denominator: u32,
    ) -> windows::core::Result<InMemoryRandomAccessStream> {
        let stream = InMemoryRandomAccessStream::new()?;
        let writer = DataWriter::CreateDataWriter(&stream.GetOutputStreamAt(0)?)?;
        let mut header = vec![0; BMP_HEADER_LEN];
        header[0] = b'B';
        header[1] = b'M';
        header[2..6].copy_from_slice(&((BMP_HEADER_LEN + 1) as u32).to_le_bytes());
        header[10..14].copy_from_slice(&(BMP_HEADER_LEN as u32).to_le_bytes());
        header[14..18].copy_from_slice(&40u32.to_le_bytes());
        header[18..22].copy_from_slice(&(width * numerator / denominator).to_le_bytes());
        header[22..26].copy_from_slice(&(height * numerator / denominator).to_le_bytes());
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

    /// A BMP stream sized at twice the requested dimensions, as a HiDPI
    /// WinRT render comes back, with one sentinel byte after the header.
    fn oversized_bmp_stream(
        width: u32,
        height: u32,
    ) -> windows::core::Result<InMemoryRandomAccessStream> {
        scaled_bmp_stream(width, height, 2, 1)
    }

    fn render_scaled_by(
        scale: &AtomicU32,
        width: u32,
        height: u32,
        numerator: u32,
        denominator: u32,
        requests: &mut Vec<(u32, u32)>,
    ) -> io::Result<Vec<u8>> {
        render_bounded_bmp_with_scale(width, height, scale, |width, height| {
            requests.push((width, height));
            scaled_bmp_stream(width, height, numerator, denominator)
        })
        .map_err(|error| io::Error::other(error.to_string()))
    }

    #[test]
    fn retries_an_oversized_winrt_bitmap_without_opening_a_window() {
        let _guard = forget_test_lock();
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
        let _guard = forget_test_lock();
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
    fn retries_with_target_times_requested_over_actual_after_prescaling() {
        let _guard = forget_test_lock();
        // Cached 1.5x pre-scales the first attempt to 800x600, but the
        // display now renders at 2x, so that attempt still overshoots its
        // 1200x900 target. The retry must scale by target*requested/actual
        // (1200*800/1600 = 600), not target*target/actual (900, which with
        // the true 2x ratio would still overshoot the target).
        let scale = AtomicU32::new(1500);
        let mut requests = Vec::new();
        let bmp = with_mta(|| render_scaled_by(&scale, 1200, 900, 2, 1, &mut requests)).unwrap();
        assert_eq!(requests, [(800, 600), (600, 450)]);
        assert_eq!(&bmp[18..22], &1200u32.to_le_bytes());
        assert_eq!(&bmp[22..26], &900u32.to_le_bytes());
        assert_eq!(scale.load(Ordering::Relaxed), 2000);
    }

    #[test]
    fn tracks_winrt_dpi_scale_across_monitor_transitions_and_exact_target() {
        let _guard = forget_test_lock();
        let scale = AtomicU32::new(0);
        let phases = with_mta(|| {
            let mut all = Vec::new();
            // Transition up (no cache -> 2x): full-size probe overshoots,
            // retry lands exactly on target; cache learns 2000.
            let (mut requests, mut scales) = (Vec::new(), Vec::new());
            render_scaled_by(&scale, 1200, 900, 2, 1, &mut requests)?;
            scales.push(scale.load(Ordering::Relaxed));
            all.push((requests, scales));
            // Transition down (2x cached -> 1.5x display): the pre-scaled
            // 600x450 request comes back at 900x675, accepted in one
            // render, and the cache drops to 1500.
            let (mut requests, mut scales) = (Vec::new(), Vec::new());
            render_scaled_by(&scale, 1200, 900, 3, 2, &mut requests)?;
            scales.push(scale.load(Ordering::Relaxed));
            all.push((requests, scales));
            // Exact target at 1.5x: pre-scaled request returns exactly the
            // target size and is accepted without a second render.
            let (mut requests, mut scales) = (Vec::new(), Vec::new());
            render_scaled_by(&scale, 1200, 900, 3, 2, &mut requests)?;
            scales.push(scale.load(Ordering::Relaxed));
            all.push((requests, scales));
            // Transition down to 1x: pre-scaled request returns itself,
            // accepted once, cache drops to 1000 (no scaling).
            let (mut requests, mut scales) = (Vec::new(), Vec::new());
            render_scaled_by(&scale, 1200, 900, 1, 1, &mut requests)?;
            scales.push(scale.load(Ordering::Relaxed));
            all.push((requests, scales));
            // Exact target at 1x: unscaled request, one render, cache 1000.
            let (mut requests, mut scales) = (Vec::new(), Vec::new());
            let bmp = render_scaled_by(&scale, 1200, 900, 1, 1, &mut requests)?;
            scales.push(scale.load(Ordering::Relaxed));
            all.push((requests, scales));
            Ok((all, bmp))
        })
        .unwrap();
        let (phases, bmp) = phases;
        assert_eq!(
            phases,
            [
                (vec![(1200, 900), (600, 450)], vec![2000]),
                (vec![(600, 450)], vec![1500]),
                (vec![(800, 600)], vec![1500]),
                (vec![(800, 600)], vec![1000]),
                (vec![(1200, 900)], vec![1000]),
            ]
        );
        assert_eq!(&bmp[18..22], &1200u32.to_le_bytes());
        assert_eq!(&bmp[22..26], &900u32.to_le_bytes());
    }

    #[test]
    fn forget_cached_documents_clears_the_worker_cache() {
        let _guard = forget_test_lock();
        // Idle state (no worker ever started for this state): forgetting
        // is a no-op and must not block, spawn, or panic.
        forget_worker(&Mutex::new(None), CACHE_GENERATION.load(Ordering::Acquire));
        forget_cached_documents();

        let stream = "0.2 0.4 0.7 rg\n10 30 170 100 re f\n";
        let objects: [String; _] = [
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] /Resources << >> /Contents 5 0 R >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 300] /Resources << >> /Contents 5 0 R >>".into(),
            format!("<< /Length {} >>\nstream\n{stream}endstream", stream.len()),
        ];
        let pdf = Arc::new(crate::pdf_test_fixture::document(&objects));
        let retained = RetainedPdf::Bytes(pdf.clone());
        let dims = |sizes: &[PageSize]| {
            sizes
                .iter()
                .map(|size| (size.width, size.height))
                .collect::<Vec<_>>()
        };
        let sizes = read_page_sizes(&RetainedPdf::Bytes(pdf.clone())).unwrap();
        assert_eq!(sizes.len(), 2);
        let expected = dims(&sizes);

        // Dropping the cached stream-backed document must not poison the
        // worker: the same retained PDF reopens and renders identically.
        forget_cached_documents();
        forget_cached_documents();
        assert_eq!(dims(&read_page_sizes(&retained).unwrap()), expected);
        let frame = raster_pdf_bytes(pdf.clone(), PageRequest::project_file(1)).unwrap();
        assert_eq!(frame.image.as_bytes(0).unwrap().len(), 300 * 450 * 4);
        forget_cached_documents();
    }

    #[test]
    fn forget_does_not_block_and_supersedes_queued_renders() {
        let _guard = forget_test_lock();
        use std::time::Duration;

        let stream = "0.2 0.4 0.7 rg\n10 30 170 100 re f\n";
        let objects: [String; _] = [
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] /Resources << >> /Contents 5 0 R >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 300] /Resources << >> /Contents 5 0 R >>".into(),
            format!("<< /Length {} >>\nstream\n{stream}endstream", stream.len()),
        ];
        let pdf = Arc::new(crate::pdf_test_fixture::document(&objects));
        let retained = RetainedPdf::Bytes(pdf);
        // Sync with the worker: this blocking read sits behind any earlier
        // forget, so its reply proves the cache clear has been processed
        // and the worker is idle.
        read_page_sizes(&retained).unwrap();
        forget_cached_documents();
        read_page_sizes(&retained).unwrap();

        // Gate the worker: it signals `started`, then blocks until
        // released, so a job queued behind it cannot start and this test
        // controls the ordering without relying on render durations.
        let (gate_started_out, gate_started) = mpsc::channel();
        let (gate_release_out, gate_release) = mpsc::channel();
        let (gate_reply_out, gate_reply) = mpsc::channel();
        dispatch(PdfJob::Gate {
            started: gate_started_out,
            release: gate_release,
            reply: gate_reply_out,
        })
        .unwrap();
        gate_started.recv().unwrap();

        // Queue renders dispatched at the current generation behind the
        // gate; they cannot be dequeued until the gate opens. The
        // abortable one is a preview render; the uncancellable one
        // stands in for a thumbnail/asset render.
        let generation = CACHE_GENERATION.load(Ordering::Acquire);
        let (stale_reply, stale_result) = mpsc::channel();
        dispatch(PdfJob::Render {
            key: RetainedKey::from_retained(&retained),
            generation,
            abort_if_superseded: true,
            cancel: None,
            request: PageRequest::project_file(1),
            reply: stale_reply,
        })
        .unwrap();
        let (shared_reply, shared_result) = mpsc::channel();
        dispatch(PdfJob::Render {
            key: RetainedKey::from_retained(&retained),
            generation,
            abort_if_superseded: false,
            cancel: None,
            request: PageRequest::project_file(1),
            reply: shared_reply,
        })
        .unwrap();

        // Forgetting must complete while the worker is still gated; run
        // it on its own thread and use a timeout only to detect a
        // blocking forget (the gated worker would hold one forever).
        let (forgot_out, forgot) = mpsc::channel();
        thread::spawn(move || {
            forget_cached_documents();
            let _ = forgot_out.send(());
        });
        forgot
            .recv_timeout(Duration::from_secs(10))
            .expect("forget_cached_documents blocked behind the gated PDF worker");
        // The worker is still gated, so the queued render is still
        // unanswered; a blocking forget could not have returned yet.
        assert!(
            matches!(stale_result.try_recv(), Err(mpsc::TryRecvError::Empty)),
            "forget_cached_documents waited for the queued render"
        );

        // Open the gate: the gated job completes normally, then the
        // queued render is seen as superseded.
        gate_release_out.send(()).unwrap();
        gate_reply.recv().unwrap();
        // The queued render was superseded by the forget and skipped
        // without invoking WinRT.
        let stale = match stale_result.recv().unwrap() {
            Ok(_) => panic!("superseded render unexpectedly succeeded"),
            Err(error) => error,
        };
        assert_eq!(stale.kind(), io::ErrorKind::Interrupted);
        assert!(stale.to_string().contains("superseded"), "{stale}");
        // The uncancellable render queued at the same generation is
        // not aborted by the forget: it renders scoped and succeeds.
        let shared = shared_result.recv().unwrap().unwrap();
        assert_eq!(shared.current, 1);

        // A fresh render after the forget reopens the cleared cache.
        let frame = raster_retained_pdf(&retained, PageRequest::project_file(1)).unwrap();
        assert_eq!(frame.current, 1);
        forget_cached_documents();
    }

    #[test]
    fn delayed_forget_keeps_the_entry_cached_at_its_generation() {
        let _guard = forget_test_lock();
        let stream = "0.2 0.4 0.7 rg\n10 30 170 100 re f\n";
        let objects: [String; _] = [
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] /Resources << >> /Contents 5 0 R >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 300] /Resources << >> /Contents 5 0 R >>".into(),
            format!("<< /Length {} >>\nstream\n{stream}endstream", stream.len()),
        ];
        let retained = RetainedPdf::Bytes(Arc::new(crate::pdf_test_fixture::document(&objects)));

        // Run against a dedicated worker with its own generation and
        // open counter: jobs other tests submit to the shared worker
        // (including work deferred past a gpui test's lock release,
        // during harness teardown) cannot bump this generation, evict
        // this entry, or increment this counter mid-assertion.
        let generation = AtomicU64::new(7);
        let opens = AtomicU64::new(0);
        // Scoped thread: the channel is created inside the closure so
        // the sender drops when it returns (including on assertion
        // panic), closing the channel so the worker exits and the
        // scope joins it before the borrowed atomics go away. Nothing
        // is leaked.
        thread::scope(|scope| {
            let (sender, receiver) = mpsc::channel();
            let generation_ref = &generation;
            let opens_ref = &opens;
            scope.spawn(move || pdf_worker_loop(receiver, generation_ref, opens_ref));
            let key = || RetainedKey::from_retained(&retained);
            let page_sizes_at = |generation: u64| {
                let (reply, result) = mpsc::channel();
                sender
                    .send(PdfJob::PageSizes {
                        key: key(),
                        generation,
                        reply,
                    })
                    .unwrap();
                result.recv().unwrap().unwrap()
            };

            // Cache the document at generation 7.
            assert_eq!(page_sizes_at(7).len(), 2);
            assert_eq!(opens.load(Ordering::SeqCst), 1);

            // Advance the dedicated generation without delivering its
            // Forget yet (the bump/send race in forget_cached_documents),
            // then run a same-key render at the new generation. It must
            // not reuse the older-generation entry; it reopens at 8.
            generation.store(8, Ordering::SeqCst);
            let (reply, result) = mpsc::channel();
            sender
                .send(PdfJob::Render {
                    key: key(),
                    generation: 8,
                    abort_if_superseded: true,
                    cancel: None,
                    request: PageRequest::project_file(0),
                    reply,
                })
                .unwrap();
            let frame = result.recv().unwrap().unwrap();
            assert_eq!(frame.current, 0);
            assert_eq!(
                opens.load(Ordering::SeqCst),
                2,
                "same-key job reused the older-generation cache entry"
            );

            // Deliver the delayed Forget for generation 8 and sync behind
            // it with a blocking read: the entry cached at 8 survives, so
            // the read is a hit and opens nothing.
            sender.send(PdfJob::Forget { generation: 8 }).unwrap();
            assert_eq!(page_sizes_at(8).len(), 2);
            assert_eq!(
                opens.load(Ordering::SeqCst),
                2,
                "delayed Forget cleared the current-generation entry"
            );
        });
    }

    #[test]
    fn renders_and_fits_a_page_without_opening_a_window() {
        let _guard = forget_test_lock();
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

    #[test]
    fn repeated_text_extraction_reuses_one_parse_until_forgotten() {
        let _guard = forget_test_lock();
        let first_text = "BT /F1 12 Tf 30 390 Td (First page) Tj ET\n";
        let second_text = "BT /F1 12 Tf 30 390 Td (Second page) Tj ET\n";
        let objects: [String; _] = [
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 450] /Resources << /Font << /F1 7 0 R >> >> /Contents 5 0 R /Annots [8 0 R] >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 450] /Resources << /Font << /F1 7 0 R >> >> /Contents 6 0 R >>".into(),
            format!(
                "<< /Length {} >>\nstream\n{first_text}endstream",
                first_text.len()
            ),
            format!(
                "<< /Length {} >>\nstream\n{second_text}endstream",
                second_text.len()
            ),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
            "<< /Type /Annot /Subtype /Link /Rect [100 315 200 375] /Dest [4 0 R /Fit] >>".into(),
        ];
        let retained = RetainedPdf::Bytes(Arc::new(crate::pdf_test_fixture::document(&objects)));

        forget_cached_documents();
        let parses = || HAYRO_PARSE_COUNT.load(Ordering::SeqCst);
        let baseline = parses();

        // Both pages' lazy text comes from the single cached parse.
        let first = read_retained_text(&retained, 0, cache_generation()).unwrap();
        assert_eq!(first.text(0..first.len()), "First page");
        assert_eq!(parses(), baseline + 1);
        let second = read_retained_text(&retained, 1, cache_generation()).unwrap();
        assert_eq!(second.text(0..second.len()), "Second page");
        assert_eq!(parses(), baseline + 1);

        // Links share that parse instead of opening the PDF again.
        let sizes = read_page_sizes(&retained);
        let links = read_cached_links(&retained, cache_generation()).unwrap();
        assert_eq!(sizes.unwrap().len(), 2);
        assert_eq!(links[0].len(), 1);
        assert_eq!(parses(), baseline + 1);

        // Forgetting releases the cached parse: the next read parses
        // again and still returns the same text.
        forget_cached_documents();
        let again = read_retained_text(&retained, 0, cache_generation()).unwrap();
        assert_eq!(again.text(0..again.len()), "First page");
        assert_eq!(parses(), baseline + 2);
        forget_cached_documents();
    }

    fn two_page_retained() -> RetainedPdf {
        let stream = "0.2 0.4 0.7 rg\n10 30 170 100 re f\n";
        let objects: [String; _] = [
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] /Resources << >> /Contents 5 0 R >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 300] /Resources << >> /Contents 5 0 R >>".into(),
            format!("<< /Length {} >>\nstream\n{stream}endstream", stream.len()),
        ];
        RetainedPdf::Bytes(Arc::new(crate::pdf_test_fixture::document(&objects)))
    }

    #[test]
    fn superseded_page_size_read_does_not_recache_the_document() {
        let _guard = forget_test_lock();
        let retained = two_page_retained();
        // Run on a dedicated single worker so open counts are deterministic
        // (the shared pool distributes reads across two workers).
        let generation = AtomicU64::new(1);
        let opens = AtomicU64::new(0);
        thread::scope(|scope| {
            let (sender, receiver) = mpsc::channel();
            let gen_ref = &generation;
            let opens_ref = &opens;
            scope.spawn(move || pdf_worker_loop(receiver, gen_ref, opens_ref));
            let read_at = |job_gen: u64| {
                let (reply, result) = mpsc::channel();
                sender
                    .send(PdfJob::PageSizes {
                        key: RetainedKey::from_retained(&retained),
                        generation: job_gen,
                        reply,
                    })
                    .unwrap();
                result.recv().unwrap().unwrap()
            };

            assert_eq!(read_at(1).len(), 2);
            assert_eq!(opens.load(Ordering::SeqCst), 1);

            // Bump generation and send Forget before the stale read at gen 1:
            // it must run scoped and leave the cache empty.
            generation.store(2, Ordering::SeqCst);
            sender.send(PdfJob::Forget { generation: 2 }).unwrap();
            assert_eq!(read_at(1).len(), 2);
            let before = opens.load(Ordering::SeqCst);
            assert_eq!(read_at(2).len(), 2);
            assert_eq!(
                opens.load(Ordering::SeqCst),
                before + 1,
                "superseded read recached the document"
            );
            let before = opens.load(Ordering::SeqCst);
            assert_eq!(read_at(2).len(), 2);
            assert_eq!(
                opens.load(Ordering::SeqCst),
                before,
                "current-generation read should hit the cache"
            );
        });
    }

    #[test]
    fn superseded_preview_render_is_interrupted_at_its_captured_generation() {
        let _guard = forget_test_lock();
        let retained = two_page_retained();
        forget_cached_documents();
        let generation = cache_generation();
        read_page_sizes(&retained).unwrap();

        forget_cached_documents();
        let frame =
            raster_retained_pdf_at_generation(&retained, PageRequest::project_file(0), generation);
        assert_eq!(
            frame.err().map(|error| error.kind()),
            Some(io::ErrorKind::Interrupted)
        );
        // A render at the current generation still succeeds.
        let frame = raster_retained_pdf(&retained, PageRequest::project_file(0)).unwrap();
        assert_eq!(frame.current, 0);
        forget_cached_documents();
    }
}
