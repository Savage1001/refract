#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

use gpui::{
    AnyElement, App, Bounds, Context, Entity, FocusHandle, Focusable as _, FontWeight, KeyBinding,
    Pixels, ScrollHandle, SharedString, StyleRefinement, Subscription, Task, TestSupportExt as _,
    Window, WindowBounds, WindowOptions, actions, canvas, div, img, prelude::*, px, rgb, size, svg,
};
use gpui_component::{
    Root, Sizable, Theme, ThemeMode,
    button::{Button, ButtonVariants},
    input::{EditorState, Input, InputEvent, InputState},
    scroll::ScrollbarAxis,
};
use refract_native::assistant_runtime::{CodexWarmSession, WarmAssistantPool};
use refract_native::assistant_tools::AssistantToolServer;
use refract_native::comments::{Comment, read_comments};
use refract_native::profile_path::Profile;
use refract_native::project_catalog::matches_query;
use refract_native::versions::{
    Version, list_versions, recover_startup_projects, restore_project_version,
    restore_version_file, retry_retained_restore_stages, snapshot_project_with_retention,
};
use refract_native::workspace_layout::{
    Divider, Pane, PaneSettings, WORKSPACE_HEADER_HEIGHT, WorkspaceLayout,
};
use refract_native::{
    Project, ProjectEntry, ProjectFilePath, list_projects, project_tree, recover_tab_projects,
    save_source,
};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet, VecDeque},
    fs, io,
    path::PathBuf,
    rc::Rc,
    sync::Arc,
    time::Duration,
};

mod account_settings_view;
mod asset_image;
mod asset_view;
mod async_persistence;
mod bootstrap;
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
mod file_tree_view;
mod instance;
mod keybinds_catalog;
mod library_list_view;
#[cfg(all(target_os = "macos", feature = "ui-tests", not(test)))]
mod macos_capture;
mod math_image;
mod outline_view;
mod palette;
#[cfg(all(test, any(windows, feature = "ui-tests")))]
mod pdf_test_fixture;
mod pdf_view;
mod project_catalog_view;
mod project_drag;
mod project_folders_view;
mod project_import_view;
mod project_info_view;
mod project_management_view;
mod project_tab_search;
mod project_tab_strip;
mod project_tabs;
mod project_thumbnails;
mod project_view_transition;
mod prompt_view;
mod settings_view;
mod sidebar_disclosure;
mod source_theme;
mod synctex_view;
mod tracked_label;
mod ui_common;
mod version_view;
mod vertically_lifted_card;
#[cfg(windows)]
mod window_chrome;
mod workspace_layout_view;
mod workspace_motion;
mod workspace_tools;
mod workspace_view;
mod write_lane;

use asset_view::{AssetPreview, LoadedFile, load_file};
use async_persistence::AsyncPersistence;
pub(crate) use bootstrap::{
    initial_window_bounds, initialize_app, quit_when_last_window_closes, save_window_maximized,
};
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
use file_tree_view::FileTreePane;
pub(crate) use file_tree_view::{
    FileDropZone, FileTreeDrag, FileTreeScroll, collect_expanded_folders,
    expanded_folders_fingerprint, file_tree_row_height, folder_children, folder_contains_focused,
    preferred_source, visible_folder_extent,
};
pub(crate) use library_list_view::{PROJECT_ACTIONS_GAP, PROJECT_DATE_WIDTH};
use outline_view::OutlinePane;
pub(crate) use palette::{
    DESKTOP_SCROLLBAR_WIDTH, Palette, desktop_scrollbar, project_tile_height,
};
use project_catalog_view::ProjectCatalogView;
use project_folders_view::ProjectFolders;
use project_import_view::ImportDraft;
use project_info_view::ProjectInfoState;
use project_management_view::{ProjectFocus, RenameDraft};
use project_tabs::{ProjectTabs, TabBinding};
use project_thumbnails::ProjectThumbnails;
use project_view_transition::{
    CardKey, MovingCard, ProjectCardBounds, ProjectCardContent, ProjectCardMorph, ProjectViewSlide,
    TransitioningCard,
};
use settings_view::SettingsView;
use sidebar_disclosure::{DisclosureFrame, DisclosureTarget, SidebarDisclosure, SidebarGeometry};
use synctex_view::RunningSync;
pub(crate) use ui_common::{
    REFRACT_LOGO, dialog_form_footer, dialog_title, grab_cursor, monospace_font, tool_heading,
};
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
    file: ProjectFilePath,
    explicit: bool,
}

struct Library {
    projects_dir: PathBuf,
    profile: Profile,
    tab: Option<TabBinding>,
    open_projects: HashMap<String, Project>,
    catalog_promotions: HashMap<String, Project>,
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
    warm_pool: std::sync::Arc<WarmAssistantPool<CodexWarmSession>>,
    _app_quit: Subscription,
    warm_tool_server: Option<std::sync::Arc<AssistantToolServer>>,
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
    editor_views: Rc<RefCell<EditorViews>>,
    commands: Commands,
    outline: Entity<OutlinePane>,
    comments_task: Option<Task<()>>,
    comment_write_task: Option<Task<()>>,
    comment_drafts: HashMap<String, CommentDrafts>,
    save_task: Option<Task<()>>,
    save_debounce_timer: Option<Task<()>>,
    /// Serialized background writer for preferences, project folders,
    /// workspace layout, and window state (see `async_persistence`).
    persistence: AsyncPersistence,
    /// Last project-folders state known to be on disk (initially the
    /// startup read; advanced only by successful background writes).
    /// A failed folder write restores this, not the optimistic pre-edit
    /// state, so the UI never diverges from disk.
    last_persisted_project_folders: ProjectFolders,
    toasts: Vec<Toast>,
    save_queue: VecDeque<SourceSave>,
    build_task: Option<RunningBuild>,
    sync_task: Option<RunningSync>,
    #[cfg(all(test, feature = "ui-tests"))]
    test_compiler: Option<compile_view::Compiler>,
    snapshot_task: Option<Task<()>>,
    snapshot_timer: Option<Task<()>>,
    snapshot_needed: bool,
    restore_task: Option<Task<()>>,
    pending_navigations: VecDeque<Navigation>,
    discard_prompt: Option<Task<()>>,
    /// Set while an exit navigation waits for background persistence to
    /// drain before the window is removed or the updater launches.
    exit_task: Option<Task<()>>,
    focus_handle: FocusHandle,
    project_focus: HashMap<String, ProjectFocus>,
    home_focus: FocusHandle,
    catalog: ProjectCatalogView,
    settings: SettingsView,
    thumbnails: ProjectThumbnails,
    workspace_layout: WorkspaceLayout,
    divider_drag: Option<DividerDrag>,
    preview_pane_focus: FocusHandle,
    /// Renders of this Library (see pane render_count fields): lets tests
    /// prove a pane-only notification does not re-render sibling panes.
    render_count: usize,
    sidebar_collapse_focus: FocusHandle,
    sidebar_body_focus: FocusHandle,
    sidebar_resize_focus: FocusHandle,
    chat_resize_focus: FocusHandle,
    /// Eased hover/focus/drag highlight state for the vertical dividers,
    /// mirroring the chat grab pill's motion language.
    sidebar_glow: Rc<workspace_layout_view::DividerGlow>,
    editor_glow: Rc<workspace_layout_view::DividerGlow>,
    last_tool: WorkspaceTool,
}

