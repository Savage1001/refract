use super::*;

impl Library {
    pub(super) fn file_tree(
        &self,
        selection: &Selection,
        disclosure: Option<&DisclosureFrame>,
        palette: Palette,
        window: &Window,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let drag_active = selection.file_drag.is_some();
        if drag_active {
            selection.file_drag_rows.borrow_mut().clear();
        }
        let tree = div()
            .id("file-tree")
            .track_scroll(&self.outline.read(cx).file_scroll)
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll()
            .on_drag_move(cx.listener(
                |library, event: &gpui::DragMoveEvent<FileTreeDrag>, window, cx| {
                    let drag = event.drag(cx).clone();
                    library.preview_file_drop(&drag, window, cx);
                },
            ))
            .on_drop(cx.listener(|library, drag: &FileTreeDrag, window, cx| {
                library.finish_file_drop(drag, window, cx);
            }))
            .on_scroll(cx.listener(|view, _, window, cx| {
                if view.settle_sidebar_disclosure() {
                    cx.notify();
                }
                view.handle_file_tree_scrolled(window, cx);
            }));
        let background = div()
            .id("file-tree-background")
            .debug_selector(|| "file-tree-background".into())
            .role(gpui::Role::Group)
            .aria_label("File list background")
            .flex_grow(1.)
            .flex_shrink_0()
            .min_h(px(48.));
        let background = if drag_active {
            Self::measure_file_drop_row(
                background,
                selection,
                ProjectFilePath::ROOT,
                Some(true),
                selection.tree_root_names.clone(),
                cx.weak_entity(),
            )
        } else {
            background
        };
        let gap = selection
            .file_drag
            .as_ref()
            .and_then(|drag| drag.gap(&self.outline.read(cx).file_scroll, window, cx));
        let outline = gap.map(|(bounds, is_root, opacity)| {
            div()
                .id(if is_root {
                    "file-tree-root-slot"
                } else {
                    "file-tree-reorder-gap"
                })
                .debug_selector(move || {
                    if is_root {
                        "file-tree-root-slot".into()
                    } else {
                        "file-tree-reorder-gap".into()
                    }
                })
                .absolute()
                .left(bounds.left() - self.outline.read(cx).file_scroll.bounds().left())
                .top(bounds.top() - self.outline.read(cx).file_scroll.bounds().top())
                .w(bounds.size.width)
                .h(bounds.size.height)
                .rounded_md()
                .border_1()
                .border_color(rgb(palette.accent).opacity(0.7))
                .bg(rgb(palette.accent).opacity(0.09))
                .opacity(opacity)
        });
        let tree = match &selection.tree {
            None => tree.child(div().text_color(rgb(palette.muted)).child("Loading files…")),
            Some(Err(error)) => tree.child(format!("Couldn’t list project files: {error}")),
            Some(Ok(entries)) => tree.children(entries.iter().map(|entry| {
                Self::file_tree_entry(entry, selection, palette, 0, disclosure, true, cx)
            })),
        };
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(48.))
            .pt(px(10.))
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_hidden()
                    .child(tree.child(background))
                    .children(outline),
            )
    }

    fn measure_file_drop_row(
        row: gpui::Stateful<gpui::Div>,
        selection: &Selection,
        target: ProjectFilePath,
        folder_expanded: Option<bool>,
        child_names: Rc<[String]>,
        owner: gpui::WeakEntity<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let rows = selection.file_drag_rows.clone();
        let scheduled = selection.file_drag_measure_scheduled.clone();
        let snapshot_pending = selection
            .file_drag
            .as_ref()
            .is_some_and(|motion| motion.snapshot_pending());
        row.relative().child(
            canvas(
                move |bounds, window, cx| {
                    rows.borrow_mut().insert(
                        target.clone(),
                        file_move_view::EntryDropRow {
                            bounds,
                            folder_expanded,
                            child_names: child_names.clone(),
                        },
                    );
                    // The first drag frame has no drop preview yet: its rows
                    // exist only after this paint. Re-preview once they are
                    // measured so the gap appears without another pointer move.
                    if snapshot_pending && !scheduled.replace(true) {
                        let owner = owner.clone();
                        let scheduled = scheduled.clone();
                        window.defer(cx, move |window, cx| {
                            scheduled.set(false);
                            let _ = owner.update(cx, |library, cx| {
                                library.refresh_file_drop_after_measure(window, cx);
                            });
                        });
                    }
                },
                |_, (), _, _| {},
            )
            .absolute()
            .inset_0(),
        )
    }

    fn file_tree_entry(
        entry: &ProjectEntry,
        selection: &Selection,
        palette: Palette,
        depth: usize,
        disclosure: Option<&DisclosureFrame>,
        live: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let path = SharedString::from(entry.path.as_str());
        let is_folder = entry.children.is_some();
        let expanded = selection.expanded_folders.contains(&entry.path);
        let active = selection.file.as_deref() == Some(entry.path.as_str());
        let thumbnail = selection.file_thumbnails.get(entry);
        let inset = if is_folder { 4. } else { 10. } + 12. * depth as f32;
        let height = file_tree_row_height(is_folder, thumbnail.is_some());
        let folder_focus =
            (is_folder && live).then(|| selection.sidebar_disclosure.folder_focus(&path, cx));
        let frame = disclosure.filter(
            |frame| matches!(&frame.target, DisclosureTarget::Folder(target) if target == &path),
        );
        let row = div()
            .id(SharedString::from(format!("tree/{}", entry.path)))
            .debug_selector(|| format!("tree/{}", entry.path))
            .flex()
            .items_center()
            .relative()
            .overflow_hidden()
            .gap_2()
            .rounded(px(if is_folder { 5. } else { 6. }))
            .pl(px(inset))
            .pr(px(32.))
            .h(height)
            .text_size(px(13.))
            .line_height(px(19.5))
            .when(active, |row| {
                row.bg(rgb(palette.selection))
                    .font_weight(FontWeight(550.))
                    .child(
                        div()
                            .absolute()
                            .left_0()
                            .top_0()
                            .bottom_0()
                            .w(px(2.))
                            .bg(rgb(palette.accent)),
                    )
            })
            .when(is_folder, |row| {
                row.text_color(rgb(palette.muted))
                    .child(
                        sidebar_disclosure::disclosure_chevron(expanded, frame)
                            .size(px(14.))
                            .flex_none()
                            .text_color(rgb(palette.muted)),
                    )
                    .child(
                        svg()
                            .path("refract/folder.svg")
                            .size(px(15.))
                            .flex_none()
                            .text_color(rgb(palette.muted)),
                    )
            })
            .when_some(thumbnail, |row, image| {
                row.child(
                    div()
                        .id("file-thumbnail")
                        .debug_selector(|| format!("thumbnail/{}", entry.path))
                        .flex_none()
                        .size(px(32.))
                        .rounded(px(4.))
                        .bg(gpui::rgba(0x88888822))
                        .child(
                            img(image.clone())
                                .size_full()
                                .rounded(px(4.))
                                .object_fit(gpui::ObjectFit::Contain),
                        ),
                )
            })
            .when(!is_folder && thumbnail.is_none(), |row| {
                let extension: String = entry
                    .name
                    .rsplit('.')
                    .next()
                    .unwrap_or("file")
                    .chars()
                    .take(4)
                    .collect();
                row.child(
                    div()
                        .flex_none()
                        .rounded(px(3.))
                        .px(px(3.))
                        .py(px(1.))
                        .border_1()
                        .border_color(rgb(palette.input_border))
                        .font_family(monospace_font())
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(px(8.))
                        .line_height(px(9.))
                        .text_color(rgb(palette.muted))
                        .child(extension.to_uppercase()),
                )
            })
            .child(div().min_w(px(0.)).truncate().child(entry.name.clone()));
        let row = row.when_some(
            selection.file_drag.as_ref().and_then(|drag| {
                drag.highlight_opacity(&entry.path, cx.background_executor().now())
            }),
            |row, opacity| {
                row.child(
                    div()
                        .id("file-tree-nesting")
                        .debug_selector(|| format!("file-tree-nesting/{path}"))
                        .absolute()
                        .inset_0()
                        .rounded_md()
                        .border_1()
                        .border_color(rgb(palette.accent).opacity(opacity * 3.))
                        .bg(rgb(palette.accent).opacity(opacity)),
                )
            },
        );
        let row = if live {
            let row_bottom = Rc::new(Cell::<Pixels>::default());
            let action_path = entry.path.clone();
            let action_bottom = row_bottom.clone();
            let activate = move |library: &mut Self,
                                 window: &mut Window,
                                 cx: &mut Context<Self>| {
                if is_folder {
                    library.toggle_folder(action_path.as_str(), action_bottom.get(), window, cx);
                } else {
                    library.reveal_workspace_pane(Pane::Editor, window, cx);
                    library.open_file(action_path.clone(), window, cx);
                }
            };
            let click = activate.clone();
            let drag = FileTreeDrag {
                project: selection.project.id.clone(),
                project_directory: selection.project_directory.clone(),
                path: entry.path.clone(),
                preview: Rc::new(project_drag::ProjectDrag::for_entry(
                    entry,
                    thumbnail.cloned(),
                    palette,
                )),
                is_folder,
            };
            let owner = cx.weak_entity();
            let mut row = row;
            if selection.file_drag.is_some() {
                let child_names = selection
                    .tree_child_names
                    .get(&entry.path)
                    .cloned()
                    .unwrap_or_default();
                row = Self::measure_file_drop_row(
                    row,
                    selection,
                    entry.path.clone(),
                    is_folder.then_some(expanded),
                    child_names,
                    owner.clone(),
                );
            }
            let row = row
                .cursor(grab_cursor())
                .on_drag(drag, move |drag, offset, window, cx| {
                    let now = cx.background_executor().now();
                    let animate = !cx.reduce_motion();
                    let preview = cx.new(|_| drag.preview.lift(offset, now, animate));
                    let _ =
                        owner.update(cx, |library, cx| library.begin_file_drag(drag, window, cx));
                    preview
                })
                .tab_index(1)
                .role(gpui::Role::Button)
                .hover(move |style| style.bg(rgb(palette.hover)))
                .focus(move |style| style.text_color(rgb(palette.focus)))
                .when_some(folder_focus.as_ref(), |row, focus| {
                    row.track_focus(&focus.trigger)
                        .aria_label(entry.name.clone())
                        .aria_expanded(expanded)
                        .child(
                            canvas(
                                move |bounds, _, _| row_bottom.set(bounds.bottom()),
                                |_, (), _, _| {},
                            )
                            .absolute()
                            .inset_0(),
                        )
                })
                .when(!is_folder, |row| row.aria_label(format!("Open {path}")))
                .on_click(cx.listener(move |library, _, window, cx| click(library, window, cx)))
                .on_key_down(cx.listener(
                    move |library, event: &gpui::KeyDownEvent, window, cx| {
                        if !event.keystroke.modifiers.modified()
                            && matches!(event.keystroke.key.as_str(), "enter" | "space")
                        {
                            window.prevent_default();
                            activate(library, window, cx);
                        }
                    },
                ));
            let actions_focus = selection
                .entry_action_focus
                .as_ref()
                .filter(|(path, _)| *path == entry.path)
                .map(|(_, focus)| focus);
            Self::entry_menu(
                row,
                entry.path.clone(),
                is_folder,
                active,
                actions_focus,
                palette,
                cx,
            )
            .into_any_element()
        } else {
            row.into_any_element()
        };
        let mut node = div()
            .id(SharedString::from(format!("entry/{}", entry.path)))
            .flex_none()
            .when_some(
                selection
                    .file_drag
                    .as_ref()
                    .filter(|drag| drag.source.as_str() == path.as_ref()),
                |node, drag| node.opacity(drag.source_opacity(cx.background_executor().now())),
            )
            .when_some(
                selection
                    .entry_landing
                    .as_ref()
                    .filter(|(_, _, target)| target == entry.path),
                |node, (motion, _, _)| node.opacity(motion.reveal(cx.background_executor().now())),
            )
            .when_some(
                selection
                    .file_drag
                    .as_ref()
                    .and_then(|drag| drag.offset(&entry.path, cx.background_executor().now()))
                    .or_else(|| {
                        selection.entry_reorder.as_ref().and_then(|reorder| {
                            reorder.offset(&entry.path, cx.background_executor().now())
                        })
                    }),
                |node, offset| node.relative().top(offset),
            )
            .when(is_folder && live, |node| {
                node.tab_index(1).tab_stop(false).tab_group()
            })
            .child(row);
        if let Some(children) = entry
            .children
            .as_ref()
            .filter(|_| expanded || frame.is_some())
        {
            let live_children = live && expanded;
            node = node.child(
                div()
                    .id("folder-children")
                    .debug_selector(|| format!("folder-children/{path}"))
                    .when_some(
                        folder_focus.as_ref().filter(|_| live_children),
                        |body, focus| body.track_focus(&focus.children),
                    )
                    .when_some(frame, |body, frame| {
                        body.h(frame.height).min_h(px(0.)).overflow_hidden()
                    })
                    .children(children.iter().map(|entry| {
                        Self::file_tree_entry(
                            entry,
                            selection,
                            palette,
                            depth + 1,
                            disclosure,
                            live_children,
                            cx,
                        )
                    })),
            );
        }
        node.into_any_element()
    }

    fn file_tabs(
        &self,
        selection: &Selection,
        palette: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        div()
            .id("file-tabs")
            .flex()
            .flex_none()
            .w_full()
            .min_h(px(44.))
            .gap_1()
            .overflow_x_scroll()
            .children(selection.tabs.iter().map(|tab| {
                let is_active = selection.file.as_deref() == Some(tab.path.as_str());
                let text = if is_active {
                    palette.text
                } else {
                    palette.muted
                };
                let name = tab.path.rsplit('/').next().unwrap_or(&tab.path).to_owned();
                let open = tab.path.clone();
                let open_by_key = open.clone();
                let close = open.clone();
                let close_by_key = open.clone();
                div()
                    .id(SharedString::from(format!("tab/{}", tab.path)))
                    .debug_selector(|| format!("tab/{}", tab.path))
                    .relative()
                    .flex()
                    .flex_none()
                    .items_center()
                    .pb(px(2.))
                    .border_l_1()
                    .border_r_1()
                    .border_color(gpui::transparent_black())
                    .text_color(rgb(text))
                    .when(is_active, |tab| {
                        tab.bg(rgb(palette.hover))
                            .border_color(rgb(palette.border))
                            .child(
                                div()
                                    .absolute()
                                    .bottom_0()
                                    .left(px(-1.))
                                    .right(px(-1.))
                                    .h(px(2.))
                                    .bg(rgb(palette.accent)),
                            )
                    })
                    .child(
                        div()
                            .id("open")
                            .track_focus(&tab.open_focus)
                            .cursor_pointer()
                            .py(px(10.))
                            .px(px(9.))
                            .text_size(px(12.))
                            .line_height(px(18.))
                            .focus(move |style| style.text_color(rgb(palette.focus)))
                            .hover(move |style| style.bg(rgb(palette.hover)))
                            .child(name)
                            .on_click(cx.listener(move |library, _, window, cx| {
                                library.open_file(open.clone(), window, cx)
                            }))
                            .on_key_down(cx.listener(
                                move |library, event: &gpui::KeyDownEvent, window, cx| {
                                    if event.keystroke.key == "enter"
                                        || event.keystroke.key == "space"
                                    {
                                        library.open_file(open_by_key.clone(), window, cx);
                                    }
                                },
                            )),
                    )
                    .child(
                        div()
                            .id("close")
                            .track_focus(&tab.close_focus)
                            .cursor_pointer()
                            .w(px(32.))
                            .h(px(28.))
                            .rounded(px(6.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_color(rgb(palette.sidebar_muted))
                            .focus(move |style| style.text_color(rgb(palette.focus)))
                            .hover(move |style| {
                                let background = if is_active {
                                    gpui::Hsla::from(rgb(palette.text)).opacity(0.08)
                                } else {
                                    rgb(palette.hover).into()
                                };
                                style.bg(background).text_color(rgb(palette.text))
                            })
                            .child(
                                svg()
                                    .path("refract/close.svg")
                                    .size(px(18.))
                                    .text_color(rgb(palette.sidebar_muted)),
                            )
                            .on_click(cx.listener(move |library, _, window, cx| {
                                library.request_navigation(
                                    Navigation::CloseFile(close.clone()),
                                    window,
                                    cx,
                                )
                            }))
                            .on_key_down(cx.listener(
                                move |library, event: &gpui::KeyDownEvent, window, cx| {
                                    if event.keystroke.key == "enter"
                                        || event.keystroke.key == "space"
                                    {
                                        library.request_navigation(
                                            Navigation::CloseFile(close_by_key.clone()),
                                            window,
                                            cx,
                                        );
                                    }
                                },
                            )),
                    )
            }))
    }

    pub(super) fn source_pane(
        &self,
        selection: &Selection,
        viewport_width: f32,
        palette: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let pane = div()
            .debug_selector(|| "source-pane".into())
            .relative()
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .flex()
            .flex_col()
            .overflow_hidden()
            .when(selection.retained_restore_stages, |pane| {
                pane.child(
                    div().p_2().bg(rgb(palette.warning_surface)).child(
                        "Temporary restore data remains in this project. It has been preserved because it could not be safely cleaned.",
                    ),
                )
            });
        let Some(path) = &selection.file else {
            return pane.child(
                div()
                    .text_color(rgb(palette.muted))
                    .child("Choose a file from the sidebar."),
            );
        };
        let editor = selection
            .tabs
            .iter()
            .find(|tab| tab.path == path)
            .and_then(|tab| tab.editor.as_ref());
        let compact_header = viewport_width <= 800.;
        let action_padding = px(if compact_header { 6. } else { 8. });
        let header_inset = px(if compact_header { 10. } else { 16. });
        let mut header = div()
            .flex()
            .flex_wrap()
            .items_center()
            .min_h(px(40.))
            .gap(px(6.))
            .py(px(5.))
            .mx(header_inset)
            .border_t_1()
            .border_color(rgb(palette.border))
            .text_size(px(if compact_header { 11. } else { 12. }))
            .text_color(rgb(palette.muted))
            .child(self.show_in_pdf_button(selection, action_padding, palette, cx));
        if let Some(Ok(editor)) = editor {
            header = header
                .child(self.commands_button(action_padding, palette, cx))
                .child(self.source_find_button(action_padding, palette, cx));
            if editor.save_error.is_some() {
                header = header.child(workspace_tools::tool_button(
                    "save-file",
                    "Retry save",
                    false,
                    palette,
                    cx,
                    |library, window, cx| library.save_active_file(window, cx),
                ));
            }
        }
        let (preview, top_inset) = match (&selection.asset_preview, editor) {
            (Some(asset), _) => (
                self.asset_preview(asset, palette, cx).into_any_element(),
                20.,
            ),
            (_, None) => (div().child("Loading source…").into_any_element(), 20.),
            (_, Some(Err(error))) => (
                div()
                    .child(format!("Couldn’t open source: {error}"))
                    .into_any_element(),
                20.,
            ),
            // The text editor contributes its own top inset before the first line.
            (_, Some(Ok(editor))) => (
                self.source_editor(editor, palette, cx).into_any_element(),
                if cfg!(windows) { 10. } else { 9. },
            ),
        };
        pane.child(
            div()
                .flex_none()
                .border_b_1()
                .border_color(rgb(palette.border))
                .child(self.file_tabs(selection, palette, cx))
                .child(header),
        )
        .when(
            self.editor_find.visible && editor.is_some_and(Result::is_ok),
            |pane| pane.child(self.source_find_panel(palette, cx)),
        )
        .children(
            editor
                .and_then(|editor| editor.as_ref().ok()?.save_error.clone())
                .map(|error| format!("Couldn’t save source: {error}")),
        )
        .children(selection.comment_status)
        .children(self.commands_popup(palette, cx))
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h(px(0.))
                .pt(px(top_inset))
                .child(preview),
        )
    }
}

