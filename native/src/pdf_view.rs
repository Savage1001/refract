use super::{Library, Palette, desktop_scrollbar};
use gpui::{
    App, Bounds, BoxShadow, Context, EntityId, FocusHandle, KeyDownEvent, MouseButton,
    MouseDownEvent, Pixels, Point, Render, RenderImage, ScrollHandle, Size, Subscription, Task,
    TestSupportExt as _, WeakEntity, Window, WindowId, canvas, div, img, point, prelude::*, px,
    rgb, rgba, size,
};
use gpui_component::tooltip::Tooltip;
use refract_native::{
    pdf_raster::{
        MAX_RASTER_PIXELS, PageRequest, PageSize,
        links::{LinkTarget, PdfLink},
        stack::{INSET, PageSlot, PageStack, per_page_budget},
        text::TextPage,
    },
    tex::{RetainedPdf, synctex::PdfPosition},
};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet, HashMap},
    io,
    ops::Range,
    rc::Rc,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

mod controls;
#[cfg(all(windows, feature = "portable-pdf"))]
mod incremental;
mod reuse;
mod selection;
pub(super) use controls::init;
use controls::{FitIndicator, PageEdit, PageNumberMotion};
use selection::{PendingDrag, TextSelection};

pub(super) const PDF_PANE_WIDTH: f32 = 352.;
const NEARBY_PAGES: usize = 3;
/// Maximum number of inactive/hidden PDF viewports that keep their currently
/// visible page bitmaps warm for instant tab and pane switching. Offscreen
/// prefetch pages are always released immediately on deactivate.
const MAX_WARM_INACTIVE_PREVIEWS: usize = 4;

thread_local! {
    static WARM_INACTIVE_PREVIEWS: RefCell<HashMap<WindowId, Vec<WeakEntity<PdfViewport>>>> =
        RefCell::new(HashMap::new());
}

fn remember_warm_preview(
    window_id: WindowId,
    preview: WeakEntity<PdfViewport>,
) -> Vec<WeakEntity<PdfViewport>> {
    WARM_INACTIVE_PREVIEWS.with(|cache| {
        let mut cache = cache.borrow_mut();
        // Prune dead viewports and closed windows across the whole map so
        // closed WindowIds never linger.
        cache.retain(|_, entries| {
            entries.retain(|entry| entry.upgrade().is_some());
            !entries.is_empty()
        });
        let entries = cache.entry(window_id).or_default();
        let id = preview.entity_id();
        entries.retain(|entry| entry.entity_id() != id);
        entries.push(preview);
        let overflow = entries.len().saturating_sub(MAX_WARM_INACTIVE_PREVIEWS);
        if overflow > 0 {
            entries.drain(..overflow).collect()
        } else {
            Vec::new()
        }
    })
}

pub(super) fn forget_warm_preview(window_id: WindowId, entity_id: EntityId) {
    WARM_INACTIVE_PREVIEWS.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some(entries) = cache.get_mut(&window_id) {
            entries.retain(|entry| entry.entity_id() != entity_id && entry.upgrade().is_some());
            if entries.is_empty() {
                cache.remove(&window_id);
            }
        }
    });
}
/// Background page renders in flight at once, scaled to the machine
/// (2..=4) to match the portable worker pool's count. Visible pages are
/// queued first; `NEARBY_PAGES` prefetch pages only take leftover slots.
/// On Windows the WinRT worker still serializes the actual renders.
fn max_concurrent_page_renders() -> usize {
    static MAX: OnceLock<usize> = OnceLock::new();
    *MAX.get_or_init(|| {
        std::thread::available_parallelism()
            .map(|n| n.get().clamp(2, 4))
            .unwrap_or(2)
    })
}
/// Lazy text extractions in flight at once. Explicit requests (first
/// selection pointer-down / double-click on a page) jump the queue;
/// the rest run only once every visible page is rasterized.
const MAX_CONCURRENT_TEXT_EXTRACTIONS: usize = 2;

#[derive(Clone, Copy, PartialEq)]
struct PdfMeasurement {
    offset: Point<Pixels>,
    viewport: Size<Pixels>,
    sidebar_moving: bool,
}

#[derive(Clone, Copy, Default, PartialEq)]
enum Zoom {
    #[default]
    FitWidth,
    FitPage(u16),
    Percentage(u16),
}

impl Zoom {
    fn percentage(self) -> u16 {
        match self {
            Self::FitWidth => 100,
            Self::FitPage(zoom) | Self::Percentage(zoom) => zoom,
        }
    }
}

struct FitZoomMotion {
    start: Instant,
    from: f32,
    page: u32,
    page_y: f32,
    screen_y: f32,
    target_y: f32,
    left: f32,
    offset: Point<Pixels>,
}

#[derive(Default)]
pub(super) struct PdfViewport {
    page: u32,
    zoom: Zoom,
    fit_zoom_motion: Option<FitZoomMotion>,
    fit_indicator: Cell<Option<FitIndicator>>,
    sizes: Vec<PageSize>,
    links: Vec<Vec<PdfLink>>,
    text_pages: BTreeMap<u32, TextPage>,
    /// Pages whose text was requested by pointer interaction but not yet
    /// extracted (and not already in flight).
    text_requests: BTreeSet<u32>,
    /// A first drag still waiting for its page's text (see selection.rs).
    pending_drag: Option<PendingDrag>,
    /// A reverse SyncTeX double-click still waiting for its page's text.
    pending_sync: Option<PendingSync>,
    text_selection: Option<TextSelection>,
    /// Merged selection-highlight rectangles per page, keyed by
    /// (page, anchor, end); cleared whenever the selection or a page's
    /// text changes so frames never re-merge glyph bounds (see
    /// selection.rs). A `RefCell` because highlights are built during
    /// render, which only borrows the viewport.
    highlight_cache: RefCell<selection::HighlightCache>,
    layout: PageStack,
    live_compiles: std::collections::VecDeque<std::time::Duration>,
    document_latency: Option<std::time::Duration>,
    page_latency: Option<(u32, std::time::Duration)>,
    frames: BTreeMap<u32, CachedPage>,
    #[cfg(all(windows, feature = "portable-pdf"))]
    live_strips: BTreeMap<u32, incremental::IncrementalPage>,
    early_page: Option<CachedPage>,
    failed_pages: BTreeMap<u32, String>,
    visible: Range<usize>,
    viewport: Size<Pixels>,
    last_scale_factor: f32,
    measurement: Rc<Cell<Option<PdfMeasurement>>>,
    generation: u64,
    document: Option<Arc<RetainedPdf>>,
    pending_document: Option<Arc<RetainedPdf>>,
    queued_live: Option<(u64, RetainedPdf)>,
    live_document: bool,
    live_settle: Option<Task<()>>,
    document_generation: u64,
    committed_document_generation: u64,
    loading_document: bool,
    error: Option<String>,
    last_sync: Option<PdfPosition>,
    center_sync: bool,
    scroll: ScrollHandle,
    page_focus: Option<FocusHandle>,
    page_edit: Option<PageEdit>,
    page_number_motion: Cell<Option<PageNumberMotion>>,
    /// The Library that owns this viewport through `Selection`. Used to read
    /// slow-changing workspace state (pane visibility, sidebar motion, sync
    /// readiness) during render and to bridge discrete cross-pane actions.
    /// High-churn updates (scroll, page renders, text extraction) stay on
    /// this entity so they never re-render the whole Library.
    owner: Option<WeakEntity<Library>>,
    document_task: Option<PdfPageTask>,
    #[cfg(windows)]
    links_task: Option<Task<()>>,
    /// Bumped by every `load_links` call; a links load owns its task slot
    /// and result only while it is still the latest load.
    #[cfg(windows)]
    links_load_id: u64,
    page_tasks: HashMap<u32, PdfPageTask>,
    text_tasks: HashMap<u32, PdfTextTask>,
    /// Pages opacity for the current workspace slide, set by the parent
    /// Library render (which owns the motion timeline) before rendering.
    pub(super) pages_opacity: Cell<Option<f32>>,
    /// SyncTeX readiness inputs, set by the parent Library render with
    /// pages_opacity: cached renders cannot re-read the Library for
    /// these without going stale when only library-side state flips.
    pub(super) sync_input_ready: Cell<bool>,
    pub(super) sidebar_moving: Cell<bool>,
    /// Renders of this viewport; lets tests prove pane-local notifications.
    pub(super) render_count: usize,
    /// Global theme changes bust the cached subtree (palette colors are
    /// read at render time and are not part of the cache key).
    _theme_subscription: Option<Subscription>,
}

pub(super) struct RasterizedPage {
    pub(super) current: u32,
    pub(super) count: u32,
    width: f32,
    height: f32,
    pub(super) image: Arc<RenderImage>,
}

struct CachedPage {
    generation: u64,
    raster: RasterizedPage,
}

#[cfg(all(windows, feature = "portable-pdf"))]
pub(super) struct WarmPage {
    page: incremental::IncrementalPage,
    generation: u64,
}

#[cfg(all(windows, feature = "portable-pdf"))]
pub(super) struct PreparedDelta {
    update: incremental::IncrementalUpdate,
    generation: u64,
    pub(super) elapsed: std::time::Duration,
}

#[cfg(not(all(windows, feature = "portable-pdf")))]
pub(super) type PreparedDelta = ();

#[cfg(all(windows, feature = "portable-pdf"))]
impl WarmPage {
    // Only attempt a cache hit. Misses go to the normal document worker,
    // which can safely build a new template without delaying compilation.
    pub(super) fn prepare(self, pdf: &RetainedPdf) -> Option<PreparedDelta> {
        let start = Instant::now();
        let RetainedPdf::Bytes(bytes) = pdf else {
            return None;
        };
        let hint = refract_native::tex::preview_delta(bytes)?;
        let update = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.page.try_cached_delta(bytes.clone(), &hint)
        }))
        .ok()??;
        Some(PreparedDelta {
            update,
            generation: self.generation,
            elapsed: start.elapsed(),
        })
    }
}

enum PdfWork {
    ReadDocument(Arc<RetainedPdf>, Option<PageRequest>),
    #[cfg(all(windows, feature = "portable-pdf"))]
    ReadLiveIncremental(Arc<RetainedPdf>, incremental::LiveSnapshot),
    RenderPage(Arc<RetainedPdf>, PageRequest),
    ExtractText(Arc<RetainedPdf>, u32),
}

enum PdfUpdate {
    Document(
        Arc<RetainedPdf>,
        io::Result<Vec<PageSize>>,
        Vec<Vec<PdfLink>>,
        BTreeSet<u32>,
    ),
    #[cfg(all(windows, feature = "portable-pdf"))]
    IncrementalDocument(incremental::IncrementalUpdate),
    Page(PageRequest, io::Result<RasterizedPage>),
    TextPage(u32, TextPage),
}

/// An in-flight document load or page render, tagged with the generations it was queued
/// for so a stale completion (after a zoom or document change) can be
/// told apart from its replacement.
pub(super) struct PdfPageTask {
    generation: u64,
    document_generation: u64,
    cancel: Arc<AtomicBool>,
    _task: Task<()>,
}

impl Drop for PdfPageTask {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// An in-flight lazy text extraction.
pub(super) struct PdfTextTask {
    document_generation: u64,
    _task: Task<()>,
}

enum PdfTaskSlot {
    Document,
    Page(u32),
    Text(u32),
}

/// A double-click whose reverse SyncTeX lookup is deferred until the
/// page's text lands, so the precise word hit is preserved on cold
/// pages instead of falling back to the bare page position.
#[derive(Clone, Copy)]
struct PendingSync {
    index: u32,
    position: PdfPosition,
    x: f32,
    y: f32,
}

impl PdfViewport {
    pub(super) fn new(owner: WeakEntity<Library>, cx: &mut Context<Self>) -> Self {
        let theme_subscription =
            cx.observe_global::<gpui_component::Theme>(|_view, cx| cx.notify());
        Self {
            owner: Some(owner),
            _theme_subscription: Some(theme_subscription),
            ..Self::default()
        }
    }

    fn owner_visible(&self, window: &Window, cx: &App) -> bool {
        self.owner
            .as_ref()
            .and_then(|owner| {
                owner
                    .read_with(cx, |library, _| library.pdf_is_visible(window))
                    .ok()
            })
            .unwrap_or(true)
    }

    fn owner_sidebar_moving(&self, cx: &App) -> bool {
        self.owner
            .as_ref()
            .and_then(|owner| {
                owner
                    .read_with(cx, |library, _| {
                        library
                            .selection
                            .as_ref()
                            .is_some_and(|selection| selection.sidebar_slide.get().is_some())
                    })
                    .ok()
            })
            .unwrap_or(false)
    }

    fn owner_project_sequence(&self, cx: &App) -> u64 {
        self.owner
            .as_ref()
            .and_then(|owner| {
                owner
                    .read_with(cx, |library, _| library.project_open_sequence)
                    .ok()
            })
            .unwrap_or(0)
    }
}

impl Library {
    pub(super) fn load_built_pdf(
        &mut self,
        result: io::Result<RetainedPdf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.load_pdf_result(result, false, window, cx);
    }

    #[cfg(all(windows, feature = "portable-pdf"))]
    pub(super) fn warm_page(&self, window: &Window, cx: &App) -> Option<WarmPage> {
        let selection = self.selection.as_ref()?;
        let view = selection.build.preview.read(cx);
        if !self.is_active_tab()
            || !self.pdf_is_visible(window)
            || !view.live_document
            || view.document_task.is_some()
            || view.pending_document.is_some()
            || view.queued_live.is_some()
            || view.loading_document
            || view.error.is_some()
            || view.fit_zoom_motion.is_some()
            || selection.sidebar_slide.get().is_some()
        {
            return None;
        }
        let page = view.live_strips.get(&view.page)?;
        if page.generation != view.generation
            || page.mini_template.is_none()
            || !page.matches_request(view.request(view.page, window.scale_factor()))
        {
            return None;
        }
        Some(WarmPage {
            page: page.clone(),
            generation: view.document_generation,
        })
    }

    #[cfg(all(windows, feature = "portable-pdf"))]
    pub(super) fn publish_warm_delta(
        &self,
        prepared: PreparedDelta,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(current) = self.warm_page(window, cx) else {
            return false;
        };
        if current.generation != prepared.generation
            || current.page.current != prepared.update.page.current
            || current.page.generation.wrapping_add(1) != prepared.update.page.generation
        {
            return false;
        }
        let Some(selection) = &self.selection else {
            return false;
        };
        selection.build.preview.update(cx, |view, cx| {
            let prev_doc_gen = view.document_generation;
            view.document_generation = view.document_generation.wrapping_add(1);
            let prev_settle = view.live_settle.take();
            if view.publish_incremental(
                prepared.update,
                prepared.elapsed,
                self.project_open_sequence,
                window,
                cx,
            ) {
                cx.notify();
                true
            } else {
                view.document_generation = prev_doc_gen;
                view.live_settle = prev_settle;
                false
            }
        })
    }

