use super::{PageSlot, PdfViewport};
use gpui::{
    AnyElement, Bounds, ClipboardItem, Context, MouseDownEvent, MouseMoveEvent, Pixels, Point,
    Window, canvas, fill, point, prelude::*, px, rgba, size,
};
use refract_native::pdf_raster::text::TextBounds;
use std::{collections::BTreeMap, ops::Range, rc::Rc};

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct Caret {
    page: u32,
    offset: usize,
}

#[derive(Clone, Copy)]
pub(super) struct TextSelection {
    anchor: Caret,
    end: Caret,
    dragging: bool,
}

/// Cache key for merged highlight rectangles: the page plus the exact
/// selection ends they were merged for.
pub(super) type HighlightKey = (u32, Caret, Caret);

/// Merged normalized highlight rectangles for one cache key, plus the
/// slot size they were merged at. The merge thresholds are in pixels,
/// so a zoom/resize must rebuild: reusing rectangles merged at another
/// size could group glyphs differently at the same final zoom.
pub(super) struct CachedHighlights {
    width: f32,
    height: f32,
    rectangles: Rc<Vec<TextBounds>>,
}

/// Merged normalized highlight rectangles per selected page, reused
/// across frames (scroll, repaint) until the selection, the page
/// text, or the slot size changes.
pub(super) type HighlightCache = BTreeMap<HighlightKey, CachedHighlights>;

/// A drag that started on a page whose text had not been extracted
/// yet. Positions are normalized to the page slot (like the glyph
/// bounds), so the pending drag stays valid if the view scrolls or
/// resizes while the extraction lands. Attached as a real selection
/// when the text arrives and the pointer is still down; cleared on
/// pointer release, Escape, or document change.
#[derive(Clone, Copy)]
pub(super) struct PendingDrag {
    pub(super) index: u32,
    /// The page the pointer is currently over. The selection end
    /// resolves here once this page's text lands.
    pub(super) current_page: u32,
    origin: Point<f32>,
    current: Point<f32>,
    shift_anchor: Option<Caret>,
    /// The pointer was released before the text landed. A Shift+Click
    /// keeps its pending drag so the extension still resolves once the
    /// text arrives, as a completed selection instead of a dragging
    /// one.
    released: bool,
}

impl TextSelection {
    fn ends(self) -> (Caret, Caret) {
        (self.anchor.min(self.end), self.anchor.max(self.end))
    }

    /// Whether the pointer is still extending this selection.
    #[cfg(all(test, feature = "ui-tests"))]
    pub(super) fn dragging(self) -> bool {
        self.dragging
    }

    /// Whether this selection is a single caret.
    #[cfg(all(test, feature = "ui-tests"))]
    pub(super) fn collapsed(self) -> bool {
        self.anchor == self.end
    }

    pub(super) fn contains_page(self, index: u32) -> bool {
        let (start, end) = self.ends();
        start.page <= index && index <= end.page
    }

    fn on_page(self, page: u32, length: usize) -> Option<Range<usize>> {
        if !self.contains_page(page) {
            return None;
        }
        let (start, end) = self.ends();
        let first = if start.page == page { start.offset } else { 0 };
        let last = if end.page == page { end.offset } else { length };
        (first < last).then_some(first..last)
    }
}

impl PdfViewport {
    /// Drop cached highlight rectangles. Called whenever the selection
    /// or a page's extracted text changes, so `highlights` re-merges
    /// glyph bounds only for the new state instead of every frame.
    pub(super) fn invalidate_highlight_cache(&self) {
        self.highlight_cache.borrow_mut().clear();
    }

    pub(super) fn clear_selection(&mut self, cx: &mut Context<Self>) {
        let had_selection = self.text_selection.take().is_some();
        self.pending_drag = None;
        self.pending_sync = None;
        self.invalidate_highlight_cache();
        if had_selection {
            cx.notify();
        }
    }

