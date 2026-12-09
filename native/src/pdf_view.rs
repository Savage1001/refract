use super::{Library, Palette, Selection, desktop_scrollbar};
use gpui::{
    Bounds, BoxShadow, Context, FocusHandle, KeyDownEvent, MouseButton, MouseDownEvent, Pixels,
    Point, RenderImage, ScrollHandle, Size, Task, TestSupportExt as _, Window, canvas, div, img,
    point, prelude::*, px, rgb, rgba, size,
};
use gpui_component::tooltip::Tooltip;
use refract_native::{
    pdf_raster::{
        MAX_RASTER_PIXELS, PageRequest, PageSize,
        links::{LinkTarget, PdfLink},
        stack::{INSET, PageSlot, PageStack, per_page_budget},
        text::{TextPage, retained_page_text},
    },
    tex::{RetainedPdf, synctex::PdfPosition},
};
use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    io,
    ops::Range,
    rc::Rc,
    sync::Arc,
};

mod controls;
mod selection;
pub(super) use controls::init;
use controls::{FitIndicator, PageEdit, PageNumberMotion};
use selection::{PendingDrag, TextSelection};

pub(super) const PDF_PANE_WIDTH: f32 = 352.;
const NEARBY_PAGES: usize = 3;
/// Background page renders in flight at once. Visible pages are queued
/// first; `NEARBY_PAGES` prefetch pages only take leftover slots. On
/// Windows the WinRT renderer still serializes the actual renders.
const MAX_CONCURRENT_PAGE_RENDERS: usize = 3;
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

