use super::{Library, Palette, workspace_tools::tool_button};
use gpui::{
    App, Context, Div, Entity, EntityId, EntityInputHandler, FocusHandle, Focusable, KeyBinding,
    KeyDownEvent, Pixels, Subscription, Task, Window, actions, div, prelude::*, px, rgb,
};
use gpui_component::input::{
    EditorState, Escape, Input, InputEvent, InputState, RangeDecoration, RangeDecorationCollection,
    RangeDecorationStyle, RopeExt, Search, SelectAll,
};
use refract_native::editor_find::{FindDirection, FindQuery, FindResults, find_in_matches};
use std::{
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

/// Debounce for recomputing cached matches after the editor text changes,
/// matching `OutlinePane::EDIT_DELAY`.
const FIND_EDIT_DELAY: Duration = Duration::from_millis(75);

/// Identity of the document snapshot `EditorFind::matches` was computed
/// from. Cached ranges are only served while every field still matches
/// the live editor, revision, query, and toggles.
#[derive(Clone, PartialEq, Eq)]
struct FindCacheKey {
    editor: EntityId,
    doc_revision: u64,
    query: String,
    match_case: bool,
    whole_word: bool,
}

actions!(
    refract_find,
    [OpenFind, FindNext, FindPrevious, ConfirmFind, CloseFind]
);

pub(super) fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-f"
            } else {
                "ctrl-f"
            },
            OpenFind,
            None,
        ),
        KeyBinding::new("f3", FindNext, None),
        KeyBinding::new("shift-f3", FindPrevious, None),
        KeyBinding::new("enter", ConfirmFind, Some("RefractFind > Input")),
        KeyBinding::new("shift-enter", FindPrevious, Some("RefractFind > Input")),
        KeyBinding::new("escape", CloseFind, Some("RefractFind")),
    ]);
}

pub(super) struct EditorFind {
    query: Entity<InputState>,
    replacement: Entity<InputState>,
    pub(super) visible: bool,
    match_case: bool,
    whole_word: bool,
    wrap: bool,
    anchor: usize,
    pattern: Option<FindQuery>,
    previous_selection: Option<Range<usize>>,
    highlight: Option<RangeDecorationCollection>,
    status: String,
    /// Cached match byte ranges (sorted by start) for `cache_key`.
    /// Cursor movement and F3 navigation resolve against this slice in
    /// O(log M) without re-reading the editor text or running the regex.
    matches: Vec<Range<usize>>,
    cache_key: Option<FindCacheKey>,
    /// Bumped on every editor `InputEvent::Change` (see
    /// `sync_find_selection` with `changed_text`), so ranges computed
    /// before an edit can never be served for the new text.
    doc_revision: u64,
    /// Bumped whenever pending background recomputation is superseded;
    /// a debounced task whose generation no longer matches discards its
    /// result instead of overwriting fresher matches.
    find_generation: u64,
    find_task: Option<Task<()>>,
    find_cancelled: Option<Arc<AtomicBool>>,
    /// Cache key the pending debounced recomputation is computing for, so
    /// repeated requests for the same key keep (not restart) that task.
    pending_key: Option<FindCacheKey>,
    /// Navigations queued while the cache was stale (backward? per step),
    /// applied in order against the recomputed matches when the
    /// background task lands, each resolving from the match the previous
    /// step landed on.
    pending_seeks: std::collections::VecDeque<bool>,
    /// Selection captured when the first queued navigation was pressed;
    /// replay seeds from it so caret movement during the debounce does
    /// not change where the queued steps start.
    pending_seed: Option<Range<usize>>,
    _query_changed: Subscription,
}

impl EditorFind {
    fn clear_highlight(&mut self, cx: &mut App) {
        if let Some(highlight) = self.highlight.take() {
            highlight.dispose(cx);
        }
    }

    fn clear_pending_seeks(&mut self) {
        self.pending_seeks.clear();
        self.pending_seed = None;
    }

    /// Supersede any pending debounced recomputation: bump the generation
    /// and flag cancellation so its result is discarded on completion.
    fn invalidate_pending_find(&mut self) {
        self.find_generation = self.find_generation.wrapping_add(1);
        if let Some(cancelled) = &self.find_cancelled {
            cancelled.store(true, Ordering::Relaxed);
        }
        self.find_cancelled = None;
        self.find_task = None;
        self.pending_key = None;
    }

    pub(super) fn reset_selection(&mut self, cx: &mut App) {
        self.invalidate_pending_find();
        self.clear_pending_seeks();
        self.previous_selection = None;
        self.clear_highlight(cx);
    }

    pub(super) fn hide(&mut self, cx: &mut App) {
        self.visible = false;
        self.reset_selection(cx);
    }

    pub(super) fn focus_query(&self, window: &mut Window, cx: &mut App) {
        if self.visible {
            self.query.update(cx, |input, cx| input.focus(window, cx));
        }
    }