    /// Keep the extracted pages needed to highlight and copy a completed
    /// selection, a deferred reverse SyncTeX lookup, and the text
    /// requests those still need. Suspension cancels the in-flight text
    /// tasks, so a dropped request would never be retried on activation:
    /// a selected page whose extraction had not landed would stay
    /// missing from the retained selection, and a pending reverse lookup
    /// would never fire. Pointer state (a pending drag, an in-progress
    /// drag selection) is still abandoned outright.
    pub(super) fn suspend_selection(&mut self) {
        self.pending_drag = None;
        let pending_sync_page = self.pending_sync.map(|pending| pending.index);
        if self
            .text_selection
            .is_some_and(|selected| selected.dragging)
        {
            self.text_selection = None;
        }
        match self.text_selection {
            Some(selected) => {
                self.text_pages
                    .retain(|&index, _| selected.contains_page(index));
                self.text_requests.retain(|&index| {
                    selected.contains_page(index) || Some(index) == pending_sync_page
                });
            }
            None => {
                self.text_pages.clear();
                self.text_requests
                    .retain(|&index| Some(index) == pending_sync_page);
                self.invalidate_highlight_cache();
            }
        }
    }

    /// Attach a pending first drag now that a page's text has landed.
    /// The anchor resolves on the drag's first page; the end resolves on
    /// the page the pointer is over, and is extended later if that page
    /// is still waiting for its text while the pointer is down.
    pub(super) fn attach_pending_drag(&mut self, index: u32) {
        let Some(pending) = self.pending_drag else {
            return;
        };
        if pending.index == index {
            let anchor = pending.shift_anchor.or_else(|| {
                caret_at_normalized(self, index, pending.origin.x, pending.origin.y, false)
            });
            let Some(anchor) = anchor else {
                return;
            };
            let end = caret_at_normalized(
                self,
                pending.current_page,
                pending.current.x,
                pending.current.y,
                true,
            )
            .unwrap_or(anchor);
            self.text_selection = Some(TextSelection {
                anchor,
                end,
                dragging: !pending.released,
            });
            self.invalidate_highlight_cache();
            // Keep waiting for the drag's end page while the pointer is
            // still down, so its text can extend the end when it lands.
            if !pending.released
                && pending.current_page != index
                && !self.text_pages.contains_key(&pending.current_page)
            {
                return;
            }
            self.pending_drag = None;
        } else if pending.current_page == index && self.text_pages.contains_key(&pending.index) {
            // The end page's text landed after the anchor attached.
            if let Some(selected) = self.text_selection.filter(|selected| selected.dragging)
                && let Some(end) =
                    caret_at_normalized(self, index, pending.current.x, pending.current.y, true)
            {
                self.text_selection = Some(TextSelection { end, ..selected });
                self.invalidate_highlight_cache();
            }
            self.pending_drag = None;
        }
    }

    pub(super) fn begin_selection(
        &mut self,
        index: u32,
        bounds: Bounds<Pixels>,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let hit = caret_at(self, index, bounds, event.position, false);
        // First pointer-down on a page whose text has not been
        // extracted yet: record the pending drag and queue the lazy
        // extraction. It attaches as a selection when the text
        // lands, as long as the pointer is still down.
        let needs_text = hit.is_none() && !self.text_pages.contains_key(&index);
        if needs_text {
            let shift_anchor = event
                .modifiers
                .shift
                .then_some(self.text_selection)
                .flatten()
                .map(|existing| existing.anchor);
            self.pending_drag = normalized(bounds, event.position).map(|origin| PendingDrag {
                index,
                current_page: index,
                origin,
                current: origin,
                shift_anchor,
                released: false,
            });
        } else {
            self.pending_drag = None;
        }
        self.text_selection = hit.map(|hit| TextSelection {
            anchor: self
                .text_selection
                .filter(|_| event.modifiers.shift)
                .map_or(hit, |existing| existing.anchor),
            end: hit,
            dragging: true,
        });
        self.invalidate_highlight_cache();
        if needs_text {
            self.request_text(index);
            let visible = self.owner_visible(window, cx);
            let sidebar_moving = self.owner_sidebar_moving(cx);
            let sequence = self.owner_project_sequence(cx);
            self.start_frame(window, cx, visible, sidebar_moving, sequence);
        }
        cx.notify();
    }

