#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

use gpui::{
    AnyElement, App, Bounds, Context, Entity, FocusHandle, Focusable as _, FontWeight, KeyBinding,
    Pixels, RenderImage, ScrollHandle, SharedString, Subscription, Task, TestSupportExt as _,
    Window, WindowBounds, WindowOptions, actions, canvas, div, img, point, prelude::*, px, rgb,
    size, svg,
};
use gpui_component::{
    Root, Sizable, Theme, ThemeMode,
    button::{Button, ButtonVariants},
    input::{EditorState, Input, InputEvent, InputState},
    scroll::{Scrollbar, ScrollbarAxis, ScrollbarHandle, ScrollbarMode},
};
use refract_native::comments::{Comment, read_comments};
use refract_native::profile_path::Profile;
use refract_native::project_catalog::matches_query;
use refract_native::versions::{
    Version, list_versions, recover_startup_projects, restore_project_version,
    restore_version_file, retry_retained_restore_stages, snapshot_project,
};
use refract_native::workspace_layout::{
    Divider, Pane, PaneVisibility, WORKSPACE_HEADER_HEIGHT, WorkspaceLayout,
};
use refract_native::{Project, ProjectEntry, list_projects, project_tree, save_source};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet, VecDeque},
    fs, io,
    path::PathBuf,
    rc::Rc,
    sync::{Arc, LazyLock},
    time::Duration,
};

mod account_settings_view;
mod asset_image;
mod asset_view;
mod build_log_view;
mod commands_view;
mod comments_view;
mod compile_view;
mod conversation_view;
mod deleted_projects_view;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod desktop_motion;
mod editor_find_view;
mod editor_indent;
mod editor_views;
mod file_creation_view;
mod file_move_view;
mod file_search_view;
mod file_thumbnails;
mod file_transfer_view;
mod file_trash_view;
mod instance;
#[cfg(all(target_os = "macos", feature = "ui-tests", not(test)))]
mod macos_capture;
mod math_image;
mod outline_view;
#[cfg(all(test, any(windows, feature = "ui-tests")))]
mod pdf_test_fixture;
mod pdf_view;
mod project_catalog_view;
mod project_drag;
mod project_folders_view;
mod project_import_view;
mod project_info_view;
mod project_management_view;
mod project_thumbnails;
mod project_view_transition;
mod prompt_view;
mod settings_view;
mod sidebar_disclosure;
mod source_theme;
mod synctex_view;
mod tracked_label;
mod version_view;
mod vertically_lifted_card;
#[cfg(windows)]
mod window_chrome;
mod workspace_layout_view;
mod workspace_motion;
mod workspace_tools;
mod write_lane;
use asset_view::{AssetPreview, LoadedFile, load_file};
use build_log_view::BuildLogView;
use commands_view::Commands;
use comments_view::CommentDrafts;
use compile_view::{RunningBuild, WorkspaceBuild};
use conversation_view::ConversationPane;
use deleted_projects_view::DeletedProjectsDialog;
use editor_find_view::EditorFind;
use editor_views::EditorViews;
use file_creation_view::EntryDraft;
use file_move_view::{EntryMenu, EntryMoveDraft};
use file_search_view::{FileSearch, RefractAssets};
use file_thumbnails::FileThumbnails;
use file_trash_view::DeletedFilesDialog;
use outline_view::OutlinePane;
use project_catalog_view::ProjectCatalogView;
use project_import_view::ImportDraft;
use project_info_view::ProjectInfoState;
use project_management_view::{ProjectFocus, RenameDraft};
use project_thumbnails::ProjectThumbnails;
use project_view_transition::{
    CardKey, MovingCard, ProjectCardBounds, ProjectCardContent, ProjectCardMorph, ProjectViewSlide,
    TransitioningCard,
};
use settings_view::SettingsView;
use sidebar_disclosure::{DisclosureFrame, DisclosureTarget, SidebarDisclosure, SidebarGeometry};
use synctex_view::RunningSync;
use version_view::Comparison;
use workspace_layout_view::DividerDrag;
use workspace_motion::{LayoutFade, PaneSizes, SidebarSlide, Surface, WorkspaceMotion};
use workspace_tools::{ToolsExpansion, WorkspaceTool};
use write_lane::WriteLane;

actions!(editor, [SaveSource]);

struct Toast {
    message: SharedString,
    error: bool,
    enter_at: std::time::Instant,
    enter_from: f32,
    exit_at: std::time::Instant,
    exit_from: f32,
    height: Rc<Cell<Pixels>>,
    _expiry: Task<()>,
}

impl Toast {
    fn visibility(&self, now: std::time::Instant) -> f32 {
        if now >= self.exit_at {
            self.exit_from
                * (1. - workspace_motion::layout_progress(self.exit_at, now).unwrap_or(1.))
        } else {
            let progress = workspace_motion::layout_progress(self.enter_at, now).unwrap_or(1.);
            self.enter_from + (1. - self.enter_from) * progress
        }
    }
}

struct SourceSave {
    file: String,
    explicit: bool,
}

const PROJECT_VIEW_WIDTH: f32 = 42.;
const PROJECT_VIEW_HEIGHT: f32 = 30.;
const PROJECT_VIEW_GAP: f32 = 2.;
const PROJECT_DATE_WIDTH: f32 = 140.;
const PROJECT_ACTIONS_GAP: f32 = 16.;

struct Library {
    projects_dir: PathBuf,
    profile: Profile,
    projects: Option<io::Result<Vec<Project>>>,
    project_query: Entity<InputState>,
    project_scroll: ScrollHandle,
    project_list_fade: LayoutFade,
    project_view_slide: Cell<Option<ProjectViewSlide>>,
    project_card_bounds: Rc<ProjectCardBounds>,
    project_card_origins: HashMap<CardKey, Bounds<Pixels>>,
    _project_query_events: Subscription,
    _drag_keys: Subscription,
    project_open_sequence: u64,
    project_library_task: Option<Task<()>>,
    import_draft: Option<ImportDraft>,
    import_focus: FocusHandle,
    project_action_prompt: Option<Task<()>>,
    project_menu: Option<String>,
    project_action_source: Option<String>,
    deleted_projects_focus: FocusHandle,
    deleted_projects_dialog: Option<Rc<RefCell<DeletedProjectsDialog>>>,
    project_rename_task: Option<Task<()>>,

    project_name_focus: FocusHandle,
    keyboard_focus: bool,
    rename_draft: Option<RenameDraft>,
    selection: Option<Selection>,
    tree_task: Option<Task<()>>,
    entry_write_task: Option<Task<()>>,
    pending_file_orders: HashMap<String, file_move_view::FileOrder>,
    entry_draft: Option<EntryDraft>,
    entry_menu: Option<EntryMenu>,
    entry_delete_prompt: Option<Task<()>>,
    deleted_files_focus: FocusHandle,
    deleted_files_dialog: Option<Rc<RefCell<DeletedFilesDialog>>>,
    move_draft: Option<EntryMoveDraft>,
    preview_task: Option<Task<()>>,
    editor_find: EditorFind,
    editor_views: EditorViews,
    commands: Commands,
    outline: OutlinePane,
    comments_task: Option<Task<()>>,
    comment_write_task: Option<Task<()>>,
    comment_drafts: HashMap<String, CommentDrafts>,
    save_task: Option<Task<()>>,
    toasts: Vec<Toast>,
    save_queue: VecDeque<SourceSave>,
    build_task: Option<RunningBuild>,
    pdf_task: Option<Task<()>>,
    sync_task: Option<RunningSync>,
    #[cfg(all(test, feature = "ui-tests"))]
    test_compiler: Option<compile_view::Compiler>,
    snapshot_task: Option<Task<()>>,
    snapshot_timer: Option<Task<()>>,
    snapshot_needed: bool,
    restore_task: Option<Task<()>>,
    pending_navigations: VecDeque<Navigation>,
    discard_prompt: Option<Task<()>>,
    focus_handle: FocusHandle,
    project_focus: HashMap<String, ProjectFocus>,
    home_focus: FocusHandle,
    catalog: ProjectCatalogView,
    settings: SettingsView,
    thumbnails: ProjectThumbnails,
    workspace_layout: WorkspaceLayout,
    divider_drag: Option<DividerDrag>,
    preview_pane_focus: FocusHandle,
    sidebar_collapse_focus: FocusHandle,
    sidebar_body_focus: FocusHandle,
    sidebar_resize_focus: FocusHandle,
    chat_resize_focus: FocusHandle,
    last_tool: WorkspaceTool,
}

struct Selection {
    project: Project,
    project_directory: PathBuf,
    tree: Option<io::Result<Vec<ProjectEntry>>>,
    file_thumbnails: FileThumbnails,

    expanded_folders: HashSet<String>,
    file_drag_rows: Rc<RefCell<HashMap<SharedString, file_move_view::EntryDropRow>>>,
    file_drag: Option<file_move_view::EntryDragMotion>,
    entry_landing: Option<(
        project_drag::DragLanding,
        gpui::Bounds<Pixels>,
        SharedString,
    )>,
    file_order: file_move_view::FileOrder,
    entry_reorder: Option<file_move_view::EntryReorder>,
    sidebar_disclosure: SidebarDisclosure,
    sidebar_fade: LayoutFade,
    sidebar_slide: Cell<Option<SidebarSlide>>,
    entry_action_focus: Option<(String, FocusHandle)>,
    file_search: FileSearch,
    conversation: ConversationPane,
    file: Option<String>,
    asset_preview: Option<AssetPreview>,
    tabs: Vec<FileTab>,
    tool: Option<WorkspaceTool>,
    workspace_motion: WorkspaceMotion,
    tools_expansion: Option<ToolsExpansion>,
    project_info: Option<ProjectInfoState>,
    build_logs: Option<BuildLogView>,
    focus_source_on_load: bool,
    versions: Option<io::Result<Vec<Version>>>,
    restore_error: Option<String>,
    retained_restore_stages: bool,
    comparisons: HashMap<String, Comparison>,
    comments: Option<io::Result<Vec<Comment>>>,
    comment_error: Option<String>,
    pending_comment: Option<Comment>,
    pending_source_jump: Option<(
        refract_native::tex::synctex::SourcePosition,
        Option<refract_native::pdf_raster::text::TextHit>,
    )>,
    comment_status: Option<&'static str>,
    build: WorkspaceBuild,
}

impl Selection {
    fn set_tree(&mut self, mut tree: io::Result<Vec<ProjectEntry>>) {
        if let Ok(entries) = &mut tree {
            self.file_order.apply("", entries);
        }
        self.entry_reorder = None;
        self.sidebar_disclosure
            .tree_changed(tree.as_deref().unwrap_or_default());
        self.tree = Some(tree);
        self.file_thumbnails.tree_changed();
    }
}

struct FileTab {
    path: String,
    open_focus: FocusHandle,
    close_focus: FocusHandle,
    editor: Option<io::Result<EditorDocument>>,
}

struct EditorDocument {
    state: Entity<EditorState>,
    saved: String,
    save_error: Option<String>,
    _autosave: Subscription,
    _editor_selection: Subscription,
}

enum Navigation {
    CloseFile(String),
    Projects,
    CloseWindow,
    RestartForUpdate,
}

impl Navigation {
    fn exits(&self) -> bool {
        matches!(self, Self::CloseWindow | Self::RestartForUpdate)
    }
}

#[derive(Clone, Copy)]
enum RestoreKind {
    File,
    Project,
}

