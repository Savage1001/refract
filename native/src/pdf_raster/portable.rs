use super::{MAX_PDF_PAGES, PageLayout, PageRequest, PageSize, page_layout};
use crate::tex::{PreviewFile, RetainedPdf};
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
use std::{
    any::Any,
    collections::VecDeque,
    io,
    panic::AssertUnwindSafe,
    sync::{
        Arc, Condvar, Mutex, MutexGuard, OnceLock,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
};

pub struct Page {
    pub current: u32,
    pub count: u32,
    pub layout: PageLayout,
    pub rgba: Vec<u8>,
}

/// Number of dedicated portable-render workers, scaled to the machine
/// (2..=4). The preview schedules background renders with the same bound
/// (see `max_concurrent_page_renders` in `pdf_view.rs`), so every
/// in-flight render has a worker without oversubscribing the machine.
/// Each worker owns one parsed document and its render cache at a time.
fn worker_count() -> usize {
    static COUNT: OnceLock<usize> = OnceLock::new();
    *COUNT.get_or_init(|| {
        std::thread::available_parallelism()
            .map(|n| n.get().clamp(2, 4))
            .unwrap_or(2)
    })
}

/// Bumped every time the viewport supersedes its document. Jobs carry the
/// generation from dispatch time; workers drop their cached document once
/// the global generation moves past the one they cached under. A stale
/// render is aborted outright, while stale sizes/parsed reads still run
/// through a scoped parse instead of caching anything.
static CACHE_GENERATION: AtomicU64 = AtomicU64::new(0);

/// The shared work queue every job is dispatched onto. Any idle worker
/// pulls the next job, so a slow page on one worker never blocks jobs
/// queued behind it for the others (no round-robin head-of-line blocking).
struct SharedQueue {
    state: Mutex<QueueState>,
    available: Condvar,
}

struct QueueState {
    jobs: VecDeque<Job>,
    alive_workers: usize,
}

impl SharedQueue {
    fn new() -> Self {
        Self {
            state: Mutex::new(QueueState {
                jobs: VecDeque::new(),
                alive_workers: 0,
            }),
            available: Condvar::new(),
        }
    }
}

static WORK_QUEUE: OnceLock<Arc<SharedQueue>> = OnceLock::new();

/// Decrements the shared queue's live-worker count when a worker exits
/// (including by panicking out of its loop), so the next dispatch spawns
/// a replacement and the pool returns to `worker_count()`.
struct WorkerGuard(Arc<SharedQueue>);

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        let mut state = locked(&self.0.state);
        state.alive_workers = state.alive_workers.saturating_sub(1);
    }
}

/// A borrowed-document read running on a worker: takes the parsed `Pdf`
/// and the page sizes the worker already computed for it, and returns its
/// result type-erased for the reply channel.
type BorrowedPdfJob =
    Box<dyn FnOnce(&Pdf, &[PageSize]) -> Result<Box<dyn Any + Send>, io::Error> + Send>;

enum Job {
    Sizes {
        document: RetainedPdf,
        generation: u64,
        reply: mpsc::Sender<io::Result<Vec<PageSize>>>,
    },
    Render {
        document: RetainedPdf,
        generation: u64,
        request: PageRequest,
        /// Viewport renders opt into superseded-render abortion; renders
        /// for unrelated callers (thumbnails, asset previews) must not be
        /// cancelled by the preview's generation bumps, so they stay false.
        abort_if_superseded: bool,
        reply: mpsc::Sender<io::Result<Page>>,
    },
    Parsed {
        document: RetainedPdf,
        generation: u64,
        use_pdf: BorrowedPdfJob,
        reply: mpsc::Sender<Result<Box<dyn Any + Send>, io::Error>>,
    },
}

enum Action {
    Sizes(mpsc::Sender<io::Result<Vec<PageSize>>>),
    Render(PageRequest, mpsc::Sender<io::Result<Page>>),
    Parsed(
        BorrowedPdfJob,
        mpsc::Sender<Result<Box<dyn Any + Send>, io::Error>>,
    ),
}

impl Action {
    fn reply_err(&self, error: io::Error) {
        match self {
            Action::Sizes(reply) => {
                let _ = reply.send(Err(error));
            }
            Action::Render(_, reply) => {
                let _ = reply.send(Err(error));
            }
            Action::Parsed(_, reply) => {
                let _ = reply.send(Err(error));
            }
        }
    }
}

/// Supersede every cached portable document. The preview calls this when
/// a new PDF revision replaces the current one. The generation is bumped
/// under the queue lock and every worker is woken, so idle workers drop
/// their cached document right away instead of holding the superseded
/// parse until their next job; busy workers observe it before their next
/// job. No per-worker forget message has to chase them.
pub fn forget_cached_documents() {
    // Always go through `shared_queue()` (which only allocates the queue,
    // starting no workers) instead of skipping the notification when the
    // queue does not exist yet: a concurrent first dispatch could
    // otherwise initialize the queue, cache a document, and put its
    // worker to sleep before an un-notified bump. Holding the lock while
    // bumping closes the lost-wakeup window for workers that do exist.
    let queue = shared_queue();
    let state = locked(&queue.state);
    CACHE_GENERATION.fetch_add(1, Ordering::SeqCst);
    drop(state);
    queue.available.notify_all();
}