#[derive(Default)]
pub(super) struct PdfViewport {
    page: u32,
    zoom: Zoom,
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
    layout: PageStack,
    frames: BTreeMap<u32, CachedPage>,
    failed_pages: BTreeMap<u32, String>,
    visible: Range<usize>,
    viewport: Size<Pixels>,
    measurement: Rc<Cell<Option<PdfMeasurement>>>,
    generation: u64,
    document: Option<Arc<RetainedPdf>>,
    pending_document: Option<Arc<RetainedPdf>>,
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

enum PdfWork {
    ReadDocument(Arc<RetainedPdf>),
    RenderPage(Arc<RetainedPdf>, PageRequest),
    ExtractText(Arc<RetainedPdf>, u32),
}

enum PdfUpdate {
    Document(
        Arc<RetainedPdf>,
        io::Result<Vec<PageSize>>,
        Vec<Vec<PdfLink>>,
    ),
    Page(PageRequest, io::Result<RasterizedPage>),
    TextPage(u32, TextPage),
}

/// An in-flight page render, tagged with the generations it was queued
/// for so a stale completion (after a zoom or document change) can be
/// told apart from its replacement.
pub(super) struct PdfPageTask {
    generation: u64,
    document_generation: u64,
    _task: Task<()>,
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

impl Library {
    pub(super) fn load_built_pdf(
        &mut self,
        result: io::Result<RetainedPdf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(selection) = &mut self.selection {
            let preview = &mut selection.build.preview;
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
                        // The new revision supersedes the cached portable
                        // document and its render cache; the background
                        // reader reopens it under the new generation below.
                        forget_cached_documents();
                        preview.document_generation = preview.document_generation.wrapping_add(1);
                        preview.pending_document = Some(Arc::new(document));
                        preview.loading_document = true;
                        preview.error = None;
                    }
                    if preview.page_focus.is_none() {
                        preview.page_focus = Some(cx.focus_handle().tab_index(5).tab_stop(true));
                    }
                }
                Err(error) => {
                    preview.document_generation = preview.document_generation.wrapping_add(1);
                    preview.pending_document = None;
                    preview.loading_document = false;
                    preview.error = Some(error.to_string());
                    preview.clear_sync();
                }
            }
        }
        self.start_pdf_frame(window, cx);
    }

    /// Hide (release) the compiled PDF preview when it is not displayed.
    /// Called from pane-visibility events instead of mutating during render.
    pub(super) fn sync_pdf_visibility(&mut self, window: &mut Window) {
        if !self.pdf_is_visible(window)
            && let Some(selection) = &mut self.selection
        {
            selection.build.preview.hide(window);
        }
    }

    pub(super) fn request_pdf_frame(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(selection) = &mut self.selection {
            selection.build.preview.apply_sync_jump(window);
        }
        self.start_pdf_frame(window, cx);
        cx.notify();
    }

    /// Queue lazy text extraction for one page (first selection
    /// pointer-down or double-click) and kick the scheduler.
    pub(super) fn request_pdf_text(
        &mut self,
        index: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(selection) = &mut self.selection {
            selection.build.preview.request_text(index);
        }
        self.start_pdf_frame(window, cx);
    }

    /// Record a reverse SyncTeX double-click on a page whose text has
    /// not landed yet and queue the extraction. The lookup fires from
    /// `attach_pending_sync` once the text arrives, with the precise
    /// word hit.
    pub(super) fn defer_pdf_sync(
        &mut self,
        index: u32,
        position: PdfPosition,
        x: f32,
        y: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(selection) = &mut self.selection {
            selection.build.preview.pending_sync = Some(PendingSync {
                index,
                position,
                x,
                y,
            });
        }
        self.request_pdf_text(index, window, cx);
    }

    /// Fire a deferred reverse SyncTeX lookup whose page text just
    /// landed. No-op when no sync is pending for this page.
    fn attach_pending_sync(&mut self, index: u32, window: &mut Window, cx: &mut Context<Self>) {
        let pending = {
            let Some(selection) = &mut self.selection else {
                return;
            };
            let preview = &mut selection.build.preview;
            if preview
                .pending_sync
                .as_ref()
                .is_some_and(|pending| pending.index == index)
            {
                preview.pending_sync.take()
            } else {
                None
            }
        };
        let Some(pending) = pending else {
            return;
        };
        let word = self
            .selection
            .as_ref()
            .and_then(|selection| selection.build.preview.text_pages.get(&index))
            .and_then(|text| text.word_at(pending.x, pending.y));
        self.reverse_pdf_at(pending.position, word, window, cx);
    }

    fn start_pdf_frame(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Loading a document stays exclusive: no page or text work for
        // the previous document overlaps the parse that replaces it.
        if self.pdf_document_task.is_some() {
            return;
        }
        let visible = self.pdf_is_visible(window);
        let (generation, document_generation) = {
            let Some(selection) = &self.selection else {
                return;
            };
            let preview = &selection.build.preview;
            (preview.generation, preview.document_generation)
        };
        // Renders queued for a superseded zoom or document are abandoned
        // here; if one still completes, its generation check discards it.
        self.pdf_page_tasks.retain(|_, task| {
            task.generation == generation && task.document_generation == document_generation
        });
        self.pdf_text_tasks
            .retain(|_, task| task.document_generation == document_generation);
        let page_inflight: BTreeSet<u32> = self.pdf_page_tasks.keys().copied().collect();
        let text_inflight: BTreeSet<u32> = self.pdf_text_tasks.keys().copied().collect();

        let mut jobs: Vec<PdfWork> = Vec::new();
        {
            let Some(selection) = &mut self.selection else {
                return;
            };
            let sidebar_moving = selection.sidebar_slide.get().is_some();
            let preview = &mut selection.build.preview;
            if let Some(document) = preview.pending_document.take() {
                jobs.push(PdfWork::ReadDocument(document));
            } else if visible
                && !sidebar_moving
                && let Some(document) = preview.document.clone()
            {
                // Visible pages first; nearby prefetch pages only
                // take slots the visible pages do not need.
                let slots = MAX_CONCURRENT_PAGE_RENDERS.saturating_sub(page_inflight.len());
                for index in preview.next_pages_to_render(&page_inflight, slots) {
                    jobs.push(PdfWork::RenderPage(
                        document.clone(),
                        preview.request(index, window.scale_factor()),
                    ));
                }
                let text_slots =
                    MAX_CONCURRENT_TEXT_EXTRACTIONS.saturating_sub(text_inflight.len());
                if text_slots > 0 {
                    for index in preview.next_text_pages(&text_inflight, text_slots) {
                        preview.text_requests.remove(&index);
                        jobs.push(PdfWork::ExtractText(document.clone(), index));
                    }
                }
            }
        }
        if jobs.is_empty() {
            return;
        }
        for job in jobs {
            self.spawn_pdf_work(window, cx, job);
        }
        cx.notify();
    }

    fn spawn_pdf_work(&mut self, window: &mut Window, cx: &mut Context<Self>, work: PdfWork) {
        let (generation, document_generation) = self
            .selection
            .as_ref()
            .map(|selection| {
                (
                    selection.build.preview.generation,
                    selection.build.preview.document_generation,
                )
            })
            .unwrap_or_default();
        let slot = match &work {
            PdfWork::ReadDocument(_) => PdfTaskSlot::Document,
            PdfWork::RenderPage(_, request) => PdfTaskSlot::Page(request.index),
            PdfWork::ExtractText(_, index) => PdfTaskSlot::Text(*index),
        };
        let sequence = self.project_open_sequence;
        let background = cx.background_executor().spawn(async move {
            match work {
                PdfWork::ReadDocument(document) => {
                    let (sizes, links) = read_document_metadata(&document);
                    PdfUpdate::Document(document, sizes, links)
                }
                PdfWork::RenderPage(document, request) => {
                    PdfUpdate::Page(request, raster_retained_pdf(&document, request))
                }
                PdfWork::ExtractText(document, index) => PdfUpdate::TextPage(
                    index,
                    extract_retained_text(&document, index).unwrap_or_default(),
                ),
            }
        });
        let task = cx.spawn_in(window, async move |library, cx| {
            let update = background.await;
            let _ = library.update_in(cx, |library, window, cx| {
                // Free this job's slot, unless a newer job for the same
                // page has already taken it.
                let mut inserted_text: Option<u32> = None;
                match &update {
                    PdfUpdate::Document(..) => library.pdf_document_task = None,
                    PdfUpdate::Page(request, _) => {
                        let current = library.pdf_page_tasks.get(&request.index);
                        if current.is_some_and(|task| {
                            task.generation == generation
                                && task.document_generation == document_generation
                        }) {
                            library.pdf_page_tasks.remove(&request.index);
                        }
                    }
                    PdfUpdate::TextPage(index, _) => {
                        let current = library.pdf_text_tasks.get(index);
                        if current
                            .is_some_and(|task| task.document_generation == document_generation)
                        {
                            library.pdf_text_tasks.remove(index);
                        }
                    }
                }
                let visible = library.pdf_is_visible(window);
                if let Some(selection) = &mut library.selection
                    && library.project_open_sequence == sequence
                {
                    let pane = &mut selection.build.preview;
                    match update {
                        PdfUpdate::Document(document, sizes, links)
                            if pane.document_generation == document_generation =>
                        {
                            if pane.set_document(sizes, window) {
                                pane.document = Some(document);
                                pane.committed_document_generation = document_generation;
                                pane.links = links;
                            }
                        }
                        PdfUpdate::Page(request, frame)
                            if visible
                                && selection.sidebar_slide.get().is_none()
                                && pane.generation == generation =>
                        {
                            pane.accept_page(request, frame, window);
                        }
                        PdfUpdate::TextPage(index, text)
                            if pane.document_generation == document_generation
                                && (pane.cached_range().contains(&(index as usize))
                                    || pane
                                        .pending_sync
                                        .as_ref()
                                        .is_some_and(|pending| pending.index == index)
                                    || pane
                                        .pending_drag
                                        .as_ref()
                                        .is_some_and(|pending| pending.index == index)) =>
                        {
                            pane.text_pages.insert(index, text);
                            inserted_text = Some(index);
                        }
                        _ => {}
                    }
                }
                // A first drag or double-click may have been waiting
                // for exactly this page's text.
                if let Some(index) = inserted_text {
                    library.attach_pending_drag(index);
                    library.attach_pending_sync(index, window, cx);
                }
                library.start_pdf_frame(window, cx);
                library.resume_navigation(window, cx);
                cx.notify();
            });
        });
        match slot {
            PdfTaskSlot::Document => self.pdf_document_task = Some(task),
            PdfTaskSlot::Page(index) => {
                self.pdf_page_tasks.insert(
                    index,
                    PdfPageTask {
                        generation,
                        document_generation,
                        _task: task,
                    },
                );
            }
            PdfTaskSlot::Text(index) => {
                self.pdf_text_tasks.insert(
                    index,
                    PdfTextTask {
                        document_generation,
                        _task: task,
                    },
                );
            }
        }
    }

    fn pdf_scroll_changed(
        &mut self,
        measurement: &Rc<Cell<Option<PdfMeasurement>>>,
        viewport: Size<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(selection) = &mut self.selection {
            let preview = &mut selection.build.preview;
            if !Rc::ptr_eq(measurement, &preview.measurement) {
                return;
            }
            if preview.viewport != viewport {
                preview.viewport = viewport;
                let zoom = match preview.zoom {
                    Zoom::FitPage(_) => preview.fit_page_zoom().unwrap_or(preview.zoom),
                    zoom => zoom,
                };
                preview.resize_pages(zoom, window);
            }
            preview.update_visible(window);
        }
        self.start_pdf_frame(window, cx);
        cx.notify();
    }
}