    pub(super) fn new(window: &mut Window, cx: &mut Context<Library>) -> Self {
        let query = cx.new(|cx| InputState::new(window, cx).placeholder("Find"));
        let replacement = cx.new(|cx| InputState::new(window, cx).placeholder("Replace"));
        let query_changed = cx.subscribe_in(&query, window, |library, _, event, window, cx| {
            if matches!(event, InputEvent::Change) && library.editor_find.visible {
                library.update_find_query(window, cx);
            }
        });
        Self {
            query,
            replacement,
            visible: false,
            match_case: true,
            whole_word: false,
            wrap: true,
            anchor: 0,
            pattern: None,
            previous_selection: None,
            highlight: None,
            status: String::new(),
            matches: Vec::new(),
            cache_key: None,
            doc_revision: 0,
            find_generation: 0,
            find_task: None,
            find_cancelled: None,
            pending_key: None,
            pending_seeks: std::collections::VecDeque::new(),
            pending_seed: None,
            _query_changed: query_changed,
        }
    }
}

impl Library {
    pub(super) fn active_editor(&self) -> Option<Entity<EditorState>> {
        let selection = self.selection.as_ref()?;
        let file = selection.file.as_ref()?;
        let tab = selection.tabs.iter().find(|tab| tab.path == *file)?;
        Some(tab.editor.as_ref()?.as_ref().ok()?.state.clone())
    }