    /// Attempt to apply a verified single-line BloodTex delta directly on the
    /// UI thread so the editor keystroke and PDF update land in the exact same
    /// 60 Hz frame (~0.2 ms on template hit). Returns `false` if any
    /// precondition fails so the caller can fall back seamlessly to the async
    /// pipeline.
    #[cfg(all(windows, feature = "portable-pdf", not(test)))]
    pub(super) fn try_apply_live_delta_sync(
        &mut self,
        pdf: &RetainedPdf,
        hint: &refract_native::tex::PdfDeltaHint,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(selection) = &self.selection else {
            return false;
        };
        let RetainedPdf::Bytes(new_bytes) = pdf else {
            return false;
        };
        if !self.is_active_tab() || !self.pdf_is_visible(window) {
            return false;
        }
        let sidebar_moving = selection.sidebar_slide.get().is_some();
        let preview_entity = selection.build.preview.clone();
        let sequence = self.project_open_sequence;
        let new_bytes = new_bytes.clone();
        let start = Instant::now();
        preview_entity.update(cx, |view, cx| {
            if !view.live_document
                || view.document_task.is_some()
                || view.pending_document.is_some()
                || view.queued_live.is_some()
                || view.loading_document
                || view.error.is_some()
                || view.fit_zoom_motion.is_some()
                || sidebar_moving
            {
                return false;
            }
            let Some(prev_page) = view.live_strips.get(&view.page) else {
                return false;
            };
            if prev_page.generation != view.generation
                || prev_page.pixel_width == 0
                || prev_page.pixel_height == 0
                || view.sizes.is_empty()
                || !prev_page.matches_request(view.request(view.page, window.scale_factor()))
            {
                return false;
            }
            let prev_doc_gen = view.document_generation;
            let next_gen = prev_doc_gen.wrapping_add(1);
            // Foreground UI path only accepts cached mini-template hits; misses
            // return immediately so full PDF parsing and bg-band rendering stay
            // on the background worker.
            let Some(update) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                prev_page.try_cached_delta(new_bytes, hint)
            }))
            .ok()
            .flatten() else {
                return false;
            };
            view.document_generation = next_gen;
            let prev_settle = view.live_settle.take();
            if view.publish_incremental(update, start.elapsed(), sequence, window, cx) {
                view.queued_live = None;
                cx.notify();
                true
            } else {
                view.document_generation = prev_doc_gen;
                view.live_settle = prev_settle;
                false
            }
        })
    }

    pub(super) fn load_live_pdf(
        &mut self,
        pdf: RetainedPdf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.load_pdf_result(Ok(pdf), true, window, cx);
    }

    fn load_pdf_result(
        &mut self,
        result: io::Result<RetainedPdf>,
        live: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(selection) = &self.selection {
            let active_tab = self.is_active_tab();
            let preview_entity = selection.build.preview.clone();
            preview_entity.update(cx, |preview, cx| {
                preview.queued_live = None;
                if live && preview.live_document && preview.document_task.is_some() {
                    // Preserve the in-flight frame. Superseding it on every
                    // keystroke can starve the viewer during fast typing.
                    preview.queued_live = result.ok().map(|pdf| (self.project_open_sequence, pdf));
                    return;
                }
                preview.live_document = live;
                match result {
                    Ok(document) => {
                        // An unchanged PDF (a cache hit, or output the edit did
                        // not affect) keeps the parsed layout, links, and
                        // rendered pages instead of a full reparse.
                        let unchanged = preview.error.is_none()
                            && !preview.loading_document
                            && preview.pending_document.is_none()
                            && preview
                                .document
                                .as_deref()
                                .is_some_and(|current| document.same_content(current));
                        if unchanged {
                            preview.loading_document = false;
                        } else {
                            preview.live_settle = None;
                            // The new revision supersedes the cached portable
                            // document and its render cache; the background
                            // reader reopens it under the new generation below.
                            // On the Windows incremental live path, workers
                            // replace old Arc<Vec<u8>> entries automatically
                            // without stalling on a global forget.
                            if active_tab && !(live && cfg!(all(windows, feature = "portable-pdf")))
                            {
                                forget_cached_documents();
                            }
                            preview.document_generation =
                                preview.document_generation.wrapping_add(1);
                            // Release the old task immediately. Its worker may still
                            // be inside WinRT, but it cannot publish a stale frame.
                            preview.document_task = None;
                            preview.pending_document = Some(Arc::new(document));
                            preview.loading_document = true;
                            preview.error = None;
                        }
                        if preview.page_focus.is_none() {
                            preview.page_focus =
                                Some(cx.focus_handle().tab_index(5).tab_stop(true));
                        }
                    }
                    Err(error) => {
                        preview.live_settle = None;
                        preview.document_generation = preview.document_generation.wrapping_add(1);
                        preview.document_task = None;
                        preview.drop_early_page(window);
                        preview.pending_document = None;
                        preview.loading_document = false;
                        preview.error = Some(error.to_string());
                        preview.clear_sync();
                    }
                }
                cx.notify();
            });
            let visible = self.pdf_is_visible(window);
            let sidebar_moving = self
                .selection
                .as_ref()
                .is_some_and(|selection| selection.sidebar_slide.get().is_some());
            let sequence = self.project_open_sequence;
            selection.build.preview.update(cx, |preview, cx| {
                preview.start_frame(window, cx, visible, sidebar_moving, sequence)
            });
        }
    }

    /// Keep visible page bitmaps warm (bounded by `MAX_WARM_INACTIVE_PREVIEWS`
    /// per window) when switching tabs or hiding the preview pane so returning
    /// is instant without showing "Rendering PDF". Offscreen pages are still
    /// released immediately. When the preview becomes visible again, remove it
    /// from the inactive LRU so active frames are never evicted.
    pub(super) fn sync_pdf_visibility(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(selection) = &self.selection else {
            return;
        };
        let window_id = window.window_handle().window_id();
        let preview_entity = selection.build.preview.clone();
        if self.pdf_is_visible(window) {
            forget_warm_preview(window_id, preview_entity.entity_id());
            return;
        }
        let inactive_tab = !self.is_active_tab();
        let (has_frames, changed) = preview_entity.update(cx, |preview, cx| {
            let had_work = !preview.page_tasks.is_empty()
                || !preview.text_tasks.is_empty()
                || !preview.failed_pages.is_empty()
                || preview.early_page.is_some();
            let before_frames = preview.frames.len();
            if inactive_tab {
                preview.suspend_keeping_visible(window);
            } else {
                preview.hide_keeping_visible(window);
            }
            let changed = had_work || preview.frames.len() != before_frames;
            if changed {
                cx.notify();
            }
            (!preview.frames.is_empty(), changed)
        });
        let _ = changed;
        let evicted = if has_frames {
            remember_warm_preview(window_id, preview_entity.downgrade())
        } else {
            forget_warm_preview(window_id, preview_entity.entity_id());
            Vec::new()
        };
        for old in evicted {
            let _ = old.update(cx, |preview, cx| {
                preview.release(window);
                cx.notify();
            });
        }
    }

    pub(super) fn request_pdf_frame(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(selection) = &self.selection {
            let visible = self.pdf_is_visible(window);
            if visible {
                let window_id = window.window_handle().window_id();
                forget_warm_preview(window_id, selection.build.preview.entity_id());
            }
            let sidebar_moving = selection.sidebar_slide.get().is_some();
            let sequence = self.project_open_sequence;
            selection.build.preview.update(cx, |preview, cx| {
                if visible && preview.refresh_scale_factor(window.scale_factor(), window) {
                    cx.notify();
                }
                if preview.apply_sync_jump(window) {
                    cx.notify();
                }
                preview.start_frame(window, cx, visible, sidebar_moving, sequence);
            });
        }
        cx.notify();
    }
}

impl PdfViewport {
    /// Schedule document/page/text work for this viewport. Runs on the
    /// preview entity: completions notify only the preview, never the
    /// whole Library. `visible`/`sidebar_moving`/`sequence` are passed in
    /// because Library-side callers run inside a Library update, where
    /// reading the owner back would panic; viewport-side callers read
    /// them through the `owner_*` helpers instead.
    pub(super) fn start_frame(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        visible: bool,
        sidebar_moving: bool,
        sequence: u64,
    ) {
        // Loading a document stays exclusive: no page or text work for
        // the previous document overlaps the parse that replaces it.
        if self.document_task.is_some() {
            return;
        }
        let (generation, document_generation) = (self.generation, self.document_generation);
        // Renders queued for a superseded zoom/document or pages scrolled out
        // of the cached range are dropped here; `Drop` flips their cancel
        // flag so the PDF worker skips them immediately without rasterizing.
        let cached_range = self.cached_range();
        self.page_tasks.retain(|&index, task| {
            task.generation == generation
                && task.document_generation == document_generation
                && cached_range.contains(&(index as usize))
        });
        // If visible pages need slots and non-visible prefetch tasks hold
        // them, cancel those prefetch tasks so visible pages render first.
        let visible_needed = self
            .visible
            .clone()
            .filter(|&index| {
                let index = index as u32;
                self.page_needs_render(index) && !self.page_tasks.contains_key(&index)
            })
            .count();
        let free_slots = max_concurrent_page_renders().saturating_sub(self.page_tasks.len());
        let mut to_evict = visible_needed.saturating_sub(free_slots);
        if to_evict > 0 {
            let visible = self.visible.clone();
            self.page_tasks.retain(|&index, _| {
                if to_evict > 0 && !visible.contains(&(index as usize)) {
                    to_evict -= 1;
                    false
                } else {
                    true
                }
            });
        }
        self.text_tasks
            .retain(|_, task| task.document_generation == document_generation);
        let page_inflight: BTreeSet<u32> = self.page_tasks.keys().copied().collect();
        let text_inflight: BTreeSet<u32> = self.text_tasks.keys().copied().collect();

        let mut jobs: Vec<PdfWork> = Vec::new();
        if let Some(document) = self.pending_document.take() {
            self.drop_early_page(window);
            #[cfg(all(windows, feature = "portable-pdf"))]
            if self.live_document && visible && !sidebar_moving && self.fit_zoom_motion.is_none() {
                let mut req = self.request(self.page, window.scale_factor());
                if self.viewport.width <= px(0.) {
                    req.width = Some(
                        (PDF_PANE_WIDTH - 2. * INSET).max(1.) * f32::from(self.zoom.percentage())
                            / 100.,
                    );
                }
                let snapshot = incremental::LiveSnapshot {
                    page_index: self.page,
                    request: req,
                    previous: self.live_strips.get(&self.page).cloned(),
                };
                jobs.push(PdfWork::ReadLiveIncremental(document, snapshot));
            } else {
                let first = (cfg!(windows)
                    && visible
                    && !sidebar_moving
                    && self.fit_zoom_motion.is_none()
                    && self.visible.contains(&(self.page as usize)))
                .then(|| self.request(self.page, window.scale_factor()));
                jobs.push(PdfWork::ReadDocument(document, first));
            }
            #[cfg(not(all(windows, feature = "portable-pdf")))]
            {
                let first = (cfg!(windows)
                    && visible
                    && !sidebar_moving
                    && self.fit_zoom_motion.is_none()
                    && self.visible.contains(&(self.page as usize)))
                .then(|| self.request(self.page, window.scale_factor()));
                jobs.push(PdfWork::ReadDocument(document, first));
            }
        } else if visible
            && !sidebar_moving
            && self.fit_zoom_motion.is_none()
            && let Some(document) = self.document.clone()
        {
            // Visible pages first; nearby prefetch pages only
            // take slots the visible pages do not need.
            let slots = max_concurrent_page_renders().saturating_sub(page_inflight.len());
            for index in self.next_pages_to_render(&page_inflight, slots) {
                if self.live_settle.is_some() && !self.visible.contains(&(index as usize)) {
                    continue;
                }
                jobs.push(PdfWork::RenderPage(
                    document.clone(),
                    self.request(index, window.scale_factor()),
                ));
            }
            let text_slots = MAX_CONCURRENT_TEXT_EXTRACTIONS.saturating_sub(text_inflight.len());
            if text_slots > 0 {
                for index in self.next_text_pages(&text_inflight, text_slots) {
                    if self.live_settle.is_some() && !self.text_requests.contains(&index) {
                        continue;
                    }
                    self.text_requests.remove(&index);
                    jobs.push(PdfWork::ExtractText(document.clone(), index));
                }
            }
        }
        if jobs.is_empty() {
            return;
        }
        for job in jobs {
            self.spawn_work(window, cx, job, sequence);
        }
        cx.notify();
    }

    #[cfg(windows)]
    fn load_links(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        document: Arc<RetainedPdf>,
        sequence: u64,
    ) {
        // WinRT can render independently of the Hayro annotation scan.
        self.links_load_id = self.links_load_id.wrapping_add(1);
        let load_id = self.links_load_id;
        let document_generation = self.committed_document_generation;
        let cache_generation = cache_generation();
        let background = cx.background_executor().spawn(async move {
            read_cached_links(&document, cache_generation).unwrap_or_default()
        });
        self.links_task = Some(cx.spawn_in(window, async move |preview, cx| {
            let links = background.await;
            let _ = preview.update_in(cx, |preview, _, cx| {
                // Only the latest load owns the slot: an older load that
                // finishes after a newer commit must neither clear the
                // newer task nor overwrite its links.
                if preview.links_load_id == load_id {
                    preview.links_task = None;
                }
                let current_sequence = preview.owner_project_sequence(cx);
                if preview.links_load_is_current(
                    load_id,
                    document_generation,
                    sequence,
                    current_sequence,
                ) {
                    preview.links = links;
                    cx.notify();
                }
            });
        }));
    }

    #[cfg(windows)]
    fn links_load_is_current(
        &self,
        load_id: u64,
        committed_document_generation: u64,
        sequence: u64,
        current_sequence: u64,
    ) -> bool {
        self.links_load_id == load_id
            && self.committed_document_generation == committed_document_generation
            && sequence == current_sequence
    }

    /// Whether a page render dispatched at `(generation,
    /// document_generation)` may still be accepted: the document revision
    /// must not have been superseded (a new compile bumps
    /// `document_generation` before its layout commits, and renders for
    /// the pending revision must not land in the old layout's cache),
    /// and the viewport must be showing settled pages.
    fn page_completion_is_current(
        &self,
        generation: u64,
        document_generation: u64,
        visible: bool,
        sidebar_moving: bool,
    ) -> bool {
        visible
            && !sidebar_moving
            && self.generation == generation
            && self.document_generation == document_generation
    }

