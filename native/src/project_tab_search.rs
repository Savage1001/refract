use super::{
    Library, Palette, desktop_scrollbar,
    project_tabs::{ProjectTab, ProjectTabs},
};
use gpui::{
    AnyElement, App, BoxShadow, ClickEvent, Context, Entity, EntityInputHandler as _, FocusHandle,
    Focusable as _, FontWeight, HighlightStyle, Keystroke, MouseButton, MouseDownEvent,
    MouseMoveEvent, ObjectFit, RenderImage, ScrollHandle, SharedString, StyledText, Subscription,
    Window, div, img, point, prelude::*, px, rgb, rgba, svg,
};
use gpui_component::{
    Theme, ThemeMode, WindowExt as _,
    input::{Input, InputEvent, InputState},
    scroll::ScrollbarAxis,
};
use std::{collections::HashSet, ops::Range, sync::Arc};

/// State for the centered Spotlight-style project search overlay. Owned
/// by [`ProjectTabs`] and recreated on every open, so the query always
/// starts empty and the previous focus is captured from the window.
pub(super) struct ProjectTabSearch {
    pub(super) query: Entity<InputState>,
    pub(super) focus: FocusHandle,
    pub(super) selected: usize,
    /// Id of the row at `selected`, tracked so the selection follows
    /// its project when rows change around it (see
    /// [`selection_for_rows`]); `None` until the first clamp adopts
    /// the row at the numeric index.
    pub(super) selected_id: Option<String>,
    pub(super) scroll: ScrollHandle,
    pub(super) previous_focus: Option<FocusHandle>,
    _query_changes: Subscription,
}

/// One selectable row in the search results: a project that is already
/// open as a tab, or a closed library project that opens on selection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ProjectSearchRow {
    Open { id: String, name: String },
    Closed { id: String, name: String },
}

impl ProjectSearchRow {
    pub(super) fn id(&self) -> &str {
        match self {
            Self::Open { id, .. } | Self::Closed { id, .. } => id,
        }
    }

    pub(super) fn name(&self) -> &str {
        match self {
            Self::Open { name, .. } | Self::Closed { name, .. } => name,
        }
    }

    pub(super) fn is_open(&self) -> bool {
        matches!(self, Self::Open { .. })
    }
}

/// Folded lowercase shared by filtering ([`search_project_rows`]) and
/// highlighting ([`match_range`]), so a row that passes the filter
/// always highlights. Lowercasing is per character, except that the
/// Greek final sigma `ς` folds to `σ`: `Σ` lowercases to `σ` per
/// character but to `ς` word-finally under whole-string lowering,
/// which made matches depend on the query's casing and on what
/// followed the sigma in the name (an uppercase `ΟΣ` prefix did not
/// match `ΟΣΑ`, and a typed `οδος` matched `ΟΔΟΣ` with no highlight).
fn folded_lowercase(text: &str) -> String {
    text.chars()
        .flat_map(|ch| {
            ch.to_lowercase()
                .map(|lower| if lower == 'ς' { 'σ' } else { lower })
        })
        .collect()
}

/// Build the flattened result rows for a query. An empty query lists
/// only the open tabs, in strip order. A typed query searches by
/// case-insensitive substring across open tabs first (strip order),
/// then across closed library projects (library order), never listing
/// the same project id twice. A project that is already open is never
/// relisted as a closed library project, even when the library copy's
/// name matches but the open tab's does not.
pub(super) fn search_project_rows(
    query: &str,
    open_tabs: &[(String, String)],
    library_projects: &[(String, String)],
) -> Vec<ProjectSearchRow> {
    let term = folded_lowercase(query.trim());
    let mut listed: HashSet<&str> = HashSet::new();
    let mut rows = Vec::new();
    if term.is_empty() {
        for (id, name) in open_tabs {
            if listed.insert(id.as_str()) {
                rows.push(ProjectSearchRow::Open {
                    id: id.clone(),
                    name: name.clone(),
                });
            }
        }
        return rows;
    }
    for (id, name) in open_tabs {
        if !listed.contains(id.as_str()) && folded_lowercase(name).contains(&term) {
            listed.insert(id.as_str());
            rows.push(ProjectSearchRow::Open {
                id: id.clone(),
                name: name.clone(),
            });
        }
    }
    // Every open id is excluded from the closed section, matched or not.
    let open_ids: HashSet<&str> = open_tabs.iter().map(|(id, _)| id.as_str()).collect();
    for (id, name) in library_projects {
        if open_ids.contains(id.as_str())
            || listed.contains(id.as_str())
            || !folded_lowercase(name).contains(&term)
        {
            continue;
        }
        listed.insert(id.as_str());
        rows.push(ProjectSearchRow::Closed {
            id: id.clone(),
            name: name.clone(),
        });
    }
    rows
}