/// Lock without cascading a poisoned lock into the next PDF operation; these
/// locks are only held for bookkeeping, with all hayro work running on the
/// workers outside them.
fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A handle to a PDF parsed (and kept parsed) by the portable workers.
///
/// Opening parses the document on a worker and records its page sizes;
/// renders and borrowed-document reads dispatch back to the workers, where
/// the parsed document and its `RenderCache` stay warm between pages.
pub struct PortablePdfDocument {
    document: RetainedPdf,
    sizes: Vec<PageSize>,
}

impl PortablePdfDocument {
    pub fn open(document: &RetainedPdf) -> io::Result<Self> {
        Ok(Self {
            document: clone_retained(document),
            sizes: dispatch_sizes(document)?,
        })
    }

    pub fn page_sizes(&self) -> io::Result<Vec<PageSize>> {
        check_page_count(self.sizes.clone())
    }

    /// Render one page through this preview-bound handle. A render
    /// superseded while queued (the preview moved to a new revision)
    /// aborts with `Interrupted` instead of spending a worker on a page
    /// nobody will show.
    pub fn render(&self, request: PageRequest) -> io::Result<Page> {
        dispatch_render(&self.document, request, true)
    }

    /// Borrow the parsed document on a worker thread. This is the reusable
    /// interface for metadata, links, and text readers that currently
    /// reopen the PDF: they run against the already-parsed document
    /// instead of paying for another parse per read.
    pub fn with_pdf<T: Send + 'static>(
        &self,
        use_pdf: impl FnOnce(&Pdf) -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        dispatch_with_pdf_at(
            &self.document,
            CACHE_GENERATION.load(Ordering::SeqCst),
            use_pdf,
        )
    }

    pub fn document(&self) -> &RetainedPdf {
        &self.document
    }
}

pub fn read_retained_page_sizes(document: &RetainedPdf) -> io::Result<Vec<PageSize>> {
    check_page_count(dispatch_sizes(document)?)
}

/// Render one page for a caller whose result must survive the preview
/// superseding its document (project thumbnails, asset previews): a
/// queued render still executes through a scoped parse when its
/// generation is stale, and only the cache check observes generations.
pub fn render_retained(document: &RetainedPdf, request: PageRequest) -> io::Result<Page> {
    dispatch_render(document, request, false)
}

/// Render one page for the preview viewport: if the render is superseded
/// while queued, abort it with `Interrupted` rather than rasterizing a
/// page the viewport has already moved past.
pub fn render_retained_cancellable(
    document: &RetainedPdf,
    request: PageRequest,
) -> io::Result<Page> {
    render_retained_cancellable_at(document, request, current_generation())
}

/// [`render_retained_cancellable`] at a previously captured cache
/// generation (see [`cache_generation`]), matching the other `_at`
/// reads (`read_retained_document_at`, `read_retained_text_at`): the
/// captured generation is carried all the way into the worker's
/// queued-job check, so a render superseded while queued aborts with
/// `Interrupted` rather than rasterizing a page the viewport has already
/// moved past. It is never recaptured here, so a forget landing between
/// the caller's capture and this dispatch cannot silently re-stamp the
/// job with the new generation and re-cache the superseded document.
pub fn render_retained_cancellable_at(
    document: &RetainedPdf,
    request: PageRequest,
    generation: u64,
) -> io::Result<Page> {
    dispatch_render_at(document, request, true, generation)
}

/// The live cache generation. Callers that schedule background work
/// capture this when the work is queued and pass it back through the
/// `_at` reads below, so a read queued before a forget cannot re-cache
/// the superseded document under the new generation.
pub fn cache_generation() -> u64 {
    current_generation()
}

/// Page sizes and links from the one cached parse of the document.
/// Reading the sizes and the links used to parse the PDF twice per load.
#[cfg(feature = "pdf-links")]
pub fn read_retained_document(
    document: &RetainedPdf,
) -> io::Result<(Vec<PageSize>, Vec<Vec<super::links::PdfLink>>)> {
    read_retained_document_at(document, current_generation())
}

/// [`read_retained_document`] at a captured cache generation: a
/// generation superseded by a forget in the meantime answers through
/// a scoped parse instead of re-caching the old document.
#[cfg(feature = "pdf-links")]
pub fn read_retained_document_at(
    document: &RetainedPdf,
    generation: u64,
) -> io::Result<(Vec<PageSize>, Vec<Vec<super::links::PdfLink>>)> {
    dispatch_borrowed(document, generation, |pdf, sizes| {
        // Reuse the sizes the worker computed when it parsed the
        // document, and refuse oversized documents before walking
        // their links.
        let sizes = check_page_count(sizes.to_vec())?;
        Ok((sizes, super::links::document_links_from_pdf(pdf)))
    })
}

/// Text of one page from the one cached parse of the document.
#[cfg(feature = "pdf-text")]
pub fn read_retained_text(document: &RetainedPdf, index: u32) -> io::Result<super::text::TextPage> {
    read_retained_text_at(document, index, current_generation())
}

/// [`read_retained_text`] at a captured cache generation (see
/// [`read_retained_document_at`]).
#[cfg(feature = "pdf-text")]
pub fn read_retained_text_at(
    document: &RetainedPdf,
    index: u32,
    generation: u64,
) -> io::Result<super::text::TextPage> {
    dispatch_with_pdf_at(document, generation, move |pdf| {
        super::text::page_text_from_pdf(pdf, index)
    })
}