    pub(super) fn move_selection(
        &mut self,
        index: u32,
        bounds: Bounds<Pixels>,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut needs_text = false;
        let mut resolved_end = None;
        let mut clear_pending = false;
        if let Some(pending) = &mut self.pending_drag {
            // Still waiting for the first page's text: track where
            // the drag currently points so the selection attaches
            // at the right place when the text lands. Dragging onto
            // another page requests its text too, so the end can
            // extend there.
            if !pending.released
                && let Some(position) = normalized(bounds, event.position)
            {
                pending.current_page = index;
                pending.current = position;
                if self.text_pages.contains_key(&index) {
                    // Both ends can resolve here: hand the drag back
                    // to the normal selection path.
                    if self.text_pages.contains_key(&pending.index)
                        && self
                            .text_selection
                            .is_some_and(|selected| selected.dragging)
                    {
                        resolved_end = Some(position);
                        clear_pending = true;
                    }
                } else {
                    needs_text = true;
                }
            }
        } else if let Some(mut selected) = self.text_selection.filter(|selected| selected.dragging)
        {
            match caret_at(self, index, bounds, event.position, true) {
                Some(hit) if hit != selected.end => {
                    selected.end = hit;
                    self.text_selection = Some(selected);
                    self.invalidate_highlight_cache();
                    cx.notify();
                }
                // Dragging onto a page with no text yet: extract it
                // lazily, and track the endpoint so its text can extend
                // the selection even if the pointer stops moving.
                _ if !self.text_pages.contains_key(&index) => {
                    needs_text = true;
                    if let Some(position) = normalized(bounds, event.position) {
                        // The end page is unresolved until its text
                        // lands: fall back to the anchor instead of
                        // keeping a stale end from another page.
                        selected.end = selected.anchor;
                        self.text_selection = Some(selected);
                        self.invalidate_highlight_cache();
                        cx.notify();
                        self.pending_drag = Some(PendingDrag {
                            // The anchor page already has text: keep it
                            // as `index` so the end page resolves
                            // through `current_page` without re-anchoring.
                            index: selected.anchor.page,
                            current_page: index,
                            origin: position,
                            current: position,
                            shift_anchor: None,
                            released: false,
                        });
                    }
                }
                _ => {}
            }
        }
        if let Some(position) = resolved_end
            && let Some(mut selected) = self.text_selection.filter(|selected| selected.dragging)
            && let Some(end) = caret_at_normalized(self, index, position.x, position.y, true)
        {
            selected.end = end;
            self.text_selection = Some(selected);
            self.invalidate_highlight_cache();
            cx.notify();
        }
        if clear_pending {
            self.pending_drag = None;
        }
        if needs_text {
            self.request_text(index);
            let visible = self.owner_visible(window, cx);
            let sidebar_moving = self.owner_sidebar_moving(cx);
            let sequence = self.owner_project_sequence(cx);
            self.start_frame(window, cx, visible, sidebar_moving, sequence);
        }
    }

    pub(super) fn finish_selection(&mut self, cx: &mut Context<Self>) {
        // Releasing the pointer abandons a drag that is still waiting
        // for its first page's text, except a Shift+Click: its extension
        // should still resolve once the text arrives, as a completed
        // selection rather than a dragging one.
        if self
            .pending_drag
            .is_some_and(|pending| pending.shift_anchor.is_some())
        {
            if let Some(pending) = &mut self.pending_drag {
                pending.released = true;
            }
        } else {
            self.pending_drag = None;
        }
        if let Some(text) = &mut self.text_selection
            && text.dragging
        {
            text.dragging = false;
            self.invalidate_highlight_cache();
            cx.notify();
        }
    }