/// Whether the results list shows the `OPEN TABS` and `PROJECTS`
/// section headers. Headers appear only during a search that matched
/// at least one closed library project.
pub(super) fn section_headers(rows: &[ProjectSearchRow], searching: bool) -> (bool, bool) {
    let has_open = rows.iter().any(ProjectSearchRow::is_open);
    let has_closed = rows.iter().any(|row| !row.is_open());
    (searching && has_open && has_closed, searching && has_closed)
}

/// Scroll-list position of a flat row index, counting any section
/// header rows rendered before it.
pub(super) fn list_position(rows: &[ProjectSearchRow], searching: bool, flat: usize) -> usize {
    let (open_header, closed_header) = section_headers(rows, searching);
    let open_count = rows.iter().filter(|row| row.is_open()).count();
    let mut position = flat;
    if open_header {
        position += 1;
    }
    if closed_header && flat >= open_count {
        position += 1;
    }
    position
}

/// Byte range of the query inside `name`, for highlighting the match.
/// Matching is case-insensitive over the trimmed query, folded
/// exactly as in [`search_project_rows`] (see [`folded_lowercase`]).
/// The search runs over lowered characters mapped back to their
/// original byte ranges, so a match always lands on whole characters
/// of `name` even when lowercasing changes a character's byte length.
pub(super) fn match_range(name: &str, query: &str) -> Option<Range<usize>> {
    let term: Vec<char> = query
        .trim()
        .chars()
        .flat_map(|ch| {
            ch.to_lowercase()
                .map(|lower| if lower == 'ς' { 'σ' } else { lower })
        })
        .collect();
    if term.is_empty() {
        return None;
    }
    let lowered: Vec<(usize, usize, char)> = name
        .char_indices()
        .flat_map(|(start, ch)| {
            let end = start + ch.len_utf8();
            ch.to_lowercase()
                .map(move |lower| (start, end, if lower == 'ς' { 'σ' } else { lower }))
        })
        .collect();
    lowered
        .windows(term.len())
        .position(|window| window.iter().map(|(_, _, ch)| *ch).eq(term.iter().copied()))
        .map(|start| (lowered[start].0, lowered[start + term.len() - 1].1))
        .map(|(start, end)| start..end)
}

/// Reconcile a selection with the current rows. The tracked
/// `selected_id` wins when its row still exists, so removing or
/// inserting a row above the selection does not silently retarget
/// it; a missing id (or no id) falls back to clamping the numeric
/// index, and an empty list selects nothing (index 0).
pub(super) fn selection_for_rows(
    selected: usize,
    selected_id: Option<&str>,
    rows: &[ProjectSearchRow],
) -> usize {
    if rows.is_empty() {
        return 0;
    }
    if let Some(id) = selected_id
        && let Some(position) = rows.iter().position(|row| row.id() == id)
    {
        return position;
    }
    selected.min(rows.len() - 1)
}

/// Move a selection within `len` rows with wrap-around. A stale index
/// past the end clamps to the last row before moving.
pub(super) fn wrap_selection(current: usize, len: usize, forward: bool) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let current = current.min(len - 1);
    Some(if forward {
        (current + 1) % len
    } else {
        (current + len - 1) % len
    })
}

impl Library {
    /// The currently viewed PDF page raster for read-only previews,
    /// when this library has a project selection.
    pub(super) fn current_page_image(&self, cx: &App) -> Option<Arc<RenderImage>> {
        self.selection
            .as_ref()?
            .build
            .preview
            .read(cx)
            .current_page_image()
    }
}

impl ProjectTabs {
    /// Currently visible search rows for the picker's query. Closed
    /// projects come from the home library list; while it has not
    /// loaded, only open tabs can match.
    fn search_rows(&self, cx: &App) -> Vec<ProjectSearchRow> {
        let query = self
            .tab_search
            .as_ref()
            .map(|search| search.query.read(cx).value().to_string())
            .unwrap_or_default();
        let open_tabs: Vec<(String, String)> = self
            .projects
            .iter()
            .map(|tab| (tab.id.clone(), tab.name.clone()))
            .collect();
        let library_projects: Vec<(String, String)> = match &self.home.read(cx).projects {
            Some(Ok(projects)) => projects
                .iter()
                .map(|project| (project.id.clone(), project.name.clone()))
                .collect(),
            _ => Vec::new(),
        };
        search_project_rows(&query, &open_tabs, &library_projects)
    }

