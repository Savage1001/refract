use super::{MAX_PDF_PAGES, PageLayout, PageRequest, PageSize, page_layout};
use crate::tex::{PreviewFile, RetainedPdf};
use hayro::{
    RenderCache, RenderSettings,
    hayro_interpret::{InterpreterSettings, util::TransformExt},
    hayro_syntax::{Pdf, PdfData, page::Page as HayroPage},
    kurbo::Affine,
    render_into,
    vello_cpu::{
        Pixmap, RasterizerSettings, RenderContext, Resources, TargetInit,
        color::palette::css::WHITE, peniko::ImageAlphaType,
    },
};
use std::{
    cell::RefCell,
    io,
    panic::AssertUnwindSafe,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
};

pub struct Page {
    pub current: u32,
    pub count: u32,
    pub layout: PageLayout,
    pub rgba: Vec<u8>,
}

/// Bounds the shared cache below; a preview only ever shows one document at
/// a time, and the second slot absorbs interleaved thumbnail renders.
const MAX_CACHED_DOCUMENTS: usize = 2;

/// Bumped when the viewport supersedes its document, so entries opened for
/// the old revision are not retained by the next lookup.
static CACHE_GENERATION: AtomicU64 = AtomicU64::new(0);

static DOCUMENT_CACHE: Mutex<Vec<CachedDocument>> = Mutex::new(Vec::new());

thread_local! {
    // `Resources` accumulates glyph/image registry state across renders, so
    // each worker thread builds one and reuses it instead of starting empty
    // for every page.
    static RASTER_RESOURCES: RefCell<Resources> = RefCell::new(Resources::new());
}

/// Drop every cached portable document and its render cache right away. The
/// preview calls this when a new PDF revision replaces the current one, so
/// superseded snapshots are not held by idle worker threads.
pub fn forget_cached_documents() {
    // Bump and drain under the same lock so a lookup that captured the old
    // generation cannot insert into the drained cache afterwards (its
    // insert rechecks the generation under the lock; see `insert_cached`).
    let evicted = {
        let mut cache = locked(&DOCUMENT_CACHE);
        CACHE_GENERATION.fetch_add(1, Ordering::SeqCst);
        std::mem::take(&mut *cache)
    };
    drop(evicted);
}

/// Lock without cascading a poisoned lock into the next PDF operation; these
/// locks are only held for bookkeeping, with all hayro work running outside.
fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A `RenderCache` stored in a document's slot mutex.
///
/// SAFETY: hayro's cache is not `Send` (it holds `Rc`s), but it is only ever
/// accessed by the thread that took it out of the slot. The mutex
/// synchronizes taking and returning it, and every reference clone hayro
/// makes from it lives and dies inside that thread's render, so no `Rc` is
/// ever accessed concurrently from two threads.
struct RenderCacheSlot(RenderCache<'static>);

// SAFETY: see `RenderCacheSlot` above.
unsafe impl Send for RenderCacheSlot {}

/// A parsed PDF plus the render cache populated while rasterizing it.
///
/// Handles are shared through the cache below; the slot mutex hands the
/// cache to one render at a time so the parsed document (and its page
/// sizes) is reused for every page instead of being reopened per page.
// Declared with the cache first so a cached render (whose fonts reference
// PDF-owned data) is dropped before the PDF itself.
pub struct PortablePdfDocument {
    cache: Mutex<Option<RenderCacheSlot>>,
    pdf: Pdf,
    sizes: Vec<PageSize>,
}

impl PortablePdfDocument {
    pub fn open(document: &RetainedPdf) -> io::Result<Self> {
        Self::open_with(document, "Couldn’t open PDF.")
    }

    fn open_with(document: &RetainedPdf, panic_message: &'static str) -> io::Result<Self> {
        Self::open_data(document.pdf_data()?, panic_message)
    }

    fn open_data(data: PdfData, panic_message: &'static str) -> io::Result<Self> {
        // The mapped or buffered input is immutable. Parser state is local to the operation.
        std::panic::catch_unwind(AssertUnwindSafe(|| {
            let pdf = open_pdf(data)?;
            let sizes = pdf
                .pages()
                .iter()
                .map(|page| {
                    let (width, height) = page.render_dimensions();
                    PageSize {
                        width: f64::from(width),
                        height: f64::from(height),
                    }
                })
                .collect();
            Ok(Self {
                cache: Mutex::new(Some(RenderCacheSlot(RenderCache::new()))),
                pdf,
                sizes,
            })
        }))
        .unwrap_or_else(|_| Err(io::Error::new(io::ErrorKind::InvalidData, panic_message)))
    }

    pub fn page_sizes(&self) -> io::Result<Vec<PageSize>> {
        if self.pdf.pages().len() > MAX_PDF_PAGES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "The PDF has too many pages to preview.",
            ));
        }
        Ok(self.sizes.clone())
    }

    pub fn render(&self, request: PageRequest) -> io::Result<Page> {
        // Take the cache out so other threads can keep using (or forgetting)
        // this document while the render runs. A concurrent render of the
        // same document that finds the slot empty uses a throwaway cache.
        let taken = locked(&self.cache).take();
        let (cache, stored) = match taken {
            Some(cache) => (cache, true),
            None => (RenderCacheSlot(RenderCache::new()), false),
        };
        // The mapped or buffered input is immutable. Cache state is local to the operation.
        let rendered = std::panic::catch_unwind(AssertUnwindSafe(|| {
            render_page(&self.pdf, &cache.0, request)
        }));
        match rendered {
            Ok(rendered) => {
                if stored {
                    self.store_cache(cache);
                }
                rendered
            }
            Err(_) => {
                // A panicking render may have left partial entries in the
                // caches; start clean rather than reuse them for the next
                // page. The panicked cache drops with this scope.
                RASTER_RESOURCES.with(|resources| *resources.borrow_mut() = Resources::new());
                if stored {
                    self.store_cache(RenderCacheSlot(RenderCache::new()));
                }
                Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Couldn’t render this PDF page.",
                ))
            }
        }
    }

    fn store_cache(&self, cache: RenderCacheSlot) {
        let mut slot = locked(&self.cache);
        if slot.is_none() {
            *slot = Some(cache);
        }
    }
}

