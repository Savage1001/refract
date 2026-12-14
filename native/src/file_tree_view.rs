use super::sidebar_disclosure::FolderFocus;
use super::*;
use gpui::{
    App, Bounds, Context, Div, FocusHandle, ListAlignment, ListOffset, ListState, Pixels, Point,
    Render, RenderImage, SharedString, Stateful, Subscription, WeakEntity, Window, canvas, div,
    img, list, px, rgb, svg,
};
use refract_native::file_preview::ThumbnailStamp;
use refract_native::{partition_supported_project_drop_files, upload_project_files};
use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    path::Path,
    sync::Arc,
    time::Instant,
};

/// A snapshot of the file-tree list's scroll geometry, taken from the
/// pane's `ListState`. Replaces the old shared `ScrollHandle` (which
/// lived on the outline pane): drag hit-testing, folder-disclosure
/// extents, and the outline resize all read geometry through here.
#[derive(Clone, Copy, Default)]
pub(super) struct FileTreeScroll {
    pub(super) bounds: Bounds<Pixels>,
    pub(super) offset: Point<Pixels>,
    pub(super) max_offset: Point<Pixels>,
}

impl Library {
    pub(super) fn file_tree_scroll(&self, cx: &App) -> FileTreeScroll {
        self.selection
            .as_ref()
            .map_or_else(FileTreeScroll::default, |selection| {
                selection.file_tree.read(cx).scroll_snapshot()
            })
    }
}

/// External (OS) files currently dragging over the Project Files
/// sidebar: whether the drop would copy at least one file into the
/// project root, and the label to render. `started` drives the
/// overlay fade-in over `workspace_motion::LAYOUT_DURATION`.
#[derive(Clone)]
pub(super) struct ProjectDropPreview {
    paths: Vec<PathBuf>,
    valid: bool,
    label: SharedString,
    pub(super) started: Instant,
}

/// Why one rejected dropped file cannot enter Project Files, in a
/// single line for the bottom-right toast. Causes are checked in
/// `is_supported_project_drop_file` order (folder, name, extension,
/// link/readability) so the message names the actual failure instead
/// of blaming the file type for every rejection.
fn project_drop_rejection_message(path: &Path) -> String {
    let name = crate::external_drop::dropped_file_name(path);
    let is_app_bundle = path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("app"));
    if path.is_dir() && !is_app_bundle {
        return format!(
            "Cannot add “{name}” to Project Files: folders can’t be dropped. \
             Use Add to project to upload a folder."
        );
    }
    let valid_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| ProjectFilePath::validate_component(name).is_ok());
    if !valid_name {
        return format!("Cannot add “{name}” to Project Files: file name is not allowed.");
    }
    if refract_native::supported_project_drop_extension(path).is_none() {
        return match path.extension().and_then(|extension| extension.to_str()) {
            Some(extension) => format!(
                "Cannot add “{name}” to Project Files: unsupported file type (.{extension})."
            ),
            None => format!(
                "Cannot add “{name}” to Project Files: unsupported file type (no extension)."
            ),
        };
    }
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            format!("Cannot add “{name}” to Project Files: symbolic links can’t be dropped.")
        }
        Ok(_) => format!("Cannot add “{name}” to Project Files: unsupported file type."),
        Err(_) => format!("Cannot add “{name}” to Project Files: the file could not be read."),
    }
}

impl Library {
    /// Track an external (OS) file drag moving over the sidebar.
    /// Project-file drops land in the project root; on the Chats tab
    /// the overlay says to switch to Files instead of accepting.
    pub(super) fn update_project_external_drop(
        &mut self,
        event: &DragMoveEvent<ExternalPaths>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A modal on top of the sidebar owns the drop surface; GPUI
        // still dispatches drag moves by bounds underneath it.
        if window.has_active_dialog(cx) {
            if self.project_external_drop.take().is_some() {
                cx.notify();
            }
            return;
        }
        if !event.bounds.contains(&event.event.position) {
            if self.project_external_drop.take().is_some() {
                cx.notify();
            }
            return;
        }
        let paths = event.drag(cx).paths().to_vec();
        if self
            .project_external_drop
            .as_ref()
            .is_some_and(|preview| preview.paths == paths)
        {
            // Same drag paths: keep the original fade-in start. The
            // Library render requests animation frames until the
            // fade settles, so no further moves are needed.
            return;
        }
        let Some(selection) = &self.selection else {
            return;
        };
        let preview = if selection.conversation.read(cx).sidebar_open {
            ProjectDropPreview {
                paths,
                valid: false,
                label: "Switch to Files to drop project files".into(),
                started: cx.background_executor().now(),
            }
        } else {
            let (valid, _) = partition_supported_project_drop_files(&paths);
            let all_folders = !paths.is_empty()
                && paths.iter().all(|path| {
                    path.is_dir()
                        && !path
                            .extension()
                            .and_then(|extension| extension.to_str())
                            .is_some_and(|extension| extension.eq_ignore_ascii_case("app"))
                });
            let label = if valid.is_empty() && all_folders {
                "Folders can’t be dropped here".into()
            } else if valid.is_empty() {
                "File type not allowed".into()
            } else if valid.len() > 1 {
                format!("Drop {} files into Project Files", valid.len())
            } else {
                "Drop into Project Files".into()
            };
            ProjectDropPreview {
                valid: !valid.is_empty(),
                label: label.into(),
                paths,
                started: cx.background_executor().now(),
            }
        };
        self.project_external_drop = Some(preview);
        cx.notify();
    }

    /// Copy files dropped from the OS onto the sidebar into the
    /// project root, mirroring the Upload-file dialog's async path
    /// (`prepare_entry_write` gate, background copy, tree refresh).
    /// Unsupported files never reach `upload_project_files` and are
    /// reported as toasts instead.
    pub(super) fn drop_files_into_project(
        &mut self,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.project_external_drop = None;
        if paths.is_empty() || window.has_active_dialog(cx) {
            return;
        }
        let Some((chats_open, project, project_id)) = self.selection.as_ref().map(|selection| {
            (
                selection.conversation.read(cx).sidebar_open,
                selection.project.clone(),
                selection.project.id.clone(),
            )
        }) else {
            return;
        };
        if chats_open {
            self.show_toast("Switch to Files to drop project files.", true, window, cx);
            return;
        }
        let (valid, rejected) = partition_supported_project_drop_files(&paths);
        if valid.is_empty() {
            let message = if rejected.len() > 1 {
                crate::external_drop::rejected_all_message("add", " to Project Files", &rejected)
            } else {
                let first = rejected.first().unwrap_or(&paths[0]);
                project_drop_rejection_message(first)
            };
            self.show_toast(message, true, window, cx);
            return;
        }
        if self.busy(WriteLane::ENTRY_READY) || self.has_pending_navigation() {
            self.show_toast(
                "Couldn’t upload files. Wait for the current project operation to finish.",
                true,
                window,
                cx,
            );
            return;
        }
        if !rejected.is_empty() {
            self.show_toast(
                crate::external_drop::skipped_unsupported_message(&rejected),
                true,
                window,
                cx,
            );
        }
        let projects = self.projects_dir.clone();
        let sequence = self.project_open_sequence;
        let executor = cx.background_executor().clone();
        self.entry_write_task = Some(cx.spawn_in(window, async move |library, cx| {
            let Ok(build_finished) = library.update(cx, |library, _| library.prepare_entry_write())
            else {
                return;
            };
            build_finished.await;
            let (error, tree) = executor
                .spawn(async move {
                    let error = upload_project_files(&projects, &project, "", &valid)
                        .err()
                        .map(|error| error.to_string());
                    (error, Some(project_tree(&projects, &project)))
                })
                .await;
            let _ = library.update_in(cx, |library, window, cx| {
                library.entry_write_task = None;
                if library.project_open_sequence == sequence
                    && let Some(selection) = &mut library.selection
                    && selection.project.id == project_id
                {
                    if let Some(tree) = tree {
                        library.tree_task = None;
                        selection.set_tree(tree, cx);
                        selection.build.invalidate(cx);
                    }
                    if let Some(error) = error {
                        library.show_toast(
                            format!("Couldn’t upload files. {error}"),
                            true,
                            window,
                            cx,
                        );
                    }
                }
                library.refresh_file_thumbnails(window, cx);
                library.resume_after_write(window, cx);
            });
        }));
        cx.notify();
    }