    pub(super) fn clamp_search_selection(&mut self, cx: &App) {
        let rows = self.search_rows(cx);
        if let Some(search) = &mut self.tab_search {
            let selected =
                selection_for_rows(search.selected, search.selected_id.as_deref(), &rows);
            search.selected = selected;
            let selected_id = rows.get(selected).map(|row| row.id());
            if search.selected_id.as_deref() != selected_id {
                search.selected_id = selected_id.map(|id| id.to_owned());
            }
        }
    }

    /// Thumbnail for a search row: an open tab's currently viewed PDF
    /// page first, then the cached first-page thumbnail, then nothing
    /// (the row renders a blank placeholder frame). All lookups reuse
    /// existing `Arc` handles; nothing rasterizes here.
    pub(super) fn search_thumbnail(
        &self,
        row: &ProjectSearchRow,
        cx: &App,
    ) -> Option<Arc<RenderImage>> {
        let from_home = |id: &str, tabs: &Self| tabs.home.read(cx).thumbnails.preview(id);
        match row {
            ProjectSearchRow::Open { id, .. } => {
                let tab: Option<&ProjectTab> = self.projects.iter().find(|tab| &tab.id == id);
                tab.and_then(|tab| tab.view.read(cx).current_page_image(cx))
                    .or_else(|| from_home(id, self))
            }
            ProjectSearchRow::Closed { id, .. } => from_home(id, self),
        }
    }

    pub(super) fn toggle_project_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.tab_search.is_some() {
            self.close_project_search(window, cx);
        } else {
            self.open_project_search(window, cx);
        }
    }

    pub(super) fn open_project_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.tab_search.is_some()
            || self.blocks_active_input()
            || !self.can_switch()
            || self.home.read(cx).settings.dialog_open()
            || window.has_active_dialog(cx)
        {
            return;
        }
        self.cancel_tab_drag(window, cx);
        let previous_focus = window.focused(cx);
        let query = cx.new(|cx| InputState::new(window, cx).placeholder("Search projects..."));
        let query_changes = cx.subscribe(&query, |tabs, _query, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                if let Some(search) = &mut tabs.tab_search {
                    search.selected = 0;
                    search.selected_id = None;
                    search.scroll.set_offset(point(px(0.), px(0.)));
                }
                cx.notify();
            }
        });
        let selected = self.active_index().unwrap_or(0);
        self.tab_search = Some(ProjectTabSearch {
            query: query.clone(),
            focus: cx.focus_handle(),
            selected,
            selected_id: None,
            scroll: ScrollHandle::new(),
            previous_focus,
            _query_changes: query_changes,
        });
        self.clamp_search_selection(cx);
        let input_focus = query.read(cx).focus_handle(cx);
        window.focus(&input_focus, cx);
        cx.notify();
    }

    pub(super) fn close_project_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(search) = self.tab_search.take() else {
            return;
        };
        if let Some(previous_focus) = &search.previous_focus {
            window.focus(previous_focus, cx);
        }
        cx.notify();
    }

    /// Handle a keystroke intercepted while the picker is open.
    /// Returns true when the key was consumed (navigation, confirm,
    /// dismiss) and must not reach the editor or tab strip.
    pub(super) fn handle_project_search_key(
        &mut self,
        keystroke: &Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.tab_search.is_none() {
            return false;
        }
        // Let an IME composition consume its keys (including Escape to
        // cancel the candidate) instead of dismissing the picker.
        let composing = self.tab_search.as_ref().is_some_and(|search| {
            search.query.update(cx, |input, cx| {
                input.marked_text_range(window, cx).is_some()
            })
        });
        if composing {
            return false;
        }
        // Only plain (unmodified) navigation/confirm/dismiss keys are
        // the picker's; modified shortcuts pass through untouched.
        let modifiers = &keystroke.modifiers;
        if modifiers.control || modifiers.platform || modifiers.alt || modifiers.shift {
            return false;
        }
        match keystroke.key.as_str() {
            "escape" => {
                self.close_project_search(window, cx);
                true
            }
            "down" => {
                self.move_search_selection(true, cx);
                true
            }
            "up" => {
                self.move_search_selection(false, cx);
                true
            }
            "enter" => {
                self.activate_search_selection(window, cx);
                true
            }
            _ => false,
        }
    }

    fn move_search_selection(&mut self, forward: bool, cx: &mut Context<Self>) {
        // Reconcile by tracked id first, so a row change since the
        // last render cannot retarget the wrap-around starting point.
        self.clamp_search_selection(cx);
        let rows = self.search_rows(cx);
        let searching = self
            .tab_search
            .as_ref()
            .is_some_and(|search| !search.query.read(cx).value().trim().is_empty());
        let Some(search) = &mut self.tab_search else {
            return;
        };
        let Some(selected) = wrap_selection(search.selected, rows.len(), forward) else {
            search.selected = 0;
            search.selected_id = None;
            cx.notify();
            return;
        };
        search.selected = selected;
        search.selected_id = rows.get(selected).map(|row| row.id().to_owned());
        search
            .scroll
            .scroll_to_item(list_position(&rows, searching, selected));
        cx.notify();
    }

    fn activate_search_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.clamp_search_selection(cx);
        let selected = self.tab_search.as_ref().map_or(0, |search| search.selected);
        let Some(row) = self.search_rows(cx).into_iter().nth(selected) else {
            return;
        };
        self.activate_search_row(row, false, window, cx);
    }

    fn activate_search_row(
        &mut self,
        row: ProjectSearchRow,
        pointer: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A row captured at render time can be stale by activation
        // time (its tab closed or its library project vanished while
        // the picker was open). Keep the picker open and re-clamp to
        // the fresh rows instead of dismissing it without activating
        // anything.
        let closed_project = match &row {
            ProjectSearchRow::Closed { id, .. } => match &self.home.read(cx).projects {
                Some(Ok(projects)) => projects.iter().find(|project| &project.id == id).cloned(),
                _ => None,
            },
            ProjectSearchRow::Open { .. } => None,
        };
        let stale = match &row {
            ProjectSearchRow::Open { id, .. } => !self.projects.iter().any(|tab| &tab.id == id),
            ProjectSearchRow::Closed { .. } => closed_project.is_none(),
        };
        if stale {
            self.clamp_search_selection(cx);
            cx.notify();
            return;
        }
        // Confirming a row dismisses the picker without restoring
        // the pre-picker focus first: activation below moves focus
        // straight to the selected tab, with no churn in between.
        self.active_view().update(cx, |view, cx| {
            view.keyboard_focus = !pointer;
            cx.notify();
        });
        match row {
            ProjectSearchRow::Open { id, .. } => {
                self.tab_search = None;
                if pointer {
                    self.activate_from_pointer(Some(id), window, cx);
                } else {
                    self.activate(Some(id), window, cx);
                }
            }
            ProjectSearchRow::Closed { .. } => {
                self.tab_search = None;
                if let Some(project) = closed_project {
                    self.attach_project(project, false, true, window, cx);
                }
            }
        }
    }

    /// Close-button handler for an open-tab row: close that tab
    /// without activating it, keep the picker open, and re-clamp the
    /// selection to the shrinking result list.
    fn close_search_row(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.close_project(id, window, cx);
        self.clamp_search_selection(cx);
        cx.notify();
    }
}