    fn spawn_work(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        work: PdfWork,
        sequence: u64,
    ) {
        let (generation, document_generation) = (self.generation, self.document_generation);
        // Captured here, on the scheduling thread, before the work is
        // queued on the background executor: a forget that lands while
        // the job waits then marks it superseded instead of letting it
        // re-cache the old document under the new generation.
        let cache_generation = cache_generation();
        let slot = match &work {
            PdfWork::ReadDocument(..) => PdfTaskSlot::Document,
            #[cfg(all(windows, feature = "portable-pdf"))]
            PdfWork::ReadLiveIncremental(..) => PdfTaskSlot::Document,
            PdfWork::RenderPage(_, request) => PdfTaskSlot::Page(request.index),
            PdfWork::ExtractText(_, index) => PdfTaskSlot::Text(*index),
        };
        // Only repeat loads with a settled viewport can present a page
        // before metadata. Never allocate a channel for normal raster jobs.
        let (send, receive) = matches!(work, PdfWork::ReadDocument(_, Some(_)))
            .then(|| async_channel::bounded(1))
            .unzip();
        let previous = if matches!(work, PdfWork::ReadDocument(..)) {
            self.document.clone().map(|old| {
                (
                    old,
                    self.frames
                        .iter()
                        .filter_map(|(&index, frame)| {
                            (frame.generation == generation).then_some(index)
                        })
                        .collect::<Vec<_>>(),
                )
            })
        } else {
            None
        };
        let next_generation = self.generation.wrapping_add(1);
        let page_cancel = matches!(slot, PdfTaskSlot::Page(_) | PdfTaskSlot::Document)
            .then(|| Arc::new(AtomicBool::new(false)));
        let live = self.live_document;
        let scheduled = std::time::Instant::now();
        let run_cancel = page_cancel.clone();
        let background = cx.background_executor().spawn(async move {
            match work {
                #[cfg(all(windows, feature = "portable-pdf"))]
                PdfWork::ReadLiveIncremental(document, snapshot) => {
                    let cancel = run_cancel.expect("document loads have a cancellation flag");
                    let interrupted = || {
                        PdfUpdate::Document(
                            document.clone(),
                            Err(io::ErrorKind::Interrupted.into()),
                            Vec::new(),
                            Default::default(),
                        )
                    };
                    if cancel.load(Ordering::Relaxed) {
                        return interrupted();
                    }
                    if let Ok(Some(update)) = incremental::update_live_document(
                        document.clone(),
                        snapshot,
                        next_generation,
                    ) {
                        if cancel.load(Ordering::Relaxed) {
                            return interrupted();
                        }
                        return PdfUpdate::IncrementalDocument(update);
                    }
                    if cancel.load(Ordering::Relaxed) {
                        return interrupted();
                    }
                    let sizes = read_page_sizes_at_generation(&document, cache_generation);
                    PdfUpdate::Document(document, sizes, Vec::new(), Default::default())
                }
                PdfWork::ReadDocument(document, first) => {
                    let cancel = run_cancel.expect("document loads have a cancellation flag");
                    let interrupted = || {
                        PdfUpdate::Document(
                            document.clone(),
                            Err(io::ErrorKind::Interrupted.into()),
                            Vec::new(),
                            Default::default(),
                        )
                    };
                    if cancel.load(Ordering::Relaxed) {
                        return interrupted();
                    }
                    let compare = || {
                        previous
                            .as_ref()
                            .map(|(old, candidates)| reuse::unchanged(old, &document, candidates))
                            .unwrap_or_default()
                    };
                    let reusable = if live { Default::default() } else { compare() };
                    if let (Some(request), Some(sender)) = (first, send.as_ref())
                        && !reusable.contains(&request.index)
                        && let Ok(frame) = raster_retained_pdf_cancellable(
                            &document,
                            request,
                            cache_generation,
                            cancel.clone(),
                        )
                        && frame.current == request.index
                    {
                        let _ = sender.try_send(frame);
                    }
                    drop(send);
                    // A newer edit may have arrived during the first raster.
                    // Avoid queuing stale metadata ahead of its replacement.
                    if cancel.load(Ordering::Relaxed) {
                        return interrupted();
                    }
                    #[cfg(windows)]
                    let (sizes, links) = (
                        read_page_sizes_at_generation(&document, cache_generation),
                        Vec::new(),
                    );
                    #[cfg(not(windows))]
                    let (sizes, links) = read_document_metadata(&document, cache_generation);
                    PdfUpdate::Document(document, sizes, links, reusable)
                }
                PdfWork::RenderPage(document, request) => PdfUpdate::Page(
                    request,
                    if let Some(cancel) = run_cancel {
                        raster_retained_pdf_cancellable(
                            &document,
                            request,
                            cache_generation,
                            cancel,
                        )
                    } else {
                        raster_retained_pdf_at_generation(&document, request, cache_generation)
                    },
                ),
                PdfWork::ExtractText(document, index) => PdfUpdate::TextPage(
                    index,
                    read_retained_text(&document, index, cache_generation).unwrap_or_default(),
                ),
            }
        });
        let task = cx.spawn_in(window, async move |preview, cx| {
            if let Some(receive) = receive
                && let Ok(raster) = receive.recv().await
            {
                let _ = preview.update_in(cx, |preview, window, cx| {
                    if preview.owner_project_sequence(cx) == sequence
                        && preview.page_completion_is_current(
                            generation,
                            document_generation,
                            preview.owner_visible(window, cx),
                            preview.owner_sidebar_moving(cx),
                        )
                        && raster.count as usize == preview.sizes.len()
                        && preview.fits_viewport_budget(&raster)
                        && preview.visible.contains(&(raster.current as usize))
                        && preview
                            .layout
                            .pages
                            .get(raster.current as usize)
                            .is_some_and(|slot| {
                                (raster.width - slot.width).abs() <= 1.
                                    && (raster.height - slot.height).abs() <= 1.
                            })
                    {
                        preview.page_latency = Some((raster.current, scheduled.elapsed()));
                        preview.early_page = Some(CachedPage { generation, raster });
                        cx.notify();
                    }
                });
            }
            let update = background.await;
            let _ = preview.update_in(cx, |preview, window, cx| {
                // Free this job's slot, unless a newer job for the same
                // page has already taken it.
                match &update {
                    PdfUpdate::Document(..) => {
                        if preview
                            .document_task
                            .as_ref()
                            .is_some_and(|task| task.document_generation == document_generation)
                        {
                            preview.document_task = None;
                            if let Some((queued_sequence, pdf)) = preview.queued_live.take()
                                && queued_sequence == sequence
                                && preview.owner_project_sequence(cx) == sequence
                            {
                                preview.pending_document = Some(Arc::new(pdf));
                            }
                        }
                        if preview.owner_project_sequence(cx) != sequence
                            && preview.document_generation == document_generation
                        {
                            preview.loading_document = false;
                        }
                    }
                    #[cfg(all(windows, feature = "portable-pdf"))]
                    PdfUpdate::IncrementalDocument(..) => {
                        if preview
                            .document_task
                            .as_ref()
                            .is_some_and(|task| task.document_generation == document_generation)
                        {
                            preview.document_task = None;
                            if let Some((queued_sequence, pdf)) = preview.queued_live.take()
                                && queued_sequence == sequence
                                && preview.owner_project_sequence(cx) == sequence
                            {
                                preview.pending_document = Some(Arc::new(pdf));
                            }
                        }
                        if preview.owner_project_sequence(cx) != sequence
                            && preview.document_generation == document_generation
                        {
                            preview.loading_document = false;
                        }
                    }
                    PdfUpdate::Page(request, _) => {
                        let current = preview.page_tasks.get(&request.index);
                        if current.is_some_and(|task| {
                            task.generation == generation
                                && task.document_generation == document_generation
                        }) {
                            preview.page_tasks.remove(&request.index);
                        }
                    }
                    PdfUpdate::TextPage(index, _) => {
                        let current = preview.text_tasks.get(index);
                        if current
                            .is_some_and(|task| task.document_generation == document_generation)
                        {
                            preview.text_tasks.remove(index);
                        }
                    }
                }
                let visible = preview.owner_visible(window, cx);
                let sidebar_moving = preview.owner_sidebar_moving(cx);
                let page_current = preview.page_completion_is_current(
                    generation,
                    document_generation,
                    visible,
                    sidebar_moving,
                );
                let mut inserted_text: Option<u32> = None;
                if preview.owner_project_sequence(cx) == sequence {
                    match update {
                        #[cfg(all(windows, feature = "portable-pdf"))]
                        PdfUpdate::IncrementalDocument(inc)
                            if preview.document_generation == document_generation =>
                        {
                            let toolbar_before = (preview.sizes.len(), preview.page);
                            preview.publish_incremental(
                                inc,
                                scheduled.elapsed(),
                                sequence,
                                window,
                                cx,
                            );
                            if (preview.sizes.len(), preview.page) != toolbar_before
                                && let Some(owner) = &preview.owner
                            {
                                let _ = owner.update(cx, |_library, cx| cx.notify());
                            }
                        }
                        PdfUpdate::Document(document, sizes, links, reusable)
                            if preview.document_generation == document_generation =>
                        {
                            let had_early_page = preview.early_page.is_some();
                            if preview.commit_document(sizes, generation, &reusable, window) {
                                preview.document_latency = Some(scheduled.elapsed());
                                if !had_early_page {
                                    preview.page_latency = None;
                                }
                                preview.committed_document_generation = document_generation;
                                preview.links = links;
                                #[cfg(windows)]
                                if preview.pending_document.is_none() {
                                    if preview.live_document {
                                        // Don't parse links, extract text or prefetch offscreen pages
                                        // for a revision that the next keystroke will replace.
                                        let timer = cx
                                            .background_executor()
                                            .timer(std::time::Duration::from_millis(100));
                                        let pdf = document.clone();
                                        preview.live_settle =
                                            Some(cx.spawn_in(window, async move |view, cx| {
                                                timer.await;
                                                let _ = view.update_in(cx, |view, window, cx| {
                                                    view.live_settle = None;
                                                    if view.document_generation
                                                        == document_generation
                                                        && view.owner_project_sequence(cx)
                                                            == sequence
                                                    {
                                                        view.load_links(window, cx, pdf, sequence);
                                                        view.start_frame(
                                                            window,
                                                            cx,
                                                            view.owner_visible(window, cx),
                                                            view.owner_sidebar_moving(cx),
                                                            sequence,
                                                        );
                                                    }
                                                });
                                            }));
                                    } else {
                                        preview.load_links(window, cx, document.clone(), sequence);
                                    }
                                }
                                preview.document = Some(document);
                                // Page count (and possibly the clamped current
                                // page) changed: the toolbar lives in the
                                // Library tree, so ping it explicitly.
                                if let Some(owner) = &preview.owner {
                                    let _ = owner.update(cx, |_library, cx| cx.notify());
                                }
                            }
                        }
                        PdfUpdate::Page(request, frame) if page_current => {
                            if frame.is_ok() {
                                preview.page_latency = Some((request.index, scheduled.elapsed()));
                            }
                            preview.accept_page(request, frame, window);
                        }
                        PdfUpdate::TextPage(index, text)
                            if preview.document_generation == document_generation
                                && (preview.cached_range().contains(&(index as usize))
                                    || preview
                                        .pending_sync
                                        .as_ref()
                                        .is_some_and(|pending| pending.index == index)
                                    || preview.pending_drag.as_ref().is_some_and(|pending| {
                                        pending.index == index || pending.current_page == index
                                    })) =>
                        {
                            preview.text_pages.insert(index, text);
                            preview.invalidate_highlight_cache();
                            inserted_text = Some(index);
                        }
                        _ => {}
                    }
                }
                // A first drag or double-click may have been waiting
                // for exactly this page's text.
                if let Some(index) = inserted_text {
                    preview.attach_pending_drag(index);
                    if let Some(pending) = preview.take_pending_sync(index) {
                        let word = preview
                            .text_pages
                            .get(&index)
                            .and_then(|text| text.word_at(pending.x, pending.y));
                        let position = pending.position;
                        if let Some(owner) = preview.owner.clone() {
                            window.defer(cx, move |window, app| {
                                let _ = owner.update(app, |library, cx| {
                                    library.reverse_pdf_at(position, word, window, cx);
                                });
                            });
                        }
                    }
                }
                if preview.pending_document.is_some()
                    && preview.document_task.is_none()
                    && preview.live_document
                {
                    if visible && !cfg!(all(windows, feature = "portable-pdf")) {
                        forget_cached_documents();
                    }
                    preview.document_generation = preview.document_generation.wrapping_add(1);
                    preview.loading_document = true;
                    preview.error = None;
                }
                preview.start_frame(window, cx, visible, sidebar_moving, sequence);
                // Deferred navigations may be waiting on this work; that
                // bridge only re-renders the Library if one dispatches.
                // Deferred out of this update: dispatching returns to the
                // project list, which updates this viewport to release it.
                if let Some(owner) = preview.owner.clone() {
                    window.defer(cx, move |window, app| {
                        let _ = owner.update(app, |library, cx| {
                            library.resume_navigation(window, cx);
                        });
                    });
                }
                cx.notify();
            });
        });
        match slot {
            PdfTaskSlot::Document => {
                self.document_task = Some(PdfPageTask {
                    generation,
                    document_generation,
                    cancel: page_cancel.expect("document loads have a cancellation flag"),
                    _task: task,
                })
            }
            PdfTaskSlot::Page(index) => {
                self.page_tasks.insert(
                    index,
                    PdfPageTask {
                        generation,
                        document_generation,
                        cancel: page_cancel.unwrap_or_else(|| Arc::new(AtomicBool::new(false))),
                        _task: task,
                    },
                );
            }
            PdfTaskSlot::Text(index) => {
                self.text_tasks.insert(
                    index,
                    PdfTextTask {
                        document_generation,
                        _task: task,
                    },
                );
            }
        }
    }

    /// The compile-pane toolbar (page readout + zoom label) lives in the
    /// Library tree, so a page/zoom change that happens inside the
    /// viewport (scrolling across pages, fit-page on resize, link jumps)
    /// must still ping the Library — only when the displayed values
    /// actually changed, so ordinary scrolling stays pane-local.
    fn notify_owner_toolbar_changed(&self, before: (u32, u16), cx: &mut Context<Self>) {
        if (self.page, self.zoom.percentage()) != before
            && let Some(owner) = &self.owner
        {
            let _ = owner.update(cx, |_library, cx| cx.notify());
        }
    }

    /// Scroll/resize measurement from the preview's own prepaint. Runs on
    /// the preview entity: visible-range and zoom adjustments re-render
    /// only the preview, and only when the visible range, page, or
    /// viewport actually changed (the cached subtree otherwise replays
    /// with the new scroll offset for free).
    fn refresh_scale_factor(&mut self, scale_factor: f32, window: &mut Window) -> bool {
        let changed = self.last_scale_factor != 0.
            && self.last_scale_factor != scale_factor
            && !self.sizes.is_empty();
        self.last_scale_factor = scale_factor;
        if changed {
            self.drop_early_page(window);
            self.generation = self.generation.wrapping_add(1);
            self.failed_pages.clear();
        }
        changed
    }

    fn scroll_changed(
        &mut self,
        measurement: &Rc<Cell<Option<PdfMeasurement>>>,
        viewport: Size<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !Rc::ptr_eq(measurement, &self.measurement) {
            return;
        }
        let before = (self.page, self.zoom.percentage());
        let before_visible = self.visible.clone();
        let scale_changed = self.refresh_scale_factor(window.scale_factor(), window);
        let viewport_changed = self.viewport != viewport;
        if viewport_changed {
            self.viewport = viewport;
            let zoom = match self.zoom {
                Zoom::FitPage(_) => self.fit_page_zoom().unwrap_or(self.zoom),
                zoom => zoom,
            };
            self.resize_pages(zoom, window);
        }
        self.update_visible(window);
        self.notify_owner_toolbar_changed(before, cx);
        let visible = self.owner_visible(window, cx);
        let sidebar_moving = self.owner_sidebar_moving(cx);
        let sequence = self.owner_project_sequence(cx);
        self.start_frame(window, cx, visible, sidebar_moving, sequence);
        if viewport_changed || scale_changed || self.visible != before_visible {
            cx.notify();
        }
    }

    fn follow_link(&mut self, link: &LinkTarget, window: &mut Window, cx: &mut Context<Self>) {
        match link {
            LinkTarget::Page(index) => {
                let before = (self.page, self.zoom.percentage());
                self.go_to_page(*index, window);
                self.notify_owner_toolbar_changed(before, cx);
                let visible = self.owner_visible(window, cx);
                let sidebar_moving = self.owner_sidebar_moving(cx);
                let sequence = self.owner_project_sequence(cx);
                self.start_frame(window, cx, visible, sidebar_moving, sequence);
                cx.notify();
            }
            LinkTarget::External(url) => cx.open_url(url),
        }
    }
}

impl PdfViewport {
    #[cfg(all(test, feature = "ui-tests"))]
    pub(super) fn hide(&mut self, window: &mut Window) {
        self.finish_fit_zoom(window);
        // Release the backend's cached parse with the bitmaps; showing the
        // preview again reopens the document.
        forget_cached_documents();
        self.release(window);
        self.clear_hidden_state();
    }

    fn hide_keeping_visible(&mut self, window: &mut Window) {
        self.finish_fit_zoom(window);
        self.release_offscreen(window);
        self.clear_hidden_state();
        self.page_tasks.clear();
        self.text_tasks.clear();
        self.failed_pages.clear();
    }

    fn clear_hidden_state(&mut self) {
        self.measurement.set(None);
        self.page_edit = None;
        self.page_number_motion.set(None);
        self.text_pages.clear();
        self.text_requests.clear();
        self.pending_drag = None;
        self.pending_sync = None;
        self.text_selection = None;
        self.invalidate_highlight_cache();
    }

    /// Release offscreen bitmaps without clearing a completed selection.
    #[cfg(all(test, feature = "ui-tests"))]
    fn suspend(&mut self, window: &mut Window) {
        self.finish_fit_zoom(window);
        self.release(window);
        self.clear_suspended_state();
    }

    fn suspend_keeping_visible(&mut self, window: &mut Window) {
        self.finish_fit_zoom(window);
        // Cancel queued renders on the shared worker so the tab we switched to
        // is not head-of-line blocked, while keeping already-rendered visible
        // bitmaps warm for an instant switch back.
        forget_cached_documents();
        self.release_offscreen(window);
        self.clear_suspended_state();
    }

    fn clear_suspended_state(&mut self) {
        self.measurement.set(None);
        self.page_edit = None;
        self.page_number_motion.set(None);
        self.suspend_selection();
        // Page jobs can be retried on activation, including pages recorded
        // as failed before the suspension (their bitmaps are gone, so the
        // failure must not outlive them). The in-flight document load and
        // links load are retained.
        self.page_tasks.clear();
        self.text_tasks.clear();
        self.failed_pages.clear();
    }

    fn release_offscreen(&mut self, window: &mut Window) {
        self.drop_early_page(window);
        let visible = self.visible.clone();
        self.frames.retain(|&index, page| {
            let keep = visible.contains(&(index as usize));
            if !keep {
                let _ = window.drop_image(page.raster.image.clone());
            }
            keep
        });
        #[cfg(all(windows, feature = "portable-pdf"))]
        self.live_strips.retain(|&index, page| {
            let keep = visible.contains(&(index as usize));
            if !keep {
                for strip in &page.strips {
                    let _ = window.drop_image(strip.image.clone());
                }
            }
            keep
        });
    }

    fn drop_early_page(&mut self, window: &mut Window) {
        if let Some(page) = self.early_page.take() {
            let _ = window.drop_image(page.raster.image);
        }
    }

    pub(super) fn release(&mut self, window: &mut Window) {
        self.drop_early_page(window);
        for frame in std::mem::take(&mut self.frames).into_values() {
            let _ = window.drop_image(frame.raster.image);
        }
        #[cfg(all(windows, feature = "portable-pdf"))]
        for page in std::mem::take(&mut self.live_strips).into_values() {
            for strip in page.strips {
                let _ = window.drop_image(strip.image);
            }
        }
    }

    fn page_width(&self) -> f32 {
        (f32::from(self.viewport.width) - 2. * INSET).max(1.)
    }

    fn fit_page_zoom(&self) -> Option<Zoom> {
        let first = self.sizes.first()?;
        let first_height = f64::from(self.page_width()) * first.height / first.width;
        let available = f64::from((f32::from(self.viewport.height) - 36.).max(1.));
        let zoom = (100. * available / first_height).floor().clamp(25., 100.) as u16;
        Some(Zoom::FitPage(zoom))
    }

    fn request(&self, index: u32, display_scale: f32) -> PageRequest {
        PageRequest {
            index,
            width: Some(self.page_width() * f32::from(self.zoom.percentage()) / 100.),
            height: None,
            display_scale,
            pixel_budget: self.pixel_budget(),
        }
    }

    fn cached_range(&self) -> Range<usize> {
        if self.visible.is_empty() {
            return self.visible.clone();
        }
        self.visible.start.saturating_sub(NEARBY_PAGES)
            ..self
                .visible
                .end
                .saturating_add(NEARBY_PAGES)
                .min(self.layout.pages.len())
    }

    fn pixel_budget(&self) -> u32 {
        let page_limit = self
            .layout
            .visible_page_limit(f32::from(self.viewport.height));
        let cache_limit = (page_limit + 2 * NEARBY_PAGES).min(self.layout.pages.len());
        per_page_budget(cache_limit).min(MAX_RASTER_PIXELS)
    }

    fn fits_viewport_budget(&self, page: &RasterizedPage) -> bool {
        page.image
            .as_bytes(0)
            .is_some_and(|bytes| bytes.len() / 4 <= self.pixel_budget() as usize)
    }

    fn accept_page(
        &mut self,
        request: PageRequest,
        frame: io::Result<RasterizedPage>,
        window: &mut Window,
    ) {
        if !self.cached_range().contains(&(request.index as usize)) {
            return;
        }
        let error = match frame {
            Ok(frame) if frame.current != request.index => {
                "The PDF renderer returned a different page than requested.".to_owned()
            }
            Ok(frame) if self.fits_viewport_budget(&frame) => {
                let cached = CachedPage {
                    generation: self.generation,
                    raster: frame,
                };
                #[cfg(all(windows, feature = "portable-pdf"))]
                if let Some(old) = self.live_strips.remove(&request.index) {
                    for strip in old.strips {
                        let _ = window.drop_image(strip.image);
                    }
                }
                if let Some(previous) = self.frames.insert(request.index, cached) {
                    let _ = window.drop_image(previous.raster.image);
                }
                return;
            }
            // The pixel budget shrank while the worker rendered this frame.
            Ok(_) if request.pixel_budget > self.pixel_budget() => return,
            Ok(_) => "The rendered PDF page exceeds the preview size limit.".to_owned(),
            // Cancelled because a forget superseded this render while
            // it was queued: drop it silently so the scheduler can
            // requeue the page if it is still needed, instead of
            // recording a permanent failure for it.
            Err(error) if error.kind() == io::ErrorKind::Interrupted => return,
            Err(error) => error.to_string(),
        };
        if let Some(old) = self.frames.remove(&request.index) {
            let _ = window.drop_image(old.raster.image);
        }
        #[cfg(all(windows, feature = "portable-pdf"))]
        if let Some(old) = self.live_strips.remove(&request.index) {
            for strip in old.strips {
                let _ = window.drop_image(strip.image);
            }
        }
        self.failed_pages.insert(request.index, error);
    }

    fn has_current_frame(&self, index: u32) -> bool {
        if self
            .frames
            .get(&index)
            .is_some_and(|frame| frame.generation == self.generation)
        {
            return true;
        }
        #[cfg(all(windows, feature = "portable-pdf"))]
        if self
            .live_strips
            .get(&index)
            .is_some_and(|page| page.generation == self.generation)
        {
            return true;
        }
        false
    }

    fn page_needs_render(&self, index: u32) -> bool {
        !self.has_current_frame(index) && !self.failed_pages.contains_key(&index)
    }

    // Retained for the navigation tests below; the scheduler uses the
    // batched `next_pages_to_render`.
    #[allow(dead_code)]
    fn next_page_to_render(&self) -> Option<u32> {
        self.next_pages_to_render(&BTreeSet::new(), 1)
            .into_iter()
            .next()
    }

