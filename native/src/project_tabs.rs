use crate::{
    Library, Navigation, Palette,
    async_persistence::AsyncPersistence,
    comments_view::CommentDrafts,
    editor_views::EditorViews,
    project_tab_search::{ProjectTabSearch, project_tab_search_overlay},
    project_tab_strip::{TabDrag, project_tab_strip},
    vertically_lifted_card::CardPosition,
};
use gpui::{
    AnyWindowHandle, App, Context, Entity, FocusHandle, Focusable as _, KeyBinding, ScrollHandle,
    Subscription, Task, WeakEntity, Window, actions, div, prelude::*, rgba,
};
use gpui_component::{WindowExt as _, notification::Notification};
use refract_native::assistant_preferences::{AssistantConnection, AssistantPreferences};
use refract_native::conversation::Provider;
use refract_native::profile_path::Profile;
use refract_native::startup_tabs::StartupTabs;
use refract_native::workspace_layout::Pane;
use refract_native::{Project, create_tab_project, finalize_tab_project};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, VecDeque},
    path::PathBuf,
    rc::Rc,
    time::{Duration, Instant},
};

#[cfg(all(test, feature = "ui-tests"))]
mod draft_tests;
#[cfg(all(test, feature = "ui-tests"))]
mod tests;

actions!(
    project_tabs,
    [
        NewProjectTab,
        CloseActiveProjectTab,
        ReopenClosedProjectTab,
        NextProjectTab,
        PreviousProjectTab,
        JumpToProjectTab1,
        JumpToProjectTab2,
        JumpToProjectTab3,
        JumpToProjectTab4,
        JumpToProjectTab5,
        JumpToProjectTab6,
        JumpToProjectTab7,
        JumpToProjectTab8,
        JumpToLastProjectTab,
        MoveProjectTabLeft,
        MoveProjectTabRight,
        SearchOpenProjectTabs
    ]
);

pub(super) fn init(cx: &mut App) {
    let (new_tab, close_tab, reopen_tab, search_tabs, jumps) = if cfg!(target_os = "macos") {
        (
            "cmd-t",
            "cmd-w",
            "cmd-shift-t",
            "cmd-shift-a",
            [
                "cmd-1", "cmd-2", "cmd-3", "cmd-4", "cmd-5", "cmd-6", "cmd-7", "cmd-8", "cmd-9",
            ],
        )
    } else {
        (
            "ctrl-t",
            "ctrl-w",
            "ctrl-shift-t",
            "ctrl-shift-a",
            [
                "ctrl-1", "ctrl-2", "ctrl-3", "ctrl-4", "ctrl-5", "ctrl-6", "ctrl-7", "ctrl-8",
                "ctrl-9",
            ],
        )
    };
    let context = Some("RefractProjectTabs");
    let mut bindings = vec![
        KeyBinding::new(new_tab, NewProjectTab, context),
        KeyBinding::new(close_tab, CloseActiveProjectTab, context),
        KeyBinding::new(reopen_tab, ReopenClosedProjectTab, context),
        KeyBinding::new(search_tabs, SearchOpenProjectTabs, context),
        KeyBinding::new("ctrl-tab", NextProjectTab, context),
        KeyBinding::new("ctrl-pagedown", NextProjectTab, context),
        KeyBinding::new("ctrl-shift-tab", PreviousProjectTab, context),
        KeyBinding::new("ctrl-pageup", PreviousProjectTab, context),
        KeyBinding::new("ctrl-shift-pageup", MoveProjectTabLeft, context),
        KeyBinding::new("ctrl-shift-pagedown", MoveProjectTabRight, context),
        KeyBinding::new(jumps[0], JumpToProjectTab1, context),
        KeyBinding::new(jumps[1], JumpToProjectTab2, context),
        KeyBinding::new(jumps[2], JumpToProjectTab3, context),
        KeyBinding::new(jumps[3], JumpToProjectTab4, context),
        KeyBinding::new(jumps[4], JumpToProjectTab5, context),
        KeyBinding::new(jumps[5], JumpToProjectTab6, context),
        KeyBinding::new(jumps[6], JumpToProjectTab7, context),
        KeyBinding::new(jumps[7], JumpToProjectTab8, context),
        KeyBinding::new(jumps[8], JumpToLastProjectTab, context),
    ];
    if cfg!(target_os = "macos") {
        bindings.push(KeyBinding::new("cmd-alt-right", NextProjectTab, context));
        bindings.push(KeyBinding::new("cmd-alt-left", PreviousProjectTab, context));
    }
    cx.bind_keys(bindings);
}

pub(super) struct TabBinding {
    tabs: WeakEntity<ProjectTabs>,
    pub(super) project_id: Option<String>,
    active: bool,
}

impl TabBinding {
    pub(super) fn is_home(&self) -> bool {
        self.project_id.is_none()
    }

    pub(super) fn defer(
        &self,
        window: &mut Window,
        cx: &mut App,
        f: impl FnOnce(&mut ProjectTabs, &mut Window, &mut Context<ProjectTabs>) + 'static,
    ) {
        let tabs = self.tabs.clone();
        window.defer(cx, move |window, app| {
            let _ = tabs.update(app, |tabs, cx| f(tabs, window, cx));
        });
    }

    pub(super) fn tabs_entity(&self) -> WeakEntity<ProjectTabs> {
        self.tabs.clone()
    }
}

pub(super) struct ProjectTab {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) focus: FocusHandle,
    pub(super) close_focus: FocusHandle,
    pub(super) drag_shift: Cell<Option<CardPosition>>,
    pub(super) view: Entity<Library>,
    is_draft: bool,
}

/// A project tab closed during this session, kept so the most recently
/// closed tabs can be reopened in order. Only projects that survived
/// tab removal as library projects are recorded: discarded drafts are
/// gone for good, while an edited draft promoted on close reopens as
/// the ordinary project it became. The library's current copy of the
/// project is looked up by id on reopen, so only the id (and the
/// original position) need to be kept here.
struct ClosedProjectTab {
    id: String,
    index: usize,
}

/// Bound on the reopen stack; the oldest closures are forgotten first.
const MAX_CLOSED_TABS: usize = 32;

struct WindowExit {
    navigation: Navigation,
    remaining: VecDeque<String>,
}

#[derive(Default)]
struct TopBar {
    revealed: bool,
    progress: f32,
    next_tick: Option<Instant>,
}

impl TopBar {
    fn update_pointer(&mut self, y: gpui::Pixels, cx: &mut Context<ProjectTabs>) {
        let threshold = if self.progress > 0. || self.revealed {
            crate::project_tab_strip::PROJECT_TAB_STRIP_HEIGHT + 8.
        } else {
            8.
        };
        self.reveal(y < gpui::px(threshold), cx);
    }

    fn reveal(&mut self, reveal: bool, cx: &mut Context<ProjectTabs>) {
        if self.revealed == reveal {
            return;
        }
        self.revealed = reveal;
        // Allow brief excursions below the controls without snapping shut.
        let delay = if reveal {
            Duration::ZERO
        } else {
            Duration::from_millis(150)
        };
        self.next_tick = Some(cx.background_executor().now() + delay);
        cx.notify();
    }