struct Selection {
    project: Project,
    project_directory: PathBuf,
    tree: Option<io::Result<Vec<ProjectEntry>>>,
    /// Bumped by every `set_tree`, so the file-tree pane can recompute
    /// its flattened rows only when the tree actually changed.
    tree_revision: u64,
    file_thumbnails: FileThumbnails,
    /// The sidebar file tree as its own entity (see `OutlinePane`):
    /// rendered as a cached child, so unrelated Library updates skip it.
    file_tree: Entity<FileTreePane>,

    expanded_folders: HashSet<ProjectFilePath>,
    tree_root_names: Rc<[String]>,
    tree_child_names: HashMap<ProjectFilePath, Rc<[String]>>,
    file_drag_rows: Rc<RefCell<HashMap<ProjectFilePath, file_move_view::EntryDropRow>>>,
    file_drag_measure_scheduled: Rc<Cell<bool>>,
    file_drag: Option<file_move_view::EntryDragMotion>,
    entry_landing: Option<(
        project_drag::DragLanding,
        gpui::Bounds<Pixels>,
        ProjectFilePath,
    )>,
    file_order: file_move_view::FileOrder,
    entry_reorder: Option<file_move_view::EntryReorder>,
    sidebar_disclosure: SidebarDisclosure,
    sidebar_fade: LayoutFade,
    sidebar_slide: Cell<Option<SidebarSlide>>,
    entry_action_focus: Option<(ProjectFilePath, FocusHandle)>,
    file_search: FileSearch,
    conversation: Entity<ConversationPane>,
    file: Option<ProjectFilePath>,
    asset_preview: Option<AssetPreview>,
    tabs: Vec<FileTab>,
    tool: Option<WorkspaceTool>,
    workspace_motion: WorkspaceMotion,
    tools_expansion: Option<ToolsExpansion>,
    project_info: Option<ProjectInfoState>,
    build_logs: Option<BuildLogView>,
    focus_source_on_load: bool,
    versions: Option<io::Result<Vec<Version>>>,
    pruned_versions: usize,
    removed_orphan_archives: usize,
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
    /// Mark the file-tree pane dirty. Called at mutation sites
    /// (outside Library render) so the pane is already dirty when
    /// the next Library render draws its cached subtree, avoiding
    /// the one-frame stale frame a mid-render notify can suffer.
    /// `needs_sync` in the pane remains as a safety net for any
    /// site missed here.
    fn notify_file_tree(&self, cx: &mut App) {
        gpui::App::notify(cx, self.file_tree.entity_id());
    }

    fn set_tree(&mut self, mut tree: io::Result<Vec<ProjectEntry>>, cx: &mut App) {
        if let Ok(entries) = &mut tree {
            self.file_order.apply(&ProjectFilePath::ROOT, entries);
        }
        self.entry_reorder = None;
        self.sidebar_disclosure
            .tree_changed(tree.as_deref().unwrap_or_default());
        self.tree = Some(tree);
        self.tree_revision = self.tree_revision.wrapping_add(1);
        self.refresh_tree_name_cache();
        if let Some(motion) = &mut self.file_drag {
            motion.rearm_rows();
            self.file_drag_rows.borrow_mut().clear();
        }
        self.file_thumbnails.tree_changed();
        self.notify_file_tree(cx);
    }

    fn refresh_tree_name_cache(&mut self) {
        match &self.tree {
            Some(Ok(entries)) => {
                self.tree_root_names = entries.iter().map(|entry| entry.name.clone()).collect();
                self.tree_child_names.clear();
                cache_tree_child_names(entries, &mut self.tree_child_names);
            }
            _ => {
                self.tree_root_names = Rc::default();
                self.tree_child_names.clear();
            }
        }
    }
}

fn cache_tree_child_names(
    entries: &[ProjectEntry],
    child_names: &mut HashMap<ProjectFilePath, Rc<[String]>>,
) {
    for entry in entries {
        if let Some(children) = &entry.children {
            child_names.insert(
                entry.path.clone(),
                children.iter().map(|child| child.name.clone()).collect(),
            );
            cache_tree_child_names(children, child_names);
        }
    }
}

struct FileTab {
    path: ProjectFilePath,
    open_focus: FocusHandle,
    close_focus: FocusHandle,
    editor: Option<io::Result<EditorDocument>>,
}

struct EditorDocument {
    state: Entity<EditorState>,
    saved: Arc<str>,
    saved_hash: [u8; 32],
    saved_len: usize,
    dirty: bool,
    save_error: Option<String>,
    revision: u64,
    saved_revision: u64,
    _autosave: Subscription,
    _editor_selection: Subscription,
}

impl EditorDocument {
    /// Whether the editor rope still equals the saved text. Borrows the
    /// rope and compares chunk-wise, so it never materializes the document.
    fn matches_saved(&self, cx: &App) -> bool {
        self.state.read(cx).text().eq(&*self.saved)
    }
}

#[derive(Clone)]
enum Navigation {
    CloseFile(ProjectFilePath),
    Projects,
    CloseProjectTab,
    CloseWindow,
    RestartForUpdate,
}

impl Navigation {
    fn exits(&self) -> bool {
        matches!(self, Self::CloseWindow | Self::RestartForUpdate)
    }
}

/// Outcome of dispatching a navigation: handled now, deferred until the
/// write lane drains, or blocked by a prompt/draft guard. The caller owns
/// re-queueing deferred/blocked requests so FIFO order is preserved.
enum DispatchOutcome {
    Done,
    Deferred(Navigation),
    Blocked(Navigation),
}

#[derive(Clone, Copy)]
enum RestoreKind {
    File,
    Project,
}

impl Library {
    #[cfg(all(test, feature = "ui-tests"))]
    fn new(projects_dir: PathBuf, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::new_view(
            projects_dir,
            AsyncPersistence::default(),
            Rc::default(),
            None,
            None,
            window,
            cx,
        )
    }