    pub(super) fn copy_selection(&self, cx: &mut Context<Self>) -> bool {
        let Some(selected) = self.text_selection else {
            return false;
        };
        let (start, end) = selected.ends();
        let mut text = String::new();
        for (&index, page) in self.text_pages.range(start.page..=end.page) {
            if let Some(range) = selected.on_page(index, page.len()) {
                let chunk = page.text(range);
                if !chunk.is_empty() {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(&chunk);
                }
            }
        }
        if text.is_empty() {
            return false;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        true
    }
}

fn caret_at(
    preview: &PdfViewport,
    index: u32,
    bounds: Bounds<Pixels>,
    position: Point<Pixels>,
    outside: bool,
) -> Option<Caret> {
    let normalized = normalized(bounds, position)?;
    caret_at_normalized(preview, index, normalized.x, normalized.y, outside)
}

fn normalized(bounds: Bounds<Pixels>, position: Point<Pixels>) -> Option<Point<f32>> {
    let width = f32::from(bounds.size.width);
    let height = f32::from(bounds.size.height);
    if width <= 0. || height <= 0. {
        return None;
    }
    Some(Point {
        x: f32::from(position.x - bounds.origin.x) / width,
        y: f32::from(position.y - bounds.origin.y) / height,
    })
}

fn caret_at_normalized(
    preview: &PdfViewport,
    index: u32,
    x: f32,
    y: f32,
    outside: bool,
) -> Option<Caret> {
    let offset = preview.text_pages.get(&index)?.caret(x, y, outside)?;
    Some(Caret {
        page: index,
        offset,
    })
}

/// The selection highlight for one page: a single canvas painting every
/// merged rectangle, or `None` when the selection does not cover this
/// page. Merged rectangles are normalized to the page slot and cached
/// per (page, anchor, end) at the slot size they were merged for, so
/// scrolling and same-size repaints only rescale the cached bounds in
/// the paint closure instead of re-merging glyphs and mounting an
/// element per rectangle; a zoom or resize that changes the slot size
/// re-merges.
pub(super) fn highlights(preview: &PdfViewport, index: u32, slot: &PageSlot) -> Option<AnyElement> {
    let selection = preview.text_selection?;
    let page = preview.text_pages.get(&index)?;
    let range = selection.on_page(index, page.len())?;
    let key = (index, selection.anchor, selection.end);
    let cached = {
        let cache = preview.highlight_cache.borrow();
        cache
            .get(&key)
            .filter(|entry| entry.width == slot.width && entry.height == slot.height)
            .map(|entry| entry.rectangles.clone())
    };
    let rectangles = match cached {
        Some(rectangles) => rectangles,
        None => {
            let mut merged: Vec<TextBounds> = Vec::new();
            for glyph in page.bounds(range) {
                if let Some(line) = merged.last_mut()
                    && (glyph.top - line.top).abs() * slot.height < 1.
                    && (glyph.bottom - line.bottom).abs() * slot.height < 1.
                    && glyph.left <= line.right + 4. / slot.width
                    && glyph.right >= line.left - 4. / slot.width
                {
                    line.left = line.left.min(glyph.left);
                    line.right = line.right.max(glyph.right);
                } else {
                    merged.push(glyph);
                }
            }
            let merged = Rc::new(merged);
            preview.highlight_cache.borrow_mut().insert(
                key,
                CachedHighlights {
                    width: slot.width,
                    height: slot.height,
                    rectangles: merged.clone(),
                },
            );
            merged
        }
    };
    Some(
        canvas(
            move |_, _, _| (),
            move |bounds, (), window, _| {
                let width = f32::from(bounds.size.width);
                let height = f32::from(bounds.size.height);
                for rect in rectangles.iter() {
                    let rect_bounds = Bounds::new(
                        bounds.origin + point(px(rect.left * width), px(rect.top * height)),
                        size(
                            px((rect.right - rect.left) * width),
                            px((rect.bottom - rect.top) * height),
                        ),
                    );
                    window.paint_quad(fill(rect_bounds, rgba(0x3970f359)));
                }
            },
        )
        .absolute()
        .inset_0()
        .into_any_element(),
    )
}

#[cfg(all(test, feature = "ui-tests"))]
mod tests {
    use super::super::{PendingSync, RasterizedPage};
    use super::*;
    use crate::asset_image;
    use gpui::{Point, TestAppContext, px, size};
    use refract_native::{
        pdf_raster::{PageSize, stack::INSET, text::TextPage},
        tex::synctex::PdfPosition,
    };