    fn slide(&mut self, window: &mut Window, cx: &App) {
        let target = if self.revealed { 1. } else { 0. };
        if cx.reduce_motion() {
            self.progress = target;
            self.next_tick = None;
        } else if let Some(tick) = self.next_tick {
            let now = cx.background_executor().now();
            let step = now.saturating_duration_since(tick).as_secs_f32() / 0.2;
            self.progress =
                (self.progress + (target - self.progress).clamp(-step, step)).clamp(0., 1.);
            self.next_tick = (self.progress != target).then_some(now.max(tick));
            if self.next_tick.is_some() {
                window.request_animation_frame();
            }
        }
    }

    fn eased_progress(&self) -> f32 {
        self.progress * self.progress * (3. - 2. * self.progress)
    }
}

pub(super) struct ProjectTabs {
    profile: Profile,
    projects_dir: PathBuf,
    /// True while a projects-directory move is transferring: blocks
    /// creating, opening, closing, and switching project tabs.
    moving_projects_dir: bool,
    persistence: AsyncPersistence,
    editor_views: Rc<RefCell<EditorViews>>,
    pub(super) home: Entity<Library>,
    pub(super) home_focus: FocusHandle,
    pub(super) add_focus: FocusHandle,
    pub(super) search_focus: FocusHandle,
    pub(super) projects: Vec<ProjectTab>,
    closed_tabs: VecDeque<ClosedProjectTab>,
    pub(super) active: Option<String>,
    pub(super) scroll: ScrollHandle,
    pending_layouts: HashMap<String, crate::PaneSettings>,
    /// Session-only comment/reply drafts of closed project tabs, keyed
    /// by project id, restored when the project is reopened in a new
    /// tab library. In memory only; never persisted.
    pub(super) comment_drafts: HashMap<String, CommentDrafts>,
    pub(super) tab_drag: TabDrag,
    pub(super) tab_search: Option<ProjectTabSearch>,
    _tab_drag_keys: Subscription,
    _tab_search_keys: Subscription,
    creation: Option<Task<()>>,
    draft_finalization: Option<Task<()>>,
    closing: Option<String>,
    exit: Option<WindowExit>,
    top_bar: TopBar,
    /// Last startup-tabs record known to be persisted; its
    /// `restore_tabs_on_startup` flag decides whether the next launch
    /// reopens the tabs recorded here.
    startup_tabs: StartupTabs,
    startup_tabs_path: PathBuf,
    /// True while startup restoration attaches the saved tabs, so the
    /// partial lists along the way are not persisted over the record.
    restoring_tabs: bool,
}

impl ProjectTabs {
    // Layout and pane measurements must use the same animated height.
    fn strip_height(&self) -> gpui::Pixels {
        let height = gpui::px(crate::project_tab_strip::PROJECT_TAB_STRIP_HEIGHT);
        if self.startup_tabs.auto_hide_top_bar && self.tab_search.is_none() {
            height * self.top_bar.eased_progress()
        } else {
            height
        }
    }

