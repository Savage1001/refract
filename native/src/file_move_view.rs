use super::{
    FileDropZone, FileTreeDrag, FileTreeScroll, Library, Palette, ProjectEntry, Selection,
    WriteLane,
};
use gpui::{
    Bounds, Context, Div, Entity, FocusHandle, KeyDownEvent, Keystroke, MouseButton, Pixels, Point,
    SharedString, Stateful, Subscription, WeakEntity, Window, anchored, canvas, deferred, div,
    point, prelude::*, px, rems, rgb, svg,
};
use gpui_component::{
    ActiveTheme, ThemeStyled, WindowExt,
    input::{Input, InputEvent, InputState},
    tooltip::Tooltip,
};
use refract_native::{
    Project, ProjectEntryKind, ProjectEntryMove, ProjectFilePath,
    move_project_entry_with_references, project_tree,
    versions::{Version, list_versions},
};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{self, Read as _, Write as _},
    path::{Path, PathBuf},
    rc::Rc,
    time::Instant,
};

const MAX_FILE_ORDER_BYTES: u64 = 2 * 1024 * 1024;

pub(super) struct EntryMoveDraft {
    source: ProjectFilePath,
    kind: ProjectEntryKind,
    field: Entity<InputState>,
    error: Rc<RefCell<Option<String>>>,
    busy: Rc<Cell<bool>>,
    _watch_input: Subscription,
}

pub(super) struct EntryMenu {
    path: ProjectFilePath,
    position: Point<Pixels>,
    focus: FocusHandle,
    origin: Option<FocusHandle>,
    actions: Vec<(EntryAction, FocusHandle)>,
    _focus_out: Subscription,
}

#[derive(Clone, Copy)]
enum EntryAction {
    AddItems,
    NewSubfolder,
    MoveFolder,
    RenameFile,
    DownloadFile,
    Delete(ProjectEntryKind),
}

impl EntryAction {
    fn icon(self) -> &'static str {
        match self {
            Self::AddItems => "refract/plus.svg",
            Self::NewSubfolder => "refract/folder-plus.svg",
            Self::MoveFolder | Self::RenameFile => "refract/pencil.svg",
            Self::DownloadFile => "refract/download.svg",
            Self::Delete(_) => "refract/trash.svg",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::AddItems => "Add items",
            Self::NewSubfolder => "New subfolder",
            Self::MoveFolder => "Move or rename folder",
            Self::RenameFile => "Rename file",
            Self::DownloadFile => "Download file",
            Self::Delete(ProjectEntryKind::File) => "Delete file",
            Self::Delete(ProjectEntryKind::Folder) => "Delete folder",
        }
    }
}

#[derive(Clone)]
pub(super) struct FileOrder {
    path: PathBuf,
    siblings: HashMap<ProjectFilePath, Vec<String>>,
}

impl FileOrder {
    pub(super) fn load(projects: &Path, id: &str) -> Self {
        let path = projects.join(".file-order").join(format!("{id}.json"));
        let siblings = File::open(&path)
            .ok()
            .and_then(|file| {
                let mut data = Vec::new();
                file.take(MAX_FILE_ORDER_BYTES + 1)
                    .read_to_end(&mut data)
                    .ok()
                    .filter(|_| (data.len() as u64) <= MAX_FILE_ORDER_BYTES)
                    .and_then(|_| serde_json::from_slice(&data).ok())
            })
            .unwrap_or_default();
        Self { path, siblings }
    }

    pub(super) fn retry(&self) -> io::Result<()> {
        self.save(&self.siblings)
    }

    fn save(&self, siblings: &HashMap<ProjectFilePath, Vec<String>>) -> io::Result<()> {
        let parent = self
            .path
            .parent()
            .expect("order file has a parent directory");
        fs::create_dir_all(parent)?;
        let mut stage = tempfile::NamedTempFile::new_in(parent)?;
        serde_json::to_writer(&mut stage, siblings)?;
        stage.flush()?;
        stage.as_file().sync_all()?;
        stage.persist(&self.path).map_err(|error| error.error)?;
        Ok(())
    }

    pub(super) fn apply(&self, parent: &ProjectFilePath, entries: &mut [ProjectEntry]) {
        if let Some(order) = self.siblings.get(parent) {
            let ranks: HashMap<_, _> = order
                .iter()
                .enumerate()
                .map(|(index, name)| (name, index))
                .collect();
            entries.sort_by_key(|entry| ranks.get(&entry.name).copied().unwrap_or(usize::MAX));
        }
        for entry in entries {
            if let Some(children) = &mut entry.children {
                self.apply(&entry.path, children);
            }
        }
    }

    fn remap(
        &mut self,
        entry: &ProjectEntryMove,
        root_order: Option<Vec<String>>,
    ) -> io::Result<()> {
        let mut siblings: HashMap<_, _> = self
            .siblings
            .iter()
            .filter_map(|(parent, order)| {
                // A deleted folder can leave an order at the incoming path.
                // The moved subtree's order must win even if the old order has more entries.
                if parent == entry.destination()
                    || parent
                        .strip_prefix(entry.destination())
                        .is_some_and(|suffix| !suffix.is_root())
                {
                    return None;
                }
                let destination = entry
                    .remap_path(parent.as_str())
                    .and_then(|path| ProjectFilePath::new(&path).ok())
                    .unwrap_or_else(|| parent.clone());
                let order = order
                    .iter()
                    .filter_map(|name| {
                        let path = parent
                            .join_component(name)
                            .map(|path| path.to_string())
                            .unwrap_or_else(|_| name.clone());
                        match entry.remap_path(&path) {
                            Some(path) => {
                                let remapped = ProjectFilePath::new(&path).ok()?;
                                (remapped.parent_str() == destination.as_str())
                                    .then(|| remapped.name().to_owned())
                            }
                            None => Some(name.clone()),
                        }
                    })
                    .collect();
                Some((destination, order))
            })
            .collect();
        if let Some(order) = root_order {
            siblings.insert(ProjectFilePath::ROOT, order);
        }
        if siblings != self.siblings {
            let result = self.save(&siblings);
            self.siblings = siblings;
            result?;
        }
        Ok(())
    }
}

pub(super) struct EntryReorder {
    start: Instant,
    offsets: HashMap<ProjectFilePath, Pixels>,
}

impl EntryReorder {
    pub(super) fn progress(&self, now: Instant) -> Option<f32> {
        crate::workspace_motion::layout_progress(self.start, now)
    }

    pub(super) fn offset(&self, path: &ProjectFilePath, now: Instant) -> Option<Pixels> {
        Some(*self.offsets.get(path)? * (1. - self.progress(now)?))
    }
}

#[derive(Clone)]
pub(super) struct EntryDropRow {
    pub(super) bounds: Bounds<Pixels>,
    pub(super) folder_expanded: Option<bool>,
    pub(super) child_names: Rc<[String]>,
}