    /// Pages to rasterize next, in priority order: the current page,
    /// then the remaining visible pages in order, then nearby prefetch
    /// pages nearest-first. `inflight` pages are already queued.
    fn next_pages_to_render(&self, inflight: &BTreeSet<u32>, limit: usize) -> Vec<u32> {
        let mut ordered: Vec<u32> = Vec::new();
        let push = |index: u32, ordered: &mut Vec<u32>| {
            if self.page_needs_render(index)
                && !inflight.contains(&index)
                && !ordered.contains(&index)
            {
                ordered.push(index);
            }
        };
        if self.visible.contains(&(self.page as usize)) {
            push(self.page, &mut ordered);
        }
        for index in self.visible.clone() {
            push(index as u32, &mut ordered);
        }
        let mut nearby: Vec<u32> = self
            .cached_range()
            .map(|index| index as u32)
            .filter(|&index| {
                self.page_needs_render(index)
                    && !inflight.contains(&index)
                    && !ordered.contains(&index)
            })
            .collect();
        nearby.sort_by_key(|&index| (index.abs_diff(self.page), index));
        for index in nearby {
            push(index, &mut ordered);
        }
        ordered.truncate(limit);
        ordered
    }

    /// Whether every visible page has a current-generation bitmap or a
    /// recorded failure. Lazy text extraction waits for this so bitmaps
    /// never queue behind text work.
    fn visible_pages_rasterized(&self) -> bool {
        self.visible.clone().all(|index| {
            let index = index as u32;
            self.has_current_frame(index) || self.failed_pages.contains_key(&index)
        })
    }

    fn request_text(&mut self, index: u32) {
        if !self.text_pages.contains_key(&index) {
            self.text_requests.insert(index);
        }
    }

    /// Record a reverse SyncTeX double-click on a page whose text has
    /// not landed yet and queue the extraction. The lookup fires from
    /// the text-completion path once the text arrives, with the
    /// precise word hit.
    pub(super) fn defer_sync(
        &mut self,
        index: u32,
        position: PdfPosition,
        x: f32,
        y: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_sync = Some(PendingSync {
            index,
            position,
            x,
            y,
        });
        self.request_text(index);
        let visible = self.owner_visible(window, cx);
        let sidebar_moving = self.owner_sidebar_moving(cx);
        let sequence = self.owner_project_sequence(cx);
        self.start_frame(window, cx, visible, sidebar_moving, sequence);
    }

    fn take_pending_sync(&mut self, index: u32) -> Option<PendingSync> {
        if self
            .pending_sync
            .as_ref()
            .is_some_and(|pending| pending.index == index)
        {
            self.pending_sync.take()
        } else {
            None
        }
    }

    /// Pages whose text to extract next: explicit pointer requests
    /// first, then (only once all visible pages are rasterized) visible
    /// pages, then nearby pages nearest-first. Pages already extracted
    /// or in flight are skipped.
    fn next_text_pages(&self, inflight: &BTreeSet<u32>, limit: usize) -> Vec<u32> {
        let mut ordered: Vec<u32> = Vec::new();
        let available = |index: u32, ordered: &Vec<u32>| {
            !self.text_pages.contains_key(&index)
                && !inflight.contains(&index)
                && !ordered.contains(&index)
        };
        for &index in &self.text_requests {
            if available(index, &ordered) {
                ordered.push(index);
            }
        }
        if self.visible_pages_rasterized() {
            for index in self.visible.clone() {
                let index = index as u32;
                if self.has_current_frame(index) && available(index, &ordered) {
                    ordered.push(index);
                }
            }
            let mut nearby: Vec<u32> = self
                .cached_range()
                .map(|index| index as u32)
                .filter(|&index| self.has_current_frame(index) && available(index, &ordered))
                .collect();
            nearby.sort_by_key(|&index| (index.abs_diff(self.page), index));
            for index in nearby {
                if available(index, &ordered) {
                    ordered.push(index);
                }
            }
        }
        ordered.truncate(limit);
        ordered
    }

    #[cfg(all(test, feature = "ui-tests"))]
    fn set_document(&mut self, result: io::Result<Vec<PageSize>>, window: &mut Window) -> bool {
        self.commit_document(result, self.generation, &BTreeSet::new(), window)
    }

    #[cfg(all(windows, feature = "portable-pdf"))]
    fn publish_incremental(
        &mut self,
        inc: incremental::IncrementalUpdate,
        elapsed: std::time::Duration,
        sequence: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let document = inc.document.clone();
        let committed_page = inc.page.current;
        let document_generation = self.document_generation;
        if self.commit_incremental_document(inc, window) {
            self.document_latency = Some(elapsed);
            self.page_latency = Some((committed_page, elapsed));
            self.committed_document_generation = document_generation;
            if self.pending_document.is_none() {
                let timer = cx
                    .background_executor()
                    .timer(std::time::Duration::from_millis(100));
                let pdf = document.clone();
                self.live_settle = Some(cx.spawn_in(window, async move |view, cx| {
                    timer.await;
                    let _ = view.update_in(cx, |view, window, cx| {
                        view.live_settle = None;
                        if view.document_generation == document_generation
                            && view.owner_project_sequence(cx) == sequence
                        {
                            view.load_links(window, cx, pdf, sequence);
                            view.start_frame(
                                window,
                                cx,
                                view.owner_visible(window, cx),
                                view.owner_sidebar_moving(cx),
                                sequence,
                            );
                        }
                    });
                }));
            }
            self.document = Some(document);
            true
        } else {
            false
        }
    }

    #[cfg(all(windows, feature = "portable-pdf"))]
    fn commit_incremental_document(
        &mut self,
        update: incremental::IncrementalUpdate,
        window: &mut Window,
    ) -> bool {
        self.loading_document = false;
        if self.viewport.height <= px(0.) || self.viewport.width <= px(0.) {
            self.viewport = size(
                px(PDF_PANE_WIDTH),
                (window.viewport_size().height - px(136.)).max(px(1.)),
            );
        }
        let layout = match self.make_layout(&update.sizes, window.scale_factor()) {
            Ok(layout) => layout,
            Err(error) => {
                self.drop_early_page(window);
                self.clear_sync();
                self.error = Some(error.to_string());
                return false;
            }
        };
        for image in update.replaced_images {
            let _ = window.drop_image(image);
        }
        self.fit_zoom_motion = None;
        self.generation = self.generation.wrapping_add(1);
        self.links.clear();
        self.links_load_id = self.links_load_id.wrapping_add(1);
        self.links_task = None;
        self.text_pages.clear();
        self.text_requests.clear();
        self.pending_drag = None;
        self.pending_sync = None;
        self.text_selection = None;
        self.invalidate_highlight_cache();
        self.failed_pages.clear();
        self.error = None;
        let old_offset = self.scroll.offset();
        self.sizes = update.sizes;
        self.layout = layout;
        let mut page = update.page;
        page.generation = self.generation;
        let page_index = page.current;
        if let Some(old) = self.frames.remove(&page_index) {
            let _ = window.drop_image(old.raster.image);
        }
        self.live_strips.insert(page_index, page);
        self.scroll_to(-f32::from(old_offset.x), -f32::from(old_offset.y));
        self.apply_sync_jump(window);
        self.update_visible(window);
        let visible = self.visible.clone();
        self.frames.retain(|&index, frame| {
            let keep = frame.generation == self.generation || visible.contains(&(index as usize));
            if !keep {
                let _ = window.drop_image(frame.raster.image.clone());
            }
            keep
        });
        self.live_strips.retain(|&index, strip_page| {
            let keep =
                strip_page.generation == self.generation || visible.contains(&(index as usize));
            if !keep {
                for strip in &strip_page.strips {
                    let _ = window.drop_image(strip.image.clone());
                }
            }
            keep
        });
        true
    }