impl PdfViewport {
    pub(super) fn hide(&mut self, window: &mut Window) {
        // Release the backend's cached parse with the bitmaps; showing the
        // preview again reopens the document.
        forget_cached_documents();
        self.release(window);
        self.measurement.set(None);
        self.page_edit = None;
        self.page_number_motion.set(None);
        self.text_pages.clear();
        self.text_requests.clear();
        self.pending_drag = None;
        self.pending_sync = None;
        self.text_selection = None;
    }

    pub(super) fn release(&mut self, window: &mut Window) {
        for frame in std::mem::take(&mut self.frames).into_values() {
            let _ = window.drop_image(frame.raster.image);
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
                if let Some(previous) = self.frames.insert(request.index, cached) {
                    let _ = window.drop_image(previous.raster.image);
                }
                return;
            }
            // The pixel budget shrank while the worker rendered this frame.
            Ok(_) if request.pixel_budget > self.pixel_budget() => return,
            Ok(_) => "The rendered PDF page exceeds the preview size limit.".to_owned(),
            Err(error) => error.to_string(),
        };
        self.failed_pages.insert(request.index, error);
    }

    fn has_current_frame(&self, index: u32) -> bool {
        self.frames
            .get(&index)
            .is_some_and(|frame| frame.generation == self.generation)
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

    fn set_document(&mut self, result: io::Result<Vec<PageSize>>, window: &mut Window) -> bool {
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
                self.generation = self.generation.wrapping_add(1);
                self.text_pages.clear();
                self.text_requests.clear();
                self.pending_drag = None;
                self.pending_sync = None;
                self.text_selection = None;
                self.release(window);
                self.failed_pages.clear();
                self.error = None;
                let old_offset = self.scroll.offset();
                self.sizes = sizes;
                self.layout = layout;
                self.scroll_to(-f32::from(old_offset.x), -f32::from(old_offset.y));
                self.apply_sync_jump(window);
                self.update_visible(window);
                true
            }
            Err(error) => {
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
        if let Some(slot) = self.layout.pages.get(index as usize) {
            self.scroll_to(-f32::from(self.scroll.offset().x), slot.top - INSET);
            self.update_visible(window);
            self.page = index;
        }
    }

    fn resize_pages(&mut self, zoom: Zoom, window: &mut Window) {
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

    fn update_visible(&mut self, window: &mut Window) {
        let top = -f32::from(self.scroll.offset().y);
        let height = f32::from(self.viewport.height);
        self.visible = self.layout.visible(top, height);
        if let Some(index) = self.layout.nearest(top + height / 2.) {
            self.page = index as u32;
        }
        // Keep the existing cache through the slide. The visible range and its
        // per-page budget can change while raster work is paused.
        if self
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
        self.failed_pages
            .retain(|&index, _| cached_range.contains(&(index as usize)));
        let selection = self.text_selection;
        self.text_pages.retain(|&index, _| {
            cached_range.contains(&(index as usize))
                || selection.is_some_and(|selection| selection.contains_page(index))
        });
        self.text_requests
            .retain(|&index| cached_range.contains(&(index as usize)));
    }

    fn apply_sync_jump(&mut self, window: &mut Window) {
        if !self.center_sync || self.loading_document {
            return;
        }
        let Some(position) = self.last_sync else {
            return;
        };
        let Some(slot) = self
            .layout
            .pages
            .get(position.page.saturating_sub(1) as usize)
        else {
            return;
        };
        let y = (position.y / slot.size.height) as f32;
        let left = -f32::from(self.scroll.offset().x);
        self.scroll_to(
            left,
            slot.top + y * slot.height - f32::from(self.viewport.height) / 2.,
        );
        self.center_sync = false;
        self.update_visible(window);
    }

    pub(super) fn jump_to(&mut self, position: PdfPosition) {
        self.page = position.page.saturating_sub(1);
        self.last_sync = Some(position);
        self.center_sync = true;
    }

    pub(super) fn clear_sync(&mut self) {
        self.last_sync = None;
        self.center_sync = false;
    }

    pub(super) fn has_content(&self) -> bool {
        self.loading_document || !self.layout.pages.is_empty() || self.error.is_some()
    }

    pub(super) fn has_document(&self) -> bool {
        !self.layout.pages.is_empty()
    }

    pub(super) fn content(
        &self,
        palette: Palette,
        sync_ready: bool,
        selection: &Selection,
        pages_opacity: Option<f32>,
        cx: &Context<Library>,
    ) -> impl IntoElement {
        let scroll = self.scroll.clone();
        let measurement = self.measurement.clone();
        let view = cx.weak_entity();
        let sidebar_moving = selection.sidebar_slide.get().is_some();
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
                                            view.pdf_scroll_changed(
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
                                cx.listener(|library, _, _, cx| library.finish_pdf_selection(cx)),
                            )
                            .on_mouse_up_out(
                                MouseButton::Left,
                                cx.listener(|library, _, _, cx| library.finish_pdf_selection(cx)),
                            )
                            .child(
                                div()
                                    .id("pdf-pages")
                                    .track_focus(&selection.workspace_motion.pdf_focus)
                                    .when_some(pages_opacity, |pages, opacity| {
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
                                                self.frames.get(&(index as u32)),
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
                    })),
            )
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
    links: &[PdfLink],
    preview: &PdfViewport,
    last_sync: Option<PdfPosition>,
    sync_ready: bool,
    palette: Palette,
    cx: &Context<Library>,
) -> impl IntoElement + ParentElement {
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
        .children(frame.map(|frame| {
            let (width, height) = if frame.generation == preview.generation {
                (frame.raster.width, frame.raster.height)
            } else {
                (slot.width, slot.height)
            };
            img(frame.raster.image.clone()).w(px(width)).h(px(height))
        }))
        .children(selection::highlights(preview, index, slot))
        .when(preview.document.is_some(), |image| {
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
                    cx.listener(move |library, event: &MouseDownEvent, window, cx| {
                        let bounds = bounds.get();
                        if sync_ready
                            && event.click_count == 2
                            && bounds.size.width > px(0.)
                            && bounds.size.height > px(0.)
                        {
                            library.clear_pdf_selection(cx);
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
                            let has_text = library.selection.as_ref().is_some_and(|selection| {
                                selection.build.preview.text_pages.contains_key(&index)
                            });
                            if has_text {
                                library.reverse_pdf_at(
                                    PdfPosition {
                                        page,
                                        x: x.clamp(0., 1.) * point_width,
                                        y: y.clamp(0., 1.) * point_height,
                                    },
                                    library.selection.as_ref().and_then(|selection| {
                                        selection
                                            .build
                                            .preview
                                            .text_pages
                                            .get(&index)?
                                            .word_at(x as f32, y as f32)
                                    }),
                                    window,
                                    cx,
                                );
                            } else {
                                library.defer_pdf_sync(
                                    index,
                                    PdfPosition {
                                        page,
                                        x: x.clamp(0., 1.) * point_width,
                                        y: y.clamp(0., 1.) * point_height,
                                    },
                                    x as f32,
                                    y as f32,
                                    window,
                                    cx,
                                );
                            }
                        } else {
                            library.begin_pdf_selection(index, bounds, event, window, cx);
                        }
                    }),
                )
                .on_mouse_move(cx.listener(
                    move |library, event: &gpui::MouseMoveEvent, window, cx| {
                        library.move_pdf_selection(
                            index,
                            selection_bounds.get(),
                            event,
                            window,
                            cx,
                        );
                    },
                ))
                .on_key_down(
                    cx.listener(move |library, event: &KeyDownEvent, window, cx| {
                        if event.keystroke.key == "c" && event.keystroke.modifiers.secondary(cx) {
                            if library.copy_pdf_selection(cx) {
                                cx.stop_propagation();
                            }
                        } else if event.keystroke.key == "escape" {
                            library.clear_pdf_selection(cx);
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
                            library.reverse_pdf_at(position, None, window, cx);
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
    cx: &Context<Library>,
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
        .on_click(cx.listener(move |library, _, window, cx| {
            library.follow_pdf_link(&target, window, cx);
            cx.stop_propagation();
        }))
        .on_key_down(
            cx.listener(move |library, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "enter" || event.keystroke.key == "space" {
                    library.follow_pdf_link(&key_target, window, cx);
                    cx.stop_propagation();
                }
            }),
        )
}

impl Library {
    fn follow_pdf_link(&mut self, link: &LinkTarget, window: &mut Window, cx: &mut Context<Self>) {
        match link {
            LinkTarget::Page(index) => {
                if let Some(selection) = &mut self.selection {
                    selection.build.preview.go_to_page(*index, window);
                    self.start_pdf_frame(window, cx);
                    cx.notify();
                }
            }
            LinkTarget::External(url) => cx.open_url(url),
        }
    }
}

#[cfg(windows)]
mod windows_pdf;
#[cfg(windows)]
use windows_pdf::{forget_cached_documents, raster_retained_pdf, read_document_metadata};

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod portable_pdf;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use portable_pdf::{forget_cached_documents, raster_retained_pdf, read_document_metadata};

/// Drop the active backend's cached PDF parse (project-close lifecycle;
/// hide/replace call the backend function directly).
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub(super) fn forget_cached_pdf() {
    forget_cached_documents();
}

/// Extract one page's text on the retained path. Portable platforms
/// reuse the cached parsed document shared with metadata and
/// rendering; other platforms parse per extraction.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn extract_retained_text(document: &RetainedPdf, index: u32) -> io::Result<TextPage> {
    portable_pdf::read_retained_text(document, index)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn extract_retained_text(document: &RetainedPdf, index: u32) -> io::Result<TextPage> {
    retained_page_text(document, index)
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
    raster_retained_pdf(&RetainedPdf::Bytes(bytes), request)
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
fn read_document_metadata(_: &RetainedPdf) -> (io::Result<Vec<PageSize>>, Vec<Vec<PdfLink>>) {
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
fn raster_retained_pdf(_: &RetainedPdf, _: PageRequest) -> io::Result<RasterizedPage> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Inline PDF rendering is unavailable on this platform.",
    ))
}

#[cfg(all(test, feature = "ui-tests"))]
mod tests {
    use super::*;
    use crate::{asset_image, initialize_app};
    use gpui::{Modifiers, MouseDownEvent, TestAppContext, VisualTestContext};
    use gpui_component::Root;
    use refract_native::{
        Project, create_project,
        tex::{BuildResult, disk_pdf_fixture},
    };
    use std::{fs, path::Path, sync::atomic::AtomicBool};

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
        use crate::workspace_motion::LAYOUT_DURATION;

        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Animated preview").unwrap();
        cx.update(initialize_app);
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects, window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        cx.simulate_resize(size(px(1440.), px(900.)));
        let library = library.unwrap();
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
            let preview = &selection.build.preview;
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
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects, window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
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
                view.selection.as_mut().unwrap().build.preview.document = None;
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
                    .document
                    .as_deref(),
                Some(RetainedPdf::File(_))
            ));
            view.active_editor()
                .unwrap()
                .update(app, |input, cx| input.focus(window, cx));
        });
        cx.simulate_input("Broken build");
        cx.run_until_parked();
        assert!(!output.exists());
        cx.update(|_, app| {
            let build = &library.read(app).selection.as_ref().unwrap().build;
            assert!(build.pdf().is_none());
            assert_eq!(build.preview.layout.pages.len(), 2);
            assert_eq!(build.preview.links[0][0].target, LinkTarget::Page(1));
        });

        click(cx, "pdf-next");
        let (first, last) = cx.update(|_, app| {
            let pane = &library.read(app).selection.as_ref().unwrap().build.preview;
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
            let pane = &library.read(app).selection.as_ref().unwrap().build.preview;
            assert_eq!(pane.zoom.percentage(), 125);
            assert!(!pane.frames.is_empty());
        });
        click(cx, "pdf-prev");
        click(cx, "pdf-link-0");
        cx.update(|_, app| {
            let pane = &library.read(app).selection.as_ref().unwrap().build.preview;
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
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Cold text preview").unwrap();
        cx.update(initialize_app);
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects, window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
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
                view.selection.as_mut().unwrap().build.preview.document = None;
                view.load_built_pdf(disk_pdf_fixture(&two_page_pdf()), window, cx);
            });
        });
        cx.run_until_parked();

        click(cx, "pdf-next");
        let (first, last) = cx.update(|_, app| {
            let pane = &library.read(app).selection.as_ref().unwrap().build.preview;
            assert_eq!(pane.page, 1);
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
        // Make the page cold again: with lazy extraction its text is
        // not there until an interaction or the background warm pass
        // requests it.
        let make_cold = |cx: &mut VisualTestContext| {
            let library = library.clone();
            cx.update(|_, app| {
                library.update(app, |view, _cx| {
                    let preview = &mut view.selection.as_mut().unwrap().build.preview;
                    preview.text_pages.remove(&1);
                    preview.text_requests.clear();
                    preview.pending_drag = None;
                    preview.pending_sync = None;
                    preview.text_selection = None;
                });
            });
        };

        // Cold double-click: the reverse lookup defers until the text
        // lands, then fires (here into the fixture's missing SyncTeX
        // data, which surfaces as a sync error rather than a silent
        // bare-position jump). Simulated events pump the executor (and
        // always report click_count 1), so drive the handler's cold
        // branch directly: `defer_pdf_sync` is what a double-click on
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
                .sizes[1];
            (size.width, size.height)
        });
        make_cold(cx);
        library.update_in(cx, |view, window, cx| {
            view.defer_pdf_sync(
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
        cx.update(|_, app| {
            let pane = &library.read(app).selection.as_ref().unwrap().build.preview;
            assert!(
                pane.pending_sync.is_some(),
                "cold double-click should defer until text lands"
            );
        });
        cx.run_until_parked();
        cx.update(|_, app| {
            let view = library.read(app);
            let build = &view.selection.as_ref().unwrap().build;
            assert!(build.preview.pending_sync.is_none());
            assert!(build.preview.text_pages.contains_key(&1));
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
        library.update_in(cx, |view, window, cx| {
            view.begin_pdf_selection(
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
        cx.update(|_, app| {
            let pane = &library.read(app).selection.as_ref().unwrap().build.preview;
            assert!(
                pane.pending_drag.is_some(),
                "cold pointer-down should record a pending drag"
            );
            assert!(pane.text_selection.is_none());
        });
        cx.simulate_mouse_move(end, MouseButton::Left, Modifiers::none());
        cx.run_until_parked();
        cx.update(|_, app| {
            let pane = &library.read(app).selection.as_ref().unwrap().build.preview;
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

    #[gpui::test]
    fn page_navigation_centers_source_jumps_and_releases_offscreen_bitmaps(
        cx: &mut TestAppContext,
    ) {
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
}