#[derive(Clone, PartialEq, Eq)]
struct EntryDropTarget {
    path: ProjectFilePath,
    zone: FileDropZone,
}

pub(super) struct EntryDragMotion {
    pub(super) source: ProjectFilePath,
    drag: FileTreeDrag,
    rows: HashMap<ProjectFilePath, EntryDropRow>,
    rows_pending: bool,
    source_geometry: Option<(Bounds<Pixels>, Point<Pixels>)>,
    source_children_extent: Pixels,
    scroll: Point<Pixels>,
    target: Option<EntryDropTarget>,
    last_hit: Option<(Point<Pixels>, Point<Pixels>)>,
    gap: Option<Bounds<Pixels>>,
    before: HashMap<ProjectFilePath, Pixels>,
    after: HashMap<ProjectFilePath, Pixels>,
    start: Instant,
    animate: bool,
    submitted: bool,
}

impl EntryDragMotion {
    pub(super) fn snapshot_pending(&self) -> bool {
        self.rows_pending
    }

    pub(super) fn rearm_rows(&mut self) {
        self.rows.clear();
        self.rows_pending = true;
        self.target = None;
        self.last_hit = None;
        self.gap = None;
        self.before.clear();
        self.after.clear();
    }

    fn take_row_snapshot(
        &mut self,
        measured: &HashMap<ProjectFilePath, EntryDropRow>,
        scroll: Point<Pixels>,
    ) {
        if let Some(row) = measured.get(&self.source) {
            self.source_geometry = Some((row.bounds, scroll));
        }
        if self.rows_pending && self.source_geometry.is_some() && !measured.is_empty() {
            self.rows = measured.clone();
            self.rows_pending = false;
            // Pair the snapshot with the scroll offset it was measured at so
            // hit-test deltas stay correct after a scroll-before-first-paint.
            self.scroll = scroll;
            // The preview at drag start ran against empty rows and cached
            // that pointer position as a miss; force it to hit-test again.
            self.last_hit = None;
        }
    }

    fn target_at(
        &self,
        scroll: &FileTreeScroll,
        pointer: Point<Pixels>,
        now: Instant,
    ) -> Option<EntryDropTarget> {
        if !scroll.bounds.contains(&pointer) {
            return None;
        }
        if self.last_hit == Some((pointer, scroll.offset))
            || self
                .gap_bounds(scroll, now)
                .is_some_and(|gap| gap.contains(&pointer))
        {
            return self.target.clone();
        }
        let delta = scroll.offset - self.scroll;
        let (path, row, bounds) = self
            .rows
            .iter()
            .filter_map(|(path, row)| {
                if path == self.source
                    || path
                        .strip_prefix(&self.source)
                        .is_some_and(|rest| !rest.is_root())
                {
                    return None;
                }
                let mut bounds = row.bounds;
                bounds.origin += delta;
                let mut ancestor = path.clone();
                while !ancestor.is_root() {
                    bounds.origin.y += self.offset(&ancestor, now).unwrap_or_default();
                    ancestor = ancestor
                        .parent()
                        .unwrap_or_else(|| ProjectFilePath::ROOT.clone());
                }
                bounds.contains(&pointer).then_some((path, row, bounds))
            })
            .max_by_key(|(_, row, _)| row.bounds.top())?;
        let zone = self
            .drag
            .drop_zone(path, row.folder_expanded, bounds, pointer)?;
        (zone != FileDropZone::Into || self.drag.can_move_into(path, &row.child_names)).then(|| {
            EntryDropTarget {
                path: path.clone(),
                zone,
            }
        })
    }

    fn source_bounds(&self, scroll: Point<Pixels>) -> Option<Bounds<Pixels>> {
        let (mut bounds, measured_scroll) = self.source_geometry?;
        bounds.origin += scroll - measured_scroll;
        Some(bounds)
    }

    fn visible_bottom(&self, path: &ProjectFilePath, bottom: Pixels) -> Pixels {
        self.rows
            .iter()
            .filter_map(|(child, row)| {
                child
                    .strip_prefix(path)
                    .is_some_and(|suffix| !suffix.is_root())
                    .then_some(row.bounds.bottom())
            })
            .fold(bottom, Pixels::max)
    }

    fn update_target(&mut self, target: Option<EntryDropTarget>, now: Instant) {
        if target == self.target {
            return;
        }
        self.before = self
            .before
            .keys()
            .chain(self.after.keys())
            .filter_map(|path| self.offset(path, now).map(|offset| (path.clone(), offset)))
            .collect();
        self.after.clear();
        self.start = now;
        self.target = target;
        self.gap = None;
        let Some(target) = &self.target else { return };
        let row = self.rows[&target.path].bounds;
        let Some(source) = self.source_bounds(self.scroll) else {
            return;
        };
        let source_bottom = source.bottom() + self.source_children_extent;
        let extent = source_bottom - source.top();
        if target.zone == FileDropZone::Into {
            if target.path.is_root() {
                for (path, row) in &self.rows {
                    if !path.is_root()
                        && row.bounds.top() >= source_bottom
                        && self.rows.get(path.parent_str()).is_none_or(|parent| {
                            parent.bounds.top() < source_bottom || path.parent_str().is_empty()
                        })
                    {
                        self.after.insert(path.clone(), -extent);
                    }
                }
                self.gap = Some(Bounds::new(
                    point(row.left(), row.top() - extent),
                    gpui::size(row.size.width, source.size.height),
                ));
            }
            return;
        }
        let insertion = if target.zone == FileDropZone::Before {
            row.top()
        } else {
            self.visible_bottom(&target.path, row.bottom())
        };
        if insertion >= source.top() && insertion <= source_bottom {
            return;
        }
        let (first, last, offset, gap_top) = if insertion < source.top() {
            (insertion, source.top(), extent, insertion)
        } else {
            (source_bottom, insertion, -extent, insertion - extent)
        };
        for (path, row) in &self.rows {
            if !path.is_root()
                && path.parent_str() == self.source.parent_str()
                && row.bounds.top() >= first
                && row.bounds.top() < last
            {
                self.after.insert(path.clone(), offset);
            }
        }
        self.gap = Some(Bounds::new(
            point(source.left(), gap_top),
            gpui::size(source.size.width, extent),
        ));
    }

    fn progress(&self, now: Instant) -> f32 {
        if self.animate {
            crate::workspace_motion::layout_progress(self.start, now).unwrap_or(1.)
        } else {
            1.
        }
    }

    pub(super) fn offset(&self, path: &ProjectFilePath, now: Instant) -> Option<Pixels> {
        let before = self.before.get(path);
        let after = self.after.get(path);
        if before.is_none() && after.is_none() {
            return None;
        }
        let before = before.copied().unwrap_or_default();
        let after = after.copied().unwrap_or_default();
        Some(before + (after - before) * self.progress(now))
    }