    fn commit_document(
        &mut self,
        result: io::Result<Vec<PageSize>>,
        generation: u64,
        reusable: &BTreeSet<u32>,
        window: &mut Window,
    ) -> bool {
        self.loading_document = false;
        if self.viewport.height <= px(0.) || self.viewport.width <= px(0.) {
            self.viewport = size(
                px(PDF_PANE_WIDTH),
                (window.viewport_size().height - px(136.)).max(px(1.)),
            );
        }
        let document = result.and_then(|sizes| {
            if sizes.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "The PDF has no pages.",
                ));
            }
            let layout = self.make_layout(&sizes, window.scale_factor())?;
            Ok((sizes, layout))
        });
        match document {
            Ok((sizes, layout)) => {
                self.fit_zoom_motion = None;
                self.generation = self.generation.wrapping_add(1);
                self.text_pages.clear();
                self.text_requests.clear();
                self.pending_drag = None;
                self.pending_sync = None;
                self.text_selection = None;
                self.invalidate_highlight_cache();
                let same_size = |index: u32| {
                    self.sizes
                        .get(index as usize)
                        .zip(sizes.get(index as usize))
                        .is_some_and(|(a, b)| a.width == b.width && a.height == b.height)
                };
                if let Some(mut page) = self.early_page.take() {
                    let index = page.raster.current;
                    if page.generation.wrapping_add(1) == self.generation && same_size(index) {
                        page.generation = self.generation;
                        if let Some(old) = self.frames.insert(index, page) {
                            let _ = window.drop_image(old.raster.image);
                        }
                    } else {
                        let _ = window.drop_image(page.raster.image);
                    }
                }
                for (&index, page) in &mut self.frames {
                    if generation.wrapping_add(1) == self.generation
                        && page.generation == generation
                        && reusable.contains(&index)
                        && same_size(index)
                    {
                        page.generation = self.generation;
                    }
                }
                self.failed_pages.clear();
                self.error = None;
                let old_offset = self.scroll.offset();
                self.sizes = sizes;
                self.layout = layout;
                let new_budget = self.pixel_budget() as usize;
                self.frames.retain(|_, page| {
                    let keep = page
                        .raster
                        .image
                        .as_bytes(0)
                        .is_some_and(|bytes| bytes.len() / 4 <= new_budget);
                    if !keep {
                        let _ = window.drop_image(page.raster.image.clone());
                    }
                    keep
                });
                self.scroll_to(-f32::from(old_offset.x), -f32::from(old_offset.y));
                self.apply_sync_jump(window);
                self.update_visible(window);
                // A previous image is only a placeholder for a visible
                // page awaiting replacement. Never scroll into stale pages.
                self.frames.retain(|&index, frame| {
                    let keep = frame.generation == self.generation
                        || self.visible.contains(&(index as usize));
                    if !keep {
                        let _ = window.drop_image(frame.raster.image.clone());
                    }
                    keep
                });
                #[cfg(all(windows, feature = "portable-pdf"))]
                self.live_strips.retain(|&index, page| {
                    let keep = page.generation == self.generation
                        || self.visible.contains(&(index as usize));
                    if !keep {
                        for strip in &page.strips {
                            let _ = window.drop_image(strip.image.clone());
                        }
                    }
                    keep
                });
                true
            }
            Err(error) => {
                self.drop_early_page(window);
                self.clear_sync();
                self.error = Some(error.to_string());
                false
            }
        }
    }

    fn make_layout(&self, sizes: &[PageSize], display_scale: f32) -> io::Result<PageStack> {
        PageStack::new(
            sizes,
            f32::from(self.viewport.width),
            self.request(0, display_scale),
        )
    }

    fn scroll_to(&self, left: f32, top: f32) {
        let max_x = (self.layout.width - f32::from(self.viewport.width)).max(0.);
        let max_y = (self.layout.height - f32::from(self.viewport.height)).max(0.);
        self.scroll
            .set_offset(point(px(-left.clamp(0., max_x)), px(-top.clamp(0., max_y))));
    }

    fn go_to_page(&mut self, index: u32, window: &mut Window) {
        self.finish_fit_zoom(window);
        if let Some(slot) = self.layout.pages.get(index as usize) {
            self.scroll_to(-f32::from(self.scroll.offset().x), slot.top - INSET);
            self.update_visible(window);
            self.page = index;
        }
    }

    fn resize_pages(&mut self, zoom: Zoom, window: &mut Window) {
        self.drop_early_page(window);
        self.fit_zoom_motion = None;
        if self.sizes.is_empty() {
            self.zoom = zoom;
            return;
        }
        let offset = self.scroll.offset();
        let half_width = f32::from(self.viewport.width) / 2.;
        let half_height = f32::from(self.viewport.height) / 2.;
        let center_x = half_width - f32::from(offset.x);
        let center_y = half_height - f32::from(offset.y);
        let anchor = self.layout.nearest(center_y).map(|index| {
            let slot = &self.layout.pages[index];
            let left = (self.layout.width - slot.width) / 2.;
            (
                index,
                (center_x - left) / slot.width,
                (center_y - slot.top) / slot.height,
            )
        });
        self.zoom = zoom;
        match self.make_layout(&self.sizes, window.scale_factor()) {
            Ok(layout) => {
                self.generation = self.generation.wrapping_add(1);
                self.layout = layout;
                // Keep visible bitmaps scaled to the new layout until their replacements arrive.
                self.failed_pages.clear();
                self.error = None;
                if let Some((index, x, y)) = anchor {
                    let slot = &self.layout.pages[index];
                    let left = (self.layout.width - slot.width) / 2.;
                    self.scroll_to(
                        left + x * slot.width - half_width,
                        slot.top + y * slot.height - half_height,
                    );
                }
                self.update_visible(window);
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn change_fit_zoom(&mut self, zoom: Zoom, window: &mut Window, cx: &Context<Self>) {
        if self.zoom == zoom && self.fit_zoom_motion.is_some() {
            return;
        }
        let page = self.page;
        if !cx.reduce_motion()
            && window.is_visible()
            && let Some(slot) = self.layout.pages.get(page as usize)
        {
            let offset = self.scroll.offset();
            let center = f32::from(self.viewport.height) / 2.;
            let page_top = slot.top + f32::from(offset.y);
            let (page_y, screen_y, target_y) = if matches!(zoom, Zoom::FitPage(_)) {
                (0., page_top, INSET)
            } else {
                ((center - page_top) / slot.height, center, center)
            };
            let from = self.layout.pages[0].width;
            let target = self.page_width() * f32::from(zoom.percentage()) / 100.;
            if from != target || screen_y != target_y {
                self.zoom = zoom;
                self.drop_early_page(window);
                self.fit_zoom_motion = Some(FitZoomMotion {
                    start: cx.background_executor().now(),
                    from,
                    page,
                    page_y,
                    screen_y,
                    target_y,
                    left: -f32::from(offset.x),
                    offset,
                });
                self.generation = self.generation.wrapping_add(1);
                self.failed_pages.clear();
                return;
            }
        }
        self.resize_pages(zoom, window);
        if matches!(zoom, Zoom::FitPage(_)) {
            self.go_to_page(page, window);
        }
    }

    fn sample_fit_zoom(&mut self, progress: f32, window: &mut Window) {
        let request = self.request(0, window.scale_factor());
        let motion = self.fit_zoom_motion.as_mut().unwrap();
        // Carry user scrolling into the remaining frames.
        let scroll_y = f32::from(self.scroll.offset().y - motion.offset.y);
        motion.screen_y += scroll_y;
        motion.target_y += scroll_y;
        let target = request.width.unwrap();
        let width = if progress == 1. {
            target
        } else {
            motion.from + (target - motion.from) * progress
        };
        let request = PageRequest {
            width: Some(width),
            ..request
        };
        match PageStack::new(&self.sizes, f32::from(self.viewport.width), request) {
            Ok(layout) => {
                let slot = &layout.pages[motion.page as usize];
                let screen_y = motion.screen_y + (motion.target_y - motion.screen_y) * progress;
                let top = slot.top + motion.page_y * slot.height - screen_y;
                let left = motion.left * (1. - progress);
                self.layout = layout;
                self.scroll_to(left, top);
                self.fit_zoom_motion.as_mut().unwrap().offset = self.scroll.offset();
                self.update_visible(window);
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn finish_fit_zoom(&mut self, window: &mut Window) {
        if self.fit_zoom_motion.is_some() {
            self.sample_fit_zoom(1., window);
            let motion = self.fit_zoom_motion.take().unwrap();
            self.update_visible(window);
            if matches!(self.zoom, Zoom::FitPage(_)) && motion.target_y == INSET {
                self.page = motion.page;
            }
        }
    }

    fn update_visible(&mut self, window: &mut Window) {
        let top = -f32::from(self.scroll.offset().y);
        let height = f32::from(self.viewport.height);
        self.visible = self.layout.visible(top, height);
        if self
            .early_page
            .as_ref()
            .is_some_and(|early| !self.visible.contains(&(early.raster.current as usize)))
        {
            self.drop_early_page(window);
        }
        if let Some(index) = self.layout.nearest(top + height / 2.) {
            self.page = index as u32;
        }
        // Keep the existing cache through the slide. The visible range and its
        // per-page budget can change while raster work is paused.
        if self.fit_zoom_motion.is_some()
            || self
                .measurement
                .get()
                .is_some_and(|frame| frame.sidebar_moving)
        {
            return;
        }
        let cached_range = self.cached_range();
        let budget = self.pixel_budget() as usize;
        self.frames.retain(|&index, page| {
            let keep = cached_range.contains(&(index as usize))
                && page
                    .raster
                    .image
                    .as_bytes(0)
                    .is_some_and(|bytes| bytes.len() / 4 <= budget);
            if !keep {
                let _ = window.drop_image(page.raster.image.clone());
            }
            keep
        });
        #[cfg(all(windows, feature = "portable-pdf"))]
        self.live_strips.retain(|&index, page| {
            let pixels = (page.pixel_width as usize).saturating_mul(page.pixel_height as usize);
            let keep = cached_range.contains(&(index as usize)) && pixels <= budget;
            if !keep {
                for strip in &page.strips {
                    let _ = window.drop_image(strip.image.clone());
                }
            }
            keep
        });
        self.failed_pages
            .retain(|&index, _| cached_range.contains(&(index as usize)));
        let selection = self.text_selection;
        let text_pages_before = self.text_pages.len();
        self.text_pages.retain(|&index, _| {
            cached_range.contains(&(index as usize))
                || selection.is_some_and(|selection| selection.contains_page(index))
        });
        if self.text_pages.len() != text_pages_before {
            self.invalidate_highlight_cache();
        }
        self.text_requests
            .retain(|&index| cached_range.contains(&(index as usize)));
    }

    fn apply_sync_jump(&mut self, window: &mut Window) -> bool {
        if !self.center_sync || self.loading_document {
            return false;
        }
        self.finish_fit_zoom(window);
        let Some(position) = self.last_sync else {
            return false;
        };
        let Some(slot) = self
            .layout
            .pages
            .get(position.page.saturating_sub(1) as usize)
        else {
            return false;
        };
        let y = (position.y / slot.size.height) as f32;
        let left = -f32::from(self.scroll.offset().x);
        self.scroll_to(
            left,
            slot.top + y * slot.height - f32::from(self.viewport.height) / 2.,
        );
        self.center_sync = false;
        self.update_visible(window);
        true
    }

    pub(super) fn jump_to(&mut self, position: PdfPosition) {
        self.page = position.page.saturating_sub(1);
        self.last_sync = Some(position);
        self.center_sync = true;
    }

    #[cfg(all(test, feature = "ui-tests"))]
    pub(super) fn pending_sync_jump(&self) -> Option<PdfPosition> {
        self.last_sync.filter(|_| self.center_sync)
    }

    pub(super) fn clear_sync(&mut self) {
        self.last_sync = None;
        self.center_sync = false;
    }

    pub(super) fn has_content(&self) -> bool {
        self.loading_document || !self.layout.pages.is_empty() || self.error.is_some()
    }

    #[cfg(all(test, feature = "ui-tests"))]
    pub(super) fn document_generation(&self) -> u64 {
        self.document_generation
    }

    pub(super) fn has_document(&self) -> bool {
        !self.layout.pages.is_empty()
    }

    /// The raster for the page currently being viewed, for read-only
    /// previews (project tab search rows). Falls back to the actual
    /// first page (index 0) when the current page has not been
    /// rasterized yet, and to nothing otherwise, so callers can fall
    /// back to their own first-page thumbnail. Pure cache lookup:
    /// never triggers a render.
    pub(super) fn current_page_image(&self) -> Option<Arc<RenderImage>> {
        let cached = self.frames.get(&self.page).or_else(|| self.frames.get(&0));
        cached.map(|page| page.raster.image.clone())
    }

    #[cfg(all(test, feature = "ui-tests"))]
    pub(super) fn seed_frame_for_test(&mut self, page: u32, image: Arc<RenderImage>) {
        self.frames.insert(
            page,
            CachedPage {
                generation: 0,
                raster: RasterizedPage {
                    current: page,
                    count: 0,
                    width: 1.,
                    height: 1.,
                    image,
                },
            },
        );
    }

    // Only accepted in-memory builds count. Saved builds and cancelled
    // revisions never enter this per-project history.
    pub(super) fn record_live_compile(&mut self, latency: std::time::Duration) {
        if self.live_compiles.len() == 32 {
            self.live_compiles.pop_front();
        }
        self.live_compiles.push_back(latency);
    }

    #[cfg(all(test, feature = "ui-tests"))]
    pub(super) fn live_sample_count(&self) -> usize {
        self.live_compiles.len()
    }

    fn live_graph(&self, palette: Palette) -> impl IntoElement {
        let samples = &self.live_compiles;
        let millis = |d: &std::time::Duration| d.as_secs_f64() * 1000.;
        let peak = samples.iter().map(millis).fold(0., f64::max);
        let header = div()
            .mt_2()
            .border_t_1()
            .border_color(rgb(palette.sheet_rim))
            .pt_2()
            .child(
                div()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child("BloodTex realtime"),
            );
        let Some(last) = samples.back() else {
            return header.child(
                div()
                    .text_color(rgb(palette.sidebar_muted))
                    .child("Edit the source to sample latency"),
            );
        };
        let mean = samples.iter().map(millis).sum::<f64>() / samples.len() as f64;
        header
            .child(
                div()
                    .flex()
                    .justify_between()
                    .text_color(rgb(palette.text))
                    .child(
                        div()
                            .text_color(rgb(palette.sidebar_muted))
                            .child("Live compile"),
                    )
                    .child(format!("{:.1} ms", millis(last))),
            )
            .child(
                div()
                    .flex()
                    .items_end()
                    .justify_end()
                    .h(px(38.))
                    .gap(px(2.))
                    .children(samples.iter().map(|sample| {
                        let height = (36. * millis(sample) / peak.max(0.001)).max(2.);
                        div()
                            .w(px(5.))
                            .h(px(height as f32))
                            .rounded_t(px(1.))
                            .bg(rgb(palette.accent))
                    })),
            )
            .child(
                div()
                    .flex()
                    .justify_between()
                    .text_color(rgb(palette.sidebar_muted))
                    .child(format!(
                        "{} {}",
                        samples.len(),
                        if samples.len() == 1 { "run" } else { "runs" }
                    ))
                    .child(format!("avg {mean:.1}   max {peak:.1} ms")),
            )
    }

    fn stats(&self, palette: Palette, cx: &Context<Self>) -> Option<impl IntoElement> {
        #[cfg(all(windows, feature = "portable-pdf"))]
        let has_visual =
            !self.frames.is_empty() || !self.live_strips.is_empty() || self.early_page.is_some();
        #[cfg(not(all(windows, feature = "portable-pdf")))]
        let has_visual = !self.frames.is_empty() || self.early_page.is_some();
        if !has_visual {
            return None;
        }
        let bloodtex = self
            .owner
            .as_ref()?
            .read_with(cx, |library, app| {
                library.pdf_stats(app).then(|| {
                    library.selection.as_ref().is_some_and(|selection| {
                        selection.project.latex_engine().ok()
                            == Some(refract_native::tex::LatexEngine::BloodTex)
                    })
                })
            })
            .ok()??;
        let bytes = |page: &CachedPage| page.raster.image.as_bytes(0).map_or(0, <[u8]>::len);
        let frame_bytes: usize = self
            .frames
            .values()
            .chain(self.early_page.iter())
            .map(bytes)
            .sum();
        #[cfg(all(windows, feature = "portable-pdf"))]
        let strip_bytes: usize = self
            .live_strips
            .values()
            .flat_map(|page| page.strips.iter())
            .map(|strip| strip.image.as_bytes(0).map_or(0, <[u8]>::len))
            .sum();
        #[cfg(not(all(windows, feature = "portable-pdf")))]
        let strip_bytes: usize = 0;
        let bitmap_bytes = frame_bytes + strip_bytes;
        let source = match self.document.as_deref() {
            Some(RetainedPdf::Bytes(data)) => format!("{:.2} MiB", data.len() as f64 / 1048576.),
            Some(RetainedPdf::File(_)) => "File-backed".into(),
            None => "Loading".into(),
        };
        let ms =
            |duration: std::time::Duration| format!("{:.1} ms", duration.as_secs_f64() * 1000.);
        #[cfg(all(windows, feature = "portable-pdf"))]
        let live_resolution = self
            .live_strips
            .get(&self.page)
            .filter(|live_page| {
                !self
                    .early_page
                    .as_ref()
                    .is_some_and(|p| p.raster.current == self.page)
                    && self
                        .frames
                        .get(&self.page)
                        .is_none_or(|frame| live_page.generation >= frame.generation)
            })
            .map(|page| {
                let mode = if page.mini_template.is_some() {
                    " ? delta"
                } else {
                    ""
                };
                format!("{} \u{d7} {} px{mode}", page.pixel_width, page.pixel_height)
            });
        #[cfg(not(all(windows, feature = "portable-pdf")))]
        let live_resolution: Option<String> = None;
        let resolution = live_resolution
            .or_else(|| {
                self.early_page
                    .as_ref()
                    .filter(|p| p.raster.current == self.page)
                    .or_else(|| self.frames.get(&self.page))
                    .map(|frame| {
                        let size = frame.raster.image.size(0);
                        format!("{} \u{d7} {} px", size.width.0, size.height.0)
                    })
            })
            .unwrap_or_else(|| "Pending".into());
        #[cfg(all(windows, feature = "portable-pdf"))]
        let cached_image_pages = self.frames.len()
            + self
                .live_strips
                .keys()
                .filter(|index| !self.frames.contains_key(index))
                .count();
        #[cfg(not(all(windows, feature = "portable-pdf")))]
        let cached_image_pages = self.frames.len();
        let rows = [
            (
                "Page",
                format!(
                    "{} / {}   \u{b7}   {}%",
                    self.page + 1,
                    self.sizes.len(),
                    self.zoom.percentage()
                ),
            ),
            ("Raster", resolution),
            (
                "Document job",
                self.document_latency
                    .map(ms)
                    .unwrap_or_else(|| "\u{2014}".into()),
            ),
            (
                "Last page job",
                self.page_latency
                    .map(|(page, time)| format!("p. {}   {}", page + 1, ms(time)))
                    .unwrap_or_else(|| "\u{2014}".into()),
            ),
            (
                "Bitmap RAM",
                format!("{:.2} MiB", bitmap_bytes as f64 / 1048576.),
            ),
            ("PDF buffer", source),
            (
                "Cached pages",
                format!(
                    "{} image   \u{b7}   {} text",
                    cached_image_pages,
                    self.text_pages.len()
                ),
            ),
            (
                "Page jobs",
                format!(
                    "{} active   \u{b7}   {} failed",
                    self.page_tasks.len(),
                    self.failed_pages.len()
                ),
            ),
        ];
        Some(
            div()
                .debug_selector(|| "pdf-stats-panel".into())
                .absolute()
                .top(px(12.))
                .right(px(18.))
                .w(px(252.))
                .max_w_full()
                .rounded(px(10.))
                .bg(rgba((palette.sheet_bg << 8) | 0xe8))
                .border_1()
                .border_color(rgb(palette.sheet_rim))
                .px_3()
                .py_3()
                .text_size(px(12.))
                .line_height(px(20.))
                .text_color(rgb(palette.text))
                .child(
                    div()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .mb_1()
                        .text_size(px(13.))
                        .child("Stats for nerds"),
                )
                .children(rows.map(|(label, value)| {
                    div()
                        .flex()
                        .justify_between()
                        .child(div().text_color(rgb(palette.sidebar_muted)).child(label))
                        .child(value)
                }))
                .when(bloodtex, |panel| panel.child(self.live_graph(palette))),
        )
    }

    fn body(
        &self,
        palette: Palette,
        sync_ready: bool,
        sidebar_moving: bool,
        pdf_focus: Option<FocusHandle>,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let scroll = self.scroll.clone();
        let measurement = self.measurement.clone();
        let view = cx.weak_entity();
        let sync_ready = sync_ready
            && !self.loading_document
            && self.document_generation == self.committed_document_generation;
        div()
            .flex()
            .flex_col()
            .size_full()
            .children(
                self.error
                    .clone()
                    .map(|error| div().p_3().text_color(rgb(palette.warning)).child(error)),
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_w(px(0.))
                    .min_h(px(0.))
                    .child(
                        div()
                            .on_children_prepainted(move |_, window, app| {
                                // Measure the settled frame even when its size rounds to
                                // the same pixels, so raster work resumes after the slide.
                                let frame = PdfMeasurement {
                                    offset: scroll.offset(),
                                    viewport: scroll.bounds().size,
                                    sidebar_moving,
                                };
                                if measurement.replace(Some(frame)) != Some(frame) {
                                    let view = view.clone();
                                    let measurement = measurement.clone();
                                    window.defer(app, move |window, app| {
                                        let _ = view.update(app, |view, cx| {
                                            view.scroll_changed(
                                                &measurement,
                                                frame.viewport,
                                                window,
                                                cx,
                                            )
                                        });
                                    });
                                }
                            })
                            .id("pdf-area")
                            .size_full()
                            .min_w(px(0.))
                            .min_h(px(0.))
                            .overflow_scroll()
                            .track_scroll(&self.scroll)
                            .on_mouse_up(
                                MouseButton::Left,
                                cx.listener(|preview, _, _, cx| preview.finish_selection(cx)),
                            )
                            .on_mouse_up_out(
                                MouseButton::Left,
                                cx.listener(|preview, _, _, cx| preview.finish_selection(cx)),
                            )
                            .child(
                                div()
                                    .id("pdf-pages")
                                    .when_some(pdf_focus, |pages, focus| pages.track_focus(&focus))
                                    .when_some(self.pages_opacity.get(), |pages, opacity| {
                                        pages.opacity(opacity)
                                    })
                                    .relative()
                                    .flex_none()
                                    .w(px(self.layout.width))
                                    .h(px(self.layout.height))
                                    .children(self.visible.clone().filter_map(|index| {
                                        let slot = self.layout.pages.get(index)?;
                                        let left = (self.layout.width - slot.width) / 2.;
                                        Some(
                                            render_page_slot(
                                                index as u32,
                                                slot,
                                                left,
                                                self.early_page
                                                    .as_ref()
                                                    .filter(|page| {
                                                        page.raster.current as usize == index
                                                    })
                                                    .or_else(|| self.frames.get(&(index as u32))),
                                                #[cfg(all(windows, feature = "portable-pdf"))]
                                                self.live_strips.get(&(index as u32)).filter(
                                                    |live_page| {
                                                        !self.early_page.as_ref().is_some_and(
                                                            |early| {
                                                                early.raster.current as usize
                                                                    == index
                                                            },
                                                        ) && self
                                                            .frames
                                                            .get(&(index as u32))
                                                            .is_none_or(|frame| {
                                                                live_page.generation
                                                                    >= frame.generation
                                                            })
                                                    },
                                                ),
                                                self.links
                                                    .get(index)
                                                    .map(Vec::as_slice)
                                                    .unwrap_or_default(),
                                                self,
                                                self.last_sync,
                                                sync_ready,
                                                palette,
                                                cx,
                                            )
                                            .children(
                                                self.failed_pages.get(&(index as u32)).map(
                                                    |error| {
                                                        div()
                                                            .p_3()
                                                            .text_color(rgb(palette.warning))
                                                            .child(error.clone())
                                                    },
                                                ),
                                            ),
                                        )
                                    })),
                            ),
                    )
                    .child(desktop_scrollbar(&self.scroll, palette).styles(|styles| {
                        let gutter = rgb(palette.selection).into();
                        styles
                            .track(|track| track.bg(gutter))
                            .track_active(|track| track.bg(gutter))
                    }))
                    .children(self.stats(palette, cx)),
            )
    }
}

impl Render for PdfViewport {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(motion) = &self.fit_zoom_motion {
            let before = (motion.page, self.zoom.percentage());
            let progress = crate::workspace_motion::layout_progress(
                motion.start,
                cx.background_executor().now(),
            );
            if let Some(progress) = progress.filter(|_| !cx.reduce_motion() && window.is_visible())
            {
                self.sample_fit_zoom(progress, window);
                window.request_animation_frame();
            } else {
                self.finish_fit_zoom(window);
                // This offset has already been applied to the page layout and
                // visible range. Prepaint only needs to report a new change.
                if let Some(mut measurement) = self.measurement.get() {
                    measurement.offset = self.scroll.offset();
                    self.measurement.set(Some(measurement));
                }
                let view = cx.weak_entity();
                window.defer(cx, move |window, app| {
                    let _ = view.update(app, |view, cx| {
                        view.notify_owner_toolbar_changed(before, cx);
                        let visible = view.owner_visible(window, cx);
                        let sidebar_moving = view.owner_sidebar_moving(cx);
                        let sequence = view.owner_project_sequence(cx);
                        view.start_frame(window, cx, visible, sidebar_moving, sequence);
                    });
                });
            }
        }
        self.render_count += 1;
        let palette = Palette::for_theme(cx);
        // Slow-changing workspace inputs are read from the owning Library;
        // everything high-churn (scroll, zoom, page/text arrivals) lives on
        // this entity and re-renders only it.
        let pdf_focus = self
            .owner
            .as_ref()
            .and_then(|owner| {
                owner
                    .read_with(cx, |library, _| {
                        library
                            .selection
                            .as_ref()
                            .map(|selection| selection.workspace_motion.pdf_focus.clone())
                    })
                    .ok()
            })
            .flatten();
        let sidebar_moving = self.sidebar_moving.get();
        let sync_input_ready = self.sync_input_ready.get();
        self.body(palette, sync_input_ready, sidebar_moving, pdf_focus, cx)
    }
}

// One page slot's paint inputs, supplied together by the viewport render
// loop; grouping them would not be reused anywhere else.
#[allow(clippy::too_many_arguments)]
fn render_page_slot(
    index: u32,
    slot: &PageSlot,
    left: f32,
    frame: Option<&CachedPage>,
    #[cfg(all(windows, feature = "portable-pdf"))] live_page: Option<&incremental::IncrementalPage>,
    links: &[PdfLink],
    preview: &PdfViewport,
    last_sync: Option<PdfPosition>,
    sync_ready: bool,
    palette: Palette,
    cx: &Context<PdfViewport>,
) -> impl IntoElement + ParentElement {
    #[cfg(all(windows, feature = "portable-pdf"))]
    let has_visual = frame.is_some() || live_page.is_some();
    #[cfg(not(all(windows, feature = "portable-pdf")))]
    let has_visual = frame.is_some();
    #[cfg(all(windows, feature = "portable-pdf"))]
    let is_current_visual = live_page.is_some_and(|p| p.generation == preview.generation)
        || frame.is_some_and(|p| p.generation == preview.generation)
        || !has_visual;
    #[cfg(not(all(windows, feature = "portable-pdf")))]
    let is_current_visual = frame.is_none_or(|page| page.generation == preview.generation);
    let interactive = preview.document.is_some()
        && preview
            .early_page
            .as_ref()
            .is_none_or(|early| early.raster.current != index)
        && is_current_visual;
    let page = index + 1;
    let point_width = slot.size.width;
    let point_height = slot.size.height;
    div()
        .id(("pdf-page", index as usize))
        .debug_selector(|| format!("pdf-page-{index}"))
        .absolute()
        .top(px(slot.top))
        .left(px(left))
        .w(px(slot.width))
        .h(px(slot.height))
        .bg(rgb(0xffffff))
        .shadow(vec![BoxShadow {
            inset: false,
            color: rgba(palette.shadow).into(),
            offset: point(px(0.), px(5.)),
            blur_radius: px(20.),
            spread_radius: px(0.),
        }])
        .when(
            !has_visual && !preview.failed_pages.contains_key(&index),
            |page| {
                page.child(
                    div()
                        .absolute()
                        .inset_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(rgb(0x555555))
                        .child("Rendering PDF"),
                )
            },
        )
        .children({
            #[cfg(all(windows, feature = "portable-pdf"))]
            let live_strips_el = live_page.map(|live_page| {
                let (w, scale_y) = if live_page.generation == preview.generation {
                    (live_page.width, 1.0_f32)
                } else {
                    (slot.width, slot.height / live_page.height.max(1.))
                };
                let strips = live_page.strips.clone();
                let pixel_width = live_page.pixel_width;
                let pixel_height = live_page.pixel_height;
                canvas(
                    |_, _, _| (),
                    move |bounds, (), window, _| {
                        incremental::paint_strips(
                            bounds,
                            &strips,
                            pixel_width,
                            pixel_height,
                            window,
                        );
                    },
                )
                .absolute()
                .top(px(0.))
                .left(px(0.))
                .w(px(w))
                .h(px(live_page.height * scale_y))
            });
            #[cfg(not(all(windows, feature = "portable-pdf")))]
            let live_strips_el: Option<gpui::Canvas<()>> = None;
            live_strips_el
        })
        .children({
            #[cfg(all(windows, feature = "portable-pdf"))]
            let show_frame = live_page.is_none();
            #[cfg(not(all(windows, feature = "portable-pdf")))]
            let show_frame = true;
            frame.filter(|_| show_frame).map(|frame| {
                let (width, height) = if frame.generation == preview.generation {
                    (frame.raster.width, frame.raster.height)
                } else {
                    (slot.width, slot.height)
                };
                img(frame.raster.image.clone()).w(px(width)).h(px(height))
            })
        })
        .children(selection::highlights(preview, index, slot))
        .when(interactive, |image| {
            let bounds = Rc::new(Cell::new(Bounds::<Pixels>::default()));
            let layout = bounds.clone();
            let selection_bounds = bounds.clone();
            image
                .tab_index(5)
                .child(
                    canvas(move |bounds, _, _| layout.set(bounds), |_, (), _, _| {})
                        .absolute()
                        .inset_0(),
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |preview, event: &MouseDownEvent, window, cx| {
                        let bounds = bounds.get();
                        if sync_ready
                            && event.click_count == 2
                            && bounds.size.width > px(0.)
                            && bounds.size.height > px(0.)
                        {
                            preview.clear_selection(cx);
                            let x = f64::from(
                                f32::from(event.position.x - bounds.origin.x)
                                    / f32::from(bounds.size.width),
                            );
                            let y = f64::from(
                                f32::from(event.position.y - bounds.origin.y)
                                    / f32::from(bounds.size.height),
                            );
                            // SyncTeX word lookup needs this page's text.
                            // On a cold page, defer the lookup until the
                            // extraction lands so the word hit stays
                            // precise instead of falling back to the
                            // bare page position.
                            let position = PdfPosition {
                                page,
                                x: x.clamp(0., 1.) * point_width,
                                y: y.clamp(0., 1.) * point_height,
                            };
                            if preview.text_pages.contains_key(&index) {
                                let word = preview
                                    .text_pages
                                    .get(&index)
                                    .and_then(|text| text.word_at(x as f32, y as f32));
                                // Reverse SyncTeX jumps the editor: a discrete
                                // cross-pane action that bridges to the Library.
                                if let Some(owner) = preview.owner.clone() {
                                    let _ = owner.update(cx, |library, cx| {
                                        library.reverse_pdf_at(position, word, window, cx);
                                    });
                                }
                            } else {
                                preview.defer_sync(index, position, x as f32, y as f32, window, cx);
                            }
                        } else {
                            preview.begin_selection(index, bounds, event, window, cx);
                        }
                    }),
                )
                .on_mouse_move(cx.listener(
                    move |preview, event: &gpui::MouseMoveEvent, window, cx| {
                        preview.move_selection(index, selection_bounds.get(), event, window, cx);
                    },
                ))
                .on_key_down(
                    cx.listener(move |preview, event: &KeyDownEvent, window, cx| {
                        if event.keystroke.key == "c" && event.keystroke.modifiers.secondary(cx) {
                            if preview.copy_selection(cx) {
                                cx.stop_propagation();
                            }
                        } else if event.keystroke.key == "escape" {
                            preview.clear_selection(cx);
                        } else if sync_ready
                            && (event.keystroke.key == "enter" || event.keystroke.key == "space")
                        {
                            let position = last_sync
                                .filter(|position| position.page == page)
                                .unwrap_or(PdfPosition {
                                    page,
                                    x: point_width / 2.,
                                    y: point_height / 2.,
                                });
                            if let Some(owner) = preview.owner.clone() {
                                let _ = owner.update(cx, |library, cx| {
                                    library.reverse_pdf_at(position, None, window, cx);
                                });
                            }
                            cx.stop_propagation();
                        }
                    }),
                )
                .children(
                    links
                        .iter()
                        .enumerate()
                        .map(|(index, link)| render_pdf_link(index, slot, link, palette, cx)),
                )
        })
        .test_support()
}

fn render_pdf_link(
    index: usize,
    slot: &PageSlot,
    link: &PdfLink,
    palette: Palette,
    cx: &Context<PdfViewport>,
) -> impl IntoElement {
    let label = match &link.target {
        LinkTarget::Page(_) => "Go to linked PDF location",
        LinkTarget::External(_) => "Open PDF link",
    };
    let target = link.target.clone();
    let key_target = target.clone();
    div()
        .id(("pdf-link", index))
        .debug_selector(|| format!("pdf-link-{index}"))
        .absolute()
        .left(px(link.left * slot.width))
        .top(px(link.top * slot.height))
        .w(px((link.right - link.left) * slot.width))
        .h(px((link.bottom - link.top) * slot.height))
        .tab_index(5)
        .cursor_pointer()
        .focus(move |style| style.border_1().border_color(rgb(palette.focus)))
        .tooltip(move |window, cx| Tooltip::new(label).build(window, cx))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(move |preview, _, window, cx| {
            preview.follow_link(&target, window, cx);
            cx.stop_propagation();
        }))
        .on_key_down(
            cx.listener(move |preview, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "enter" || event.keystroke.key == "space" {
                    preview.follow_link(&key_target, window, cx);
                    cx.stop_propagation();
                }
            }),
        )
}

#[cfg(windows)]
mod windows_pdf;
#[cfg(windows)]
use windows_pdf::{
    cache_generation, forget_cached_documents, raster_retained_pdf_at_generation,
    raster_retained_pdf_cancellable, raster_retained_pdf_uncancellable, read_cached_links,
    read_page_sizes_at_generation, read_retained_text,
};

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod portable_pdf;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use portable_pdf::{
    cache_generation, forget_cached_documents, raster_retained_pdf_at_generation,
    raster_retained_pdf_cancellable, raster_retained_pdf_uncancellable, read_document_metadata,
    read_retained_text,
};

/// Serializes every in-process test that submits jobs to the Windows
/// PDF worker (its cache generation, cached document, and — in
/// `windows_pdf` tests — open count are process-global, so parallel
/// `cargo test` runs would otherwise supersede each other's renders).
/// Nextest's process-per-test isolation makes this uncontended there.
/// Every test that renders through the worker takes this lock;
/// background executor threads submitting renders never do.
#[cfg(all(test, windows))]
pub(super) static PDF_WORKER_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(all(test, windows))]
pub(super) fn pdf_worker_test_lock() -> std::sync::MutexGuard<'static, ()> {
    PDF_WORKER_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Drop the active backend's cached PDF parse (project-close, tab-suspend,