fn thumbnail_cell(image: Option<Arc<RenderImage>>, palette: Palette, flat: usize) -> AnyElement {
    let frame = div()
        .flex_none()
        .w(px(24.))
        .h(px(31.))
        .rounded(px(3.))
        .border_1()
        .border_color(rgb(palette.input_border))
        .overflow_hidden();
    match image {
        Some(image) => frame
            .debug_selector(move || format!("project-tab-search-thumb-{flat}"))
            .bg(rgb(0xffffff))
            .child(img(image).w_full().h_full().object_fit(ObjectFit::Contain))
            .into_any_element(),
        None => frame
            .debug_selector(move || format!("project-tab-search-thumb-placeholder-{flat}"))
            .bg(rgb(palette.canvas))
            .flex()
            .flex_col()
            .gap(px(3.))
            .p(px(4.))
            .children([
                div()
                    .w_full()
                    .h(px(2.))
                    .rounded_full()
                    .bg(rgb(palette.border)),
                div()
                    .w(px(10.))
                    .h(px(2.))
                    .rounded_full()
                    .bg(rgb(palette.border)),
                div()
                    .w(px(13.))
                    .h(px(2.))
                    .rounded_full()
                    .bg(rgb(palette.border)),
            ])
            .into_any_element(),
    }
}