    /// Default-layout constructor for tests and captures whose projects
    /// directory lives directly inside the profile.
    #[cfg(all(
        feature = "ui-tests",
        any(test, target_os = "windows", target_os = "macos")
    ))]
    pub(super) fn new(projects_dir: PathBuf, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let profile = Profile::from_projects_dir(&projects_dir);
        Self::with_profile(profile, projects_dir, window, cx)
    }

    pub(super) fn with_profile(
        profile: Profile,
        projects_dir: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let persistence = AsyncPersistence::default();
        let editor_views = Rc::default();
        let tabs = cx.weak_entity();
        let home = cx.new(|cx| {
            Library::new_view_with_profile(
                profile.clone(),
                projects_dir.clone(),
                persistence.clone(),
                Rc::clone(&editor_views),
                Some(TabBinding {
                    tabs,
                    project_id: None,
                    active: true,
                }),
                None,
                window,
                cx,
            )
        });
        cx.observe_window_appearance(window, |_, _, cx| cx.notify())
            .detach();
        cx.observe_window_activation(window, |tabs, window, cx| {
            if !window.is_window_active() {
                tabs.cancel_tab_drag(window, cx);
            }
        })
        .detach();
        let owner = cx.weak_entity();
        let window_id = window.window_handle().window_id();
        let tab_drag_keys = cx.intercept_keystrokes(move |event, window, app| {
            if event.keystroke.key == "escape" && window.window_handle().window_id() == window_id {
                let _ = owner.update(app, |tabs, cx| {
                    if tabs.cancel_tab_drag(window, cx) {
                        cx.stop_propagation();
                    }
                });
            }
        });
        // Navigation keys belong to the search picker while it is open,
        // even though its text input holds focus (bound input actions
        // would otherwise dispatch first).
        let search_owner = cx.weak_entity();
        let search_window_id = window.window_handle().window_id();
        let tab_search_keys = cx.intercept_keystrokes(move |event, window, app| {
            if window.window_handle().window_id() != search_window_id {
                return;
            }
            let _ = search_owner.update(app, |tabs, cx| {
                let focused = tabs
                    .tab_search
                    .as_ref()
                    .is_some_and(|search| search.focus.contains_focused(window, cx));
                if focused && tabs.handle_project_search_key(&event.keystroke, window, cx) {
                    window.prevent_default();
                    cx.stop_propagation();
                }
            });
        });
        cx.observe_window_bounds(window, |tabs, _, cx| {
            if let Some(index) = tabs.active_index() {
                tabs.scroll.scroll_to_item(index);
            }
            cx.notify();
        })
        .detach();
        let startup_tabs_path = profile.startup_tabs_file();
        // Restoration itself happens when the home tab finishes its
        // initial load (`restore_saved_tabs`), after legacy migration
        // and project recovery have settled the project list.
        let startup_tabs = StartupTabs::load(&startup_tabs_path);
        Self {
            profile,
            projects_dir,
            moving_projects_dir: false,
            persistence,
            pending_layouts: HashMap::new(),
            comment_drafts: HashMap::new(),
            editor_views,
            home,
            home_focus: cx.focus_handle().tab_stop(true).tab_index(0),
            add_focus: cx.focus_handle().tab_stop(true).tab_index(0),
            search_focus: cx.focus_handle().tab_stop(true).tab_index(0),
            projects: Vec::new(),
            closed_tabs: VecDeque::new(),
            active: None,
            scroll: ScrollHandle::new(),
            tab_drag: TabDrag::default(),
            tab_search: None,
            _tab_drag_keys: tab_drag_keys,
            _tab_search_keys: tab_search_keys,
            creation: None,
            draft_finalization: None,
            closing: None,
            exit: None,
            top_bar: TopBar::default(),
            startup_tabs,
            startup_tabs_path,
            restoring_tabs: false,
        }
    }

    /// Whether the next launch should reopen this session's tabs
    /// instead of closing them all.
    pub(super) fn restore_tabs_on_startup(&self) -> bool {
        self.startup_tabs.restore_tabs_on_startup
    }

    /// Change the startup tab policy and persist it together with the
    /// tabs that are currently open, so enabling "remember" captures
    /// this session rather than an older one. Takes effect at the next
    /// launch; the current tabs are untouched.
    pub(super) fn set_restore_tabs_on_startup(&mut self, restore: bool, cx: &mut Context<Self>) {
        if self.startup_tabs.restore_tabs_on_startup != restore {
            self.startup_tabs.restore_tabs_on_startup = restore;
            self.persist_startup_tabs(cx);
            cx.notify();
        }
    }

    /// Reopen the previous session's tabs from the home tab's loaded
    /// project list, in their saved order with the saved selection.
    /// Called when the initial load completes, after legacy
    /// migration, draft recovery, and interrupted-restore recovery have
    /// settled the list, so restored tabs use exactly the projects the
    /// library shows. A failed load leaves the saved record untouched
    /// for the next launch instead of erasing it.
    pub(super) fn restore_saved_tabs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.startup_tabs.restore_tabs_on_startup
            || self.startup_tabs.open_tab_ids.is_empty()
            || self.restoring_tabs
            || !self.projects.is_empty()
            || self.exit.is_some()
            || self.home.read(cx).settings.dialog_open()
        {
            return;
        }
        let Some(Ok(projects)) = &self.home.read(cx).projects else {
            return;
        };
        let projects = projects.clone();
        let by_id: HashMap<&str, &Project> = projects
            .iter()
            .map(|project| (project.id.as_str(), project))
            .collect();
        let available: Vec<String> = projects.iter().map(|project| project.id.clone()).collect();
        let plan = self.startup_tabs.plan(&available);
        self.restoring_tabs = true;
        for id in &plan.open {
            if let Some(project) = by_id.get(id.as_str()) {
                self.attach_project((*project).clone(), false, false, window, cx);
            }
        }
        if let Some(active) = &plan.active {
            self.set_active(Some(active.clone()), window, cx);
        }
        self.restoring_tabs = false;
        // Persist the canonical list: tabs that no longer exist are
        // forgotten instead of retried on every launch.
        self.persist_startup_tabs(cx);
        cx.notify();
    }

    /// Queue the current non-draft tabs, in order, and the current
    /// selection to the startup-tabs record. Draft tabs are excluded:
    /// startup recovery already settles them into (or out of) the
    /// library. While remembering is off, only the preferences are
    /// recorded; enabling it captures the tabs open at that moment.
    /// Writes are suppressed while restoring at launch and while the
    /// window is exiting, so teardown closing every tab cannot erase
    /// the session being remembered; drafts settling during the exit
    /// republish through [`Self::persist_startup_tabs_for_exit`].
    /// Failures are logged only: this best-effort record must not block
    /// window exit.
    pub(super) fn persist_startup_tabs(&mut self, cx: &mut Context<Self>) {
        if self.restoring_tabs || self.exit.is_some() {
            return;
        }
        self.enqueue_startup_tabs(cx);
    }

    /// Publish the remembered tabs while the window is exiting, after
    /// a draft has settled. A draft promoted by the exit was excluded
    /// from the pre-exit record as a draft, and a discarded draft may
    /// have moved the selection, so queue the surviving non-draft tabs
    /// in their current order with the current selection. Teardown
    /// does not remove the other tabs, so this cannot erase them.
    /// Nothing is published while remembering is off.
    fn persist_startup_tabs_for_exit(&mut self, cx: &mut Context<Self>) {
        if self.restoring_tabs || !self.startup_tabs.restore_tabs_on_startup {
            return;
        }
        self.enqueue_startup_tabs(cx);
    }

    fn enqueue_startup_tabs(&mut self, cx: &mut Context<Self>) {
        if self.startup_tabs.restore_tabs_on_startup {
            let open: Vec<String> = self
                .projects
                .iter()
                .filter(|tab| !tab.is_draft)
                .map(|tab| tab.id.clone())
                .collect();
            self.startup_tabs.active_tab_id =
                self.active.as_ref().filter(|id| open.contains(id)).cloned();
            self.startup_tabs.open_tab_ids = open;
        } else {
            self.startup_tabs.open_tab_ids = Vec::new();
            self.startup_tabs.active_tab_id = None;
        }
        let snapshot = self.startup_tabs.clone();
        let path = self.startup_tabs_path.clone();
        self.persistence.enqueue(
            cx,
            path.clone(),
            "Couldn’t save the open project tabs.",
            move || snapshot.save(&path),
            |_, _| {},
            |_, _, message| eprintln!("{message}"),
        );
    }

    pub(super) fn start_update_checks(&self, window: &Window, cx: &mut Context<Self>) {
        self.home
            .update(cx, |home, cx| home.start_update_checks(window, cx));
    }

    pub(super) fn guard_window_close(tabs: &Entity<Self>, window: &mut Window, cx: &mut App) {
        let guard = tabs.downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            let guard = guard.clone();
            window.defer(cx, move |window, cx| {
                let _ = guard.update(cx, |tabs, cx| {
                    tabs.request_exit(Navigation::CloseWindow, window, cx);
                });
            });
            false
        });
    }

    /// Tear down every open tab's warm provider process except the tab
    /// that dispatched the account change (it already tore its own down).
    /// Normal tab switching still retains each tab's warm process; only
    /// an account change, which rebinds the connection every tab would
    /// spawn with, discards them.
    pub(super) fn invalidate_open_tabs_warm_processes(
        &mut self,
        except: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        for tab in &self.projects {
            if except == Some(tab.id.as_str()) {
                continue;
            }
            tab.view
                .update(cx, |view, _| view.invalidate_warm_process());
        }
    }

    /// Refresh provider options in open tabs after a connection or CLI changes.
    pub(super) fn refresh_open_tabs_provider_models(
        &mut self,
        changed: Provider,
        except: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        for tab in &self.projects {
            if except == Some(tab.id.as_str()) {
                continue;
            }
            let view = tab.view.clone();
            view.update(cx, |view, cx| {
                view.refresh_provider_models(changed, window, cx)
            });
        }
    }

    pub(super) fn can_switch(&self) -> bool {
        self.closing.is_none() && self.exit.is_none() && !self.moving_projects_dir
    }

    /// Flush dirty editors in every tab, cancel builds and thumbnail
    /// scans touching the projects directory, and block tab changes
    /// while a move transfers.
    pub(super) fn begin_projects_dir_move(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.moving_projects_dir = true;
        self.home
            .update(cx, |view, cx| view.prepare_projects_dir_move(window, cx));
        for tab in &self.projects {
            tab.view
                .update(cx, |view, cx| view.prepare_projects_dir_move(window, cx));
        }
        cx.notify();
    }

    pub(super) fn has_active_project_turn(&self, cx: &App) -> bool {
        self.projects
            .iter()
            .any(|tab| tab.view.read(cx).has_active_assistant_turn(cx))
    }

    pub(super) fn projects_dir_views_idle(&self, cx: &App) -> bool {
        self.home.read(cx).projects_dir_idle(cx)
            && self
                .projects
                .iter()
                .all(|tab| tab.view.read(cx).projects_dir_idle(cx))
    }

    pub(super) fn projects_dir_save_failed(&self, cx: &App) -> Option<String> {
        self.home.read(cx).projects_dir_save_failed(cx).or_else(|| {
            self.projects
                .iter()
                .find_map(|tab| tab.view.read(cx).projects_dir_save_failed(cx))
        })
    }

    /// Re-point every open view at the verified new directory.
    pub(super) fn finish_projects_dir_move(
        &mut self,
        new_dir: &std::path::Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.projects_dir = new_dir.to_path_buf();
        self.moving_projects_dir = false;
        self.home.update(cx, |view, cx| {
            view.apply_projects_dir_move(new_dir, window, cx)
        });
        for tab in &self.projects {
            tab.view.update(cx, |view, cx| {
                view.apply_projects_dir_move(new_dir, window, cx)
            });
        }
        cx.notify();
    }

    pub(super) fn abort_projects_dir_move(&mut self, cx: &mut Context<Self>) {
        self.moving_projects_dir = false;
        self.home.update(cx, |_, cx| cx.notify());
        cx.notify();
    }

    pub(super) fn blocks_active_input(&self) -> bool {
        self.exit.is_some() || self.closing.is_some() && self.closing == self.active
    }

    pub(super) fn can_create_project_tab(&self, cx: &App) -> bool {
        self.can_switch()
            && self.tab_search.is_none()
            && self.creation.is_none()
            && matches!(&self.home.read(cx).projects, Some(Ok(_)))
    }

    pub(super) fn create_project_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_create_project_tab(cx) || window.has_active_dialog(cx) {
            return;
        }
        let originating_tab = self.active.clone();
        let projects_dir = self.projects_dir.clone();
        let create = cx
            .background_executor()
            .spawn(async move { create_tab_project(&projects_dir) });
        self.creation = Some(cx.spawn_in(window, async move |tabs, cx| {
            let result = create.await;
            let _ = tabs.update_in(cx, |tabs, window, cx| {
                tabs.creation = None;
                match result {
                    Ok(project) => {
                        let id = project.id.clone();
                        let reveal = tabs.active == originating_tab
                            && tabs.can_switch()
                            && !window.has_active_dialog(cx);
                        tabs.attach_project(project, true, reveal, window, cx);
                        if let Some(exit) = &mut tabs.exit {
                            exit.remaining.push_back(id);
                        }
                    }
                    Err(error) => {
                        tabs.active_view().update(cx, |view, cx| {
                            view.show_toast(
                                format!("Couldn’t create a project. {error}"),
                                true,
                                window,
                                cx,
                            );
                        });
                    }
                }
                if tabs.exit.is_some() && tabs.closing.is_none() {
                    tabs.advance_exit(window, cx);
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub(super) fn activate(
        &mut self,
        id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.can_switch() && !window.has_active_dialog(cx) {
            self.set_active(id, window, cx);
        }
    }

    pub(super) fn activate_from_pointer(
        &mut self,
        id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_switch() || window.has_active_dialog(cx) {
            return;
        }
        self.active_view().update(cx, |view, cx| {
            view.keyboard_focus = false;
            cx.notify();
        });
        self.set_active(id, window, cx);
    }

    pub(super) fn cycle_project_tab(
        &mut self,
        forward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.projects.is_empty()
            || !self.can_switch()
            || self.tab_search.is_some()
            || window.has_active_dialog(cx)
        {
            return;
        }
        let last = self.projects.len() - 1;
        let current = self
            .projects
            .iter()
            .position(|tab| tab.focus.is_focused(window) || tab.close_focus.is_focused(window))
            .or_else(|| self.active_index());
        let index = match (current, forward) {
            (Some(index), true) if index < last => index + 1,
            (Some(index), false) if index > 0 => index - 1,
            (_, true) => 0,
            (_, false) => last,
        };
        self.active_view().update(cx, |view, cx| {
            view.keyboard_focus = true;
            cx.notify();
        });
        self.set_active(Some(self.projects[index].id.clone()), window, cx);
    }

    /// Activate the project tab at `index` for a number-key jump. Home
    /// is not numbered, so index zero is the first project tab. Jumping
    /// past the open tabs leaves the selection unchanged.
    pub(super) fn jump_project_tab(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_tab_drag(window, cx);
        if !self.can_switch() || self.tab_search.is_some() || window.has_active_dialog(cx) {
            return;
        }
        let Some(tab) = self.projects.get(index) else {
            return;
        };
        let id = tab.id.clone();
        self.active_view().update(cx, |view, cx| {
            view.keyboard_focus = true;
            cx.notify();
        });
        self.set_active(Some(id), window, cx);
    }

    pub(super) fn jump_last_project_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(index) = self.projects.len().checked_sub(1) {
            self.jump_project_tab(index, window, cx);
        }
    }

    /// Swap the active project tab with its neighbour. The tab itself
    /// (focus handles, view, editor state) moves with the entry, and
    /// the saved tab order follows immediately.
    pub(super) fn move_active_project_tab(
        &mut self,
        right: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_tab_drag(window, cx);
        if !self.can_switch() || self.tab_search.is_some() || window.has_active_dialog(cx) {
            return;
        }
        let Some(index) = self.active_index() else {
            return;
        };
        let target = if right {
            index + 1
        } else if let Some(index) = index.checked_sub(1) {
            index
        } else {
            return;
        };
        if target >= self.projects.len() {
            return;
        }
        self.projects.swap(index, target);
        self.scroll.scroll_to_item(target);
        self.persist_startup_tabs(cx);
        cx.notify();
    }

    /// Reopen the most recently closed project tab, activating it at
    /// its original position. Repeated presses walk the stack towards
    /// older closures; entries whose project no longer exists in the
    /// library are dropped and skipped.
    pub(super) fn reopen_closed_project_tab(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_tab_drag(window, cx);
        if !self.can_switch() || self.tab_search.is_some() || window.has_active_dialog(cx) {
            return;
        }
        loop {
            let Some((id, index)) = self
                .closed_tabs
                .back()
                .map(|closed| (closed.id.clone(), closed.index))
            else {
                return;
            };
            if self.projects.iter().any(|tab| tab.id == id) {
                self.closed_tabs.pop_back();
                self.active_view().update(cx, |view, cx| {
                    view.keyboard_focus = true;
                    cx.notify();
                });
                self.set_active(Some(id), window, cx);
                return;
            }
            // Reopen from the library's current copy of the project so
            // renames survive. Until that list has loaded, keep the
            // entry queued instead of guessing.
            let project = match &self.home.read(cx).projects {
                Some(Ok(projects)) => projects.iter().find(|project| project.id == id).cloned(),
                _ => return,
            };
            self.closed_tabs.pop_back();
            let Some(project) = project else {
                continue;
            };
            self.active_view().update(cx, |view, cx| {
                view.keyboard_focus = true;
                cx.notify();
            });
            self.attach_project_at(project, false, true, Some(index), window, cx);
            return;
        }
    }

    pub(super) fn active_view(&self) -> &Entity<Library> {
        self.active_index()
            .map_or(&self.home, |index| &self.projects[index].view)
    }

    pub(super) fn active_index(&self) -> Option<usize> {
        let id = self.active.as_ref()?;
        self.projects.iter().position(|tab| &tab.id == id)
    }

    fn set_active(&mut self, id: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let index = id
            .as_ref()
            .and_then(|id| self.projects.iter().position(|tab| tab.id == *id));
        if id.is_some() && index.is_none() {
            return;
        }
        let keyboard_focus = self.active_view().read(cx).keyboard_focus;
        let changed = self.active != id;
        if changed {
            self.active_view()
                .update(cx, |view, cx| view.set_tab_active(false, window, cx));
            self.active = id;
        }
        let focus = if let Some(index) = index {
            self.scroll.scroll_to_item(index);
            &self.projects[index].focus
        } else {
            &self.home_focus
        };
        // Focus the tab handle before activating the tab below so a
        // visible editor Find on the incoming tab can still reclaim
        // focus from it (the normal tab-switch restoration). While
        // the search picker is open, focus its input only after
        // activation: set_tab_active(true) would otherwise let the
        // incoming tab's visible Find steal focus from the picker,
        // for example when closing the active tab from the picker
        // falls back to a tab whose Find is still open.
        if self.tab_search.is_none() {
            window.focus(focus, cx);
        }
        if changed {
            self.active_view().update(cx, |view, cx| {
                view.keyboard_focus = keyboard_focus;
                view.set_tab_active(true, window, cx);
            });
            self.persist_startup_tabs(cx);
        }
        if let Some(search) = &self.tab_search {
            let input_focus = search.query.read(cx).focus_handle(cx);
            window.focus(&input_focus, cx);
        }
        cx.notify();
    }

    pub(super) fn open_project(
        &mut self,
        project: Project,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_switch() || window.has_active_dialog(cx) {
            return;
        }
        let reveal = self.active.is_none();
        self.attach_project(project, false, reveal, window, cx);
    }

    /// Attach a project as a tab without switching to it (middle-click
    /// on the home screen), leaving the current view — usually Home —
    /// active. A project that is already open stays as is.
    pub(super) fn open_project_in_background(
        &mut self,
        project: Project,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.cancel_tab_drag(window, cx);
        if !self.can_switch() || self.tab_search.is_some() || window.has_active_dialog(cx) {
            return;
        }
        self.attach_project(project, false, false, window, cx);
    }

    pub(super) fn attach_project(
        &mut self,
        project: Project,
        is_draft: bool,
        reveal: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.attach_project_at(project, is_draft, reveal, None, window, cx);
    }

    fn attach_project_at(
        &mut self,
        project: Project,
        is_draft: bool,
        reveal: bool,
        insert_at: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = project.id.clone();
        // An open project supersedes its closed-tab entry.
        self.closed_tabs.retain(|closed| closed.id != id);
        // As in `activate`, don't reveal while closing/dialog; still attach.
        let reveal = reveal && self.can_switch() && !window.has_active_dialog(cx);
        if self.projects.iter().any(|tab| tab.id == id) {
            if reveal {
                self.set_active(Some(id), window, cx);
            }
            return;
        }
        self.home.update(cx, |home, cx| {
            home.open_projects.insert(id.clone(), project.clone());
            cx.notify();
        });
        let tabs = cx.weak_entity();
        let account_profile = self.home.read(cx).settings.account.profile();
        let view = cx.new(|cx| {
            Library::new_view_with_profile(
                self.profile.clone(),
                self.projects_dir.clone(),
                self.persistence.clone(),
                Rc::clone(&self.editor_views),
                Some(TabBinding {
                    tabs,
                    project_id: Some(id.clone()),
                    active: false,
                }),
                Some(account_profile),
                window,
                cx,
            )
        });
        let tab = ProjectTab {
            id: id.clone(),
            name: project.name.clone(),
            focus: view.read(cx).project_name_focus.clone(),
            close_focus: cx.focus_handle().tab_stop(true).tab_index(0),
            drag_shift: Cell::default(),
            view: view.clone(),
            is_draft,
        };
        let pending = self.pending_layouts.remove(&id);
        let stashed_drafts = self.comment_drafts.remove(&id);
        match insert_at {
            Some(index) => self.projects.insert(index.min(self.projects.len()), tab),
            None => self.projects.push(tab),
        }
        if reveal {
            self.set_active(Some(id), window, cx);
        }
        if let Some(drafts) = stashed_drafts {
            view.update(cx, |view, cx| {
                view.restore_comment_drafts(project.id.clone(), drafts, cx);
            });
        }
        view.update(cx, |view, cx| {
            view.open_project(project, window, cx);
            if let Some(settings) = pending {
                view.workspace_layout = crate::WorkspaceLayout::from_settings(settings);
            }
        });
        self.persist_startup_tabs(cx);
        cx.notify();
    }

    pub(super) fn rename_open_project(
        &mut self,
        id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_switch() || window.has_active_dialog(cx) {
            return;
        }
        let Some(tab) = self.projects.iter().find(|tab| tab.id == id) else {
            return;
        };
        let view = tab.view.clone();
        self.set_active(Some(id), window, cx);
        view.update(cx, |view, cx| {
            if let Some(selection) = &view.selection {
                view.open_rename_dialog(
                    selection.project.clone(),
                    view.project_name_focus.clone(),
                    window,
                    cx,
                );
            }
        });
    }

    pub(super) fn update_project(&mut self, project: Project, cx: &mut Context<Self>) {
        if let Some(tab) = self.projects.iter_mut().find(|tab| tab.id == project.id) {
            tab.name.clone_from(&project.name);
        }
        self.home.update(cx, |home, cx| {
            if let Some(open) = home.open_projects.get_mut(&project.id) {
                *open = project.clone();
            }
            if let Some(Ok(projects)) = &mut home.projects
                && let Some(existing) = projects.iter_mut().find(|item| item.id == project.id)
            {
                if home.catalog_promotions.contains_key(&project.id)
                    || home.project_library_task.is_some()
                    || home.project_rename_task.is_some()
                {
                    home.catalog_promotions
                        .insert(project.id.clone(), project.clone());
                }
                *existing = project;
                home.catalog.projects_revision += 1;
                cx.notify();
            }
        });
        cx.notify();
    }

    pub(super) fn close_project(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.can_switch() && !window.has_active_dialog(cx) {
            self.prepare_project_close(id, window, cx);
        }
    }

    fn prepare_project_close(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.projects.iter().find(|tab| tab.id == id) else {
            return;
        };
        self.closing = Some(id.to_owned());
        tab.view.update(cx, |view, cx| {
            view.request_navigation(Navigation::CloseProjectTab, window, cx);
        });
        cx.notify();
    }

    pub(super) fn finish_project_close(
        &mut self,
        id: String,
        proceed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.closing.as_deref() != Some(id.as_str()) {
            return;
        }
        if !proceed {
            self.closing = None;
            if self.exit.take().is_some() {
                self.persist_startup_tabs(cx);
            }
        } else if self.exit.is_some() {
            self.closing = None;
            self.advance_exit(window, cx);
        } else if let Some(index) = self.projects.iter().position(|tab| tab.id == id) {
            if self.projects[index].is_draft {
                self.finalize_draft(index, window, cx);
            } else {
                self.closing = None;
                self.remove_project_tab(index, window, cx);
            }
        } else {
            self.closing = None;
        }
        cx.notify();
    }

    fn remove_project_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let tab = self.projects.remove(index);
        // A quick reopen can race the last asynchronous pane write.
        let view = tab.view.read(cx);
        if self
            .persistence
            .is_pending(&view.profile.project_workspace_layout_file(&tab.id))
        {
            self.pending_layouts
                .insert(tab.id.clone(), view.workspace_layout.settings());
        }
        let had_focus = tab.close_focus.is_focused(window) || tab.focus.is_focused(window);
        let project = tab.view.update(cx, |view, cx| {
            view.warm_pool.shutdown();
            view.release_project(window, cx)
        });
        let was_active = self.active.as_deref() == Some(tab.id.as_str());
        let keyboard_focus = tab.view.read(cx).keyboard_focus;
        if was_active {
            // Already removed from `projects`, so deactivate here.
            tab.view
                .update(cx, |view, cx| view.set_tab_active(false, window, cx));
        }
        let mut closed_id = None;
        if !tab.is_draft
            && let Some(project) = project
        {
            closed_id = Some(tab.id.clone());
            self.update_project(project, cx);
        }
        self.home.update(cx, |home, cx| {
            home.open_projects.remove(&tab.id);
            if home.is_active_tab() {
                home.refresh_project_edits(cx);
                home.refresh_project_thumbnails(window, cx);
            }
            cx.notify();
        });
        if was_active {
            let next = self
                .projects
                .get(index)
                .or_else(|| {
                    index
                        .checked_sub(1)
                        .and_then(|index| self.projects.get(index))
                })
                .map(|tab| tab.id.clone());
            self.set_active(next, window, cx);
            // `set_active` took Home's mode; restore the closing tab's.
            self.active_view().update(cx, |view, cx| {
                view.keyboard_focus = keyboard_focus;
                cx.notify();
            });
        } else if had_focus {
            self.set_active(self.active.clone(), window, cx);
        }
        if let Some(id) = closed_id {
            if let Some(drafts) = tab.view.update(cx, |view, _| view.take_comment_drafts(&id)) {
                self.comment_drafts.insert(id.clone(), drafts);
            }
            self.closed_tabs.push_back(ClosedProjectTab { id, index });
            while self.closed_tabs.len() > MAX_CLOSED_TABS {
                self.closed_tabs.pop_front();
            }
        }
        self.persist_startup_tabs(cx);
    }

    fn finalize_draft(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let tab = &self.projects[index];
        let id = tab.id.clone();
        let project = tab
            .view
            .read(cx)
            .selection
            .as_ref()
            .map(|selection| &selection.project)
            .or_else(|| self.home.read(cx).open_projects.get(&id))
            .cloned();
        let Some(project) = project else {
            self.closing = None;
            self.exit = None;
            self.active_view().update(cx, |view, cx| {
                view.show_toast(
                    "Couldn’t find the new project to close it.",
                    true,
                    window,
                    cx,
                );
            });
            cx.notify();
            return;
        };
        self.closing = Some(id.clone());
        let projects_dir = self.projects_dir.clone();
        let finish = cx
            .background_executor()
            .spawn(async move { finalize_tab_project(&projects_dir, &project) });
        self.draft_finalization = Some(cx.spawn_in(window, async move |tabs, cx| {
            let result = finish.await;
            let _ = tabs.update_in(cx, |tabs, window, cx| {
                tabs.draft_finalization = None;
                tabs.closing = None;
                let index = tabs.projects.iter().position(|tab| tab.id == id);
                match result {
                    Ok(Some(project)) => {
                        if let Some(index) = index {
                            let tab = &mut tabs.projects[index];
                            tab.is_draft = false;
                            tab.view.update(cx, |view, _| {
                                if let Some(selection) = &mut view.selection {
                                    selection.project = project.clone();
                                }
                            });
                        }
                        tabs.update_project(project.clone(), cx);
                        tabs.home.update(cx, |home, cx| {
                            home.record_published_project(project, window, cx);
                        });
                        if tabs.exit.is_none()
                            && let Some(index) = index
                        {
                            tabs.remove_project_tab(index, window, cx);
                        }
                        // A promoted draft becomes a remembered tab;
                        // persist_startup_tabs stays quiet during exit,
                        // so the exit path below republishes it.
                        tabs.persist_startup_tabs(cx);
                    }
                    Ok(None) => {
                        if let Some(index) = index {
                            tabs.remove_project_tab(index, window, cx);
                        }
                    }
                    Err(error) => {
                        tabs.exit = None;
                        tabs.set_active(Some(id), window, cx);
                        tabs.active_view().update(cx, |view, cx| {
                            view.show_toast(
                                format!("Couldn’t close the new project. {error}"),
                                true,
                                window,
                                cx,
                            );
                        });
                    }
                }
                if tabs.exit.is_some() {
                    // The settled draft may have been promoted (it was
                    // excluded from the pre-exit record) or discarded
                    // (removing it may have moved the selection), so
                    // republish the surviving non-draft tabs before
                    // advancing the exit.
                    tabs.persist_startup_tabs_for_exit(cx);
                    tabs.advance_exit(window, cx);
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub(super) fn request_exit(
        &mut self,
        navigation: Navigation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.exit.is_some() {
            return;
        }
        if window.has_active_dialog(cx) {
            if self.home.read(cx).settings.dialog_open() {
                window.close_dialog(cx);
                self.home
                    .update(cx, |home, cx| home.settings_closed(window, cx));
            } else {
                window.push_notification(
                    Notification::warning(
                        "Finish or cancel the open dialog before closing Refract.",
                    )
                    .id::<WindowExit>(),
                    cx,
                );
                return;
            }
        }
        let remaining = self
            .active
            .iter()
            .chain(
                self.projects
                    .iter()
                    .filter(|tab| self.active.as_ref() != Some(&tab.id))
                    .map(|tab| &tab.id),
            )
            .filter(|id| self.closing.as_ref() != Some(*id))
            .cloned()
            .collect();
        self.exit = Some(WindowExit {
            navigation,
            remaining,
        });
        if self.closing.is_none() {
            self.advance_exit(window, cx);
        }
        cx.notify();
    }

    fn advance_exit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let exit = self.exit.as_mut().expect("window exit in progress");
        if let Some(id) = exit.remaining.pop_front() {
            self.prepare_project_close(&id, window, cx);
        } else if self.creation.is_none() {
            if let Some(index) = self.projects.iter().position(|tab| tab.is_draft) {
                self.finalize_draft(index, window, cx);
                return;
            }
            let navigation = exit.navigation.clone();
            self.home.update(cx, |home, cx| {
                home.request_navigation(navigation, window, cx)
            });
        }
    }

    pub(super) fn abort_exit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.exit = None;
        if !self.projects.is_empty() {
            // An edited draft may have become a project during the exit.
            self.persist_startup_tabs(cx);
        }
        // Only fall back to Home when no tab is active any more. A tab
        // that is still open (for example an edited draft promoted
        // during the exit, which is not removed) keeps activation.
        if self.active_index().is_none() {
            self.set_active(None, window, cx);
        }
    }
}

impl Render for ProjectTabs {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.scroll_tab_drag(window, cx);
        // The search picker yields to window exit, Settings, and any
        // dialog (such as a close confirmation). A tab closing from
        // the picker's own row button also marks input as blocked
        // while it finishes, but must not dismiss the picker.
        if self.tab_search.is_some()
            && (self.exit.is_some()
                || self.home.read(cx).settings.dialog_open()
                || window.has_active_dialog(cx))
        {
            self.tab_search = None;
        }
        self.clamp_search_selection(cx);
        let search_overlay = project_tab_search_overlay(self, window, cx);
        // Keep an in-flight theme cross-fade animating even while a
        // project tab (not the home library) is on screen; settling here
        // restores the editor focus tint for the settled theme.
        let tick = crate::palette::theme_transition_tick(window, cx);
        if tick.settled {
            let home = self.home.clone();
            let editor_focused = home
                .read(cx)
                .active_editor()
                .is_some_and(|input| input.read(cx).focus_handle(cx).is_focused(window));
            crate::source_theme::set_editor_focus(editor_focused, cx);
        }
        let auto_hide = self.startup_tabs.auto_hide_top_bar;
        if auto_hide {
            self.top_bar.slide(window, cx);
        }
        let strip_height = self.strip_height();
        let visible = strip_height > gpui::px(0.);
        let strip = visible.then(|| project_tab_strip(self, window, Palette::for_theme(cx), cx));
        let body = div()
            .relative()
            .flex_1()
            .min_h_0()
            .child(self.active_view().clone())
            .children(Library::update_toast(&self.home, cx))
            .when(self.blocks_active_input(), |body| {
                body.child(div().absolute().inset_0().occlude())
            });
        let root = div()
            .id("project-tabs-window")
            .key_context("RefractProjectTabs")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .capture_key_down(cx.listener(|tabs, _: &gpui::KeyDownEvent, window, cx| {
                if tabs.blocks_active_input() {
                    window.prevent_default();
                    cx.stop_propagation();
                }
            }))
            .on_action(cx.listener(|tabs, _: &crate::SaveSource, window, cx| {
                let view = tabs.active_view();
                if !tabs.blocks_active_input()
                    && !view.read(cx).focus_handle.contains_focused(window, cx)
                {
                    view.update(cx, |view, cx| view.save_active_file(window, cx));
                }
            }))
            .on_action(cx.listener(|tabs, _: &NewProjectTab, window, cx| {
                tabs.create_project_tab(window, cx);
            }))
            .on_action(cx.listener(|tabs, _: &CloseActiveProjectTab, window, cx| {
                if tabs.tab_search.is_some() {
                    return;
                }
                if let Some(id) = tabs.active.clone() {
                    tabs.close_project(&id, window, cx);
                }
            }))
            .on_action(cx.listener(|tabs, _: &NextProjectTab, window, cx| {
                tabs.cycle_project_tab(true, window, cx);
            }))
            .on_action(cx.listener(|tabs, _: &PreviousProjectTab, window, cx| {
                tabs.cycle_project_tab(false, window, cx);
            }))
            .on_action(cx.listener(|tabs, _: &ReopenClosedProjectTab, window, cx| {
                tabs.reopen_closed_project_tab(window, cx);
            }))
            .on_action(cx.listener(|tabs, _: &JumpToProjectTab1, window, cx| {
                tabs.jump_project_tab(0, window, cx);
            }))
            .on_action(cx.listener(|tabs, _: &JumpToProjectTab2, window, cx| {
                tabs.jump_project_tab(1, window, cx);
            }))
            .on_action(cx.listener(|tabs, _: &JumpToProjectTab3, window, cx| {
                tabs.jump_project_tab(2, window, cx);
            }))
            .on_action(cx.listener(|tabs, _: &JumpToProjectTab4, window, cx| {
                tabs.jump_project_tab(3, window, cx);
            }))
            .on_action(cx.listener(|tabs, _: &JumpToProjectTab5, window, cx| {
                tabs.jump_project_tab(4, window, cx);
            }))
            .on_action(cx.listener(|tabs, _: &JumpToProjectTab6, window, cx| {
                tabs.jump_project_tab(5, window, cx);
            }))
            .on_action(cx.listener(|tabs, _: &JumpToProjectTab7, window, cx| {
                tabs.jump_project_tab(6, window, cx);
            }))
            .on_action(cx.listener(|tabs, _: &JumpToProjectTab8, window, cx| {
                tabs.jump_project_tab(7, window, cx);
            }))
            .on_action(cx.listener(|tabs, _: &JumpToLastProjectTab, window, cx| {
                tabs.jump_last_project_tab(window, cx);
            }))
            .on_action(cx.listener(|tabs, _: &MoveProjectTabLeft, window, cx| {
                tabs.move_active_project_tab(false, window, cx);
            }))
            .on_action(cx.listener(|tabs, _: &MoveProjectTabRight, window, cx| {
                tabs.move_active_project_tab(true, window, cx);
            }))
            .on_action(cx.listener(|tabs, _: &SearchOpenProjectTabs, window, cx| {
                tabs.toggle_project_search(window, cx);
            }))
            .when(auto_hide, |root| {
                root.on_mouse_move(cx.listener(|tabs, event: &gpui::MouseMoveEvent, _, cx| {
                    if event.pressed_button.is_some() {
                        return;
                    }
                    tabs.top_bar.update_pointer(event.position.y, cx);
                }))
                .capture_any_mouse_up(cx.listener(|tabs, event: &gpui::MouseUpEvent, _, cx| {
                    if tabs.top_bar.revealed {
                        tabs.top_bar.update_pointer(event.position.y, cx);
                    }
                }))
                .on_mouse_exit(cx.listener(|tabs, _, _, cx| tabs.top_bar.reveal(false, cx)))
            });
        let root = if auto_hide {
            root.children(strip.map(|strip| {
                let height = gpui::px(crate::project_tab_strip::PROJECT_TAB_STRIP_HEIGHT);
                let bar = div()
                    .relative()
                    .flex_none()
                    .mt(strip_height - height)
                    .w_full()
                    .h(height)
                    .occlude()
                    .child(strip);
                #[cfg(windows)]
                let bar = bar.children(crate::window_chrome::overlay(window, cx, false));
                bar
            }))
            .child(body)
        } else {
            root.children(strip).child(body)
        }
        .when(self.home.read(cx).settings.dialog_open(), |root| {
            root.child(
                div()
                    .debug_selector(|| "project-tabs-settings-backdrop".into())
                    .absolute()
                    .inset_0()
                    .bg(rgba(0x00000066)),
            )
        })
        .when_some(search_overlay, |root, overlay| root.child(overlay));
        #[cfg(windows)]
        let root = root.when(!auto_hide, |root| {
            root.children(crate::window_chrome::overlay(window, cx, false))
        });
        root
    }
}

impl Library {
    pub(super) fn tab_strip_height(&self, cx: &App) -> gpui::Pixels {
        self.tab
            .as_ref()
            .and_then(|tab| tab.tabs.upgrade())
            .map_or(gpui::px(0.), |tabs| tabs.read(cx).strip_height())
    }

    pub(super) fn pdf_stats(&self, cx: &App) -> bool {
        self.tab
            .as_ref()
            .and_then(|tab| tab.tabs.upgrade())
            .is_some_and(|tabs| tabs.read(cx).startup_tabs.pdf_stats)
    }

    pub(super) fn set_pdf_stats(&self, enabled: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(tab) = &self.tab {
            tab.defer(window, cx, move |tabs, window, cx| {
                tabs.startup_tabs.pdf_stats = enabled;
                window.refresh();
                tabs.persist_startup_tabs(cx);
                cx.notify();
            });
        }
    }

    pub(super) fn auto_hide_top_bar(&self, cx: &App) -> bool {
        self.tab
            .as_ref()
            .and_then(|tab| tab.tabs.upgrade())
            .is_some_and(|tabs| tabs.read(cx).startup_tabs.auto_hide_top_bar)
    }

    pub(super) fn set_auto_hide_top_bar(
        &self,
        enabled: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(tab) = &self.tab {
            tab.defer(window, cx, move |tabs, _, cx| {
                tabs.startup_tabs.auto_hide_top_bar = enabled;
                tabs.top_bar = TopBar::default();
                tabs.persist_startup_tabs(cx);
                cx.notify();
            });
        }
    }

    pub(super) fn is_active_tab(&self) -> bool {
        self.tab.as_ref().is_none_or(|tab| tab.active)
    }

    /// Whether the next launch reopens the current session's project
    /// tabs. Settings reads this for its initial state; in a tabbed
    /// window the owning [`ProjectTabs`] is authoritative, and a
    /// standalone library falls back to the persisted record.
    pub(super) fn restore_tabs_on_startup(&self, cx: &App) -> bool {
        if let Some(tab) = &self.tab
            && let Some(tabs) = tab.tabs.upgrade()
        {
            return tabs.read(cx).restore_tabs_on_startup();
        }
        StartupTabs::load(&self.profile.startup_tabs_file()).restore_tabs_on_startup
    }

    /// Change the startup tab policy through the owning
    /// [`ProjectTabs`], which persists it with the currently open tabs.
    /// Settings must use this rather than writing the record itself, or
    /// the next tab change would overwrite the setting.
    pub(super) fn set_restore_tabs_on_startup(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
        restore: bool,
    ) {
        if let Some(tab) = &self.tab {
            tab.defer(window, cx, move |tabs, _, cx| {
                tabs.set_restore_tabs_on_startup(restore, cx)
            });
        } else {
            let path = self.profile.startup_tabs_file();
            let mut recorded = StartupTabs::load(&path);
            recorded.restore_tabs_on_startup = restore;
            self.persistence.enqueue(
                cx,
                path.clone(),
                "Couldn’t save the open project tabs.",
                move || recorded.save(&path),
                |_, _| {},
                // Best effort, like the tabbed writer: never block exit.
                |_, _, message| eprintln!("{message}"),
            );
        }
    }

    pub(super) fn sync_open_tabs_model_preferences(
        &self,
        mode: AssistantConnection,
        preferences: AssistantPreferences,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = &self.tab else { return };
        let except = tab.project_id.clone();
        let tabs = tab.tabs.clone();
        cx.defer(move |app| {
            let _ = tabs.update(app, |tabs, cx| {
                for tab in &tabs.projects {
                    if except.as_ref() != Some(&tab.id) {
                        tab.view.update(cx, |view, cx| {
                            view.sync_model_preferences(mode, &preferences, cx);
                        });
                    }
                }
            });
        });
    }

    /// Propagate an account change to the other open tabs: Home Settings
    /// is the only place the connection can change, but every project
    /// tab owns its provider list and warm pool, so without this the
    /// tabs would keep sending turns through the previous mode. Deferred
    /// through the tab binding because this Library is mid-update.
    pub(super) fn invalidate_open_tabs_warm_processes(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(tab) = &self.tab {
            let except = tab.project_id.clone();
            tab.defer(window, cx, move |tabs, _, cx| {
                tabs.invalidate_open_tabs_warm_processes(except.as_deref(), cx)
            });
        }
    }

    pub(super) fn refresh_open_tabs_provider_models(
        &self,
        changed: Provider,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(tab) = &self.tab {
            let except = tab.project_id.clone();
            tab.defer(window, cx, move |tabs, window, cx| {
                tabs.refresh_open_tabs_provider_models(changed, except.as_deref(), window, cx)
            });
        }
    }

    pub(super) fn refresh_tabs_on_provider_sign_in(
        &self,
        provider: Provider,
        window: AnyWindowHandle,
        app: &App,
    ) -> Option<async_channel::Sender<()>> {
        let tab = self.tab.as_ref()?;
        let except = tab.project_id.clone();
        let tabs = tab.tabs.clone();
        let (signed_in, completed) = async_channel::bounded(1);
        // The originating picker may close before model discovery ends.
        app.spawn(async move |cx| {
            if completed.recv().await.is_ok() {
                let _ = window.update(cx, |_, window, app| {
                    let _ = tabs.update(app, |tabs, cx| {
                        tabs.refresh_open_tabs_provider_models(
                            provider,
                            except.as_deref(),
                            window,
                            cx,
                        );
                    });
                });
            }
        })
        .detach();
        Some(signed_in)
    }

    fn set_tab_active(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(tab) = &mut self.tab {
            tab.active = active;
            if active && tab.is_home() {
                self.refresh_project_edits(cx);
                self.refresh_project_thumbnails(window, cx);
                self.present_pending_project_import_choice(window, cx);
            }
        }
        if active {
            if self
                .selection
                .as_mut()
                .is_some_and(|selection| std::mem::take(&mut selection.build.pending_sync_reveal))
            {
                self.reveal_workspace_pane(Pane::Preview, window, cx);
            }
            self.request_pdf_frame(window, cx);
            self.editor_find.focus_query(window, cx);
            self.apply_pending_source_target(window, cx);
        } else {
            self.divider_drag = None;
            self.entry_menu = None;
            self.project_menu = None;
            self.commands.close();
            self.close_model_menu(false, window, cx);
            self.sync_pdf_visibility(window, cx);
        }
        cx.notify();
    }

    pub(super) fn show_projects(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(tab) = &self.tab {
            tab.defer(window, cx, |tabs, window, cx| {
                tabs.activate(None, window, cx)
            });
        } else {
            self.request_navigation(Navigation::Projects, window, cx);
        }
    }

    pub(super) fn finish_project_tab_close(
        &self,
        proceed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(tab) = &self.tab
            && let Some(id) = &tab.project_id
        {
            let id = id.clone();
            tab.defer(window, cx, move |tabs, window, cx| {
                tabs.finish_project_close(id, proceed, window, cx);
            });
        }
    }

    pub(super) fn abort_tabbed_exit(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(tab) = &self.tab {
            tab.defer(window, cx, |tabs, window, cx| tabs.abort_exit(window, cx));
        }
    }
}