    pub(super) fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.active_editor() else {
            return;
        };
        let range = selected_bytes(&editor, window, cx);
        self.editor_find.visible = true;
        self.editor_find.anchor = range.start;
        let input = self.editor_find.query.clone();
        if editor.read(cx).focus_handle(cx).is_focused(window) && !range.is_empty() {
            let selected = editor.read(cx).text().slice(range).to_string();
            if !selected.contains('\n') {
                input.update(cx, |input, cx| input.set_value(selected, window, cx));
            }
        }
        input.update(cx, |input, cx| input.focus(window, cx));
        self.update_find_query(window, cx);
        cx.notify();
        let focus = input.read(cx).focus_handle(cx);
        window.defer(cx, move |window, app| {
            if focus.is_focused(window) {
                window.draw(app).clear(app);
                focus.dispatch_action(&SelectAll, window, app);
            }
        });
    }

    pub(super) fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.editor_find.visible {
            self.editor_find.hide(cx);
            if let Some(editor) = self.active_editor() {
                editor.update(cx, |editor, cx| editor.focus(window, cx));
            }
            cx.notify();
        }
    }

    fn update_find_query(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // A new query supersedes any debounced recomputation for the old
        // one; `seek_find` then rebuilds the cache for the new key once.
        self.editor_find.invalidate_pending_find();
        self.editor_find.clear_pending_seeks();
        let query = self.editor_find.query.read(cx).value();
        self.editor_find.pattern = FindQuery::new(
            query.as_ref(),
            self.editor_find.match_case,
            self.editor_find.whole_word,
        );
        let anchor = self.editor_find.anchor;
        self.seek_find(FindDirection::AtOrAfter(anchor), window, cx);
    }

    fn find_cache_key(&self, editor: &Entity<EditorState>, cx: &App) -> FindCacheKey {
        FindCacheKey {
            editor: editor.entity_id(),
            doc_revision: self.editor_find.doc_revision,
            query: self.editor_find.query.read(cx).value().as_ref().to_owned(),
            match_case: self.editor_find.match_case,
            whole_word: self.editor_find.whole_word,
        }
    }

    fn find_key_is_current(
        &self,
        key: &FindCacheKey,
        editor: &Entity<EditorState>,
        cx: &App,
    ) -> bool {
        let query = self.editor_find.query.read(cx).value();
        key.editor == editor.entity_id()
            && key.doc_revision == self.editor_find.doc_revision
            && key.query == query.as_ref()
            && key.match_case == self.editor_find.match_case
            && key.whole_word == self.editor_find.whole_word
    }

    fn cache_is_current(&self, editor: &Entity<EditorState>, cx: &App) -> bool {
        self.editor_find
            .cache_key
            .as_ref()
            .is_some_and(|key| self.find_key_is_current(key, editor, cx))
    }

    /// Resolve a direction against the cached match ranges in O(log M).
    /// Returns `None` when the cache does not describe the live editor,
    /// revision, query, and toggles. This never reads the editor text
    /// (`value()`) and never runs the regex.
    fn cached_find_results(
        &self,
        direction: FindDirection,
        editor: &Entity<EditorState>,
        cx: &App,
    ) -> Option<FindResults> {
        self.cache_is_current(editor, cx)
            .then(|| find_in_matches(&self.editor_find.matches, direction, self.editor_find.wrap))
    }

    fn store_find_matches(
        &mut self,
        editor: &Entity<EditorState>,
        matches: Vec<Range<usize>>,
        cx: &App,
    ) {
        self.editor_find.matches = matches;
        self.editor_find.cache_key = Some(self.find_cache_key(editor, cx));
    }

    /// Rebuild the cache synchronously with one text snapshot and one
    /// regex pass. Only used when navigation or a query change cannot be
    /// served from a current cache (new query, tab switch, or an edit
    /// whose debounce has not settled), so those paths never act on
    /// stale ranges.
    fn recompute_find_matches_sync(
        &mut self,
        editor: &Entity<EditorState>,
        cx: &mut Context<Self>,
    ) {
        self.editor_find.invalidate_pending_find();
        self.editor_find.clear_pending_seeks();
        let content = editor.read(cx).value();
        let matches = self
            .editor_find
            .pattern
            .as_ref()
            .map_or_else(Vec::new, |query| query.collect_matches(content.as_ref()));
        self.store_find_matches(editor, matches, cx);
    }

    /// Debounce a background recomputation after an editor text change:
    /// wait for typing to settle, snapshot the text once, collect matches
    /// on the background executor, and store them only if the editor,
    /// revision, and query are all still the ones this task started with.
    fn schedule_find_recompute(
        &mut self,
        editor: Entity<EditorState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = self.find_cache_key(&editor, cx);
        if self.editor_find.pending_key.as_ref() == Some(&key)
            && self.editor_find.find_task.is_some()
        {
            // A recomputation for this exact key is already pending:
            // keep it (and its deadline) instead of restarting the
            // debounce, e.g. on cursor movement after an edit. It
            // resolves against the latest selection when it completes.
            return;
        }
        self.editor_find.invalidate_pending_find();
        let generation = self.editor_find.find_generation;
        let cancelled = Arc::new(AtomicBool::new(false));
        self.editor_find.find_cancelled = Some(cancelled.clone());
        self.editor_find.pending_key = Some(key.clone());
        let executor = cx.background_executor().clone();
        let task = cx.spawn_in(window, async move |this, cx| {
            executor.timer(FIND_EDIT_DELAY).await;
            if cancelled.load(Ordering::Relaxed) {
                return;
            }
            // Snapshot the text only once the debounce has settled, so
            // rapid typing never copies the document per keystroke.
            let snapshot = this
                .update_in(cx, |library, _window, cx| {
                    if cancelled.load(Ordering::Relaxed)
                        || library.editor_find.find_generation != generation
                        || library.active_editor().as_ref() != Some(&editor)
                        || !library.find_key_is_current(&key, &editor, cx)
                    {
                        return None;
                    }
                    Some(editor.read(cx).value())
                })
                .ok()
                .flatten();
            let Some(text) = snapshot else {
                return;
            };
            let query = key.query.clone();
            let match_case = key.match_case;
            let whole_word = key.whole_word;
            let matches = executor
                .spawn(async move {
                    FindQuery::new(&query, match_case, whole_word)
                        .map_or_else(Vec::new, |query| query.collect_matches(text.as_ref()))
                })
                .await;
            let _ = this.update_in(cx, |library, window, cx| {
                if cancelled.load(Ordering::Relaxed)
                    || library.editor_find.find_generation != generation
                    || library.active_editor().as_ref() != Some(&editor)
                    || !library.find_key_is_current(&key, &editor, cx)
                {
                    return;
                }
                library.editor_find.matches = matches;
                library.editor_find.cache_key = Some(key);
                library.editor_find.find_task = None;
                library.editor_find.find_cancelled = None;
                library.editor_find.pending_key = None;
                if !library.editor_find.visible {
                    library.editor_find.clear_pending_seeks();
                    return;
                }
                if !library.editor_find.pending_seeks.is_empty() {
                    // Navigations queued while the cache was stale: apply
                    // each in order against the ranges just recomputed,
                    // seeded from the selection captured at the first
                    // press and resolving every step from the match the
                    // previous step landed on (the deferred selection
                    // extension has not run yet, so the live selection
                    // cannot be re-read between steps).
                    let mut virtual_selection = library
                        .editor_find
                        .pending_seed
                        .take()
                        .unwrap_or_else(|| selected_bytes(&editor, window, cx));
                    while let Some(backward) = library.editor_find.pending_seeks.pop_front() {
                        let direction = if backward {
                            FindDirection::Before(virtual_selection.start)
                        } else {
                            FindDirection::AtOrAfter(virtual_selection.end)
                        };
                        let edge = if backward {
                            "Start of file"
                        } else {
                            "End of file"
                        };
                        let results = find_in_matches(
                            &library.editor_find.matches,
                            direction,
                            library.editor_find.wrap,
                        );
                        if let Some(found) = &results.current {
                            virtual_selection = found.bytes.clone();
                        }
                        library.apply_seek_result(&editor, &results, edge, window, cx);
                    }
                } else {
                    let selection = selected_bytes(&editor, window, cx);
                    library.editor_find.previous_selection = Some(selection.clone());
                    let results = find_in_matches(
                        &library.editor_find.matches,
                        FindDirection::Selection(selection),
                        library.editor_find.wrap,
                    );
                    library.update_find_status(&editor, &results, None, cx);
                }
            });
        });
        self.editor_find.find_task = Some(task);
    }

    /// A replace performed by Find itself changes the text immediately;
    /// advance the revision and drop pending work so the following
    /// navigation recomputes against the new text, not stale ranges.
    fn invalidate_find_cache_after_edit(&mut self) {
        self.editor_find.doc_revision = self.editor_find.doc_revision.wrapping_add(1);
        self.editor_find.invalidate_pending_find();
        // Any queued navigation was computed against pre-edit offsets.
        self.editor_find.clear_pending_seeks();
    }

    pub(super) fn refresh_find_for_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.editor_find.visible
            && let Some(editor) = self.active_editor()
        {
            self.editor_find.anchor = selected_bytes(&editor, window, cx).start;
            self.seek_find(
                FindDirection::AtOrAfter(self.editor_find.anchor),
                window,
                cx,
            );
        }
    }

    pub(super) fn sync_find_selection(
        &mut self,
        editor: &Entity<EditorState>,
        changed_text: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if changed_text {
            // Editor `InputEvent::Change`: advance the revision so cached
            // ranges from before the edit are never served again, even
            // while Find is closed.
            self.invalidate_find_cache_after_edit();
        }
        if !self.editor_find.visible || self.active_editor().as_ref() != Some(editor) {
            return;
        }
        let selection = selected_bytes(editor, window, cx);
        if !changed_text && self.editor_find.previous_selection.as_ref() == Some(&selection) {
            return;
        }
        self.editor_find.previous_selection = Some(selection.clone());
        if changed_text {
            // Text changed with Find open: drop the highlight pinned to
            // pre-edit offsets, then recompute once typing settles, on
            // the background executor, instead of scanning per keystroke.
            // The completion re-sets the highlight for the new text.
            self.editor_find.clear_highlight(cx);
            self.schedule_find_recompute(editor.clone(), window, cx);
            return;
        }
        // Cursor/selection movement only: resolve against the cached
        // ranges with no editor-text flattening and no regex execution.
        // A stale cache (an edit debounce is still pending) schedules the
        // settled recomputation rather than scanning on movement.
        if let Some(results) =
            self.cached_find_results(FindDirection::Selection(selection), editor, cx)
        {
            self.update_find_status(editor, &results, None, cx);
        } else {
            self.schedule_find_recompute(editor.clone(), window, cx);
        }
    }

    fn apply_seek_result(
        &mut self,
        editor: &Entity<EditorState>,
        results: &FindResults,
        edge: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(found) = &results.current {
            self.editor_find.previous_selection = Some(found.bytes.clone());
            select_editor_bytes(
                editor,
                found.bytes.clone(),
                self.focus_handle.clone(),
                window,
                cx,
            );
        }
        self.update_find_status(editor, results, Some(edge), cx);
    }

    pub(super) fn navigate_find(
        &mut self,
        backward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // F3 / Shift+F3 resolve against the cached ranges: on a cache hit
        // this allocates no editor text and runs no regex. On a miss (an
        // edit debounce is still pending) the step is queued against the
        // current cache key and applied when the background recomputation
        // lands, so navigation never scans on the UI thread either.
        if !self.editor_find.visible {
            return;
        }
        if let Some(editor) = self.active_editor() {
            let range = selected_bytes(&editor, window, cx);
            let direction = if backward {
                FindDirection::Before(range.start)
            } else {
                FindDirection::AtOrAfter(range.end)
            };
            if self.cache_is_current(&editor, cx) {
                let edge = if matches!(direction, FindDirection::Before(_)) {
                    "Start of file"
                } else {
                    "End of file"
                };
                let results =
                    find_in_matches(&self.editor_find.matches, direction, self.editor_find.wrap);
                self.apply_seek_result(&editor, &results, edge, window, cx);
            } else {
                self.schedule_find_recompute(editor.clone(), window, cx);
                if self.editor_find.pending_seeks.is_empty() {
                    // Seed replay from the selection at press time; later
                    // presses advance from the matches landed on.
                    self.editor_find.pending_seed = Some(range.clone());
                }
                self.editor_find.pending_seeks.push_back(backward);
            }
        }
    }

    fn seek_find(&mut self, direction: FindDirection, window: &mut Window, cx: &mut Context<Self>) {
        if !self.editor_find.visible {
            return;
        }
        let Some(editor) = self.active_editor() else {
            return;
        };
        let edge = if matches!(direction, FindDirection::Before(_)) {
            "Start of file"
        } else {
            "End of file"
        };
        if !self.cache_is_current(&editor, cx) {
            // Cache miss (new query or toggles, tab switch, or an edit
            // whose debounce has not settled): rebuild it once so this
            // navigation never acts on stale ranges. The rebuilt ranges
            // serve every subsequent cursor move and F3 step.
            self.recompute_find_matches_sync(&editor, cx);
        }
        let results = find_in_matches(&self.editor_find.matches, direction, self.editor_find.wrap);
        self.apply_seek_result(&editor, &results, edge, window, cx);
    }

    fn update_find_status(
        &mut self,
        editor: &Entity<EditorState>,
        results: &FindResults,
        edge: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        if let Some(found) = &results.current {
            let decorations = vec![
                RangeDecoration::new(found.bytes.clone())
                    .with_style(RangeDecorationStyle::Fill)
                    .with_color(gpui::hsla(0.12, 0.95, 0.48, 0.35)),
            ];
            if let Some(highlight) = &self.editor_find.highlight {
                highlight.set(decorations, cx);
            } else {
                self.editor_find.highlight = Some(editor.update(cx, |editor, cx| {
                    editor.create_range_decorations_collection(decorations, cx)
                }));
            }
        } else {
            self.editor_find.clear_highlight(cx);
        }

        let status = if let Some(found) = &results.current {
            format!("{} / {}", found.index, results.count)
        } else if results.count > 0 {
            edge.map_or_else(|| format!("– / {}", results.count), str::to_owned)
        } else if self.editor_find.query.read(cx).value().is_empty() {
            "Type to search".into()
        } else {
            "No matches".into()
        };
        if self.editor_find.status != status {
            self.editor_find.status = status;
            cx.notify();
        }
    }

    fn replace_find(&mut self, all: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.restore_task.is_some() || self.entry_write_task.is_some() {
            return;
        }
        let Some(editor) = self.active_editor() else {
            return;
        };
        let Some(query) = self.editor_find.pattern.as_ref() else {
            return;
        };
        let content = editor.read(cx).value();
        let replacement = self.editor_find.replacement.read(cx).value();
        if all {
            if let Some(value) = query.replace_all(content.as_ref(), replacement.as_ref()) {
                replace_editor_bytes(&editor, 0..content.len(), &value, window, cx);
                self.invalidate_find_cache_after_edit();
                // No synchronous rescan here: the resulting editor
                // `InputEvent::Change` invalidates the cache and drives
                // the debounced background recomputation.
            }
        } else {
            let selection = selected_bytes(&editor, window, cx);
            let results = query.find(
                content.as_ref(),
                FindDirection::Selection(selection.clone()),
                false,
            );
            if results.current.is_some() {
                let new_text = format!(
                    "{}{}{}",
                    &content[..selection.start],
                    replacement.as_ref(),
                    &content[selection.end..]
                );
                let new_matches = query.collect_matches(&new_text);
                replace_editor_bytes(&editor, selection, replacement.as_ref(), window, cx);
                self.invalidate_find_cache_after_edit();
                self.store_find_matches(&editor, new_matches, cx);
            }
            self.navigate_find(false, window, cx);
        }
    }

    pub(super) fn source_find_button(
        &self,
        padding: Pixels,
        palette: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        tool_button(
            "find-source",
            "Find",
            self.editor_find.visible,
            palette,
            cx,
            Self::open_find,
        )
        .flex()
        .items_center()
        .min_h(px(29.))
        .px(padding)
    }

    pub(super) fn source_find_panel(
        &self,
        palette: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let find = &self.editor_find;
        let can_replace = self.restore_task.is_none() && self.entry_write_task.is_none();
        div()
            .id("editor-find")
            .key_context("RefractFind")
            .capture_action(cx.listener(|view, _: &Escape, window, cx| {
                view.close_find(window, cx);
                cx.stop_propagation();
            }))
            .on_action(cx.listener(|view, _: &CloseFind, window, cx| view.close_find(window, cx)))
            .on_action(cx.listener(|view, _: &ConfirmFind, window, cx| {
                if view
                    .editor_find
                    .replacement
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window)
                {
                    view.replace_find(false, window, cx);
                } else {
                    view.navigate_find(false, window, cx);
                }
            }))
            .flex()
            .flex_none()
            .flex_wrap()
            .items_center()
            .gap_1()
            .px_4()
            .py_2()
            .bg(rgb(palette.surface))
            .border_b_1()
            .border_color(rgb(palette.border))
            .text_size(px(12.))
            .child(
                Input::new(&find.query)
                    .aria_label("Find in file")
                    .tab_index(3)
                    .w(px(140.))
                    .h(px(28.)),
            )
            .child(
                Input::new(&find.replacement)
                    .aria_label("Replace with")
                    .tab_index(3)
                    .w(px(140.))
                    .h(px(28.)),
            )
            .child(find_toggle(
                "match-case",
                "Match case",
                find.match_case,
                palette,
                cx,
                |view, window, cx| {
                    view.editor_find.match_case = !view.editor_find.match_case;
                    view.update_find_query(window, cx);
                },
            ))
            .child(find_toggle(
                "whole-word",
                "Whole word",
                find.whole_word,
                palette,
                cx,
                |view, window, cx| {
                    view.editor_find.whole_word = !view.editor_find.whole_word;
                    view.update_find_query(window, cx);
                },
            ))
            .child(find_toggle(
                "wrap-search",
                "Wrap",
                find.wrap,
                palette,
                cx,
                |view, _, cx| {
                    view.editor_find.wrap = !view.editor_find.wrap;
                    cx.notify();
                },
            ))
            .child(
                tool_button(
                    "previous-match",
                    "↑",
                    false,
                    palette,
                    cx,
                    |view, window, cx| view.navigate_find(true, window, cx),
                )
                .aria_label("Previous match"),
            )
            .child(
                tool_button(
                    "next-match",
                    "↓",
                    false,
                    palette,
                    cx,
                    |view, window, cx| view.navigate_find(false, window, cx),
                )
                .aria_label("Next match"),
            )
            .child(if can_replace {
                tool_button(
                    "replace-match",
                    "Replace",
                    false,
                    palette,
                    cx,
                    |view, window, cx| view.replace_find(false, window, cx),
                )
                .into_any_element()
            } else {
                div()
                    .text_color(rgb(palette.muted))
                    .child("Replace")
                    .into_any_element()
            })
            .child(if can_replace {
                tool_button(
                    "replace-all",
                    "All",
                    false,
                    palette,
                    cx,
                    |view, window, cx| view.replace_find(true, window, cx),
                )
                .aria_label("Replace all")
                .into_any_element()
            } else {
                div()
                    .text_color(rgb(palette.muted))
                    .child("All")
                    .into_any_element()
            })
            .child(
                div()
                    .text_color(rgb(palette.muted))
                    .child(find.status.clone()),
            )
            .child(
                tool_button("close-find", "×", false, palette, cx, Self::close_find)
                    .aria_label("Close find"),
            )
    }

    pub(super) fn find_shortcuts(cx: &Context<Self>) -> Div {
        div()
            .on_action(cx.listener(|view, _: &OpenFind, window, cx| view.open_find(window, cx)))
            .on_action(
                cx.listener(|view, _: &FindNext, window, cx| view.navigate_find(false, window, cx)),
            )
            .on_action(cx.listener(|view, _: &FindPrevious, window, cx| {
                view.navigate_find(true, window, cx)
            }))
    }

    pub(super) fn capture_editor_find(
        cx: &Context<Self>,
    ) -> impl Fn(&Search, &mut Window, &mut App) + 'static {
        cx.listener(|view, _, window, cx| {
            view.open_find(window, cx);
            cx.stop_propagation();
        })
    }
}