impl Library {
    fn new(projects_dir: PathBuf, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let path = projects_dir.clone();
        let load = cx.background_executor().spawn(async move {
            if let Err(error) = refract_native::migrate_legacy_projects(&path) {
                eprintln!(
                    "Couldn’t import projects from the Refract prototype ({:?}).",
                    error.kind()
                );
            }
            if let Err(error) = refract_native::legacy_profile::migrate_legacy_profile(&path) {
                eprintln!(
                    "Couldn’t import saved Refract preferences ({:?}).",
                    error.kind()
                );
            }
            let projects = list_projects(&path)?;
            Ok(recover_startup_projects(&path, projects))
        });
        cx.spawn_in(window, async move |library, cx| {
            let (projects, recovery_warnings) = match load.await {
                Ok(recovery) => (Ok(recovery.projects), recovery.warnings),
                Err(error) => (Err(error), Vec::new()),
            };
            let _ = library.update_in(cx, |library, window, cx| {
                library.catalog.reload_preferences(window, cx);
                library.outline.reload_height();
                library.workspace_layout.panes =
                    PaneVisibility::read(&library.profile.workspace_layout_file());
                library.set_projects(projects, window, cx);
                if !recovery_warnings.is_empty() {
                    for warning in &recovery_warnings {
                        eprintln!("{warning}");
                    }
                    let message = if recovery_warnings.len() == 1 {
                        recovery_warnings.into_iter().next().expect("one warning")
                    } else {
                        format!(
                            "{} interrupted restores needed attention at startup: {}",
                            recovery_warnings.len(),
                            recovery_warnings.join(" ")
                        )
                    };
                    library.show_toast(message, true, window, cx);
                }
                library.resume_navigation(window, cx);
                cx.notify();
            });
        })
        .detach();

        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);
        let owner = cx.weak_entity();
        let window_id = window.window_handle().window_id();
        // Cancel the drag before bindings on the focused control handle Escape.
        let drag_keys = cx.intercept_keystrokes(move |event, window, app| {
            if event.keystroke.key != "escape" || window.window_handle().window_id() != window_id {
                return;
            }
            let _ = owner.update(app, |library, cx| {
                if (library.selection.is_some()
                    || library.catalog.project_lift.upgrade().is_some()
                    || library.catalog.folder_lift.upgrade().is_some())
                    && cx.stop_active_drag(window)
                {
                    library.queue_file_drag_return(window, cx);
                    library.resume_project_folder_slide(cx);
                    library.resume_sidebar_disclosure(cx);
                    cx.stop_propagation();
                    cx.notify();
                }
            });
        });
        cx.observe_window_bounds(window, |view, window, cx| {
            view.sync_pdf_visibility(window);
            cx.notify();
        })
        .detach();
        cx.observe_window_activation(window, |view, window, cx| {
            if !window.is_window_active() {
                let slides = view.catalog.folder_slides.get_mut();
                let folder_slide = !slides.is_empty();
                slides.clear();
                view.queue_file_drag_return(window, cx);
                if view.settle_sidebar_disclosure() || folder_slide {
                    cx.notify();
                }
            }
        })
        .detach();
        gpui_component::Theme::sync_system_appearance(Some(window), cx);
        cx.observe_window_appearance(window, |view, window, cx| {
            gpui_component::Theme::sync_system_appearance(Some(window), cx);
            let editor_focused = view
                .active_editor()
                .is_some_and(|input| input.read(cx).focus_handle(cx).is_focused(window));
            source_theme::set_editor_focus(editor_focused, cx);
            cx.notify();
        })
        .detach();
        let outline = OutlinePane::new(&projects_dir, cx);
        let project_query = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Search")
                .clean_on_escape()
        });
        let project_query_events = cx.subscribe(&project_query, |_, _, event, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });
        let catalog = ProjectCatalogView::new(&projects_dir, window, cx);
        let settings = SettingsView::new(&projects_dir, window, cx);
        let profile = Profile::from_projects_dir(&projects_dir);
        let workspace_layout =
            WorkspaceLayout::new(PaneVisibility::read(&profile.workspace_layout_file()));
        Self {
            projects_dir,
            profile,
            projects: None,
            project_query,
            project_scroll: ScrollHandle::new(),
            project_list_fade: LayoutFade::new(cx, 0.72),
            project_view_slide: Cell::default(),
            project_card_bounds: Default::default(),
            project_card_origins: HashMap::new(),
            _project_query_events: project_query_events,
            _drag_keys: drag_keys,
            project_open_sequence: 0,
            project_library_task: None,
            import_draft: None,
            import_focus: cx.focus_handle().tab_stop(true).tab_index(1),
            project_action_prompt: None,
            project_menu: None,
            project_action_source: None,
            deleted_projects_focus: cx.focus_handle().tab_stop(true).tab_index(1),
            deleted_projects_dialog: None,
            project_rename_task: None,

            project_name_focus: cx.focus_handle().tab_stop(true).tab_index(1),
            keyboard_focus: false,
            rename_draft: None,
            selection: None,
            tree_task: None,
            entry_write_task: None,
            pending_file_orders: HashMap::new(),
            entry_draft: None,
            entry_menu: None,
            entry_delete_prompt: None,
            deleted_files_focus: cx.focus_handle().tab_stop(true).tab_index(1),
            deleted_files_dialog: None,
            move_draft: None,
            preview_task: None,
            editor_find: EditorFind::new(window, cx),
            editor_views: EditorViews::default(),
            commands: Commands::default(),
            outline,
            comments_task: None,
            comment_write_task: None,
            comment_drafts: HashMap::new(),
            save_task: None,
            toasts: Vec::new(),
            save_queue: VecDeque::new(),
            build_task: None,
            pdf_task: None,
            sync_task: None,
            #[cfg(all(test, feature = "ui-tests"))]
            test_compiler: None,
            snapshot_task: None,
            snapshot_timer: None,
            snapshot_needed: false,
            restore_task: None,
            pending_navigations: VecDeque::new(),
            discard_prompt: None,
            focus_handle,
            project_focus: HashMap::new(),
            home_focus: cx.focus_handle().tab_stop(true).tab_index(0),
            catalog,
            settings,
            thumbnails: ProjectThumbnails::default(),
            workspace_layout,
            divider_drag: None,
            preview_pane_focus: cx.focus_handle().tab_stop(true).tab_index(3),
            sidebar_collapse_focus: cx.focus_handle().tab_stop(true).tab_index(1),
            sidebar_body_focus: cx.focus_handle(),
            sidebar_resize_focus: cx.focus_handle().tab_stop(true).tab_index(4),
            chat_resize_focus: cx.focus_handle().tab_stop(true).tab_index(4),
            last_tool: WorkspaceTool::Logs,
        }
    }

    fn open_project(&mut self, project: Project, window: &mut Window, cx: &mut Context<Self>) {
        if self.project_action_prompt.is_some()
            || self.deleted_projects_dialog.is_some()
            || self.project_action_source.as_deref() == Some(project.id.as_str())
        {
            return;
        }
        self.catalog.cancel_edit_scan();
        self.project_list_fade.stop();
        self.project_view_slide.set(None);
        self.project_card_origins.clear();
        self.catalog.folder_slides.get_mut().clear();
        self.thumbnails.cancel();
        self.project_menu = None;
        self.entry_menu = None;
        self.project_open_sequence = self.project_open_sequence.wrapping_add(1);
        let file = project.root_file().replace('\\', "/");
        if let Some(selection) = &mut self.selection {
            selection.file_thumbnails.clear(window);
            selection.conversation.clear_thumbnails(window);
        }
        let file_order = if let Some(pending) = self.pending_file_orders.remove(&project.id) {
            if pending.retry().is_err() {
                self.pending_file_orders
                    .insert(project.id.clone(), pending.clone());
            }
            pending
        } else {
            file_move_view::FileOrder::load(&self.projects_dir, &project.id)
        };
        self.selection = Some(Selection {
            project: project.clone(),
            project_directory: self.projects_dir.join(&project.id),
            tree: None,
            file_thumbnails: FileThumbnails::default(),

            expanded_folders: HashSet::new(),
            file_drag_rows: Rc::default(),
            file_drag: None,
            entry_landing: None,
            file_order,
            entry_reorder: None,
            sidebar_disclosure: SidebarDisclosure::default(),
            sidebar_fade: LayoutFade::new(cx, 0.8),
            sidebar_slide: Cell::default(),
            entry_action_focus: None,
            file_search: FileSearch::new(window, cx),
            conversation: ConversationPane::default(),
            file: None,
            asset_preview: None,
            tabs: Vec::new(),
            tool: None,
            workspace_motion: WorkspaceMotion::new(cx),
            tools_expansion: None,
            project_info: None,
            build_logs: None,
            focus_source_on_load: false,
            versions: None,
            restore_error: None,
            retained_restore_stages: false,
            comparisons: HashMap::new(),
            comments: None,
            comment_error: None,
            pending_comment: None,
            pending_source_jump: None,
            comment_status: None,
            build: WorkspaceBuild::new(),
        });
        let path = self.projects_dir.clone();
        let load = cx.background_executor().spawn(async move {
            let retained =
                retry_retained_restore_stages(&path, &project).is_ok_and(|count| count > 0);
            (project_tree(&path, &project), retained)
        });
        self.tree_task = Some(cx.spawn_in(window, async move |library, cx| {
            let (tree, retained) = load.await;
            let _ = library.update_in(cx, |library, window, cx| {
                if let Some(selection) = &mut library.selection {
                    if let Ok(entries) = &tree {
                        collect_expanded_folders(entries, &mut selection.expanded_folders);
                    }
                    selection.set_tree(tree);
                    selection.retained_restore_stages = retained;
                }
                library.refresh_file_thumbnails(window, cx);
                cx.notify();
            });
        }));
        self.load_project_conversation(Default::default(), window, cx);
        self.open_file(file, window, cx);
        self.snapshot_needed = true;
        self.start_snapshot(window, cx);
        window.focus(&self.project_name_focus, cx);
    }

    fn open_file(&mut self, file: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(selection) = &mut self.selection else {
            return;
        };
        if !selection.tabs.iter().any(|tab| tab.path == file) {
            selection.tabs.push(FileTab {
                path: file.clone(),
                open_focus: cx.focus_handle().tab_stop(true).tab_index(2),
                close_focus: cx.focus_handle().tab_stop(true).tab_index(2),
                editor: None,
            });
        }
        self.editor_find.reset_selection(cx);
        selection.file = Some(file.clone());
        if let Some(asset) = selection.asset_preview.take() {
            asset.release(window);
        }
        selection.pending_comment = None;
        selection.pending_source_jump = None;
        selection.file_search.pending_hit = None;
        selection.focus_source_on_load = false;
        selection.comment_status = None;
        self.preview_task = None;
        self.commands.close();
        if selection
            .tabs
            .iter()
            .any(|tab| tab.path == file && tab.editor.as_ref().is_some_and(Result::is_ok))
        {
            if let Some(editor) = self.active_editor() {
                self.refresh_outline(&editor, window, cx);
            }
            self.refresh_find_for_file(window, cx);
            cx.notify();
            return;
        }
        self.outline.clear(window);
        let project = selection.project.clone();
        let path = self.projects_dir.clone();
        let opened_file = file.clone();
        let load = cx
            .background_executor()
            .spawn(async move { load_file(&path, &project, &opened_file) });
        self.preview_task = Some(cx.spawn_in(window, async move |library, cx| {
            let source = load.await;
            let _ = library.update_in(cx, |library, window, cx| {
                let Some(selection) = &mut library.selection else {
                    return;
                };
                let Some(tab) = selection.tabs.iter_mut().find(|tab| tab.path == file) else {
                    return;
                };
                let source = match source {
                    Ok(LoadedFile::Text(source)) => Ok(source),
                    Err(error) => Err(error),
                    Ok(LoadedFile::Asset(asset)) => {
                        selection.asset_preview = Some(asset);
                        selection.pending_comment = None;
                        selection.pending_source_jump = None;
                        selection.file_search.pending_hit = None;
                        selection.focus_source_on_load = false;
                        tab.editor = None;
                        library.editor_find.hide(cx);
                        cx.notify();
                        return;
                    }
                };
                tab.editor = Some(source.map(|source| {
                    let state = library
                        .editor_views
                        .restore(&selection.project.id, &file, &source, cx)
                        .unwrap_or_else(|| {
                            cx.new(|cx| {
                                let mut state = EditorState::new(window, cx)
                                    .language(refract_native::latex_syntax::NAME)
                                    .searchable(false)
                                    .soft_wrap(false)
                                    .scroll_beyond_last_line(Some(1))
                                    .default_value(source.clone());
                                commands_view::configure_source_scrollbar(&mut state);
                                state
                            })
                        });
                    let autosave = Self::watch_source(&state, &file, window, cx);
                    let editor_selection =
                        cx.observe_in(&state, window, |library, editor, window, cx| {
                            library.sync_find_selection(&editor, false, window, cx);
                            library.sync_commands_selection(&editor, window, cx);
                        });
                    EditorDocument {
                        state,
                        saved: source,
                        save_error: None,
                        _autosave: autosave,
                        _editor_selection: editor_selection,
                    }
                }));
                if tab.editor.as_ref().is_some_and(Result::is_err) {
                    library.editor_find.hide(cx);
                }
                let has_source_destination = selection.pending_comment.is_some()
                    || selection.pending_source_jump.is_some()
                    || selection.file_search.pending_hit.is_some();
                if let Some(Ok(editor)) = tab.editor.as_ref()
                    && let Some(comment) = selection.pending_comment.take()
                {
                    selection.comment_status =
                        Self::jump_to_comment(&editor.state, &comment, window, cx);
                }
                if let Some((target, word)) = selection.pending_source_jump.take()
                    && target.file == file
                    && let Some(Ok(editor)) = tab.editor.as_ref()
                {
                    Self::select_source_line(&editor.state, target.line, word.as_ref(), window, cx);
                }
                if let Some(hit) = selection.file_search.pending_hit.take()
                    && hit.file == file
                    && let Some(Ok(editor)) = tab.editor.as_ref()
                {
                    Self::select_search_hit(&editor.state, &hit, window, cx);
                }
                if std::mem::take(&mut selection.focus_source_on_load)
                    && selection.file.as_deref() == Some(file.as_str())
                    && let Some(Ok(editor)) = tab.editor.as_ref()
                {
                    editor
                        .state
                        .update(cx, |editor, cx| editor.focus(window, cx));
                }
                cx.notify();
                if let Some(editor) = library.active_editor() {
                    library.refresh_outline(&editor, window, cx);
                }
                if !has_source_destination {
                    library.refresh_find_for_file(window, cx);
                }
            });
        }));
        cx.notify();
    }

    fn watch_source(
        state: &Entity<EditorState>,
        file: &str,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Subscription {
        let file = file.to_owned();
        cx.subscribe_in(
            state,
            window,
            move |library, editor, event: &InputEvent, window, cx| {
                library.update_commands_for_input(&editor, event, window, cx);
                if matches!(event, InputEvent::Focus | InputEvent::Blur) {
                    source_theme::set_editor_focus(matches!(event, InputEvent::Focus), cx);
                    cx.notify();
                }
                if matches!(event, InputEvent::Change) {
                    library.queue_save(&file, false, window, cx);
                    library.sync_find_selection(&editor, true, window, cx);
                    library.refresh_outline(&editor, window, cx);
                }
            },
        )
    }

    fn close_file(&mut self, file: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(selection) = &mut self.selection else {
            return;
        };
        let Some(index) = selection.tabs.iter().position(|tab| tab.path == file) else {
            return;
        };
        let tab = selection.tabs.remove(index);
        let had_focus = tab.close_focus.is_focused(window);
        if let Some(Ok(editor)) = tab.editor {
            self.editor_views
                .remember(&selection.project.id, tab.path, editor, cx);
        }
        if selection.file.as_deref() == Some(file) {
            if let Some(last) = selection.tabs.last() {
                let path = last.path.clone();
                self.open_file(path, window, cx);
            } else {
                self.preview_task = None;
                self.editor_find.hide(cx);
                self.commands.close();
                self.outline.clear(window);
                if let Some(asset) = selection.asset_preview.take() {
                    asset.release(window);
                }
                selection.file = None;
                selection.pending_comment = None;
                selection.comment_status = None;
            }
        }
        if had_focus {
            let focus = self
                .selection
                .as_ref()
                .and_then(|selection| {
                    let file = selection.file.as_deref()?;
                    selection
                        .tabs
                        .iter()
                        .find(|tab| tab.path == file)
                        .map(|tab| &tab.open_focus)
                })
                .unwrap_or(if self.workspace_layout.sidebar_collapsed {
                    &self.sidebar_collapse_focus
                } else {
                    &self.home_focus
                });
            window.focus(focus, cx);
        }
        cx.notify();
    }

    fn return_to_projects(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.tree_task = None;
        self.divider_drag = None;
        self.entry_menu = None;
        self.preview_task = None;
        self.editor_find.hide(cx);
        self.commands.close();
        self.outline.clear(window);
        self.comments_task = None;
        if let Some(mut previous) = self.selection.take() {
            previous.file_thumbnails.clear(window);
            previous.conversation.clear_thumbnails(window);
            for tab in previous.tabs.drain(..) {
                if let Some(Ok(editor)) = tab.editor {
                    self.editor_views
                        .remember(&previous.project.id, tab.path, editor, cx);
                }
            }
            previous.build.preview.release(window);
            if let Some(asset) = previous.asset_preview {
                asset.release(window);
            }
            let query = self.project_query.read(cx).value().to_lowercase();
            if let Some(focus) = self
                .project_focus
                .get(&previous.project.id)
                .filter(|_| matches_query(&previous.project, &query))
            {
                window.focus(&focus.open, cx);
            } else {
                self.project_query
                    .update(cx, |input, cx| input.focus(window, cx));
            }
        }
        self.refresh_project_edits(cx);
        self.refresh_project_thumbnails(window, cx);
        cx.notify();
    }

    fn settle_sidebar_disclosure(&self) -> bool {
        self.selection
            .as_ref()
            .is_some_and(|selection| selection.sidebar_disclosure.settle())
    }

    fn resume_sidebar_disclosure(&self, cx: &App) -> bool {
        self.selection
            .as_ref()
            .is_some_and(|selection| selection.sidebar_disclosure.resume(cx))
    }

    fn toggle_folder(
        &mut self,
        path: &SharedString,
        row_bottom: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(selection) = &mut self.selection else {
            return;
        };
        let expanded = !selection.expanded_folders.remove(path.as_ref());
        if expanded {
            selection.expanded_folders.insert(path.to_string());
        }
        let focus = selection.sidebar_disclosure.folder_focus(path, cx);
        if !expanded && focus.children.contains_focused(window, cx) {
            window.focus(&focus.trigger, cx);
        }
        let scroll_bounds = self.outline.file_scroll.bounds();
        let limit = (scroll_bounds.bottom() - row_bottom).max(px(0.));
        let extent = if row_bottom > scroll_bounds.top()
            && let Some(Ok(entries)) = &selection.tree
            && let Some(children) = folder_children(entries, path.as_ref())
        {
            visible_folder_extent(children, selection, limit, window)
        } else {
            px(0.)
        };
        let sidebar = self
            .workspace_layout
            .sidebar_width(f32::from(window.viewport_size().width));
        selection.sidebar_disclosure.start(
            DisclosureTarget::Folder(path.clone()),
            &focus.trigger,
            SidebarGeometry::new(window, sidebar),
            extent,
            expanded,
            window,
            cx,
        );
        cx.notify();
    }

    fn file_to_restore<'a>(&'a self, version: &Version, cx: &App) -> Option<&'a str> {
        let selection = self.selection.as_ref()?;
        let file = selection.file.as_deref()?;
        (!self.busy(WriteLane::PROJECT_IDLE)
            && !self.has_unsaved_changes(&Navigation::CloseFile(file.to_owned()), cx)
            && version.files.iter().any(|name| name == file))
        .then_some(file)
    }

    fn can_restore_project(&self, cx: &App) -> bool {
        !self.busy(WriteLane::PROJECT_IDLE) && !self.has_unsaved_changes(&Navigation::Projects, cx)
    }

    fn request_version_restore(
        &mut self,
        version_id: &str,
        kind: RestoreKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(version) = self
            .selection
            .as_ref()
            .and_then(|selection| selection.versions.as_ref()?.as_ref().ok())
            .and_then(|versions| versions.iter().find(|version| version.id == version_id))
        else {
            return;
        };
        let file = match kind {
            RestoreKind::File => {
                let Some(file) = self.file_to_restore(version, cx) else {
                    return;
                };
                Some(file.to_owned())
            }
            RestoreKind::Project if self.can_restore_project(cx) => None,
            RestoreKind::Project => return,
        };
        let Some(selection) = &mut self.selection else {
            return;
        };
        selection.restore_error = None;
        let project = selection.project.clone();
        let version_id = version_id.to_owned();
        let (message, detail, action) = match &file {
            Some(file) => (
                format!("Restore {file} from this version?"),
                None,
                "Restore file",
            ),
            None => (
                "Restore all project files from this version?".into(),
                Some("The current project will be saved as a version first."),
                "Restore project",
            ),
        };
        let answer = prompt_view::open(window, cx, message, detail, action, Some("Cancel"));
        let executor = cx.background_executor().clone();
        let path = self.projects_dir.clone();
        self.restore_task = Some(cx.spawn_in(window, async move |library, cx| {
            let restored = if answer.recv().await.unwrap_or(false) {
                let restored_file = file.clone();
                Some(
                    executor
                        .spawn(async move {
                            let result = match restored_file {
                                Some(file) => restore_version_file(&path, &project, &version_id, &file).map(|()| None),
                                None => restore_project_version(&path, &project, &version_id).map(Some),
                            };
                            (
                                result,
                                project_tree(&path, &project),
                                list_versions(&path, &project),
                            )
                        })
                        .await,
                )
            } else {
                None
            };
            let _ = library.update_in(cx, |library, window, cx| {
                library.restore_task = None;
                if let Some((result, tree, versions)) = restored
                    && let Some(selection) = &mut library.selection
                {
                    library.tree_task = None;
                    selection.clear_comparisons();
                    selection.set_tree(tree);
                    selection.versions = Some(versions);
                    let mut reload_source = None;
                    match result {
                        Ok(Some(restored)) => {
                            selection.build.invalidate();
                            selection.restore_error = restored.comment_warning.map(|error| format!("Project restored. Comment anchors could not be updated. {error}"));
                            selection.retained_restore_stages |= restored.cleanup_pending != 0;
                            selection.project = restored.project;
                            selection.file = None;
                            selection.tabs.clear();
                            selection.pending_comment = None;
                            selection.comment_status = None;
                            library.preview_task = None;
                            if let Some(Ok(entries)) = &selection.tree {
                                let root = selection.project.root_file().replace('\\', "/");
                                reload_source = preferred_source(entries, &root).map(str::to_owned);
                            }
                            if let Some(path) = &reload_source {
                                selection.expanded_folders.extend(path.match_indices('/').map(|(index, _)| path[..index].to_owned()));
                            }
                        }
                        Ok(None) => selection.build.invalidate(),
                        Err(error) => selection.restore_error = Some(format!("{action} failed. {error}")),
                    }
                    if let Some(file) = file {
                        if let Some(tab) = selection.tabs.iter_mut().find(|tab| tab.path == file) {
                            tab.editor = None;
                        }
                        if selection.file.as_deref() == Some(file.as_str()) {
                            reload_source = Some(file);
                        }
                    }
                    let reload_comments = selection.tool == Some(WorkspaceTool::Comments);
                    if let Some(file) = reload_source {
                        library.open_file(file, window, cx);
                    }
                    if reload_comments {
                        library.load_comments(cx);
                    }
                }
                library.refresh_file_thumbnails(window, cx);
                library.start_next_save(window, cx);
                if library.snapshot_timer.is_none() {
                    library.start_snapshot(window, cx);
                }
                library.resume_navigation(window, cx);
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn load_comments(&mut self, cx: &mut Context<Self>) {
        let Some(selection) = &mut self.selection else {
            return;
        };
        let project = selection.project.clone();
        let path = self.projects_dir.clone();
        let load = cx
            .background_executor()
            .spawn(async move { read_comments(&path, &project) });
        self.comments_task = Some(cx.spawn(async move |library, cx| {
            let comments = load.await;
            let _ = library.update(cx, |library, cx| {
                if let Some(selection) = &mut library.selection {
                    selection.comments = Some(comments);
                    cx.notify();
                }
            });
        }));
    }

    fn save_active_file(&mut self, window: &Window, cx: &mut Context<Self>) {
        if let Some(file) = self
            .selection
            .as_ref()
            .and_then(|selection| selection.file.clone())
        {
            self.queue_save(&file, true, window, cx);
        }
    }

    fn queue_save(&mut self, file: &str, explicit: bool, window: &Window, cx: &mut Context<Self>) {
        if let Some(selection) = &mut self.selection
            && selection.tabs.iter().any(|tab| {
                tab.path == file
                    && tab
                        .editor
                        .as_ref()
                        .and_then(|editor| editor.as_ref().ok())
                        .is_some_and(|editor| {
                            editor.saved != editor.state.read(cx).value().as_ref()
                        })
            })
        {
            selection.build.invalidate();
            self.interrupt_build_for_write();
        }
        // Queue the path so later edits can share one write of the latest document.
        if let Some(queued) = self
            .save_queue
            .iter_mut()
            .find(|queued| queued.file == file)
        {
            queued.explicit |= explicit;
        } else {
            self.save_queue.push_back(SourceSave {
                file: file.to_owned(),
                explicit,
            });
        }
        self.start_next_save(window, cx);
    }

    fn start_next_save(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.busy(WriteLane::SAVE_SNAPSHOT) {
            return;
        }
        let (project, file, explicit, expected, edited) = loop {
            let Some(selection) = &mut self.selection else {
                self.save_queue.clear();
                return;
            };
            let Some(SourceSave { file, explicit }) = self.save_queue.pop_front() else {
                return;
            };
            let Some(document) = selection
                .tabs
                .iter_mut()
                .find(|tab| tab.path == file)
                .and_then(|tab| tab.editor.as_mut()?.as_mut().ok())
            else {
                continue;
            };
            let edited = document.state.read(cx).value();
            if document.saved == edited.as_ref() {
                if explicit && document.save_error.is_none() {
                    self.show_toast("File saved", false, window, cx);
                }
                continue;
            }
            document.save_error = None;
            break (
                selection.project.clone(),
                file,
                explicit,
                document.saved.clone(),
                edited.to_string(),
            );
        };
        let path = self.projects_dir.clone();
        let saved_file = file.clone();
        let save = cx.background_executor().spawn(async move {
            save_source(&path, &project, &saved_file, &expected, &edited).map(|()| edited)
        });
        self.save_task = Some(cx.spawn_in(window, async move |library, cx| {
            let result = save.await;
            let saved = result.is_ok();
            let _ = library.update_in(cx, |library, window, cx| {
                library.save_task = None;
                if result.is_err() {
                    library.save_queue.retain(|queued| queued.file != file);
                }
                if let Some(selection) = &mut library.selection {
                    if let Some(document) = selection
                        .tabs
                        .iter_mut()
                        .find(|tab| tab.path == file)
                        .and_then(|tab| tab.editor.as_mut()?.as_mut().ok())
                    {
                        match result {
                            Ok(saved) => document.saved = saved,
                            Err(error) => document.save_error = Some(error.to_string()),
                        }
                    }
                    if saved
                        && selection.tool == Some(WorkspaceTool::Comments)
                        && library.save_queue.is_empty()
                    {
                        library.load_comments(cx);
                    }
                }
                if saved {
                    if explicit {
                        library.show_toast("File saved", false, window, cx);
                    }
                    library.schedule_snapshot(window, cx);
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
    }

    fn show_toast(
        &mut self,
        message: impl Into<SharedString>,
        error: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let message = message.into();
        let duration = Duration::from_secs(if error { 6 } else { 2 });
        let now = cx.background_executor().now();
        let existing = self
            .toasts
            .iter()
            .position(|toast| toast.message == message);
        let enter_from = existing.map_or(0., |index| self.toasts[index].visibility(now));
        let height =
            existing.map_or_else(Default::default, |index| self.toasts[index].height.clone());
        let toast = Toast {
            _expiry: Self::toast_expiry(message.clone(), duration, window, cx),
            message,
            error,
            enter_at: now,
            enter_from,
            exit_at: now + duration,
            exit_from: 1.,
            height,
        };
        if let Some(index) = existing {
            self.toasts[index] = toast;
        } else {
            self.toasts.push(toast);
        }
        let active = || self.toasts.iter().filter(|toast| toast.exit_at > now);
        if active().count() > 3
            && let Some(oldest) = active().next()
        {
            let message = oldest.message.clone();
            self.dismiss_toast(&message, window, cx);
        }
        cx.notify();
    }

    fn toast_expiry(
        message: SharedString,
        hold: Duration,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        let executor = cx.background_executor();
        let wake = executor.timer(hold);
        let expiry = executor.timer(
            hold + if cx.reduce_motion() {
                Duration::ZERO
            } else {
                workspace_motion::LAYOUT_DURATION
            },
        );
        cx.spawn_in(window, async move |library, cx| {
            wake.await;
            let _ = library.update_in(cx, |_, _, cx| cx.notify());
            expiry.await;
            let _ = library.update_in(cx, |library, _, cx| {
                library.toasts.retain(|toast| toast.message != message);
                cx.notify();
            });
        })
    }

    fn dismiss_toast(&mut self, message: &SharedString, window: &Window, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();
        if cx.reduce_motion() {
            self.toasts.retain(|toast| &toast.message != message);
        } else if let Some(toast) = self
            .toasts
            .iter_mut()
            .find(|toast| &toast.message == message)
            && now < toast.exit_at
        {
            toast.exit_from = toast.visibility(now);
            toast.exit_at = now;
            toast._expiry = Self::toast_expiry(message.clone(), Duration::ZERO, window, cx);
        }
        cx.notify();
    }

    fn toast_layer(
        &self,
        window: &Window,
        palette: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let now = cx.background_executor().now();
        let mut stack_height = px(0.);
        let cards: Vec<_> = self
            .toasts
            .iter()
            .rev()
            .map(|toast| {
                let visibility = if cx.reduce_motion() {
                    if now < toast.exit_at { 1. } else { 0. }
                } else {
                    let start = if now < toast.exit_at {
                        toast.enter_at
                    } else {
                        toast.exit_at
                    };
                    if workspace_motion::layout_progress(start, now).is_some() {
                        window.request_animation_frame();
                    }
                    toast.visibility(now)
                };
                // Cards above this one follow its visible, measured height.
                let height = toast.height.clone();
                let bottom = stack_height - px(8.) * (1. - visibility);
                stack_height += (height.get() + px(6.)) * visibility;
                let status = rgb(if toast.error {
                    palette.error
                } else if Theme::global(cx).mode == ThemeMode::Dark {
                    0x40b98e
                } else {
                    0x18744f
                });
                let message = toast.message.clone();
                let close_icon = svg()
                    .path("refract/close.svg")
                    .size(px(12.))
                    .text_color(rgb(palette.sidebar_muted));
                let close = if now < toast.exit_at && visibility > 0. {
                    Button::new("dismiss-toast")
                        .cursor_pointer()
                        .ghost()
                        .with_size(gpui_component::Size::Size(px(20.)))
                        .size(px(20.))
                        .px(px(0.))
                        .accessibility_label("Dismiss notification")
                        .child(close_icon)
                        .on_click(cx.listener(move |library, _, window, cx| {
                            library.dismiss_toast(&message, window, cx);
                        }))
                        .into_any_element()
                } else {
                    div()
                        .size(px(20.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(close_icon)
                        .into_any_element()
                };
                div()
                    .id(toast.message.clone())
                    .absolute()
                    .bottom(bottom)
                    .w_full()
                    .overflow_hidden()
                    .flex()
                    .items_start()
                    .gap(px(9.))
                    .px(px(10.))
                    .py(px(7.))
                    .rounded(px(5.))
                    .border_1()
                    .border_color(rgb(palette.input_border))
                    .bg(rgb(palette.surface))
                    .shadow_md()
                    .opacity(visibility)
                    .child(
                        canvas(
                            move |bounds, window, _| {
                                if height.replace(bounds.size.height) != bounds.size.height {
                                    window.request_animation_frame();
                                }
                            },
                            |_, (), _, _| {},
                        )
                        .absolute()
                        .inset_0(),
                    )
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .bottom_0()
                            .left_0()
                            .w(px(3.))
                            .bg(status),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .w(px(10.))
                            .text_center()
                            .text_color(status)
                            .child(if toast.error { "!" } else { "\u{2713}" }),
                    )
                    .child(div().flex_1().min_w_0().child(toast.message.clone()))
                    .child(
                        div()
                            .id("toast-dismiss-target")
                            .debug_selector(|| format!("dismiss-toast/{}", toast.message))
                            .flex_shrink_0()
                            .child(close),
                    )
            })
            .collect();
        div()
            .absolute()
            .right(px(16.))
            .bottom(px(16.))
            .w(px(310.).min(window.viewport_size().width - px(32.)))
            .children(cards.into_iter().rev())
    }

    fn schedule_snapshot(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.snapshot_needed = true;
        let delay = cx.background_executor().timer(Duration::from_secs(3));
        self.snapshot_timer = Some(cx.spawn_in(window, async move |library, cx| {
            delay.await;
            let _ = library.update_in(cx, |library, window, cx| {
                library.snapshot_timer = None;
                library.start_snapshot(window, cx);
            });
        }));
    }

    fn start_snapshot(&mut self, window: &Window, cx: &mut Context<Self>) {
        if !self.snapshot_needed || self.busy(WriteLane::SAVE_SNAPSHOT) {
            return;
        }
        let Some(selection) = &self.selection else {
            return;
        };
        let project = selection.project.clone();
        let path = self.projects_dir.clone();
        self.snapshot_needed = false;
        self.snapshot_timer = None;
        let snapshot = cx.background_executor().spawn(async move {
            snapshot_project(&path, &project)?;
            list_versions(&path, &project)
        });
        self.snapshot_task = Some(cx.spawn_in(window, async move |library, cx| {
            let result = snapshot.await;
            let _ = library.update_in(cx, |library, window, cx| {
                library.snapshot_task = None;
                if let Some(selection) = &mut library.selection {
                    selection.versions = Some(result);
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
    }

    fn resume_navigation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.start_pending_project_setting(window, cx);
        loop {
            if self.busy(WriteLane::NAVIGATION) || (self.preparing_exit() && !self.ready_to_exit())
            {
                break;
            }
            let Some(navigation) = self.pending_navigations.pop_front() else {
                break;
            };
            let closing_window = navigation.exits();
            self.dispatch_navigation(navigation, window, cx);
            if closing_window {
                return;
            }
        }
        if self.pending_navigations.is_empty() {
            self.start_queued_build(window, cx);
        }
    }

    /// Schedule clearing of finished landing/reorder motions. The timer
    /// re-checks the same finished predicates render used to apply inline;
    /// a newer motion is left alone because it is not finished yet.
    pub(crate) fn schedule_landing_expiry(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The longest landing motion runs 240 ms (layout motions: 200 ms);
        // fire just after every motion has finished so the finished
        // predicates in `clear_finished_landings` hold.
        let expiry = cx.background_executor().timer(Duration::from_millis(245));
        cx.spawn_in(window, async move |library, cx| {
            expiry.await;
            let _ = library.update_in(cx, |library, _, cx| {
                if library.clear_finished_landings(cx) {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn clear_finished_landings(&mut self, cx: &App) -> bool {
        let now = cx.background_executor().now();
        let mut cleared = false;
        if self.selection.is_some()
            || self
                .catalog
                .project_landing
                .as_ref()
                .is_some_and(|landing| cx.reduce_motion() || landing.finished(now))
        {
            cleared |= self.catalog.project_landing.take().is_some();
        }
        if self.selection.is_some()
            || self.catalog.folder_landing.as_ref().is_some_and(|landing| {
                cx.reduce_motion()
                    || workspace_motion::layout_progress(landing.start, now).is_none()
            })
        {
            cleared |= self.catalog.folder_landing.take().is_some();
        }
        if let Some(selection) = &mut self.selection {
            if selection
                .entry_reorder
                .as_ref()
                .is_some_and(|reorder| cx.reduce_motion() || reorder.progress(now).is_none())
            {
                selection.entry_reorder = None;
                cleared = true;
            }
            if selection
                .entry_landing
                .as_ref()
                .is_some_and(|(motion, _, _)| cx.reduce_motion() || motion.finished(now))
            {
                selection.entry_landing = None;
                cleared = true;
            }
        }
        cleared
    }

    fn ready_to_exit(&self) -> bool {
        self.projects.is_some()
            && self.project_library_task.is_none()
            && self.settings.ready_to_exit()
    }

    fn has_unsaved_changes(&self, navigation: &Navigation, cx: &App) -> bool {
        self.selection.as_ref().is_some_and(|selection| {
            selection.tabs.iter().any(|tab| {
                if let Navigation::CloseFile(file) = navigation
                    && tab.path != *file
                {
                    return false;
                }
                tab.editor
                    .as_ref()
                    .and_then(|editor| editor.as_ref().ok())
                    .is_some_and(|document| {
                        document.state.read(cx).value().as_ref() != document.saved.as_str()
                    })
            })
        })
    }

    fn request_navigation(
        &mut self,
        navigation: Navigation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.preparing_exit() {
            // An exit is already pending: queue behind it instead of
            // dropping or overwriting either request.
            self.queue_navigation(navigation);
            return;
        }
        self.dispatch_navigation(navigation, window, cx);
    }

    fn dispatch_navigation(
        &mut self,
        navigation: Navigation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.discard_prompt.is_some()
            || self.project_action_prompt.is_some()
            || self.entry_delete_prompt.is_some()
            || (self.busy(WriteLane::DRAFTS_ONLY) && !navigation.exits())
        {
            return;
        }
        if navigation.exits() {
            self.settings.prepare_exit();
        }
        if (self.build_task.is_some() || self.sync_task.is_some())
            && !matches!(navigation, Navigation::CloseFile(_))
        {
            self.stop_build();
            self.queue_navigation(navigation);
            return;
        }
        if self.busy(WriteLane::NAVIGATION_QUEUE) || navigation.exits() && !self.ready_to_exit() {
            self.queue_navigation(navigation);
            return;
        }
        if !matches!(navigation, Navigation::CloseFile(_))
            && (self.snapshot_needed || self.snapshot_task.is_some())
        {
            self.queue_navigation(navigation);
            self.start_snapshot(window, cx);
            return;
        }
        if !self.has_unsaved_changes(&navigation, cx) {
            self.navigate(navigation, window, cx);
            return;
        }
        let answer = prompt_view::open(
            window,
            cx,
            "Discard unsaved changes?",
            Some(
                "Refract couldn’t save these changes. You can return to the editor to keep your draft.",
            ),
            "Discard changes",
            Some("Keep editing"),
        );
        self.discard_prompt = Some(cx.spawn_in(window, async move |library, cx| {
            let should_discard = answer.recv().await.unwrap_or(false);
            let _ = library.update_in(cx, |library, window, cx| {
                library.discard_prompt = None;
                if should_discard {
                    if library.save_task.is_some() {
                        library.queue_navigation(navigation);
                    } else {
                        library.navigate(navigation, window, cx);
                    }
                }
            });
        }));
    }

    fn navigate(&mut self, navigation: Navigation, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(&navigation, Navigation::CloseFile(_)) {
            let saved = self.flush_chat_draft(cx);
            if !saved && navigation.exits() {
                let _ = prompt_view::open(
                    window,
                    cx,
                    "Refract could not finish closing safely.",
                    Some("Refract couldn’t save your chat draft. Try again before closing."),
                    "Return to Refract",
                    None,
                );
                return;
            }
        }
        if navigation.exits() {
            if let Err(error) = save_window_maximized(&self.profile, window.is_maximized()) {
                eprintln!("Couldn't save the Refract window state: {error}");
            }
        }
        match navigation {
            Navigation::CloseFile(file) => self.close_file(&file, window, cx),
            Navigation::Projects => self.return_to_projects(window, cx),
            Navigation::CloseWindow => window.remove_window(),
            Navigation::RestartForUpdate => self.launch_prepared_update(window, cx),
        }
    }

    fn open_comment(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(comment) = self
            .selection
            .as_ref()
            .and_then(|selection| selection.comments.as_ref()?.as_ref().ok())
            .and_then(|comments| comments.iter().find(|comment| comment.id == id))
            .cloned()
        else {
            return;
        };
        let file = comment.file.replace('\\', "/");
        self.reveal_workspace_pane(Pane::Editor, window, cx);
        self.open_file(file.clone(), window, cx);
        let Some(selection) = &mut self.selection else {
            return;
        };
        let tab = selection.tabs.iter().find(|tab| tab.path == file);
        if let Some(Ok(editor)) = tab.and_then(|tab| tab.editor.as_ref()) {
            selection.comment_status = Self::jump_to_comment(&editor.state, &comment, window, cx);
        } else {
            selection.pending_comment = Some(comment);
        }
        cx.notify();
    }

    fn jump_to_comment(
        editor: &Entity<EditorState>,
        comment: &Comment,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<&'static str> {
        let position = comment.source_position(editor.read(cx).value().as_ref());
        editor.update(cx, |editor, cx| {
            if let Some((line, column)) = position {
                editor.set_cursor_position(
                    gpui_component::input::Position::new(line, column),
                    window,
                    cx,
                );
            } else {
                editor.focus(window, cx);
            }
        });
        (position.is_none() && !comment.quote.is_empty())
            .then_some("The comment’s original selection is unavailable in this file.")
    }
}

static REFRACT_LOGO: LazyLock<Arc<RenderImage>> = LazyLock::new(|| {
    asset_image::decode(
        include_bytes!("../../resources/logo.png").to_vec(),
        refract_native::file_preview::ImageKind::Png,
    )
    .expect("the bundled Refract logo is a valid PNG")
});

#[derive(Clone, Copy)]
struct Palette {
    canvas: u32,
    library: u32,
    sidebar: u32,
    surface: u32,
    text: u32,
    muted: u32,
    sidebar_muted: u32,
    border: u32,
    input_border: u32,
    form_border: u32,
    hover: u32,
    selection: u32,
    message: u32,
    accent: u32,
    accent_hover: u32,
    focus: u32,
    shadow: u32,
    error: u32,
    error_surface: u32,
    warning: u32,
    warning_surface: u32,
}

fn project_tile_height(grid: bool) -> gpui::Pixels {
    px(if grid { 170. } else { 85. })
}

const DESKTOP_SCROLLBAR_WIDTH: gpui::Pixels = px(10.);

fn desktop_scrollbar(handle: &(impl ScrollbarHandle + Clone), palette: Palette) -> Scrollbar {
    Scrollbar::new(handle)
        .mode(ScrollbarMode::Always)
        .styles(|styles| {
            styles
                .track(|track| {
                    track
                        .width(DESKTOP_SCROLLBAR_WIDTH)
                        .bg(gpui::transparent_black())
                })
                .thumb(|thumb| {
                    thumb
                        .bg(rgb(palette.input_border))
                        .width(px(6.))
                        .inset(px(2.))
                        .radius(px(3.))
                })
        })
}

impl Palette {
    fn for_theme(cx: &App) -> Self {
        match Theme::global(cx).mode {
            ThemeMode::Dark => Self {
                canvas: 0x0a0a0a,
                library: 0x000000,
                sidebar: 0x000000,
                surface: 0x111111,
                text: 0xf5f5f5,
                muted: 0x818181,
                sidebar_muted: 0xa3a3a3,
                border: 0x191919,
                input_border: 0x1e1e1e,
                form_border: 0x646464,
                hover: 0x141414,
                selection: 0x1a1b1b,
                message: 0x141414,
                accent: 0x346bf1,
                accent_hover: 0x3061d9,
                focus: 0x79a8ff,
                shadow: 0x00000066,
                error: 0xff6467,
                error_surface: 0x301214,
                warning: 0xffb900,
                warning_surface: 0x312108,
            },
            ThemeMode::Light => Self {
                canvas: 0xfcfcfc,
                library: 0xfcfcfc,
                sidebar: 0xfafafa,
                surface: 0xffffff,
                text: 0x27272a,
                muted: 0x71717b,
                sidebar_muted: 0x71717b,
                border: 0xe4e4e7,
                input_border: 0xd4d4d8,
                form_border: 0xd4d4d8,
                hover: 0xf4f4f5,
                selection: 0xf4f4f5,
                message: 0xf4f4f5,
                accent: 0x1b4ed8,
                accent_hover: 0x3160db,
                focus: 0x1b4ed8,
                shadow: 0x00000014,
                error: 0xc10007,
                error_surface: 0xfcebec,
                warning: 0xbb4d00,
                warning_surface: 0xfcf4e8,
            },
        }
    }
}

impl Render for Library {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = Palette::for_theme(cx);
        // Pure projection: expired landing/reorder motions are cleared by
        // expiry timers scheduled when they start (see
        // `schedule_landing_expiry`), thumbnails refresh on tree-change
        // completions, and the PDF preview hides on pane-visibility events.
        if let Some(selection) = &self.selection
            && let Some(reorder) = &selection.entry_reorder
            && !cx.reduce_motion()
            && reorder.progress(cx.background_executor().now()).is_some()
        {
            window.request_animation_frame();
        }
        let view = match &self.selection {
            Some(selection) => self
                .workspace(selection, window, palette, cx)
                .into_any_element(),
            None => self.projects(window, palette, cx).into_any_element(),
        };
        let now = cx.background_executor().now();
        let entry_landing = self
            .selection
            .as_ref()
            .and_then(|selection| selection.entry_landing.as_ref())
            .map(|(motion, bounds, _)| {
                div()
                    .absolute()
                    .inset_0()
                    .child(motion.render(window, now, *bounds))
            });
        let root = Self::find_shortcuts(cx)
            .id("library")
            .track_focus(&self.focus_handle)
            .capture_key_down(cx.listener(|library, event: &gpui::KeyDownEvent, _, cx| {
                let modifiers = event.keystroke.modifiers;
                if !library.keyboard_focus
                    && !(modifiers.control || modifiers.alt || modifiers.platform)
                {
                    library.keyboard_focus = true;
                    cx.notify();
                }
            }))
            .capture_any_mouse_up(
                cx.listener(|library, event: &gpui::MouseUpEvent, window, cx| {
                    if event.button == gpui::MouseButton::Left {
                        library.queue_file_drag_return(window, cx);
                    }
                }),
            )
            .capture_any_mouse_down(cx.listener(|library, _, _, cx| {
                if library.keyboard_focus {
                    library.keyboard_focus = false;
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|library, _: &SaveSource, window, cx| {
                library.save_active_file(window, cx)
            }))
            .size_full()
            .relative()
            .flex()
            .bg(rgb(if self.selection.is_some() {
                palette.canvas
            } else {
                palette.library
            }))
            .text_color(rgb(palette.text))
            .text_size(px(13.))
            .line_height(gpui::DefiniteLength::Fraction(1.5))
            .child(view)
            .children(entry_landing)
            .when(!self.toasts.is_empty(), |root| {
                root.child(self.toast_layer(window, palette, cx))
            })
            .children(self.entry_menu_layer(palette, cx))
            .children(self.model_menu_layer(window))
            .when(self.settings.dialog_open(), |root| {
                root.child(div().absolute().inset_0().bg(gpui::rgba(0x00000066)))
            });
        #[cfg(windows)]
        let root = root
            .relative()
            .children(window_chrome::overlay(window, self.selection.is_none()));
        div().size_full().child(root).children(
            self.settings
                .title_controls
                .as_ref()
                .and_then(|controls| controls.menu.clone()),
        )
    }
}

impl Library {
    fn projects(
        &self,
        window: &Window,
        palette: Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let query = self.project_query.read(cx).value().to_lowercase();
        let preview = self.project_drop_preview(&query, window, cx);
        let width = f32::from(window.viewport_size().width);
        let narrow = width <= 800.;
        let (padding, vertical_padding) = if narrow {
            (18., 24.)
        } else if WorkspaceLayout::compact(width) {
            (28., 28.)
        } else {
            ((width * 0.05).clamp(24., 80.), 44.)
        };
        let scroll = &self.project_scroll;
        let reserve_gutter = !cfg!(target_os = "macos") && scroll.max_offset().y > px(0.);
        let gutter = if reserve_gutter {
            DESKTOP_SCROLLBAR_WIDTH
        } else {
            px(0.)
        };
        let columns = (((width - padding * 2. - f32::from(gutter)).min(1120.) + 16.) / 256.)
            .floor()
            .max(1.) as u16;
        self.project_card_bounds.measured.borrow_mut().clear();
        let page = div()
            .on_children_prepainted({
                let scroll = scroll.clone();
                move |_, window, app| {
                    let needs_gutter = !cfg!(target_os = "macos") && scroll.max_offset().y > px(0.);
                    if needs_gutter != reserve_gutter {
                        window.defer(app, |window, _| window.refresh());
                    }
                }
            })
            .size_full()
            .id("projects")
            .test_support()
            .overflow_y_scroll()
            .track_scroll(scroll)
            .on_drag_move(cx.listener(
                |_, _: &gpui::DragMoveEvent<project_drag::ProjectDrag>, _, cx| cx.notify(),
            ))
            .on_drop(
                cx.listener(|library, drag: &project_drag::ProjectDrag, window, cx| {
                    library.finish_project_drag(drag, window, cx);
                }),
            )
            .on_drag_move(cx.listener(
                |_, _: &gpui::DragMoveEvent<project_folders_view::FolderDrag>, _, cx| cx.notify(),
            ))
            .on_drop(cx.listener(
                |library, drag: &project_folders_view::FolderDrag, window, cx| {
                    library.finish_folder_drag(drag, window, cx);
                },
            ))
            .capture_any_mouse_down(cx.listener(|library, event: &gpui::MouseDownEvent, _, _| {
                if event.button == gpui::MouseButton::Left {
                    for slide in library.catalog.folder_slides.get_mut().values_mut() {
                        slide.hold();
                    }
                }
            }))
            .capture_any_mouse_up(cx.listener(|library, event: &gpui::MouseUpEvent, _, cx| {
                if event.button == gpui::MouseButton::Left {
                    library.resume_project_folder_slide(cx);
                }
            }))
            .on_mouse_up_out(
                gpui::MouseButton::Left,
                cx.listener(|library, _, _, cx| library.resume_project_folder_slide(cx)),
            )
            .text_size(px(13.))
            .on_click(cx.listener(|library, _, _, cx| library.dismiss_project_menu(cx)));
        let content = div()
            .w_full()
            .max_w(px(1120.))
            .mx_auto()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(24.))
                    .mb(px(20.))
                    .child(img(REFRACT_LOGO.clone()).size(px(50.)).rounded(px(14.)))
                    .child(
                        div()
                            .text_size(px(32.))
                            .line_height(px(48.))
                            .font_weight(FontWeight::BOLD)
                            .child("Refract"),
                    ),
            )
            .child(
                div()
                    .text_size(px(28.))
                    .line_height(px(42.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(tracked_label::tracked_label(
                        "Your projects",
                        if cfg!(windows) { -0.037 } else { -0.025 },
                    )),
            )
            .child(
                div()
                    .flex()
                    .justify_end()
                    .mb(px(11.))
                    .child(self.create_project_button("new-project", "New project", palette, cx)),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(6.))
                    .border_y_1()
                    .border_color(rgb(palette.border))
                    .py(px(16.))
                    .child(self.project_search_field(palette))
                    .child(div().flex_1())
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap(px(6.))
                            .child(self.catalog.sort_control(palette))
                            .child(self.project_view_switch(window, palette, cx))
                            .child(self.project_library_icon_actions(palette, cx))
                            .child(self.deleted_projects_button(palette, cx)),
                    ),
            )
            .child(match &self.projects {
                Some(Ok(projects))
                    if !projects.is_empty() || !self.catalog.folders.names.is_empty() =>
                {
                    let projects = self.catalog.visible_projects(projects, &query);
                    let folders =
                        self.project_folder_rows(&projects, &query, !narrow, columns, palette, window, preview.as_ref(), cx);
                    let empty = projects.is_empty() && folders.is_empty();
                    div()
                        .when(empty, |content| {
                            content.child(self.no_project_matches(palette, cx))
                        })
                        .when(!empty, |content| {
                            content
                                .when(!self.catalog.is_grid(), |content| {
                                    content.child(
                                        div()
                                            .px(px(14.))
                                            .py(px(10.))
                                            .flex()
                                            .border_b_1()
                                            .border_color(rgb(palette.border))
                                            .text_size(px(11.))
                                            .line_height(px(16.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(palette.muted))
                                            .child(
                                                div().flex_1().child(tracked_label::tracked_label(
                                                    "NAME", 0.07,
                                                )),
                                            )
                                            .when(!narrow, |header| {
                                                header.child(
                                                    div()
                                                        .debug_selector(|| {
                                                            "project-created-header".into()
                                                        })
                                                        .w(px(PROJECT_DATE_WIDTH))
                                                        .flex_none()
                                                        .mr(px(PROJECT_ACTIONS_GAP
                                                            + project_management_view::PROJECT_ACTIONS_SIZE))
                                                        .child(tracked_label::tracked_label(
                                                            "CREATED", 0.07,
                                                        )),
                                                )
                                            }),
                                    )
                                })
                                .child(
                                    div()
                                        .id("project-list")
                                        .relative()
                                        .child({
                                            let bounds = self.catalog.project_drop_area.clone();
                                            gpui::canvas(
                                                move |area, _, _| bounds.set(area),
                                                |_, (), _, _| {},
                                            )
                                            .absolute()
                                            .inset_0()
                                        })
                                        .track_focus(&self.project_list_fade.focus)
                                        .when_some(
                                            self.project_list_fade.frame(window, cx),
                                            |list, opacity| list.opacity(opacity),
                                        )
                                        .when(self.catalog.is_grid(), |list| {
                                            list.grid().grid_cols(columns).gap(px(16.)).pt(px(16.))
                                        })
                                        .children(folders)
                                        .children(self.project_scope_rows(
                                            &projects,
                                            None,
                                            !query.is_empty(),
                                            !narrow,
                                            None,
                                            preview.as_ref(),
                                            palette,
                                            cx,
                                        )),
                                )
                        })
                }
                Some(Ok(_)) => {
                    div()
                        .py_6()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap_3()
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child("Make space for your ideas"),
                        )
                        .child(div().text_color(rgb(palette.muted)).child(
                            "Create your first project to start writing and compiling LaTeX.",
                        ))
                        .child(self.create_project_button(
                            "start-project",
                            "Start from Scratch",
                            palette,
                            cx,
                        ))
                }
                None => div()
                    .py_6()
                    .text_color(rgb(palette.muted))
                    .child("Loading projects…"),
                Some(Err(error)) => div()
                    .py_6()
                    .text_color(rgb(palette.muted))
                    .child(format!("Couldn’t read projects: {error}")),
            });
        div()
            .relative()
            .size_full()
            .child(
                page.child(
                    div()
                        .w_full()
                        .pl(px(padding))
                        .pr(px(padding) + gutter)
                        .pt(px(WORKSPACE_HEADER_HEIGHT + vertical_padding))
                        .pb(px(vertical_padding))
                        .child(content),
                ),
            )
            .child(desktop_scrollbar(scroll, palette).axis(ScrollbarAxis::Vertical))
    }

    fn project_search_field(&self, palette: Palette) -> impl IntoElement {
        div()
            .debug_selector(|| "project-search".into())
            .w(px(280.))
            .max_w_full()
            .rounded_lg()
            .hover(move |style| style.bg(rgb(palette.selection)))
            .child(
                Input::new(&self.project_query)
                    .aria_label("Search projects")
                    .appearance(false)
                    .tab_index(1)
                    .text_size(px(13.))
                    .font_weight(FontWeight::MEDIUM)
                    .h(px(36.))
                    .prefix(
                        svg()
                            .path("refract/search.svg")
                            .size(px(18.))
                            .text_color(rgb(palette.muted)),
                    ),
            )
    }

    fn no_project_matches(&self, palette: Palette, cx: &Context<Self>) -> impl IntoElement {
        div()
            .py_6()
            .flex()
            .flex_col()
            .items_center()
            .gap_2()
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("No projects found"),
            )
            .child(
                div()
                    .text_color(rgb(palette.muted))
                    .child("Try a different search or clear your filter."),
            )
            .child(workspace_tools::tool_button(
                "clear-project-search",
                "Clear search",
                false,
                palette,
                cx,
                |library, window, cx| {
                    library.project_query.update(cx, |input, cx| {
                        input.set_value("", window, cx);
                        input.focus(window, cx);
                    });
                    cx.notify();
                },
            ))
    }

    fn project_view_switch(
        &self,
        window: &Window,
        palette: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let position = if let Some(position) = self.project_view_slide_position(window, cx) {
            window.request_animation_frame();
            position
        } else if self.catalog.is_grid() {
            1.
        } else {
            0.
        };
        if let Some(slide) = self.project_view_slide.get() {
            self.project_card_bounds
                .rendered_mix
                .set(slide.cards_fraction(cx.background_executor().now()));
        }
        let offset = position * (PROJECT_VIEW_WIDTH + PROJECT_VIEW_GAP);
        div()
            .p(px(2.))
            .border_1()
            .border_color(rgb(palette.border))
            .rounded_md()
            .child(
                div()
                    .relative()
                    .flex()
                    .gap(px(PROJECT_VIEW_GAP))
                    .child(
                        div()
                            .id("project-view-highlight")
                            .debug_selector(|| "project-view-highlight".into())
                            .absolute()
                            .top(px(0.))
                            .left(px(offset))
                            .w(px(PROJECT_VIEW_WIDTH))
                            .h(px(PROJECT_VIEW_HEIGHT))
                            .rounded_md()
                            .border_1()
                            .border_color(rgb(palette.input_border))
                            .bg(rgb(palette.surface))
                            .shadow_sm(),
                    )
                    .child(self.view_toggle(false, "List", palette, cx))
                    .child(self.view_toggle(true, "Grid", palette, cx)),
            )
    }

    fn view_toggle(
        &self,
        grid: bool,
        label: &'static str,
        palette: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        div()
            .id(label)
            .role(gpui::Role::Button)
            .aria_label(if grid { "Grid view" } else { "List view" })
            .aria_toggled(if self.catalog.is_grid() == grid {
                gpui::Toggled::True
            } else {
                gpui::Toggled::False
            })
            .debug_selector(|| label.to_owned())
            .tab_index(1)
            .cursor_pointer()
            .rounded_md()
            .border_1()
            .border_color(gpui::transparent_black())
            .w(px(PROJECT_VIEW_WIDTH))
            .h(px(PROJECT_VIEW_HEIGHT))
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(12.))
            .text_color(rgb(palette.muted))
            .focus_visible(move |style| style.border_color(rgb(palette.muted)))
            .hover(move |style| style.text_color(rgb(palette.text)))
            .when(self.catalog.is_grid() == grid, |button| {
                button.text_color(rgb(palette.text))
            })
            .child(label)
            .on_click(cx.listener(move |library, _, window, cx| {
                library.change_library_view(grid, window, cx);
            }))
            .on_key_down(
                cx.listener(move |library, event: &gpui::KeyDownEvent, window, cx| {
                    if event.keystroke.key == "enter" || event.keystroke.key == "space" {
                        library.change_library_view(grid, window, cx);
                    }
                }),
            )
    }

    fn resume_project_folder_slide(&mut self, cx: &mut Context<Self>) {
        let mut resumed = false;
        for slide in self.catalog.folder_slides.get_mut().values_mut() {
            resumed |= slide.resume(cx);
        }
        if resumed {
            cx.notify();
        }
    }

    fn project_view_slide_position(&self, window: &Window, cx: &App) -> Option<f32> {
        let slide = self.project_view_slide.get()?;
        if !cx.reduce_motion()
            && window.is_visible()
            && slide.grid == self.catalog.is_grid()
            && let Some(progress) =
                workspace_motion::layout_progress(slide.start, cx.background_executor().now())
        {
            return Some(slide.highlight_from + (slide.target() - slide.highlight_from) * progress);
        }
        self.project_view_slide.set(None);
        None
    }

    fn change_library_view(&mut self, grid: bool, window: &Window, cx: &mut Context<Self>) {
        if self.catalog.is_grid() != grid {
            self.catalog.folder_slides.get_mut().clear();
            let slide = if !cx.reduce_motion() && window.is_visible() {
                let now = cx.background_executor().now();
                let previous = if grid { 0. } else { 1. };
                let cards_from = self
                    .project_view_slide
                    .get()
                    .map_or(previous, |_| self.project_card_bounds.rendered_mix.get());
                let highlight_from = self
                    .project_view_slide_position(window, cx)
                    .unwrap_or(previous);
                Some(ProjectViewSlide {
                    start: now,
                    highlight_from,
                    cards_from,
                    grid,
                })
            } else {
                None
            };
            self.project_view_slide.set(slide);
            self.project_card_origins.clear();
            if slide.is_some() {
                self.project_card_origins =
                    std::mem::take(&mut *self.project_card_bounds.measured.borrow_mut());
            }
            self.project_list_fade.restart(window, cx);
            self.set_library_grid(grid, cx);
        }
    }

    fn project_row(
        &self,
        project: &Project,
        show_date: bool,
        folder_expanded: Option<bool>,
        palette: Palette,
        cx: &Context<Self>,
    ) -> AnyElement {
        let card = self.project_card(project, show_date, folder_expanded, None, palette, cx);
        if folder_expanded == Some(false) {
            return card;
        }
        let key = CardKey::Project(project.id.clone());
        let motion = self
            .project_card_motion(&key)
            .map(|(progress, morph, from)| {
                (
                    progress,
                    from,
                    MovingCard::Project(self.project_card(
                        project,
                        show_date,
                        folder_expanded,
                        Some(morph),
                        palette,
                        cx,
                    )),
                )
            });
        TransitioningCard {
            key,
            card,
            motion,
            geometry: self.project_card_bounds.clone(),
            scroll: self.project_scroll.clone(),
        }
        .into_any_element()
    }

    fn project_card_motion(
        &self,
        key: &CardKey,
    ) -> Option<(ProjectCardMorph, ProjectCardMorph, Bounds<Pixels>)> {
        let slide = self.project_view_slide.get()?;
        let from = *self.project_card_origins.get(key)?;
        let mix = self.project_card_bounds.rendered_mix.get();
        let (progress, morph) = ProjectCardMorph::between(slide.cards_from, mix, slide.target());
        Some((progress, morph, from))
    }

    fn project_card(
        &self,
        project: &Project,
        show_date: bool,
        folder_expanded: Option<bool>,
        transition: Option<ProjectCardMorph>,
        palette: Palette,
        cx: &Context<Self>,
    ) -> AnyElement {
        let grid = self.catalog.is_grid();
        let interactive = folder_expanded.unwrap_or(true);
        let date = project
            .created
            .as_deref()
            .and_then(|created| chrono::DateTime::parse_from_rfc3339(created).ok())
            .map(|created| {
                created
                    .with_timezone(&chrono::Local)
                    .format("%-m/%-d/%Y")
                    .to_string()
            });

        let resting_list = transition.is_none() && !grid;
        let resting_grid = transition.is_none() && grid;
        let content = transition
            .map(|morph| ProjectCardContent::new(morph, show_date, folder_expanded.is_some()));
        let vertical = transition.map_or(if grid { 1. } else { 0. }, |morph| morph.vertical);
        let thumbnail = self.thumbnails.image(&project.id, vertical, palette);
        let has_thumbnail = thumbnail.is_some();
        let icon_height = if has_thumbnail {
            48. + 12. * vertical
        } else {
            50.
        };
        let project_icon = thumbnail
            .map(IntoElement::into_any_element)
            .unwrap_or_else(|| {
                div()
                    .flex()
                    .flex_none()
                    .justify_center()
                    .items_center()
                    .w(px(40.))
                    .h(px(50.))
                    .rounded(px(4.))
                    .border_1()
                    .border_color(rgb(palette.input_border))
                    .bg(rgb(palette.surface))
                    .text_color(rgb(palette.muted))
                    .font_family(monospace_font())
                    .text_size(px(9.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("TEX")
                    .into_any_element()
            });

        let row = div()
            .id(SharedString::from(project.id.clone()))
            .flex()
            .rounded_lg()
            .border_b_1()
            .border_color(rgb(palette.border))
            .when(transition.is_none(), |row| {
                row.min_h(project_tile_height(grid))
            })
            .when(resting_list, |row| {
                row.items_center()
                    .gap(px(16.))
                    .px(px(14.))
                    // Account for the folder panel's right border in the Created column.
                    .when(folder_expanded.is_some(), |row| row.pr(px(13.)))
                    .py(px(12.))
            })
            .when(resting_grid, |row| {
                row.relative()
                    .flex_col()
                    .justify_between()
                    .gap(px(20.))
                    .p(px(20.))
                    .border_1()
                    .bg(rgb(palette.surface))
            })
            .when_some(transition, |row, morph| {
                let mut row = row
                    .size_full()
                    .relative()
                    .overflow_hidden()
                    .bg(gpui::Hsla::from(rgb(palette.surface)).opacity(morph.horizontal));
                let edge = Some(px(morph.horizontal).into());
                let border = &mut row.style().border_widths;
                border.top = edge;
                border.left = edge;
                border.right = edge;
                row
            })
            .child(
                div()
                    .flex()
                    .min_w(px(0.))
                    .when(resting_grid, |body| body.w_full().flex_none().gap(px(16.)))
                    .when(resting_list, |body| body.flex_1().gap(px(14.)))
                    .when_some(content.as_ref(), |body, layout| {
                        layout.body(body, icon_height)
                    })
                    .items_center()
                    .child(
                        div()
                            .id(SharedString::from(format!("project-icon/{}", project.id)))
                            .test_support()
                            .flex_none()
                            .when(has_thumbnail && !resting_list, |icon| icon.self_start())
                            .child(project_icon),
                    )
                    .child(
                        div()
                            .min_w(px(0.))
                            .flex()
                            .flex_1()
                            .flex_col()
                            .when(transition.is_some(), |name| name.max_h_full())
                            .child(
                                div()
                                    .id(SharedString::from(format!("project-title/{}", project.id)))
                                    .test_support()
                                    .when(!resting_grid && vertical <= 0.5, |name| name.truncate())
                                    .when(transition.is_some(), |name| {
                                        name.min_h(px(0.)).overflow_hidden()
                                    })
                                    .text_size(px(14.))
                                    .line_height(px(21.))
                                    .font_weight(FontWeight(550.))
                                    .child(project.name.clone()),
                            )
                            .when(grid || transition.is_some(), |name| {
                                name.child(
                                    div()
                                        .mt(px(6.))
                                        .when(transition.is_some(), |hint| {
                                            hint.mt(px(6. * vertical))
                                                .h(px(18. * vertical))
                                                .flex_shrink_0()
                                                .overflow_hidden()
                                                .opacity(vertical)
                                        })
                                        .text_size(px(12.))
                                        .line_height(px(18.))
                                        .text_color(rgb(palette.muted))
                                        .child("Open project →"),
                                )
                            }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(PROJECT_ACTIONS_GAP))
                    .when(resting_grid, |footer| footer.w_full().justify_between())
                    .when_some(content.as_ref(), |footer, layout| layout.footer(footer))
                    .id(SharedString::from(format!("project-footer/{}", project.id)))
                    .test_support()
                    .when_some(content.as_ref(), |footer, layout| {
                        footer.child(
                            div()
                                .flex_basis(px(0.))
                                .flex_grow(1. - layout.footer_spread()),
                        )
                    })
                    .when(show_date, |footer| {
                        footer.child(
                            div()
                                .debug_selector(|| format!("project-created-{}", project.id))
                                .id(SharedString::from(format!(
                                    "project-created-{}",
                                    project.id
                                )))
                                .test_support()
                                .when(resting_list, |date| {
                                    date.w(px(PROJECT_DATE_WIDTH)).flex_none()
                                })
                                .when_some(transition, |date, morph| {
                                    date.w(morph.date_width()).flex_none()
                                })
                                .text_size(px(12.))
                                .line_height(px(18.))
                                .text_color(rgb(palette.muted))
                                .children(date),
                        )
                    })
                    .when(show_date, |footer| {
                        footer.when_some(content.as_ref(), |footer, layout| {
                            footer.child(
                                div()
                                    .min_w(px(PROJECT_ACTIONS_GAP))
                                    .flex_basis(px(PROJECT_ACTIONS_GAP))
                                    .flex_grow(layout.footer_spread()),
                            )
                        })
                    })
                    .when(interactive, |footer| {
                        footer.child(self.project_actions(project, palette, cx))
                    })
                    .when(!interactive, |footer| {
                        footer.child(Self::project_actions_icon(palette))
                    })
                    .when(!show_date, |footer| {
                        footer.when_some(content.as_ref(), |footer, layout| {
                            footer.child(div().flex_basis(px(0.)).flex_grow(layout.footer_spread()))
                        })
                    }),
            );
        if !interactive {
            return row.into_any_element();
        }

        let keyboard_project = project.clone();
        let click_project = project.clone();
        let accessible_project = project.clone();
        let accessible_library = cx.weak_entity();
        let drag_library = cx.weak_entity();
        row.on_drag(
            project_drag::ProjectDrag::new(project, self.thumbnails.preview(&project.id), palette),
            move |drag, offset, _, cx| {
                let view = drag.lift(offset, cx.background_executor().now(), !cx.reduce_motion());
                let lift = std::rc::Rc::downgrade(&view.lift);
                let preview = cx.new(|_| view);
                let _ = drag_library.update(cx, |library, cx| {
                    library.catalog.project_lift = lift;
                    library.catalog.project_drop_slot.set(None);
                    library.catalog.project_landing = None;
                    cx.notify();
                });
                preview
            },
        )
        .test_support()
        .role(gpui::Role::Button)
        .aria_label(format!("Open {}", project.name))
        .track_focus(&self.project_focus[&project.id].open)
        .cursor(grab_cursor())
        .when(self.keyboard_focus, |row| {
            row.focus(move |style| style.border_color(rgb(palette.focus)))
        })
        .hover(move |style| style.bg(rgb(palette.selection)))
        .on_click(
            cx.listener(move |library, event: &gpui::ClickEvent, window, cx| {
                library.keyboard_focus = event.is_keyboard();
                library.open_project(click_project.clone(), window, cx);
            }),
        )
        .on_a11y_action(gpui::accesskit::Action::Click, move |_, window, app| {
            let _ = accessible_library.update(app, |library, cx| {
                library.keyboard_focus = true;
                library.open_project(accessible_project.clone(), window, cx);
            });
        })
        .on_key_down(
            cx.listener(move |library, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key == "enter" || event.keystroke.key == "space" {
                    library.open_project(keyboard_project.clone(), window, cx);
                }
            }),
        )
        .into_any_element()
    }

    fn workspace(
        &self,
        selection: &Selection,
        window: &Window,
        palette: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let width = f32::from(window.viewport_size().width);
        let collapsed = self.workspace_layout.sidebar_collapsed;
        let sidebar = self.workspace_layout.sidebar_width(width);
        let slide = selection.sidebar_slide.get().and_then(|slide| {
            if window.last_input_was_keyboard()
                && (self.sidebar_body_focus.contains_focused(window, cx)
                    || self.home_focus.is_focused(window)
                    || self.sidebar_resize_focus.is_focused(window))
            {
                None
            } else {
                slide.frame(width, sidebar, window, cx)
            }
        });
        if slide.is_none() {
            selection.sidebar_slide.set(None);
        }
        let sidebar_edge = slide.unwrap_or(sidebar);
        let sidebar_openness = ((sidebar_edge - 56.)
            / (self.workspace_layout.expanded_sidebar_width(width) - 56.))
            .clamp(0., 1.);
        let sidebar_opacity = if collapsed {
            selection.sidebar_fade.stop();
            None
        } else {
            selection.sidebar_fade.frame(window, cx)
        };
        let sidebar_geometry = SidebarGeometry::new(window, sidebar);
        let sidebar_disclosure = if collapsed || selection.conversation.sidebar_open {
            selection.sidebar_disclosure.settle();
            None
        } else {
            selection.sidebar_disclosure.frame(
                sidebar_geometry,
                self.outline.has_measurement(),
                &self.sidebar_body_focus,
                window,
                cx,
            )
        };
        let editor_width = slide.map_or_else(
            || self.workspace_layout.editor_width(width),
            |edge| self.workspace_layout.editor_width_at_sidebar(width, edge),
        );
        let visible = self.displayed_panes(selection, width);
        let left = visible.editor || visible.agent;
        let split = left && (visible.preview || selection.tool.is_some());
        let content_width = (width - sidebar_edge).max(0.);
        let content_height =
            (f32::from(window.viewport_size().height) - WORKSPACE_HEADER_HEIGHT).max(0.);
        let margin = if width <= 800. { 10. } else { 16. };
        let agent_height = if !visible.agent {
            0.
        } else if visible.editor {
            (self.docked_agent_height(selection, window) + margin).min(content_height)
        } else {
            content_height
        };
        let target = PaneSizes {
            left: if split {
                editor_width
            } else if left {
                content_width
            } else {
                0.
            },
            editor: if visible.editor {
                content_height - agent_height
            } else {
                0.
            },
            agent: agent_height,
            agent_top: if visible.agent && !visible.editor {
                margin
            } else {
                0.
            },
        };
        let pane_slide = selection.workspace_motion.pane_frame(
            visible,
            target,
            selection.tool.is_none(),
            window,
            cx,
        );
        let sizes = pane_slide.unwrap_or(target);
        let preview_width = (content_width - sizes.left).max(0.);
        let opacity = selection
            .workspace_motion
            .frame(selection, visible, window, cx);
        let shell = div()
            .id("workspace-shell")
            .track_focus(&selection.workspace_motion.shell_focus)
            .flex()
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .when_some(opacity.for_surface(Surface::Shell), |shell, opacity| {
                shell.opacity(opacity)
            })
            .when(left || sizes.left > 0., |shell| {
                shell.child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w(px(0.))
                        .min_h(px(0.))
                        .when(pane_slide.is_some(), |pane| {
                            pane.w(px(sizes.left)).flex_none().overflow_hidden()
                        })
                        .when(pane_slide.is_none() && split, |pane| {
                            pane.w(px(editor_width)).flex_none()
                        })
                        .when(pane_slide.is_none() && !split, |pane| pane.flex_1())
                        .when(visible.editor || sizes.editor > 0., |pane| {
                            let editor = self.source_pane(selection, width, palette, cx);
                            if pane_slide.is_some() {
                                pane.child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .min_h(px(0.))
                                        .h(px(sizes.editor))
                                        .overflow_hidden()
                                        .child(editor),
                                )
                            } else {
                                pane.child(editor)
                            }
                        })
                        .when(visible.agent || sizes.agent > 0., |pane| {
                            let conversation = self.conversation_pane(
                                selection,
                                visible.editor,
                                pane_slide.is_some(),
                                window,
                                palette,
                                opacity.for_surface(Surface::ChatMessages),
                                cx,
                            );
                            if pane_slide.is_some() {
                                pane.child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .min_h(px(0.))
                                        .h(px(sizes.agent))
                                        .pt(px(sizes.agent_top))
                                        .overflow_hidden()
                                        .child(conversation),
                                )
                            } else {
                                pane.child(conversation)
                            }
                        }),
                )
            })
            .when(split && pane_slide.is_none(), |shell| {
                shell.child(self.workspace_divider(
                    Divider::Editor,
                    editor_width,
                    palette,
                    window,
                    cx,
                ))
            })
            .when_some(selection.tool, |shell, tool| {
                shell.child(self.workspace_tools_pane(
                    selection,
                    tool,
                    palette,
                    opacity.for_surface(Surface::Tools),
                    cx,
                ))
            })
            .when(
                visible.preview || (pane_slide.is_some() && preview_width > 0.),
                |shell| {
                    let preview = self.compile_pane(
                        selection,
                        preview_width,
                        window,
                        palette,
                        opacity.for_surface(Surface::PdfPages),
                        cx,
                    );
                    if pane_slide.is_some() {
                        shell.child(
                            div()
                                .flex()
                                .flex_none()
                                .w(px(preview_width))
                                .overflow_hidden()
                                .child(preview),
                        )
                    } else {
                        shell.child(preview)
                    }
                },
            );
        let home = div()
            .id("home")
            .debug_selector(|| "workspace-home".into())
            .role(gpui::Role::Button)
            .aria_label("Your Projects")
            .track_focus(&self.home_focus)
            .when(slide.is_some(), |home| {
                home.absolute()
                    .left(px(18.))
                    .opacity(((sidebar_edge - 134.) / (sidebar - 134.)).clamp(0., 1.))
            })
            .cursor_pointer()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(10.))
            .rounded_md()
            .ml(px(-8.))
            .px(px(8.))
            .py(px(6.))
            .text_size(px(15.))
            .font_weight(FontWeight(650.))
            .focus(move |style| style.bg(rgb(palette.selection)))
            .hover(move |style| style.bg(rgb(palette.selection)))
            .child(
                img(REFRACT_LOGO.clone())
                    .debug_selector(|| "workspace-home-logo".into())
                    .size(px(28.))
                    .rounded(px(7.)),
            )
            // Hide the label below 140 px of sidebar content width.
            .when(sidebar > 165., |home| {
                home.child(tracked_label::tracked_label("Refract", -0.02))
            })
            .on_click(cx.listener(|library, _, window, cx| {
                library.request_navigation(Navigation::Projects, window, cx)
            }))
            .on_key_down(
                cx.listener(|library, event: &gpui::KeyDownEvent, window, cx| {
                    if event.keystroke.key == "enter" || event.keystroke.key == "space" {
                        library.request_navigation(Navigation::Projects, window, cx);
                    }
                }),
            );
        div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            // The branding row sits 11 px lower than the title bar. Paint the
            // sidebar behind both rows so the body can't cover its controls.
            .child(
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left_0()
                    .w(px(sidebar_edge))
                    .bg(rgb(palette.sidebar)),
            )
            .child(
                div()
                    .flex()
                    .h(px(WORKSPACE_HEADER_HEIGHT))
                    .flex_none()
                    .items_center()
                    .bg(rgb(palette.sidebar))
                    .child(
                        div()
                            .w(px(sidebar_edge))
                            .flex_none()
                            .h_full()
                            .flex()
                            .items_center()
                            .relative()
                            .top(px(11.))
                            .px(px(14. + 4. * sidebar_openness))
                            .when(collapsed, |bar| bar.justify_center())
                            .when(!collapsed, |bar| bar.justify_between().child(home))
                            .when(slide.is_some(), |bar| bar.justify_end())
                            .map(|bar| {
                                #[cfg(windows)]
                                let bar = bar.when(!collapsed && !window.is_fullscreen(), |bar| {
                                    bar.child(window_chrome::drag_space(
                                        px(WORKSPACE_HEADER_HEIGHT - 11.),
                                        px(0.),
                                    ))
                                });
                                bar
                            })
                            .child(self.sidebar_collapse_button(sidebar_openness, palette, cx)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .h_full()
                            .flex()
                            .items_center()
                            .pl_3()
                            .overflow_hidden()
                            .border_b_1()
                            .border_color(rgb(palette.border))
                            .child(self.project_name_control(
                                &selection.project,
                                window,
                                palette,
                                cx,
                            ))
                            .map(|title| {
                                #[cfg(windows)]
                                let title = title.when(!window.is_fullscreen(), |title| {
                                    title.child(window_chrome::drag_space(
                                        px(WORKSPACE_HEADER_HEIGHT),
                                        window_chrome::resize_strip(window),
                                    ))
                                });
                                title
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .h_full()
                            .gap(px(6.))
                            .pr_3()
                            .map(|actions| {
                                #[cfg(windows)]
                                let actions =
                                    actions.pr(px(12.) + window_chrome::controls_width(window));
                                actions
                            })
                            .flex_none()
                            .border_b_1()
                            .border_color(rgb(palette.border))
                            .child(self.workspace_pane_buttons(
                                visible,
                                WorkspaceLayout::compact(width),
                                palette,
                                cx,
                            ))
                            .child(self.workspace_tools_button(selection, palette, cx))
                            .child(self.export_project_button(palette, cx)),
                    ),
            )
            .when(!visible.preview, |workspace| {
                workspace.children(selection.build.sync_error.clone().map(|error| {
                    div()
                        .px_3()
                        .py_1()
                        .text_color(rgb(palette.warning))
                        .child(error)
                }))
            })
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h(px(0.))
                    .child(
                        div()
                            .id("project-sidebar-body")
                            .debug_selector(|| "project-sidebar-body".into())
                            .track_focus(&self.sidebar_body_focus)
                            .w(px(sidebar_edge))
                            .flex_none()
                            .flex()
                            .flex_col()
                            .border_r_1()
                            .border_color(rgb(palette.border))
                            .overflow_hidden()
                            .when(!collapsed, |panel| {
                                let palette = Palette {
                                    muted: palette.sidebar_muted,
                                    ..palette
                                };
                                panel.child(div()
                                    .w(px(sidebar - 1.))
                                    .flex()
                                    .flex_col()
                                    .flex_1()
                                    .min_h(px(0.))
                                    .px_3()
                                    .pb_3()
                                    .child(
                                        div()
                                            .flex_none()
                                            .pt(px(61.))
                                            .pb_2()
                                            .px(px(10.))
                                            .text_size(px(11.))
                                            .line_height(px(16.5))
                                            .font_weight(FontWeight(650.))
                                            .text_color(rgb(palette.muted))
                                            .child(tracked_label::tracked_label("PROJECT", 0.12)),
                                    )

                                    .child(self.project_sidebar_tabs(selection, palette, cx))
                                    .child(div()
                                        .id("sidebar-content")
                                        .track_focus(&selection.sidebar_fade.focus)
                                        .flex()
                                        .flex_col()
                                        .flex_1()
                                        .min_h(px(0.))
                                        .when_some(sidebar_opacity, |sidebar, opacity| sidebar.opacity(opacity))
                                        .when(!selection.conversation.sidebar_open, |sidebar| {
                                            sidebar
                                            .capture_any_mouse_down(cx.listener(
                                                |view, event: &gpui::MouseDownEvent, _, _| {
                                                    if event.button == gpui::MouseButton::Left
                                                        && let Some(selection) = &view.selection
                                                    {
                                                        selection.sidebar_disclosure.hold();
                                                    }
                                                },
                                            ))
                                            .capture_any_mouse_up(cx.listener(
                                                |view, event: &gpui::MouseUpEvent, _, cx| {
                                                    if event.button == gpui::MouseButton::Left
                                                        && view.resume_sidebar_disclosure(cx)
                                                    {
                                                        cx.notify();
                                                    }
                                                },
                                            ))
                                            .on_mouse_up_out(
                                                gpui::MouseButton::Left,
                                                cx.listener(|view, _, _, cx| {
                                                    if view.resume_sidebar_disclosure(cx) {
                                                        cx.notify();
                                                    }
                                                }),
                                            )

                                            .child(self.file_search_panel(selection, window, palette, cx))
                                            .child(self.file_tree(
                                                selection,
                                                sidebar_disclosure.as_ref(),
                                                palette,
                                                window,
                                                cx,
                                            ))
                                            .child(self.outline_pane(
                                                selection,
                                                sidebar_geometry,
                                                sidebar_disclosure.as_ref(),
                                                palette,
                                                cx,
                                            ))
                                        })
                                        .when(selection.conversation.sidebar_open, |sidebar| {
                                            sidebar.child(self.conversation_list(selection, window, palette, cx))
                                        })))
                            }),
                    )
                    .when(!collapsed, |body| {
                        body.child(self.workspace_divider(Divider::Sidebar, sidebar, palette, window, cx))
                    })
                    .child(shell),
            )
    }

    fn versions_pane(
        &self,
        selection: &Selection,
        palette: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let pane = div()
            .id("versions-pane")
            .size_full()
            .flex()
            .flex_col()
            .p(px(24.))
            .when(!cfg!(target_os = "macos"), |pane| {
                pane.pr(px(24.) + DESKTOP_SCROLLBAR_WIDTH)
            })
            .gap(px(20.))
            .child(tool_heading("Versions"));
        let list = div()
            .id("version-list")
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll();
        pane.children(selection.restore_error.clone())
            .child(match &selection.versions {
                None => list.child("Loading versions…"),
                Some(Err(error)) => list.child(format!("Couldn’t load version history: {error}")),
                Some(Ok(versions)) if versions.is_empty() => list.child("No saved versions."),
                Some(Ok(versions)) => {
                    list.children(versions.iter().enumerate().map(|(index, version)| {
                        self.version_row(
                            version,
                            versions.len() - index,
                            selection.comparisons.get(&version.id),
                            palette,
                            cx,
                        )
                    }))
                }
            })
    }

    fn file_tree(
        &self,
        selection: &Selection,
        disclosure: Option<&DisclosureFrame>,
        palette: Palette,
        window: &Window,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        selection.file_drag_rows.borrow_mut().clear();
        let tree = div()
            .id("file-tree")
            .track_scroll(&self.outline.file_scroll)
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
                view.refresh_file_drop(window, cx);
            }));
        let root_names: Rc<[String]> = selection
            .tree
            .as_ref()
            .and_then(|tree| tree.as_ref().ok())
            .into_iter()
            .flatten()
            .map(|entry| entry.name.clone())
            .collect();
        let background = Self::measure_file_drop_row(
            div()
                .id("file-tree-background")
                .debug_selector(|| "file-tree-background".into())
                .role(gpui::Role::Group)
                .aria_label("File list background")
                .flex_grow(1.)
                .flex_shrink_0()
                .min_h(px(48.)),
            selection,
            SharedString::default(),
            Some(true),
            root_names,
        );
        let gap = selection
            .file_drag
            .as_ref()
            .and_then(|drag| drag.gap(&self.outline.file_scroll, window, cx));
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
                .left(bounds.left() - self.outline.file_scroll.bounds().left())
                .top(bounds.top() - self.outline.file_scroll.bounds().top())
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
        target: SharedString,
        folder_expanded: Option<bool>,
        child_names: Rc<[String]>,
    ) -> gpui::Stateful<gpui::Div> {
        let rows = selection.file_drag_rows.clone();
        row.relative().child(
            canvas(
                move |bounds, _, _| {
                    rows.borrow_mut().insert(
                        target.clone(),
                        file_move_view::EntryDropRow {
                            bounds,
                            folder_expanded,
                            child_names: child_names.clone(),
                        },
                    );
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
        let path = SharedString::from(entry.path.clone());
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
            selection
                .file_drag
                .as_ref()
                .and_then(|drag| drag.highlight_opacity(&path, cx.background_executor().now())),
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
            let action_path = path.clone();
            let action_bottom = row_bottom.clone();
            let activate =
                move |library: &mut Self, window: &mut Window, cx: &mut Context<Self>| {
                    if is_folder {
                        library.toggle_folder(&action_path, action_bottom.get(), window, cx);
                    } else {
                        library.reveal_workspace_pane(Pane::Editor, window, cx);
                        library.open_file(action_path.to_string(), window, cx);
                    }
                };
            let click = activate.clone();
            let drag = FileTreeDrag {
                project: selection.project.id.clone(),
                project_directory: selection.project_directory.clone(),
                path: path.clone(),
                preview: Rc::new(project_drag::ProjectDrag::for_entry(
                    entry,
                    thumbnail.cloned(),
                    palette,
                )),
                is_folder,
            };
            let owner = cx.weak_entity();
            let row = Self::measure_file_drop_row(
                row,
                selection,
                path.clone(),
                is_folder.then_some(expanded),
                entry
                    .children
                    .iter()
                    .flatten()
                    .map(|child| child.name.clone())
                    .collect(),
            )
            .cursor(grab_cursor())
            .on_drag(drag, move |drag, offset, window, cx| {
                let now = cx.background_executor().now();
                let animate = !cx.reduce_motion();
                let preview = cx.new(|_| drag.preview.lift(offset, now, animate));
                let _ = owner.update(cx, |library, cx| library.begin_file_drag(drag, window, cx));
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
                    .filter(|drag| drag.source == path),
                |node, drag| node.opacity(drag.source_opacity(cx.background_executor().now())),
            )
            .when_some(
                selection
                    .entry_landing
                    .as_ref()
                    .filter(|(_, _, target)| target == &path),
                |node, (motion, _, _)| node.opacity(motion.reveal(cx.background_executor().now())),
            )
            .when_some(
                selection
                    .file_drag
                    .as_ref()
                    .and_then(|drag| drag.offset(&path, cx.background_executor().now()))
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

    fn source_pane(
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
            .find(|tab| &tab.path == path)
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

fn grab_cursor() -> gpui::CursorStyle {
    // GPUI's Windows backend falls back to the arrow for OpenHand.
    if cfg!(windows) {
        gpui::CursorStyle::PointingHand
    } else {
        gpui::CursorStyle::OpenHand
    }
}

fn monospace_font() -> &'static str {
    if cfg!(target_os = "windows") {
        "Consolas"
    } else if cfg!(target_os = "macos") {
        "Menlo"
    } else {
        "Liberation Mono"
    }
}

fn dialog_form_footer(
    focus: &FocusHandle,
    action: impl Into<SharedString>,
) -> impl gpui::IntoElement {
    use gpui_component::dialog::{Confirm, DialogClose, DialogFooter};

    let focus = focus.clone();
    DialogFooter::new()
        .child(
            div().child(
                DialogClose::new().trigger(|button| button.label("Cancel").cursor_pointer()),
            ),
        )
        .child(
            Button::new("confirm")
                .cursor_pointer()
                .primary()
                .label(action)
                .track_focus(&focus)
                .on_click(move |_, window, cx| {
                    focus.dispatch_action(&Confirm { secondary: false }, window, cx);
                }),
        )
}

fn dialog_title(text: impl Into<SharedString>) -> impl gpui::IntoElement {
    div()
        .text_size(px(18.))
        .line_height(px(27.))
        .font_weight(FontWeight::SEMIBOLD)
        .child(tracked_label::tracked_label(text, -0.025))
}

fn tool_heading(text: &'static str) -> impl gpui::IntoElement {
    div()
        .text_size(px(18.))
        .line_height(px(27.))
        .font_weight(FontWeight::SEMIBOLD)
        .child(tracked_label::tracked_label(text, -0.02))
}

#[derive(Clone)]
struct FileTreeDrag {
    project: String,
    project_directory: PathBuf,
    path: SharedString,
    preview: Rc<project_drag::ProjectDrag>,
    is_folder: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FileDropZone {
    Into,
    Before,
    After,
}

fn entry_parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

impl FileTreeDrag {
    fn drop_zone(
        &self,
        target: &str,
        folder_expanded: Option<bool>,
        bounds: gpui::Bounds<Pixels>,
        pointer: gpui::Point<Pixels>,
    ) -> Option<FileDropZone> {
        if !target.is_empty()
            && target != self.path.as_ref()
            && entry_parent(target) == entry_parent(&self.path)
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

    fn can_move_into(&self, target: &str, child_names: &[String]) -> bool {
        let Some(destination) = self.destination(target) else {
            return false;
        };
        let name = destination.rsplit('/').next().unwrap_or(&destination);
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

    fn destination(&self, target: &str) -> Option<String> {
        let source = self.path.as_ref();
        let (parent, name) = source.rsplit_once('/').unwrap_or(("", source));
        if parent == target
            || target == source
            || target
                .strip_prefix(source)
                .is_some_and(|rest| rest.starts_with('/'))
        {
            return None;
        }
        Some(if target.is_empty() {
            name.to_owned()
        } else {
            format!("{target}/{name}")
        })
    }
}

fn file_tree_row_height(folder: bool, thumbnail: bool) -> Pixels {
    px(if folder {
        31.5
    } else if thumbnail {
        48.
    } else {
        35.5
    })
}

fn folder_children<'a>(entries: &'a [ProjectEntry], path: &str) -> Option<&'a [ProjectEntry]> {
    entries.iter().find_map(|entry| {
        let children = entry.children.as_deref()?;
        if entry.path == path {
            Some(children)
        } else if path
            .strip_prefix(&entry.path)
            .is_some_and(|rest| rest.starts_with('/'))
        {
            folder_children(children, path)
        } else {
            None
        }
    })
}

fn visible_folder_extent(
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

fn collect_expanded_folders(entries: &[ProjectEntry], expanded: &mut HashSet<String>) {
    for entry in entries {
        if let Some(children) = &entry.children {
            expanded.insert(entry.path.clone());
            collect_expanded_folders(children, expanded);
        }
    }
}

fn preferred_source<'a>(entries: &'a [ProjectEntry], preferred: &str) -> Option<&'a str> {
    let mut first = None;
    for entry in entries {
        let file = if let Some(children) = &entry.children {
            preferred_source(children, preferred)
        } else {
            Some(entry.path.as_str())
        };
        if file == Some(preferred) {
            return file;
        }
        first = first.or(file);
    }
    first
}

fn projects_dir() -> Option<PathBuf> {
    Profile::discover().map(|profile| profile.projects_dir())
}

fn initialize_app(cx: &mut App) {
    gpui_component::init(cx);
    source_theme::init(cx);
    conversation_view::init(cx);
    commands_view::init(cx);
    editor_find_view::init(cx);
    pdf_view::init(cx);
    file_trash_view::init(cx);
    comments_view::init(cx);
    deleted_projects_view::init(cx);
    file_creation_view::init(cx);
    cx.bind_keys([KeyBinding::new(
        if cfg!(target_os = "macos") {
            "cmd-s"
        } else {
            "ctrl-s"
        },
        SaveSource,
        None,
    )]);
}

fn quit_when_last_window_closes(cx: &mut App, instance: instance::Instance) {
    let mut instance = Some(instance);
    cx.on_window_closed(move |cx, _| {
        if cx.windows().is_empty() {
            // All guarded writes have finished. Release the profile before
            // platform teardown so a new launch can open its own window.
            drop(instance.take());
            cx.quit();
        }
    })
    .detach();
}

fn save_window_maximized(profile: &Profile, maximized: bool) -> io::Result<()> {
    let path = profile.window_maximized_file();
    if maximized {
        fs::create_dir_all(profile.dir())?;
        let stage = tempfile::NamedTempFile::new_in(profile.dir())?;
        stage.as_file().sync_all()?;
        stage
            .persist(&path)
            .map(|_| ())
            .map_err(|error| error.error)
    } else if let Err(error) = fs::remove_file(path) {
        if error.kind() != io::ErrorKind::NotFound {
            return Err(error);
        }
        Ok(())
    } else {
        Ok(())
    }
}

fn initial_window_bounds(profile: &Profile, bounds: Bounds<Pixels>) -> WindowBounds {
    if profile.window_maximized_file().is_file() {
        WindowBounds::Maximized(bounds)
    } else {
        WindowBounds::Windowed(bounds)
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(all(target_os = "macos", feature = "ui-tests", not(test)))]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--capture-macos")) {
        return macos_capture::run();
    }
    let projects_dir = projects_dir().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "Couldn’t locate the Refract profile. Set REFRACT_DATA_DIR to its folder.",
        )
    })?;
    let profile = Profile::from_projects_dir(&projects_dir);
    let Some(instance) = instance::Instance::claim(profile.dir())? else {
        return Ok(());
    };
    let activations = instance.activations();
    let app = gpui::application().with_assets(RefractAssets);
    app.run(move |cx: &mut App| {
        initialize_app(cx);
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        desktop_motion::watch(cx);
        quit_when_last_window_closes(cx, instance);
        let bounds = Bounds::centered(None, size(px(1440.), px(900.)), cx);
        let profile = Profile::from_projects_dir(&projects_dir);
        let window = cx.open_window(
            WindowOptions {
                window_bounds: Some(initial_window_bounds(&profile, bounds)),
                #[cfg(windows)]
                titlebar: Some(window_chrome::titlebar_options()),
                #[cfg(target_os = "linux")]
                app_id: Some("refract".into()),
                ..Default::default()
            },
            |window, cx| {
                window.set_window_title("Refract");
                #[cfg(windows)]
                window_chrome::watch_motion_preference(window, cx);
                let library = cx.new(|cx| Library::new(projects_dir, window, cx));
                library.update(cx, |library, cx| library.start_update_checks(window, cx));
                let close_guard = library.downgrade();
                window.on_window_should_close(cx, move |window, cx| {
                    let guard = close_guard.clone();
                    window.defer(cx, move |window, cx| {
                        let _ = guard.update(cx, |library, cx| {
                            library.request_navigation(Navigation::CloseWindow, window, cx);
                        });
                    });
                    false
                });
                cx.new(|cx| Root::new(library, window, cx))
            },
        );
        match window {
            Ok(window) => {
                cx.activate(true);
                cx.spawn(async move |cx| {
                    while activations.wait().await {
                        if window
                            .update(cx, |_, window, cx| {
                                cx.activate(true);
                                window.activate_window();
                            })
                            .is_err()
                        {
                            break;
                        }
                        activations.acknowledge();
                    }
                })
                .detach();
            }
            Err(error) => {
                eprintln!("Couldn’t open the Refract window: {error}");
                std::process::exit(1);
            }
        }
    });
    Ok(())
}

#[cfg(all(test, feature = "ui-tests"))]
mod tests {
    use super::*;
    use gpui::{Modifiers, TestAppContext, VisualTestContext};
    use gpui_component::WindowExt as _;

    #[test]
    fn restores_the_window_state_saved_at_exit() {
        let profile = tempfile::tempdir().unwrap();
        let bounds = Bounds::new(point(px(0.), px(0.)), size(px(1440.), px(900.)));
        assert!(matches!(
            initial_window_bounds(&Profile::new(profile.path()), bounds),
            WindowBounds::Windowed(_)
        ));
        save_window_maximized(&Profile::new(profile.path()), true).unwrap();
        assert!(matches!(
            initial_window_bounds(&Profile::new(profile.path()), bounds),
            WindowBounds::Maximized(_)
        ));
        save_window_maximized(&Profile::new(profile.path()), false).unwrap();
        assert!(matches!(
            initial_window_bounds(&Profile::new(profile.path()), bounds),
            WindowBounds::Windowed(_)
        ));
    }

    #[gpui::test]
    fn every_write_task_participates_in_the_write_lane_gate(cx: &mut TestAppContext) {
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        cx.update(initialize_app);
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects, window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.run_until_parked();
        cx.update(|window, app| {
            library.update(app, |library, cx| {
                let pending = |cx: &mut Context<Library>, window: &mut Window| {
                    cx.spawn_in(window, async |_, _| {
                        std::future::pending::<()>().await;
                    })
                };
                let lanes = [
                    WriteLane::ENTRY_READY,
                    WriteLane::ENTRY_IDLE,
                    WriteLane::PROJECT_READY,
                    WriteLane::PROJECT_IDLE,
                    WriteLane::SAVE_SNAPSHOT,
                    WriteLane::NAVIGATION,
                    WriteLane::NAVIGATION_QUEUE,
                ];
                for lane in lanes {
                    assert!(!library.busy(lane), "idle library must not be busy");
                }

                library.save_task = Some(pending(cx, window));
                for lane in lanes {
                    assert!(library.busy(lane), "save_task must gate {lane:?}");
                }
                library.save_task = None;

                library.snapshot_task = Some(pending(cx, window));
                assert!(library.busy(WriteLane::ENTRY_READY));
                assert!(library.busy(WriteLane::SAVE_SNAPSHOT));
                assert!(library.busy(WriteLane::NAVIGATION));
                assert!(!library.busy(WriteLane::NAVIGATION_QUEUE));
                library.snapshot_task = None;

                library.restore_task = Some(pending(cx, window));
                assert!(library.busy(WriteLane::ENTRY_READY));
                assert!(library.busy(WriteLane::SAVE_SNAPSHOT));
                assert!(library.busy(WriteLane::NAVIGATION_QUEUE));
                library.restore_task = None;

                library.comment_write_task = Some(pending(cx, window));
                assert!(library.busy(WriteLane::ENTRY_READY));
                assert!(library.busy(WriteLane::SAVE_SNAPSHOT));
                library.comment_write_task = None;

                library.entry_write_task = Some(pending(cx, window));
                assert!(library.busy(WriteLane::ENTRY_READY));
                assert!(library.busy(WriteLane::SAVE_SNAPSHOT));
                library.entry_write_task = None;

                library.project_rename_task = Some(pending(cx, window));
                assert!(library.busy(WriteLane::ENTRY_READY));
                assert!(library.busy(WriteLane::NAVIGATION));
                assert!(!library.busy(WriteLane::SAVE_SNAPSHOT));
                library.project_rename_task = None;

                library.discard_prompt = Some(pending(cx, window));
                assert!(library.busy(WriteLane::ENTRY_READY));
                assert!(!library.busy(WriteLane::SAVE_SNAPSHOT));
                assert!(!library.busy(WriteLane::NAVIGATION));
                library.discard_prompt = None;

                library.entry_delete_prompt = Some(pending(cx, window));
                assert!(library.busy(WriteLane::ENTRY_IDLE));
                assert!(library.busy(WriteLane::PROJECT_IDLE));
                assert!(!library.busy(WriteLane::ENTRY_READY));
                library.entry_delete_prompt = None;

                library.save_queue.push_back(SourceSave {
                    file: "main.tex".into(),
                    explicit: false,
                });
                assert!(library.busy(WriteLane::ENTRY_READY));
                assert!(library.busy(WriteLane::NAVIGATION_QUEUE));
                assert!(!library.busy(WriteLane::SAVE_SNAPSHOT));
                library.save_queue.clear();

                for lane in lanes {
                    assert!(!library.busy(lane), "cleared library must not be busy");
                }
            });
        });
    }

    fn click(cx: &mut VisualTestContext, selector: &'static str) {
        cx.refresh().unwrap();
        let bounds = cx.debug_bounds(selector).expect(selector);
        cx.simulate_click(bounds.center(), Modifiers::none());
        cx.run_until_parked();
    }

    #[gpui::test]
    fn project_dates_align_with_the_created_header_in_list_view(cx: &mut TestAppContext) {
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let top_level = "b3b9ffb5-13c0-4d22-b427-545203476841";
        let nested = "b3b9ffb5-13c0-4d22-b427-545203476842";
        for (id, name) in [(top_level, "Top level"), (nested, "Nested")] {
            let project = projects.join(id);
            fs::create_dir_all(&project).unwrap();
            fs::write(
                project.join(".refract.json"),
                serde_json::json!({"id": id, "name": name, "created": "2026-01-01T00:00:00Z"})
                    .to_string(),
            )
            .unwrap();
        }
        cx.update(initialize_app);
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects, window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.run_until_parked();
        cx.simulate_resize(size(px(1440.), px(900.)));
        cx.update(|_, app| {
            library.update(app, |view, cx| {
                view.catalog
                    .folders
                    .names
                    .insert("papers".into(), "Papers".into());
                view.catalog
                    .folders
                    .members
                    .insert(nested.into(), "papers".into());
                view.catalog.expanded_folders.insert("papers".into());
                cx.notify();
            });
        });
        cx.refresh().unwrap();

        let header = cx.debug_bounds("project-created-header").unwrap();
        let date_selectors = [
            "project-created-b3b9ffb5-13c0-4d22-b427-545203476841",
            "project-created-b3b9ffb5-13c0-4d22-b427-545203476842",
        ];
        for selector in date_selectors {
            let date = cx.debug_bounds(selector).unwrap();
            assert_eq!(header.origin.x, date.origin.x, "{selector}");
        }

        cx.simulate_resize(size(px(800.), px(900.)));
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("project-created-header").is_none());
        for selector in date_selectors {
            assert!(cx.debug_bounds(selector).is_none(), "{selector}");
        }
    }

    #[gpui::test]
    fn library_exposes_search_and_project_actions_to_accesskit(cx: &mut TestAppContext) {
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        cx.update(initialize_app);
        let (_, cx) = cx.add_window_view(|window, cx| {
            let app = cx.new(|cx| Library::new(projects, window, cx));
            Root::new(app, window, cx)
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.update(|window, _| {
            let nodes = gpui::base::test_support::snapshots(window);
            let node = |label| {
                nodes
                    .iter()
                    .find(|node| node.label() == Some(label))
                    .unwrap_or_else(|| {
                        panic!("missing {label} in the control snapshots: {nodes:?}")
                    })
            };
            assert_eq!(node("Search projects").role(), Some(gpui::Role::TextInput));
            assert_eq!(node("New project").role(), Some(gpui::Role::Button));
            assert_eq!(node("Import ZIP").role(), Some(gpui::Role::Button));

            let settings = node("Settings").bounds();
            let import = node("Import ZIP").bounds();
            let trash = node("Deleted projects").bounds();
            let folder = node("New folder").bounds();
            assert_eq!(import.size, settings.size);
            assert_eq!(import.center().y, settings.center().y);
            assert_eq!(import.center().y, folder.center().y);
            assert_eq!(import.center().y, trash.center().y);
            assert!(node("New project").bounds().bottom() < trash.top());
        });
    }

    #[gpui::test]
    fn closing_waits_for_project_writes(cx: &mut TestAppContext) {
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let marker = profile.path().join("write-completed");
        let saved = marker.clone();
        let (finish, wait) = async_channel::bounded::<()>(1);

        let instance = instance::Instance::claim(profile.path()).unwrap().unwrap();
        cx.update(|app| {
            initialize_app(app);
            quit_when_last_window_closes(app, instance);
        });
        let mut library = None;
        let (_, view) = cx.add_window_view(|window, cx| {
            let app = cx.new(|cx| Library::new(projects, window, cx));
            library = Some(app.clone());
            Root::new(app, window, cx)
        });
        let library = library.unwrap();
        view.update(|window, app| {
            library.update(app, |library, cx| {
                library.entry_write_task = Some(cx.spawn_in(window, async move |library, cx| {
                    wait.recv().await.unwrap();
                    fs::write(saved, "Saved").unwrap();
                    library
                        .update_in(cx, |library, window, cx| {
                            library.entry_write_task = None;
                            library.resume_navigation(window, cx);
                        })
                        .unwrap();
                }));
                library.request_navigation(Navigation::CloseWindow, window, cx);
                library.request_navigation(Navigation::Projects, window, cx);
                assert!(library.preparing_exit());
            });
        });
        cx.run_until_parked();
        assert!(!marker.exists());
        cx.update(|app| assert_eq!(app.windows().len(), 1));

        finish.try_send(()).unwrap();
        cx.run_until_parked();
        assert_eq!(fs::read_to_string(marker).unwrap(), "Saved");
        assert!(instance::Instance::claim(profile.path()).unwrap().is_some());
        cx.update(|app| assert!(app.windows().is_empty()));
    }

    #[gpui::test]
    fn source_can_be_selected_and_copied_during_a_project_write(cx: &mut TestAppContext) {
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = refract_native::create_project(&projects, "Paper").unwrap();
        let source = "Sample source";
        let file = projects.join(&project.id).join("main.tex");
        fs::write(&file, source).unwrap();

        cx.update(initialize_app);
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects, window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.update(|window, app| {
            library.update(app, |view, cx| view.open_project(project, window, cx))
        });
        cx.run_until_parked();
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.entry_write_task = Some(cx.spawn_in(window, async |_, _| {
                    std::future::pending::<()>().await;
                }));
                view.active_editor().unwrap().update(cx, |editor, cx| {
                    editor.set_cursor_position(
                        gpui_component::input::Position::new(0, 6),
                        window,
                        cx,
                    );
                });
                cx.notify();
            });
        });
        cx.refresh().unwrap();

        cx.simulate_keystrokes(&["shift-left"; 6].join(" "));
        cx.simulate_input("This would overwrite the selection");
        cx.simulate_keystrokes(if cfg!(target_os = "macos") {
            "cmd-c"
        } else {
            "ctrl-c"
        });
        cx.update(|_, app| {
            let editor = library.read(app).active_editor().unwrap();
            assert_eq!(editor.read(app).value().as_ref(), source);
            assert_eq!(
                app.read_from_clipboard()
                    .and_then(|item| item.text())
                    .as_deref(),
                Some("Sample")
            );
        });
        assert_eq!(fs::read_to_string(file).unwrap(), source);
    }

    #[gpui::test]
    fn first_file_tab_starts_at_the_source_pane_left_edge(cx: &mut TestAppContext) {
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = refract_native::create_project(&projects, "File tabs").unwrap();

        cx.update(initialize_app);
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects, window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        cx.update(|window, app| {
            library
                .unwrap()
                .update(app, |view, cx| view.open_project(project, window, cx));
        });
        cx.run_until_parked();
        cx.refresh().unwrap();

        let pane = cx.debug_bounds("source-pane").unwrap();
        let first_tab = cx.debug_bounds("tab/main.tex").unwrap();
        assert_eq!(first_tab.origin.x, pane.origin.x);
    }

    #[gpui::test]
    fn reopening_source_restores_selection_and_viewport_without_reusing_old_text(
        cx: &mut TestAppContext,
    ) {
        use gpui::{EntityInputHandler, MouseMoveEvent, ScrollDelta, ScrollEvent, point};
        use gpui_component::input::RopeExt;

        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = refract_native::create_project(&projects, "Source views").unwrap();
        let file = projects.join(&project.id).join("main.tex");
        let source = (0..160)
            .map(|line| format!("Line {line:03}: Source view fixture.\n"))
            .collect::<String>();
        fs::write(&file, &source).unwrap();

        cx.update(initialize_app);
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects, window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        let open_project = |cx: &mut VisualTestContext| {
            cx.update(|window, app| {
                library.update(app, |view, cx| {
                    view.open_project(project.clone(), window, cx)
                });
            });
            cx.run_until_parked();
            cx.refresh().unwrap();
        };
        let read_view = |cx: &mut VisualTestContext| {
            cx.update(|window, app| {
                let editor = library.read(app).active_editor().unwrap();
                editor.update(app, |input, cx| {
                    let selection = input.selected_text_range(false, window, cx).unwrap();
                    let top = input.scroll_offset().y;
                    // GPUI's platform selection reports a normalized range. The caret
                    // identifies the moving end of the selection in this ASCII fixture.
                    (selection.range, input.cursor(), top)
                })
            })
        };
        open_project(cx);
        cx.update(|window, app| {
            library
                .read(app)
                .active_editor()
                .unwrap()
                .update(app, |input, cx| {
                    let position = input.text().offset_to_position(8);
                    input.set_cursor_position(position, window, cx);
                });
        });
        cx.simulate_keystrokes("shift-left shift-left");
        cx.refresh().unwrap();
        let initial_view = read_view(cx);
        let editor_bounds = cx.debug_bounds("document-editor").unwrap();
        let pointer = editor_bounds.center();
        cx.simulate_event(MouseMoveEvent {
            position: pointer,
            ..MouseMoveEvent::default()
        });
        cx.simulate_event(ScrollEvent {
            position: pointer,
            delta: ScrollDelta::Pixels(point(px(0.), px(-460.))),
            ..ScrollEvent::default()
        });
        cx.refresh().unwrap();
        let first_view = read_view(cx);
        assert_eq!(first_view.0, 6..8);
        assert_eq!(first_view.1, first_view.0.start);
        assert!(
            first_view.2 < initial_view.2 - px(250.),
            "Expected the wheel to move the viewport, before {initial_view:?}, after {first_view:?}"
        );

        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.request_navigation(Navigation::CloseFile("main.tex".into()), window, cx);
                view.open_file("main.tex".into(), window, cx);
            });
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        assert_eq!(read_view(cx), first_view);

        let go_home = |cx: &mut VisualTestContext| {
            cx.update(|window, app| {
                library.update(app, |view, cx| {
                    view.request_navigation(Navigation::Projects, window, cx)
                });
            });
            cx.run_until_parked();
        };
        go_home(cx);
        open_project(cx);
        assert_eq!(read_view(cx), first_view);

        go_home(cx);
        fs::write(&file, "Changed outside Refract.\n").unwrap();
        open_project(cx);
        cx.update(|_, app| {
            let editor = library.read(app).active_editor().unwrap();
            assert_eq!(
                editor.read(app).value().as_ref(),
                "Changed outside Refract.\n"
            );
        });
    }

    #[gpui::test]
    fn confirms_version_restores_and_reloads_the_editor(cx: &mut TestAppContext) {
        let projects = tempfile::tempdir().unwrap();
        let id = "b3b9ffb5-13c0-4d22-b427-54520347684a";
        let folder = projects.path().join(id);
        fs::create_dir(&folder).unwrap();
        fs::write(
            folder.join(".refract.json"),
            serde_json::json!({"id": id, "name": "Paper"}).to_string(),
        )
        .unwrap();
        let source = folder.join("main.tex");
        fs::write(&source, "Original\n").unwrap();
        let project = list_projects(projects.path()).unwrap().pop().unwrap();
        let version = snapshot_project(projects.path(), &project).unwrap();
        fs::write(&source, "Current\n").unwrap();
        let notes = folder.join("notes.tex");
        fs::write(&notes, "Later notes").unwrap();

        cx.update(initialize_app);
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects.path().to_path_buf(), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.update(|window, app| {
            library.update(app, |library, cx| {
                library.open_project(project, window, cx);
                library.select_workspace_tool(WorkspaceTool::Versions, window, cx);
            })
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        assert_eq!(
            cx.debug_bounds("compare-version-1").unwrap().size.height,
            px(34.)
        );
        let request = |window: &mut Window, app: &mut App| {
            library.update(app, |library, cx| {
                library.request_version_restore(&version.id, RestoreKind::File, window, cx)
            });
        };
        cx.update(request);
        prompt_view::answer(cx, false);
        cx.run_until_parked();
        assert_eq!(fs::read_to_string(&source).unwrap(), "Current\n");

        cx.update(request);
        prompt_view::answer(cx, true);
        cx.run_until_parked();
        assert_eq!(fs::read_to_string(&source).unwrap(), "Original\n");
        cx.update(|_, app| {
            let selection = library.read(app).selection.as_ref().unwrap();
            let document = selection.tabs[0].editor.as_ref().unwrap().as_ref().unwrap();
            assert_eq!(document.state.read(app).value().as_ref(), "Original\n");
            assert_eq!(document.saved, "Original\n");
            assert_eq!(
                selection.versions.as_ref().unwrap().as_ref().unwrap().len(),
                3
            );
            assert!(selection.restore_error.is_none());
        });
        cx.update(|window, app| {
            library.update(app, |library, cx| {
                library.open_file("notes.tex".into(), window, cx)
            });
        });
        cx.run_until_parked();
        cx.update(|window, app| {
            library.update(app, |library, cx| {
                library.request_version_restore(&version.id, RestoreKind::Project, window, cx)
            });
        });
        prompt_view::answer(cx, true);
        cx.run_until_parked();
        assert!(!notes.exists());
        cx.update(|_, app| {
            let selection = library.read(app).selection.as_ref().unwrap();
            assert_eq!(selection.file.as_deref(), Some("main.tex"));
            assert_eq!(selection.tabs.len(), 1);
            let document = selection.tabs[0].editor.as_ref().unwrap().as_ref().unwrap();
            assert_eq!(document.state.read(app).value().as_ref(), "Original\n");
            assert!(selection.restore_error.is_none());
        });
    }

    #[gpui::test]
    fn autosaves_edit_bursts_and_keeps_conflicting_drafts_until_confirmed(cx: &mut TestAppContext) {
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let id = "b3b9ffb5-13c0-4d22-b427-54520347684a";
        let project = projects.join(id);
        fs::create_dir_all(&project).unwrap();
        fs::write(
            project.join(".refract.json"),
            serde_json::json!({"id": id, "name": "A paper", "created": "2026-01-01T00:00:00Z"})
                .to_string(),
        )
        .unwrap();
        fs::write(project.join("main.tex"), "A line of LaTeX\n").unwrap();
        fs::create_dir(project.join("sections")).unwrap();
        fs::write(project.join("sections/abstract.tex"), "An abstract\n").unwrap();
        fs::write(
            project.join(".refract-comments.json"),
            serde_json::json!([{
                "id": "fixture-comment",
                "file": "sections/abstract.tex",
                "quote": "abstract",
                "text": "Check this statement",
                "resolved": true,
            "replies": [{"text": "Checked"}],
            "anchor": {"start": 3, "end": 11, "prefix": "An ", "suffix": "\n", "sourceHash": "", "status": "attached"}
            }])
            .to_string(),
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
        cx.refresh().unwrap();
        click(cx, "project-search");
        cx.simulate_input("Missing project");
        click(cx, "clear-project-search");
        cx.update(|_, app| assert!(library.read(app).project_query.read(app).value().is_empty()));
        cx.simulate_input("PAPER");
        cx.refresh().unwrap();
        let list_bounds = cx.debug_bounds("List").unwrap();
        let grid_bounds = cx.debug_bounds("Grid").unwrap();
        assert_eq!(
            cx.debug_bounds("project-view-highlight").unwrap(),
            list_bounds
        );
        click(cx, "Grid");
        cx.update(|_, app| {
            assert!(library.read(app).catalog.is_grid());
            assert_eq!(
                library.read(app).project_list_fade.current_opacity(app),
                Some(0.72)
            );
        });
        cx.executor()
            .advance_clock(workspace_motion::LAYOUT_DURATION / 2);
        cx.update(|window, app| window.simulate_next_frame(app));
        let before = cx.update(|_, app| library.read(app).project_list_fade.current_opacity(app));
        cx.refresh().unwrap();
        let highlight = cx.debug_bounds("project-view-highlight").unwrap();
        assert!(list_bounds.origin.x < highlight.origin.x);
        assert!(highlight.origin.x < grid_bounds.origin.x);
        click(cx, "List");
        cx.refresh().unwrap();
        assert_eq!(
            cx.debug_bounds("project-view-highlight").unwrap(),
            highlight
        );
        cx.update(|_, app| {
            assert!(!library.read(app).catalog.is_grid());
            assert_eq!(
                library.read(app).project_list_fade.current_opacity(app),
                before
            );
        });
        cx.executor()
            .advance_clock(workspace_motion::LAYOUT_DURATION / 2);
        cx.update(|window, app| window.simulate_next_frame(app));
        let reversing = cx.debug_bounds("project-view-highlight").unwrap();
        assert!(list_bounds.origin.x < reversing.origin.x);
        assert!(reversing.origin.x < highlight.origin.x);
        cx.executor()
            .advance_clock(workspace_motion::LAYOUT_DURATION / 2);
        cx.update(|window, app| window.simulate_next_frame(app));
        assert_eq!(
            cx.debug_bounds("project-view-highlight").unwrap(),
            list_bounds
        );

        click(cx, "Grid");
        cx.update(|_, app| app.set_reduce_motion(true));
        cx.refresh().unwrap();
        assert_eq!(
            cx.debug_bounds("project-view-highlight").unwrap(),
            grid_bounds
        );
        cx.update(|_, app| app.set_reduce_motion(false));
        cx.refresh().unwrap();
        assert_eq!(
            cx.debug_bounds("project-view-highlight").unwrap(),
            grid_bounds
        );

        cx.update(|_, app| app.set_reduce_motion(true));
        click(cx, "List");
        click(cx, "Grid");
        cx.update(|_, app| {
            assert!(library.read(app).catalog.is_grid());
            assert!(
                library
                    .read(app)
                    .project_list_fade
                    .current_opacity(app)
                    .is_none()
            );
            app.set_reduce_motion(false);
        });
        cx.refresh().unwrap();
        assert_eq!(
            cx.debug_bounds("project-view-highlight").unwrap(),
            grid_bounds
        );
        cx.update(|window, app| {
            let focus = library.read(app).project_focus[id].open.clone();
            window.focus(&focus, app);
        });
        cx.simulate_keystrokes("enter");
        cx.update(|_, app| {
            let selection = library.read(app).selection.as_ref().expect("open project");
            assert_eq!(selection.project.id, id);
            let editor = selection.tabs[0].editor.as_ref().unwrap().as_ref().unwrap();
            assert_eq!(editor.state.read(app).value().as_ref(), "A line of LaTeX\n");
        });
        click(cx, "tree/sections");
        cx.update(|_, app| {
            let selection = library.read(app).selection.as_ref().unwrap();
            assert!(!selection.expanded_folders.contains("sections"));
        });
        cx.simulate_keystrokes("space");
        cx.update(|_, app| {
            let selection = library.read(app).selection.as_ref().unwrap();
            assert!(selection.expanded_folders.contains("sections"));
        });
        cx.simulate_keystrokes("tab enter");
        cx.update(|window, app| {
            let selection = library.read(app).selection.as_ref().unwrap();
            assert_eq!(selection.file.as_deref(), Some("sections/abstract.tex"));
            assert_eq!(selection.tabs.len(), 2);
            let editor = selection.tabs[1]
                .editor
                .as_ref()
                .unwrap()
                .as_ref()
                .unwrap()
                .state
                .clone();
            assert_eq!(editor.read(app).value().as_ref(), "An abstract\n");
            editor.update(app, |editor, cx| {
                editor.set_cursor_position(gpui_component::input::Position::new(0, 11), window, cx);
            });
        });
        cx.update(|window, app| {
            window.dispatch_keystroke(gpui::Keystroke::parse("enter").unwrap(), app);
        });
        cx.update(|window, app| {
            assert!(library.read(app).save_task.is_some());
            window.dispatch_keystroke(gpui::Keystroke::parse("A").unwrap(), app);
        });
        cx.update(|_, app| assert_eq!(library.read(app).save_queue.len(), 1));
        cx.simulate_input(" draft");
        assert_eq!(
            fs::read_to_string(project.join("sections/abstract.tex")).unwrap(),
            "An abstract\nA draft\n"
        );
        cx.update(|window, app| {
            library.update(app, |library, cx| {
                assert!(library.toasts.is_empty());
                library.save_active_file(window, cx);
                assert_eq!(library.toasts[0].message, "File saved");
            });
        });
        cx.executor().advance_clock(Duration::from_secs(3));
        cx.run_until_parked();
        cx.update(|_, app| {
            assert!(library.read(app).toasts.is_empty());
            let selection = library.read(app).selection.as_ref().unwrap();
            let versions = selection.versions.as_ref().unwrap().as_ref().unwrap();
            assert_eq!(versions.len(), 2);
            assert_eq!(versions[0].sequence, 2);
        });
        cx.update(|window, app| {
            let selection = library.read(app).selection.as_ref().unwrap();
            let focus = selection.tabs[0].open_focus.clone();
            window.focus(&focus, app);
        });
        cx.simulate_keystrokes("enter");
        cx.update(|_, app| {
            let selection = library.read(app).selection.as_ref().unwrap();
            assert_eq!(selection.file.as_deref(), Some("main.tex"));
            assert_eq!(selection.tabs.len(), 2);
        });
        cx.simulate_keystrokes("tab enter");
        cx.update(|window, app| {
            let selection = library.read(app).selection.as_ref().unwrap();
            assert_eq!(selection.file.as_deref(), Some("sections/abstract.tex"));
            assert_eq!(selection.tabs.len(), 1);
            assert!(selection.tabs[0].open_focus.is_focused(window));
            let editor = selection.tabs[0].editor.as_ref().unwrap().as_ref().unwrap();
            assert_eq!(
                editor.state.read(app).value().as_ref(),
                "An abstract\nA draft\n"
            );
        });
        cx.simulate_keystrokes("tab enter");
        cx.update(|window, app| {
            let library = library.read(app);
            let selection = library.selection.as_ref().unwrap();
            assert!(selection.file.is_none());
            assert!(selection.tabs.is_empty());
            assert!(library.home_focus.is_focused(window));
        });
        click(cx, "project-tools");
        cx.update(|_, app| {
            let selection = library.read(app).selection.as_ref().unwrap();
            assert_eq!(selection.tool, Some(WorkspaceTool::Logs));
        });
        click(cx, "tool-versions");
        cx.update(|_, app| {
            let selection = library.read(app).selection.as_ref().unwrap();
            assert_eq!(selection.tool, Some(WorkspaceTool::Versions));
        });
        click(cx, "compare-version-1");
        cx.update(|_, app| {
            let selection = library.read(app).selection.as_ref().unwrap();
            let comparison = selection.comparisons.values().next().unwrap();
            let changes = comparison.changes.as_ref().unwrap().as_ref().unwrap();
            assert_eq!(changes.len(), 1);
            assert_eq!(changes[0].name, "sections/abstract.tex");
        });
        click(cx, "compared-file-1-0");
        cx.update(|_, app| {
            let selection = library.read(app).selection.as_ref().unwrap();
            let comparison = selection.comparisons.values().next().unwrap();
            let file = &comparison.files[&0];
            let lines = file.lines.as_ref().unwrap().as_ref().unwrap();
            let current = &lines.current.as_ref().unwrap().content;
            assert_eq!(current.lines[current.changed_indices[0]].text, "A draft");
        });
        click(cx, "tool-comments");
        cx.update(|_, app| {
            let selection = library.read(app).selection.as_ref().unwrap();
            assert_eq!(selection.tool, Some(WorkspaceTool::Comments));
            let comments = selection.comments.as_ref().unwrap().as_ref().unwrap();
            assert_eq!(comments[0].replies[0].text, "Checked");
            assert!(comments[0].resolved);
        });
        click(cx, "comment-reference-fixture-comment");
        cx.update(|_, app| {
            let library = library.read(app);
            let selection = library.selection.as_ref().unwrap();
            assert_eq!(selection.file.as_deref(), Some("sections/abstract.tex"));
            let editor = selection.tabs[0].editor.as_ref().unwrap().as_ref().unwrap();
            assert_eq!(
                editor.state.read(app).cursor_position(),
                gpui_component::input::Position::new(0, 3)
            );
            assert!(selection.comment_status.is_none());
        });
        fs::write(project.join("sections/abstract.tex"), "An external edit\n").unwrap();
        cx.simulate_input("x");
        cx.update(|window, app| {
            let library = library.read(app);
            let selection = library.selection.as_ref().unwrap();
            let editor = selection.tabs[0].editor.as_ref().unwrap().as_ref().unwrap();
            assert!(
                editor
                    .save_error
                    .as_ref()
                    .unwrap()
                    .contains("changed on disk")
            );
            assert!(
                editor
                    .state
                    .read(app)
                    .value()
                    .as_ref()
                    .contains("xabstract")
            );
            let focus = library.home_focus.clone();
            window.focus(&focus, app);
        });
        cx.simulate_keystrokes("enter");
        prompt_view::answer(cx, false);
        cx.run_until_parked();
        cx.update(|_, app| assert!(library.read(app).selection.is_some()));
        cx.simulate_keystrokes("enter");
        cx.refresh().unwrap();
        cx.update(|window, app| assert!(window.has_active_dialog(app)));
        cx.simulate_keystrokes("tab space");
        cx.update(|window, app| assert!(!window.has_active_dialog(app)));
        cx.run_until_parked();
        cx.update(|window, app| {
            let library = library.read(app);
            assert!(library.selection.is_none());
            assert!(library.catalog.is_grid());
            assert!(library.project_focus[id].open.is_focused(window));
        });
        assert_eq!(
            fs::read_to_string(project.join("sections/abstract.tex")).unwrap(),
            "An external edit\n"
        );
    }
}