    pub(super) fn highlight_opacity(&self, path: &ProjectFilePath, now: Instant) -> Option<f32> {
        self.target
            .as_ref()
            .filter(|target| target.zone == FileDropZone::Into && target.path == *path)
            .map(|_| 0.04 + 0.12 * self.progress(now))
    }

    pub(super) fn source_opacity(&self, now: Instant) -> f32 {
        if self.gap.is_some() {
            0.18 * (1. - self.progress(now))
        } else {
            0.18
        }
    }

    pub(super) fn gap(
        &self,
        scroll: &FileTreeScroll,
        now: Instant,
        window: &Window,
    ) -> Option<(Bounds<Pixels>, bool, f32)> {
        let progress = self.progress(now);
        if progress < 1. {
            window.request_animation_frame();
        }
        Some((
            self.gap_bounds(scroll, now)?,
            self.target.as_ref()?.path.is_root(),
            0.25 + 0.75 * progress,
        ))
    }

    fn gap_bounds(&self, scroll: &FileTreeScroll, now: Instant) -> Option<Bounds<Pixels>> {
        let mut gap = self.gap?;
        gap.origin += scroll.offset - self.scroll;
        if self.target.as_ref()?.path.is_root() {
            gap.origin.y += (self.rows[&ProjectFilePath::ROOT].bounds.top() - self.gap?.top())
                * (1. - self.progress(now));
        }
        Some(gap)
    }
}

fn sync_pending_file_drag_rows(selection: &mut Selection, scroll: Point<Pixels>) {
    if selection
        .file_drag
        .as_ref()
        .is_some_and(|motion| motion.rows_pending)
    {
        let measured = selection.file_drag_rows.borrow().clone();
        if let Some(motion) = &mut selection.file_drag {
            motion.take_row_snapshot(&measured, scroll);
        }
    }
}

struct EntryDrop {
    bounds: gpui::Bounds<Pixels>,
    landing: Option<crate::project_drag::DragLanding>,
}

struct MovedEntry {
    project: Project,
    references: HashMap<String, String>,
    tree: io::Result<Vec<ProjectEntry>>,
    versions: io::Result<Vec<Version>>,
}

impl Library {
    pub(super) fn entry_menu(
        row: Stateful<Div>,
        path: ProjectFilePath,
        is_folder: bool,
        active: bool,
        actions_focus: Option<&FocusHandle>,
        palette: Palette,
        owner: &WeakEntity<Self>,
    ) -> impl IntoElement {
        let keyboard_position = Rc::new(Cell::new(Point::default()));
        let row_position = keyboard_position.clone();
        let mouse_path = path.clone();
        let button_path = path.clone();
        let button_key_path = path.clone();
        let label = format!("Actions for {path}");
        let row_id = SharedString::from(format!("file-row/{path}"));
        let library = owner.clone();
        let button_owner = owner.clone();
        let key_owner = owner.clone();
        let row = row.child(
            canvas(
                move |bounds, _, _| {
                    row_position.set(point(bounds.left(), bounds.bottom()));
                },
                |_, (), _, _| {},
            )
            .absolute()
            .inset_0(),
        );
        div()
            .id(row_id)
            .relative()
            .group("file-tree-row")
            .child(row)
            .child(
                div()
                    .id("file-tree-actions")
                    .role(gpui::Role::Button)
                    .aria_label(label.clone())
                    .debug_selector(move || format!("file-actions/{button_key_path}"))
                    .tab_index(if is_folder { 2 } else { 1 })
                    .when_some(actions_focus, |button, focus| button.track_focus(focus))
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .my_auto()
                    .right(px(2.))
                    .size(px(26.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(5.))
                    .cursor_pointer()
                    .when(!active, |button| {
                        button
                            .opacity(0.)
                            .group_hover("file-tree-row", |style| style.opacity(1.))
                    })
                    .hover(move |style| style.bg(rgb(palette.selection)))
                    .focus(move |style| style.opacity(1.).bg(rgb(palette.selection)))
                    .tooltip(move |window, cx| Tooltip::new(label.clone()).build(window, cx))
                    .child(
                        svg()
                            .path("refract/ellipsis.svg")
                            .size(px(16.))
                            .text_color(rgb(palette.muted)),
                    )
                    .on_click(move |event: &gpui::ClickEvent, window, app| {
                        let _ = button_owner.update(app, |library, cx| {
                            library.open_entry_menu(
                                &button_path,
                                is_folder,
                                event.position(),
                                window,
                                cx,
                            );
                        });
                    }),
            )
            .on_mouse_down(MouseButton::Right, move |event, window, app| {
                let path = mouse_path.clone();
                let position = event.position;
                let library = library.clone();
                // Let the row receive default pointer focus before recording the menu's origin.
                window.defer(app, move |window, app| {
                    let _ = library.update(app, |library, cx| {
                        library.open_entry_menu(&path, is_folder, position, window, cx);
                    });
                });
            })
            .on_key_down(move |event: &KeyDownEvent, window, app| {
                let key = &event.keystroke;
                if key.key == "menu" || (key.key == "f10" && key.modifiers.shift) {
                    app.stop_propagation();
                    window.prevent_default();
                    let position = keyboard_position.get();
                    let path = path.clone();
                    let _ = key_owner.update(app, |library, cx| {
                        library.open_entry_menu(&path, is_folder, position, window, cx);
                    });
                }
            })
    }

    pub(super) fn open_entry_menu(
        &mut self,
        path: &ProjectFilePath,
        is_folder: bool,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selection.is_none() || window.has_active_dialog(cx) {
            return;
        }
        let items: &[EntryAction] = if is_folder {
            &[
                EntryAction::AddItems,
                EntryAction::MoveFolder,
                EntryAction::NewSubfolder,
                EntryAction::Delete(ProjectEntryKind::Folder),
            ]
        } else {
            &[
                EntryAction::RenameFile,
                EntryAction::DownloadFile,
                EntryAction::Delete(ProjectEntryKind::File),
            ]
        };
        let actions: Vec<_> = items
            .iter()
            .map(|&action| (action, cx.focus_handle().tab_stop(true).tab_index(1)))
            .collect();
        let focus = cx.focus_handle();
        let origin = window.focused(cx);
        let library = cx.weak_entity();
        let focus_out = window.on_focus_out(&focus, cx, move |_, window, app| {
            let _ = library.update(app, |library, cx| {
                library.close_entry_menu(false, window, cx)
            });
        });
        window.focus(&actions[0].1, cx);
        self.entry_menu = Some(EntryMenu {
            path: path.clone(),
            position,
            focus,
            origin,
            actions,
            _focus_out: focus_out,
        });
        cx.notify();
    }

    fn close_entry_menu(
        &mut self,
        restore_focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(menu) = self.entry_menu.take() {
            if restore_focus && let Some(origin) = menu.origin {
                window.focus(&origin, cx);
            }
            cx.notify();
        }
    }

    fn handle_entry_menu_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = event.keystroke.key.as_str();
        let Some(menu) = &self.entry_menu else {
            return;
        };
        let current = menu
            .actions
            .iter()
            .position(|(_, focus)| focus.is_focused(window));
        match key {
            "escape" => self.close_entry_menu(true, window, cx),
            "enter" | "space" => {
                if let Some(index) = current {
                    self.activate_entry_menu_action(index, window, cx);
                }
            }
            "up" | "down" => {
                let count = menu.actions.len();
                let next = match (current, key) {
                    (Some(index), "up") => (index + count - 1) % count,
                    (Some(index), _) => (index + 1) % count,
                    (None, _) => 0,
                };
                window.focus(&menu.actions[next].1, cx);
            }
            _ => return,
        }
        window.prevent_default();
        cx.stop_propagation();
    }