/// and replace paths clear the backend worker caches).
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub(super) fn forget_cached_pdf() {
    forget_cached_documents();
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub(super) fn render_asset_page(bytes: Arc<Vec<u8>>, index: u32) -> io::Result<RasterizedPage> {
    raster_pdf_bytes(bytes, PageRequest::project_file(index))
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub(super) fn raster_pdf_bytes(
    bytes: Arc<Vec<u8>>,
    request: PageRequest,
) -> io::Result<RasterizedPage> {
    // Thumbnails and asset previews render uncancellably: a preview
    // forget (hide/replace/close) must not abort them.
    raster_retained_pdf_uncancellable(&RetainedPdf::Bytes(bytes), request)
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub(super) fn render_asset_page(_: Arc<Vec<u8>>, _: u32) -> io::Result<RasterizedPage> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Inline project PDF preview is unavailable on this platform.",
    ))
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub(super) fn raster_pdf_bytes(_: Arc<Vec<u8>>, _: PageRequest) -> io::Result<RasterizedPage> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "PDF thumbnails are unavailable on this platform.",
    ))
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn cache_generation() -> u64 {
    0
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn read_document_metadata(
    _: &RetainedPdf,
    _: u64,
) -> (io::Result<Vec<PageSize>>, Vec<Vec<PdfLink>>) {
    (
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Inline PDF rendering is unavailable on this platform.",
        )),
        Vec::new(),
    )
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn forget_cached_documents() {}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub(super) fn forget_cached_pdf() {
    forget_cached_documents();
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn raster_retained_pdf_at_generation(
    _: &RetainedPdf,
    _: PageRequest,
    _: u64,
) -> io::Result<RasterizedPage> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Inline PDF rendering is unavailable on this platform.",
    ))
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn raster_retained_pdf_cancellable(
    _: &RetainedPdf,
    _: PageRequest,
    _: u64,
    _: Arc<AtomicBool>,
) -> io::Result<RasterizedPage> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Inline PDF rendering is unavailable on this platform.",
    ))
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn read_retained_text(_: &RetainedPdf, _: u32, _: u64) -> io::Result<TextPage> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Inline PDF rendering is unavailable on this platform.",
    ))
}

#[cfg(all(test, feature = "ui-tests"))]
mod tests {
    use super::*;
    use crate::{asset_image, initialize_app};
    use gpui::{Entity, Modifiers, MouseMoveEvent, TestAppContext, VisualTestContext};
    use refract_native::{
        Project, create_project,
        tex::{BuildResult, disk_pdf_fixture},
    };
    use std::{fs, path::Path, sync::atomic::AtomicBool};

    #[test]
    fn live_compile_history_rolls_over_in_order() {
        let mut view = PdfViewport::default();
        for ms in 1..=40 {
            view.record_live_compile(std::time::Duration::from_millis(ms));
        }
        assert_eq!(view.live_sample_count(), 32);
        assert_eq!(view.live_compiles.front().unwrap().as_millis(), 9);
        assert_eq!(view.live_compiles.back().unwrap().as_millis(), 40);
    }