pub fn read_retained_page_sizes(document: &RetainedPdf) -> io::Result<Vec<PageSize>> {
    with_cached_document(
        document,
        "Couldn’t open PDF.",
        PortablePdfDocument::page_sizes,
    )
}

pub fn render_retained(document: &RetainedPdf, request: PageRequest) -> io::Result<Page> {
    with_cached_document(document, "Couldn’t render this PDF page.", |document| {
        document.render(request)
    })
}

/// The identity that makes two retained snapshots the same cache entry. The
/// clone keeps the allocation alive while the entry exists, so its address
/// cannot be reused by a different document.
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

struct CachedDocument {
    anchor: DocumentAnchor,
    generation: u64,
    document: Arc<PortablePdfDocument>,
}

fn with_cached_document<T>(
    document: &RetainedPdf,
    open_panic_message: &'static str,
    use_document: impl FnOnce(&PortablePdfDocument) -> io::Result<T>,
) -> io::Result<T> {
    let cached = cached_document(document, open_panic_message)?;
    use_document(&cached)
}

fn cached_document(
    document: &RetainedPdf,
    open_panic_message: &'static str,
) -> io::Result<Arc<PortablePdfDocument>> {
    let generation = {
        let mut cache = locked(&DOCUMENT_CACHE);
        let generation = CACHE_GENERATION.load(Ordering::SeqCst);
        cache.retain(|entry| entry.generation == generation);
        if let Some(found) = take_matching(&mut cache, document) {
            return Ok(found);
        }
        generation
    };
    // Parse outside the lock; another thread may insert the same document
    // meanwhile, in which case the recheck in `insert_cached` reuses its
    // entry instead.
    let opened = Arc::new(PortablePdfDocument::open_with(
        document,
        open_panic_message,
    )?);
    Ok(insert_cached(document, generation, opened))
}

/// Insert a just-parsed document unless its revision was superseded while
/// it was parsing. The generation captured at lookup time is rechecked
/// under the lock: on mismatch the document is returned uncached, so an
/// old lookup finishing late can neither repopulate the cache nor evict
/// the newer document's entry.
fn insert_cached(
    document: &RetainedPdf,
    generation: u64,
    opened: Arc<PortablePdfDocument>,
) -> Arc<PortablePdfDocument> {
    let mut cache = locked(&DOCUMENT_CACHE);
    if CACHE_GENERATION.load(Ordering::SeqCst) != generation {
        return opened;
    }
    if let Some(found) = take_matching(&mut cache, document) {
        return found;
    }
    cache.push(CachedDocument {
        anchor: DocumentAnchor::of(document),
        generation,
        document: Arc::clone(&opened),
    });
    while cache.len() > MAX_CACHED_DOCUMENTS {
        cache.remove(0);
    }
    opened
}

/// Find `document`'s entry, clone its handle, and move the entry to the
/// most-recent slot so eviction drops the least recently used document.
fn take_matching(
    cache: &mut Vec<CachedDocument>,
    document: &RetainedPdf,
) -> Option<Arc<PortablePdfDocument>> {
    let position = cache
        .iter()
        .position(|entry| entry.anchor.matches(document))?;
    let entry = cache.remove(position);
    let found = Arc::clone(&entry.document);
    cache.push(entry);
    Some(found)
}

fn open_pdf(data: PdfData) -> io::Result<Pdf> {
    Pdf::new(data).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Couldn’t open PDF. {error:?}"),
        )
    })
}