/// Run `use_pdf` against the cached parsed document on a worker thread.
/// The closure runs on the worker that owns the parse, so capture only
/// `Send` state (typically `Arc` clones) into it.
pub fn with_parsed_document<T: Send + 'static>(
    document: &RetainedPdf,
    use_pdf: impl FnOnce(&Pdf) -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    dispatch_with_pdf_at(document, CACHE_GENERATION.load(Ordering::SeqCst), use_pdf)
}

fn check_page_count(sizes: Vec<PageSize>) -> io::Result<Vec<PageSize>> {
    if sizes.len() > MAX_PDF_PAGES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "The PDF has too many pages to preview.",
        ));
    }
    Ok(sizes)
}

fn clone_retained(document: &RetainedPdf) -> RetainedPdf {
    match document {
        RetainedPdf::Bytes(bytes) => RetainedPdf::Bytes(bytes.clone()),
        RetainedPdf::File(file) => RetainedPdf::File(file.clone()),
    }
}

fn current_generation() -> u64 {
    CACHE_GENERATION.load(Ordering::SeqCst)
}

fn dispatch_sizes(document: &RetainedPdf) -> io::Result<Vec<PageSize>> {
    let (reply, result) = mpsc::channel();
    dispatch(Job::Sizes {
        document: clone_retained(document),
        generation: current_generation(),
        reply,
    })?;
    result
        .recv()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Couldn’t open PDF."))?
}

fn dispatch_render(
    document: &RetainedPdf,
    request: PageRequest,
    abort_if_superseded: bool,
) -> io::Result<Page> {
    dispatch_render_at(document, request, abort_if_superseded, current_generation())
}

fn dispatch_render_at(
    document: &RetainedPdf,
    request: PageRequest,
    abort_if_superseded: bool,
    generation: u64,
) -> io::Result<Page> {
    let (reply, result) = mpsc::channel();
    dispatch(Job::Render {
        document: clone_retained(document),
        generation,
        request,
        abort_if_superseded,
        reply,
    })?;
    result
        .recv()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Couldn’t render this PDF page."))?
}

fn dispatch_with_pdf_at<T: Send + 'static>(
    document: &RetainedPdf,
    generation: u64,
    use_pdf: impl FnOnce(&Pdf) -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    dispatch_borrowed(document, generation, move |pdf, _sizes| use_pdf(pdf))
}

fn dispatch_borrowed<T: Send + 'static>(
    document: &RetainedPdf,
    generation: u64,
    use_pdf: impl FnOnce(&Pdf, &[PageSize]) -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let use_pdf: BorrowedPdfJob =
        Box::new(move |pdf, sizes| Ok(Box::new(use_pdf(pdf, sizes)) as Box<dyn Any + Send>));
    let (reply, result) = mpsc::channel();
    dispatch(Job::Parsed {
        document: clone_retained(document),
        generation,
        use_pdf,
        reply,
    })?;
    let boxed = result
        .recv()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Couldn’t open PDF."))??;
    boxed
        .downcast::<io::Result<T>>()
        .map(|boxed| *boxed)
        .map_err(|_| io::Error::other("Portable PDF worker returned the wrong type."))?
}

fn dispatch(job: Job) -> io::Result<()> {
    let queue = ensure_workers()?;
    {
        let mut state = locked(&queue.state);
        state.jobs.push_back(job);
    }
    queue.available.notify_one();
    Ok(())
}

fn shared_queue() -> Arc<SharedQueue> {
    WORK_QUEUE
        .get_or_init(|| Arc::new(SharedQueue::new()))
        .clone()
}

/// Top the pool back up to `worker_count()` live workers (replacing any
/// that stopped) and return the shared queue to dispatch onto. The queue
/// lock is held for the whole top-up, so concurrent dispatches serialize
/// here instead of enqueueing against slots that are merely reserved:
/// `alive_workers` only counts threads that were actually spawned. New
/// workers block on the queue lock until the top-up releases it.
fn ensure_workers() -> io::Result<Arc<SharedQueue>> {
    let queue = shared_queue();
    let mut state = locked(&queue.state);
    while state.alive_workers < worker_count() {
        let worker_queue = queue.clone();
        match thread::Builder::new()
            .name("refract-portable-pdf".into())
            .spawn(move || run_worker(worker_queue))
        {
            Ok(_) => state.alive_workers += 1,
            Err(error) => return Err(io::Error::other(error)),
        }
    }
    drop(state);
    Ok(queue)
}

#[cfg(test)]
fn live_worker_count() -> usize {
    locked(&shared_queue().state).alive_workers
}