fn find_toggle<F>(
    id: &'static str,
    label: &'static str,
    checked: bool,
    palette: Palette,
    cx: &Context<Library>,
    toggle: F,
) -> impl IntoElement
where
    F: Fn(&mut Library, &mut Window, &mut Context<Library>) + Clone + 'static,
{
    let keyboard = toggle.clone();
    div()
        .id(id)
        .debug_selector(|| id.to_owned())
        .tab_index(3)
        .flex()
        .items_center()
        .gap_1()
        .rounded_sm()
        .px_1()
        .cursor_pointer()
        .focus(move |style| style.bg(rgb(palette.selection)))
        .child(
            div()
                .size(px(13.))
                .text_size(px(11.))
                .line_height(px(11.))
                .text_center()
                .rounded_sm()
                .border_1()
                .border_color(rgb(palette.input_border))
                .when(checked, |check| {
                    check
                        .bg(rgb(palette.focus))
                        .text_color(rgb(palette.surface))
                        .child("✓")
                }),
        )
        .child(label)
        .on_click(cx.listener(move |view, _, window, cx| toggle(view, window, cx)))
        .on_key_down(cx.listener(move |view, event: &KeyDownEvent, window, cx| {
            if event.keystroke.key == "space" {
                keyboard(view, window, cx);
            }
        }))
}