fn render_page(pdf: &Pdf, cache: &RenderCache<'static>, request: PageRequest) -> io::Result<Page> {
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
    // SAFETY: `Pdf::pages` re-borrows the page list hayro caches internally
    // as `Pages<'static>`, backed by the Arc-owned xref and PDF data that
    // `pdf` owns. The caller keeps `pdf` alive for this call, the owning
    // document drops its cache before the PDF, and the extended reference
    // never escapes this function, so the data it references outlives it.
    let page: &'static HayroPage<'static> =
        unsafe { std::mem::transmute::<&HayroPage<'_>, &'static HayroPage<'static>>(page) };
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
    RASTER_RESOURCES.with(|resources| {
        let mut resources = resources.borrow_mut();
        context.render_with(
            &mut pixmap,
            &mut resources,
            RasterizerSettings {
                target_init: TargetInit::Clear(WHITE),
                ..Default::default()
            },
        );
    });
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

    /// Serializes tests that share the process-wide document cache, so a
    /// generation bump or eviction in one cannot disturb another.
    static CACHE_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn cache_test_lock() -> MutexGuard<'static, ()> {
        locked(&CACHE_TEST_LOCK)
    }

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
        let _guard = cache_test_lock();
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

        // A cold handle (fresh parse and render cache) must produce exactly
        // the pixels the reused cache produced.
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
    }

    #[test]
    fn retained_rendering_reuses_then_forgets_the_cached_document() {
        let _guard = cache_test_lock();
        forget_cached_documents();
        let retained = RetainedPdf::Bytes(fixture());
        let first = render_retained(&retained, PageRequest::project_file(0)).unwrap();
        let second = render_retained(&retained, PageRequest::project_file(1)).unwrap();
        let first_again = render_retained(&retained, PageRequest::project_file(0)).unwrap();
        assert_same_page(&first, &first_again);
        assert_eq!((second.current, second.count), (1, 2));
        assert_eq!(locked(&DOCUMENT_CACHE).len(), 1);

        forget_cached_documents();
        assert!(locked(&DOCUMENT_CACHE).is_empty());
        // Reopening after the drop reproduces the same pixels.
        let reopened = render_retained(&retained, PageRequest::project_file(0)).unwrap();
        assert_same_page(&first, &reopened);
    }

    #[test]
    fn cached_documents_evict_the_least_recently_used() {
        let _guard = cache_test_lock();
        forget_cached_documents();
        // Distinct allocations (even with identical bytes) are distinct
        // identities. Touching the first entry before inserting the third
        // makes the second the least recently used, so it is the eviction.
        let first = RetainedPdf::Bytes(Arc::new((*fixture()).clone()));
        let second = RetainedPdf::Bytes(Arc::new((*fixture()).clone()));
        let third = RetainedPdf::Bytes(Arc::new((*fixture()).clone()));
        render_retained(&first, PageRequest::project_file(0)).unwrap();
        render_retained(&second, PageRequest::project_file(0)).unwrap();
        render_retained(&first, PageRequest::project_file(0)).unwrap();
        render_retained(&third, PageRequest::project_file(0)).unwrap();
        let cache = locked(&DOCUMENT_CACHE);
        assert_eq!(cache.len(), MAX_CACHED_DOCUMENTS);
        assert!(cache.iter().any(|entry| entry.anchor.matches(&first)));
        assert!(cache.iter().any(|entry| entry.anchor.matches(&third)));
        assert!(!cache.iter().any(|entry| entry.anchor.matches(&second)));
    }

    #[test]
    fn superseded_lookup_does_not_repopulate_the_cache() {
        let _guard = cache_test_lock();
        forget_cached_documents();
        let generation = CACHE_GENERATION.load(Ordering::SeqCst);
        let retained = RetainedPdf::Bytes(fixture());
        // A lookup that parsed before the revision changed, then tries to
        // insert after the newer document was cached.
        let opened = Arc::new(PortablePdfDocument::open(&retained).unwrap());
        forget_cached_documents();
        let newer = RetainedPdf::Bytes(Arc::new((*fixture()).clone()));
        render_retained(&newer, PageRequest::project_file(0)).unwrap();

        let returned = insert_cached(&retained, generation, Arc::clone(&opened));
        assert!(Arc::ptr_eq(&returned, &opened));
        // The uncached handle still renders, but the cache keeps only the
        // newer document: the stale insert neither repopulated nor evicted.
        assert_eq!(
            returned
                .render(PageRequest::project_file(0))
                .unwrap()
                .current,
            0
        );
        let cache = locked(&DOCUMENT_CACHE);
        assert_eq!(cache.len(), 1);
        assert!(cache.iter().any(|entry| entry.anchor.matches(&newer)));
        assert!(!cache.iter().any(|entry| entry.anchor.matches(&retained)));
    }

    #[test]
    fn cached_document_rejects_invalid_pdfs_without_panicking() {
        let _guard = cache_test_lock();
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
        }
        // Hayro's fallback parser may recover a truncated file; either way,
        // exercising every entry point must not panic.
        let retained = RetainedPdf::Bytes(Arc::new(truncated));
        if let Ok(document) = PortablePdfDocument::open(&retained) {
            let _ = document.page_sizes();
            let _ = document.render(PageRequest::project_file(0));
        }
        let _ = read_retained_page_sizes(&retained);
        let _ = render_retained(&retained, PageRequest::project_file(0));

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
}