/// The worker loop. It owns the parsed document, its `RenderCache`, and its
/// rasterizer `Resources` as locals for as long as it handles jobs for that
/// document, which is what lets hayro's borrowed cache lifetimes stay sound
/// without the cache ever leaving this thread. A job for a different
/// document drops the cache before the PDF it references, and so does the
/// generation check before each job.
fn run_worker(queue: Arc<SharedQueue>) {
    let _guard = WorkerGuard(queue.clone());
    let mut resources = Resources::new();
    let mut generation = 0u64;
    let mut anchor: Option<DocumentAnchor> = None;
    let mut pdf: Option<Pdf> = None;
    let mut cache: Option<RenderCache> = None;
    let mut sizes: Vec<PageSize> = Vec::new();
    loop {
        // Drop the cached document if the global generation moved past
        // the one it was cached under while this worker was busy or idle.
        // `forget_cached_documents` wakes idle workers so this runs even
        // when no further job arrives.
        let global_generation = CACHE_GENERATION.load(Ordering::Acquire);
        if global_generation > generation {
            generation = global_generation;
            cache = None;
            pdf = None;
            anchor = None;
            sizes.clear();
        }
        // Pull the next job off the shared queue; any idle worker wakes
        // for work instead of sitting behind another worker's queue. The
        // generation is re-checked before every wait, so a forget that
        // lands while the queue is empty breaks out with no job and the
        // loop above releases the cache.
        let job = {
            let mut state = locked(&queue.state);
            loop {
                if let Some(job) = state.jobs.pop_front() {
                    break Some(job);
                }
                if CACHE_GENERATION.load(Ordering::Acquire) > generation {
                    break None;
                }
                state = queue
                    .available
                    .wait(state)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        };
        let Some(job) = job else {
            continue;
        };
        // Before handling the job, drop the cached document if the global
        // generation moved past the one it was cached under after the
        // dequeue above.
        let global_generation = CACHE_GENERATION.load(Ordering::Acquire);
        if global_generation > generation {
            generation = global_generation;
            cache = None;
            pdf = None;
            anchor = None;
            sizes.clear();
        }
        let (document, job_generation, panic_message, abort_if_superseded, action) = match job {
            Job::Sizes {
                document,
                generation: job_generation,
                reply,
            } => (
                document,
                job_generation,
                "Couldn’t open PDF.",
                false,
                Action::Sizes(reply),
            ),
            Job::Render {
                document,
                generation: job_generation,
                request,
                abort_if_superseded,
                reply,
            } => (
                document,
                job_generation,
                "Couldn’t render this PDF page.",
                abort_if_superseded,
                Action::Render(request, reply),
            ),
            Job::Parsed {
                document,
                generation: job_generation,
                use_pdf,
                reply,
            } => (
                document,
                job_generation,
                "Couldn’t open PDF.",
                false,
                Action::Parsed(use_pdf, reply),
            ),
        };
        // A render superseded while queued is not worth opening, parsing,
        // and rasterizing: abort it immediately and let the caller drop
        // it. Only viewport renders opt in; every other job (including
        // thumbnail and asset renders) answers below through the scoped
        // or cached path regardless of generation.
        if abort_if_superseded
            && matches!(&action, Action::Render(..))
            && job_generation < generation.max(CACHE_GENERATION.load(Ordering::Acquire))
        {
            action.reply_err(io::Error::new(io::ErrorKind::Interrupted, "superseded"));
            continue;
        }
        // The mapped or buffered input is immutable. Parser state is local
        // to the worker; hayro calls below catch their own panics, and a
        // panicking render resets the render cache afterwards.
        let mut panicked = false;
        if job_generation < generation || job_generation < CACHE_GENERATION.load(Ordering::SeqCst) {
            // Superseded while queued (the live-generation check also
            // covers a worker that had not started, or was respawned,
            // when the forget landed): parse into scoped locals and
            // cache nothing, leaving the current document untouched.
            match open_document(&document, panic_message) {
                Ok(scoped_pdf) => match page_sizes_catching(&scoped_pdf, panic_message) {
                    Ok(scoped_sizes) => {
                        let scoped_cache = RenderCache::new();
                        let _ = run_action(
                            action,
                            &scoped_pdf,
                            &scoped_sizes,
                            Some(&scoped_cache),
                            &mut resources,
                        );
                    }
                    Err(error) => action.reply_err(error),
                },
                Err(error) => action.reply_err(error),
            }
        } else {
            if job_generation > generation {
                generation = job_generation;
                cache = None;
                pdf = None;
                anchor = None;
                sizes.clear();
            }
            let mut loaded = anchor.as_ref().is_some_and(|a| a.matches(&document));
            if !loaded {
                cache = None;
                pdf = None;
                anchor = None;
                sizes.clear();
                match open_document(&document, panic_message) {
                    Ok(parsed) => match page_sizes_catching(&parsed, panic_message) {
                        Ok(parsed_sizes) => {
                            sizes = parsed_sizes;
                            pdf = Some(parsed);
                            cache = Some(RenderCache::new());
                            anchor = Some(DocumentAnchor::of(&document));
                            loaded = true;
                        }
                        Err(error) => action.reply_err(error),
                    },
                    Err(error) => action.reply_err(error),
                }
            }
            if loaded {
                let loaded_pdf = pdf.as_ref().expect("document was just loaded");
                panicked = run_action(action, loaded_pdf, &sizes, cache.as_ref(), &mut resources);
            }
        }
        if panicked {
            // A panicking render may have left partial entries in the
            // render cache; start it clean rather than reuse them.
            cache = None;
            if pdf.is_some() {
                cache = Some(RenderCache::new());
            }
        }
    }
}

/// Run one job against `pdf`; returns true when a render panicked and the
/// worker must discard its render cache before the next job.
fn run_action<'a>(
    action: Action,
    pdf: &'a Pdf,
    sizes: &[PageSize],
    cache: Option<&RenderCache<'a>>,
    resources: &mut Resources,
) -> bool {
    match action {
        Action::Sizes(reply) => {
            let _ = reply.send(Ok(sizes.to_vec()));
            false
        }
        Action::Render(request, reply) => {
            let Some(cache) = cache else {
                let _ = reply.send(Err(io::Error::other(
                    "The portable PDF worker has no render cache.",
                )));
                return false;
            };
            // The mapped or buffered input is immutable. Render state is
            // local to this worker.
            let rendered = std::panic::catch_unwind(AssertUnwindSafe(|| {
                render_page(pdf, cache, request, resources)
            }));
            match rendered {
                Ok(result) => {
                    let _ = reply.send(result);
                    false
                }
                Err(_) => {
                    *resources = Resources::new();
                    let _ = reply.send(Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Couldn’t render this PDF page.",
                    )));
                    true
                }
            }
        }
        Action::Parsed(use_pdf, reply) => {
            // The mapped or buffered input is immutable. Parser state is
            // local to the operation.
            let result = std::panic::catch_unwind(AssertUnwindSafe(|| use_pdf(pdf, sizes)));
            match result {
                Ok(result) => {
                    let _ = reply.send(result);
                }
                Err(_) => {
                    let _ = reply.send(Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Couldn’t open PDF.",
                    )));
                }
            }
            false
        }
    }
}