fn search_row_element(
    tabs: &ProjectTabs,
    row: &ProjectSearchRow,
    flat: usize,
    selected: bool,
    query: &str,
    palette: Palette,
    cx: &Context<ProjectTabs>,
) -> AnyElement {
    let name = row.name().to_owned();
    let is_active = tabs.active.as_deref() == Some(row.id());
    let image = tabs.search_thumbnail(row, cx);
    let name_element: AnyElement = match match_range(&name, query) {
        Some(range) => StyledText::new(name.clone())
            .with_highlights([(
                range,
                HighlightStyle {
                    color: Some(rgb(palette.focus).into()),
                    background_color: Some(rgba((palette.accent << 8) | 0x2e).into()),
                    ..Default::default()
                },
            )])
            .into_any_element(),
        None => div().child(name.clone()).into_any_element(),
    };
    let close_button = match row {
        ProjectSearchRow::Open { id, .. } => {
            let close_id = id.clone();
            let label = format!("Close {name}");
            div()
                .id(("project-tab-search-close", flat))
                .debug_selector(move || format!("project-tab-search-close-{flat}"))
                .role(gpui::Role::Button)
                .aria_label(label)
                .flex_none()
                .w(px(22.))
                .h(px(22.))
                .rounded(px(5.))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .text_color(rgb(palette.sidebar_muted))
                .when(!selected, |button| {
                    button
                        .opacity(0.)
                        .group_hover("project-tab-search-row", |style| style.opacity(1.))
                })
                .hover(move |style| style.bg(rgb(palette.selection)))
                .focus(move |style| style.opacity(1.))
                .child(svg().path("refract/close.svg").size(px(13.)))
                .on_click(cx.listener(move |tabs, event: &ClickEvent, window, cx| {
                    if matches!(event, ClickEvent::Mouse(_) | ClickEvent::Touch(_)) {
                        cx.stop_propagation();
                        tabs.close_search_row(&close_id, window, cx);
                    }
                }))
                .into_any_element()
        }
        ProjectSearchRow::Closed { .. } => div().into_any_element(),
    };
    let click_row = row.clone();
    let hover_id = row.id().to_owned();
    div()
        .id(SharedString::from(format!("project-tab-search-row-{flat}")))
        .debug_selector(move || format!("project-tab-search-row-{flat}"))
        .group("project-tab-search-row")
        .role(gpui::Role::Tab)
        .aria_label(name.clone())
        .aria_selected(selected)
        .flex()
        .items_center()
        .justify_between()
        .gap(px(10.))
        .px(px(10.))
        .py(px(6.))
        .rounded(px(7.))
        .cursor_pointer()
        .hover(move |style| style.bg(rgb(palette.hover)))
        .when(selected, |row| row.bg(rgb(palette.selection)))
        .on_mouse_move(
            cx.listener(move |tabs, _event: &MouseMoveEvent, _window, cx| {
                if let Some(search) = &mut tabs.tab_search
                    && (search.selected != flat
                        || search.selected_id.as_deref() != Some(hover_id.as_str()))
                {
                    search.selected = flat;
                    search.selected_id = Some(hover_id.clone());
                    cx.notify();
                }
            }),
        )
        .on_click(cx.listener(move |tabs, event: &ClickEvent, window, cx| {
            let pointer = matches!(event, ClickEvent::Mouse(_) | ClickEvent::Touch(_));
            tabs.activate_search_row(click_row.clone(), pointer, window, cx);
        }))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(9.))
                .min_w_0()
                .flex_1()
                .child(thumbnail_cell(image, palette, flat))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(px(13.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(palette.text))
                        .child(name_element),
                )
                .when(is_active, |left| {
                    left.child(
                        div()
                            .flex_none()
                            .px(px(6.))
                            .py(px(1.))
                            .rounded_full()
                            .bg(rgba((palette.accent << 8) | 0x26))
                            .text_size(px(10.5))
                            .text_color(rgb(palette.focus))
                            .child("Active"),
                    )
                }),
        )
        .child(close_button)
        .into_any_element()
}