    fn load_initial_projects(
        projects_dir: &std::path::Path,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let path = projects_dir.to_path_buf();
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
            let draft_warnings = recover_tab_projects(&path).unwrap_or_else(|error| {
                vec![format!("Couldn’t recover new project tabs. {error}")]
            });
            let projects = list_projects(&path)?;
            let mut recovery = recover_startup_projects(&path, projects);
            recovery.warnings.extend(draft_warnings);
            Ok(recovery)
        });
        cx.spawn_in(window, async move |library, cx| {
            let (projects, recovery_warnings) = match load.await {
                Ok(recovery) => (Ok(recovery.projects), recovery.warnings),
                Err(error) => (Err(error), Vec::new()),
            };
            let _ = library.update_in(cx, |library, window, cx| {
                library
                    .catalog
                    .reload_preferences(&library.persistence, window, cx);
                library
                    .outline
                    .update(cx, |outline, _| outline.reload_height());
                library.set_projects(projects, window, cx);
                if let Some(tab) = &library.tab {
                    // Deferred because this library is mid-update. The
                    // tab strip reopens the previous session's tabs from
                    // the project list settled above (post-migration and
                    // post-recovery); a failed load leaves them saved
                    // for the next launch.
                    tab.defer(window, cx, |tabs, window, cx| {
                        tabs.restore_saved_tabs(window, cx);
                        cx.notify();
                    });
                }
                if !recovery_warnings.is_empty() {
                    for warning in &recovery_warnings {
                        eprintln!("{warning}");
                    }
                    let message = if recovery_warnings.len() == 1 {
                        recovery_warnings.into_iter().next().expect("one warning")
                    } else {
                        format!(
                            "{} project recovery issues needed attention at startup: {}",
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
    }

    fn new_view(
        projects_dir: PathBuf,
        persistence: AsyncPersistence,
        editor_views: Rc<RefCell<EditorViews>>,
        tab: Option<TabBinding>,
        account_profile: Option<account_settings_view::AccountProfile>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let library_view = tab.as_ref().is_none_or(TabBinding::is_home);
        if library_view {
            Self::load_initial_projects(&projects_dir, window, cx);
        }
        let focus_handle = cx.focus_handle();
        if library_view {
            window.focus(&focus_handle, cx);
        }
        let owner = cx.weak_entity();
        let window_id = window.window_handle().window_id();
        // Cancel the drag before bindings on the focused control handle Escape.
        let drag_keys = cx.intercept_keystrokes(move |event, window, app| {
            if event.keystroke.key != "escape" || window.window_handle().window_id() != window_id {
                return;
            }
            let _ = owner.update(app, |library, cx| {
                if library.is_active_tab()
                    && (library.selection.is_some()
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
            if view.is_active_tab() {
                view.sync_pdf_visibility(window, cx);
                cx.notify();
            }
        })
        .detach();
        cx.observe_window_activation(window, |view, window, cx| {
            if view.is_active_tab() && !window.is_window_active() {
                let slides = view.catalog.folder_slides.get_mut();
                let folder_slide = !slides.is_empty();
                slides.clear();
                view.queue_file_drag_return(window, cx);
                if view.settle_sidebar_disclosure(cx) || folder_slide {
                    cx.notify();
                }
            }
        })
        .detach();
        if library_view {
            palette::apply_theme_preference(Some(window), cx);
        }
        cx.observe_window_appearance(window, |view, window, cx| {
            if view.tab.as_ref().is_none_or(TabBinding::is_home) {
                // Only follows the OS appearance while the preference is
                // Follow system; explicit Light/Dark overrides win.
                let system_mode = ThemeMode::from(window.appearance());
                palette::sync_system_theme(cx, Some(window), system_mode);
            }
            if view.is_active_tab() {
                let editor_focused = view
                    .active_editor()
                    .is_some_and(|input| input.read(cx).focus_handle(cx).is_focused(window));
                source_theme::set_editor_focus(editor_focused, cx);
            }
            cx.notify();
        })
        .detach();
        let outline_owner = cx.weak_entity();
        let outline_dir = projects_dir.clone();
        // One writer shared with the outline pane, so the exit drain in
        // `navigate` also awaits pending outline-height writes (their
        // per-job callbacks keep reporting to the right entity) and sees
        // their failures in the writer's shared critical-error queue.
        let outline_persistence = persistence.clone();
        let outline = cx.new(move |cx| {
            OutlinePane::new(&outline_dir, outline_owner.clone(), outline_persistence, cx)
        });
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
        let last_persisted_project_folders = catalog.folders.clone();
        let settings = SettingsView::new(&projects_dir, account_profile, window, cx);
        let profile = Profile::from_projects_dir(&projects_dir);
        let workspace_layout = WorkspaceLayout::default();
        let warm_pool = std::sync::Arc::new(WarmAssistantPool::default());
        // GPUI quit paths may exit without dropping entities, which would
        // orphan a warm provider process in its own process group. Tear
        // it down deterministically on app quit.
        let quit_pool = Arc::downgrade(&warm_pool);
        let app_quit = cx.on_app_quit(move |_, _| {
            // `shutdown`, not `invalidate`: a turn may own a checked-out
            // session that invalidation alone cannot stop.
            if let Some(pool) = quit_pool.upgrade() {
                pool.shutdown();
            }
            std::future::ready(())
        });
        Self {
            projects_dir,
            profile,
            tab,
            open_projects: HashMap::new(),
            catalog_promotions: HashMap::new(),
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

            project_name_focus: cx.focus_handle().tab_stop(true).tab_index(0),
            keyboard_focus: false,
            rename_draft: None,
            selection: None,
            warm_pool,
            _app_quit: app_quit,
            warm_tool_server: None,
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
            editor_views,
            commands: Commands::default(),
            outline,
            comments_task: None,
            comment_write_task: None,
            comment_drafts: HashMap::new(),
            save_task: None,
            save_debounce_timer: None,
            persistence,
            last_persisted_project_folders,
            toasts: Vec::new(),
            save_queue: VecDeque::new(),
            build_task: None,
            sync_task: None,
            #[cfg(all(test, feature = "ui-tests"))]
            test_compiler: None,
            snapshot_task: None,
            snapshot_timer: None,
            snapshot_needed: false,
            restore_task: None,
            pending_navigations: VecDeque::new(),
            discard_prompt: None,
            exit_task: None,
            focus_handle,
            project_focus: HashMap::new(),
            home_focus: cx.focus_handle().tab_stop(true).tab_index(0),
            catalog,
            settings,
            thumbnails: ProjectThumbnails::default(),
            workspace_layout,
            divider_drag: None,
            preview_pane_focus: cx.focus_handle().tab_stop(true).tab_index(3),
            render_count: 0,
            sidebar_collapse_focus: cx.focus_handle().tab_stop(true).tab_index(1),
            sidebar_body_focus: cx.focus_handle(),
            sidebar_resize_focus: cx.focus_handle().tab_stop(true).tab_index(4),
            chat_resize_focus: cx.focus_handle().tab_stop(true).tab_index(4),
            sidebar_glow: Rc::new(workspace_layout_view::DividerGlow::new()),
            editor_glow: Rc::new(workspace_layout_view::DividerGlow::new()),
            last_tool: WorkspaceTool::Logs,
        }
    }

    fn open_project(&mut self, project: Project, window: &mut Window, cx: &mut Context<Self>) {
        if self.project_action_prompt.is_some()
            || self.deleted_projects_dialog.is_some()
            || self.project_action_source.as_deref() == Some(project.id.as_str())
            || self.tab.as_ref().is_some_and(TabBinding::is_home)
                && self.project_rename_task.is_some()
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
        if let Some(tab) = self.tab.as_ref().filter(|tab| tab.is_home()) {
            tab.defer(window, cx, move |tabs, window, cx| {
                tabs.open_project(project, window, cx);
            });
            return;
        }
        // The old profile-wide setting seeds projects without their own saved layout.
        let path = self.profile.project_workspace_layout_file(&project.id);
        let settings = if path.exists() {
            PaneSettings::read(&path)
        } else {
            PaneSettings::read(&self.profile.workspace_layout_file())
        };
        self.workspace_layout = WorkspaceLayout::from_settings(settings);
        self.discard_warm_assistant();
        let file = project
            .root_path()
            .unwrap_or_else(|| ProjectFilePath::new("main.tex").expect("valid fallback root"));
        if let Some(selection) = &mut self.selection {
            selection.file_thumbnails.clear(window);
            selection
                .conversation
                .update(cx, |pane, _| pane.clear_thumbnails(window));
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
            tree_revision: 0,
            file_thumbnails: FileThumbnails::default(),
            file_tree: {
                let owner = cx.weak_entity();
                cx.new(move |cx| FileTreePane::new(owner, cx))
            },

            expanded_folders: HashSet::new(),
            tree_root_names: Rc::default(),
            tree_child_names: HashMap::new(),
            file_drag_rows: Rc::default(),
            file_drag_measure_scheduled: Rc::new(Cell::new(false)),
            file_drag: None,
            entry_landing: None,
            file_order,
            entry_reorder: None,
            sidebar_disclosure: SidebarDisclosure::default(),
            sidebar_fade: LayoutFade::new(cx, 0.8),
            sidebar_slide: Cell::default(),
            entry_action_focus: None,
            file_search: FileSearch::new(window, cx),
            conversation: {
                let owner = cx.weak_entity();
                cx.new(move |cx| ConversationPane::new(owner, cx))
            },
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
            pruned_versions: 0,
            removed_orphan_archives: 0,
            restore_error: None,
            retained_restore_stages: false,
            comparisons: HashMap::new(),
            comments: None,
            comment_error: None,
            pending_comment: None,
            pending_source_jump: None,
            comment_status: None,
            build: WorkspaceBuild::new(cx),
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
                    selection.set_tree(tree, cx);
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
        if self.is_active_tab() {
            window.focus(&self.project_name_focus, cx);
        }
    }

    /// Open a project as a new tab without switching to it
    /// (middle-click on the home screen). In the tabbed window this
    /// attaches the tab in the background and stays on Home; a
    /// standalone library has no tabs to background into, so it
    /// falls back to a normal open.
    fn open_project_in_background(
        &mut self,
        project: Project,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.project_action_prompt.is_some()
            || self.deleted_projects_dialog.is_some()
            || self.project_action_source.as_deref() == Some(project.id.as_str())
            || self.tab.as_ref().is_some_and(TabBinding::is_home)
                && self.project_rename_task.is_some()
        {
            return;
        }
        // A background open must not leave another project's menu
        // (or an entry menu) stuck open over the home screen.
        let menus_open = self.project_menu.is_some() || self.entry_menu.is_some();
        self.project_menu = None;
        self.entry_menu = None;
        if menus_open {
            cx.notify();
        }
        if let Some(tab) = self.tab.as_ref().filter(|tab| tab.is_home()) {
            tab.defer(window, cx, move |tabs, window, cx| {
                tabs.open_project_in_background(project, window, cx);
            });
            return;
        }
        self.open_project(project, window, cx);
    }

    fn open_file(&mut self, file: ProjectFilePath, window: &mut Window, cx: &mut Context<Self>) {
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
        selection.notify_file_tree(cx);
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
        self.outline.update(cx, |outline, _| outline.clear(window));
        let project = selection.project.clone();
        let path = self.projects_dir.clone();
        let opened_file = file.clone();
        let load = cx.background_executor().spawn(async move {
            load_file(&path, &project, &opened_file).map(|loaded| {
                let digest = match &loaded {
                    LoadedFile::Text(source) => Some(editor_views::source_digest(source)),
                    LoadedFile::Asset(_) => None,
                };
                (loaded, digest)
            })
        });
        self.preview_task = Some(cx.spawn_in(window, async move |library, cx| {
            let source = load.await;
            let _ = library.update_in(cx, |library, window, cx| {
                let active = library.is_active_tab();
                let Some(selection) = &mut library.selection else {
                    return;
                };
                let Some(tab) = selection.tabs.iter_mut().find(|tab| tab.path == file) else {
                    return;
                };
                let source = match source {
                    Ok((LoadedFile::Text(source), digest)) => Ok((source, digest)),
                    Err(error) => Err(error),
                    Ok((LoadedFile::Asset(asset), _)) => {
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
                tab.editor = Some(source.map(|(source, digest)| {
                    let (saved_hash, saved_len) =
                        digest.unwrap_or_else(|| editor_views::source_digest(&source));
                    let state = library
                        .editor_views
                        .borrow_mut()
                        .restore(&selection.project.id, &file, saved_hash, saved_len)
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
                        saved: source.into(),
                        saved_hash,
                        saved_len,
                        dirty: false,
                        save_error: None,
                        revision: 0,
                        saved_revision: 0,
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
                if active {
                    library.apply_pending_source_target(window, cx);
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

    fn apply_pending_source_target(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.active_editor() else {
            return;
        };
        // A SyncTeX source jump deferred while this tab was inactive still
        // has to reveal the editor before the deferred selection and focus
        // land, matching an active jump.
        let reveal_editor = self.selection.as_ref().is_some_and(|selection| {
            selection
                .pending_source_jump
                .as_ref()
                .is_some_and(|(target, _)| selection.file.as_deref() == Some(target.file.as_str()))
        });
        if reveal_editor {
            self.reveal_workspace_pane(Pane::Editor, window, cx);
        }
        let Some(selection) = &mut self.selection else {
            return;
        };
        if let Some(comment) = selection.pending_comment.take() {
            selection.comment_status = Self::jump_to_comment(&editor, &comment, window, cx);
        }
        if let Some((target, word)) = selection.pending_source_jump.take()
            && selection.file.as_deref() == Some(target.file.as_str())
        {
            Self::select_source_line(&editor, target.line, word.as_ref(), window, cx);
        }
        if let Some(hit) = selection.file_search.pending_hit.take()
            && selection.file.as_ref() == Some(&hit.file)
        {
            Self::select_search_hit(&editor, &hit, window, cx);
        }
        if std::mem::take(&mut selection.focus_source_on_load) {
            editor.update(cx, |editor, cx| editor.focus(window, cx));
        }
    }

    fn watch_source(
        state: &Entity<EditorState>,
        file: &ProjectFilePath,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Subscription {
        let file = file.clone();
        cx.subscribe_in(
            state,
            window,
            move |library, editor, event: &InputEvent, window, cx| {
                library.update_commands_for_input(editor, event, window, cx);
                if matches!(event, InputEvent::Focus | InputEvent::Blur) {
                    source_theme::set_editor_focus(matches!(event, InputEvent::Focus), cx);
                    cx.notify();
                }
                if matches!(event, InputEvent::Change) {
                    library.mark_editor_edited(&file);
                    library.queue_save(&file, false, window, cx);
                    library.sync_find_selection(editor, true, window, cx);
                    library.refresh_outline(editor, window, cx);
                }
            },
        )
    }

    fn mark_editor_edited(&mut self, file: &ProjectFilePath) {
        let document = self
            .selection
            .as_mut()
            .and_then(|selection| selection.tabs.iter_mut().find(|tab| tab.path == *file))
            .and_then(|tab| tab.editor.as_mut()?.as_mut().ok());
        if let Some(document) = document {
            document.revision = document.revision.wrapping_add(1);
            document.dirty = true;
        }
    }

    fn close_file(&mut self, file: &ProjectFilePath, window: &mut Window, cx: &mut Context<Self>) {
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
                .borrow_mut()
                .remember(&selection.project.id, tab.path, editor, cx);
        }
        if selection.file.as_deref() == Some(file.as_str()) {
            if let Some(last) = selection.tabs.last() {
                let path = last.path.clone();
                self.open_file(path, window, cx);
            } else {
                self.preview_task = None;
                self.editor_find.hide(cx);
                self.commands.close();
                self.outline.update(cx, |outline, _| outline.clear(window));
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
        // Closing can be the moment a no-write debounced save drains
        // (edits undone back to the saved text): nothing else resumes
        // the build that those edits invalidated, so kick it here — but
        // only once navigation drains, lest a queued navigation have to
        // wait for (or cancel) a build it outranks.
        if !self.has_pending_navigation() {
            self.start_queued_build(window, cx);
        }
        cx.notify();
    }

    fn release_project(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<Project> {
        self.discard_warm_assistant();
        self.tree_task = None;
        self.divider_drag = None;
        self.entry_menu = None;
        self.preview_task = None;
        self.editor_find.hide(cx);
        self.commands.close();
        self.outline.update(cx, |outline, _| outline.clear(window));
        self.comments_task = None;
        self.selection.take().map(|mut previous| {
            previous.file_thumbnails.clear(window);
            previous
                .conversation
                .update(cx, |pane, _| pane.clear_thumbnails(window));
            for tab in previous.tabs.drain(..) {
                if let Some(Ok(editor)) = tab.editor {
                    self.editor_views.borrow_mut().remember(
                        &previous.project.id,
                        tab.path,
                        editor,
                        cx,
                    );
                }
            }
            previous
                .build
                .preview
                .update(cx, |preview, _| preview.release(window));
            if self.is_active_tab() {
                // The active preview owns the global worker cache. Keep it
                // available when releasing another tab.
                pdf_view::forget_cached_pdf();
            }
            if let Some(asset) = previous.asset_preview {
                asset.release(window);
            }
            previous.project
        })
    }

    fn return_to_projects(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(project) = self.release_project(window, cx) {
            let query = self.project_query.read(cx).value().to_lowercase();
            if let Some(focus) = self
                .project_focus
                .get(&project.id)
                .filter(|_| matches_query(&project, &query))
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

    fn settle_sidebar_disclosure(&self, cx: &mut App) -> bool {
        let settled = self
            .selection
            .as_ref()
            .is_some_and(|selection| selection.sidebar_disclosure.settle());
        if settled && let Some(selection) = &self.selection {
            selection.notify_file_tree(cx);
        }
        settled
    }

    fn resume_sidebar_disclosure(&self, cx: &mut App) -> bool {
        let resumed = self
            .selection
            .as_ref()
            .is_some_and(|selection| selection.sidebar_disclosure.resume(cx));
        if resumed && let Some(selection) = &self.selection {
            selection.notify_file_tree(cx);
        }
        resumed
    }

    fn toggle_folder(
        &mut self,
        path: &str,
        row_bottom: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(selection) = &mut self.selection else {
            return;
        };
        let parsed = ProjectFilePath::new(path)
            .ok()
            .filter(|parsed| !parsed.is_root());
        let mut expanded = false;
        if let Some(parsed) = &parsed {
            expanded = !selection.expanded_folders.remove(parsed);
            if expanded {
                selection.expanded_folders.insert(parsed.clone());
            }
        }
        let shared = SharedString::from(path);
        let focus = selection.sidebar_disclosure.folder_focus(&shared, cx);
        if !expanded && folder_contains_focused(selection, path, window, cx) {
            window.focus(&focus.trigger, cx);
        }
        let scroll_bounds = selection.file_tree.read(cx).scroll_snapshot().bounds;
        let limit = (scroll_bounds.bottom() - row_bottom).max(px(0.));
        let extent = if row_bottom > scroll_bounds.top()
            && let Some(Ok(entries)) = &selection.tree
            && let Some(children) = parsed
                .as_ref()
                .and_then(|parsed| folder_children(entries, parsed))
        {
            visible_folder_extent(children, selection, limit, window)
        } else {
            px(0.)
        };
        let sidebar = self
            .workspace_layout
            .sidebar_width(f32::from(window.viewport_size().width));
        selection.sidebar_disclosure.start(
            DisclosureTarget::Folder(shared),
            &focus.trigger,
            SidebarGeometry::new(window, sidebar),
            extent,
            expanded,
            window,
            cx,
        );
        selection.notify_file_tree(cx);
        cx.notify();
    }

    fn file_to_restore<'a>(&'a self, version: &Version, cx: &App) -> Option<&'a ProjectFilePath> {
        let selection = self.selection.as_ref()?;
        let file = selection.file.as_ref()?;
        (!self.busy(WriteLane::PROJECT_IDLE)
            && !self.has_unsaved_changes(&Navigation::CloseFile(file.clone()), cx)
            && version
                .files
                .iter()
                .any(|name| name.as_str() == file.as_str()))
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
                    selection.set_tree(tree, cx);
                    selection.versions = Some(versions);
                    let mut reload_source = None;
                    match result {
                        Ok(Some(restored)) => {
                            selection.build.invalidate(cx);
                            selection.restore_error = restored.comment_warning.map(|error| format!("Project restored. Comment anchors could not be updated. {error}"));
                            selection.retained_restore_stages |= restored.cleanup_pending != 0;
                            selection.project = restored.project;
                            selection.file = None;
                            selection.tabs.clear();
                            selection.pending_comment = None;
                            selection.comment_status = None;
                            library.preview_task = None;
                            if let Some(Ok(entries)) = &selection.tree {
                                let root = selection.project.root_path().unwrap_or_else(|| {
                                    ProjectFilePath::new("main.tex")
                                        .expect("valid fallback root")
                                });
                                reload_source =
                                    preferred_source(entries, &root).cloned();
                            }
                            if let Some(path) = &reload_source {
                                selection.expanded_folders.extend(path.ancestors());
                            }
                        }
                        Ok(None) => selection.build.invalidate(cx),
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

    fn queue_save(
        &mut self,
        file: &ProjectFilePath,
        explicit: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        // The typing path checks the dirty flag only. Explicit saves also
        // compare the rope for programmatic edits (`set_value` emits no
        // `Change`), which is alloc-free but not the per-keystroke path.
        if let Some(selection) = &mut self.selection
            && selection.tabs.iter().any(|tab| {
                tab.path == file
                    && tab
                        .editor
                        .as_ref()
                        .and_then(|editor| editor.as_ref().ok())
                        .is_some_and(|editor| {
                            editor.dirty || (explicit && !editor.matches_saved(cx))
                        })
            })
        {
            selection.build.invalidate(cx);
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
                file: file.clone(),
                explicit,
            });
        }
        if explicit {
            self.flush_pending_saves(window, cx);
            // An explicit save can drain the queue without a write (the
            // text already matches disk); resume on the next tick so a
            // queued build runs instead of staying invalidated forever.
            cx.spawn_in(window, async move |library, cx| {
                let _ = library.update_in(cx, |library, window, cx| {
                    library.resume_navigation(window, cx);
                    if library.save_task.is_none() && library.save_queue.is_empty() {
                        cx.notify();
                    }
                });
            })
            .detach();
        } else {
            self.schedule_save_debounce(window, cx);
        }
    }

    /// Debounce autosaves: each edit resets the 500ms idle timer (mirroring
    /// `schedule_draft_save` for chat drafts) instead of writing per keystroke.
    fn schedule_save_debounce(&mut self, window: &Window, cx: &mut Context<Self>) {
        let delay = cx.background_executor().timer(Duration::from_millis(500));
        self.save_debounce_timer = Some(cx.spawn_in(window, async move |library, cx| {
            delay.await;
            let _ = library.update_in(cx, |library, window, cx| {
                library.save_debounce_timer = None;
                library.start_next_save(window, cx);
                // The drain may have started no write (text already equals
                // disk, e.g. edits undone within the debounce window): no
                // save completion callback follows, so resume queued
                // navigation/builds and report the lane going idle here.
                library.resume_navigation(window, cx);
                if library.save_task.is_none() && library.save_queue.is_empty() {
                    cx.notify();
                }
            });
        }));
    }

    /// Flush any pending debounced save now: cancel the timer and start the
    /// write lane. Used by explicit saves, before compiling, and on navigation.
    fn flush_pending_saves(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.save_debounce_timer = None;
        self.start_next_save(window, cx);
    }

    fn start_next_save(&mut self, window: &Window, cx: &mut Context<Self>) {
        // Lane-completion callbacks land here directly; an armed debounce
        // timer means the editor is still in a typing burst, so defer to
        // the timer instead of writing early. Explicit flushes clear the
        // timer before calling, as does the timer callback itself.
        if self.save_debounce_timer.is_some() {
            return;
        }
        if self.busy(WriteLane::SAVE_SNAPSHOT) {
            return;
        }
        let (project, file, explicit, expected, edited, had_save_error, edited_revision) = loop {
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
            if document.matches_saved(cx) {
                document.dirty = false;
                document.saved_revision = document.revision;
                if explicit && document.save_error.is_none() {
                    self.show_toast("File saved", false, window, cx);
                }
                continue;
            }
            // The one full materialization per actual write (not per keystroke).
            let edited: Arc<str> = Arc::from(document.state.read(cx).value().as_str());
            let had_save_error = document.save_error.is_some();
            document.save_error = None;
            // Snapshot taken: edits during the flight set `dirty` again.
            document.dirty = false;
            break (
                selection.project.clone(),
                file,
                explicit,
                document.saved.clone(),
                edited,
                had_save_error,
                document.revision,
            );
        };
        let path = self.projects_dir.clone();
        let saved_file = file.clone();
        let save = cx.background_executor().spawn(async move {
            save_source(&path, &project, &saved_file, &expected, &edited).map(move |()| {
                let (hash, len) = editor_views::source_digest(&edited);
                (edited, hash, len)
            })
        });
        self.save_task = Some(cx.spawn_in(window, async move |library, cx| {
            let result = save.await;
            let saved = result.is_ok();
            let _ = library.update_in(cx, |library, window, cx| {
                library.save_task = None;
                if result.is_err() {
                    library.save_queue.retain(|queued| queued.file != file);
                }
                // Only re-render Library when a visible status changed: the
                // error banner appeared/cleared, or an explicit-save toast.
                let mut status_changed = false;
                if let Some(selection) = &mut library.selection {
                    if let Some(document) = selection
                        .tabs
                        .iter_mut()
                        .find(|tab| tab.path == file)
                        .and_then(|tab| tab.editor.as_mut()?.as_mut().ok())
                    {
                        match result {
                            Ok((saved, hash, len)) => {
                                status_changed |= had_save_error;
                                document.saved = saved;
                                document.saved_hash = hash;
                                document.saved_len = len;
                                document.saved_revision = edited_revision;
                            }
                            Err(error) => {
                                status_changed = true;
                                document.save_error = Some(error.to_string());
                                document.dirty = true;
                            }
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
                        status_changed = true;
                    }
                    library.schedule_snapshot(window, cx);
                }
                if library.save_debounce_timer.is_none() {
                    library.start_next_save(window, cx);
                }
                if library.snapshot_timer.is_none() {
                    library.start_snapshot(window, cx);
                }
                library.resume_navigation(window, cx);
                // Also notify when the save lane drained to idle: panes
                // render `busy(PROJECT_IDLE)` controls from Library renders.
                if status_changed || (library.save_task.is_none() && library.save_queue.is_empty())
                {
                    cx.notify();
                }
            });
        }));
    }

    /// Record a background persistence failure on the shared writer. The
    /// next visible render (or exit drain) surfaces queued messages as
    /// error toasts, since reporting happens without a `Window` at hand.
    pub(crate) fn note_persistence_error(&mut self, message: String, cx: &mut Context<Self>) {
        // Best-effort writes never reach here (they only log), so they
        // can never block exit.
        self.persistence.note_critical_error(message);
        cx.notify();
    }

    fn drain_persistence_errors(&mut self, window: &Window, cx: &mut Context<Self>) {
        for message in self.persistence.take_critical_errors() {
            self.show_toast(message, true, window, cx);
        }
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
            let outcome = snapshot_project_with_retention(&path, &project)?.1;
            let versions = list_versions(&path, &project)?;
            Ok::<_, io::Error>((versions, outcome))
        });
        self.snapshot_task = Some(cx.spawn_in(window, async move |library, cx| {
            let result = snapshot.await;
            let _ = library.update_in(cx, |library, window, cx| {
                library.snapshot_task = None;
                if let Some(selection) = &mut library.selection {
                    match result {
                        Ok((versions, outcome)) => {
                            selection.pruned_versions += outcome.pruned_versions;
                            selection.removed_orphan_archives += outcome.removed_orphan_archives;
                            selection.versions = Some(Ok(versions));
                        }
                        Err(error) => selection.versions = Some(Err(error)),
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
    }

    fn resume_navigation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.start_pending_project_setting(window, cx);
        loop {
            if self.discard_prompt.is_some()
                || self.exit_task.is_some()
                || self.busy(WriteLane::NAVIGATION)
                || (self.preparing_exit() && !self.ready_to_exit())
            {
                break;
            }
            let Some(navigation) = self.pending_navigations.pop_front() else {
                break;
            };
            let closing_window = navigation.exits();
            let closing_tab = matches!(navigation, Navigation::CloseProjectTab);
            match self.dispatch_navigation(navigation, window, cx) {
                DispatchOutcome::Done => {
                    if closing_window || closing_tab {
                        return;
                    }
                }
                DispatchOutcome::Blocked(_) if closing_tab => {
                    self.finish_project_tab_close(false, window, cx);
                }
                DispatchOutcome::Deferred(navigation) | DispatchOutcome::Blocked(navigation) => {
                    // Keep the front request at the front: items queued
                    // behind it must not overtake it once the lane drains.
                    self.pending_navigations.push_front(navigation);
                    break;
                }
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

    fn clear_finished_landings(&mut self, cx: &mut App) -> bool {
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
            if cleared {
                selection.notify_file_tree(cx);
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
                    .is_some_and(|document| !document.matches_saved(cx))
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
        if matches!(navigation, Navigation::CloseProjectTab)
            && let Some(selection) = &self.selection
        {
            // Retry each failed write once per close request. Resuming a
            // queued close after a failed write must reach the discard prompt.
            for tab in &selection.tabs {
                let save_failed = tab
                    .editor
                    .as_ref()
                    .and_then(|editor| editor.as_ref().ok())
                    .is_some_and(|editor| editor.save_error.is_some() && !editor.matches_saved(cx));
                if save_failed && !self.save_queue.iter().any(|queued| queued.file == tab.path) {
                    self.save_queue.push_back(SourceSave {
                        file: tab.path.clone(),
                        explicit: false,
                    });
                }
            }
        }
        match self.dispatch_navigation(navigation, window, cx) {
            DispatchOutcome::Done => {}
            DispatchOutcome::Blocked(Navigation::CloseProjectTab) => {
                self.finish_project_tab_close(false, window, cx);
            }
            DispatchOutcome::Blocked(navigation) if navigation.exits() => {
                self.abort_tabbed_exit(window, cx);
            }
            DispatchOutcome::Blocked(_) => {}
            DispatchOutcome::Deferred(navigation) => self.queue_navigation(navigation),
        }
    }

    fn dispatch_navigation(
        &mut self,
        navigation: Navigation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> DispatchOutcome {
        if self.discard_prompt.is_some()
            || self.project_action_prompt.is_some()
            || self.entry_delete_prompt.is_some()
            || ((self.busy(WriteLane::DRAFTS_ONLY) || self.deleted_projects_dialog.is_some())
                && !navigation.exits())
        {
            return DispatchOutcome::Blocked(navigation);
        }
        // Flush debounced autosaves first: navigation then waits on the
        // write lane (and any save failure still reaches the discard
        // prompt) instead of on the debounce timer.
        self.flush_pending_saves(window, cx);
        if navigation.exits() {
            self.settings.prepare_exit();
        }
        if matches!(navigation, Navigation::CloseProjectTab) {
            self.cancel_project_turn(cx);
        }
        if (self.build_task.is_some() || self.sync_task.is_some())
            && !matches!(navigation, Navigation::CloseFile(_))
        {
            self.stop_build();
            return DispatchOutcome::Deferred(navigation);
        }
        if self.busy(WriteLane::NAVIGATION_QUEUE)
            || navigation.exits() && !self.ready_to_exit()
            || matches!(navigation, Navigation::CloseProjectTab)
                && self.has_pending_conversation_changes(cx)
        {
            return DispatchOutcome::Deferred(navigation);
        }
        if !matches!(navigation, Navigation::CloseFile(_))
            && (self.snapshot_needed || self.snapshot_task.is_some())
        {
            self.start_snapshot(window, cx);
            return DispatchOutcome::Deferred(navigation);
        }
        if !self.has_unsaved_changes(&navigation, cx) {
            self.navigate(navigation, window, cx, false);
            return DispatchOutcome::Done;
        }
        let title = if matches!(navigation, Navigation::CloseProjectTab)
            && let Some(selection) = &self.selection
        {
            format!("Discard unsaved changes in {}?", selection.project.name)
        } else {
            "Discard unsaved changes?".to_owned()
        };
        let answer = prompt_view::open(
            window,
            cx,
            title,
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
                let closing_window = navigation.exits();
                let mut closed = false;
                if should_discard {
                    if library.save_task.is_some() {
                        library.queue_navigation(navigation);
                    } else {
                        closed = closing_window;
                        library.navigate(navigation, window, cx, true);
                    }
                } else if matches!(navigation, Navigation::CloseProjectTab) {
                    library.finish_project_tab_close(false, window, cx);
                } else if closing_window {
                    library.abort_tabbed_exit(window, cx);
                }
                // Drain whatever queued behind this navigation (also when
                // the user chose to keep editing and this request was
                // abandoned) unless the window just closed.
                if !closed {
                    library.resume_navigation(window, cx);
                }
                cx.notify();
            });
        }));
        DispatchOutcome::Done
    }

    fn navigate(
        &mut self,
        navigation: Navigation,
        window: &mut Window,
        cx: &mut Context<Self>,
        discard_confirmed: bool,
    ) {
        if matches!(navigation, Navigation::CloseProjectTab) {
            if self.flush_chat_draft(cx) {
                self.discard_warm_assistant();
                self.finish_project_tab_close(true, window, cx);
            } else {
                let answer = prompt_view::open(
                    window,
                    cx,
                    "Refract could not finish closing safely.",
                    Some("Refract couldn’t save your chat draft. Try again before closing."),
                    "Return to Refract",
                    None,
                );
                self.discard_prompt = Some(cx.spawn_in(window, async move |library, cx| {
                    let _ = answer.recv().await;
                    let _ = library.update_in(cx, |library, window, cx| {
                        library.discard_prompt = None;
                        library.finish_project_tab_close(false, window, cx);
                        library.resume_navigation(window, cx);
                    });
                }));
            }
            return;
        }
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
                self.abort_tabbed_exit(window, cx);
                return;
            }
        }
        if navigation.exits() {
            // Non-critical preference: persist on the background writer
            // instead of blocking the UI thread on the way out.
            let profile = self.profile.clone();
            let maximized = window.is_maximized();
            let path = profile.window_maximized_file();
            self.persistence.enqueue(
                cx,
                path,
                "Couldn’t save the Refract window state.",
                move || save_window_maximized(&profile, maximized),
                |_, _| {},
                // Best-effort preference: log failures instead of noting
                // them as persistence errors, so a read-only profile dir
                // or full disk can never make the window unclosable.
                // (Critical writes — project folders — still abort exit.)
                |_, _, message| eprintln!("{message}"),
            );
            if self.exit_task.is_some() {
                // A drain is already pending; it re-checks every lane,
                // including the write just enqueued above.
                return;
            }
            if !self.persistence.is_idle() {
                // Defer teardown until every persistence lane drains, so
                // the writes above (and any recent folder edit) reach
                // disk instead of dying with the window. The window is
                // still alive then, so failures can still be toasted.
                let persistence = self.persistence.clone();
                let exit = navigation.clone();
                // The shared serial covers every Library sharing this
                // writer: in a tabbed window the drain also waits on
                // project tabs' lanes, and their failures are noted on
                // the same shared state. Best-effort writes never
                // enter it.
                let errors_before = self.persistence.critical_error_serial();
                self.exit_task = Some(cx.spawn_in(window, async move |library, cx| {
                    persistence.drain().await;
                    let _ = library.update_in(cx, |library, window, cx| {
                        library.exit_task = None;
                        if library.persistence.critical_error_serial() != errors_before
                            || library.persistence.has_critical_errors()
                        {
                            // A write failed (e.g. project folders, or a
                            // project tab's panes/outline): keep the
                            // window open so the toast actually renders
                            // and the user can retry instead of the error
                            // flashing unseen as the window disappears.
                            // Drain onto the visible Library only: if
                            // Home is hidden behind an active project
                            // tab, abort through `tab` and drain onto
                            // the active view so the toast is never
                            // stranded on an off-screen Home.
                            if library.is_active_tab() {
                                library.drain_persistence_errors(window, cx);
                                library.abort_tabbed_exit(window, cx);
                            } else if let Some(tab) = &library.tab {
                                tab.defer(window, cx, |tabs, window, cx| {
                                    tabs.abort_exit(window, cx);
                                    tabs.active_view().update(cx, |view, cx| {
                                        view.drain_persistence_errors(window, cx);
                                    });
                                    cx.notify();
                                });
                            }
                            // The exit is aborted (once: the shared
                            // queue is drained and retry snapshots the
                            // bumped serial), so anything queued behind
                            // it must resume instead of stranding.
                            library.resume_navigation(window, cx);
                            cx.notify();
                            return;
                        }
                        // The editor stayed interactive during the drain:
                        // a new edit may have started an autosave (or a
                        // snapshot, or become unsaved) whose gates were
                        // clear when this exit was dispatched. Re-check
                        // them now and, if anything is pending, hand the
                        // exit back to the normal navigation queue, which
                        // re-runs dispatch (and this drain) once it clears.
                        let blocked = library.discard_prompt.is_some()
                            || library.project_action_prompt.is_some()
                            || library.entry_delete_prompt.is_some()
                            || library.busy(WriteLane::NAVIGATION)
                            || library.busy(WriteLane::NAVIGATION_QUEUE)
                            || library.snapshot_needed
                            || !library.persistence.is_idle()
                            || !library.ready_to_exit()
                            // A confirmed discard intentionally leaves
                            // the buffer dirty; re-checking it here would
                            // reopen the discard prompt forever.
                            || (!discard_confirmed
                                && library.has_unsaved_changes(&exit, cx));
                        if blocked {
                            library.queue_navigation(exit);
                            library.resume_navigation(window, cx);
                            cx.notify();
                            return;
                        }
                        if !library.flush_chat_draft(cx) {
                            let _ = prompt_view::open(
                                window,
                                cx,
                                "Refract could not finish closing safely.",
                                Some(
                                    "Refract couldn’t save your chat draft. Try again before closing.",
                                ),
                                "Return to Refract",
                                None,
                            );
                            library.abort_tabbed_exit(window, cx);
                            return;
                        }
                        // The deferred exit proceeds now (it bypasses the
                        // immediate-path discard below): stop the warm
                        // process tree before closing/restarting.
                        library.discard_warm_assistant();
                        match exit {
                            Navigation::CloseWindow => window.remove_window(),
                            Navigation::RestartForUpdate => {
                                library.launch_prepared_update(window, cx)
                            }
                            _ => {}
                        }
                    });
                }));
                return;
            }
        }
        if navigation.exits() {
            // Window close / update restart may exit without dropping
            // entities; stop the warm process tree deterministically
            // (it can also hold the executable open during a restart).
            self.discard_warm_assistant();
        }
        match navigation {
            Navigation::CloseFile(file) => self.close_file(&file, window, cx),
            Navigation::Projects => self.return_to_projects(window, cx),
            Navigation::CloseWindow => window.remove_window(),
            Navigation::RestartForUpdate => self.launch_prepared_update(window, cx),
            Navigation::CloseProjectTab => {
                unreachable!("project tabs close through the tab controller")
            }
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
        let Ok(file) = ProjectFilePath::new(&comment.file) else {
            return;
        };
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

impl Render for Library {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_count += 1;
        // Background persistence failures arrive without a Window; surface
        // them here on the visible Library, where toasts can be shown.
        if self.is_active_tab() {
            self.drain_persistence_errors(window, cx);
        }
        // Drive any in-flight theme cross-fade before sampling the
        // palette; settling restores the exact theme and re-applies the
        // editor focus tint for it.
        let tick = palette::theme_transition_tick(window, cx);
        if tick.settled {
            let editor_focused = self
                .active_editor()
                .is_some_and(|input| input.read(cx).focus_handle(cx).is_focused(window));
            source_theme::set_editor_focus(editor_focused, cx);
        }
        if let Some(slide) = self.settings.theme_thumb_slide
            && !slide.is_active_at(cx.background_executor().now(), cx.reduce_motion())
        {
            self.settings.theme_thumb_slide = None;
        }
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
            .capture_key_down(
                cx.listener(|library, event: &gpui::KeyDownEvent, window, cx| {
                    library.capture_new_chat(event, window, cx);
                    let modifiers = event.keystroke.modifiers;
                    if !library.keyboard_focus
                        && !(modifiers.control || modifiers.alt || modifiers.platform)
                    {
                        library.keyboard_focus = true;
                        cx.notify();
                    }
                }),
            )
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
            .children(self.model_menu_layer(window, cx))
            .when(self.tab.is_none() && self.settings.dialog_open(), |root| {
                root.child(div().absolute().inset_0().bg(gpui::rgba(0x00000066)))
            });
        #[cfg(windows)]
        let root = root.when(self.tab.is_none(), |root| {
            root.children(window_chrome::overlay(window, cx, self.selection.is_none()))
        });
        div().size_full().child(root).children(
            self.settings
                .title_controls
                .as_ref()
                .and_then(|controls| controls.menu.clone()),
        )
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(all(target_os = "macos", feature = "ui-tests", not(test)))]
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--capture-macos")) {
        return macos_capture::run();
    }
    let projects_dir = bootstrap::projects_dir().ok_or_else(|| {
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
        // Apply the saved appearance before the first window renders:
        // explicit Light/Dark switch now; Follow system resolves against
        // the window when the home tab is created.
        let preference = refract_native::theme_preference::ThemePreference::load(
            &profile.theme_preference_file(),
        );
        palette::install_theme_preference(cx, preference);
        if let Some(mode) = palette::explicit_theme_mode(preference) {
            gpui_component::Theme::change(mode, None, cx);
        }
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
                let tabs = cx.new(|cx| ProjectTabs::new(projects_dir, window, cx));
                tabs.update(cx, |tabs, cx| tabs.start_update_checks(window, cx));
                ProjectTabs::guard_window_close(&tabs, window, cx);
                cx.new(|cx| Root::new(tabs, window, cx))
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
#[path = "library_tests.rs"]
mod tests;