/// The identity that makes two retained snapshots the same cached document
/// on a worker. The clone keeps the allocation alive while the worker
/// holds it, so its address cannot be reused by a different document.
#[derive(Clone)]
enum DocumentAnchor {
    Bytes(Arc<Vec<u8>>),
    File(Arc<PreviewFile>),
}

impl DocumentAnchor {
    fn of(document: &RetainedPdf) -> Self {
        match document {
            RetainedPdf::Bytes(bytes) => Self::Bytes(bytes.clone()),
            RetainedPdf::File(file) => Self::File(file.clone()),
        }
    }

    fn matches(&self, document: &RetainedPdf) -> bool {
        match (self, document) {
            (Self::Bytes(anchor), RetainedPdf::Bytes(bytes)) => Arc::ptr_eq(anchor, bytes),
            (Self::File(anchor), RetainedPdf::File(file)) => Arc::ptr_eq(anchor, file),
            _ => false,
        }
    }
}

/// Test-only count of document parses, keyed by a hash of the retained
/// snapshot, so tests can prove a read parsed its document once (or, for
/// an aborted superseded render, not at all) without other tests' parses
/// polluting the count.
#[cfg(test)]
static PARSE_COUNT: OnceLock<Mutex<std::collections::HashMap<u64, usize>>> = OnceLock::new();

#[cfg(test)]
fn parse_counts() -> &'static Mutex<std::collections::HashMap<u64, usize>> {
    PARSE_COUNT.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

#[cfg(test)]
fn parse_count_key(document: &RetainedPdf) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    match document {
        RetainedPdf::Bytes(bytes) => bytes.as_slice().hash(&mut hasher),
        RetainedPdf::File(file) => (Arc::as_ptr(file) as usize).hash(&mut hasher),
    }
    hasher.finish()
}

#[cfg(test)]
fn record_document_parse(document: &RetainedPdf) {
    let key = parse_count_key(document);
    *locked(parse_counts()).entry(key).or_insert(0) += 1;
}

#[cfg(not(test))]
fn record_document_parse(_document: &RetainedPdf) {}

#[cfg(test)]
fn parse_count(document: &RetainedPdf) -> usize {
    locked(parse_counts())
        .get(&parse_count_key(document))
        .copied()
        .unwrap_or(0)
}

fn open_document(document: &RetainedPdf, panic_message: &'static str) -> io::Result<Pdf> {
    record_document_parse(document);
    // The mapped or buffered input is immutable. Parser state is local to the operation.
    std::panic::catch_unwind(AssertUnwindSafe(|| {
        let data = document.pdf_data()?;
        open_pdf(data)
    }))
    .unwrap_or_else(|_| Err(io::Error::new(io::ErrorKind::InvalidData, panic_message)))
}

fn page_sizes_catching(pdf: &Pdf, panic_message: &'static str) -> io::Result<Vec<PageSize>> {
    // The mapped or buffered input is immutable. Parser state is local to the operation.
    std::panic::catch_unwind(AssertUnwindSafe(|| page_sizes_of(pdf)))
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, panic_message))
}

fn open_pdf(data: PdfData) -> io::Result<Pdf> {
    Pdf::new(data).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Couldn’t open PDF. {error:?}"),
        )
    })
}

fn page_sizes_of(pdf: &Pdf) -> Vec<PageSize> {
    pdf.pages()
        .iter()
        .map(|page| {
            let (width, height) = page.render_dimensions();
            PageSize {
                width: f64::from(width),
                height: f64::from(height),
            }
        })
        .collect()
}

