use super::{FileDropZone, Library, Palette, ProjectEntry, Selection, entry_parent};
use gpui::{
    Context, Div, Entity, FocusHandle, KeyDownEvent, Keystroke, MouseButton, Pixels, Point,
    SharedString, Stateful, Subscription, Window, anchored, canvas, deferred, div, point,
    prelude::*, px, rems, rgb, svg,
};
use gpui_component::{
    ActiveTheme, ThemeStyled, WindowExt,
    input::{Input, InputEvent, InputState},
    tooltip::Tooltip,
};
use refract_native::{
    Project, ProjectEntryKind, ProjectEntryMove, move_project_entry, project_tree,
    versions::{Version, list_versions},
};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    fs,
    io::{self, Write as _},
    path::{Path, PathBuf},
    rc::Rc,
    time::Instant,
};

pub(super) struct EntryMoveDraft {
    source: String,
    kind: ProjectEntryKind,
    field: Entity<InputState>,
    error: Rc<RefCell<Option<String>>>,
    busy: Rc<Cell<bool>>,
    _watch_input: Subscription,
}

pub(super) struct EntryMenu {
    path: String,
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
    siblings: HashMap<String, Vec<String>>,
}

impl FileOrder {
    pub(super) fn load(projects: &Path, id: &str) -> Self {
        let path = projects.join(".file-order").join(format!("{id}.json"));
        let siblings = fs::read(&path)
            .ok()
            .and_then(|data| serde_json::from_slice(&data).ok())
            .unwrap_or_default();
        Self { path, siblings }
    }

    pub(super) fn retry(&self) -> io::Result<()> {
        self.save(&self.siblings)
    }