    fn activate_entry_menu_action(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(menu) = self.entry_menu.as_ref() else {
            return;
        };
        let path = menu.path.clone();
        let action = menu.actions[index].0;
        self.close_entry_menu(true, window, cx);
        match action {
            EntryAction::AddItems => self.open_create_entry_dialog(&path, window, cx),
            EntryAction::NewSubfolder => {
                self.open_add_items_dialog(&path, ProjectEntryKind::Folder, window, cx)
            }
            EntryAction::MoveFolder => {
                self.open_entry_move_dialog(&path, ProjectEntryKind::Folder, window, cx)
            }
            EntryAction::RenameFile => {
                self.open_entry_move_dialog(&path, ProjectEntryKind::File, window, cx)
            }
            EntryAction::DownloadFile => self.download_file(path, window, cx),
            EntryAction::Delete(kind) => self.confirm_entry_delete(path, kind, window, cx),
        }
    }

    pub(super) fn entry_menu_layer(
        &self,
        palette: Palette,
        cx: &Context<Self>,
    ) -> Option<impl IntoElement> {
        let menu = self.entry_menu.as_ref()?;
        let theme = cx.theme();
        let radius = theme.radius.min(px(8.));
        let hover = theme.tokens.accent;
        let foreground = theme.foreground;
        let hover_foreground = theme.accent_foreground;
        let items = menu
            .actions
            .iter()
            .enumerate()
            .map(|(index, (action, focus))| {
                let destructive = matches!(action, EntryAction::Delete(_));
                let color = if destructive {
                    rgb(palette.error).into()
                } else {
                    foreground
                };
                let selected_color = if destructive { color } else { hover_foreground };

                div()
                    .id(action.label())
                    .track_focus(focus)
                    .w_full()
                    .flex()
                    .items_center()
                    .gap_1()
                    .h(rems(1.625))
                    .px_2()
                    .text_sm()
                    .rounded(radius)
                    .cursor_pointer()
                    .text_color(color)
                    .hover(move |item| item.bg(hover).text_color(selected_color))
                    .focus(move |item| item.bg(hover).text_color(selected_color))
                    .child(svg().path(action.icon()).size_3().text_color(color))
                    .child(action.label())
                    .on_click(cx.listener(move |library, _, window, cx| {
                        cx.stop_propagation();
                        library.activate_entry_menu_action(index, window, cx);
                    }))
            });
        let popup = div()
            .id("entry-menu")
            .debug_selector(|| "entry-menu".to_owned())
            .track_focus(&menu.focus)
            .occlude()
            .flex()
            .flex_col()
            .gap_y_0p5()
            .min_w(rems(8.5))
            .p_1()
            .popover_style(cx)
            .on_key_down(cx.listener(Self::handle_entry_menu_key))
            .on_mouse_down_out(
                cx.listener(|library, _, window, cx| library.close_entry_menu(true, window, cx)),
            )
            .children(items);
        Some(
            deferred(
                anchored()
                    .position(menu.position)
                    .snap_to_window_with_margin(px(8.))
                    .child(popup),
            )
            .with_priority(1),
        )
    }