#[derive(Clone)]
pub(super) struct FileTreeDrag {
    pub(super) project: String,
    pub(super) project_directory: PathBuf,
    pub(super) path: ProjectFilePath,
    pub(super) preview: Rc<project_drag::ProjectDrag>,
    pub(super) is_folder: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FileDropZone {
    Into,
    Before,
    After,
}

impl FileTreeDrag {
    pub(super) fn drop_zone(
        &self,
        target: &ProjectFilePath,
        folder_expanded: Option<bool>,
        bounds: gpui::Bounds<Pixels>,
        pointer: gpui::Point<Pixels>,
    ) -> Option<FileDropZone> {
        if !target.is_root() && target != self.path && target.parent_str() == self.path.parent_str()
        {
            let edge = bounds.size.height * 0.25;
            if folder_expanded.is_none()
                || (self.is_folder && folder_expanded == Some(false))
                || pointer.y <= bounds.top() + edge
                || pointer.y >= bounds.bottom() - edge
            {
                return Some(if pointer.y < bounds.center().y {
                    FileDropZone::Before
                } else {
                    FileDropZone::After
                });
            }
        }
        (folder_expanded.is_some_and(|expanded| expanded || !self.is_folder)
            && self.destination(target).is_some())
        .then_some(FileDropZone::Into)
    }