    fn two_page_pdf() -> Vec<u8> {
        let text = "BT /F1 12 Tf 30 390 Td (Retained text) Tj ET\n";
        let objects: [String; _] = [
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 450] /Resources << /Font << /F1 6 0 R >> >> /Contents 5 0 R /Annots [7 0 R] >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 450] /Resources << /Font << /F1 6 0 R >> >> /Contents 5 0 R >>".into(),
            format!("<< /Length {} >>\nstream\n{text}endstream", text.len()),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
            "<< /Type /Annot /Subtype /Link /Rect [100 315 200 375] /Dest [4 0 R /Fit] >>".into(),
        ];
        crate::pdf_test_fixture::document(&objects)
    }

    fn compile_then_fail(
        projects: &Path,
        project: &Project,
        _: &AtomicBool,
        _: bool,
    ) -> io::Result<BuildResult> {
        let folder = projects.join(&project.id);
        let pdf = folder.join(".refract-build/main.pdf");
        let broken = fs::read_to_string(folder.join("main.tex"))?.contains("Broken build");
        if broken {
            fs::remove_file(&pdf)?;
        } else {
            fs::create_dir_all(pdf.parent().unwrap())?;
            fs::write(&pdf, two_page_pdf())?;
        }
        Ok(BuildResult {
            cached: false,
            arguments: Vec::new(),
            exit_code: Some(if broken { 1 } else { 0 }),
            log: if broken {
                "./sections/abstract.tex:2: Undefined control sequence.\nl.2"
            } else {
                "Fixture build output"
            }
            .into(),
            pdf: (!broken).then_some(pdf),
            cancelled: false,
        })
    }

    fn click(cx: &mut VisualTestContext, id: &'static str) {
        cx.refresh().unwrap();
        let bounds = cx.debug_bounds(id).expect(id);
        cx.simulate_click(bounds.center(), Modifiers::none());
        cx.run_until_parked();
    }

    #[gpui::test]
    fn sidebar_slide_resizes_the_pdf_using_its_cached_bitmap(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = pdf_worker_test_lock();
        use crate::workspace_motion::LAYOUT_DURATION;

        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Animated preview").unwrap();
        cx.update(initialize_app);
        let (library, cx) = crate::test_support::mount_library(cx, projects);
        cx.simulate_resize(size(px(1440.), px(900.)));
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.test_compiler = Some(compile_then_fail);
                view.open_project(project, window, cx);
            });
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.run_until_parked();
        let snapshot = |_: &mut Window, app: &mut gpui::App| {
            let selection = library.read(app).selection.as_ref().unwrap();
            let preview = selection.build.preview.read(app);
            (
                preview.layout.pages[0].width,
                preview.frames[&0].raster.image.clone(),
            )
        };
        let divider_x =
            |cx: &mut VisualTestContext| cx.debug_bounds("workspace-resize").unwrap().origin.x;
        let (initial_width, initial_bitmap) = cx.update(snapshot);
        let initial_divider = divider_x(cx);

        click(cx, "collapse-sidebar");
        cx.refresh().unwrap();
        let (start_width, _) = cx.update(snapshot);
        assert_eq!(start_width, initial_width);
        assert_eq!(divider_x(cx), initial_divider);

        cx.executor().advance_clock(LAYOUT_DURATION / 2);
        cx.update(|window, app| window.simulate_next_frame(app));
        cx.refresh().unwrap();
        cx.run_until_parked();
        let (middle_width, middle_bitmap) = cx.update(snapshot);
        assert!(middle_width > initial_width);
        let middle_divider = divider_x(cx);
        assert!(middle_divider < initial_divider);
        assert!(Arc::ptr_eq(&middle_bitmap, &initial_bitmap));

        cx.executor().advance_clock(LAYOUT_DURATION);
        cx.update(|window, app| window.simulate_next_frame(app));
        cx.refresh().unwrap();
        cx.run_until_parked();
        let (final_width, final_bitmap) = cx.update(snapshot);
        assert!(final_width > middle_width);
        assert!(divider_x(cx) < middle_divider);
        assert!(!Arc::ptr_eq(&final_bitmap, &initial_bitmap));
    }

    #[gpui::test]
    fn failed_recompile_keeps_the_previous_pdf_interactive(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Retained preview").unwrap();
        let folder = projects.join(&project.id);
        let output = folder.join(".refract-build/main.pdf");
        fs::create_dir(folder.join("sections")).unwrap();
        fs::write(
            folder.join("sections/abstract.tex"),
            "Introduction\nBroken line\n",
        )
        .unwrap();
        cx.update(initialize_app);
        let (library, cx) = crate::test_support::mount_library(cx, projects);
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.test_compiler = Some(compile_then_fail);
                view.open_project(project, window, cx);
            });
        });
        cx.run_until_parked();
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                assert!(view.selection.as_ref().unwrap().build.pdf().is_some());
                // Exercise the disk-backed path with a fixture small enough for UI tests.
                // Clear the committed document first: loading identical bytes
                // would otherwise keep it instead of switching variants.
                let preview = view.selection.as_mut().unwrap().build.preview.clone();
                preview.update(cx, |preview, _| preview.document = None);
                view.load_built_pdf(disk_pdf_fixture(&two_page_pdf()), window, cx);
            });
        });
        cx.run_until_parked();
        cx.update(|window, app| {
            let view = library.read(app);
            assert!(matches!(
                view.selection
                    .as_ref()
                    .unwrap()
                    .build
                    .preview
                    .read(app)
                    .document
                    .as_deref(),
                Some(RetainedPdf::File(_))
            ));
            view.active_editor()
                .unwrap()
                .update(app, |input, cx| input.focus(window, cx));
        });
        cx.simulate_input("Broken build");
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(500));
        cx.run_until_parked();
        assert!(!output.exists());
        cx.update(|_, app| {
            let build = &library.read(app).selection.as_ref().unwrap().build;
            assert!(build.pdf().is_none());
            assert_eq!(build.preview.read(app).layout.pages.len(), 2);
            assert_eq!(
                build.preview.read(app).links[0][0].target,
                LinkTarget::Page(1)
            );
        });

        click(cx, "pdf-next");
        let (first, last) = cx.update(|_, app| {
            let pane = library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .build
                .preview
                .read(app);
            assert_eq!(pane.page, 1);
            assert!(pane.frames.contains_key(&1));
            let text = pane.text_pages.get(&1).unwrap();
            assert_eq!(text.text(0..text.len()), "Retained text");
            let first = text.bounds(0..1).next().unwrap();
            let last = text.bounds(text.len() - 1..text.len()).next().unwrap();
            (first, last)
        });
        let page = cx.debug_bounds("pdf-page-1").unwrap();
        let glyph = |x: f32, y: f32| page.origin + point(page.size.width * x, page.size.height * y);
        let start = glyph(
            first.left * 0.75 + first.right * 0.25,
            (first.top + first.bottom) * 0.5,
        );
        let end = glyph(
            last.left * 0.25 + last.right * 0.75,
            (last.top + last.bottom) * 0.5,
        );
        cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(end, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::none());
        cx.simulate_keystrokes(if cfg!(target_os = "macos") {
            "cmd-c"
        } else {
            "ctrl-c"
        });
        cx.update(|_, app| {
            assert_eq!(
                app.read_from_clipboard()
                    .and_then(|item| item.text())
                    .as_deref(),
                Some("Retained text")
            );
        });
        click(cx, "pdf-zoom-in");
        cx.update(|_, app| {
            let pane = library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .build
                .preview
                .read(app);
            assert_eq!(pane.zoom.percentage(), 125);
            assert!(!pane.frames.is_empty());
        });
        click(cx, "pdf-prev");
        click(cx, "pdf-link-0");
        cx.update(|_, app| {
            let pane = library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .build
                .preview
                .read(app);
            assert_eq!(pane.page, 1);
        });

        click(cx, "preview-error-log");
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("preview-error-output").is_some());
        click(cx, "preview-error-log");
        click(cx, "preview-error-source");
        cx.update(|window, app| {
            let view = library.read(app);
            let selection = view.selection.as_ref().unwrap();
            assert_eq!(selection.file.as_deref(), Some("sections/abstract.tex"));
            let editor = view.active_editor().unwrap();
            assert_eq!(
                crate::editor_find_view::selected_bytes(&editor, window, app),
                "Introduction\n".len().."Introduction\nBroken line".len()
            );
        });
    }

    #[gpui::test]
    fn cold_double_click_and_drag_attach_when_text_lands(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Cold text preview").unwrap();
        cx.update(initialize_app);
        let (library, cx) = crate::test_support::mount_library(cx, projects);
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.test_compiler = Some(compile_then_fail);
                view.open_project(project, window, cx);
            });
        });
        cx.run_until_parked();
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                // Exercise the disk-backed path with a fixture small enough for UI tests.
                let preview = view.selection.as_mut().unwrap().build.preview.clone();
                preview.update(cx, |preview, _| preview.document = None);
                view.load_built_pdf(disk_pdf_fixture(&two_page_pdf()), window, cx);
            });
        });
        cx.run_until_parked();

        click(cx, "pdf-next");
        let (first, last) = cx.update(|_, app| {
            let pane = library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .build
                .preview
                .read(app);
            assert_eq!(pane.page, 1);
            let text = pane.text_pages.get(&1).unwrap();
            assert_eq!(text.text(0..text.len()), "Retained text");
            let first = text.bounds(0..1).next().unwrap();
            let last = text.bounds(text.len() - 1..text.len()).next().unwrap();
            (first, last)
        });
        // Make the page cold again: with lazy extraction its text is
        // not there until an interaction or the background warm pass
        // requests it.
        let make_cold = |cx: &mut VisualTestContext| {
            let library = library.clone();
            cx.update(|_, app| {
                library.update(app, |view, cx| {
                    let preview = view.selection.as_mut().unwrap().build.preview.clone();
                    preview.update(cx, |preview, _| {
                        preview.text_pages.remove(&1);
                        preview.text_requests.clear();
                        preview.pending_drag = None;
                        preview.pending_sync = None;
                        preview.text_selection = None;
                    });
                });
            });
        };

        // Cold double-click: the reverse lookup defers until the text
        // lands, then fires (here into the fixture's missing SyncTeX
        // data, which surfaces as a sync error rather than a silent
        // bare-position jump). Simulated events pump the executor (and
        // always report click_count 1), so drive the handler's cold
        // branch directly: `defer_sync` is what a double-click on
        // a text-less page calls.
        let center_x = (first.left + first.right) / 2.;
        let center_y = (first.top + first.bottom) / 2.;
        let (page_w, page_h) = cx.update(|_, app| {
            let size = library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .build
                .preview
                .read(app)
                .sizes[1];
            (size.width, size.height)
        });
        make_cold(cx);
        // App-level update: defer_sync reads owner state, which is
        // locked while a Library update is in flight.
        cx.update(|window, app| {
            let preview = library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .build
                .preview
                .clone();
            preview.update(app, |preview, cx| {
                preview.defer_sync(
                    1,
                    PdfPosition {
                        page: 2,
                        x: f64::from(center_x) * page_w,
                        y: f64::from(center_y) * page_h,
                    },
                    center_x,
                    center_y,
                    window,
                    cx,
                );
            });
        });
        cx.update(|_, app| {
            let pane = library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .build
                .preview
                .read(app);
            assert!(
                pane.pending_sync.is_some(),
                "cold double-click should defer until text lands"
            );
        });
        cx.run_until_parked();
        cx.update(|_, app| {
            let view = library.read(app);
            let build = &view.selection.as_ref().unwrap().build;
            let preview = build.preview.read(app);
            assert!(preview.pending_sync.is_none());
            assert!(preview.text_pages.contains_key(&1));
            assert!(
                build.sync_error.is_some(),
                "deferred reverse SyncTeX should fire once text lands"
            );
        });

        // Cold drag: pointer-down/move record a pending drag; the
        // selection attaches when the text lands, mouse still down.
        // Drive the pointer-down directly (simulated events pump the
        // executor, which would land the text before we can observe
        // the pending state).
        // Recompute the glyph points from the current slot bounds: the
        // layout may have shifted since they were first measured.
        let page_bounds = cx.debug_bounds("pdf-page-1").unwrap();
        let start = page_bounds.origin
            + point(
                page_bounds.size.width * (first.left * 0.75 + first.right * 0.25),
                page_bounds.size.height * ((first.top + first.bottom) * 0.5),
            );
        let end = page_bounds.origin
            + point(
                page_bounds.size.width * (last.left * 0.25 + last.right * 0.75),
                page_bounds.size.height * ((last.top + last.bottom) * 0.5),
            );
        // A warm click focuses the page slot so the copy keystroke
        // below reaches its handler (the direct pointer-down bypasses
        // gpui's focus-on-click).
        cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(start, MouseButton::Left, Modifiers::none());
        make_cold(cx);
        cx.update(|window, app| {
            let preview = library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .build
                .preview
                .clone();
            preview.update(app, |preview, cx| {
                preview.begin_selection(
                    1,
                    page_bounds,
                    &MouseDownEvent {
                        button: MouseButton::Left,
                        position: start,
                        modifiers: Modifiers::none(),
                        click_count: 1,
                        first_mouse: false,
                    },
                    window,
                    cx,
                );
            });
        });
        cx.update(|_, app| {
            let pane = library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .build
                .preview
                .read(app);
            assert!(
                pane.pending_drag.is_some(),
                "cold pointer-down should record a pending drag"
            );
            assert!(pane.text_selection.is_none());
        });
        cx.simulate_mouse_move(end, MouseButton::Left, Modifiers::none());
        cx.run_until_parked();
        cx.update(|_, app| {
            let pane = library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .build
                .preview
                .read(app);
            assert!(pane.pending_drag.is_none());
            assert!(
                pane.text_selection.is_some(),
                "pending drag should attach when text lands"
            );
        });
        cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::none());
        cx.simulate_keystrokes(if cfg!(target_os = "macos") {
            "cmd-c"
        } else {
            "ctrl-c"
        });
        cx.update(|_, app| {
            assert_eq!(
                app.read_from_clipboard()
                    .and_then(|item| item.text())
                    .as_deref(),
                Some("Retained text")
            );
        });
    }

    /// Open a project with the two-page fixture PDF and return the
    /// mounted library with its test context. The caller owns the
    /// temporary profile for the lifetime of the test.
    fn open_two_page_preview<'a>(
        cx: &'a mut TestAppContext,
        name: &str,
    ) -> (
        Entity<Library>,
        &'a mut VisualTestContext,
        tempfile::TempDir,
    ) {
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, name).unwrap();
        cx.update(initialize_app);
        let (library, cx) = crate::test_support::mount_library(cx, projects);
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.test_compiler = Some(compile_then_fail);
                view.open_project(project, window, cx);
            });
        });
        cx.run_until_parked();
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                // Exercise the disk-backed path with a fixture small enough for UI tests.
                let preview = view.selection.as_mut().unwrap().build.preview.clone();
                preview.update(cx, |preview, _| preview.document = None);
                view.load_built_pdf(disk_pdf_fixture(&two_page_pdf()), window, cx);
            });
        });
        cx.run_until_parked();
        (library, cx, profile)
    }

    fn preview_of(app: &App, library: &Entity<Library>) -> Entity<PdfViewport> {
        library
            .read(app)
            .selection
            .as_ref()
            .unwrap()
            .build
            .preview
            .clone()
    }

    /// The pointer state of the preview in one read: a pending drag and
    /// the attached text selection.
    fn selection_state(
        app: &App,
        library: &Entity<Library>,
    ) -> (Option<PendingDrag>, Option<TextSelection>) {
        let preview = preview_of(app, library);
        let pane = preview.read(app);
        (pane.pending_drag, pane.text_selection)
    }

    #[gpui::test]
    fn live_frames_keep_the_latest_waiting_pdf(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = pdf_worker_test_lock();
        let (library, cx, _profile) = open_two_page_preview(cx, "Live revisions");
        let preview = cx.update(|_, app| preview_of(app, &library));
        let revision = |n: u8| {
            let mut bytes = two_page_pdf();
            bytes.extend_from_slice(&[b'\n', b'%', n, b'\n']);
            RetainedPdf::Bytes(Arc::new(bytes))
        };
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.load_live_pdf(revision(b'1'), window, cx);
                let first = preview.read(cx).document_generation;
                view.load_live_pdf(revision(b'2'), window, cx);
                view.load_live_pdf(revision(b'3'), window, cx);
                assert_eq!(preview.read(cx).document_generation, first);
                assert!(preview.read(cx).queued_live.is_some());
            });
        });
        cx.run_until_parked();
        cx.update(|_, app| {
            let pane = preview.read(app);
            assert!(pane.queued_live.is_none());
            assert!(
                pane.document
                    .as_ref()
                    .unwrap()
                    .same_content(&revision(b'3'))
            );
        });
    }

    #[gpui::test]
    fn shift_click_on_cold_page_resolves_after_early_release(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = pdf_worker_test_lock();
        let (library, cx, _profile) = open_two_page_preview(cx, "Cold shift click");
        click(cx, "pdf-next");
        let preview = cx.update(|_, app| preview_of(app, &library));
        let (first, last) = cx.update(|_, app| {
            let pane = preview.read(app);
            assert_eq!(pane.page, 1);
            let text = pane.text_pages.get(&1).unwrap();
            assert_eq!(text.text(0..text.len()), "Retained text");
            let first = text.bounds(0..1).next().unwrap();
            let last = text.bounds(text.len() - 1..text.len()).next().unwrap();
            (first, last)
        });
        let page = cx.debug_bounds("pdf-page-1").unwrap();
        let glyph = |x: f32, y: f32| page.origin + point(page.size.width * x, page.size.height * y);
        let anchor = glyph(
            first.left * 0.75 + first.right * 0.25,
            (first.top + first.bottom) * 0.5,
        );
        let extend = glyph(
            last.left * 0.25 + last.right * 0.75,
            (last.top + last.bottom) * 0.5,
        );
        // A warm click leaves a collapsed selection whose anchor the
        // Shift+Click extends from.
        cx.simulate_mouse_down(anchor, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_up(anchor, MouseButton::Left, Modifiers::none());
        // Make the page cold again, keeping that selection: lazy
        // extraction has not caught up with the Shift+Click.
        cx.update(|_, app| {
            preview.update(app, |preview, _| {
                preview.text_pages.remove(&1);
                preview.text_requests.clear();
                preview.pending_drag = None;
                preview.pending_sync = None;
            });
        });
        cx.update(|window, app| {
            preview.update(app, |preview, cx| {
                preview.begin_selection(
                    1,
                    page,
                    &MouseDownEvent {
                        button: MouseButton::Left,
                        position: extend,
                        modifiers: Modifiers::shift(),
                        click_count: 1,
                        first_mouse: false,
                    },
                    window,
                    cx,
                );
            });
        });
        let (pending, selected) = cx.update(|_, app| selection_state(app, &library));
        assert!(pending.is_some());
        assert!(selected.is_none());
        // Pointer-up before the text arrives: the Shift+Click keeps its
        // pending drag instead of discarding the extension.
        cx.update(|_, app| preview.update(app, |preview, cx| preview.finish_selection(cx)));
        let (pending, _) = cx.update(|_, app| selection_state(app, &library));
        assert!(
            pending.is_some(),
            "a released Shift+Click should survive until its text lands"
        );
        cx.run_until_parked();
        let (pending, selected) = cx.update(|_, app| selection_state(app, &library));
        assert!(pending.is_none());
        let selected = selected.expect("Shift+Click should attach");
        assert!(
            !selected.dragging(),
            "a released Shift+Click must not come back dragging"
        );
        let copied =
            cx.update(|_, app| preview.update(app, |preview, cx| preview.copy_selection(cx)));
        assert!(copied);
        cx.update(|_, app| {
            assert_eq!(
                app.read_from_clipboard()
                    .and_then(|item| item.text())
                    .as_deref(),
                Some("Retained text")
            );
        });
    }

    #[gpui::test]
    fn cold_drag_onto_adjacent_page_requests_and_extends(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = pdf_worker_test_lock();
        let (library, cx, _profile) = open_two_page_preview(cx, "Cold cross-page drag");
        click(cx, "pdf-next");
        let preview = cx.update(|_, app| preview_of(app, &library));
        let first = cx.update(|_, app| {
            let pane = preview.read(app);
            assert_eq!(pane.page, 1);
            let text = pane.text_pages.get(&1).unwrap();
            text.bounds(0..1).next().unwrap()
        });
        let page = cx.debug_bounds("pdf-page-1").unwrap();
        let start = page.origin
            + point(
                page.size.width * (first.left * 0.75 + first.right * 0.25),
                page.size.height * ((first.top + first.bottom) * 0.5),
            );
        // Both pages cold again: the drag has to request the adjacent
        // page's text lazily.
        cx.update(|_, app| {
            preview.update(app, |preview, _| {
                preview.text_pages.clear();
                preview.text_requests.clear();
                preview.pending_drag = None;
                preview.pending_sync = None;
                preview.text_selection = None;
            });
        });
        cx.update(|window, app| {
            preview.update(app, |preview, cx| {
                preview.begin_selection(
                    1,
                    page,
                    &MouseDownEvent {
                        button: MouseButton::Left,
                        position: start,
                        modifiers: Modifiers::none(),
                        click_count: 1,
                        first_mouse: false,
                    },
                    window,
                    cx,
                );
            });
        });
        let (pending, _) = cx.update(|_, app| selection_state(app, &library));
        assert!(pending.is_some());
        // Drag onto the adjacent page while the first page's text is
        // still pending. Synthetic bounds: the page may be scrolled out
        // of view, and only the normalized position matters here.
        let adjacent = Bounds::new(point(px(0.), px(0.)), size(px(300.), px(450.)));
        let position = point(px(150.), px(225.));
        cx.update(|window, app| {
            preview.update(app, |preview, cx| {
                preview.move_selection(
                    0,
                    adjacent,
                    &MouseMoveEvent {
                        position,
                        pressed_button: Some(MouseButton::Left),
                        modifiers: Modifiers::none(),
                    },
                    window,
                    cx,
                );
            });
        });
        cx.update(|_, app| {
            let (pending, _) = selection_state(app, &library);
            let pending = pending.expect("drag should stay pending");
            assert_eq!(pending.current_page, 0);
            let pane = preview.read(app);
            assert!(
                pane.text_requests.contains(&0) || pane.text_tasks.contains_key(&0),
                "the adjacent page's text should be requested"
            );
        });
        cx.run_until_parked();
        let (pending, selected) = cx.update(|_, app| selection_state(app, &library));
        assert!(pending.is_none());
        let selected = selected.expect("cross-page drag should attach");
        assert!(selected.contains_page(0));
        assert!(selected.dragging());
        cx.update(|_, app| {
            assert!(preview.read(app).text_pages.contains_key(&0));
            preview.update(app, |preview, cx| preview.finish_selection(cx));
        });
    }

    /// A drag that starts on a cold page and crosses onto another cold
    /// page only after the first page's text landed must still extend the
    /// end when the second page's text arrives, with no further pointer
    /// movement.
    #[gpui::test]
    fn cold_drag_crosses_after_origin_text_lands(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = pdf_worker_test_lock();
        let (library, cx, _profile) = open_two_page_preview(cx, "Cold drag after attach");
        click(cx, "pdf-next");
        let preview = cx.update(|_, app| preview_of(app, &library));
        let first = cx.update(|_, app| {
            let text = preview.read(app).text_pages.get(&1).unwrap();
            text.bounds(0..1).next().unwrap()
        });
        let page = cx.debug_bounds("pdf-page-1").unwrap();
        let start = page.origin
            + point(
                page.size.width * (first.left * 0.75 + first.right * 0.25),
                page.size.height * ((first.top + first.bottom) * 0.5),
            );
        cx.update(|_, app| {
            preview.update(app, |preview, _| {
                preview.text_pages.clear();
                preview.text_requests.clear();
                preview.pending_drag = None;
                preview.pending_sync = None;
                preview.text_selection = None;
            });
        });
        cx.update(|window, app| {
            preview.update(app, |preview, cx| {
                preview.begin_selection(
                    1,
                    page,
                    &MouseDownEvent {
                        button: MouseButton::Left,
                        position: start,
                        modifiers: Modifiers::none(),
                        click_count: 1,
                        first_mouse: false,
                    },
                    window,
                    cx,
                );
            });
        });
        // The origin page's text lands before the pointer crosses.
        cx.run_until_parked();
        let (pending, selected) = cx.update(|_, app| selection_state(app, &library));
        assert!(pending.is_none());
        assert!(selected.is_some());
        // Extend the selection within the origin page first, so the
        // fallback is observable: crossing onto a cold page must collapse
        // the end back to the anchor until that page's text lands.
        let last = cx.update(|_, app| {
            let text = preview.read(app).text_pages.get(&1).unwrap();
            text.bounds(text.len() - 1..text.len()).next().unwrap()
        });
        let extended = page.origin
            + point(
                page.size.width * (last.left * 0.25 + last.right * 0.75),
                page.size.height * ((last.top + last.bottom) * 0.5),
            );
        cx.update(|window, app| {
            preview.update(app, |preview, cx| {
                preview.move_selection(
                    1,
                    page,
                    &MouseMoveEvent {
                        position: extended,
                        pressed_button: Some(MouseButton::Left),
                        modifiers: Modifiers::none(),
                    },
                    window,
                    cx,
                );
            });
        });
        let (_, selected) = cx.update(|_, app| selection_state(app, &library));
        assert!(
            selected.is_some_and(|selected| !selected.collapsed()),
            "the in-page move should extend the selection"
        );
        // Keep the adjacent page cold while crossing, then stop moving.
        cx.update(|_, app| {
            preview.update(app, |preview, _| {
                preview.text_pages.remove(&0);
                preview.text_requests.clear();
            });
        });
        let adjacent = Bounds::new(point(px(0.), px(0.)), size(px(300.), px(450.)));
        let position = point(px(150.), px(225.));
        cx.update(|window, app| {
            preview.update(app, |preview, cx| {
                preview.move_selection(
                    0,
                    adjacent,
                    &MouseMoveEvent {
                        position,
                        pressed_button: Some(MouseButton::Left),
                        modifiers: Modifiers::none(),
                    },
                    window,
                    cx,
                );
            });
        });
        let (pending, selected) = cx.update(|_, app| selection_state(app, &library));
        assert!(pending.is_some());
        assert!(
            selected.is_some_and(|selected| selected.collapsed()),
            "the end should fall back to the anchor until the adjacent page's text lands"
        );
        cx.run_until_parked();
        let (pending, selected) = cx.update(|_, app| selection_state(app, &library));
        assert!(pending.is_none());
        let selected = selected.expect("drag should attach");
        assert!(
            selected.contains_page(0),
            "the end should extend when the adjacent page's text lands"
        );
        cx.update(|_, app| preview.update(app, |preview, cx| preview.finish_selection(cx)));
    }

    #[gpui::test]
    fn interrupted_render_is_dropped_without_recording_a_failure(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let cx = cx.add_empty_window();
        cx.update(|window, _| {
            let mut view = PdfViewport {
                viewport: size(px(320. + 2. * INSET), px(100.)),
                ..PdfViewport::default()
            };
            let size = PageSize {
                width: 320.,
                height: 480.,
            };
            view.set_document(Ok(vec![size; 2]), window);
            // A render cancelled by a cache forget arrives as
            // Interrupted at the still-current generation (hide/replace
            // forget without bumping it): it must not wedge the page
            // into failed_pages, so the scheduler can requeue it.
            view.accept_page(
                view.request(0, 1.),
                Err(io::Error::new(io::ErrorKind::Interrupted, "superseded")),
                window,
            );
            assert!(view.failed_pages.is_empty());
            assert_eq!(view.next_page_to_render(), Some(0));
            // Ordinary failures still record and occupy the page.
            view.accept_page(
                view.request(0, 1.),
                Err(io::Error::other("render failed")),
                window,
            );
            assert_eq!(view.failed_pages.len(), 1);
            assert_eq!(view.next_page_to_render(), Some(1));
        });
    }

    #[gpui::test]
    fn revision_only_promotes_verified_or_fresh_frames(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        cx.update(|window, _| {
            let mut view = PdfViewport {
                viewport: size(px(368.), px(100.)),
                ..PdfViewport::default()
            };
            let sizes = vec![
                PageSize {
                    width: 320.,
                    height: 480.
                };
                4
            ];
            view.set_document(Ok(sizes.clone()), window);
            let frame = |current| RasterizedPage {
                current,
                count: 4,
                width: 320.,
                height: 480.,
                image: asset_image::frame_image(image::RgbaImage::new(32, 48)),
            };
            for index in 0..3 {
                view.accept_page(view.request(index, 1.), Ok(frame(index)), window);
            }
            let fresh = frame(0);
            let image = fresh.image.clone();
            view.early_page = Some(CachedPage {
                generation: view.generation,
                raster: fresh,
            });
            view.commit_document(
                Ok(sizes.clone()),
                view.generation,
                &BTreeSet::from([1]),
                window,
            );
            assert!(Arc::ptr_eq(&view.frames[&0].raster.image, &image));
            assert_eq!(view.next_page_to_render(), Some(2));
            let mut changed = sizes;
            changed[0].width += 1.;
            view.commit_document(
                Ok(changed),
                view.generation,
                &BTreeSet::from([0, 1, 2]),
                window,
            );
            assert!(!view.has_current_frame(0));
            assert!(view.has_current_frame(1));
            assert!(!view.has_current_frame(2));
        });
    }

    #[gpui::test]
    fn page_navigation_centers_source_jumps_and_releases_offscreen_bitmaps(
        cx: &mut TestAppContext,
    ) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let cx = cx.add_empty_window();
        cx.update(|window, _| {
            let mut view = PdfViewport {
                viewport: size(px(320. + 2. * INSET), px(100.)),
                ..PdfViewport::default()
            };
            let size = PageSize {
                width: 320.,
                height: 480.,
            };
            view.set_document(Ok(vec![size; 20]), window);
            let frame = || RasterizedPage {
                current: 0,
                count: 20,
                width: 320.,
                height: 480.,
                image: asset_image::frame_image(image::RgbaImage::new(32, 48)),
            };
            view.accept_page(view.request(0, 1.), Ok(frame()), window);
            assert_eq!(view.visible, 0..1);
            let initial = view.frames[&0].raster.image.clone();
            assert_eq!(view.next_page_to_render(), Some(1));

            view.resize_pages(Zoom::Percentage(125), window);
            assert!(Arc::ptr_eq(&initial, &view.frames[&0].raster.image));
            assert_eq!(view.next_page_to_render(), Some(0));
            view.accept_page(view.request(0, 1.), Ok(frame()), window);
            assert!(!Arc::ptr_eq(&initial, &view.frames[&0].raster.image));
            assert_eq!(view.next_page_to_render(), Some(1));

            view.accept_page(
                view.request(1, 1.),
                Ok(RasterizedPage {
                    current: 1,
                    ..frame()
                }),
                window,
            );
            let budget = view.pixel_budget();
            let prefetched = view.frames[&1].raster.image.clone();
            view.go_to_page(1, window);
            assert!(view.visible.contains(&1));
            assert!(Arc::ptr_eq(&prefetched, &view.frames[&1].raster.image));
            assert!(view.frames.contains_key(&0));

            view.go_to_page(10, window);
            assert_eq!(view.visible, 9..11);
            assert_eq!(view.pixel_budget(), budget);
            assert_eq!(view.page, 10);
            assert!(view.frames.is_empty());
            assert_eq!(view.next_page_to_render(), Some(10));

            view.jump_to(PdfPosition {
                page: 8,
                x: 120.,
                y: 240.,
            });
            view.apply_sync_jump(window);
            assert_eq!(view.visible, 7..8);
            view.resize_pages(Zoom::Percentage(150), window);
            let center_in_page = 50. - f32::from(view.scroll.offset().y) - view.layout.pages[7].top;
            assert!((center_in_page - 360.).abs() < 0.01);
            assert_eq!(view.visible, 7..8);
        });
    }

    #[test]
    fn current_page_image_prefers_the_current_page_then_page_zero() {
        let frame = |page: u32| CachedPage {
            generation: 0,
            raster: RasterizedPage {
                current: page,
                count: 3,
                width: 1.,
                height: 1.,
                image: asset_image::frame_image(image::RgbaImage::new(2, 2)),
            },
        };
        let mut view = PdfViewport::default();
        assert!(view.current_page_image().is_none());

        // Only a later page is cached: not a preview of this document's
        // first page, so the caller falls back to its own thumbnail.
        view.frames.insert(2, frame(2));
        assert!(view.current_page_image().is_none());

        // Once the current page (0) is cached, it is returned.
        let first = frame(0);
        let first_image = first.raster.image.clone();
        view.frames.insert(0, first);
        assert!(Arc::ptr_eq(
            &view.current_page_image().unwrap(),
            &first_image
        ));

        // Away from page 0 with page 0 uncached, a cached middle page
        // is still not a first-page preview.
        view.page = 5;
        view.frames.remove(&0);
        assert!(view.current_page_image().is_none());

        // With page 0 cached again, it is the fallback from page 5.
        view.frames.insert(0, frame(0));
        let first_image = view.frames[&0].raster.image.clone();
        assert!(Arc::ptr_eq(
            &view.current_page_image().unwrap(),
            &first_image
        ));
    }

    #[test]
    fn page_completion_requires_the_current_document_generation() {
        let view = PdfViewport {
            generation: 3,
            document_generation: 5,
            ..Default::default()
        };
        assert!(view.page_completion_is_current(3, 5, true, false));
        // A render for the previous layout generation is stale.
        assert!(!view.page_completion_is_current(2, 5, true, false));
        // A render dispatched before a new compile superseded the
        // document must not land in the old layout's cache, even at the
        // same layout generation: the pending revision replaces it.
        assert!(!view.page_completion_is_current(3, 4, true, false));
        assert!(!view.page_completion_is_current(3, 5, false, false));
        assert!(!view.page_completion_is_current(3, 5, true, true));
    }

    #[cfg(windows)]
    #[test]
    fn links_load_is_current_only_for_the_latest_load() {
        let view = PdfViewport {
            links_load_id: 2,
            committed_document_generation: 7,
            ..Default::default()
        };
        assert!(view.links_load_is_current(2, 7, 4, 4));
        // An older load finishing after a newer commit started is stale:
        // it must neither clear the newer task nor overwrite its links.
        assert!(!view.links_load_is_current(1, 7, 4, 4));
        // The committed document moved on.
        assert!(!view.links_load_is_current(2, 6, 4, 4));
        // The project was reopened under a new sequence.
        assert!(!view.links_load_is_current(2, 7, 4, 5));
    }

    #[cfg(all(windows, feature = "portable-pdf"))]
    #[gpui::test]
    fn commit_incremental_document_clears_stale_links(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        cx.update(|window, _| {
            let mut view = PdfViewport {
                viewport: size(px(320. + 2. * INSET), px(480.)),
                links: vec![vec![PdfLink {
                    left: 0.0,
                    top: 0.0,
                    right: 10.0,
                    bottom: 10.0,
                    target: LinkTarget::Page(0),
                }]],
                links_load_id: 3,
                ..PdfViewport::default()
            };
            let pdf = Arc::new(crate::pdf_test_fixture::document(&[
                "<< /Type /Catalog /Pages 2 0 R >>",
                "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 450] /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>",
                "<< /Length 42 >>\nstream\nBT /F1 12 Tf 1 0 0 1 30 390 Tm (Hi) Tj ET\nendstream",
                "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
            ]));
            let inc = incremental::update_live_document(
                Arc::new(RetainedPdf::Bytes(pdf)),
                incremental::LiveSnapshot {
                    page_index: 0,
                    request: view.request(0, 1.),
                    previous: None,
                },
                1,
            )
            .unwrap()
            .unwrap();
            assert!(view.commit_incremental_document(inc, window));
            assert!(view.links.is_empty());
            assert_eq!(view.links_load_id, 4);
            assert!(view.live_strips.contains_key(&0));
        });
    }

    #[gpui::test]
    fn suspend_clears_failed_pages_so_activation_retries_them(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = pdf_worker_test_lock();
        let cx = cx.add_empty_window();
        cx.update(|window, _| {
            let mut view = PdfViewport {
                viewport: size(px(320. + 2. * INSET), px(100.)),
                ..PdfViewport::default()
            };
            let size = PageSize {
                width: 320.,
                height: 480.,
            };
            view.set_document(Ok(vec![size; 2]), window);
            view.accept_page(
                view.request(0, 1.),
                Err(io::Error::other("render failed")),
                window,
            );
            assert!(view.failed_pages.contains_key(&0));
            assert_eq!(view.next_page_to_render(), Some(1));

            // Suspension releases the bitmaps; a recorded failure must
            // not outlive them, or the page would never render again
            // after the tab is reactivated.
            view.suspend(window);
            assert!(view.failed_pages.is_empty());
            assert_eq!(view.next_page_to_render(), Some(0));
        });
    }

    #[gpui::test]
    fn keeping_visible_pages_warm_drops_offscreen_and_caps_inactive_tabs(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = pdf_worker_test_lock();
        let cx = cx.add_empty_window();
        let make_frame = |index: u32| RasterizedPage {
            current: index,
            count: 3,
            width: 320.,
            height: 480.,
            image: asset_image::frame_image(image::RgbaImage::new(4, 4)),
        };
        let page_size = PageSize {
            width: 320.,
            height: 480.,
        };
        cx.update(|window, app| {
            let window_id = window.window_handle().window_id();
            let views: Vec<_> = (0..=MAX_WARM_INACTIVE_PREVIEWS)
                .map(|_| {
                    app.new(|_| {
                        let mut view = PdfViewport {
                            viewport: size(px(320. + 2. * INSET), px(100.)),
                            ..PdfViewport::default()
                        };
                        view.set_document(Ok(vec![page_size; 3]), window);
                        view.accept_page(view.request(0, 1.), Ok(make_frame(0)), window);
                        view.accept_page(view.request(2, 1.), Ok(make_frame(2)), window);
                        view
                    })
                })
                .collect();

            // `suspend_keeping_visible` keeps visible page 0 and drops offscreen page 2.
            views[0].update(app, |view, _| {
                assert!(view.visible.contains(&0));
                assert!(!view.visible.contains(&2));
                view.suspend_keeping_visible(window);
                assert!(view.frames.contains_key(&0));
                assert!(!view.frames.contains_key(&2));
            });

            // `hide_keeping_visible` also keeps visible page 0 for instant pane toggling.
            views[1].update(app, |view, _| {
                view.hide_keeping_visible(window);
                assert!(view.frames.contains_key(&0));
                assert!(!view.frames.contains_key(&2));
            });

            // Evict the oldest inactive viewport once past `MAX_WARM_INACTIVE_PREVIEWS`.
            for view in &views {
                for evicted in remember_warm_preview(window_id, view.downgrade()) {
                    let _ = evicted.update(app, |preview, _| preview.release(window));
                }
            }
            assert!(views[0].read(app).frames.is_empty());
            assert!(views[1].read(app).frames.contains_key(&0));

            // Changing DPI invalidates warm frames (bumping generation) while
            // keeping them visible as placeholders until re-rendered.
            views[1].update(app, |view, _| {
                view.last_scale_factor = 1.0;
                let before_gen = view.generation;
                assert!(view.refresh_scale_factor(2.0, window));
                assert_eq!(view.generation, before_gen.wrapping_add(1));
                assert!(view.frames.contains_key(&0));
                assert!(!view.refresh_scale_factor(2.0, window));
            });

            for view in &views {
                forget_warm_preview(window_id, view.entity_id());
            }
            WARM_INACTIVE_PREVIEWS.with(|cache| {
                assert!(!cache.borrow().contains_key(&window_id));
            });
        });
    }

    #[gpui::test]
    fn replacing_document_cancels_queued_first_raster(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        cx.update(|window, app| {
            let view = app.new(|_| PdfViewport::default());
            view.update(app, |view, cx| {
                let document = Arc::new(RetainedPdf::Bytes(Arc::new(Vec::new())));
                view.spawn_work(
                    window,
                    cx,
                    PdfWork::ReadDocument(document, Some(PageRequest::project_file(0))),
                    0,
                );
                let cancel = view.document_task.as_ref().unwrap().cancel.clone();
                assert!(!cancel.load(Ordering::Relaxed));
                view.document_task = None;
                assert!(cancel.load(Ordering::Relaxed));
            });
        });
    }

    #[gpui::test]
    fn scrolling_past_pages_cancels_inflight_renders_and_preempts_prefetch(
        cx: &mut TestAppContext,
    ) {
        #[cfg(windows)]
        let _guard = pdf_worker_test_lock();
        let cx = cx.add_empty_window();
        let page_size = PageSize {
            width: 320.,
            height: 480.,
        };
        cx.update(|window, app| {
            let view = app.new(|_| {
                let mut view = PdfViewport {
                    viewport: size(px(320. + 2. * INSET), px(100.)),
                    ..PdfViewport::default()
                };
                view.set_document(Ok(vec![page_size; 20]), window);
                view
            });
            let offscreen_cancel = Arc::new(AtomicBool::new(false));
            let prefetch_cancel = Arc::new(AtomicBool::new(false));
            view.update(app, |view, cx| {
                view.go_to_page(10, window);
                assert!(view.visible.contains(&9) || view.visible.contains(&10));
                view.page_tasks.insert(
                    0,
                    PdfPageTask {
                        generation: view.generation,
                        document_generation: view.document_generation,
                        cancel: offscreen_cancel.clone(),
                        _task: cx.background_executor().spawn(async {}),
                    },
                );
                let visible_first = view.visible.start as u32;
                let prefetch_page = visible_first.saturating_sub(1);
                view.page_tasks.insert(
                    prefetch_page,
                    PdfPageTask {
                        generation: view.generation,
                        document_generation: view.document_generation,
                        cancel: prefetch_cancel.clone(),
                        _task: cx.background_executor().spawn(async {}),
                    },
                );
                view.start_frame(window, cx, true, false, 0);
                // Offscreen page 0 was dropped immediately, flipping its cancel flag.
                assert!(!view.page_tasks.contains_key(&0));
                assert!(offscreen_cancel.load(Ordering::Relaxed));
                // Nearby prefetch page stays only if a slot wasn't needed by a visible page.
                if view.page_tasks.contains_key(&prefetch_page) {
                    assert!(!prefetch_cancel.load(Ordering::Relaxed));
                } else {
                    assert!(prefetch_cancel.load(Ordering::Relaxed));
                }
            });
            #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
            {
                let cancelled = Arc::new(AtomicBool::new(true));
                let result = raster_retained_pdf_cancellable(
                    &RetainedPdf::Bytes(Arc::new(b"%PDF-1.4\n".to_vec())),
                    PageRequest::project_file(0),
                    cache_generation(),
                    cancelled,
                );
                let Err(error) = result else {
                    panic!("expected Interrupted error for cancelled render");
                };
                assert_eq!(error.kind(), io::ErrorKind::Interrupted);
            }
        });
    }
}