    fn save(&self, siblings: &HashMap<String, Vec<String>>) -> io::Result<()> {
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

    pub(super) fn apply(&self, parent: &str, entries: &mut [ProjectEntry]) {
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
            .map(|(parent, order)| {
                let destination = entry.remap_path(parent).unwrap_or_else(|| parent.clone());
                let order = order
                    .iter()
                    .filter_map(|name| {
                        let path = if parent.is_empty() {
                            name.clone()
                        } else {
                            format!("{parent}/{name}")
                        };
                        match entry.remap_path(&path) {
                            Some(path) if entry_parent(&path) == destination => {
                                path.rsplit('/').next().map(str::to_owned)
                            }
                            Some(_) => None,
                            None => Some(name.clone()),
                        }
                    })
                    .collect();
                (destination, order)
            })
            .collect();
        if let Some(order) = root_order {
            siblings.insert(String::new(), order);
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
    offsets: HashMap<String, Pixels>,
}

impl EntryReorder {
    pub(super) fn progress(&self, now: Instant) -> Option<f32> {
        crate::workspace_motion::layout_progress(self.start, now)
    }

    pub(super) fn offset(&self, path: &str, now: Instant) -> Option<Pixels> {
        Some(*self.offsets.get(path)? * (1. - self.progress(now)?))
    }
}

struct EntryDrop {
    bounds: gpui::Bounds<Pixels>,
    landing: Option<crate::project_drag::DragLanding>,
}

struct MovedEntry {
    project: Project,
    tree: io::Result<Vec<ProjectEntry>>,
    versions: io::Result<Vec<Version>>,
}

impl Library {
    pub(super) fn entry_menu(
        row: Stateful<Div>,
        path: String,
        is_folder: bool,
        active: bool,
        actions_focus: Option<&FocusHandle>,
        palette: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let keyboard_position = Rc::new(Cell::new(Point::default()));
        let row_position = keyboard_position.clone();
        let mouse_path = path.clone();
        let button_path = path.clone();
        let button_key_path = path.clone();
        let label = format!("Actions for {path}");
        let row_id = SharedString::from(format!("file-row/{path}"));
        let library = cx.weak_entity();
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
                    .on_click(
                        cx.listener(move |library, event: &gpui::ClickEvent, window, cx| {
                            library.open_entry_menu(
                                &button_path,
                                is_folder,
                                event.position(),
                                window,
                                cx,
                            );
                        }),
                    ),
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
            .on_key_down(
                cx.listener(move |library, event: &KeyDownEvent, window, cx| {
                    let key = &event.keystroke;
                    if key.key == "menu" || (key.key == "f10" && key.modifiers.shift) {
                        cx.stop_propagation();
                        window.prevent_default();
                        library.open_entry_menu(
                            &path,
                            is_folder,
                            keyboard_position.get(),
                            window,
                            cx,
                        );
                    }
                }),
            )
    }

    fn open_entry_menu(
        &mut self,
        path: &str,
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
            path: path.to_owned(),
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
        source: &str,
        kind: ProjectEntryKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selection.is_none() || !self.entry_writes_idle() || window.has_active_dialog(cx) {
            return;
        }
        let (initial, title, label, action) = match kind {
            ProjectEntryKind::File => (
                source.rsplit('/').next().unwrap_or(source),
                "Rename file",
                "File name",
                "Rename",
            ),
            ProjectEntryKind::Folder => {
                (source, "Move or rename folder", "New project path", "Move")
            }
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
            source: source.to_owned(),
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
        let destination = match draft.kind {
            ProjectEntryKind::File => {
                if name.is_empty() {
                    return fail("Enter a file name.".into(), cx);
                }
                if name.contains(['/', '\\']) {
                    return fail("Enter a file name without a folder path.".into(), cx);
                }
                if name.starts_with('.') {
                    return fail(
                        "Choose a name that begins with a character other than a dot.".into(),
                        cx,
                    );
                }
                draft
                    .source
                    .rsplit_once('/')
                    .map_or_else(|| name.to_owned(), |(parent, _)| format!("{parent}/{name}"))
            }
            ProjectEntryKind::Folder => {
                if name.is_empty() {
                    return fail("Enter a new project path.".into(), cx);
                }
                name.replace('\\', "/")
            }
        };
        if destination == draft.source {
            return true;
        }
        let entry = match ProjectEntryMove::new(&draft.source, &destination, draft.kind) {
            Ok(entry) => entry,
            Err(error) => return fail(error.to_string(), cx),
        };
        if let Err(error) = self.start_entry_move(entry, None, window, cx) {
            *self.move_draft.as_ref().unwrap().error.borrow_mut() = Some(error.into());
            cx.notify();
        }
        false
    }

    pub(super) fn reorder_file_tree_entry(
        &mut self,
        drag: &crate::FileTreeDrag,
        target: &str,
        side: FileDropZone,
        bounds: gpui::Bounds<Pixels>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if !self.entry_writes_idle() {
            return;
        }
        let Some(selection) = self
            .selection
            .as_mut()
            .filter(|selection| selection.project.id == drag.project)
        else {
            return;
        };
        let Some(Ok(tree)) = &selection.tree else {
            return;
        };
        let parent = entry_parent(target);
        let Some(entries) = (if parent.is_empty() {
            Some(tree.as_slice())
        } else {
            crate::folder_children(tree, parent)
        }) else {
            return;
        };
        let Some(source) = entries
            .iter()
            .find(|entry| entry.path == drag.path.as_ref())
        else {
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
                old_offsets.insert(entry.name.as_str(), (entry.path.as_str(), old_top));
                old_top += height;
            }
            let target_top = old_offsets[target_entry.name.as_str()].1;
            let mut top = px(0.);
            let mut offsets = HashMap::new();
            let mut landing = None;
            for name in &order {
                let (path, previous) = old_offsets[name.as_str()];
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
                        .map(|motion| (motion, target));
                } else if previous != top {
                    offsets.insert(path.to_owned(), previous - top);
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
        siblings.insert(parent.to_owned(), order);
        if let Err(error) = selection.file_order.save(&siblings) {
            self.show_toast(
                format!("Couldn’t save file order: {error}"),
                true,
                window,
                cx,
            );
            return;
        }
        selection.file_order.siblings = siblings;
        self.pending_file_orders.remove(&selection.project.id);
        if let Some(Ok(tree)) = &mut selection.tree {
            selection.file_order.apply("", tree);
        }
        if let Some((reorder, landing)) = motion {
            selection.entry_reorder = Some(reorder);
            selection.entry_landing = landing;
        }
        cx.notify();
    }

    pub(super) fn drop_file_tree_entry(
        &mut self,
        drag: &crate::FileTreeDrag,
        target: &str,
        bounds: gpui::Bounds<Pixels>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let source = drag.path.as_ref();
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
        let result = ProjectEntryMove::new(source, &destination, kind)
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
                    .map_err(str::to_owned)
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
        if !self.entry_writes_ready() {
            return Err("Wait for the current project operation to finish.");
        }
        let Some(selection) = &self.selection else {
            return Err("Open a project before moving a folder.");
        };
        let remapped: HashSet<String> = selection
            .tabs
            .iter()
            .filter_map(|tab| entry.remap_path(&tab.path))
            .collect();
        let conflicting = selection.tabs.iter().any(|tab| {
            (entry.remap_path(&tab.path).is_some() || remapped.contains(&tab.path))
                && tab
                    .editor
                    .as_ref()
                    .and_then(|editor| editor.as_ref().ok())
                    .is_some_and(|editor| editor.saved != editor.state.read(cx).value().as_ref())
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
            let project = move_project_entry(&dir, &project, &move_entry)?;
            Ok::<_, io::Error>(MovedEntry {
                tree: project_tree(&dir, &project),
                versions: list_versions(&dir, &project),
                project,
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
                            library.show_toast(error.to_string(), true, window, cx);
                        }
                    }
                }
                library.start_next_save(window, cx);
                if library.snapshot_timer.is_none() {
                    library.start_snapshot(window, cx);
                }
                library.resume_navigation(window, cx);
                cx.notify();
            });
        }));
        cx.notify();
        Ok(())
    }

    fn finish_entry_move(
        &mut self,
        moved: MovedEntry,
        entry: &ProjectEntryMove,
        remapped: HashSet<String>,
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
        if let Some(Ok(projects)) = &mut self.projects
            && let Some(stored) = projects
                .iter_mut()
                .find(|project| project.id == moved.project.id)
        {
            *stored = moved.project.clone();
        }
        let Some(selection) = &mut self.selection else {
            return;
        };
        if selection.project.id != moved.project.id {
            return;
        }
        selection.project = moved.project;
        let root_order = drop
            .as_ref()
            .filter(|_| entry_parent(entry.destination()).is_empty())
            .and_then(|_| selection.tree.as_ref()?.as_ref().ok())
            .map(|entries| {
                entries
                    .iter()
                    .filter(|row| row.path != entry.destination())
                    .map(|row| row.name.clone())
                    .chain(std::iter::once(entry.destination().to_owned()))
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
        selection.set_tree(moved.tree);
        selection.build.invalidate();
        selection.versions = Some(moved.versions);
        selection.clear_comparisons();
        self.tree_task = None;
        let source = selection
            .file
            .as_deref()
            .and_then(|path| entry.remap_path(path));
        remap_open_tabs(selection, entry, &remapped, window, cx);
        selection.expanded_folders = selection
            .expanded_folders
            .drain()
            .map(|path| entry.remap_path(&path).unwrap_or(path))
            .collect();
        let target_bottom = drop.map(|drop| {
            selection.entry_landing = drop.landing.map(|mut motion| {
                let bounds = match selection.tree.as_ref() {
                    Some(Ok(entries)) if entry_parent(entry.destination()).is_empty() => entries
                        .iter()
                        .position(|row| row.path == entry.destination())
                        .map(|index| {
                            let scroll = &self.outline.file_scroll;
                            let top = scroll.bounds().top()
                                + scroll.offset().y
                                + crate::visible_folder_extent(
                                    &entries[..index],
                                    selection,
                                    px(f32::MAX),
                                    window,
                                );
                            let row = &entries[index];
                            let viewport = scroll.bounds();
                            let height = crate::file_tree_row_height(
                                row.children.is_some(),
                                selection.file_thumbnails.get(row).is_some(),
                            )
                            .min(viewport.size.height);
                            // An item may sort above the scroll viewport after it leaves a folder.
                            // End at the viewport edge instead of flying over the sidebar controls.
                            let top = top.clamp(viewport.top(), viewport.bottom() - height);
                            gpui::Bounds::new(
                                point(drop.bounds.left(), top),
                                gpui::size(drop.bounds.size.width, height),
                            )
                        })
                        .unwrap_or(drop.bounds),
                    _ => drop.bounds,
                };
                motion.restart(cx.background_executor().now());
                (motion, bounds)
            });
            drop.bounds.bottom()
        });
        let animated_destination = target_bottom
            .zip(entry.destination().rsplit_once('/'))
            .filter(|(_, (parent, _))| !selection.expanded_folders.contains(*parent))
            .map(|(bottom, (parent, _))| (bottom, SharedString::from(parent.to_owned())));
        let target = source.as_deref().unwrap_or(entry.destination());
        selection.expanded_folders.extend(
            target
                .match_indices('/')
                .map(|(index, _)| target[..index].to_owned()),
        );
        let destination_focus = cx.focus_handle();
        selection.entry_action_focus =
            Some((entry.destination().to_owned(), destination_focus.clone()));
        let workspace_focus = self.focus_handle.clone();
        window.defer(cx, move |window, app| {
            if window.focused(app) != restored_focus {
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
        }
        if comments {
            self.load_comments(cx);
        }
        if let Some(error) = order_error {
            self.show_toast(
                format!("Couldn’t save file order: {error}"),
                true,
                window,
                cx,
            );
        }
    }
}

fn remap_open_tabs(
    selection: &mut Selection,
    entry: &ProjectEntryMove,
    remapped: &HashSet<String>,
    window: &Window,
    cx: &mut Context<Library>,
) {
    selection
        .tabs
        .retain(|tab| !remapped.contains(&tab.path) || entry.remap_path(&tab.path).is_some());
    for tab in &mut selection.tabs {
        if let Some(path) = entry.remap_path(&tab.path) {
            tab.path = path;
            if tab
                .editor
                .as_ref()
                .and_then(|editor| editor.as_ref().ok())
                .is_some_and(|editor| {
                    !refract_native::file_preview::is_text_asset(&tab.path, editor.saved.as_bytes())
                })
            {
                tab.editor = None;
            } else if let Some(Ok(editor)) = &mut tab.editor {
                editor._autosave = Library::watch_source(&editor.state, &tab.path, window, cx);
            }
        }
    }
}

#[cfg(all(test, feature = "ui-tests"))]
mod tests {
    use super::*;
    use crate::initialize_app;
    use gpui::{Focusable, Modifiers, TestAppContext};
    use gpui_component::{Root, input::Position};
    use refract_native::{create_project, list_projects};
    use std::fs;

    #[gpui::test]
    fn dragging_file_tree_entries_moves_them_between_folders_and_root(cx: &mut TestAppContext) {
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        let folder = projects.join(&project.id);
        fs::create_dir(folder.join("sections")).unwrap();
        fs::create_dir(folder.join("archive")).unwrap();
        fs::write(folder.join("sections/intro.tex"), "Introduction").unwrap();
        cx.update(|app| {
            initialize_app(app);
            app.set_reduce_motion(true);
        });
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects.clone(), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.open_project(project.clone(), window, cx)
            });
        });
        cx.run_until_parked();
        cx.refresh().unwrap();

        let archive = cx.debug_bounds("tree/archive").unwrap().center();
        cx.simulate_click(archive, Modifiers::none());
        cx.refresh().unwrap();
        let sections = cx.debug_bounds("tree/sections").unwrap().center();
        let archive = cx.debug_bounds("tree/archive").unwrap().center();
        cx.simulate_mouse_down(sections, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(archive, MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        cx.simulate_mouse_up(archive, MouseButton::Left, Modifiers::none());
        cx.run_until_parked();
        cx.refresh().unwrap();
        assert!(folder.join("sections").is_dir());
        assert!(!folder.join("archive/sections").exists());
        let folder_row = cx.debug_bounds("tree/archive").unwrap().center();
        cx.simulate_click(folder_row, Modifiers::none());
        cx.refresh().unwrap();

        let start = cx.debug_bounds("tree/sections").unwrap().center();
        let end = cx.debug_bounds("tree/archive").unwrap().center();
        cx.simulate_mouse_down(start, gpui::MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(end, gpui::MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        cx.simulate_mouse_up(end, gpui::MouseButton::Left, Modifiers::none());
        cx.run_until_parked();
        cx.refresh().unwrap();
        assert!(!folder.join("sections").exists());
        assert_eq!(
            fs::read_to_string(folder.join("archive/sections/intro.tex")).unwrap(),
            "Introduction"
        );
        assert!(cx.debug_bounds("tree/archive/sections").is_some());

        let folder_row = cx.debug_bounds("tree/archive/sections").unwrap().center();
        cx.simulate_click(folder_row, Modifiers::none());
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("tree/archive/sections/intro.tex").is_none());

        let start = cx.debug_bounds("tree/main.tex").unwrap().center();
        let end = cx.debug_bounds("tree/archive/sections").unwrap().center();
        cx.simulate_mouse_down(start, gpui::MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(end, gpui::MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        cx.simulate_mouse_up(end, gpui::MouseButton::Left, Modifiers::none());
        cx.run_until_parked();
        cx.refresh().unwrap();
        assert!(!folder.join("main.tex").exists());
        assert!(folder.join("archive/sections/main.tex").is_file());
        assert!(cx.debug_bounds("tree/archive/sections/main.tex").is_some());

        for (path, selector) in [
            (
                "archive/sections/main.tex",
                "tree/archive/sections/main.tex",
            ),
            ("archive/sections", "tree/archive/sections"),
        ] {
            let start = cx.debug_bounds(selector).unwrap().center();
            let end = cx.debug_bounds("file-tree-background").unwrap().center();
            cx.simulate_mouse_down(start, gpui::MouseButton::Left, Modifiers::none());
            cx.simulate_mouse_move(end, gpui::MouseButton::Left, Modifiers::none());
            cx.simulate_mouse_move(
                end + point(px(1.), px(0.)),
                MouseButton::Left,
                Modifiers::none(),
            );
            cx.refresh().unwrap();
            assert!(cx.debug_bounds("file-tree-root-slot").is_some());
            cx.simulate_mouse_up(end, gpui::MouseButton::Left, Modifiers::none());
            cx.run_until_parked();
            cx.refresh().unwrap();
            assert!(cx.debug_bounds("file-tree-root-slot").is_none());
            assert!(!folder.join(path).exists());
        }
        assert!(folder.join("main.tex").is_file());
        assert!(folder.join("sections/intro.tex").is_file());
        assert_eq!(list_projects(&projects).unwrap()[0].root_file(), "main.tex");
        for reopen in [false, true] {
            if reopen {
                cx.update(|window, app| {
                    library.update(app, |view, cx| {
                        view.open_project(project.clone(), window, cx)
                    });
                });
                cx.run_until_parked();
                cx.refresh().unwrap();
            }
            assert!(
                cx.debug_bounds("tree/archive").unwrap().top()
                    < cx.debug_bounds("tree/main.tex").unwrap().top()
            );
            assert!(
                cx.debug_bounds("tree/main.tex").unwrap().top()
                    < cx.debug_bounds("tree/sections").unwrap().top()
            );
        }
    }

    #[gpui::test]
    fn dragging_folder_edges_reorders_siblings_and_saves_order(cx: &mut TestAppContext) {
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        let folder = projects.join(&project.id);
        fs::create_dir(folder.join("archive")).unwrap();
        fs::create_dir(folder.join("sections")).unwrap();
        cx.update(|app| {
            initialize_app(app);
            app.set_reduce_motion(true);
        });
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects.clone(), window, cx));
            view.update(cx, |view, cx| {
                view.open_project(project.clone(), window, cx)
            });
            Root::new(view, window, cx)
        });
        cx.run_until_parked();
        cx.refresh().unwrap();

        let start = cx.debug_bounds("tree/sections").unwrap().center();
        let archive = cx.debug_bounds("tree/archive").unwrap();
        let end = point(archive.center().x, archive.top() + px(3.));
        cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(end, MouseButton::Left, Modifiers::none());
        cx.refresh().unwrap();
        cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::none());
        cx.run_until_parked();
        cx.refresh().unwrap();
        assert!(
            cx.debug_bounds("tree/sections").unwrap().top()
                < cx.debug_bounds("tree/archive").unwrap().top()
        );
        assert!(folder.join("sections").is_dir());
        assert!(!folder.join("archive/sections").exists());
        let mut tree = project_tree(&projects, &project).unwrap();
        FileOrder::load(&projects, &project.id).apply("", &mut tree);
        assert_eq!(tree[0].name, "sections");
    }

    #[gpui::test]
    fn tree_context_menu_restores_focus_and_dispatches_actions(cx: &mut TestAppContext) {
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        fs::create_dir(projects.join(&project.id).join("sections")).unwrap();
        fs::create_dir(projects.join(&project.id).join("archive")).unwrap();
        cx.update(initialize_app);
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects.clone(), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.update(|window, app| {
            library.update(app, |view, cx| view.open_project(project, window, cx));
        });
        cx.run_until_parked();

        for (row_selector, actions_selector) in [
            ("tree/main.tex", "file-actions/main.tex"),
            ("tree/sections", "file-actions/sections"),
        ] {
            let row = cx.debug_bounds(row_selector).unwrap();
            let actions = cx.debug_bounds(actions_selector).unwrap();
            assert!((actions.center().y - row.center().y).abs() <= px(0.5));
        }

        let folder_row = cx.debug_bounds("tree/sections").unwrap();
        cx.simulate_click(folder_row.center(), Modifiers::none());
        cx.refresh().unwrap();
        let folder_row = cx.debug_bounds("tree/sections").unwrap();
        let folder_focus = cx.update(|window, app| window.focused(app).unwrap());
        cx.simulate_keystrokes("shift-f10");
        cx.update(|window, app| {
            let menu = library.read(app).entry_menu.as_ref().unwrap();
            assert_eq!(menu.path, "sections");
            assert_eq!(menu.position.x, folder_row.left());
            assert!((menu.position.y - folder_row.bottom()).abs() <= px(2.));
            assert!(menu.actions[0].1.is_focused(window));
        });
        assert!(cx.debug_bounds("entry-menu").is_some());
        cx.simulate_keystrokes("up");
        cx.update(|window, app| {
            let menu = library.read(app).entry_menu.as_ref().unwrap();
            assert!(menu.actions.last().unwrap().1.is_focused(window));
        });
        cx.simulate_keystrokes("down escape");
        cx.update(|window, app| {
            assert!(library.read(app).entry_menu.is_none());
            assert!(folder_focus.is_focused(window));
        });
        cx.simulate_keystrokes("menu down enter");
        cx.update(|window, app| {
            let view = library.read(app);
            assert!(view.entry_menu.is_none());
            let draft = view.move_draft.as_ref().unwrap();
            assert_eq!(draft.source, "sections");
            assert!(window.has_active_dialog(app));
        });
        cx.simulate_keystrokes("escape");

        let file_row = cx.debug_bounds("tree/main.tex").unwrap();
        cx.simulate_mouse_down(file_row.center(), MouseButton::Right, Modifiers::none());
        cx.simulate_mouse_up(file_row.center(), MouseButton::Right, Modifiers::none());
        cx.update(|window, app| {
            let menu = library.read(app).entry_menu.as_ref().unwrap();
            assert_eq!(menu.path, "main.tex");
            assert_eq!(menu.position, file_row.center());
            assert!(menu.actions[0].1.is_focused(window));
        });
        cx.simulate_keystrokes("escape shift-f10 enter");
        cx.update(|window, app| {
            let view = library.read(app);
            assert!(view.entry_menu.is_none());
            assert_eq!(view.move_draft.as_ref().unwrap().source, "main.tex");
            assert!(window.has_active_dialog(app));
        });
        cx.simulate_keystrokes("escape");
        cx.refresh().unwrap();
        let action = cx.debug_bounds("file-actions/main.tex").unwrap().center();
        cx.simulate_click(action, Modifiers::none());
        cx.update(|window, app| {
            let menu = library.read(app).entry_menu.as_ref().unwrap();
            assert_eq!(menu.path, "main.tex");
            assert!(menu.actions[0].1.is_focused(window));
        });
        cx.simulate_keystrokes("escape");
        cx.refresh().unwrap();
        let archive = cx.debug_bounds("tree/archive").unwrap();
        cx.simulate_click(archive.center(), Modifiers::none());
        cx.update(|_, app| {
            assert!(
                !library
                    .read(app)
                    .selection
                    .as_ref()
                    .unwrap()
                    .expanded_folders
                    .contains("archive")
            );
        });
        let sections = cx.debug_bounds("file-actions/sections").unwrap();
        cx.simulate_click(sections.center(), Modifiers::none());
        cx.simulate_keystrokes("down enter");
        cx.simulate_input("archive/sections");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.update(|window, app| {
            let selection = library.read(app).selection.as_ref().unwrap();
            assert!(selection.expanded_folders.contains("archive"));
            let (path, focus) = selection.entry_action_focus.as_ref().unwrap();
            assert_eq!(path, "archive/sections");
            assert!(focus.is_focused(window));
        });
        cx.simulate_keystrokes("shift-f10");
        cx.update(|_, app| {
            assert_eq!(
                library.read(app).entry_menu.as_ref().unwrap().path,
                "archive/sections"
            );
        });
        cx.simulate_keystrokes("down enter");
        cx.simulate_input("archive/appendix");
        let editor = cx.update(|window, app| {
            library.update(app, |view, cx| {
                assert!(!view.submit_entry_move(window, cx));
                let editor = view.active_editor().unwrap();
                editor.update(cx, |input, cx| input.focus(window, cx));
                editor
            })
        });
        cx.run_until_parked();
        cx.update(|window, app| {
            let selection = library.read(app).selection.as_ref().unwrap();
            assert_eq!(
                selection.entry_action_focus.as_ref().unwrap().0,
                "archive/appendix"
            );
            assert!(editor.read(app).focus_handle(app).is_focused(window));
            assert_eq!(selection.file.as_deref(), Some("main.tex"));
        });
    }

    #[gpui::test]
    fn renames_and_moves_open_files_without_losing_editor_state(cx: &mut TestAppContext) {
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        let folder = projects.join(&project.id);
        fs::create_dir(folder.join("sections")).unwrap();
        fs::write(folder.join("sections/intro.tex"), "Introduction\n").unwrap();
        cx.update(initialize_app);
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects.clone(), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.update(|window, app| {
            library.update(app, |view, cx| view.open_project(project, window, cx))
        });
        cx.run_until_parked();
        let main_editor = cx.update(|window, app| {
            let editor = library.read(app).selection.as_ref().unwrap().tabs[0]
                .editor
                .as_ref()
                .unwrap()
                .as_ref()
                .unwrap()
                .state
                .clone();
            library.update(app, |view, cx| {
                view.open_entry_move_dialog("main.tex", ProjectEntryKind::File, window, cx)
            });
            editor
        });
        cx.simulate_input("sections/invalid.tex");
        cx.simulate_keystrokes("enter");
        cx.update(|window, app| {
            assert!(window.has_active_dialog(app));
            let draft = library.read(app).move_draft.as_ref().unwrap();
            assert_eq!(
                draft.error.borrow().as_deref(),
                Some("Enter a file name without a folder path.")
            );
        });
        cx.simulate_keystrokes(if cfg!(target_os = "macos") {
            "cmd-a"
        } else {
            "ctrl-a"
        });
        cx.simulate_input("paper.tex");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.update(|window, app| {
            assert!(!window.has_active_dialog(app));
            let selection = library.read(app).selection.as_ref().unwrap();
            assert_eq!(selection.project.root_file(), "paper.tex");
            assert_eq!(selection.file.as_deref(), Some("paper.tex"));
            assert_eq!(
                selection.tabs[0]
                    .editor
                    .as_ref()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .state
                    .entity_id(),
                main_editor.entity_id()
            );
            library.update(app, |view, cx| {
                view.open_file("sections/intro.tex".into(), window, cx)
            });
        });
        assert!(!folder.join("main.tex").exists());
        cx.run_until_parked();
        let intro_editor = cx.update(|window, app| {
            let editor = library.read(app).selection.as_ref().unwrap().tabs[1]
                .editor
                .as_ref()
                .unwrap()
                .as_ref()
                .unwrap()
                .state
                .clone();
            library.update(app, |view, cx| {
                view.open_entry_move_dialog("sections", ProjectEntryKind::Folder, window, cx)
            });
            editor
        });
        cx.simulate_input("chapters");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.update(|window, app| {
            assert!(!window.has_active_dialog(app));
            let selection = library.read(app).selection.as_ref().unwrap();
            assert_eq!(selection.file.as_deref(), Some("chapters/intro.tex"));
            assert!(selection.expanded_folders.contains("chapters"));
            assert_eq!(
                selection.tabs[1]
                    .editor
                    .as_ref()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .state
                    .entity_id(),
                intro_editor.entity_id()
            );
            intro_editor.update(app, |editor, cx| {
                editor.set_cursor_position(Position::new(0, 0), window, cx);
                editor.focus(window, cx);
            });
        });
        cx.simulate_input("Updated ");
        cx.run_until_parked();
        assert_eq!(
            fs::read_to_string(folder.join("chapters/intro.tex")).unwrap(),
            "Updated Introduction\n"
        );
        assert!(!folder.join("sections").exists());
        assert_eq!(
            list_projects(&projects).unwrap()[0].root_file(),
            "paper.tex"
        );
    }
}