pub(super) fn selected_bytes(
    editor: &Entity<EditorState>,
    window: &mut Window,
    app: &mut App,
) -> Range<usize> {
    editor.update(app, |editor, cx| {
        let range = editor
            .selected_text_range(false, window, cx)
            .expect("text selection")
            .range;
        editor.text().offset_utf16_to_offset(range.start)
            ..editor.text().offset_utf16_to_offset(range.end)
    })
}

pub(super) fn replace_editor_bytes(
    editor: &Entity<EditorState>,
    bytes: Range<usize>,
    replacement: &str,
    window: &mut Window,
    app: &mut App,
) {
    editor.update(app, |editor, cx| {
        let text = editor.text();
        let range =
            text.offset_to_offset_utf16(bytes.start)..text.offset_to_offset_utf16(bytes.end);
        editor.replace_text_in_range(Some(range), replacement, window, cx);
    });
}

fn select_editor_bytes(
    editor: &Entity<EditorState>,
    bytes: Range<usize>,
    root: FocusHandle,
    window: &mut Window,
    cx: &mut Context<Library>,
) {
    let focused = window.focused(cx);
    let editor_focus = editor.read(cx).focus_handle(cx);
    let start = bytes.start;
    let end = bytes.end;
    let position = editor.read(cx).text().offset_to_position(start);
    // Only the matched text is read back (to count characters for the
    // deferred selection extension), never the whole document.
    let characters = editor
        .read(cx)
        .text()
        .slice(bytes)
        .to_string()
        .chars()
        .count();
    editor.update(cx, |editor, cx| {
        editor.set_cursor_position(position, window, cx)
    });
    if let Some(focused) = &focused {
        window.focus(focused, cx);
    }
    let editor = editor.downgrade();
    window.defer(cx, move |window, app| {
        if editor
            .upgrade()
            .is_none_or(|editor| editor.read(app).cursor() != start)
        {
            return;
        }
        if !root.contains(&editor_focus, window) {
            window.draw(app).clear(app);
        }
        if root.contains(&editor_focus, window) {
            extend_editor_selection(&editor_focus, characters, window, app);
        } else if let Some(editor) = editor.upgrade() {
            // The editor is not in the rendered frame (its file or
            // project tab was switched away before this defer ran), so
            // dispatching SelectRight would go nowhere. Set the range
            // directly so the match is selected when the editor returns.
            editor.update(app, |editor, cx| editor.set_selected_range(start..end, cx));
        }
    });
}