    fn open_entry_move_dialog(
        &mut self,
        source: &ProjectFilePath,
        kind: ProjectEntryKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selection.is_none()
            || self.busy(WriteLane::ENTRY_IDLE)
            || window.has_active_dialog(cx)
        {
            return;
        }
        let (initial, title, label, action) = match kind {
            ProjectEntryKind::File => (source.name(), "Rename file", "File name", "Rename"),
            ProjectEntryKind::Folder => (
                source.as_str(),
                "Move or rename folder",
                "New project path",
                "Move",
            ),
        };
        let field = cx.new(|cx| InputState::new(window, cx).default_value(initial.to_owned()));
        let error = Rc::new(RefCell::new(None::<String>));
        let clear_error = error.clone();
        let watch_input = cx.subscribe(&field, move |_, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) && clear_error.borrow_mut().take().is_some() {
                cx.notify();
            }
        });
        let busy = Rc::new(Cell::new(false));
        self.move_draft = Some(EntryMoveDraft {
            source: source.clone(),
            kind,
            field: field.clone(),
            error: error.clone(),
            busy: busy.clone(),
            _watch_input: watch_input,
        });
        let library = cx.weak_entity();
        let focus = field.clone();
        let confirm_focus = cx.focus_handle();
        window.open_dialog(cx, move |dialog, _, _| {
            let submit = library.clone();
            let close = library.clone();
            let cancel = busy.clone();
            dialog
                .title(crate::dialog_title(title))
                .close_button(false)
                .keyboard(!busy.get())
                .footer(crate::dialog_form_footer(&confirm_focus, action))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(label)
                        .child(Input::new(&field).disabled(busy.get()))
                        .children(error.borrow().clone()),
                )
                .on_ok(move |_, window, app| {
                    submit
                        .update(app, |library, cx| library.submit_entry_move(window, cx))
                        .unwrap_or(true)
                })
                .on_cancel(move |_, _, _| !cancel.get())
                .on_close(move |_, window, app| {
                    let _ = close.update(app, |library, cx| {
                        library.move_draft = None;
                        cx.notify();
                    });
                    let owner = close.clone();
                    window.defer(app, move |window, app| {
                        let _ = owner.update(app, |library, cx| {
                            library.resume_navigation(window, cx);
                        });
                    });
                })
        });
        window.defer(cx, move |window, app| {
            focus.update(app, |field, cx| field.focus(window, cx));
            let shortcut = if cfg!(target_os = "macos") {
                "cmd-a"
            } else {
                "ctrl-a"
            };
            window.dispatch_keystroke(
                Keystroke::parse(shortcut).expect("valid select-all shortcut"),
                app,
            );
        });
        cx.notify();
    }

    fn submit_entry_move(&mut self, window: &Window, cx: &mut Context<Self>) -> bool {
        let Some(draft) = &self.move_draft else {
            return true;
        };
        if draft.busy.get() {
            return false;
        }
        let fail = |message: String, cx: &mut Context<Self>| {
            *draft.error.borrow_mut() = Some(message);
            cx.notify();
            false
        };
        let value = draft.field.read(cx).value();
        let name = value.trim();
        let destination: ProjectFilePath = match draft.kind {
            ProjectEntryKind::File => {
                if name.is_empty() {
                    return fail("Enter a file name.".into(), cx);
                }
                if name.contains(['/', '\\']) {
                    return fail("Enter a file name without a folder path.".into(), cx);
                }
                if ProjectFilePath::validate_component(name).is_err() {
                    return fail(
                        if name.starts_with('.') {
                            "Choose a name that begins with a character other than a dot.".into()
                        } else {
                            "Choose a valid file name.".into()
                        },
                        cx,
                    );
                }
                let parent = draft
                    .source
                    .parent()
                    .unwrap_or_else(|| ProjectFilePath::ROOT.clone());
                match parent.join_component(name) {
                    Ok(path) => path,
                    Err(_) => return fail("Choose a valid file name.".into(), cx),
                }
            }
            ProjectEntryKind::Folder => {
                if name.is_empty() {
                    return fail("Enter a new project path.".into(), cx);
                }
                match ProjectFilePath::new(name) {
                    Ok(path) => path,
                    Err(_) => return fail("Enter a valid project path.".into(), cx),
                }
            }
        };
        if destination == draft.source {
            return true;
        }
        let entry =
            match ProjectEntryMove::new(draft.source.as_str(), destination.as_str(), draft.kind) {
                Ok(entry) => entry,
                Err(error) => return fail(error.to_string(), cx),
            };
        if let Err(error) = self.start_entry_move(entry, None, window, cx) {
            *self.move_draft.as_ref().unwrap().error.borrow_mut() = Some(error.into());
            cx.notify();
        }
        false
    }

    pub(super) fn begin_file_drag(
        &mut self,
        drag: &FileTreeDrag,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(selection) = self
            .selection
            .as_mut()
            .filter(|selection| selection.project.id == drag.project)
        else {
            return;
        };
        if selection
            .file_drag
            .as_ref()
            .is_some_and(|motion| motion.submitted)
        {
            return;
        }
        selection.file_drag_rows.borrow_mut().clear();
        selection.entry_landing = None;
        selection.entry_reorder = None;
        let scroll_offset = selection.file_tree.read(cx).scroll_snapshot().offset;
        let source_children_extent = selection
            .tree
            .as_ref()
            .and_then(|tree| tree.as_ref().ok())
            .filter(|_| selection.expanded_folders.contains(&drag.path))
            .and_then(|tree| crate::file_tree_view::folder_children(tree, &drag.path))
            .map_or(px(0.), |children| {
                crate::file_tree_view::visible_folder_extent(
                    children,
                    selection,
                    px(f32::MAX),
                    window,
                )
            });
        selection.file_drag = Some(EntryDragMotion {
            source: drag.path.clone(),
            drag: drag.clone(),
            rows: HashMap::new(),
            rows_pending: true,
            source_geometry: None,
            source_children_extent,
            scroll: scroll_offset,
            target: None,
            last_hit: None,
            gap: None,
            before: HashMap::new(),
            after: HashMap::new(),
            start: cx.background_executor().now(),
            animate: !cx.reduce_motion() && window.is_visible(),
            submitted: false,
        });
        self.preview_file_drop(drag, window, cx);
        if let Some(selection) = &self.selection {
            selection.notify_file_tree(cx);
        }
        cx.notify();
    }

    pub(super) fn refresh_file_drop(&mut self, window: &Window, cx: &mut Context<Self>) {
        if let Some(drag) = self
            .selection
            .as_ref()
            .and_then(|selection| selection.file_drag.as_ref())
            .map(|drag| drag.drag.clone())
        {
            self.preview_file_drop(&drag, window, cx);
        }
    }

    pub(super) fn refresh_file_drop_after_measure(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let scroll = self.file_tree_scroll(cx).offset;
        let pending = self.selection.as_ref().is_some_and(|selection| {
            selection
                .file_drag
                .as_ref()
                .is_some_and(|motion| motion.snapshot_pending())
                && !selection.file_drag_rows.borrow().is_empty()
        });
        if pending {
            if let Some(selection) = &mut self.selection {
                sync_pending_file_drag_rows(selection, scroll);
            }
            self.refresh_file_drop(window, cx);
        }
    }

    pub(super) fn handle_file_tree_scrolled(&mut self, window: &Window, cx: &mut Context<Self>) {
        if let Some(selection) = &mut self.selection {
            if let Some(motion) = &mut selection.file_drag {
                motion.rearm_rows();
            }
            selection.file_drag_rows.borrow_mut().clear();
        }
        self.refresh_file_drop(window, cx);
    }

    pub(super) fn preview_file_drop(
        &mut self,
        drag: &FileTreeDrag,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let scroll_snapshot = self.file_tree_scroll(cx);
        let mut matched = false;
        if let Some(motion) = self
            .selection
            .as_mut()
            .filter(|selection| selection.project.id == drag.project)
            .and_then(|selection| selection.file_drag.as_mut())
            .filter(|motion| motion.source == drag.path && !motion.submitted)
        {
            matched = true;
            let pointer = window.mouse_position();
            let now = cx.background_executor().now();
            let target = motion.target_at(&scroll_snapshot, pointer, now);
            motion.last_hit = Some((pointer, scroll_snapshot.offset));
            motion.update_target(target, now);
            cx.notify();
        }
        if matched && let Some(selection) = &self.selection {
            selection.notify_file_tree(cx);
        }
    }

    pub(super) fn finish_file_drop(
        &mut self,
        drag: &FileTreeDrag,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let scroll_offset = self.file_tree_scroll(cx).offset;
        if let Some(selection) = self
            .selection
            .as_mut()
            .filter(|selection| selection.project.id == drag.project)
        {
            sync_pending_file_drag_rows(selection, scroll_offset);
        }
        let Some(motion) = self
            .selection
            .as_ref()
            .filter(|selection| selection.project.id == drag.project)
            .and_then(|selection| selection.file_drag.as_ref())
            .filter(|motion| motion.source == drag.path && !motion.submitted)
        else {
            return;
        };
        let scroll = self.file_tree_scroll(cx);
        let Some(target) = motion.target_at(
            &scroll,
            window.mouse_position(),
            cx.background_executor().now(),
        ) else {
            return;
        };
        let mut bounds = motion.rows[&target.path].bounds;
        bounds.origin += scroll.offset - motion.scroll;
        match target.zone {
            FileDropZone::Into => self.drop_file_tree_entry(drag, &target.path, bounds, window, cx),
            side => self.reorder_file_tree_entry(drag, &target.path, side, bounds, window, cx),
        }
    }

    pub(super) fn queue_file_drag_return(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .selection
            .as_ref()
            .is_none_or(|selection| selection.file_drag.is_none())
        {
            return;
        }
        let owner = cx.weak_entity();
        window.defer(cx, move |window, app| {
            let _ = owner.update(app, |library, cx| {
                if !cx.has_active_drag() {
                    library.return_file_drag(window, cx);
                }
            });
        });
    }

    pub(super) fn return_file_drag(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let scroll_offset = self.file_tree_scroll(cx).offset;
        let Some(selection) = &mut self.selection else {
            return;
        };
        if selection
            .file_drag
            .as_ref()
            .is_some_and(|drag| drag.submitted)
        {
            return;
        }
        sync_pending_file_drag_rows(selection, scroll_offset);
        let Some(drag) = selection.file_drag.take() else {
            return;
        };
        let pane_id = selection.file_tree.entity_id();
        if !cx.reduce_motion() && window.is_visible() {
            let now = cx.background_executor().now();
            let scroll = selection.file_tree.read(cx).scroll_snapshot();
            let origin = drag.source_bounds(scroll.offset);
            if let Some(origin) = origin.filter(|origin| scroll.bounds.intersects(origin)) {
                selection.entry_landing =
                    crate::project_drag::DragLanding::new(&drag.drag.preview, window, now)
                        .map(|motion| (motion, origin, drag.source.clone()));
            }
            let offsets = drag
                .before
                .keys()
                .chain(drag.after.keys())
                .filter_map(|path| drag.offset(path, now).map(|offset| (path.clone(), offset)))
                .collect();
            selection.entry_reorder = Some(EntryReorder {
                start: now,
                offsets,
            });
            self.schedule_landing_expiry(window, cx);
        }
        gpui::App::notify(cx, pane_id);
        cx.notify();
    }

    pub(super) fn reorder_file_tree_entry(
        &mut self,
        drag: &crate::FileTreeDrag,
        target: &ProjectFilePath,
        side: FileDropZone,
        bounds: gpui::Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy(WriteLane::ENTRY_IDLE) {
            return;
        }
        let Some(selection) = self
            .selection
            .as_mut()
            .filter(|selection| selection.project.id == drag.project)
        else {
            return;
        };
        let pane_id = selection.file_tree.entity_id();
        let Some(Ok(tree)) = &selection.tree else {
            return;
        };
        let parent = target
            .parent()
            .unwrap_or_else(|| ProjectFilePath::ROOT.clone());
        let Some(entries) = (if parent.is_root() {
            Some(tree.as_slice())
        } else {
            crate::folder_children(tree, &parent)
        }) else {
            return;
        };
        let Some(source) = entries.iter().find(|entry| entry.path == drag.path) else {
            return;
        };
        let Some(target_entry) = entries.iter().find(|entry| entry.path == target) else {
            return;
        };
        let mut order = Vec::with_capacity(entries.len());
        for entry in entries {
            if entry.path == source.path {
                continue;
            }
            if entry.path == target && side == FileDropZone::Before {
                order.push(source.name.clone());
            }
            order.push(entry.name.clone());
            if entry.path == target && side == FileDropZone::After {
                order.push(source.name.clone());
            }
        }
        if entries.iter().map(|entry| &entry.name).eq(&order) {
            return;
        }
        let motion = (!cx.reduce_motion() && window.is_visible()).then(|| {
            let now = cx.background_executor().now();
            let mut heights = HashMap::new();
            let mut old_offsets = HashMap::new();
            let mut old_top = px(0.);
            for entry in entries {
                let height = crate::visible_folder_extent(
                    std::slice::from_ref(entry),
                    selection,
                    px(f32::MAX),
                    window,
                );
                heights.insert(entry.name.as_str(), height);
                old_offsets.insert(entry.name.as_str(), (entry.path.clone(), old_top));
                old_top += height;
            }
            let target_top = old_offsets[target_entry.name.as_str()].1;
            let mut top = px(0.);
            let mut offsets = HashMap::new();
            let mut landing = None;
            for name in &order {
                let (path, previous) = old_offsets[name.as_str()].clone();
                if path == source.path {
                    let target = gpui::Bounds::new(
                        point(bounds.left(), bounds.top() + top - target_top),
                        gpui::size(
                            bounds.size.width,
                            crate::file_tree_row_height(
                                source.children.is_some(),
                                selection.file_thumbnails.get(source).is_some(),
                            ),
                        ),
                    );
                    landing = crate::project_drag::DragLanding::new(&drag.preview, window, now)
                        .map(|motion| (motion, target, drag.path.clone()));
                } else {
                    let preview_offset = selection
                        .file_drag
                        .as_ref()
                        .and_then(|drag| drag.offset(&path, now))
                        .unwrap_or_default();
                    let offset = previous - top + preview_offset;
                    if offset != px(0.) {
                        offsets.insert(path.clone(), offset);
                    }
                }
                top += heights[name.as_str()];
            }
            (
                EntryReorder {
                    start: now,
                    offsets,
                },
                landing,
            )
        });
        let mut siblings = selection.file_order.siblings.clone();
        siblings.insert(parent.clone(), order);
        if let Err(error) = selection.file_order.save(&siblings) {
            self.show_toast(
                format!("Couldn’t save file order: {error}"),
                true,
                window,
                cx,
            );
            return;
        }
        selection.file_drag = None;
        selection.file_order.siblings = siblings;
        self.pending_file_orders.remove(&selection.project.id);
        if let Some(Ok(tree)) = &mut selection.tree {
            selection.file_order.apply(&ProjectFilePath::ROOT, tree);
            selection.refresh_tree_name_cache();
            // The tree changed in place (no `set_tree`): bump the
            // revision so the file-tree pane reflattens its rows.
            selection.tree_revision = selection.tree_revision.wrapping_add(1);
        }
        let landed = motion.is_some();
        if let Some((reorder, landing)) = motion {
            selection.entry_reorder = Some(reorder);
            selection.entry_landing = landing;
        }
        if landed {
            self.schedule_landing_expiry(window, cx);
        }
        gpui::App::notify(cx, pane_id);
        cx.notify();
    }

    pub(super) fn drop_file_tree_entry(
        &mut self,
        drag: &crate::FileTreeDrag,
        target: &ProjectFilePath,
        bounds: gpui::Bounds<Pixels>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let source = &drag.path;
        if !self
            .selection
            .as_ref()
            .is_some_and(|selection| selection.project.id == drag.project)
        {
            return;
        }
        let Some(destination) = drag.destination(target) else {
            return;
        };
        let kind = if drag.is_folder {
            ProjectEntryKind::Folder
        } else {
            ProjectEntryKind::File
        };
        let result = ProjectEntryMove::new(source.as_str(), destination.as_str(), kind)
            .map_err(|error| error.to_string())
            .and_then(|entry| {
                let landing = (!cx.reduce_motion() && window.is_visible())
                    .then(|| {
                        crate::project_drag::DragLanding::new(
                            &drag.preview,
                            window,
                            cx.background_executor().now(),
                        )
                    })
                    .flatten();
                self.start_entry_move(entry, Some(EntryDrop { bounds, landing }), window, cx)
                    .map_err(str::to_owned)?;
                if let Some(drag) = self
                    .selection
                    .as_mut()
                    .and_then(|selection| selection.file_drag.as_mut())
                {
                    drag.submitted = true;
                }
                Ok(())
            });
        if let Err(error) = result {
            self.show_toast(error, true, window, cx);
        }
    }

    fn start_entry_move(
        &mut self,
        entry: ProjectEntryMove,
        drop: Option<EntryDrop>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Result<(), &'static str> {
        if self.busy(WriteLane::ENTRY_READY) {
            return Err("Wait for the current project operation to finish.");
        }
        let Some(selection) = &self.selection else {
            return Err("Open a project before moving a folder.");
        };
        let remapped: HashMap<ProjectFilePath, ProjectFilePath> = selection
            .tabs
            .iter()
            .filter_map(|tab| {
                entry
                    .remap_existing_path(&selection.project_directory, tab.path.as_str())
                    .and_then(|path| ProjectFilePath::new(&path).ok())
                    .map(|path| (tab.path.clone(), path))
            })
            .collect();
        let destinations: HashSet<_> = remapped.values().collect();
        let conflicting = selection.tabs.iter().any(|tab| {
            (remapped.contains_key(&tab.path) || destinations.contains(&tab.path))
                && tab
                    .editor
                    .as_ref()
                    .and_then(|editor| editor.as_ref().ok())
                    .is_some_and(|editor| !editor.matches_saved(cx))
        });
        if conflicting {
            return Err("Save pending changes before moving this item.");
        }
        let from_dialog = drop.is_none();
        if from_dialog && let Some(draft) = &self.move_draft {
            draft.busy.set(true);
            draft.error.borrow_mut().take();
        }
        let project = selection.project.clone();
        let submitted_focus = window.focused(cx);
        let dir = self.projects_dir.clone();
        let move_entry = entry.clone();
        let build_finished = self.prepare_entry_write();
        let operation = cx.background_executor().spawn(async move {
            build_finished.await;
            let (project, references) =
                move_project_entry_with_references(&dir, &project, &move_entry)?;
            Ok::<_, io::Error>(MovedEntry {
                tree: project_tree(&dir, &project),
                versions: list_versions(&dir, &project),
                project,
                references,
            })
        });
        self.entry_write_task = Some(cx.spawn_in(window, async move |library, cx| {
            let moved = operation.await;
            let _ = library.update_in(cx, |library, window, cx| {
                library.entry_write_task = None;
                match moved {
                    Ok(moved) => library.finish_entry_move(
                        moved,
                        &entry,
                        remapped,
                        (drop, submitted_focus),
                        window,
                        cx,
                    ),
                    Err(error) => {
                        if from_dialog && let Some(draft) = &library.move_draft {
                            draft.busy.set(false);
                            *draft.error.borrow_mut() = Some(error.to_string());
                            draft.field.update(cx, |field, cx| field.focus(window, cx));
                        } else {
                            if let Some(drag) = library
                                .selection
                                .as_mut()
                                .and_then(|selection| selection.file_drag.as_mut())
                            {
                                drag.submitted = false;
                            }
                            library.return_file_drag(window, cx);
                            library.show_toast(error.to_string(), true, window, cx);
                        }
                    }
                }
                library.resume_after_write(window, cx);
            });
        }));
        cx.notify();
        Ok(())
    }

    fn finish_entry_move(
        &mut self,
        moved: MovedEntry,
        entry: &ProjectEntryMove,
        mut remapped: HashMap<ProjectFilePath, ProjectFilePath>,
        (drop, submitted_focus): (Option<EntryDrop>, Option<FocusHandle>),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let newer_focus = window
            .focused(cx)
            .filter(|focus| submitted_focus.as_ref() != Some(focus));
        if drop.is_none() {
            self.move_draft = None;
            window.close_dialog(cx);
        }
        let restored_focus = window.focused(cx);
        if let Some(Ok(projects)) = &mut self.projects {
            self.catalog
                .replace_project(projects, moved.project.clone());
        }
        let Some(selection) = &mut self.selection else {
            return;
        };
        if selection.project.id != moved.project.id {
            return;
        }
        selection.project = moved.project;
        selection.file_drag = None;
        selection.file_search.invalidate_results();
        let root_order = drop
            .as_ref()
            .filter(|_| entry.destination().parent_str().is_empty())
            .and_then(|_| selection.tree.as_ref()?.as_ref().ok())
            .map(|entries| {
                entries
                    .iter()
                    .filter(|row| row.path != *entry.destination())
                    .map(|row| row.name.clone())
                    .chain(std::iter::once(entry.destination().name().to_owned()))
                    .collect()
            });
        let order_error = selection
            .file_order
            .remap(entry, root_order)
            .and_then(|()| {
                if self.pending_file_orders.contains_key(&selection.project.id) {
                    selection.file_order.retry()
                } else {
                    Ok(())
                }
            })
            .err();
        if order_error.is_some() {
            self.pending_file_orders
                .insert(selection.project.id.clone(), selection.file_order.clone());
        } else {
            self.pending_file_orders.remove(&selection.project.id);
        }
        selection.set_tree(moved.tree, cx);
        selection.build.invalidate(cx);
        selection.versions = Some(moved.versions);
        selection.clear_comparisons();
        self.tree_task = None;
        self.comments_task = None;
        if let Some(Ok(comments)) = &mut selection.comments {
            for comment in comments {
                let key = ProjectFilePath::new(&comment.file)
                    .map(|path| path.to_string())
                    .unwrap_or_else(|_| comment.file.clone());
                if let Some(path) = moved.references.get(&key) {
                    comment.file.clone_from(path);
                }
            }
        }
        for tab in &selection.tabs {
            if !remapped.contains_key(&tab.path)
                && let Some(path) = moved
                    .references
                    .get(tab.path.as_str())
                    .and_then(|path| ProjectFilePath::new(path).ok())
                    .or_else(|| {
                        entry
                            .remap_path(tab.path.as_str())
                            .and_then(|path| ProjectFilePath::new(&path).ok())
                    })
            {
                remapped.insert(tab.path.clone(), path);
            }
        }
        remapped.retain(|source, _| selection.tabs.iter().any(|tab| tab.path == *source));
        let source = selection
            .file
            .as_ref()
            .and_then(|path| remapped.get(path))
            .cloned();
        let pending_comment = source.as_ref().and_then(|path| {
            let mut comment = selection.pending_comment.take()?;
            let remapped_comment = ProjectFilePath::new(&comment.file)
                .ok()
                .and_then(|file| remapped.get(&file).cloned());
            (remapped_comment.as_ref() == Some(path)).then(|| {
                comment.file = path.to_string();
                comment
            })
        });
        remap_open_tabs(selection, &remapped, window, cx);
        selection.expanded_folders = selection
            .expanded_folders
            .drain()
            .map(|path| {
                entry
                    .remap_path(path.as_str())
                    .and_then(|remapped| ProjectFilePath::new(&remapped).ok())
                    .unwrap_or(path)
            })
            .collect();
        let target = source
            .clone()
            .unwrap_or_else(|| entry.destination().clone());
        let scroll = selection.file_tree.read(cx).scroll_snapshot();
        let viewport = scroll.bounds;
        let row_top = viewport.top() + scroll.offset.y;
        let animated_destination = drop.as_ref().and_then(|drop| {
            let parent = entry.destination().parent()?;
            (!selection.expanded_folders.contains(&parent)).then(|| {
                let bottom = file_row_geometry(selection, &parent, window)
                    .map_or(drop.bounds.bottom(), |(top, height)| row_top + top + height);
                (bottom, SharedString::from(parent.to_string()))
            })
        });
        selection.expanded_folders.extend(target.ancestors());
        let mut landed = false;
        if let Some(drop) = drop
            && let Some(mut motion) = drop.landing
            && let Some((top, height)) = file_row_geometry(selection, entry.destination(), window)
        {
            let height = height.min(viewport.size.height);
            let top = (row_top + top).clamp(viewport.top(), viewport.bottom() - height);
            let bounds = Bounds::new(
                point(drop.bounds.left(), top),
                gpui::size(drop.bounds.size.width, height),
            );
            motion.restart(cx.background_executor().now());
            selection.entry_landing = Some((motion, bounds, entry.destination().clone()));
            landed = true;
        }
        let destination_focus = cx.focus_handle();
        selection.entry_action_focus =
            Some((entry.destination().clone(), destination_focus.clone()));
        let pane = selection.file_tree.downgrade();
        let destination = entry.destination().clone();
        let workspace_focus = self.focus_handle.clone();
        let library = cx.weak_entity();
        window.defer(cx, move |window, app| {
            if !library
                .read_with(app, |library, _| library.is_active_tab())
                .unwrap_or(false)
                || window.focused(app) != restored_focus
            {
                return;
            }
            if let Some(newer) = newer_focus {
                // The previous dialog frame may still contain the focused element.
                window.draw(app).clear(app);
                if workspace_focus.contains(&newer, window) {
                    window.focus(&newer, app);
                    return;
                }
            }
            let _ = pane.update(app, |pane, cx| pane.reveal_row(&destination, cx));
            window.draw(app).clear(app);
            window.focus(&destination_focus, app);
        });
        let comments = selection.tool == Some(crate::WorkspaceTool::Comments);
        if let Some((bottom, parent)) = animated_destination {
            self.selection
                .as_mut()
                .unwrap()
                .expanded_folders
                .remove(parent.as_ref());
            self.toggle_folder(&parent, bottom, window, cx);
        }
        if let Some(path) = source {
            self.open_file(path, window, cx);
            if let Some(comment) = pending_comment {
                // An inactive tab must not jump (or focus a hidden
                // editor) yet: restoring the pending comment lets
                // activation apply it, like a jump deferred while the
                // tab was inactive.
                let editor = if self.is_active_tab() {
                    self.active_editor()
                } else {
                    None
                };
                let selection = self.selection.as_mut().unwrap();
                if let Some(editor) = editor {
                    selection.comment_status = Self::jump_to_comment(&editor, &comment, window, cx);
                } else {
                    selection.pending_comment = Some(comment);
                }
            }
        }
        if comments {
            self.load_comments(cx);
        }
        self.refresh_file_search(window, cx);
        if landed {
            self.schedule_landing_expiry(window, cx);
        }
        self.refresh_file_thumbnails(window, cx);
        if let Some(error) = order_error {
            self.show_toast(
                format!("Couldn’t save file order: {error}"),
                true,
                window,
                cx,
            );
        }
        if let Some(selection) = &self.selection {
            selection.notify_file_tree(cx);
        }
    }
}