    #[gpui::test]
    fn suspend_preserves_completed_selection_but_hide_clears_it(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let cx = cx.add_empty_window();
        cx.update(|window, _| {
            let mut view = PdfViewport {
                viewport: size(px(320. + 2. * INSET), px(100.)),
                ..PdfViewport::default()
            };
            let page_size = PageSize {
                width: 320.,
                height: 480.,
            };
            view.set_document(Ok(vec![page_size; 2]), window);
            view.accept_page(
                view.request(0, 1.),
                Ok(RasterizedPage {
                    current: 0,
                    count: 2,
                    width: 320.,
                    height: 480.,
                    image: asset_image::frame_image(image::RgbaImage::new(32, 48)),
                }),
                window,
            );
            assert!(view.frames.contains_key(&0));

            let completed = TextSelection {
                anchor: Caret { page: 0, offset: 0 },
                end: Caret { page: 0, offset: 0 },
                dragging: false,
            };
            view.text_pages.insert(0, TextPage::default());
            view.text_pages.insert(1, TextPage::default());
            view.text_requests.insert(1);
            view.pending_sync = Some(PendingSync {
                index: 1,
                position: PdfPosition {
                    page: 2,
                    x: 0.,
                    y: 0.,
                },
                x: 0.,
                y: 0.,
            });
            view.pending_drag = Some(PendingDrag {
                index: 1,
                current_page: 1,
                origin: Point { x: 0., y: 0. },
                current: Point { x: 0., y: 0. },
                shift_anchor: None,
                released: false,
            });
            view.text_selection = Some(completed);
            let (page, zoom) = (view.page, view.zoom.percentage());

            view.suspend(window);

            assert!(
                view.text_selection
                    .is_some_and(|selected| !selected.dragging && selected.contains_page(0))
            );
            assert!(view.text_pages.contains_key(&0));
            assert!(!view.text_pages.contains_key(&1));
            assert!(view.pending_drag.is_none());
            // The deferred reverse SyncTeX lookup is a completed
            // double-click, not pointer state: it survives suspension
            // with its text request so activation can retry the
            // extraction and fire the lookup.
            assert!(view.pending_sync.is_some_and(|pending| pending.index == 1));
            assert_eq!(view.text_requests.len(), 1);
            assert!(view.text_requests.contains(&1));
            assert!(view.frames.is_empty());
            assert!(view.page_tasks.is_empty());
            assert!(view.text_tasks.is_empty());
            assert_eq!((view.page, view.zoom.percentage()), (page, zoom));

            // An in-progress drag is cancelled outright, along with the
            // text only it covered.
            view.text_pages.insert(1, TextPage::default());
            view.text_selection = Some(TextSelection {
                dragging: true,
                ..completed
            });
            view.suspend(window);
            assert!(view.text_selection.is_none());
            assert!(view.text_pages.is_empty());
            assert!(view.pending_sync.is_some_and(|pending| pending.index == 1));

            // `hide` (the preview pane hidden on the active tab) still
            // clears a completed selection, its text, and the deferred
            // reverse lookup suspension kept.
            view.text_pages.insert(0, TextPage::default());
            view.text_selection = Some(completed);
            view.hide(window);
            assert!(view.text_selection.is_none());
            assert!(view.text_pages.is_empty());
            assert!(view.pending_sync.is_none());
            assert!(view.text_requests.is_empty());
        });
    }

    #[test]
    fn suspend_keeps_requests_for_retained_selection_and_pending_sync() {
        let mut view = PdfViewport {
            text_selection: Some(TextSelection {
                anchor: Caret { page: 0, offset: 0 },
                end: Caret { page: 2, offset: 5 },
                dragging: false,
            }),
            ..Default::default()
        };

        // A completed selection spanning pages 0..=2 whose later pages
        // were requested but not yet extracted when the tab switched
        // away. The in-flight extraction is cancelled by suspension, so
        // only the retained requests let activation retry it; a request
        // outside the selection served dropped drag state and goes.
        view.text_pages.insert(0, TextPage::default());
        view.text_pages.insert(3, TextPage::default());
        view.text_requests.insert(1);
        view.text_requests.insert(2);
        view.text_requests.insert(3);

        view.suspend_selection();

        assert!(view.text_pages.contains_key(&0));
        assert!(!view.text_pages.contains_key(&3));
        assert!(view.text_requests.contains(&1));
        assert!(view.text_requests.contains(&2));
        assert!(!view.text_requests.contains(&3));
        assert_eq!(view.text_requests.len(), 2);

        // With no selection at all, a deferred reverse lookup still
        // keeps its page's request (and nothing else) for activation.
        view.text_selection = None;
        view.text_pages.insert(1, TextPage::default());
        view.text_requests.clear();
        view.text_requests.insert(1);
        view.text_requests.insert(3);
        view.pending_sync = Some(PendingSync {
            index: 3,
            position: PdfPosition {
                page: 4,
                x: 0.,
                y: 0.,
            },
            x: 0.,
            y: 0.,
        });

        view.suspend_selection();

        assert!(view.pending_sync.is_some_and(|pending| pending.index == 3));
        assert!(view.text_pages.is_empty());
        assert!(view.text_requests.contains(&3));
        assert!(!view.text_requests.contains(&1));
        assert_eq!(view.text_requests.len(), 1);
    }
}