    /// The sidebar drag-over overlay: a tinted inset frame in the
    /// accent (copyable) or error (rejected) rim with a centered
    /// icon and label.
    pub(super) fn project_external_drop_overlay(
        &self,
        palette: Palette,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let preview = self.project_external_drop.as_ref()?;
        // The workspace render only has shared window access here, so
        // the fade frames are requested by the Library render (which
        // owns the mutable window) until the fade settles.
        let opacity = if cx.reduce_motion() {
            1.
        } else {
            crate::workspace_motion::layout_progress(
                preview.started,
                cx.background_executor().now(),
            )
            .unwrap_or(1.)
        };
        let rim = if preview.valid {
            palette.accent
        } else {
            palette.error
        };
        let tint = if preview.valid {
            rgb(palette.sidebar).opacity(0.75)
        } else {
            rgb(palette.error_surface).opacity(0.88)
        };
        Some(
            div()
                .id("project-drop-overlay")
                .debug_selector(|| "project-drop-overlay".into())
                .absolute()
                .inset_0()
                .p(px(8.))
                .opacity(opacity)
                .child(
                    div()
                        .w_full()
                        .h_full()
                        .rounded(px(8.))
                        .border(px(1.5))
                        .border_color(rgb(rim))
                        .bg(tint)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .items_center()
                                .gap(px(8.))
                                .px(px(12.))
                                .child(
                                    svg()
                                        .path(if preview.valid {
                                            "refract/folder-plus.svg"
                                        } else {
                                            "refract/alert.svg"
                                        })
                                        .size(px(20.))
                                        .text_color(rgb(rim)),
                                )
                                .child(
                                    div()
                                        .debug_selector(|| "project-drop-label".into())
                                        .text_size(px(12.))
                                        .text_color(rgb(palette.text))
                                        .text_center()
                                        .child(preview.label.clone()),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }
}

/// Order-independent fingerprint of the expanded-folder set, computed
/// from the set itself so every mutation site (toggle, create, move,
/// trash, restore) is picked up without threading a revision through
/// each of them. Hashing the folder paths is far cheaper than
/// rebuilding rows for every unrelated Library render.
pub(super) fn expanded_folders_fingerprint(expanded: &HashSet<ProjectFilePath>) -> u64 {
    let (mut xor, mut sum) = (0u64, 0u64);
    for path in expanded {
        let mut hasher = DefaultHasher::new();
        path.as_str().hash(&mut hasher);
        let value = hasher.finish();
        xor ^= value;
        sum = sum.wrapping_add(value);
    }
    xor ^ sum.rotate_left(32) ^ (expanded.len() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

/// One row of the cached flattened file tree: everything the row
/// renderer needs, extracted from the tree entry at flatten time.
/// The whole visible tree is flattened into these only when the tree
/// or the expanded set changes (see `RowsKey`).
#[derive(Clone)]
pub(super) struct VisibleTreeRow {
    pub(super) path: ProjectFilePath,
    pub(super) name: SharedString,
    pub(super) depth: usize,
    pub(super) is_folder: bool,
    pub(super) expanded: bool,
    /// False for rows inside a collapsing folder's subtree, which the
    /// old recursive renderer built without interactive handlers.
    pub(super) live: bool,
    /// Pre-formatted `tree/<path>` element/debug id.
    pub(super) id: SharedString,
    /// Pre-formatted `entry/<path>` wrapper id.
    pub(super) node_id: SharedString,
    /// Full row height (folder / thumbnail / regular).
    pub(super) height: Pixels,
    /// Set only on the partially revealed row at a folder-disclosure
    /// clip boundary; the wrapper clips the row to this height.
    pub(super) clip_height: Option<Pixels>,
    pub(super) thumbnail: Option<Arc<RenderImage>>,
    pub(super) thumbnail_stamp: Option<ThumbnailStamp>,
    /// Disclosure focus for live folder rows (trigger + children).
    pub(super) focus: Option<FolderFocus>,
    /// Stable focus handle for live file rows, registered with the
    /// list so a focused row scrolled out of view keeps its focus.
    pub(super) row_focus: Option<FocusHandle>,
    /// Stable focus handle for the row's actions button. Stored per
    /// row so collapse can tell whether focus is inside the folder's
    /// subtree (see `folder_contains_focused`); the old nested
    /// renderer got that from the folder's tracked children handle,
    /// which cannot span flat list siblings.
    pub(super) actions_focus: Option<FocusHandle>,
    focus_scope: Option<FocusHandle>,
}

/// What the flattened rows depend on. A disclosure frame's target is
/// part of the key (a collapsing folder's children stay listed while
/// it collapses); the frame's height only moves the clip boundary,
/// which is applied to the existing rows in place.
#[derive(PartialEq)]
struct RowsKey {
    tree_revision: u64,
    expanded_fingerprint: u64,
    disclosure_target: Option<SharedString>,
}

/// Per-row animation state sampled from the Library at pane render
/// time (drag highlight/offsets, landing reveal, reorder offset).
struct RowAnimation {
    highlight: Option<f32>,
    source_opacity: Option<f32>,
    landing_opacity: Option<f32>,
    offset: Option<Pixels>,
    child_names: Rc<[String]>,
}

/// Everything a list row needs that is not in the row itself,
/// snapshotted from the owner Library once per pane render.
struct RowEnv {
    palette: Palette,
    owner: WeakEntity<Library>,
    active_file: Option<ProjectFilePath>,
    project_id: String,
    project_directory: PathBuf,
    drag_active: bool,
    drag_rows: Rc<RefCell<HashMap<ProjectFilePath, file_move_view::EntryDropRow>>>,
    drag_scheduled: Rc<Cell<bool>>,
    snapshot_pending: bool,
    root_names: Rc<[String]>,
    disclosure: Option<Rc<DisclosureFrame>>,
    entry_action_focus: Option<(ProjectFilePath, FocusHandle)>,
}

pub(super) struct FileTreePane {
    /// The Library that owns this pane through `Selection`. Read for
    /// tree/selection state during render and bridged to for discrete
    /// actions (open file, folder toggle, entry menu, drag/drop);
    /// list scrolling notifies only this entity.
    owner: Option<WeakEntity<Library>>,
    list_state: ListState,
    pub(super) rows: Rc<Vec<VisibleTreeRow>>,
    rows_key: Option<RowsKey>,
    disclosure_height: Option<Pixels>,
    thumbnail_revision: u64,
    /// Stable focus handles for live file rows, kept across reflattens
    /// so a focused row does not lose its handle identity.
    row_focus: RefCell<HashMap<ProjectFilePath, FocusHandle>>,
    /// Stable focus handles for live rows' actions buttons, kept
    /// across reflattens for the same reason.
    actions_focus: RefCell<HashMap<ProjectFilePath, (FocusHandle, FocusHandle)>>,
    /// Disclosure motion frame, set by the parent Library render
    /// (which owns the sidebar disclosure timeline) each frame.
    pub(super) motion: RefCell<Option<Rc<DisclosureFrame>>>,
    /// Selection state as of this pane's last render, compared by
    /// the parent render (`needs_sync`) to bust the cache. The
    /// parent must compare against these pane-owned values, not
    /// its own mirrors: a notify issued during a Library render
    /// can miss that frame's pane prepaint, and only a comparison
    /// against state the pane has actually consumed retries on
    /// the next render instead of losing the update forever.
    synced_active_file: RefCell<Option<ProjectFilePath>>,
    synced_drag_active: Cell<bool>,
    synced_landing_active: Cell<bool>,
    synced_reorder_active: Cell<bool>,
    synced_entry_action_focus: RefCell<Option<(ProjectFilePath, FocusHandle)>>,
    /// Background drop-row height as of the last render, for
    /// remeasuring it when the viewport (or row heights) change
    /// the fill height.
    last_background_height: Cell<Option<Pixels>>,
    /// Viewport size as of the parent's last render (background
    /// item height input; a resize also changes the cached
    /// element's bounds, which busts it on its own).
    pub(super) prop_viewport: Cell<(f32, f32)>,
    /// Renders of this pane; lets tests prove pane-local notifications.
    pub(super) render_count: usize,
    /// Global theme changes bust the cached subtree (palette colors
    /// are read at render time and are not part of the cache key).
    _theme_subscription: Option<Subscription>,
}

impl FileTreePane {
    pub(super) fn new(owner: WeakEntity<Library>, cx: &mut Context<Self>) -> Self {
        let theme_subscription =
            cx.observe_global::<gpui_component::Theme>(|_view, cx| cx.notify());
        let list_state = ListState::new(0, ListAlignment::Top, px(200.));
        // Scrolling rearms drag row measurement and settles any folder
        // disclosure, exactly as the old scroll div's on_scroll did.
        // The handler bridges straight to the Library (no pane update
        // in between, so the Library can safely read this pane's
        // scroll snapshot while handling it).
        let scroll_owner = owner.clone();
        list_state.set_scroll_handler(move |_, window, app| {
            let _ = scroll_owner.update(app, |library, cx| {
                if library.settle_sidebar_disclosure(cx) {
                    cx.notify();
                }
                library.handle_file_tree_scrolled(window, cx);
            });
        });
        Self {
            owner: Some(owner),
            list_state,
            rows: Rc::new(Vec::new()),
            rows_key: None,
            disclosure_height: None,
            thumbnail_revision: 0,
            row_focus: RefCell::default(),
            actions_focus: RefCell::default(),
            motion: RefCell::default(),
            synced_active_file: RefCell::default(),
            synced_drag_active: Cell::new(false),
            synced_landing_active: Cell::new(false),
            synced_reorder_active: Cell::new(false),
            synced_entry_action_focus: RefCell::default(),
            last_background_height: Cell::new(None),
            prop_viewport: Cell::new((0., 0.)),
            render_count: 0,
            _theme_subscription: Some(theme_subscription),
        }
    }

    /// Whether selection state has moved past what this pane last
    /// rendered. The parent calls this every Library render and
    /// notifies the pane when it returns true; because the
    /// comparison is against state only updated by an actual pane
    /// render, a notify lost to that frame's cache reuse is
    /// retried on the next render rather than dropped.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn needs_sync(
        &self,
        tree_revision: u64,
        expanded_fp: u64,
        thumbnail_revision: u64,
        disclosure_target: Option<&SharedString>,
        disclosure_height: Option<Pixels>,
        active_file: Option<&ProjectFilePath>,
        drag_active: bool,
        landing_active: bool,
        reorder_active: bool,
        entry_action_focus: Option<&(ProjectFilePath, FocusHandle)>,
    ) -> bool {
        self.synced_drag_active.get() != drag_active
            || self.synced_landing_active.get() != landing_active
            || self.synced_reorder_active.get() != reorder_active
            || !same_entry_action_focus(
                &self.synced_entry_action_focus.borrow(),
                entry_action_focus,
            )
            || self.synced_active_file.borrow().as_ref() != active_file
            || self.thumbnail_revision != thumbnail_revision
            || self.disclosure_height != disclosure_height
            || match &self.rows_key {
                None => true,
                Some(key) => {
                    key.tree_revision != tree_revision
                        || key.expanded_fingerprint != expanded_fp
                        || key.disclosure_target.as_ref() != disclosure_target
                }
            }
    }

    pub(super) fn scroll_snapshot(&self) -> FileTreeScroll {
        FileTreeScroll {
            bounds: self.list_state.viewport_bounds(),
            offset: self.list_state.scroll_px_offset_for_scrollbar(),
            max_offset: self.list_state.max_offset_for_scrollbar(),
        }
    }

    pub(super) fn reveal_row(&mut self, path: &ProjectFilePath, cx: &mut Context<Self>) {
        self.sync_rows(cx);
        if let Some(index) = self.rows.iter().position(|row| row.path == *path) {
            self.list_state.scroll_to_reveal_item(index);
            cx.notify();
        }
    }

    /// Capture the scroll anchor (as a row path, so it survives the
    /// index shifts a re-list produces) plus the old rows to walk
    /// back from when the anchored row itself disappears.
    fn capture_anchor(&self) -> (Rc<Vec<VisibleTreeRow>>, usize, Pixels) {
        let top = self.list_state.logical_scroll_top();
        (self.rows.clone(), top.item_ix, top.offset_in_item)
    }

    fn restore_anchor(&self, old: &Rc<Vec<VisibleTreeRow>>, item_ix: usize, offset: Pixels) {
        if self.rows.is_empty() {
            return;
        }
        let mut restored: Option<(usize, Pixels)> = None;
        if let Some(row) = old.get(item_ix) {
            if let Some(index) = self
                .rows
                .iter()
                .position(|candidate| candidate.path == row.path)
            {
                restored = Some((index, offset));
            } else {
                for candidate in old[..item_ix].iter().rev() {
                    if let Some(index) = self.rows.iter().position(|row| row.path == candidate.path)
                    {
                        restored = Some((index, px(0.)));
                        break;
                    }
                }
            }
        }
        let (item_ix, offset) = restored.unwrap_or((0, px(0.)));
        self.list_state.scroll_to(ListOffset {
            item_ix,
            offset_in_item: offset,
        });
    }

    fn splice_rows(&mut self, tree_ok: bool) {
        let old_count = self.list_state.item_count();
        let mut focus_handles: Vec<Option<FocusHandle>> = self
            .rows
            .iter()
            .map(|row| row.focus_scope.clone())
            .collect();
        if tree_ok {
            focus_handles.push(None);
        }
        self.list_state
            .splice_focusable(0..old_count, focus_handles);
        // Seed uniform height hints so the scrollbar thumb is sized
        // from the first frame; rendered rows replace their hint.
        let _ = self.list_state.clone().with_uniform_item_height(px(35.5));
    }

    /// Recompute the flattened rows when the tree, expanded set, or
    /// disclosure frame changed; refresh thumbnails in place when
    /// only a thumbnail revision bumped (no reflatten).
    fn sync_rows(&mut self, cx: &mut Context<Self>) {
        let Some(owner) = self.owner.clone() else {
            return;
        };
        let frame = self.motion.borrow().clone();
        let meta = owner
            .read_with(cx, |library, _| {
                let selection = library.selection.as_ref()?;
                Some((
                    selection.tree_revision,
                    expanded_folders_fingerprint(&selection.expanded_folders),
                    selection.file_thumbnails.revision(),
                    matches!(selection.tree, Some(Ok(_))),
                ))
            })
            .ok()
            .flatten();
        let Some((tree_revision, expanded_fp, thumbnail_revision, tree_ok)) = meta else {
            if self.rows_key.is_some() {
                let (old_rows, item_ix, offset) = self.capture_anchor();
                self.rows = Rc::new(Vec::new());
                self.rows_key = None;
                self.disclosure_height = None;
                self.splice_rows(false);
                self.restore_anchor(&old_rows, item_ix, offset);
            }
            return;
        };
        let disclosure_target = frame.as_ref().and_then(|frame| match &frame.target {
            DisclosureTarget::Folder(path) => Some(path.clone()),
            DisclosureTarget::Outline => None,
        });
        let disclosure_height = disclosure_target
            .as_ref()
            .map(|_| frame.as_ref().expect("folder frame").height);
        let key = RowsKey {
            tree_revision,
            expanded_fingerprint: expanded_fp,
            disclosure_target: disclosure_target.clone(),
        };
        if self.rows_key.as_ref() != Some(&key) {
            let mut row_focus = self.row_focus.borrow_mut();
            let mut actions_focus = self.actions_focus.borrow_mut();
            let frame_ref = frame.as_deref();
            let flattened = owner
                .read_with(cx, |library, cx| {
                    let mut rows = Vec::new();
                    if let Some(selection) = library.selection.as_ref()
                        && let Some(Ok(entries)) = &selection.tree
                    {
                        flatten_into(
                            entries,
                            0,
                            true,
                            selection,
                            frame_ref,
                            &mut row_focus,
                            &mut actions_focus,
                            cx,
                            &mut rows,
                        );
                    }
                    rows
                })
                .unwrap_or_default();
            drop(row_focus);
            drop(actions_focus);
            let mut rows = flattened;
            apply_disclosure_clip(&mut rows, frame.as_deref());
            let (old_rows, item_ix, offset) = self.capture_anchor();
            self.rows = Rc::new(rows);
            self.rows_key = Some(key);
            self.disclosure_height = disclosure_height;
            self.splice_rows(tree_ok);
            self.restore_anchor(&old_rows, item_ix, offset);
            self.thumbnail_revision = thumbnail_revision;
            return;
        }
        if self.disclosure_height != disclosure_height
            && let Some(target) = &disclosure_target
            && let Ok(target_path) = ProjectFilePath::new(target.as_ref())
        {
            // Only the disclosure clip boundary moved: re-clip the
            // existing rows in place instead of reflattening.
            self.disclosure_height = disclosure_height;
            let rows = Rc::make_mut(&mut self.rows);
            let range = reset_disclosure_clips(rows, &target_path);
            apply_disclosure_clip(rows, frame.as_deref());
            if let Some((start, end)) = range {
                self.list_state.remeasure_items(start..end + 1);
            }
        }
        if thumbnail_revision != self.thumbnail_revision {
            self.thumbnail_revision = thumbnail_revision;
            if !tree_ok || self.rows.is_empty() {
                return;
            }
            let thumbnails = owner
                .read_with(cx, |library, _| {
                    let Some(selection) = library.selection.as_ref() else {
                        return Vec::new();
                    };
                    self.rows
                        .iter()
                        .map(|row| {
                            selection
                                .file_thumbnails
                                .get_by_stamp(&row.path, row.thumbnail_stamp)
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            if thumbnails.len() != self.rows.len() {
                return;
            }
            let rows = Rc::make_mut(&mut self.rows);
            let mut changed: Option<(usize, usize)> = None;
            for (index, thumbnail) in thumbnails.into_iter().enumerate() {
                let row = &mut rows[index];
                let height = file_tree_row_height(row.is_folder, thumbnail.is_some());
                if !same_thumbnail(&row.thumbnail, &thumbnail) || row.height != height {
                    row.thumbnail = thumbnail;
                    row.height = height;
                    row.clip_height = None;
                    match &mut changed {
                        Some((start, end)) => {
                            *start = (*start).min(index);
                            *end = (*end).max(index);
                        }
                        None => changed = Some((index, index)),
                    }
                }
            }
            if let Some((start, end)) = changed {
                let clip_range = match &disclosure_target {
                    Some(target) => match ProjectFilePath::new(target.as_ref()) {
                        Ok(target_path) => reset_disclosure_clips(rows, &target_path),
                        Err(_) => None,
                    },
                    None => None,
                };
                apply_disclosure_clip(rows, frame.as_deref());
                // A thumbnail height change can move the disclosure
                // clip boundary for rows outside the changed range;
                // remeasure the union so their heights refresh too.
                let (start, end) = match clip_range {
                    Some((clip_start, clip_end)) => (start.min(clip_start), end.max(clip_end)),
                    None => (start, end),
                };
                self.list_state.remeasure_items(start..end + 1);
            }
        }
    }
}

/// FocusHandle has no identity equality outside GPUI, so compare
/// the Debug form of its id alongside the path.
fn same_entry_action_focus(
    a: &Option<(ProjectFilePath, FocusHandle)>,
    b: Option<&(ProjectFilePath, FocusHandle)>,
) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some((path_a, handle_a)), Some((path_b, handle_b))) => {
            path_a == path_b && format!("{handle_a:?}") == format!("{handle_b:?}")
        }
        _ => false,
    }
}

fn same_thumbnail(a: &Option<Arc<RenderImage>>, b: &Option<Arc<RenderImage>>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => Arc::ptr_eq(a, b) || a.id == b.id,
        _ => false,
    }
}

/// Depth-first flatten of the visible tree. A folder's children are
/// included when it is expanded, or while its own disclosure frame
/// is animating (collapsing children stay listed, non-live, until
/// the frame settles). `live` is true only when every ancestor
/// folder is expanded.
#[allow(clippy::too_many_arguments)]
fn flatten_into(
    entries: &[ProjectEntry],
    depth: usize,
    live: bool,
    selection: &Selection,
    frame: Option<&DisclosureFrame>,
    row_focus: &mut HashMap<ProjectFilePath, FocusHandle>,
    actions_focus: &mut HashMap<ProjectFilePath, (FocusHandle, FocusHandle)>,
    cx: &App,
    out: &mut Vec<VisibleTreeRow>,
) {
    let disclosed = |path: &ProjectFilePath| {
        frame.is_some_and(|frame| match &frame.target {
            DisclosureTarget::Folder(target) => target.as_ref() == path.as_str(),
            DisclosureTarget::Outline => false,
        })
    };
    for entry in entries {
        let is_folder = entry.children.is_some();
        let expanded = selection.expanded_folders.contains(&entry.path);
        let path = SharedString::from(entry.path.as_str());
        let thumbnail = selection.file_thumbnails.get(entry).cloned();
        let focus =
            (is_folder && live).then(|| selection.sidebar_disclosure.folder_focus(&path, cx));
        let file_focus = (!is_folder && live).then(|| {
            row_focus
                .entry(entry.path.clone())
                .or_insert_with(|| cx.focus_handle().tab_stop(true).tab_index(1))
                .clone()
        });
        let (row_actions_focus, focus_scope) = if live {
            let (actions, scope) = actions_focus.entry(entry.path.clone()).or_insert_with(|| {
                (
                    cx.focus_handle()
                        .tab_stop(true)
                        .tab_index(if is_folder { 2 } else { 1 }),
                    cx.focus_handle(),
                )
            });
            (Some(actions.clone()), Some(scope.clone()))
        } else {
            (None, None)
        };
        out.push(VisibleTreeRow {
            path: entry.path.clone(),
            name: SharedString::from(entry.name.clone()),
            depth,
            is_folder,
            expanded,
            live,
            id: SharedString::from(format!("tree/{}", entry.path)),
            node_id: SharedString::from(format!("entry/{}", entry.path)),
            height: file_tree_row_height(is_folder, thumbnail.is_some()),
            clip_height: None,
            thumbnail,
            thumbnail_stamp: entry.thumbnail_stamp,
            focus,
            row_focus: file_focus,
            actions_focus: row_actions_focus,
            focus_scope,
        });
        if let Some(children) = &entry.children
            && (expanded || disclosed(&entry.path))
        {
            let children_live = live && expanded;
            flatten_into(
                children,
                depth + 1,
                children_live,
                selection,
                frame,
                row_focus,
                actions_focus,
                cx,
                out,
            );
        }
    }
}

/// Clear clip heights on `target`'s descendant rows, returning
/// their index range for list remeasurement.
fn reset_disclosure_clips(
    rows: &mut [VisibleTreeRow],
    target: &ProjectFilePath,
) -> Option<(usize, usize)> {
    let mut range: Option<(usize, usize)> = None;
    for (index, row) in rows.iter_mut().enumerate() {
        let descendant = row
            .path
            .strip_prefix(target)
            .is_some_and(|rest| !rest.is_root());
        if descendant {
            row.clip_height = None;
            match &mut range {
                Some((_, end)) => *end = index,
                None => range = Some((index, index)),
            }
        }
    }
    range
}

/// Clip the disclosed folder's descendant rows to the frame height:
/// full rows while the budget lasts, one partially clipped row at
/// the boundary, and zero-height rows past it. Rows past the
/// boundary stay in the list (zero-height) exactly as the old
/// renderer kept them inside its overflow-hidden container, so
/// they remain painted and tabbable while the folder opens.
/// Following rows keep their positions because the kept heights
/// sum to the frame height.
fn apply_disclosure_clip(rows: &mut [VisibleTreeRow], frame: Option<&DisclosureFrame>) {
    let Some(frame) = frame else { return };
    let DisclosureTarget::Folder(target) = &frame.target else {
        return;
    };
    let Ok(target_path) = ProjectFilePath::new(target.as_ref()) else {
        return;
    };
    let Some(start) = rows.iter().position(|row| row.path == target_path) else {
        return;
    };
    let mut budget = frame.height;
    for row in rows.iter_mut().skip(start + 1) {
        let descendant = row
            .path
            .strip_prefix(&target_path)
            .is_some_and(|rest| !rest.is_root());
        if !descendant {
            break;
        }
        if budget <= px(0.) {
            row.clip_height = Some(px(0.));
        } else if row.height <= budget {
            budget -= row.height;
        } else {
            row.clip_height = Some(budget);
            budget = px(0.);
        }
    }
}

/// Whether keyboard focus is on a row inside `path`'s subtree.
///
/// The nested renderer answered this with the folder's tracked
/// children focus handle, but one handle tracked on many flat list
/// siblings cannot represent containment (GPUI keeps only the last
/// element's dispatch node per handle). Checking the descendant
/// rows' own stable handles (row, folder trigger, actions button)
/// is the flat equivalent.
pub(super) fn folder_contains_focused(
    selection: &Selection,
    path: &str,
    window: &Window,
    cx: &App,
) -> bool {
    let Ok(folder) = ProjectFilePath::new(path) else {
        return false;
    };
    selection
        .entry_action_focus
        .as_ref()
        .is_some_and(|(action_path, handle)| {
            action_path
                .strip_prefix(&folder)
                .is_some_and(|rest| !rest.is_root())
                && handle.is_focused(window)
        })
        || selection
            .file_tree
            .read(cx)
            .rows
            .iter()
            .filter(|row| {
                row.path
                    .strip_prefix(&folder)
                    .is_some_and(|rest| !rest.is_root())
            })
            .any(|row| {
                row.row_focus
                    .as_ref()
                    .is_some_and(|handle| handle.is_focused(window))
                    || row
                        .focus
                        .as_ref()
                        .is_some_and(|focus| focus.trigger.is_focused(window))
                    || row
                        .actions_focus
                        .as_ref()
                        .is_some_and(|handle| handle.is_focused(window))
            })
}

#[allow(clippy::too_many_arguments)]
fn measure_file_drop_row(
    row: Stateful<Div>,
    rows: Rc<RefCell<HashMap<ProjectFilePath, file_move_view::EntryDropRow>>>,
    scheduled: Rc<Cell<bool>>,
    snapshot_pending: bool,
    target: ProjectFilePath,
    folder_expanded: Option<bool>,
    child_names: Rc<[String]>,
    owner: WeakEntity<Library>,
) -> Stateful<Div> {
    row.relative().child(
        canvas(
            move |bounds, window, cx| {
                if !bounds.intersects(&window.content_mask().bounds) {
                    return;
                }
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

fn activate_row(
    owner: &WeakEntity<Library>,
    path: ProjectFilePath,
    is_folder: bool,
    row_bottom: Pixels,
    window: &mut Window,
    app: &mut App,
) {
    let _ = owner.update(app, |library, cx| {
        if is_folder {
            library.toggle_folder(path.as_str(), row_bottom, window, cx);
        } else {
            library.reveal_workspace_pane(Pane::Editor, window, cx);
            library.open_file(path, window, cx);
        }
    });
}

fn visible_tree_row(row: &VisibleTreeRow, anim: &RowAnimation, env: &RowEnv) -> AnyElement {
    let palette = env.palette;
    let active = env.active_file.as_deref() == Some(row.path.as_str());
    let inset = if row.is_folder { 4. } else { 10. } + 12. * row.depth as f32;
    let frame = env.disclosure.as_deref().filter(|frame| {
        matches!(&frame.target, DisclosureTarget::Folder(target) if target.as_ref() == row.path.as_str())
    });
    let palette_hover = palette;
    let row_id = row.id.to_string();
    let thumb_selector = format!("thumbnail/{}", row.path);
    let mut row_div = div()
        .id(row.id.clone())
        .debug_selector(move || row_id.clone())
        .w_full()
        .flex()
        .items_center()
        .relative()
        .overflow_hidden()
        .gap_2()
        .rounded(px(if row.is_folder { 5. } else { 6. }))
        .pl(px(inset))
        .pr(px(32.))
        .h(row.height)
        .text_size(px(13.))
        .line_height(px(19.5))
        .when(active, |this| {
            this.bg(rgb(palette.selection))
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
        .when(row.is_folder, |this| {
            this.text_color(rgb(palette.muted))
                .child(
                    sidebar_disclosure::disclosure_chevron(row.expanded, frame)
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
        .when_some(row.thumbnail.as_ref(), |this, image| {
            this.child(
                div()
                    .id("file-thumbnail")
                    .debug_selector(move || thumb_selector.clone())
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
        .when(!row.is_folder && row.thumbnail.is_none(), |this| {
            let extension: String = row
                .name
                .rsplit('.')
                .next()
                .unwrap_or("file")
                .chars()
                .take(4)
                .collect();
            this.child(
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
        .child(div().min_w(px(0.)).truncate().child(row.name.clone()));
    let nesting_selector = format!("file-tree-nesting/{}", row.path);
    row_div = row_div.when_some(anim.highlight, |this, opacity| {
        this.child(
            div()
                .id("file-tree-nesting")
                .debug_selector(move || nesting_selector.clone())
                .absolute()
                .inset_0()
                .rounded_md()
                .border_1()
                .border_color(rgb(palette.accent).opacity(opacity * 3.))
                .bg(rgb(palette.accent).opacity(opacity)),
        )
    });
    let row_element: AnyElement = if row.live {
        let row_bottom = Rc::new(Cell::<Pixels>::default());
        let is_folder = row.is_folder;
        let path = row.path.clone();
        let temp_entry = ProjectEntry {
            name: row.name.to_string(),
            path: row.path.clone(),
            children: is_folder.then(Vec::new),
            thumbnail_stamp: row.thumbnail_stamp,
        };
        let drag = FileTreeDrag {
            project: env.project_id.clone(),
            project_directory: env.project_directory.clone(),
            path: row.path.clone(),
            preview: Rc::new(project_drag::ProjectDrag::for_entry(
                &temp_entry,
                row.thumbnail.clone(),
                palette,
            )),
            is_folder,
        };
        let mut row_div = row_div;
        if env.drag_active {
            row_div = measure_file_drop_row(
                row_div,
                env.drag_rows.clone(),
                env.drag_scheduled.clone(),
                env.snapshot_pending,
                row.path.clone(),
                is_folder.then_some(row.expanded),
                anim.child_names.clone(),
                env.owner.clone(),
            );
        }
        let owner_drag = env.owner.clone();
        let canvas_bottom = row_bottom.clone();
        let owner_click = env.owner.clone();
        let click_path = path.clone();
        let click_bottom = row_bottom.clone();
        let owner_key = env.owner.clone();
        let key_path = path.clone();
        let key_bottom = row_bottom.clone();
        let row_name = row.name.clone();
        let expanded = row.expanded;
        let mut row_div = row_div
            .cursor(grab_cursor())
            .on_drag(drag, move |drag, offset, window, app| {
                let now = app.background_executor().now();
                let animate = !app.reduce_motion();
                let preview = app.new(|_| drag.preview.lift(offset, now, animate));
                let _ = owner_drag.update(app, |library, cx| {
                    library.begin_file_drag(drag, window, cx);
                });
                preview
            })
            .tab_index(1)
            .role(gpui::Role::Button)
            .hover(move |style| style.bg(rgb(palette_hover.hover)))
            .focus(move |style| style.text_color(rgb(palette_hover.focus)));
        if let Some(focus) = &row.focus {
            row_div = row_div
                .track_focus(&focus.trigger)
                .aria_label(row_name)
                .aria_expanded(expanded)
                .child(
                    canvas(
                        move |bounds, _, _| canvas_bottom.set(bounds.bottom()),
                        |_, (), _, _| {},
                    )
                    .absolute()
                    .inset_0(),
                );
        }
        if let Some(focus) = &row.row_focus {
            row_div = row_div.track_focus(focus);
        }
        let row_div = row_div
            .when(!is_folder, |row| row.aria_label(format!("Open {path}")))
            .on_click(move |_, window, app| {
                activate_row(
                    &owner_click,
                    click_path.clone(),
                    is_folder,
                    click_bottom.get(),
                    window,
                    app,
                );
            })
            .on_key_down(move |event: &gpui::KeyDownEvent, window, app| {
                if !event.keystroke.modifiers.modified()
                    && matches!(event.keystroke.key.as_str(), "enter" | "space")
                {
                    window.prevent_default();
                    activate_row(
                        &owner_key,
                        key_path.clone(),
                        is_folder,
                        key_bottom.get(),
                        window,
                        app,
                    );
                }
            });
        let actions_focus = env
            .entry_action_focus
            .as_ref()
            .filter(|(path, _)| *path == row.path)
            .map(|(_, focus)| focus)
            .or(row.actions_focus.as_ref());
        Library::entry_menu(
            row_div,
            row.path.clone(),
            is_folder,
            active,
            actions_focus,
            palette,
            &env.owner,
        )
        .into_any_element()
    } else {
        row_div.into_any_element()
    };
    let inner = row_element;
    let node = div()
        .id(row.node_id.clone())
        .w_full()
        .flex_none()
        .when(row.live, |this| {
            this.tab_index(1).tab_stop(false).tab_group()
        })
        .when_some(row.focus_scope.as_ref(), |this, scope| {
            this.track_focus(scope)
        })
        .when_some(anim.source_opacity, |this, opacity| this.opacity(opacity))
        .when_some(anim.landing_opacity, |this, opacity| this.opacity(opacity))
        .when_some(anim.offset, |this, offset| this.relative().top(offset))
        .child(inner);
    if let Some(clip) = row.clip_height {
        // The clip wrapper is the list item root; the node (with its
        // id) stays inside it, clipped to the disclosure boundary.
        return div()
            .w_full()
            .h(clip)
            .overflow_hidden()
            .child(node)
            .into_any_element();
    }
    node.into_any_element()
}

fn background_row(env: &RowEnv, height: Pixels) -> AnyElement {
    let background = div()
        .id("file-tree-background")
        .debug_selector(|| "file-tree-background".into())
        .role(gpui::Role::Group)
        .aria_label("File list background")
        .w_full()
        .flex_grow(1.)
        .flex_shrink_0()
        .min_h(px(48.))
        .h(height);
    if env.drag_active {
        measure_file_drop_row(
            background,
            env.drag_rows.clone(),
            env.drag_scheduled.clone(),
            env.snapshot_pending,
            ProjectFilePath::ROOT.clone(),
            Some(true),
            env.root_names.clone(),
            env.owner.clone(),
        )
        .into_any_element()
    } else {
        background.into_any_element()
    }
}

struct PaneSnapshot {
    tree_kind: u8,
    error: Option<String>,
    env: RowEnv,
    animations: Vec<RowAnimation>,
    gap: Option<(Bounds<Pixels>, bool, f32)>,
    landing_active: bool,
    reorder_active: bool,
}

impl Render for FileTreePane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_count += 1;
        self.sync_rows(cx);
        let palette_base = Palette::for_theme(cx);
        let palette = Palette {
            muted: palette_base.sidebar_muted,
            ..palette_base
        };
        let Some(owner) = self.owner.clone() else {
            return div().size_full().flex_1().min_h(px(0.));
        };
        let row_paths: Vec<ProjectFilePath> =
            self.rows.iter().map(|row| row.path.clone()).collect();
        let scroll = self.scroll_snapshot();
        let snapshot = owner
            .read_with(cx, |library, cx| {
                let selection = library.selection.as_ref()?;
                let now = cx.background_executor().now();
                let gap_scroll = FileTreeScroll {
                    bounds: scroll.bounds,
                    offset: scroll.offset,
                    max_offset: scroll.max_offset,
                };
                let animations = row_paths
                    .iter()
                    .map(|path| RowAnimation {
                        highlight: selection
                            .file_drag
                            .as_ref()
                            .and_then(|drag| drag.highlight_opacity(path, now)),
                        source_opacity: selection
                            .file_drag
                            .as_ref()
                            .filter(|drag| path.strip_prefix(&drag.source).is_some())
                            .map(|drag| drag.source_opacity(now)),
                        landing_opacity: selection
                            .entry_landing
                            .as_ref()
                            .filter(|(_, _, target)| path.strip_prefix(target).is_some())
                            .map(|(motion, _, _)| motion.reveal(now)),
                        offset: (selection.file_drag.is_some()
                            || selection.entry_reorder.is_some())
                        .then(|| {
                            let mut offset = px(0.);
                            let mut ancestor = path.clone();
                            while !ancestor.is_root() {
                                offset += selection
                                    .file_drag
                                    .as_ref()
                                    .and_then(|drag| drag.offset(&ancestor, now))
                                    .or_else(|| {
                                        selection
                                            .entry_reorder
                                            .as_ref()
                                            .and_then(|reorder| reorder.offset(&ancestor, now))
                                    })
                                    .unwrap_or_default();
                                ancestor = ancestor.parent().unwrap_or(ProjectFilePath::ROOT);
                            }
                            offset
                        })
                        .filter(|offset| *offset != px(0.)),
                        child_names: selection
                            .tree_child_names
                            .get(path)
                            .cloned()
                            .unwrap_or_default(),
                    })
                    .collect();
                let (tree_kind, error) = match &selection.tree {
                    None => (0, None),
                    Some(Err(error)) => (1, Some(error.to_string())),
                    Some(Ok(_)) => (2, None),
                };
                Some(PaneSnapshot {
                    tree_kind,
                    error,
                    env: RowEnv {
                        palette,
                        owner: owner.clone(),
                        active_file: selection.file.clone(),
                        project_id: selection.project.id.clone(),
                        project_directory: selection.project_directory.clone(),
                        drag_active: selection.file_drag.is_some(),
                        drag_rows: selection.file_drag_rows.clone(),
                        drag_scheduled: selection.file_drag_measure_scheduled.clone(),
                        snapshot_pending: selection
                            .file_drag
                            .as_ref()
                            .is_some_and(|drag| drag.snapshot_pending()),
                        root_names: selection.tree_root_names.clone(),
                        disclosure: self.motion.borrow().clone(),
                        entry_action_focus: selection.entry_action_focus.clone(),
                    },
                    animations,
                    gap: selection
                        .file_drag
                        .as_ref()
                        .and_then(|drag| drag.gap(&gap_scroll, now, window)),
                    landing_active: selection.entry_landing.is_some(),
                    reorder_active: selection.entry_reorder.is_some(),
                })
            })
            .ok()
            .flatten();
        let Some(snapshot) = snapshot else {
            return div().size_full().flex_1().min_h(px(0.));
        };
        self.synced_active_file
            .replace(snapshot.env.active_file.clone());
        self.synced_drag_active.set(snapshot.env.drag_active);
        self.synced_landing_active.set(snapshot.landing_active);
        self.synced_reorder_active.set(snapshot.reorder_active);
        self.synced_entry_action_focus
            .replace(snapshot.env.entry_action_focus.clone());
        if snapshot.env.drag_active {
            snapshot.env.drag_rows.borrow_mut().clear();
        }
        let tree_ok = snapshot.tree_kind == 2;
        let content: AnyElement = match snapshot.tree_kind {
            0 => div()
                .text_color(rgb(palette.muted))
                .child("Loading files…")
                .into_any_element(),
            1 => div()
                .child(format!(
                    "Couldn’t list project files: {}",
                    snapshot.error.as_deref().unwrap_or_default()
                ))
                .into_any_element(),
            _ => {
                let rows = self.rows.clone();
                let animations = Rc::new(snapshot.animations);
                let env = Rc::new(snapshot.env);
                let total_height = rows
                    .iter()
                    .map(|row| row.clip_height.unwrap_or(row.height))
                    .fold(px(0.), |sum, height| sum + height);
                let viewport_height = self.list_state.viewport_bounds().size.height;
                let background_height = if viewport_height > px(0.) {
                    (viewport_height - total_height).max(px(48.))
                } else {
                    px(48.)
                };
                if self.last_background_height.get() != Some(background_height) {
                    self.last_background_height.set(Some(background_height));
                    let background_index = rows.len();
                    self.list_state
                        .remeasure_items(background_index..background_index + 1);
                }
                list(self.list_state.clone(), move |index, _, _| {
                    if index < rows.len() {
                        visible_tree_row(&rows[index], &animations[index], &env)
                    } else {
                        background_row(&env, background_height)
                    }
                })
                .flex_1()
                .min_h(px(0.))
                .w_full()
                .into_any_element()
            }
        };
        let gap_outline = snapshot.gap.map(|(bounds, is_root, opacity)| {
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
                .left(bounds.left() - scroll.bounds.left())
                .top(bounds.top() - scroll.bounds.top())
                .w(bounds.size.width)
                .h(bounds.size.height)
                .rounded_md()
                .border_1()
                .border_color(rgb(palette.accent).opacity(0.7))
                .bg(rgb(palette.accent).opacity(0.09))
                .opacity(opacity)
        });
        let owner_drag_move = owner.clone();
        let owner_drop = owner.clone();
        let list_state_for_scrollbar = self.list_state.clone();
        div()
            .size_full()
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(48.))
            .pt(px(10.))
            .child(
                div()
                    .id("file-tree")
                    .relative()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_hidden()
                    .on_drag_move(
                        move |event: &gpui::DragMoveEvent<FileTreeDrag>, window, app| {
                            let drag = event.drag(app).clone();
                            let _ = owner_drag_move.update(app, |library, cx| {
                                library.preview_file_drop(&drag, window, cx);
                            });
                        },
                    )
                    .on_drop(move |drag: &FileTreeDrag, window, app| {
                        let _ = owner_drop.update(app, |library, cx| {
                            library.finish_file_drop(drag, window, cx);
                        });
                    })
                    .child(content)
                    .when(tree_ok, |tree| {
                        tree.child(
                            desktop_scrollbar(&list_state_for_scrollbar, palette)
                                .axis(gpui_component::scroll::ScrollbarAxis::Vertical),
                        )
                    })
                    .children(gap_outline),
            )
    }
}

impl Library {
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

#[cfg(all(test, feature = "ui-tests"))]
mod tests {
    use super::*;
    use crate::initialize_app;
    use gpui::{TestAppContext, size};
    use refract_native::create_project;
    use std::fs;

    /// The file tree is a cached pane entity: an unrelated Library
    /// update (a bare `cx.notify()` that changes no tree prop) must
    /// not re-render it, while a real tree change (toggling a folder)
    /// must.
    #[gpui::test]
    fn file_tree_pane_skips_unrelated_library_renders(cx: &mut TestAppContext) {
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        let root = projects.join(&project.id);
        fs::create_dir(root.join("sections")).unwrap();
        fs::write(root.join("sections/abstract.tex"), "An abstract").unwrap();
        cx.update(|app| {
            initialize_app(app);
            app.set_reduce_motion(true);
        });
        let (library, cx) = crate::test_support::mount_library(cx, projects);
        cx.simulate_resize(size(px(1440.), px(900.)));
        cx.update(|window, app| {
            library.update(app, |view, cx| view.open_project(project, window, cx));
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        let pane = cx.update(|_, app| {
            library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .file_tree
                .clone()
        });
        // The flattened rows are cached and depth-first.
        let row_paths = cx.update(|_, app| {
            pane.read(app)
                .rows
                .iter()
                .map(|row| row.path.to_string())
                .collect::<Vec<_>>()
        });
        assert_eq!(row_paths, ["sections", "sections/abstract.tex", "main.tex"]);
        // Settle transient motions and focus so the backend's
        // follow-up frame cannot mask a real re-render (mirrors
        // `pane_notifications_skip_sibling_renders`).
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(1));
        cx.update(|window, app| window.blur(app));
        cx.refresh().unwrap();
        cx.refresh().unwrap();
        let before = cx.update(|_, app| pane.read(app).render_count);
        cx.update(|_, app| {
            library.update(app, |_, cx| cx.notify());
        });
        cx.refresh().unwrap();
        let after = cx.update(|_, app| pane.read(app).render_count);
        assert!(
            after <= before + 1,
            "unrelated Library render must skip the file-tree pane \
             (modulo one backend follow-up frame): {before} -> {after}"
        );
        // A real tree change still re-renders it.
        let folder = cx.debug_bounds("tree/sections").unwrap().center();
        cx.simulate_click(folder, gpui::Modifiers::none());
        cx.refresh().unwrap();
        cx.refresh().unwrap();
        let after_toggle = cx.update(|_, app| pane.read(app).render_count);
        assert!(
            after_toggle > after,
            "toggling a folder must re-render the file-tree pane: {after} -> {after_toggle}"
        );
        let (expanded, row_paths) = cx.update(|_, app| {
            let library = library.read(app);
            let selection = library.selection.as_ref().unwrap();
            (
                selection.expanded_folders.contains("sections"),
                selection
                    .file_tree
                    .read(app)
                    .rows
                    .iter()
                    .map(|row| row.path.to_string())
                    .collect::<Vec<_>>(),
            )
        });
        assert!(!expanded, "clicking the folder must collapse it");
        assert_eq!(row_paths, ["sections", "main.tex"]);
        assert!(cx.debug_bounds("tree/sections/abstract.tex").is_none());
    }

    fn collect_tree_paths(entries: &[ProjectEntry], paths: &mut Vec<String>) {
        for entry in entries {
            paths.push(entry.path.to_string());
            if let Some(children) = &entry.children {
                collect_tree_paths(children, paths);
            }
        }
    }

    /// Drive the same Library handler the sidebar's
    /// `on_drop::<ExternalPaths>` listener calls; the simulated
    /// OS-drag test below covers the listener wiring itself.
    #[gpui::test]
    fn dropped_files_copy_into_project_files(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        let root = projects.join(&project.id);
        cx.update(|app| {
            initialize_app(app);
            app.set_reduce_motion(true);
        });
        let (library, cx) = crate::test_support::mount_library(cx, projects.clone());
        cx.simulate_resize(size(px(1440.), px(900.)));
        cx.update(|window, app| {
            library.update(app, |view, cx| view.open_project(project, window, cx));
        });
        cx.run_until_parked();
        cx.refresh().unwrap();

        let tex = profile.path().join("dropped.tex");
        fs::write(&tex, "Dropped notes").unwrap();
        let png = profile.path().join("dropped.png");
        fs::write(&png, [0, 255]).unwrap();
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.drop_files_into_project(vec![tex.clone(), png.clone()], window, cx)
            });
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        assert_eq!(
            fs::read_to_string(root.join("dropped.tex")).unwrap(),
            "Dropped notes"
        );
        assert_eq!(fs::read(root.join("dropped.png")).unwrap(), [0, 255]);
        let tree_paths = cx.update(|_, app| {
            let selection = library.read(app).selection.as_ref().unwrap();
            let mut paths = Vec::new();
            collect_tree_paths(
                selection.tree.as_ref().unwrap().as_ref().unwrap(),
                &mut paths,
            );
            paths
        });
        assert!(tree_paths.iter().any(|path| path == "dropped.tex"));
        assert!(tree_paths.iter().any(|path| path == "dropped.png"));
        cx.update(|_, app| {
            let library = library.read(app);
            assert!(library.toasts.is_empty());
            assert!(library.project_external_drop.is_none());
        });
    }

    #[gpui::test]
    fn simulated_os_drag_shows_preview_exit_clears_and_submit_copies(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        let root = projects.join(&project.id);
        cx.update(|app| {
            initialize_app(app);
            app.set_reduce_motion(true);
        });
        let (library, cx) = crate::test_support::mount_library(cx, projects.clone());
        cx.simulate_resize(size(px(1440.), px(900.)));
        cx.update(|window, app| {
            library.update(app, |view, cx| view.open_project(project, window, cx));
        });
        cx.run_until_parked();
        cx.refresh().unwrap();

        let tex = profile.path().join("simulated.tex");
        fs::write(&tex, "Simulated").unwrap();
        let center = cx.debug_bounds("sidebar-content").unwrap().center();
        let entered = gpui::FileDropEvent::Entered {
            position: center,
            paths: gpui::ExternalPaths(vec![tex.clone()].into()),
        };
        cx.simulate_event(entered.clone());
        cx.refresh().unwrap();
        assert!(
            cx.debug_bounds("project-drop-overlay").is_some(),
            "dragging over the sidebar must show the drop overlay"
        );
        assert!(cx.debug_bounds("project-drop-label").is_some());

        cx.simulate_event(gpui::FileDropEvent::Exited);
        cx.refresh().unwrap();
        assert!(
            cx.debug_bounds("project-drop-overlay").is_none(),
            "leaving the window must clear the preview"
        );
        assert!(!root.join("simulated.tex").exists());

        cx.simulate_event(entered);
        cx.simulate_event(gpui::FileDropEvent::Submit { position: center });
        cx.run_until_parked();
        cx.refresh().unwrap();
        assert_eq!(
            fs::read_to_string(root.join("simulated.tex")).unwrap(),
            "Simulated"
        );
        assert!(cx.debug_bounds("project-drop-overlay").is_none());
    }

    #[gpui::test]
    fn dropped_unsupported_files_do_not_copy_and_toast(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        let root = projects.join(&project.id);
        cx.update(|app| {
            initialize_app(app);
            app.set_reduce_motion(true);
        });
        let (library, cx) = crate::test_support::mount_library(cx, projects.clone());
        cx.simulate_resize(size(px(1440.), px(900.)));
        cx.update(|window, app| {
            library.update(app, |view, cx| view.open_project(project, window, cx));
        });
        cx.run_until_parked();
        cx.refresh().unwrap();

        let installer = profile.path().join("installer.dmg");
        fs::write(&installer, b"disk image").unwrap();
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.drop_files_into_project(vec![installer.clone()], window, cx)
            });
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        assert!(!root.join("installer.dmg").exists());
        cx.update(|_, app| {
            let toasts = &library.read(app).toasts;
            assert_eq!(toasts.len(), 1);
            assert!(toasts[0].error);
            assert!(
                toasts[0].message.contains("installer.dmg")
                    && toasts[0].message.contains("unsupported file type"),
                "unexpected toast: {}",
                toasts[0].message
            );
        });

        // A macOS `.app` bundle is a directory, never a project file.
        let bundle = profile.path().join("Zotero.app");
        fs::create_dir_all(bundle.join("Contents")).unwrap();
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.drop_files_into_project(vec![bundle.clone()], window, cx)
            });
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        assert!(!root.join("Zotero.app").exists());
        cx.update(|_, app| {
            let toasts = &library.read(app).toasts;
            let last = toasts.last().unwrap();
            assert!(last.error);
            assert!(
                last.message.contains("Zotero.app"),
                "unexpected toast: {}",
                last.message
            );
        });
    }

    #[gpui::test]
    fn dialog_blocks_sidebar_preview_and_drop(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        let root = projects.join(&project.id);
        cx.update(|app| {
            initialize_app(app);
            app.set_reduce_motion(true);
        });
        let (library, cx) = crate::test_support::mount_library(cx, projects.clone());
        cx.simulate_resize(size(px(1440.), px(900.)));
        cx.update(|window, app| {
            library.update(app, |view, cx| view.open_project(project, window, cx));
        });
        cx.run_until_parked();
        cx.refresh().unwrap();

        let tex = profile.path().join("modal.tex");
        fs::write(&tex, "Modal").unwrap();
        let center = cx.debug_bounds("sidebar-content").unwrap().center();
        let entered = gpui::FileDropEvent::Entered {
            position: center,
            paths: gpui::ExternalPaths(vec![tex.clone()].into()),
        };
        cx.simulate_event(entered.clone());
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("project-drop-overlay").is_some());

        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.open_create_entry_dialog("", window, cx)
            });
        });
        cx.update(|window, app| assert!(window.has_active_dialog(app)));
        cx.refresh().unwrap();
        assert!(
            cx.debug_bounds("project-drop-overlay").is_none(),
            "modal must clear the sidebar preview"
        );

        cx.simulate_event(entered);
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("project-drop-overlay").is_none());

        cx.simulate_event(gpui::FileDropEvent::Submit { position: center });
        cx.run_until_parked();
        cx.refresh().unwrap();
        assert!(!root.join("modal.tex").exists());
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.drop_files_into_project(vec![tex.clone()], window, cx)
            });
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        assert!(!root.join("modal.tex").exists());
        cx.update(|_, app| assert!(library.read(app).toasts.is_empty()));
    }

    #[gpui::test]
    fn folder_drag_shows_folder_label_on_sidebar(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        cx.update(|app| {
            initialize_app(app);
            app.set_reduce_motion(true);
        });
        let (library, cx) = crate::test_support::mount_library(cx, projects.clone());
        cx.simulate_resize(size(px(1440.), px(900.)));
        cx.update(|window, app| {
            library.update(app, |view, cx| view.open_project(project, window, cx));
        });
        cx.run_until_parked();
        cx.refresh().unwrap();

        let center = cx.debug_bounds("sidebar-content").unwrap().center();
        let folder = profile.path().join("chapter");
        fs::create_dir(&folder).unwrap();
        cx.simulate_event(gpui::FileDropEvent::Entered {
            position: center,
            paths: gpui::ExternalPaths(vec![folder].into()),
        });
        cx.refresh().unwrap();
        cx.update(|_, app| {
            let preview = library.read(app).project_external_drop.as_ref().unwrap();
            assert!(!preview.valid);
            assert_eq!(preview.label, "Folders can’t be dropped here");
        });

        // An `.app` bundle is a rejected file, not a folder drop.
        cx.simulate_event(gpui::FileDropEvent::Exited);
        let bundle = profile.path().join("Zotero.app");
        fs::create_dir_all(bundle.join("Contents")).unwrap();
        cx.simulate_event(gpui::FileDropEvent::Entered {
            position: center,
            paths: gpui::ExternalPaths(vec![bundle].into()),
        });
        cx.refresh().unwrap();
        cx.update(|_, app| {
            let preview = library.read(app).project_external_drop.as_ref().unwrap();
            assert!(!preview.valid);
            assert_eq!(preview.label, "File type not allowed");
        });
    }

    #[test]
    fn project_drop_rejection_message_names_the_real_cause() {
        let profile = tempfile::tempdir().unwrap();
        let root = profile.path();
        let write = |name: &str| {
            let path = root.join(name);
            fs::write(&path, b"x").unwrap();
            path
        };
        let folder = root.join("chapters");
        fs::create_dir(&folder).unwrap();
        assert!(
            project_drop_rejection_message(&folder)
                .contains("folders can’t be dropped. Use Add to project"),
            "{}",
            project_drop_rejection_message(&folder)
        );
        for name in [".hidden.tex", ".refract-settings"] {
            let path = write(name);
            let message = project_drop_rejection_message(&path);
            assert!(
                message.contains("file name is not allowed"),
                "{name}: {message}"
            );
        }
        let message = project_drop_rejection_message(&write("installer.dmg"));
        assert!(
            message.contains("unsupported file type (.dmg)"),
            "{message}"
        );
        let message = project_drop_rejection_message(&write("LICENSE"));
        assert!(
            message.contains("unsupported file type (no extension)"),
            "{message}"
        );
        let bundle = root.join("Zotero.app");
        fs::create_dir_all(bundle.join("Contents")).unwrap();
        let message = project_drop_rejection_message(&bundle);
        assert!(
            message.contains("unsupported file type (.app)"),
            "{message}"
        );
        // A supported name/type that does not exist is unreadable,
        // not an unsupported file type.
        let message = project_drop_rejection_message(&root.join("missing.tex"));
        assert!(message.contains("the file could not be read"), "{message}");

        // Symbolic links are rejected as links, whatever they target.
        let real = write("real.tex");
        let link = root.join("link.tex");
        let linked = {
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&real, &link).unwrap();
                true
            }
            #[cfg(windows)]
            {
                match std::os::windows::fs::symlink_file(&real, &link) {
                    Ok(()) => true,
                    Err(error)
                        if error.kind() == std::io::ErrorKind::PermissionDenied
                            || error.raw_os_error() == Some(1314) =>
                    {
                        false
                    }
                    Err(error) => panic!("Could not create test link. {error}"),
                }
            }
            #[cfg(not(any(unix, windows)))]
            {
                false
            }
        };
        if linked {
            let message = project_drop_rejection_message(&link);
            assert!(
                message.contains("symbolic links can’t be dropped"),
                "{message}"
            );
        }
    }

    #[gpui::test]
    fn dropped_multiple_unsupported_files_toast_plural_summary_on_sidebar(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        let root = projects.join(&project.id);
        cx.update(|app| {
            initialize_app(app);
            app.set_reduce_motion(true);
        });
        let (library, cx) = crate::test_support::mount_library(cx, projects.clone());
        cx.simulate_resize(size(px(1440.), px(900.)));
        cx.update(|window, app| {
            library.update(app, |view, cx| view.open_project(project, window, cx));
        });
        cx.run_until_parked();
        cx.refresh().unwrap();

        let paths: Vec<_> = ["a.dmg", "b.mp4", "c.zip"]
            .iter()
            .map(|name| {
                let path = profile.path().join(name);
                fs::write(&path, b"x").unwrap();
                path
            })
            .collect();
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.drop_files_into_project(paths.clone(), window, cx)
            });
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        for name in ["a.dmg", "b.mp4", "c.zip"] {
            assert!(!root.join(name).exists());
        }
        cx.update(|_, app| {
            let toasts = &library.read(app).toasts;
            assert_eq!(toasts.len(), 1);
            assert!(toasts[0].error);
            assert_eq!(
                toasts[0].message,
                "Couldn’t add 3 unsupported files to Project Files: a.dmg, b.mp4, and 1 more."
            );
        });
    }
}