fn file_row_geometry(
    selection: &Selection,
    path: &ProjectFilePath,
    window: &Window,
) -> Option<(Pixels, Pixels)> {
    let mut rows = selection.tree.as_ref()?.as_ref().ok()?.as_slice();
    let mut top = px(0.);
    loop {
        let index = rows.iter().position(|row| {
            path == row.path
                || path
                    .strip_prefix(&row.path)
                    .is_some_and(|rest| !rest.is_root())
        })?;
        let row = &rows[index];
        top += crate::visible_folder_extent(&rows[..index], selection, px(f32::MAX), window);
        let height = window.pixel_snap(crate::file_tree_row_height(
            row.children.is_some(),
            selection.file_thumbnails.get(row).is_some(),
        ));
        if path == row.path {
            return Some((top, height));
        }
        top += height;
        rows = row.children.as_deref()?;
    }
}

fn remap_open_tabs(
    selection: &mut Selection,
    remapped: &HashMap<ProjectFilePath, ProjectFilePath>,
    window: &Window,
    cx: &mut Context<Library>,
) {
    let destinations: HashSet<_> = remapped.values().collect();
    let active = selection.file.as_ref();
    let active_destination = active.and_then(|path| remapped.get(path));
    let mut retained = HashSet::new();
    selection.tabs.retain(|tab| {
        if let Some(path) = remapped.get(&tab.path) {
            // The same file can be open under two spellings on case-insensitive volumes.
            (Some(path) != active_destination || Some(&tab.path) == active) && retained.insert(path)
        } else {
            !destinations.contains(&tab.path)
        }
    });
    for tab in &mut selection.tabs {
        if let Some(path) = remapped.get(&tab.path) {
            tab.path.clone_from(path);
            if tab
                .editor
                .as_ref()
                .and_then(|editor| editor.as_ref().ok())
                .is_some_and(|editor| {
                    !refract_native::file_preview::is_text_asset(&tab.path, editor.saved.as_bytes())
                })
                || tab.editor.as_ref().is_some_and(Result::is_err)
            {
                tab.editor = None;
            } else if let Some(Ok(editor)) = &mut tab.editor {
                editor._autosave = Library::watch_source(&editor.state, &tab.path, window, cx);
            }
        }
    }
}

#[cfg(all(test, feature = "ui-tests"))]
mod tests;