pub(super) fn extend_editor_selection(
    focus: &FocusHandle,
    characters: usize,
    window: &mut Window,
    app: &mut App,
) {
    // GPUI Component registers the selection action but keeps its Rust type private.
    let action = app
        .build_action("ui::SelectRight", None)
        .expect("GPUI select-right action");
    for _ in 0..characters {
        focus.dispatch_action(action.as_ref(), window, app);
    }
}

#[cfg(all(test, feature = "ui-tests"))]
mod tests {
    use super::*;
    use crate::{Root, initialize_app};
    use gpui::{Modifiers, TestAppContext};
    use refract_native::{ProjectFilePath, create_project};
    use std::fs;

    #[gpui::test]
    fn navigates_and_replaces_without_leaving_the_find_field(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        fs::write(
            projects.join(&project.id).join("main.tex"),
            "needle one\n🙂 needle two\n",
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
            library.update(app, |view, cx| view.open_project(project, window, cx));
        });
        cx.run_until_parked();
        cx.update(|window, app| {
            let state = library.read(app).active_editor().unwrap();
            state.update(app, |editor, cx| editor.focus(window, cx));
        });
        cx.simulate_keystrokes(if cfg!(target_os = "macos") {
            "cmd-f"
        } else {
            "ctrl-f"
        });
        cx.simulate_input("needle");
        cx.update(|window, app| {
            let view = library.read(app);
            assert!(view.editor_find.visible);
            assert_eq!(view.editor_find.status, "1 / 2");
            assert_eq!(
                view.editor_find.highlight.as_ref().unwrap().get_ranges(app),
                vec![0..6]
            );
            assert!(
                view.editor_find
                    .query
                    .read(app)
                    .focus_handle(app)
                    .is_focused(window)
            );
        });
        cx.simulate_keystrokes("enter");
        cx.update(|_, app| {
            let find = &library.read(app).editor_find;
            assert_eq!(find.status, "2 / 2");
            assert_eq!(
                find.highlight.as_ref().unwrap().get_ranges(app),
                vec![16..22]
            );
        });
        let wrap = cx.debug_bounds("wrap-search").unwrap();
        cx.simulate_click(wrap.center(), Modifiers::none());
        cx.simulate_keystrokes("f3");
        cx.update(|window, app| {
            let find = &library.read(app).editor_find;
            assert_eq!(find.status, "End of file");
            assert!(find.highlight.is_none());
            let replacement = find.replacement.clone();
            replacement.update(app, |input, cx| {
                input.set_value("$1", window, cx);
                input.focus(window, cx);
            });
        });
        cx.simulate_keystrokes("enter");
        cx.update(|window, app| {
            let view = library.read(app);
            assert_eq!(
                view.active_editor().unwrap().read(app).value().as_ref(),
                "needle one\n🙂 $1 two\n"
            );
            assert!(
                view.editor_find
                    .replacement
                    .read(app)
                    .focus_handle(app)
                    .is_focused(window)
            );
        });
        cx.simulate_click(wrap.center(), Modifiers::none());
        cx.simulate_keystrokes("f3");
        // The replace echo invalidates the cache and debounces the
        // recomputation; settle it so the queued F3 step lands.
        cx.executor().advance_clock(FIND_EDIT_DELAY);
        cx.run_until_parked();
        let highlight = cx.update(|_, app| {
            let highlight = library.read(app).editor_find.highlight.as_ref().unwrap();
            assert_eq!(highlight.get_ranges(app), vec![0..6]);
            highlight.clone()
        });
        cx.simulate_keystrokes("escape");
        cx.update(|_, app| assert!(highlight.get_ranges(app).is_empty()));
        cx.simulate_keystrokes(if cfg!(target_os = "macos") {
            "cmd-z"
        } else {
            "ctrl-z"
        });
        cx.update(|_, app| {
            let view = library.read(app);
            assert!(!view.editor_find.visible);
            assert!(view.editor_find.highlight.is_none());
            assert_eq!(
                view.active_editor().unwrap().read(app).value().as_ref(),
                "needle one\n🙂 needle two\n"
            );
        });
    }

    #[gpui::test]
    fn find_cache_invalidates_on_tab_switch_and_edit(cx: &mut TestAppContext) {
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        let dir = projects.join(&project.id);
        fs::write(dir.join("main.tex"), "needle one\nneedle two\n").unwrap();
        fs::write(dir.join("other.tex"), "needle needle needle\n").unwrap();
        cx.update(initialize_app);
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects, window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.update(|window, app| {
            library.update(app, |view, cx| view.open_project(project, window, cx));
        });
        cx.run_until_parked();
        cx.update(|window, app| {
            let state = library.read(app).active_editor().unwrap();
            state.update(app, |editor, cx| editor.focus(window, cx));
        });
        cx.simulate_keystrokes(if cfg!(target_os = "macos") {
            "cmd-f"
        } else {
            "ctrl-f"
        });
        cx.simulate_input("needle");
        let main_editor = cx.update(|_, app| {
            let view = library.read(app);
            let editor = view.active_editor().unwrap();
            assert_eq!(view.editor_find.status, "1 / 2");
            assert_eq!(view.editor_find.matches.len(), 2);
            assert!(view.cache_is_current(&editor, app));
            editor
        });

        // Tab switch: the cached ranges belong to the previous editor, so
        // the seek for the new file must miss and rebuild for other.tex.
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.open_file(ProjectFilePath::new("other.tex").unwrap(), window, cx)
            });
        });
        cx.run_until_parked();
        let other_editor = cx.update(|_, app| {
            let view = library.read(app);
            let editor = view.active_editor().unwrap();
            assert_ne!(editor, main_editor);
            assert_eq!(view.editor_find.status, "1 / 3");
            assert_eq!(view.editor_find.matches.len(), 3);
            assert!(view.cache_is_current(&editor, app));
            editor
        });

        // Edit: the Change event advances the revision, invalidating the
        // cache immediately; the debounced background recomputation then
        // settles it once typing stops.
        let revision_before = cx.update(|_, app| library.read(app).editor_find.doc_revision);
        cx.update(|window, app| {
            let len = other_editor.read(app).value().len();
            replace_editor_bytes(&other_editor, len..len, " needle\n", window, app);
        });
        let generation = cx.update(|_, app| {
            let view = library.read(app);
            assert!(view.editor_find.doc_revision > revision_before);
            assert!(!view.cache_is_current(&other_editor, app));
            view.editor_find.find_generation
        });

        // F3 during the debounce must not scan synchronously: it queues
        // the step and keeps the pending same-key recomputation (its
        // generation is unchanged) instead of restarting the debounce.
        // A second F3 queues behind the first instead of overwriting it.
        cx.simulate_keystrokes("f3");
        cx.simulate_keystrokes("f3");
        cx.update(|_, app| {
            let view = library.read(app);
            assert_eq!(view.editor_find.find_generation, generation);
            assert_eq!(view.editor_find.matches.len(), 3);
            // The pre-edit highlight is cleared for the debounce window
            // instead of pointing at stale offsets.
            assert!(view.editor_find.highlight.is_none());
            assert_eq!(view.editor_find.pending_seeks.len(), 2);
            assert_eq!(view.editor_find.pending_seed, Some(29..29));
            assert!(!view.cache_is_current(&other_editor, app));
        });

        // Moving the caret mid-debounce must not re-seed the queued steps:
        // replay still starts from the press-time selection (end of text),
        // not from the new caret position inside the second match.
        cx.update(|window, app| {
            let position = other_editor.read(app).text().offset_to_position(8);
            other_editor.update(app, |editor, cx| {
                editor.set_cursor_position(position, window, cx)
            });
        });
        cx.executor().advance_clock(FIND_EDIT_DELAY);
        cx.run_until_parked();

        // Both queued steps land in order with the recomputed cache: the
        // first wraps from the appended text to the first match, the
        // second advances to the next one.
        cx.update(|_, app| {
            let view = library.read(app);
            assert_eq!(view.editor_find.matches.len(), 4);
            assert!(view.cache_is_current(&other_editor, app));
            assert!(view.editor_find.pending_seeks.is_empty());
            assert!(view.editor_find.pending_seed.is_none());
            assert_eq!(view.editor_find.status, "2 / 4");
            assert_eq!(
                view.editor_find.highlight.as_ref().unwrap().get_ranges(app),
                vec![7..13]
            );
            assert_eq!(view.editor_find.matches, vec![0..6, 7..13, 14..20, 22..28]);
        });
    }

    #[gpui::test]
    fn find_seek_selection_survives_switching_files_before_the_deferred_extension(
        cx: &mut TestAppContext,
    ) {
        use gpui::EntityInputHandler as _;
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        let dir = projects.join(&project.id);
        fs::write(dir.join("main.tex"), "needle one\nneedle two\n").unwrap();
        fs::write(dir.join("other.tex"), "other\n").unwrap();
        cx.update(initialize_app);
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects, window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.update(|window, app| {
            library.update(app, |view, cx| view.open_project(project, window, cx));
        });
        cx.run_until_parked();
        let main_editor = cx.update(|window, app| {
            let state = library.read(app).active_editor().unwrap();
            state.update(app, |editor, cx| editor.focus(window, cx));
            state
        });
        cx.simulate_keystrokes(if cfg!(target_os = "macos") {
            "cmd-f"
        } else {
            "ctrl-f"
        });
        cx.simulate_input("needle");
        // Seek to the second match and switch files in the same update,
        // so the seek's deferred selection extension runs against a
        // frame where main.tex is no longer rendered (the same shape as
        // a project-tab switch before the defer).
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                assert_eq!(view.editor_find.status, "1 / 2");
                view.navigate_find(false, window, cx);
                view.open_file(ProjectFilePath::new("other.tex").unwrap(), window, cx);
            });
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.update(|window, app| {
            main_editor.update(app, |editor, cx| {
                let range = editor.selected_text_range(false, window, cx).unwrap().range;
                assert_eq!(range, 11..17);
                assert_eq!(
                    editor
                        .text_for_range(range, &mut None, window, cx)
                        .as_deref(),
                    Some("needle")
                );
            });
        });
    }
}