fn render_page<'a>(
    pdf: &'a Pdf,
    cache: &RenderCache<'a>,
    request: PageRequest,
    resources: &mut Resources,
) -> io::Result<Page> {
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
        cache,
        &InterpreterSettings::default(),
        &RenderSettings::default(),
        &mut context,
        transform,
    );
    context.flush();
    let mut pixmap = Pixmap::new(width, height);
    context.render_with(
        &mut pixmap,
        resources,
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

    /// Serializes every test that uses the shared worker pool. Superseded
    /// renders now abort based on the global cache generation, so a test
    /// bumping that generation (or dispatching renders another test then
    /// supersedes) must not interleave with the others.
    static POOL_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn pool_test_lock() -> MutexGuard<'static, ()> {
        locked(&POOL_TEST_LOCK)
    }

    fn fixture() -> Arc<Vec<u8>> {
        fixture_with_fill("1 0 0 rg")
    }

    fn fixture_with_fill(fill: &str) -> Arc<Vec<u8>> {
        let content = format!("{fill}\n10 20 100 190 re f\n");
        let objects: [String; 5] = [
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 200] /Resources << >> /Contents 5 0 R >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /CropBox [10 20 110 210] /Rotate 90 /Resources << >> /Contents 5 0 R >>".into(),
            format!("<< /Length {} >>\nstream\n{content}endstream", content.len()),
        ];
        Arc::new(crate::pdf_test_fixture::document(&objects))
    }

    fn assert_same_page(left: &Page, right: &Page) {
        assert_eq!(
            (
                left.current,
                left.count,
                left.layout.pixel_width,
                left.layout.pixel_height
            ),
            (
                right.current,
                right.count,
                right.layout.pixel_width,
                right.layout.pixel_height
            )
        );
        assert_eq!(left.rgba, right.rgba);
    }

    #[test]
    fn renders_the_requested_page_with_crop_and_rotation() {
        let _guard = pool_test_lock();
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

    #[test]
    fn cached_document_renders_multiple_pages_identically() {
        let _guard = pool_test_lock();
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<PortablePdfDocument>();

        let retained = RetainedPdf::Bytes(fixture());
        let document = PortablePdfDocument::open(&retained).unwrap();
        let sizes = document.page_sizes().unwrap();
        assert_eq!(sizes.len(), 2);
        let first = document.render(PageRequest::project_file(0)).unwrap();
        let second = document.render(PageRequest::project_file(1)).unwrap();
        let first_again = document.render(PageRequest::project_file(0)).unwrap();
        assert_same_page(&first, &first_again);
        assert_eq!((second.current, second.count), (1, 2));

        // A cold handle (fresh worker parse and render cache) must produce
        // exactly the pixels the reused worker cache produced.
        let fresh = PortablePdfDocument::open(&retained).unwrap();
        assert_same_page(&fresh.render(PageRequest::project_file(0)).unwrap(), &first);
        assert_same_page(
            &fresh.render(PageRequest::project_file(1)).unwrap(),
            &second,
        );
        let fresh_sizes = fresh.page_sizes().unwrap();
        assert_eq!(fresh_sizes.len(), sizes.len());
        for (reused, cold) in sizes.iter().zip(fresh_sizes.iter()) {
            assert_eq!((reused.width, reused.height), (cold.width, cold.height));
        }
        // The borrowed parsed-document interface reads the same parse.
        let pages = document.with_pdf(|pdf| Ok(pdf.pages().len())).unwrap();
        assert_eq!(pages, 2);
        let pages = with_parsed_document(&retained, |pdf| Ok(pdf.pages().len())).unwrap();
        assert_eq!(pages, 2);
    }

    #[test]
    fn retained_rendering_reuses_then_forgets_the_cached_document() {
        let _guard = pool_test_lock();
        let retained = RetainedPdf::Bytes(fixture());
        let first = render_retained(&retained, PageRequest::project_file(0)).unwrap();
        let second = render_retained(&retained, PageRequest::project_file(1)).unwrap();
        let first_again = render_retained(&retained, PageRequest::project_file(0)).unwrap();
        assert_same_page(&first, &first_again);
        assert_eq!((second.current, second.count), (1, 2));

        let generation = CACHE_GENERATION.load(Ordering::SeqCst);
        forget_cached_documents();
        assert_eq!(
            CACHE_GENERATION.load(Ordering::SeqCst),
            generation.wrapping_add(1)
        );
        // Reopening after the drop reproduces the same pixels.
        let reopened = render_retained(&retained, PageRequest::project_file(0)).unwrap();
        assert_same_page(&first, &reopened);
    }

    #[test]
    fn superseded_lookup_renders_uncached_without_disturbing_the_cache() {
        let _guard = pool_test_lock();
        forget_cached_documents();
        let stale_generation = CACHE_GENERATION.load(Ordering::SeqCst);
        let newer = RetainedPdf::Bytes(fixture_with_fill("0 0 1 rg"));
        render_retained(&newer, PageRequest::project_file(1)).unwrap();
        forget_cached_documents();
        let newer_page = render_retained(&newer, PageRequest::project_file(1)).unwrap();

        // A lookup dispatched before the second forget, finishing now:
        // it must still produce a correct answer through a scoped parse.
        let stale = RetainedPdf::Bytes(fixture());
        let pages =
            dispatch_with_pdf_at(&stale, stale_generation, |pdf| Ok(pdf.pages().len())).unwrap();
        assert_eq!(pages, 2);
        // ...and leave the newer document's entry and pixels intact.
        assert_same_page(
            &render_retained(&newer, PageRequest::project_file(1)).unwrap(),
            &newer_page,
        );
        let pages = with_parsed_document(&newer, |pdf| Ok(pdf.pages().len())).unwrap();
        assert_eq!(pages, 2);
    }

    #[test]
    fn concurrent_renders_and_reads_stay_correct() {
        let _guard = pool_test_lock();
        let red = RetainedPdf::Bytes(fixture());
        let blue = RetainedPdf::Bytes(fixture_with_fill("0 0 1 rg"));
        let expected_red = [
            render_retained(&red, PageRequest::project_file(0)).unwrap(),
            render_retained(&red, PageRequest::project_file(1)).unwrap(),
        ];
        let expected_blue = render_retained(&blue, PageRequest::project_file(1)).unwrap();
        thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 0..4 {
                let red = &red;
                let blue = &blue;
                let expected_red = &expected_red;
                let expected_blue = &expected_blue;
                handles.push(scope.spawn(move || {
                    for index in [1usize, 0, 1] {
                        assert_same_page(
                            &render_retained(red, PageRequest::project_file(index as u32)).unwrap(),
                            &expected_red[index],
                        );
                        assert_same_page(
                            &render_retained(blue, PageRequest::project_file(1)).unwrap(),
                            expected_blue,
                        );
                    }
                    assert_eq!(
                        with_parsed_document(red, |pdf| Ok(pdf.pages().len())).unwrap(),
                        2
                    );
                    assert_eq!(
                        with_parsed_document(blue, |pdf| Ok(pdf.pages().len())).unwrap(),
                        2
                    );
                }));
            }
            for handle in handles {
                handle.join().unwrap();
            }
        });
    }

    #[test]
    fn worker_pool_is_bounded() {
        let _guard = pool_test_lock();
        render_retained(&RetainedPdf::Bytes(fixture()), PageRequest::project_file(0)).unwrap();
        ensure_workers().unwrap();
        assert_eq!(live_worker_count(), worker_count());
        assert!((2..=4).contains(&worker_count()));
    }

    #[test]
    fn cached_document_rejects_invalid_pdfs_without_panicking() {
        let _guard = pool_test_lock();
        let valid = fixture();
        let mut truncated = (*valid).clone();
        truncated.truncate(valid.len() / 2);
        let corrupt: [Vec<u8>; 3] = [
            Vec::new(),
            b"not a PDF".to_vec(),
            b"%PDF-1.7\nnot a pdf".to_vec(),
        ];
        for bytes in corrupt {
            let retained = RetainedPdf::Bytes(Arc::new(bytes));
            assert!(PortablePdfDocument::open(&retained).is_err());
            assert!(read_retained_page_sizes(&retained).is_err());
            assert!(render_retained(&retained, PageRequest::project_file(0)).is_err());
            assert!(with_parsed_document(&retained, |pdf| Ok(pdf.pages().len())).is_err());
        }
        // Hayro's fallback parser may recover a truncated file; either way,
        // exercising every entry point must not panic.
        let retained = RetainedPdf::Bytes(Arc::new(truncated));
        if let Ok(document) = PortablePdfDocument::open(&retained) {
            let _ = document.page_sizes();
            let _ = document.render(PageRequest::project_file(0));
            let _ = document.with_pdf(|pdf| Ok(pdf.pages().len()));
        }
        let _ = read_retained_page_sizes(&retained);
        let _ = render_retained(&retained, PageRequest::project_file(0));
        let _ = with_parsed_document(&retained, |pdf| Ok(pdf.pages().len()));

        // A structurally valid document with no pages opens and reports no
        // sizes, but cannot render a page.
        let zero_pages = Arc::new(crate::pdf_test_fixture::document(&[
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [] /Count 0 >>".to_string(),
        ]));
        let retained = RetainedPdf::Bytes(zero_pages);
        let document = PortablePdfDocument::open(&retained).unwrap();
        assert!(document.page_sizes().unwrap().is_empty());
        assert!(document.render(PageRequest::project_file(0)).is_err());
    }

    #[cfg(feature = "pdf-links")]
    #[test]
    fn read_retained_document_parses_the_document_once() {
        let _guard = pool_test_lock();
        forget_cached_documents();
        let retained = RetainedPdf::Bytes(fixture());
        let parses_before = parse_count(&retained);
        let (sizes, links) = read_retained_document(&retained).unwrap();
        assert_eq!(sizes.len(), 2);
        assert_eq!(links.len(), 2);
        // Sizes and links come from one borrowed-document call, so a cold
        // load parses the document exactly once instead of once per read.
        assert_eq!(parse_count(&retained), parses_before + 1);
    }

    #[test]
    fn superseded_render_is_aborted_without_parsing() {
        let _guard = pool_test_lock();
        forget_cached_documents();
        let stale_generation = CACHE_GENERATION.load(Ordering::SeqCst);
        render_retained(
            &RetainedPdf::Bytes(fixture_with_fill("0 0 1 rg")),
            PageRequest::project_file(0),
        )
        .unwrap();
        forget_cached_documents();

        // An unparseable document proves the point: a superseded render
        // is aborted before the worker even tries to open it.
        let stale = RetainedPdf::Bytes(Arc::new(b"not a pdf superseded render probe".to_vec()));
        let parses_before = parse_count(&stale);
        let (reply, result) = mpsc::channel();
        dispatch(Job::Render {
            document: clone_retained(&stale),
            generation: stale_generation,
            request: PageRequest::project_file(0),
            abort_if_superseded: true,
            reply,
        })
        .unwrap();
        let result = result.recv().unwrap();
        assert!(result.is_err(), "superseded render must not succeed");
        let error = result.err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(error.to_string(), "superseded");
        assert_eq!(parse_count(&stale), parses_before);
    }

    #[test]
    fn cancellable_render_at_captured_generation_aborts_after_forget() {
        let _guard = pool_test_lock();
        forget_cached_documents();
        let stale_generation = cache_generation();
        forget_cached_documents();

        // Unparseable on purpose: the stale call must abort in the
        // worker before any parse, which also proves the captured
        // generation reached dispatch instead of being recaptured at
        // the live generation (that would fail on the bytes instead).
        // `Page` has no `Debug`/`PartialEq`, so compare via `err()`.
        let bogus = RetainedPdf::Bytes(Arc::new(b"not a pdf captured generation probe".to_vec()));
        let parses_before = parse_count(&bogus);
        let result =
            render_retained_cancellable_at(&bogus, PageRequest::project_file(0), stale_generation);
        assert_eq!(
            result.err().map(|error| error.kind()),
            Some(io::ErrorKind::Interrupted)
        );
        assert_eq!(parse_count(&bogus), parses_before);

        // At the live generation both `_at` and the two-argument
        // wrapper attempt the render and fail only on the bytes, not
        // on staleness.
        let result = render_retained_cancellable_at(
            &bogus,
            PageRequest::project_file(0),
            cache_generation(),
        );
        assert_eq!(
            result.err().map(|error| error.kind()),
            Some(io::ErrorKind::InvalidData)
        );
        let result = render_retained_cancellable(&bogus, PageRequest::project_file(0));
        assert_eq!(
            result.err().map(|error| error.kind()),
            Some(io::ErrorKind::InvalidData)
        );
    }

    #[test]
    fn stale_render_that_did_not_opt_in_still_renders() {
        let _guard = pool_test_lock();
        forget_cached_documents();
        let stale_generation = CACHE_GENERATION.load(Ordering::SeqCst);
        let retained = RetainedPdf::Bytes(fixture());
        let expected = render_retained(&retained, PageRequest::project_file(0)).unwrap();
        forget_cached_documents();

        // Thumbnail/asset renders never opt into abortion: even with a
        // stale generation they execute (through a scoped parse) and
        // return the page, so a preview forget cannot fail them.
        let (reply, result) = mpsc::channel();
        dispatch(Job::Render {
            document: clone_retained(&retained),
            generation: stale_generation,
            request: PageRequest::project_file(0),
            abort_if_superseded: false,
            reply,
        })
        .unwrap();
        let page = result.recv().unwrap().unwrap();
        assert_same_page(&page, &expected);
    }

    #[test]
    fn forget_releases_the_cached_document_on_idle_workers() {
        let _guard = pool_test_lock();
        let bytes = fixture_with_fill("0.25 0.75 0 rg");
        read_retained_page_sizes(&RetainedPdf::Bytes(bytes.clone())).unwrap();
        // The worker that parsed the document keeps an anchor clone of
        // the retained bytes alive in its cache.
        assert!(
            Arc::strong_count(&bytes) > 1,
            "worker cache should retain the parsed document"
        );

        forget_cached_documents();

        // No further job is dispatched: the forget wakes idle workers,
        // which drop their cache and with it the anchor clone.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while Arc::strong_count(&bytes) > 1 && std::time::Instant::now() < deadline {
            thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            Arc::strong_count(&bytes),
            1,
            "idle workers must release the cached document on forget"
        );
    }

    #[test]
    fn worker_recovers_after_a_panicking_borrowed_read() {
        let _guard = pool_test_lock();
        let retained = RetainedPdf::Bytes(fixture());
        let expected = render_retained(&retained, PageRequest::project_file(0)).unwrap();

        let result: io::Result<usize> =
            with_parsed_document(&retained, |_pdf| panic!("borrowed read boom"));
        let error = result.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);

        // The panicking read neither kills its worker nor corrupts its
        // cache: the same pixels render afterwards, borrowed reads work
        // again, and the pool is still topped up to its bound.
        assert_same_page(
            &render_retained(&retained, PageRequest::project_file(0)).unwrap(),
            &expected,
        );
        assert_eq!(
            with_parsed_document(&retained, |pdf| Ok(pdf.pages().len())).unwrap(),
            2
        );
        ensure_workers().unwrap();
        assert_eq!(live_worker_count(), worker_count());
    }

    #[cfg(all(feature = "pdf-links", feature = "pdf-text"))]
    #[test]
    fn cached_document_is_shared_across_metadata_text_and_render() {
        let _guard = pool_test_lock();
        let retained = RetainedPdf::Bytes(fixture());

        // Metadata, text, and rendering all resolve through the cached
        // worker parse instead of reopening the document per operation.
        let (sizes, links) = read_retained_document(&retained).unwrap();
        assert_eq!(sizes.len(), 2);
        assert_eq!(links.len(), 2);
        let text = read_retained_text(&retained, 0).unwrap();
        assert_eq!(text.len(), 0);
        let rendered = render_retained(&retained, PageRequest::project_file(0)).unwrap();
        assert_eq!((rendered.current, rendered.count), (0, 2));

        // Forgetting the cached parse reopens the same document.
        forget_cached_documents();
        let (sizes, links) = read_retained_document(&retained).unwrap();
        assert_eq!(sizes.len(), 2);
        assert_eq!(links.len(), 2);
    }
}