fn section_header(
    label: &'static str,
    selector: &'static str,
    palette: Palette,
    divider: bool,
) -> AnyElement {
    div()
        .debug_selector(|| selector.into())
        .when(divider, |header| {
            header
                .border_t_1()
                .border_color(rgb(palette.border))
                .mt(px(4.))
                .pt(px(8.))
        })
        .px(px(10.))
        .pt(px(6.))
        .pb(px(2.))
        .text_size(px(10.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(rgb(palette.muted))
        .child(label)
        .into_any_element()
}

pub(super) fn project_tab_search_overlay(
    tabs: &ProjectTabs,
    window: &mut Window,
    cx: &Context<ProjectTabs>,
) -> Option<AnyElement> {
    let search = tabs.tab_search.as_ref()?;
    let palette = Palette::for_theme(cx);
    let query = search.query.read(cx).value().to_string();
    let searching = !query.trim().is_empty();
    let rows = tabs.search_rows(cx);
    let open_count = rows.iter().filter(|row| row.is_open()).count();
    let (open_header, closed_header) = section_headers(&rows, searching);
    let selected = if rows.is_empty() {
        0
    } else {
        search.selected.min(rows.len() - 1)
    };
    let selected_is_closed = rows.get(selected).is_some_and(|row| !row.is_open());

    let mut items: Vec<AnyElement> = Vec::new();
    if searching && rows.is_empty() {
        items.push(
            div()
                .flex()
                .justify_center()
                .py(px(24.))
                .text_size(px(12.5))
                .text_color(rgb(palette.muted))
                .child(format!("No projects matching \"{}\"", query.trim()))
                .into_any_element(),
        );
    } else if !searching && rows.is_empty() {
        items.push(
            div()
                .flex()
                .justify_center()
                .py(px(24.))
                .text_size(px(12.5))
                .text_color(rgb(palette.muted))
                .child("No open tabs")
                .into_any_element(),
        );
    } else {
        if open_header {
            items.push(section_header(
                "OPEN TABS",
                "project-tab-search-header-open",
                palette,
                false,
            ));
        }
        for (flat, row) in rows.iter().enumerate() {
            if flat == open_count && closed_header {
                items.push(section_header(
                    "PROJECTS",
                    "project-tab-search-header-projects",
                    palette,
                    open_header,
                ));
            }
            items.push(search_row_element(
                tabs,
                row,
                flat,
                flat == selected,
                &query,
                palette,
                cx,
            ));
        }
    }

    let hint = |glyph: &str, label: &str| {
        div()
            .flex()
            .items_center()
            .gap(px(4.))
            .child(div().text_color(rgb(palette.text)).child(glyph.to_owned()))
            .child(div().child(label.to_owned()))
    };
    let count_label = if searching {
        match rows.len() {
            1 => "1 result".to_owned(),
            count => format!("{count} results"),
        }
    } else {
        format!("{} open", tabs.projects.len())
    };

    let width = (window.viewport_size().width - px(32.)).clamp(px(0.), px(470.));
    let top = (window.viewport_size().height * 0.13).clamp(px(12.), px(140.));
    let scrim = match Theme::global(cx).mode {
        ThemeMode::Dark => rgba(0x00000080),
        ThemeMode::Light => rgba(0x0f172a38),
    };

    let dialog = div()
        .id("project-tab-search-dialog")
        .debug_selector(|| "project-tab-search-dialog".into())
        .role(gpui::Role::Dialog)
        .track_focus(&search.focus)
        .w(width)
        .flex()
        .flex_col()
        .overflow_hidden()
        .rounded(px(12.))
        .border_1()
        .border_color(rgb(palette.input_border))
        .bg(rgb(palette.surface))
        .text_color(rgb(palette.text))
        .shadow(vec![
            BoxShadow {
                inset: false,
                color: rgba(palette.shadow).into(),
                offset: point(px(0.), px(14.)),
                blur_radius: px(38.),
                spread_radius: px(0.),
            },
            BoxShadow {
                inset: false,
                color: rgba(palette.shadow).into(),
                offset: point(px(0.), px(2.)),
                blur_radius: px(8.),
                spread_radius: px(0.),
            },
        ])
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|_tabs, _event: &MouseDownEvent, _window, cx| {
                cx.stop_propagation();
            }),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(9.))
                .px(px(12.))
                .py(px(10.))
                .border_b_2()
                .border_color(rgb(palette.accent))
                .child(
                    svg()
                        .path("refract/search.svg")
                        .size(px(15.))
                        .flex_none()
                        .text_color(rgb(palette.muted)),
                )
                .child(
                    div().flex_1().min_w_0().child(
                        Input::new(&search.query)
                            .aria_label("Search projects")
                            .appearance(false)
                            .text_size(px(13.))
                            .px(px(0.)),
                    ),
                )
                .child(
                    div()
                        .flex_none()
                        .rounded(px(5.))
                        .border_1()
                        .border_color(rgb(palette.input_border))
                        .px(px(5.))
                        .py(px(1.))
                        .text_size(px(10.5))
                        .text_color(rgb(palette.sidebar_muted))
                        .child("Esc"),
                ),
        )
        .child(
            div()
                .relative()
                .child(
                    div()
                        .id("project-tab-search-list")
                        .debug_selector(|| "project-tab-search-list".into())
                        .max_h(px(344.))
                        .overflow_y_scroll()
                        .track_scroll(&search.scroll)
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .p(px(6.))
                        .children(items),
                )
                .child(desktop_scrollbar(&search.scroll, palette).axis(ScrollbarAxis::Vertical)),
        )
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.))
                .border_t_1()
                .border_color(rgb(palette.border))
                .bg(rgb(palette.canvas))
                .px(px(14.))
                .py(px(8.))
                .text_size(px(11.))
                .text_color(rgb(palette.muted))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(12.))
                        .child(hint("↑↓", "Navigate"))
                        .child(hint("↵", if selected_is_closed { "Open" } else { "Jump" }))
                        .child(hint("Esc", "Close")),
                )
                .child(div().flex_none().child(count_label)),
        );

    Some(
        div()
            .absolute()
            .inset_0()
            .occlude()
            .bg(scrim)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|tabs, _event: &MouseDownEvent, window, cx| {
                    tabs.close_project_search(window, cx);
                }),
            )
            // Non-left presses must not leak through the scrim to the
            // tab strip or workspace underneath.
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|_tabs, _event: &MouseDownEvent, _window, cx| {
                    cx.stop_propagation();
                }),
            )
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener(|_tabs, _event: &MouseDownEvent, _window, cx| {
                    cx.stop_propagation();
                }),
            )
            .child(div().flex().justify_center().w_full().pt(top).child(dialog))
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
        items
            .iter()
            .map(|(id, name)| (id.to_string(), name.to_string()))
            .collect()
    }

    #[test]
    fn empty_query_lists_only_open_tabs_in_strip_order() {
        let open = pairs(&[("1", "Alpha"), ("2", "Beta")]);
        let library = pairs(&[("1", "Alpha"), ("2", "Beta"), ("3", "Gamma")]);
        assert_eq!(
            search_project_rows("", &open, &library),
            vec![
                ProjectSearchRow::Open {
                    id: "1".into(),
                    name: "Alpha".into()
                },
                ProjectSearchRow::Open {
                    id: "2".into(),
                    name: "Beta".into()
                },
            ]
        );
        // Whitespace-only queries behave as empty.
        assert_eq!(search_project_rows("  ", &open, &library).len(), 2);
    }

    #[test]
    fn typed_query_searches_open_then_closed_without_duplicate_ids() {
        let open = pairs(&[("1", "Alpha"), ("2", "Beta")]);
        let library = pairs(&[("1", "Alpha"), ("2", "Beta"), ("3", "Gamma")]);
        // "a" matches every name; the open copies win and the library
        // duplicates are dropped.
        assert_eq!(
            search_project_rows("A", &open, &library),
            vec![
                ProjectSearchRow::Open {
                    id: "1".into(),
                    name: "Alpha".into()
                },
                ProjectSearchRow::Open {
                    id: "2".into(),
                    name: "Beta".into()
                },
                ProjectSearchRow::Closed {
                    id: "3".into(),
                    name: "Gamma".into()
                },
            ]
        );
        // "amm" matches only the closed project.
        assert_eq!(
            search_project_rows("amm", &open, &library),
            vec![ProjectSearchRow::Closed {
                id: "3".into(),
                name: "Gamma".into()
            }]
        );
        assert!(search_project_rows("zzz", &open, &library).is_empty());
    }

    #[test]
    fn open_projects_are_never_relisted_as_closed() {
        // The library copy's name matches but the open tab's does
        // not: the already-open project must not reappear as a
        // closed row (only the genuinely closed "2" does).
        let open = pairs(&[("1", "Alpha")]);
        let library = pairs(&[("1", "Alpine"), ("2", "Alpine")]);
        assert_eq!(
            search_project_rows("Alpine", &open, &library),
            vec![ProjectSearchRow::Closed {
                id: "2".into(),
                name: "Alpine".into()
            }]
        );
        // Duplicate open ids list once, in both query modes.
        let dup_open = pairs(&[("1", "Alpha"), ("1", "Beta")]);
        assert_eq!(search_project_rows("", &dup_open, &[]).len(), 1);
        assert_eq!(search_project_rows("a", &dup_open, &[]).len(), 1);
        // A non-matching first library entry with an id must not
        // block a later matching entry with the same id, and the
        // id still lists only once.
        let dup_library = pairs(&[("3", "Beta"), ("3", "Gamma"), ("3", "Gamma")]);
        assert_eq!(
            search_project_rows("amm", &[], &dup_library),
            vec![ProjectSearchRow::Closed {
                id: "3".into(),
                name: "Gamma".into()
            }]
        );
    }

    #[test]
    fn section_headers_follow_the_match_mix() {
        let open = |id: &str| ProjectSearchRow::Open {
            id: id.into(),
            name: id.into(),
        };
        let closed = |id: &str| ProjectSearchRow::Closed {
            id: id.into(),
            name: id.into(),
        };
        assert_eq!(section_headers(&[], true), (false, false));
        assert_eq!(section_headers(&[open("1")], true), (false, false));
        assert_eq!(section_headers(&[closed("1")], true), (false, true));
        assert_eq!(
            section_headers(&[open("1"), closed("2")], true),
            (true, true)
        );
        assert_eq!(
            section_headers(&[open("1"), closed("2")], false),
            (false, false)
        );
    }

    #[test]
    fn list_position_counts_header_rows() {
        let rows = vec![
            ProjectSearchRow::Open {
                id: "1".into(),
                name: "Alpha".into(),
            },
            ProjectSearchRow::Open {
                id: "2".into(),
                name: "Beta".into(),
            },
            ProjectSearchRow::Closed {
                id: "3".into(),
                name: "Gamma".into(),
            },
        ];
        assert_eq!(list_position(&rows, true, 0), 1);
        assert_eq!(list_position(&rows, true, 1), 2);
        assert_eq!(list_position(&rows, true, 2), 4);
        assert_eq!(list_position(&rows, false, 2), 2);
    }

    #[test]
    fn match_range_is_case_insensitive_and_trimmed() {
        assert_eq!(match_range("Alpha Paper", "paper"), Some(6..11));
        assert_eq!(match_range("Alpha Paper", "ALP"), Some(0..3));
        assert_eq!(match_range("Alpha Paper", "  pha  "), Some(2..5));
        assert_eq!(match_range("Alpha Paper", ""), None);
        assert_eq!(match_range("Alpha Paper", "zzz"), None);
        // Lowercasing İ grows it by a byte; the range must still map
        // back to the original characters ("tan" at bytes 3..6).
        assert_eq!(match_range("İstanbul", "tan"), Some(3..6));
    }

    #[test]
    fn greek_sigma_matches_regardless_of_case_or_position() {
        // Whole-string lowering turns a word-final Σ into ς, so
        // filtering and highlighting used to disagree, and an
        // uppercase sigma-terminated prefix failed against a name
        // whose sigma is medial. All sigma variants fold together.
        let open = pairs(&[("1", "ΟΣΑ")]);
        assert_eq!(search_project_rows("ΟΣ", &open, &[]).len(), 1);
        assert_eq!(search_project_rows("οσ", &open, &[]).len(), 1);
        let open = pairs(&[("1", "ΟΔΟΣ")]);
        assert_eq!(search_project_rows("οδος", &open, &[]).len(), 1);
        assert_eq!(match_range("ΟΔΟΣ", "οδος"), Some(0..8));
        assert_eq!(match_range("ΟΣΑ", "ΟΣ"), Some(0..4));
        assert_eq!(match_range("ΟΔΟΣΑ", "οδος"), Some(0..8));
        assert_eq!(match_range("ΣΣ", "σς"), Some(0..4));
    }

    #[test]
    fn wrap_selection_wraps_and_clamps() {
        assert_eq!(wrap_selection(0, 3, true), Some(1));
        assert_eq!(wrap_selection(2, 3, true), Some(0));
        assert_eq!(wrap_selection(0, 3, false), Some(2));
        assert_eq!(wrap_selection(9, 3, true), Some(0));
        assert_eq!(wrap_selection(9, 3, false), Some(1));
        assert_eq!(wrap_selection(0, 0, true), None);
    }

    #[test]
    fn selection_for_rows_tracks_the_selected_id() {
        let open = |id: &str| ProjectSearchRow::Open {
            id: id.into(),
            name: id.into(),
        };
        let (a, b, c) = (open("a"), open("b"), open("c"));
        // Removing the row above the selection keeps it on "c".
        assert_eq!(selection_for_rows(2, Some("c"), &[b.clone(), c.clone()]), 1);
        // Inserting a row above it shifts the selection with it.
        assert_eq!(
            selection_for_rows(0, Some("c"), &[a.clone(), b.clone(), c.clone()]),
            2
        );
        // Removing the selected row itself clamps to the new last row.
        assert_eq!(
            selection_for_rows(2, Some("c"), std::slice::from_ref(&b)),
            0
        );
        assert_eq!(selection_for_rows(1, Some("b"), &[a.clone(), c.clone()]), 1);
        // Without a tracked id the numeric index clamps as before.
        assert_eq!(selection_for_rows(9, None, &[a, b, c]), 2);
        assert_eq!(selection_for_rows(5, Some("gone"), &[]), 0);
    }
}