    pub(super) fn can_move_into(&self, target: &ProjectFilePath, child_names: &[String]) -> bool {
        let Some(destination) = self.destination(target) else {
            return false;
        };
        let name = destination.name();
        if child_names.iter().any(|child| child == name) {
            return false;
        }
        let folded = name.to_lowercase();
        // Consult the filesystem only for differently cased names that might collide.
        !child_names
            .iter()
            .any(|child| child.to_lowercase() == folded)
            || self
                .project_directory
                .join(destination)
                .symlink_metadata()
                .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
    }

    pub(super) fn destination(&self, target: &ProjectFilePath) -> Option<ProjectFilePath> {
        let source = &self.path;
        let parent = source
            .parent()
            .unwrap_or_else(|| ProjectFilePath::ROOT.clone());
        if parent == *target
            || target == source
            || target
                .strip_prefix(source)
                .is_some_and(|rest| !rest.is_root())
        {
            return None;
        }
        target.join_component(source.name()).ok()
    }
}

pub(super) fn file_tree_row_height(folder: bool, thumbnail: bool) -> Pixels {
    px(if folder {
        31.5
    } else if thumbnail {
        48.
    } else {
        35.5
    })
}

pub(super) fn folder_children<'a>(
    entries: &'a [ProjectEntry],
    path: &ProjectFilePath,
) -> Option<&'a [ProjectEntry]> {
    entries.iter().find_map(|entry| {
        let children = entry.children.as_deref()?;
        if entry.path == *path {
            Some(children)
        } else if path
            .strip_prefix(&entry.path)
            .is_some_and(|rest| !rest.is_root())
        {
            folder_children(children, path)
        } else {
            None
        }
    })
}

pub(super) fn visible_folder_extent(
    entries: &[ProjectEntry],
    selection: &Selection,
    limit: Pixels,
    window: &Window,
) -> Pixels {
    let mut extent = px(0.);
    for entry in entries {
        extent += window.pixel_snap(file_tree_row_height(
            entry.children.is_some(),
            selection.file_thumbnails.get(entry).is_some(),
        ));
        if extent >= limit {
            return limit;
        }
        if let Some(children) = &entry.children
            && selection.expanded_folders.contains(&entry.path)
        {
            extent += visible_folder_extent(children, selection, limit - extent, window);
        }
    }
    extent.min(limit)
}

pub(super) fn collect_expanded_folders(
    entries: &[ProjectEntry],
    expanded: &mut HashSet<ProjectFilePath>,
) {
    for entry in entries {
        if let Some(children) = &entry.children {
            expanded.insert(entry.path.clone());
            collect_expanded_folders(children, expanded);
        }
    }
}

pub(super) fn preferred_source<'a>(
    entries: &'a [ProjectEntry],
    preferred: &ProjectFilePath,
) -> Option<&'a ProjectFilePath> {
    let mut first = None;
    for entry in entries {
        let file = if let Some(children) = &entry.children {
            preferred_source(children, preferred)
        } else {
            Some(&entry.path)
        };
        if file == Some(preferred) {
            return file;
        }
        first = first.or(file);
    }
    first
}
