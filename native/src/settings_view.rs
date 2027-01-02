#[path = "settings_title_model.rs"]
pub(crate) mod title_model;

mod bloodtex;
mod dialog;

use self::bloodtex::BloodTexPanel;
use refract_native::updates::bloodtex::PreparedBloodTex;

use super::{Library, Navigation, Palette, monospace_font};
use crate::account_settings_view::{AccountControls, AccountProfile, AccountSection};
use crate::conversation_view::models::provider_logo;
use crate::keybinds_catalog::{catalog as keybind_catalog, filter_catalog};
use gpui::{
    BoxShadow, ClipboardItem, Context, Div, Entity, FocusHandle, Focusable, FontWeight,
    KeyDownEvent, PathPromptOptions, Pixels, ScrollHandle, SharedString, Size, Subscription, Task,
    TestSupportExt as _, WeakEntity, Window, actions, div, point, prelude::*, px, rgb, svg,
};
use gpui_component::{
    Disableable, Sizable, Theme, WindowExt,
    button::{Button, ButtonCustomVariant, ButtonVariants},
    dialog::{DialogEntrance, DialogTitle},
    input::{Input, InputEvent, InputState},
    scroll::{Scrollbar, ScrollbarMode},
    select::{Select, SelectDelegate, SelectEvent, SelectItem, SelectState},
    tooltip::Tooltip,
};
use refract_native::updates::{
    CHECK_INTERVAL, DesktopUpdater, PreparedUpdate, UpdateTrack, installed_version,
};
use refract_native::{
    assistant_launch::{
        discover_antigravity_cli, discover_opencode_cli, install_antigravity_cli,
        install_opencode_cli, opencode_install_supported,
    },
    conversation::Provider,
    profile_path::Profile,
    projects_dir_migration::{
        MoveError, MovePhase, ProjectsDirStats, open_directory, projects_dir_stats,
        validate_destination,
    },
    provider_error::ProviderError,
    theme_preference::{THEME_PREFERENCES, ThemePreference},
};
use std::{
    cell::Cell,
    fs, io,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

const DISABLED: &str =
    "Automatic updates are available in the installed Windows and Apple Silicon macOS apps.";
const INSTALL_UPDATE: &str = if cfg!(target_os = "macos") {
    "Install update"
} else {
    "Restart to update"
};
const DIALOG_PADDING: Pixels = px(20.);
const HEADER_HEIGHT: Pixels = px(56.);
const SCROLLBAR_GUTTER: Pixels = px(10.);
const THEME_SEGMENT_WIDTH: Pixels = px(32.);
const THEME_SEGMENT_HEIGHT: Pixels = px(24.);
const THEME_TRACK_HEIGHT: Pixels = px(32.);
const THEME_TRACK_PADDING: Pixels = px(3.);

#[derive(Clone)]
struct TrackChoice(UpdateTrack);

impl SelectItem for TrackChoice {
    type Value = UpdateTrack;

    fn title(&self) -> SharedString {
        match self.0 {
            UpdateTrack::Stable => "Stable",
            UpdateTrack::Beta => "Pre-release",
        }
        .into()
    }

    fn value(&self) -> &UpdateTrack {
        &self.0
    }
}

#[derive(Clone)]
struct StartupChoice(bool);

impl SelectItem for StartupChoice {
    type Value = bool;

    fn title(&self) -> SharedString {
        if self.0 {
            "Remember open tabs"
        } else {
            "Close all tabs"
        }
        .into()
    }

    fn value(&self) -> &bool {
        &self.0
    }
}

#[derive(Clone, Copy, PartialEq)]
enum AntigravityAction {
    SignIn,
    SignOut,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum AntigravityConnection {
    Unknown,
    NotInstalled,
    SignedOut,
    SignedIn,
}

impl AntigravityConnection {
    fn from_sign_in(signed_in: bool) -> Self {
        if signed_in {
            Self::SignedIn
        } else {
            Self::SignedOut
        }
    }
}

struct AntigravityWork {
    action: AntigravityAction,
    cancel: Arc<AtomicBool>,
}

/// A validated destination awaiting move confirmation in Settings.
#[derive(Clone)]
struct StorageConfirmation {
    destination: PathBuf,
    stats: ProjectsDirStats,
}

/// Live transfer state rendered inside the STORAGE card.
#[derive(Clone)]
struct StorageProgress {
    phase: MovePhase,
    percent: u8,
    /// Human-readable current file (project UUIDs mapped to project
    /// names) for the progress detail line.
    display_file: Option<String>,
    files_done: usize,
    files_total: usize,
    bytes_done: u64,
    bytes_total: u64,
}

/// Completion state rendered inside the STORAGE card after a move.
#[derive(Clone)]
struct StorageCompleted {
    destination: PathBuf,
    stats: ProjectsDirStats,
    cleanup_warning: Option<String>,
}

/// Which page of the Settings dialog is showing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SettingsTab {
    General,
    Keybinds,
}

actions!(settings_tabs, [ActivateSettingsTab]);
actions!(settings_theme, [ActivateThemeSegment]);
actions!(settings_keybinds, [ClearKeybindsFilter]);

pub(super) fn init(cx: &mut gpui::App) {
    // The dialog layer binds Enter to its Confirm action, which
    // dispatches before key handlers; Settings has no primary confirm
    // action, so owning Enter as NoAction on the Settings dialog
    // context keeps dialog Confirm from closing Settings when Enter is
    // pressed on inner controls (plain settings_button buttons,
    // key-down handlers, or the single-line Keybinds filter input
    // whose Enter propagates). Deeper control contexts (tab switcher,
    // theme segments, keybinds clear buttons, Input, Select, List)
    // retain precedence.
    cx.bind_keys([
        gpui::KeyBinding::new("enter", gpui::NoAction, Some("RefractSettingsDialog")),
        gpui::KeyBinding::new("enter", ActivateSettingsTab, Some("RefractSettingsTabs")),
        gpui::KeyBinding::new("space", ActivateSettingsTab, Some("RefractSettingsTabs")),
        gpui::KeyBinding::new("enter", ActivateThemeSegment, Some("RefractSettingsTheme")),
        gpui::KeyBinding::new("space", ActivateThemeSegment, Some("RefractSettingsTheme")),
        gpui::KeyBinding::new(
            "enter",
            ClearKeybindsFilter,
            Some("RefractSettingsKeybindsClear"),
        ),
        gpui::KeyBinding::new(
            "space",
            ClearKeybindsFilter,
            Some("RefractSettingsKeybindsClear"),
        ),
    ]);
}

pub(super) struct SettingsView {
    pub(crate) profile: Profile,
    pub(crate) title_controls: Option<title_model::Controls>,
    pub(super) account: AccountControls,
    antigravity_sign_in_focus: FocusHandle,
    antigravity_work: Option<AntigravityWork>,
    antigravity_refresh: Option<Arc<AtomicBool>>,
    antigravity_refresh_pending: bool,
    antigravity_connection: AntigravityConnection,
    antigravity_status: Option<String>,
    opencode_install_focus: FocusHandle,
    opencode_work: Option<Arc<AtomicBool>>,
    opencode_installed: bool,
    opencode_error: Option<String>,
    track: UpdateTrack,
    track_select: Entity<SelectState<Vec<TrackChoice>>>,
    _track_subscription: Subscription,
    restore_tabs_on_startup: bool,
    startup_select: Entity<SelectState<Vec<StartupChoice>>>,
    _startup_subscription: Subscription,
    auto_hide_top_bar: bool,
    pdf_stats: bool,
    theme_preference: ThemePreference,
    top_bar_focus: FocusHandle,
    stats_focus: FocusHandle,
    theme_focuses: [FocusHandle; 3],
    pub(super) theme_thumb_slide: Option<ThemeThumbSlide>,
    theme_hovered: Option<ThemePreference>,
    open_focus: FocusHandle,
    close_focus: FocusHandle,
    check_focus: FocusHandle,
    restart_focus: FocusHandle,
    active_tab: SettingsTab,
    keybinds_query: Entity<InputState>,
    _keybinds_subscription: Subscription,
    general_focus: FocusHandle,
    keybinds_focus: FocusHandle,
    keybinds_clear_focus: FocusHandle,
    keybinds_empty_clear_focus: FocusHandle,
    scroll_handle: Option<ScrollHandle>,
    keybinds_escape_keys: Option<Subscription>,
    install_version: String,
    message: String,
    error: Option<String>,
    downloading: Option<u8>,
    updater: Option<DesktopUpdater>,
    bloodtex: BloodTexPanel,
    prepared_bloodtex: Option<PreparedBloodTex>,
    bloodtex_work: Option<UpdateWork>,
    prepared: Option<PreparedUpdate>,
    pub(super) update_toast: Option<String>,
    work: Option<UpdateWork>,
    save: Option<Task<()>>,
    dialog_is_open: bool,
    /// Active projects directory this view was opened for; synced from
    /// the owning `Library` on open and after a completed move. The
    /// profile is authoritative for configuration paths.
    projects_dir: PathBuf,
    storage_is_custom: bool,
    storage_stats: Option<ProjectsDirStats>,
    storage_stats_task: Option<Task<()>>,
    storage_stats_generation: u64,
    storage_error: Option<String>,
    storage_confirmation: Option<StorageConfirmation>,
    storage_progress: Option<StorageProgress>,
    storage_completed: Option<StorageCompleted>,
    storage_move_cancel: Option<Arc<AtomicBool>>,
    storage_move_task: Option<Task<()>>,
    storage_pick_task: Option<Task<()>>,
    storage_validate_task: Option<Task<()>>,
    storage_open_task: Option<Task<()>>,
    storage_copy_task: Option<Task<()>>,
    storage_copied: bool,
    storage_copy_hovered: bool,
    storage_reset_focus: FocusHandle,
    storage_open_focus: FocusHandle,
    storage_move_focus: FocusHandle,
    storage_copy_focus: FocusHandle,
    storage_choose_another_focus: FocusHandle,
    storage_confirm_cancel_focus: FocusHandle,
    storage_confirm_move_focus: FocusHandle,
    storage_move_cancel_focus: FocusHandle,
    storage_error_dismiss_focus: FocusHandle,
    storage_completed_open_focus: FocusHandle,
    storage_completed_done_focus: FocusHandle,
}

/// Transient render projection of [`SettingsView`], built fresh from live
/// state for each dialog render. It is never stored or synced.
struct SettingsDialog {
    bloodtex: BloodTexPanel,
    active_tab: SettingsTab,
    keybinds_query: Entity<InputState>,
    general_focus: FocusHandle,
    keybinds_focus: FocusHandle,
    keybinds_clear_focus: FocusHandle,
    keybinds_empty_clear_focus: FocusHandle,
    account: AccountSection,
    antigravity_sign_in_focus: FocusHandle,
    antigravity_action: Option<AntigravityAction>,
    antigravity_connection: AntigravityConnection,
    antigravity_status: Option<String>,
    opencode_install_focus: FocusHandle,
    opencode_busy: bool,
    opencode_installed: bool,
    opencode_error: Option<String>,
    titles: Option<title_model::Fields>,
    track_select: Entity<SelectState<Vec<TrackChoice>>>,
    startup_select: Entity<SelectState<Vec<StartupChoice>>>,
    auto_hide_top_bar: bool,
    pdf_stats: bool,
    theme_preference: ThemePreference,
    top_bar_focus: FocusHandle,
    stats_focus: FocusHandle,
    theme_focuses: [FocusHandle; 3],
    theme_thumb_slide: Option<ThemeThumbSlide>,
    theme_hovered: Option<ThemePreference>,
    close_focus: FocusHandle,
    check_focus: FocusHandle,
    restart_focus: FocusHandle,
    install_version: String,
    status: String,
    error: Option<String>,
    downloading: Option<u8>,
    track_saving: bool,
    check_available: bool,
    restart_visible: bool,
    restart_available: bool,
    storage_projects_dir: PathBuf,
    storage_is_custom: bool,
    storage_stats: Option<ProjectsDirStats>,
    storage_error: Option<String>,
    storage_confirmation: Option<StorageConfirmation>,
    storage_progress: Option<StorageProgress>,
    storage_completed: Option<StorageCompleted>,
    storage_move_active: bool,
    storage_pick_active: bool,
    storage_validate_active: bool,
    storage_copied: bool,
    storage_copy_hovered: bool,
    storage_reset_focus: FocusHandle,
    storage_open_focus: FocusHandle,
    storage_move_focus: FocusHandle,
    storage_copy_focus: FocusHandle,
    storage_choose_another_focus: FocusHandle,
    storage_confirm_cancel_focus: FocusHandle,
    storage_confirm_move_focus: FocusHandle,
    storage_move_cancel_focus: FocusHandle,
    storage_error_dismiss_focus: FocusHandle,
    storage_completed_open_focus: FocusHandle,
    storage_completed_done_focus: FocusHandle,
}

/// A sliding-thumb movement between two theme segments, sampled during
/// render the same way `workspace_motion` samples its slides.
#[derive(Clone, Copy)]
pub(super) struct ThemeThumbSlide {
    /// Fractional segment index the slide starts from: the previous
    /// segment, or the interpolated position when reversing mid-slide.
    from: f32,
    to: usize,
    started_at: Instant,
}

impl ThemeThumbSlide {
    /// The thumb's fractional segment index at `now`; the target index
    /// once the slide settles or when motion is reduced.
    fn offset_at(self, now: Instant, reduce_motion: bool) -> f32 {
        if reduce_motion {
            return self.to as f32;
        }
        let elapsed = now.saturating_duration_since(self.started_at);
        if elapsed >= crate::palette::THEME_TRANSITION_DURATION {
            return self.to as f32;
        }
        let progress = crate::palette::ease_out_cubic(
            elapsed.as_secs_f32() / crate::palette::THEME_TRANSITION_DURATION.as_secs_f32(),
        );
        self.from + (self.to as f32 - self.from) * progress
    }

    pub(super) fn is_active_at(self, now: Instant, reduce_motion: bool) -> bool {
        !reduce_motion
            && now.saturating_duration_since(self.started_at)
                < crate::palette::THEME_TRANSITION_DURATION
    }
}

/// The subtitle under the Theme row for a preference, naming the resolved
/// appearance while following the system.
fn theme_subtitle(preference: ThemePreference, system_dark: bool) -> String {
    match preference {
        ThemePreference::System => format!(
            "Follows your system appearance (currently {}).",
            if system_dark { "Dark" } else { "Light" }
        ),
        ThemePreference::Light => "Always use light appearance.".into(),
        ThemePreference::Dark => "Always use dark appearance.".into(),
    }
}

fn theme_icon(preference: ThemePreference) -> &'static str {
    match preference {
        ThemePreference::Light => "refract/sun.svg",
        ThemePreference::Dark => "refract/moon.svg",
        ThemePreference::System => "refract/monitor.svg",
    }
}

fn theme_segment_id(preference: ThemePreference) -> &'static str {
    match preference {
        ThemePreference::Light => "settings-theme-light",
        ThemePreference::Dark => "settings-theme-dark",
        ThemePreference::System => "settings-theme-system",
    }
}

struct SettingsScroll {
    handle: ScrollHandle,
    viewport: Cell<Option<Size<Pixels>>>,
    focused_edge: Cell<Option<ScrollEdge>>,
    account_focus: FocusHandle,
}

#[derive(Clone, PartialEq)]
enum ScrollEdge {
    AccountSelector,
    AccountAction(FocusHandle),
    Antigravity,
    OpenCode,
    TitleModel,
    Appearance,
    TopBar,
    Stats,
    Startup,
    Storage,
    StorageConfirmation,
    Track,
    Updates,
    BloodTex,
    KeybindsEmptyClear,
}

impl SettingsScroll {
    fn contents(
        &self,
        settings: &SettingsDialog,
        library: WeakEntity<Library>,
        width: Pixels,
        palette: Palette,
        window: &Window,
        app: &gpui::App,
    ) -> impl IntoElement {
        let focused_edge = if self.account_focus.is_focused(window) {
            // The Codex selector is no longer at the top of the dialog
            // (Appearance and Startup sit above AI Providers), so it
            // needs a reveal like every other edge instead of a reset
            // to offset (0, 0), which left the initially focused
            // selector clipped below the fold in short windows.
            Some(ScrollEdge::AccountSelector)
        } else if settings.keybinds_empty_clear_focus.is_focused(window) {
            Some(ScrollEdge::KeybindsEmptyClear)
        } else if let Some(focus) = settings.account.focused_action(window) {
            Some(ScrollEdge::AccountAction(focus.clone()))
        } else if settings.antigravity_sign_in_focus.is_focused(window) {
            Some(ScrollEdge::Antigravity)
        } else if settings.opencode_install_focus.is_focused(window) {
            Some(ScrollEdge::OpenCode)
        } else if settings
            .titles
            .as_ref()
            .is_some_and(|titles| titles.is_focused(window))
        {
            Some(ScrollEdge::TitleModel)
        } else if settings
            .theme_focuses
            .iter()
            .any(|focus| focus.is_focused(window))
        {
            Some(ScrollEdge::Appearance)
        } else if settings.top_bar_focus.contains_focused(window, app) {
            Some(ScrollEdge::TopBar)
        } else if settings.stats_focus.contains_focused(window, app) {
            Some(ScrollEdge::Stats)
        } else if [
            &settings.storage_choose_another_focus,
            &settings.storage_confirm_cancel_focus,
            &settings.storage_confirm_move_focus,
        ]
        .into_iter()
        .any(|focus| focus.is_focused(window))
        {
            Some(ScrollEdge::StorageConfirmation)
        } else if [
            &settings.storage_open_focus,
            &settings.storage_move_focus,
            &settings.storage_copy_focus,
            &settings.storage_move_cancel_focus,
            &settings.storage_error_dismiss_focus,
            &settings.storage_completed_open_focus,
            &settings.storage_completed_done_focus,
            &settings.storage_reset_focus,
        ]
        .into_iter()
        .any(|focus| focus.is_focused(window))
        {
            Some(ScrollEdge::Storage)
        } else if settings
            .startup_select
            .read(app)
            .focus_handle(app)
            .is_focused(window)
        {
            Some(ScrollEdge::Startup)
        } else if settings
            .track_select
            .read(app)
            .focus_handle(app)
            .is_focused(window)
        {
            Some(ScrollEdge::Track)
        } else if [&settings.check_focus, &settings.restart_focus]
            .into_iter()
            .any(|focus| focus.is_focused(window))
        {
            Some(ScrollEdge::Updates)
        } else if settings.bloodtex.is_focused(window) {
            Some(ScrollEdge::BloodTex)
        } else {
            None
        };
        // Keep the theme thumb slide animating while the dialog is open.
        if settings.theme_thumb_slide.is_some_and(|slide| {
            slide.is_active_at(app.background_executor().now(), app.reduce_motion())
        }) && window.is_visible()
        {
            window.request_animation_frame();
        }
        let focus_changed = self.focused_edge.replace(focused_edge.clone()) != focused_edge;
        let viewport = window.viewport_size();
        let unchanged_viewport = self.viewport.replace(Some(viewport)) == Some(viewport);
        let reveal = (focus_changed || !unchanged_viewport)
            .then_some(focused_edge)
            .flatten();
        let reserve_gutter =
            !cfg!(target_os = "macos") && unchanged_viewport && self.handle.max_offset().y > px(0.);
        let gutter = if reserve_gutter {
            SCROLLBAR_GUTTER
        } else {
            px(0.)
        };
        let keybinds_pinned = settings.active_tab == SettingsTab::Keybinds;
        let pinned_bar_height = if keybinds_pinned { px(44.) } else { px(0.) };
        let max_height =
            (viewport.height * 0.85 - HEADER_HEIGHT - px(2.) - pinned_bar_height).max(px(0.));
        let measured = self.handle.clone();
        let filter_library = library.clone();
        div()
            .debug_selector(|| "settings-dialog".into())
            .key_context("RefractSettingsDialog")
            .flex()
            .flex_col()
            .child(settings.header(library.clone(), palette))
            .when(keybinds_pinned, |column| {
                column.child(
                    div()
                        .px(DIALOG_PADDING)
                        .pb(px(10.))
                        .border_b_1()
                        .border_color(rgb(palette.border))
                        .child(settings.keybinds_filter_bar(filter_library, palette, app)),
                )
            })
            .child(
                div()
                    .relative()
                    .child(
                        div()
                            .on_children_prepainted(move |_, window, app| {
                                let needs_gutter =
                                    !cfg!(target_os = "macos") && measured.max_offset().y > px(0.);
                                if needs_gutter != reserve_gutter {
                                    window.defer(app, |window, _| window.refresh());
                                }
                            })
                            .id("settings-scroll")
                            .test_support()
                            .debug_selector(|| "settings-scroll".into())
                            .w_full()
                            .max_h(max_height)
                            .flex()
                            .flex_col()
                            .overflow_y_scroll()
                            .track_scroll(&self.handle)
                            .child(
                                div()
                                    .flex_none()
                                    .p(DIALOG_PADDING)
                                    .pr(DIALOG_PADDING + gutter)
                                    .child(settings.contents(
                                        library,
                                        palette,
                                        app,
                                        width,
                                        reveal,
                                        &self.handle,
                                    )),
                            ),
                    )
                    .child(
                        div().absolute().inset_0().child(
                            Scrollbar::vertical(&self.handle)
                                .mode(ScrollbarMode::Always)
                                .styles(|styles| {
                                    styles
                                        .track(|track| {
                                            track
                                                .width(SCROLLBAR_GUTTER)
                                                .bg(gpui::transparent_black())
                                        })
                                        .thumb(|thumb| {
                                            thumb
                                                .width(px(6.))
                                                .radius(px(3.))
                                                .bg(rgb(palette.input_border))
                                        })
                                }),
                        ),
                    ),
            )
    }
}

pub(super) enum UpdateCheck {
    Current,
    Unchanged(String),
    Ready(PreparedUpdate),
}

struct UpdateWork {
    cancel: Arc<AtomicBool>,
    _task: Task<()>,
}

impl Drop for UpdateWork {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl SettingsView {
    pub(super) fn finish_update_check(&mut self, result: std::io::Result<UpdateCheck>) {
        self.message = match result {
            Ok(UpdateCheck::Ready(update)) => {
                let version = update.candidate().version().to_string();
                self.update_toast = Some(version.clone());
                self.prepared = Some(update);
                format!("{version} is ready to install.")
            }
            Ok(UpdateCheck::Unchanged(version)) => format!("{version} is ready to install."),
            Ok(UpdateCheck::Current) => {
                self.prepared = None;
                self.update_toast = None;
                "Up to date · Checked automatically every 10 min".into()
            }
            Err(error) => format!("{error}. Updates will retry in 10 minutes."),
        };
    }

    pub(super) fn new(
        profile: Profile,
        projects_dir: PathBuf,
        account_profile: Option<AccountProfile>,
        window: &mut Window,
        cx: &mut Context<Library>,
    ) -> Self {
        let track = UpdateTrack::load(profile.dir());
        let selector = cx.new(|cx| {
            let options = vec![
                TrackChoice(UpdateTrack::Stable),
                TrackChoice(UpdateTrack::Beta),
            ];
            let mut state = SelectState::new(options, None, window, cx);
            state.set_selected_value(&track, window, cx);
            state
        });
        let subscription = cx.subscribe_in(&selector, window, |library, _, event, window, cx| {
            if let SelectEvent::Confirm(Some(track)) = event {
                library.change_update_track(*track, window, cx);
            }
        });
        let startup_selector = cx.new(|cx| {
            let options = vec![StartupChoice(false), StartupChoice(true)];
            let mut state = SelectState::new(options, None, window, cx);
            state.set_selected_value(&false, window, cx);
            state
        });
        let startup_subscription = cx.subscribe_in(
            &startup_selector,
            window,
            |library, _, event, window, cx| {
                if let SelectEvent::Confirm(Some(restore)) = event {
                    library.change_restore_tabs_on_startup(*restore, window, cx);
                }
            },
        );
        let keybinds_query =
            cx.new(|cx| InputState::new(window, cx).placeholder("Filter keybinds..."));
        let keybinds_subscription =
            cx.subscribe_in(&keybinds_query, window, |library, _, event, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    library.reset_settings_scroll();
                    cx.notify();
                }
            });
        let updater = DesktopUpdater::installed(profile.dir());
        let bloodtex = BloodTexPanel::new(profile.dir(), cx);
        let account = AccountControls::new(profile.dir(), account_profile, window, cx);
        let message = if updater.is_some() {
            "Checked automatically every 10 min"
        } else {
            DISABLED
        };
        let storage_is_custom = profile.projects_dir_is_custom();
        let mut settings = Self {
            profile,
            title_controls: None,
            account,
            antigravity_sign_in_focus: cx.focus_handle().tab_stop(true),
            antigravity_work: None,
            antigravity_refresh: None,
            antigravity_refresh_pending: false,
            antigravity_connection: AntigravityConnection::Unknown,
            antigravity_status: None,
            opencode_install_focus: cx.focus_handle().tab_stop(true),
            opencode_work: None,
            opencode_installed: false,
            opencode_error: None,
            track,
            track_select: selector,
            _track_subscription: subscription,
            // Synced from the authoritative startup-tabs record on open;
            // `SettingsView::new` runs before the owning `Library` exists.
            restore_tabs_on_startup: false,
            startup_select: startup_selector,
            _startup_subscription: startup_subscription,
            auto_hide_top_bar: false,
            pdf_stats: false,
            // Synced from the authoritative app-global preference on open,
            // like the startup-tabs record above.
            theme_preference: crate::palette::theme_preference(cx),
            top_bar_focus: cx.focus_handle().tab_stop(false),
            stats_focus: cx.focus_handle().tab_stop(false),
            theme_focuses: [
                cx.focus_handle().tab_stop(false),
                cx.focus_handle().tab_stop(false),
                cx.focus_handle().tab_stop(false),
            ],
            theme_thumb_slide: None,
            theme_hovered: None,
            open_focus: cx.focus_handle().tab_stop(true).tab_index(1),
            close_focus: cx.focus_handle().tab_stop(true),
            check_focus: cx.focus_handle().tab_stop(true),
            restart_focus: cx.focus_handle().tab_stop(true),
            active_tab: SettingsTab::General,
            keybinds_query,
            _keybinds_subscription: keybinds_subscription,
            general_focus: cx.focus_handle().tab_stop(true),
            keybinds_focus: cx.focus_handle().tab_stop(true),
            keybinds_clear_focus: cx.focus_handle().tab_stop(true),
            keybinds_empty_clear_focus: cx.focus_handle().tab_stop(true),
            scroll_handle: None,
            keybinds_escape_keys: None,
            install_version: installed_version().to_string(),
            message: message.to_owned(),
            error: None,
            downloading: None,
            updater,
            bloodtex,
            prepared_bloodtex: None,
            bloodtex_work: None,
            prepared: None,
            update_toast: None,
            work: None,
            save: None,
            dialog_is_open: false,
            storage_is_custom,
            projects_dir: projects_dir.clone(),
            storage_stats: None,
            storage_stats_task: None,
            storage_stats_generation: 0,
            storage_error: None,
            storage_confirmation: None,
            storage_progress: None,
            storage_completed: None,
            storage_move_cancel: None,
            storage_move_task: None,
            storage_pick_task: None,
            storage_validate_task: None,
            storage_open_task: None,
            storage_copy_task: None,
            storage_copied: false,
            storage_copy_hovered: false,
            storage_reset_focus: cx.focus_handle().tab_stop(true),
            storage_open_focus: cx.focus_handle().tab_stop(true),
            storage_move_focus: cx.focus_handle().tab_stop(true),
            storage_copy_focus: cx.focus_handle().tab_stop(true),
            storage_choose_another_focus: cx.focus_handle().tab_stop(true),
            storage_confirm_cancel_focus: cx.focus_handle().tab_stop(true),
            storage_confirm_move_focus: cx.focus_handle().tab_stop(true),
            storage_move_cancel_focus: cx.focus_handle().tab_stop(true),
            storage_error_dismiss_focus: cx.focus_handle().tab_stop(true),
            storage_completed_open_focus: cx.focus_handle().tab_stop(true),
            storage_completed_done_focus: cx.focus_handle().tab_stop(true),
        };
        settings.sync_theme_tab_stop();
        settings
    }

    /// Keep exactly the selected theme segment's focus handle in the
    /// tab order (a single roving tab stop for the segmented control).
    /// `FocusHandle::tab_stop` updates the shared focus-map entry, so
    /// this must run whenever the preference is synced or changed.
    fn sync_theme_tab_stop(&mut self) {
        let selected = self.theme_preference.index();
        for (index, focus) in self.theme_focuses.iter().enumerate() {
            let _ = focus.clone().tab_stop(index == selected);
        }
    }

    fn dialog_contents(&self) -> SettingsDialog {
        let busy = self.save.is_some() || self.work.is_some();
        SettingsDialog {
            active_tab: self.active_tab,
            keybinds_query: self.keybinds_query.clone(),
            general_focus: self.general_focus.clone(),
            keybinds_focus: self.keybinds_focus.clone(),
            keybinds_clear_focus: self.keybinds_clear_focus.clone(),
            keybinds_empty_clear_focus: self.keybinds_empty_clear_focus.clone(),
            account: self.account.section(),
            antigravity_sign_in_focus: self.antigravity_sign_in_focus.clone(),
            antigravity_action: self.antigravity_work.as_ref().map(|work| work.action),
            antigravity_connection: self.antigravity_connection,
            antigravity_status: self.antigravity_status.clone(),
            opencode_install_focus: self.opencode_install_focus.clone(),
            opencode_busy: self.opencode_work.is_some(),
            opencode_installed: self.opencode_installed,
            opencode_error: self.opencode_error.clone(),
            titles: self
                .title_controls
                .as_ref()
                .map(|controls| controls.fields.clone()),
            track_select: self.track_select.clone(),
            startup_select: self.startup_select.clone(),
            auto_hide_top_bar: self.auto_hide_top_bar,
            pdf_stats: self.pdf_stats,
            theme_preference: self.theme_preference,
            top_bar_focus: self.top_bar_focus.clone(),
            stats_focus: self.stats_focus.clone(),
            theme_focuses: self.theme_focuses.clone(),
            theme_thumb_slide: self.theme_thumb_slide,
            theme_hovered: self.theme_hovered,
            close_focus: self.close_focus.clone(),
            check_focus: self.check_focus.clone(),
            restart_focus: self.restart_focus.clone(),
            install_version: self.install_version.clone(),
            bloodtex: self.bloodtex.clone(),
            status: self.message.clone(),
            error: self.error.clone(),
            downloading: self.downloading,
            track_saving: self.save.is_some(),
            check_available: self.updater.is_some() && !busy,
            restart_visible: self.prepared.is_some(),
            restart_available: self.prepared.is_some() && !busy,
            storage_projects_dir: self.projects_dir.clone(),
            storage_is_custom: self.storage_is_custom,
            storage_stats: self.storage_stats,
            storage_error: self.storage_error.clone(),
            storage_confirmation: self.storage_confirmation.clone(),
            storage_progress: self.storage_progress.clone(),
            storage_completed: self.storage_completed.clone(),
            storage_move_active: self.storage_move_task.is_some(),
            storage_pick_active: self.storage_pick_task.is_some(),
            storage_validate_active: self.storage_validate_task.is_some(),
            storage_copied: self.storage_copied,
            storage_copy_hovered: self.storage_copy_hovered,
            storage_reset_focus: self.storage_reset_focus.clone(),
            storage_open_focus: self.storage_open_focus.clone(),
            storage_move_focus: self.storage_move_focus.clone(),
            storage_copy_focus: self.storage_copy_focus.clone(),
            storage_choose_another_focus: self.storage_choose_another_focus.clone(),
            storage_confirm_cancel_focus: self.storage_confirm_cancel_focus.clone(),
            storage_confirm_move_focus: self.storage_confirm_move_focus.clone(),
            storage_move_cancel_focus: self.storage_move_cancel_focus.clone(),
            storage_error_dismiss_focus: self.storage_error_dismiss_focus.clone(),
            storage_completed_open_focus: self.storage_completed_open_focus.clone(),
            storage_completed_done_focus: self.storage_completed_done_focus.clone(),
        }
    }

    pub(super) fn dialog_open(&self) -> bool {
        self.dialog_is_open
    }

    pub(super) fn prepare_exit(&self) {
        self.account.cancel_setup();
        if let Some(cancel) = &self.opencode_work {
            cancel.store(true, Ordering::Relaxed);
        }
        if let Some(work) = &self.antigravity_work {
            work.cancel.store(true, Ordering::Relaxed);
        }
        if let Some(cancel) = &self.antigravity_refresh {
            cancel.store(true, Ordering::Relaxed);
        }
        if let Some(work) = &self.work {
            work.cancel.store(true, Ordering::Relaxed);
        }
        if let Some(cancel) = &self.storage_move_cancel {
            cancel.store(true, Ordering::Relaxed);
        }
    }

    pub(super) fn ready_to_exit(&self) -> bool {
        self.work.is_none()
            && self.save.is_none()
            && !self.account.local_work_pending()
            && self.antigravity_work.is_none()
            && self.antigravity_refresh.is_none()
            && self.opencode_work.is_none()
            && self.storage_move_task.is_none()
            && self.storage_open_task.is_none()
    }
}

fn settings_section(label: &'static str, card: Div, palette: Palette) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(7.))
        .child(
            div()
                .px(px(2.))
                .text_size(px(11.))
                .line_height(px(16.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(palette.muted))
                .child(label),
        )
        .child(card)
}

fn settings_divider(palette: Palette) -> Div {
    div().h(px(1.)).bg(rgb(palette.border))
}

pub(super) fn settings_row() -> Div {
    div().px(px(16.)).py(px(12.))
}

pub(super) fn settings_line() -> Div {
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap_x(px(16.))
        .gap_y(px(8.))
}

pub(super) fn settings_controls() -> Div {
    div()
        .flex_none()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_end()
        .gap(px(8.))
        .max_w_full()
        .ml_auto()
}

pub(super) fn settings_details(
    title: impl Into<SharedString>,
    subtitle: impl Into<SharedString>,
    provider: Option<Provider>,
    pill: Option<Div>,
    palette: Palette,
) -> Div {
    div()
        .flex_1()
        .min_w(px(154.))
        .max_w_full()
        .flex()
        .items_center()
        .gap(px(9.))
        .when_some(provider, |details, provider| {
            details.child(
                div()
                    .flex_none()
                    .size(px(28.))
                    .rounded_md()
                    .bg(rgb(palette.hover))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(provider_logo(provider, 18., palette)),
            )
        })
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_x(px(6.))
                        .child(
                            div()
                                .text_size(px(13.))
                                .line_height(px(18.))
                                .font_weight(FontWeight::MEDIUM)
                                .child(title.into()),
                        )
                        .children(pill),
                )
                .child(
                    div()
                        .text_size(px(12.))
                        .line_height(px(16.))
                        .text_color(rgb(palette.muted))
                        .when(provider.is_some(), |subtitle| subtitle.truncate())
                        .child(subtitle.into()),
                ),
        )
}

fn keycap_chip(label: &str, fill: u32, palette: Palette) -> Div {
    div()
        .flex_none()
        .rounded(px(5.))
        .border_1()
        .border_color(rgb(palette.input_border))
        .bg(rgb(fill))
        .px(px(6.))
        .py(px(2.))
        .font_family(monospace_font())
        .text_size(px(11.5))
        .line_height(px(15.))
        .text_color(rgb(palette.text))
        .child(label.to_owned())
}

/// Right-aligned cluster of keycap chips for an entry's bindings:
/// `+` between keys of a chord, `/` between alternate bindings.
fn keycap_cluster(chords: &[Vec<String>], fill: u32, palette: Palette) -> gpui::AnyElement {
    let mut items: Vec<gpui::AnyElement> = Vec::new();
    for (chord_index, chord) in chords.iter().enumerate() {
        if chord_index > 0 {
            items.push(
                div()
                    .flex_none()
                    .text_size(px(11.5))
                    .text_color(rgb(palette.muted))
                    .child("/")
                    .into_any_element(),
            );
        }
        for (key_index, key) in chord.iter().enumerate() {
            if key_index > 0 {
                items.push(
                    div()
                        .flex_none()
                        .text_size(px(11.5))
                        .text_color(rgb(palette.muted))
                        .child("+")
                        .into_any_element(),
                );
            }
            items.push(keycap_chip(key, fill, palette).into_any_element());
        }
    }
    div()
        .flex_none()
        .flex()
        .items_center()
        .gap(px(4.))
        .ml_auto()
        .children(items)
        .into_any_element()
}

fn keybind_row(
    entry: &crate::keybinds_catalog::KeybindEntry,
    chip_fill: u32,
    palette: Palette,
) -> Div {
    let id = entry.id;
    settings_row()
        .debug_selector(move || format!("settings-keybind-{id}"))
        .child(
            settings_line()
                .child(settings_details(
                    entry.title,
                    entry.description,
                    None,
                    None,
                    palette,
                ))
                .child(keycap_cluster(&entry.chords, chip_fill, palette)),
        )
}

fn settings_pill(label: &'static str, text: u32, surface: gpui::Rgba) -> Div {
    div()
        .flex_none()
        .px(px(6.))
        .py(px(1.))
        .rounded_full()
        .text_size(px(11.))
        .line_height(px(14.))
        .text_color(rgb(text))
        .bg(surface)
        .child(label)
}

pub(super) fn settings_connection_pill(
    label: &'static str,
    connected: bool,
    palette: Palette,
) -> Div {
    let (text, surface) = if connected {
        (palette.success, palette.success_surface)
    } else {
        (palette.muted, palette.selection)
    };
    settings_pill(label, text, rgb(surface))
}

pub(super) fn settings_feedback(palette: Palette) -> Div {
    div()
        .mt(px(8.))
        .flex()
        .flex_col()
        .gap(px(8.))
        .text_size(px(12.))
        .line_height(px(16.))
        .text_color(rgb(palette.muted))
}

pub(super) fn settings_progress(percent: u8, palette: Palette) -> Div {
    let percent = percent.min(100);
    div()
        .flex()
        .gap(px(8.))
        .items_center()
        .child(
            div()
                .flex_1()
                .h(px(6.))
                .rounded_full()
                .bg(rgb(palette.input_border))
                .child(
                    div()
                        .h_full()
                        .w(gpui::relative(f32::from(percent) / 100.))
                        .rounded_full()
                        .bg(rgb(palette.focus)),
                ),
        )
        .child(format!("{percent}%"))
}

fn update_button(id: &'static str, palette: Palette, app: &gpui::App) -> Button {
    accent_button(id, INSTALL_UPDATE, palette, app)
}

pub(super) fn accent_button(
    id: &'static str,
    label: &'static str,
    palette: Palette,
    app: &gpui::App,
) -> Button {
    let accent = rgb(palette.accent);
    let hover = rgb(palette.accent_hover);
    let foreground = rgb(0xffffff);
    settings_button(id, palette)
        .label(label)
        .custom(
            ButtonCustomVariant::new(app)
                .color(accent.into())
                .foreground(foreground.into())
                .hover(hover.into())
                .active(hover.into()),
        )
        .bg(accent)
        .border_color(accent)
        .text_color(foreground)
        .font_weight(FontWeight::SEMIBOLD)
}

pub(super) fn settings_button(id: &'static str, palette: Palette) -> Button {
    Button::new(id)
        .debug_selector(move || id.into())
        .outline()
        .small()
        .h(px(30.))
        .px(px(10.))
        .bg(rgb(palette.surface))
        .border_color(rgb(palette.input_border).blend(rgb(palette.form_border).opacity(0.55)))
        .cursor_pointer()
}

/// A Keybinds filter-clear button whose context owns Enter/Space ahead
/// of the dialog layer's `Confirm` action so activating it clears the
/// query and returns focus to the filter input instead of closing Settings.
fn keybinds_clear_button(
    id: &'static str,
    focus: &FocusHandle,
    library: WeakEntity<Library>,
    palette: Palette,
) -> Button {
    let click_library = library.clone();
    let action_library = library;
    settings_button(id, palette)
        .key_context("RefractSettingsKeybindsClear")
        .track_focus(focus)
        .on_click(move |_, window, app| {
            let _ = click_library.update(app, |library, cx| {
                library.clear_keybinds_filter(window, cx);
            });
        })
        .on_action(move |_: &ClearKeybindsFilter, window, cx| {
            cx.stop_propagation();
            let _ = action_library.update(cx, |library, cx| {
                library.clear_keybinds_filter(window, cx);
            });
        })
}

pub(super) fn settings_select<D: SelectDelegate + 'static>(
    id: &'static str,
    label: &'static str,
    state: &Entity<SelectState<D>>,
    palette: Palette,
    width: Pixels,
    disabled: bool,
) -> impl IntoElement {
    div()
        .debug_selector(move || id.into())
        .w(width)
        .max_w_full()
        .h(px(32.))
        .flex_none()
        .ml_auto()
        .child(
            Select::new(state)
                .when(!disabled, |select| select.cursor_pointer())
                .accessibility_label(label)
                .w_full()
                .h(px(32.))
                .pl(px(10.))
                .pr(px(3.))
                .text_size(px(12.))
                .text_color(rgb(palette.text))
                .bg(rgb(palette.surface))
                .border_color(rgb(palette.form_border))
                .disabled(disabled),
        )
}

fn reveal_scroll(
    reveal: Option<&ScrollEdge>,
    target: ScrollEdge,
    scroll: &ScrollHandle,
) -> Option<ScrollHandle> {
    (reveal == Some(&target)).then(|| scroll.clone())
}

pub(super) fn reveal_control(control: impl IntoElement, scroll: Option<ScrollHandle>) -> Div {
    div()
        .flex_none()
        .max_w_full()
        .child(control)
        .when_some(scroll, |row, scroll| {
            row.on_children_prepainted(move |children, window, app| {
                let Some(bounds) = children.first() else {
                    return;
                };
                let viewport = scroll.bounds();
                let delta = if bounds.bottom() > viewport.bottom() {
                    viewport.bottom() - bounds.bottom()
                } else {
                    (viewport.top() - bounds.top()).max(px(0.))
                };
                let offset = scroll.offset();
                let y = (offset.y + delta).clamp(-scroll.max_offset().y, px(0.));
                if y != offset.y {
                    scroll.set_offset(point(offset.x, y));
                    window.defer(app, |window, _| window.refresh());
                }
            })
        })
}

impl Library {
    fn install_opencode(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.preparing_exit() || self.settings.opencode_work.is_some() {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.settings.opencode_work = Some(cancel.clone());
        self.settings.opencode_error = None;
        let operation = cx.background_spawn(async move { install_opencode_cli(&cancel) });
        cx.spawn_in(window, async move |library, cx| {
            let result = operation.await;
            let _ = library.update_in(cx, |library, window, cx| {
                library.finish_opencode_install(result, window, cx);
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn finish_opencode_install(
        &mut self,
        result: std::io::Result<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.settings.opencode_work = None;
        match result {
            Ok(()) => {
                // Installing replaces the button with a static status,
                // so a keyboard user focused on it would lose focus
                // entirely; hand focus to the next control instead.
                let install_focused = self.settings.opencode_install_focus.is_focused(window);
                self.settings.opencode_installed = true;
                self.refresh_open_tabs_provider_models(Provider::OpenCode, window, cx);
                if install_focused
                    && self.settings.dialog_is_open
                    && self.settings.active_tab == SettingsTab::General
                {
                    let target = self
                        .settings
                        .title_controls
                        .as_ref()
                        .map(|controls| controls.focus().clone())
                        .or_else(|| Some(self.settings.track_select.read(cx).focus_handle(cx)));
                    if let Some(target) = target {
                        window.focus(&target, cx);
                    }
                }
            }
            Err(error) => {
                self.settings.opencode_error = Some(format!("Could not install OpenCode. {error}"));
            }
        }
        self.resume_navigation(window, cx);
        cx.notify();
    }

    pub(super) fn finish_antigravity_connection(
        &mut self,
        signed_in: bool,
        status: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.settings.antigravity_connection = AntigravityConnection::from_sign_in(signed_in);
        self.settings.antigravity_status = status;
        if !self.preparing_exit() {
            self.refresh_open_tabs_provider_models(Provider::Antigravity, window, cx);
        }
    }

    fn refresh_antigravity_connection(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.preparing_exit() {
            return;
        }
        if self.settings.antigravity_work.is_some() || self.settings.antigravity_refresh.is_some() {
            self.settings.antigravity_refresh_pending = true;
            return;
        }

        self.settings.antigravity_refresh_pending = false;
        let cwd = self.settings.profile.dir().to_owned();
        let cancel = Arc::new(AtomicBool::new(false));
        self.settings.antigravity_refresh = Some(cancel.clone());
        let job_cancel = cancel.clone();
        let probe = cx.background_executor().spawn(async move {
            let connection = match discover_antigravity_cli() {
                Ok(cli) => cli
                    .is_signed_in(&cwd, &job_cancel)
                    .map(AntigravityConnection::from_sign_in),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    Ok(AntigravityConnection::NotInstalled)
                }
                Err(error) => Err(ProviderError::other(error.to_string())),
            };
            match connection {
                Ok(connection) => (connection, None),
                Err(error) => (
                    AntigravityConnection::Unknown,
                    Some(error.message().to_owned()),
                ),
            }
        });
        cx.spawn_in(window, async move |library, cx| {
            let (connection, status) = probe.await;
            let _ = library.update_in(cx, |library, window, cx| {
                library.settings.antigravity_refresh = None;
                if !cancel.load(Ordering::Relaxed)
                    && (library.settings.antigravity_connection != connection
                        || library.settings.antigravity_status != status)
                {
                    library.settings.antigravity_connection = connection;
                    library.settings.antigravity_status = status;
                    cx.notify();
                }
                if library.settings.antigravity_refresh_pending {
                    library.refresh_antigravity_connection(window, cx);
                }
                library.resume_navigation(window, cx);
            });
        })
        .detach();
    }

    fn update_antigravity_connection(
        &mut self,
        action: AntigravityAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.preparing_exit() || self.settings.antigravity_work.is_some() {
            return;
        }
        if let Some(cancel) = &self.settings.antigravity_refresh {
            cancel.store(true, Ordering::Relaxed);
        }
        let cli = match discover_antigravity_cli() {
            Ok(cli) => Some(cli),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.settings.antigravity_connection = AntigravityConnection::NotInstalled;
                if action == AntigravityAction::SignOut {
                    self.settings.antigravity_status = None;
                    cx.notify();
                    return;
                }
                None
            }
            Err(error) => {
                self.settings.antigravity_status = Some(error.to_string());
                cx.notify();
                return;
            }
        };
        let previous = self.settings.antigravity_connection;
        let cwd = self.settings.profile.dir().to_owned();
        let cancel = Arc::new(AtomicBool::new(false));
        let job_cancel = cancel.clone();
        self.invalidate_warm_process();
        self.invalidate_open_tabs_warm_processes(window, cx);
        self.settings.antigravity_work = Some(AntigravityWork { action, cancel });
        self.settings.antigravity_status = match action {
            AntigravityAction::SignIn if cli.is_none() => {
                Some("Downloading Antigravity CLI...".into())
            }
            AntigravityAction::SignIn => Some("Complete Google sign-in in your browser.".into()),
            AntigravityAction::SignOut => Some("Signing out of Antigravity...".into()),
        };
        let (progress, updates) = async_channel::bounded(8);
        let operation = cx.background_executor().spawn(async move {
            let installed = cli.is_none();
            let cli = match cli {
                Some(cli) => cli,
                None => match install_antigravity_cli(&job_cancel, |message| {
                    let _ = progress.send_blocking(message);
                }) {
                    Ok(cli) => cli,
                    Err(error) => {
                        return Err((
                            AntigravityConnection::NotInstalled,
                            ProviderError::other(format!(
                                "Could not install Antigravity CLI. {error}"
                            )),
                            false,
                        ));
                    }
                },
            };
            if action == AntigravityAction::SignIn {
                let _ = progress.send_blocking("Complete Google sign-in in your browser.".into());
            }
            drop(progress);
            let action_result = match action {
                AntigravityAction::SignIn => cli.sign_in_with_google(&cwd, &job_cancel),
                AntigravityAction::SignOut => cli.sign_out(&cwd, &job_cancel),
            };
            let fallback = if previous == AntigravityConnection::NotInstalled {
                AntigravityConnection::SignedOut
            } else {
                previous
            };
            action_result.map_err(|error| (fallback, error, installed))?;
            cli.is_signed_in(&cwd, &job_cancel)
                .map_err(|error| (AntigravityConnection::Unknown, error, installed))
        });
        cx.spawn_in(window, async move |library, cx| {
            while let Ok(status) = updates.recv().await {
                let _ = library.update_in(cx, |library, _, cx| {
                    library.settings.antigravity_status = Some(status);
                    cx.notify();
                });
            }
            let result = operation.await;
            let _ = library.update_in(cx, |library, window, cx| {
                library.settings.antigravity_work = None;
                match result {
                    Ok(signed_in) => {
                        let status = (signed_in && action == AntigravityAction::SignOut)
                            .then(|| "The Antigravity CLI still reports a connection.".into());
                        library.finish_antigravity_connection(signed_in, status, window, cx);
                    }
                    Err((connection, error, installed)) => {
                        library.settings.antigravity_connection = connection;
                        library.settings.antigravity_status = Some(error.message().to_owned());
                        if installed && !library.preparing_exit() {
                            library.refresh_open_tabs_provider_models(
                                Provider::Antigravity,
                                window,
                                cx,
                            );
                        }
                    }
                }
                if library.settings.antigravity_refresh_pending {
                    library.refresh_antigravity_connection(window, cx);
                }
                library.resume_navigation(window, cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn settings_button(&self, palette: Palette, cx: &Context<Self>) -> impl IntoElement {
        div()
            .id("settings")
            .test_support()
            .role(gpui::Role::Button)
            .aria_label("Settings")
            .debug_selector(|| "settings".into())
            .track_focus(&self.settings.open_focus)
            .size(px(36.))
            .rounded_md()
            .flex()
            .items_center()
            .justify_center()
            .text_color(rgb(palette.text))
            .cursor_pointer()
            .hover(move |style| style.bg(rgb(palette.selection)))
            .focus_visible(move |style| style.bg(rgb(palette.selection)))
            .tooltip(|window, cx| Tooltip::new("Settings").build(window, cx))
            .child(
                svg()
                    .path("refract/settings.svg")
                    .size(px(20.))
                    .text_color(rgb(palette.muted)),
            )
            .on_click(cx.listener(|library, _, window, cx| library.open_settings(window, cx)))
            .on_key_down(cx.listener(|library, event: &KeyDownEvent, window, cx| {
                if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                    library.open_settings(window, cx);
                }
            }))
    }

    fn reset_settings_scroll(&self) {
        if let Some(scroll) = &self.settings.scroll_handle {
            scroll.set_offset(point(px(0.), px(0.)));
        }
    }

    fn switch_settings_tab(
        &mut self,
        tab: SettingsTab,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.settings.active_tab = tab;
        if tab != SettingsTab::General {
            // The appearance row unmounts with no hover-leave event,
            // so a stale hovered segment would otherwise stay tinted
            // when the General tab comes back.
            self.settings.theme_hovered = None;
        }
        self.reset_settings_scroll();
        cx.notify();
    }

    fn clear_keybinds_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings
            .keybinds_query
            .update(cx, |state, cx| state.set_value("", window, cx));
        self.reset_settings_scroll();
        // Both clear controls unmount once the query is empty (the
        // empty-state button is replaced by the list); leave focus
        // in the filter input the user was working in.
        let focus = self.settings.keybinds_query.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
        cx.notify();
    }

    fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.selection.is_some() || window.has_active_dialog(cx) {
            return;
        }
        self.dismiss_project_menu(cx);
        self.settings.pdf_stats = self.pdf_stats(cx);
        self.settings.auto_hide_top_bar = self.auto_hide_top_bar(cx);
        self.settings.restore_tabs_on_startup = self.restore_tabs_on_startup(cx);
        let selected = self.settings.restore_tabs_on_startup;
        self.settings.startup_select.update(cx, |state, cx| {
            state.set_selected_value(&selected, window, cx);
        });
        self.settings.theme_preference = crate::palette::theme_preference(cx);
        self.settings.theme_thumb_slide = None;
        self.settings.theme_hovered = None;
        self.settings.sync_theme_tab_stop();
        self.refresh_account_settings(window, cx);
        self.refresh_antigravity_connection(window, cx);
        self.settings.opencode_installed = discover_opencode_cli().is_ok();
        self.settings.title_controls = Some(title_model::Controls::open(
            self.settings.profile.dir().to_path_buf(),
            #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
            self.settings.account.service(),
            window,
            cx,
        ));
        self.settings.projects_dir = self.projects_dir.clone();
        self.settings.profile = self.profile.clone();
        self.settings.storage_is_custom = self.profile.projects_dir_is_custom();
        if self.settings.storage_move_task.is_none() {
            self.discard_storage_confirmation();
            self.settings.storage_completed = None;
            self.settings.storage_error = None;
            self.settings.storage_progress = None;
        }
        self.settings.storage_copied = false;
        self.settings.storage_copy_hovered = false;
        self.load_storage_stats(window, cx);
        self.show_settings_dialog(window, cx, |_| {});
    }

    fn load_storage_stats(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings.storage_stats_generation =
            self.settings.storage_stats_generation.wrapping_add(1);
        let generation = self.settings.storage_stats_generation;
        let dir = self.projects_dir.clone();
        let load = cx
            .background_executor()
            .spawn(async move { projects_dir_stats(&dir) });
        self.settings.storage_stats_task = Some(cx.spawn_in(window, async move |library, cx| {
            let result = load.await;
            let _ = library.update_in(cx, |library, _, cx| {
                if library.settings.storage_stats_generation != generation {
                    return;
                }
                library.settings.storage_stats_task = None;
                match result {
                    Ok(stats) => library.settings.storage_stats = Some(stats),
                    Err(error) => {
                        library.settings.storage_stats = None;
                        library.settings.storage_error =
                            Some(format!("Couldn’t read the projects directory. {error}"));
                    }
                }
                cx.notify();
            });
        }));
    }

    fn storage_move_active(&self) -> bool {
        self.settings.storage_move_task.is_some()
    }

    fn storage_busy(&self) -> bool {
        self.storage_move_active()
            || self.settings.storage_pick_task.is_some()
            || self.settings.storage_validate_task.is_some()
    }

    pub(super) fn has_active_assistant_turn(&self, cx: &gpui::App) -> bool {
        self.selection
            .as_ref()
            .is_some_and(|selection| selection.conversation.read(cx).has_active_turn())
    }

    pub(super) fn prepare_projects_dir_move(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.flush_chat_draft(cx);
        // Queue every dirty editor explicitly: programmatic edits may
        // not have emitted the Change event that normally queues a
        // save, and the transfer must not start from a stale tree.
        let dirty_files: Vec<_> = self
            .selection
            .as_ref()
            .map(|selection| {
                selection
                    .tabs
                    .iter()
                    .filter(|tab| {
                        tab.editor
                            .as_ref()
                            .and_then(|editor| editor.as_ref().ok())
                            .is_some_and(|document| !document.matches_saved(cx))
                    })
                    .map(|tab| tab.path.clone())
                    .collect()
            })
            .unwrap_or_default();
        for file in dirty_files {
            self.queue_save(&file, false, window, cx);
        }
        self.flush_pending_saves(window, cx);
        self.interrupt_build_for_write();
        self.build_task = None;
        self.preview_dirty = false;
        self.preview_dispatch = None;
        for preview in &self.preview_build_tasks {
            preview.cancel();
        }
        // Drop the snapshot debounce (not any running snapshot): a
        // pending snapshot re-derives from the live directory after
        // the switch instead of stalling the move for its interval.
        // A snapshot already running reads the old tree concurrently
        // with the copy, and cleanup preserves anything it writes.
        self.snapshot_timer = None;
        // Drop any warm assistant session rooted in the old tree: on
        // Windows its process holds a handle on the project folder
        // that would block cleanup, and a checked-out session is
        // discarded on check-in instead of being reused there.
        self.invalidate_warm_process();
        self.thumbnails.cancel();
        if let Some(selection) = &mut self.selection {
            selection.file_thumbnails.tree_changed();
        }
    }

    pub(super) fn projects_dir_idle(&self, cx: &gpui::App) -> bool {
        self.save_task.is_none()
            && self.save_queue.is_empty()
            && self.save_debounce_timer.is_none()
            && self.entry_write_task.is_none()
            && self.snapshot_task.is_none()
            && self.build_task.is_none()
            && self.preview_dispatch.is_none()
            && self.preview_build_tasks.is_empty()
            && self.selection.as_ref().is_none_or(|selection| {
                !selection.conversation.read(cx).has_active_turn()
                    && selection.tabs.iter().all(|tab| {
                        tab.editor
                            .as_ref()
                            .and_then(|editor| editor.as_ref().ok())
                            .is_none_or(|document| document.matches_saved(cx))
                    })
            })
    }

    /// Returns an error when the save queue has completely settled yet
    /// an open editor still has unsaved changes (for example, after a
    /// disk conflict or failed write) so the move aborts instead of
    /// waiting indefinitely.
    pub(super) fn projects_dir_save_failed(&self, cx: &gpui::App) -> Option<String> {
        if self.save_task.is_some()
            || !self.save_queue.is_empty()
            || self.save_debounce_timer.is_some()
        {
            return None;
        }
        let selection = self.selection.as_ref()?;
        for tab in &selection.tabs {
            if let Some(Ok(document)) = &tab.editor
                && !document.matches_saved(cx)
            {
                return Some(match &document.save_error {
                    Some(error) => {
                        format!("Couldn’t save {} before moving: {error}", tab.path.as_str())
                    }
                    None => format!(
                        "Couldn’t save {} before moving. Save or discard unsaved changes and try again.",
                        tab.path.as_str()
                    ),
                });
            }
        }
        None
    }

    /// Re-point this view at a verified new projects directory. The
    /// profile never moves: configuration dotfiles stay in
    /// `profile.dir()` regardless of where projects now live.
    pub(super) fn apply_projects_dir_move(
        &mut self,
        new_dir: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.projects_dir = new_dir.to_path_buf();
        self.settings.projects_dir = new_dir.to_path_buf();
        // Any warm session still rooted in the old tree is discarded
        // (never shut down: that would retire the pool for the whole
        // session; the next turn spawns fresh against the new tree).
        self.invalidate_warm_process();
        self.thumbnails.cancel();
        if let Some(selection) = &mut self.selection {
            selection.project_directory = new_dir.join(&selection.project.id);
            selection.file_thumbnails.tree_changed();
            selection.build.invalidate(cx);
            let conversation = selection.conversation.clone();
            conversation.update(cx, |_, cx| cx.notify());
        }
        self.outline
            .update(cx, |outline, _| outline.reload_height());
        if self.projects.is_some() {
            let dir = new_dir.to_path_buf();
            let load = cx
                .background_executor()
                .spawn(async move { refract_native::list_projects(&dir) });
            self.project_library_task = Some(cx.spawn_in(window, async move |library, cx| {
                let result = load.await;
                let _ = library.update_in(cx, |library, window, cx| {
                    library.project_library_task = None;
                    library.set_projects(result, window, cx);
                    library.refresh_project_thumbnails(window, cx);
                    cx.notify();
                });
            }));
        }
        cx.notify();
    }

    fn open_projects_dir_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.storage_busy() || self.settings.storage_open_task.is_some() {
            return;
        }
        self.settings.storage_error = None;
        let dir = self.projects_dir.clone();
        // Creating the folder and launching the file manager can stall
        // on a slow or disconnected custom drive; keep both off the
        // UI thread and surface failures in the card.
        let operation = cx
            .background_executor()
            .spawn(async move { fs::create_dir_all(&dir).and_then(|()| open_directory(&dir)) });
        self.settings.storage_open_task = Some(cx.spawn_in(window, async move |library, cx| {
            let result = operation.await;
            let _ = library.update_in(cx, |library, _, cx| {
                library.settings.storage_open_task = None;
                library.settings.storage_error = result
                    .err()
                    .map(|error| format!("Couldn’t open the projects folder. {error}"));
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn mark_storage_path_copied(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(
            self.projects_dir.display().to_string(),
        ));
        self.settings.storage_copied = true;
        let executor = cx.background_executor().clone();
        self.settings.storage_copy_task = Some(cx.spawn_in(window, async move |library, cx| {
            executor.timer(Duration::from_millis(1500)).await;
            let _ = library.update_in(cx, |library, _, cx| {
                library.settings.storage_copied = false;
                library.settings.storage_copy_task = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn reset_projects_dir_to_default(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.preparing_exit() || self.storage_busy() {
            return;
        }
        let default = self.profile.default_projects_dir();
        self.handle_picked_projects_dir(default, window, cx);
    }

    fn storage_display_file(&self, relative: &Path) -> String {
        let mut components = relative.components();
        if let Some(first) = components.next() {
            let id = first.as_os_str().to_string_lossy();
            let name = self
                .projects
                .as_ref()
                .and_then(|projects| projects.as_ref().ok())
                .and_then(|projects| projects.iter().find(|project| project.id == id))
                .map(|project| project.name.clone())
                .or_else(|| {
                    self.open_projects
                        .get(id.as_ref())
                        .map(|project| project.name.clone())
                });
            if let Some(name) = name {
                let rest: PathBuf = components.collect();
                return if rest.as_os_str().is_empty() {
                    name
                } else {
                    format!("{name}/{}", rest.display())
                };
            }
        }
        relative.display().to_string()
    }

    fn choose_projects_dir(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.preparing_exit() || self.storage_busy() {
            return;
        }
        self.settings.storage_error = None;
        let pick = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Select new projects folder".into()),
        });
        self.settings.storage_pick_task = Some(cx.spawn_in(window, async move |library, cx| {
            let picked = match pick.await {
                Ok(Ok(Some(mut paths))) if !paths.is_empty() => Some(paths.remove(0)),
                _ => None,
            };
            let _ = library.update_in(cx, |library, window, cx| {
                library.settings.storage_pick_task = None;
                if let Some(destination) = picked {
                    library.handle_picked_projects_dir(destination, window, cx);
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// Validate a picked destination and stage the confirmation panel.
    /// Also the entry point the native picker continuation uses, so
    /// tests can drive the exact production validation path.
    pub(super) fn handle_picked_projects_dir(
        &mut self,
        destination: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.storage_move_active() {
            return;
        }
        self.discard_storage_confirmation();
        let source = self.projects_dir.clone();
        let validate = cx
            .background_executor()
            .spawn(async move { validate_destination(&source, &destination) });
        self.settings.storage_validate_task =
            Some(cx.spawn_in(window, async move |library, cx| {
                let result = validate.await;
                let _ = library.update_in(cx, |library, window, cx| {
                    library.settings.storage_validate_task = None;
                    library.discard_storage_confirmation();
                    match result {
                        Ok(manifest) => {
                            library.settings.storage_stats = Some(manifest.stats);
                            library.settings.storage_confirmation = Some(StorageConfirmation {
                                destination: manifest.destination,
                                stats: manifest.stats,
                            });
                            library.settings.storage_error = None;
                            let focus = library.settings.storage_confirm_move_focus.clone();
                            window.focus(&focus, cx);
                        }
                        Err(error) => {
                            library.settings.storage_error = Some(error.to_string());
                        }
                    }
                    cx.notify();
                });
            }));
        cx.notify();
    }

    /// Drop the staged confirmation. Destination validation is
    /// side-effect-free, so discarding never strands an empty folder.
    fn discard_storage_confirmation(&mut self) {
        self.settings.storage_confirmation = None;
    }

    fn cancel_projects_dir_confirmation(&mut self, cx: &mut Context<Self>) {
        self.discard_storage_confirmation();
        cx.notify();
    }

    fn choose_another_projects_dir(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.discard_storage_confirmation();
        self.choose_projects_dir(window, cx);
    }

    fn cancel_projects_dir_move(&self) {
        if let Some(cancel) = &self.settings.storage_move_cancel {
            cancel.store(true, Ordering::Relaxed);
        }
    }

    fn confirm_projects_dir_move(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.preparing_exit() || self.storage_move_active() {
            return;
        }
        let has_active_turn = self.has_active_assistant_turn(cx)
            || self
                .tab
                .as_ref()
                .and_then(|tab| tab.tabs_entity().upgrade())
                .is_some_and(|tabs| tabs.read(cx).has_active_project_turn(cx));
        if has_active_turn {
            self.settings.storage_error = Some(
                "Finish or stop the active assistant response before moving the projects directory."
                    .into(),
            );
            cx.notify();
            return;
        }
        let Some(confirmation) = self.settings.storage_confirmation.take() else {
            return;
        };
        let destination = confirmation.destination;
        let cancel = Arc::new(AtomicBool::new(false));
        self.settings.storage_move_cancel = Some(cancel.clone());
        self.settings.storage_error = None;
        self.settings.storage_completed = None;
        self.settings.storage_progress = Some(StorageProgress {
            phase: MovePhase::Preparing,
            percent: 0,
            display_file: None,
            files_done: 0,
            files_total: confirmation.stats.file_count,
            bytes_done: 0,
            bytes_total: confirmation.stats.total_bytes,
        });
        if self.tab.is_none() {
            self.prepare_projects_dir_move(window, cx);
        }

        let source = self.projects_dir.clone();
        let profile = self.profile.clone();
        let tabs_entity = self.tab.as_ref().map(|tab| tab.tabs_entity());
        let executor = cx.background_executor().clone();
        let cancel_flag = cancel.clone();
        self.settings.storage_move_task = Some(cx.spawn_in(window, async move |library, cx| {
            // Prepare every open view once before polling idleness:
            // flush dirty editors, cancel builds and thumbnail scans,
            // and invalidate warm assistant sessions without repeating
            // that work on every 25ms tick.
            if let Some(tabs) = &tabs_entity
                && tabs
                    .update_in(cx, |tabs, window, cx| {
                        tabs.begin_projects_dir_move(window, cx)
                    })
                    .is_err()
            {
                return;
            }

            // Wait for queued saves, builds, and snapshots to settle.
            // The tab idle read happens outside the home Library update:
            // it reads the home entity, which GPUI refuses while that
            // entity is already mutably borrowed by `update_in`.
            while !cancel_flag.load(Ordering::Relaxed) {
                let home_state = library.update_in(cx, |library, _, cx| {
                    (
                        library.projects_dir_save_failed(cx),
                        library.projects_dir_idle(cx),
                    )
                });
                let Ok((home_save_error, home_idle)) = home_state else {
                    return;
                };
                let tabs_state = match &tabs_entity {
                    Some(tabs) => tabs
                        .update(cx, |tabs, cx| {
                            (
                                tabs.projects_dir_save_failed(cx),
                                tabs.projects_dir_views_idle(cx),
                            )
                        })
                        .unwrap_or((None, true)),
                    None => (None, true),
                };
                if let Some(error) = home_save_error.or(tabs_state.0) {
                    let _ = library.update_in(cx, |library, window, cx| {
                        library.finish_projects_dir_move_failed(error, window, cx);
                    });
                    return;
                }
                if home_idle && tabs_state.1 {
                    break;
                }
                executor.timer(Duration::from_millis(25)).await;
            }

            if cancel_flag.load(Ordering::Relaxed) {
                let _ = library.update_in(cx, |library, window, cx| {
                    library.finish_projects_dir_move_cancelled(window, cx);
                });
                return;
            }

            let (progress_sender, progress_receiver) = async_channel::bounded(16);
            let bg_cancel = cancel_flag.clone();
            let operation = executor.spawn(async move {
                refract_native::projects_dir_migration::move_projects_dir(
                    &source,
                    &destination,
                    &profile,
                    &bg_cancel,
                    &mut |progress| {
                        // Best-effort: dropping an intermediate update is
                        // fine (percent stays monotonic), and a blocking
                        // send would stall the transfer when the UI task
                        // cannot drain the channel promptly.
                        let _ = progress_sender.try_send(progress);
                    },
                )
            });
            while let Ok(mut progress) = progress_receiver.recv().await {
                // Coalesce bursts to the latest value before notifying,
                // so a fast transfer cannot queue a notify per chunk.
                while let Ok(latest) = progress_receiver.try_recv() {
                    progress = latest;
                }
                let _ = library.update_in(cx, |library, _, cx| {
                    let display_file = progress
                        .current_file
                        .as_ref()
                        .map(|file| library.storage_display_file(file));
                    library.settings.storage_progress = Some(StorageProgress {
                        phase: progress.phase,
                        percent: progress.percent,
                        display_file,
                        files_done: progress.files_done,
                        files_total: progress.files_total,
                        bytes_done: progress.bytes_done,
                        bytes_total: progress.bytes_total,
                    });
                    cx.notify();
                });
            }
            let result = operation.await;
            let _ = library.update_in(cx, |library, window, cx| {
                library.settings.storage_move_task = None;
                library.settings.storage_move_cancel = None;
                library.settings.storage_progress = None;
                match result {
                    Ok(outcome) => {
                        let new_dir = outcome.destination.clone();
                        library.settings.storage_completed = Some(StorageCompleted {
                            destination: outcome.destination,
                            stats: outcome.stats,
                            cleanup_warning: outcome.cleanup_warning,
                        });
                        library.settings.storage_is_custom =
                            library.profile.projects_dir_is_custom();
                        library.settings.storage_stats = Some(outcome.stats);
                        library.apply_projects_dir_move(&new_dir, window, cx);
                        if let Some(tab) = &library.tab {
                            tab.defer(window, cx, move |tabs, window, cx| {
                                tabs.finish_projects_dir_move(&new_dir, window, cx)
                            });
                        }
                    }
                    Err(MoveError::Cancelled) => {
                        library.finish_projects_dir_move_cancelled(window, cx);
                    }
                    Err(MoveError::Io(error)) => {
                        library.settings.storage_error =
                            Some(format!("Couldn’t move the projects directory. {error}"));
                        library.abort_projects_dir_move_on_tabs(window, cx);
                    }
                }
                library.resume_navigation(window, cx);
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn finish_projects_dir_move_failed(
        &mut self,
        error: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.settings.storage_move_task = None;
        self.settings.storage_move_cancel = None;
        self.settings.storage_progress = None;
        self.settings.storage_error = Some(error);
        self.abort_projects_dir_move_on_tabs(window, cx);
        self.resume_navigation(window, cx);
        cx.notify();
    }

    fn finish_projects_dir_move_cancelled(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.finish_projects_dir_move_failed(
            "Move cancelled. Your projects directory is unchanged.".into(),
            window,
            cx,
        );
    }

    fn abort_projects_dir_move_on_tabs(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(tab) = &self.tab {
            tab.defer(window, cx, |tabs, _, cx| tabs.abort_projects_dir_move(cx));
        }
    }

    fn dismiss_storage_error(&mut self, cx: &mut Context<Self>) {
        self.settings.storage_error = None;
        cx.notify();
    }

    fn dismiss_storage_completed(&mut self, cx: &mut Context<Self>) {
        self.settings.storage_completed = None;
        cx.notify();
    }

    fn show_settings_dialog(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        configure: impl Fn(&mut SettingsDialog) + Clone + 'static,
    ) {
        let owner = cx.weak_entity();
        self.settings.dialog_is_open = true;
        self.settings.active_tab = SettingsTab::General;
        self.settings
            .keybinds_query
            .update(cx, |state, cx| state.set_value("", window, cx));
        // While the Keybinds filter is focused and non-empty, Escape
        // clears it instead of closing the dialog (bound dialog
        // actions dispatch before element key handlers, so intercept).
        let escape_owner = owner.clone();
        let settings_window_id = window.window_handle().window_id();
        self.settings.keybinds_escape_keys =
            Some(cx.intercept_keystrokes(move |event, window, app| {
                if window.window_handle().window_id() != settings_window_id {
                    return;
                }
                let _ = escape_owner.update(app, |library, cx| {
                    if !library.settings.dialog_is_open || event.keystroke.key != "escape" {
                        return;
                    }
                    let modifiers = &event.keystroke.modifiers;
                    if modifiers.control || modifiers.platform || modifiers.alt || modifiers.shift {
                        return;
                    }
                    // While a projects-directory move is transferring,
                    // swallow Escape in place: closing (and the
                    // close-then-reopen safety net in settings_closed)
                    // would flash the dialog and reset its scroll.
                    if library.settings.storage_move_task.is_some() {
                        window.prevent_default();
                        cx.stop_propagation();
                        return;
                    }
                    if library.settings.active_tab != SettingsTab::Keybinds {
                        return;
                    }
                    let query = library.settings.keybinds_query.clone();
                    let focused = query.read(cx).focus_handle(cx).contains_focused(window, cx);
                    let non_empty = !query.read(cx).value().is_empty();
                    if focused && non_empty {
                        library.clear_keybinds_filter(window, cx);
                        window.prevent_default();
                        cx.stop_propagation();
                    }
                });
            }));
        let account_focus = self.settings.account.focus_handle(cx);
        let scroll_handle = ScrollHandle::new();
        self.settings.scroll_handle = Some(scroll_handle.clone());
        let scroll = Rc::new(SettingsScroll {
            handle: scroll_handle,
            viewport: Cell::new(None),
            focused_edge: Cell::new(None),
            account_focus: account_focus.clone(),
        });
        window.open_dialog(cx, move |dialog, window, app| {
            let close = owner.clone();
            let viewport = window.viewport_size();
            let width = (viewport.width - px(48.)).max(px(0.)).min(px(560.));
            let palette = Palette::for_theme(app);
            let scroll = scroll.clone();
            let body_owner = owner.clone();
            let configure = configure.clone();
            dialog
                .w(width)
                .centered()
                .entrance(DialogEntrance::Fade)
                .p_0()
                .rounded(px(12.))
                .bg(rgb(palette.surface))
                .border_color(rgb(palette.input_border))
                .close_button(false)
                .on_ok(|_, _, _| false)
                .content(move |content, window, app| {
                    // Build the dialog projection from the live settings on
                    // every render; there is no stored copy to resync.
                    let mut dialog = body_owner
                        .upgrade()
                        .expect("the settings dialog owner is alive")
                        .read(app)
                        .settings
                        .dialog_contents();
                    configure(&mut dialog);
                    content.gap_0().child(scroll.contents(
                        &dialog,
                        body_owner.clone(),
                        width,
                        palette,
                        window,
                        app,
                    ))
                })
                .on_close(move |_, window, app| {
                    let _ = close.update(app, |library, cx| library.settings_closed(window, cx));
                })
        });
        window.focus(&account_focus, cx);
        if let Some(tab) = &self.tab {
            tab.defer(window, cx, |_, _, cx| cx.notify());
        }
    }

    pub(super) fn settings_closed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings.storage_move_task.is_some() {
            // A transfer owns the dialog until it finishes or is
            // cancelled from the progress panel; keep Settings open.
            self.settings.dialog_is_open = true;
            self.show_settings_dialog(window, cx, |_| {});
            return;
        }
        self.settings.dialog_is_open = false;
        self.discard_storage_confirmation();
        self.settings.storage_validate_task = None;
        self.settings.theme_hovered = None;
        self.settings.theme_thumb_slide = None;
        self.settings.active_tab = SettingsTab::General;
        self.settings.keybinds_escape_keys = None;
        self.settings.scroll_handle = None;
        self.settings
            .keybinds_query
            .update(cx, |state, cx| state.set_value("", window, cx));
        self.settings.title_controls = None;
        window.focus(&self.settings.open_focus, cx);
        if let Some(tab) = &self.tab {
            tab.defer(window, cx, |tabs, window, cx| {
                tabs.restore_saved_tabs(window, cx);
                cx.notify();
            });
        }
        cx.notify();
    }

    fn change_update_track(&mut self, track: UpdateTrack, window: &Window, cx: &mut Context<Self>) {
        if self.preparing_exit() || track == self.settings.track || self.settings.save.is_some() {
            return;
        }
        let profile = self.settings.profile.clone();
        let operation = cx
            .background_executor()
            .spawn(async move { track.save(profile.dir()) });
        self.settings.error = None;
        self.settings.save = Some(cx.spawn_in(window, async move |library, cx| {
            let result = operation.await;
            let _ = library.update_in(cx, |library, window, cx| {
                library.settings.save = None;
                match result {
                    Ok(()) => {
                        library.settings.track = track;
                        library.settings.prepared = None;
                        library.settings.update_toast = None;
                        library.settings.work = None;
                        library.check_updates(window, cx);
                    }
                    Err(error) => {
                        library.settings.error =
                            Some(format!("Couldn’t save update track. {error}"))
                    }
                }
                let selected = library.settings.track;
                library.settings.track_select.update(cx, |state, cx| {
                    state.set_selected_value(&selected, window, cx);
                });
                library.resume_navigation(window, cx);
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn change_theme_preference(
        &mut self,
        preference: ThemePreference,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.preparing_exit() || preference == crate::palette::theme_preference(cx) {
            return;
        }
        let previous = self.settings.theme_preference;
        self.settings.theme_preference = preference;
        self.settings.sync_theme_tab_stop();
        let now = cx.background_executor().now();
        self.settings.theme_thumb_slide = if cx.reduce_motion() {
            None
        } else {
            // Reverse mid-slide from the thumb's current interpolated
            // position rather than the previous segment endpoint.
            let from = self
                .settings
                .theme_thumb_slide
                .map_or(previous.index() as f32, |slide| slide.offset_at(now, false));
            Some(ThemeThumbSlide {
                from,
                to: preference.index(),
                started_at: now,
            })
        };
        let system_mode = gpui_component::ThemeMode::from(window.appearance());
        crate::palette::set_theme_preference(cx, Some(window), preference, system_mode);
        // The theme switch swapped the highlight theme; restore the
        // editor focus tint for the new mode.
        let editor_focused = self
            .active_editor()
            .is_some_and(|input| input.read(cx).focus_handle(cx).is_focused(window));
        crate::source_theme::set_editor_focus(editor_focused, cx);
        let path = self.settings.profile.theme_preference_file();
        self.persistence.enqueue(
            cx,
            path.clone(),
            "Couldn’t save theme preference.",
            move || preference.save(&path),
            |_, _| {},
            // Best effort, like the other UI preferences: never block exit.
            |_, _, message| eprintln!("{message}"),
        );
        cx.notify();
    }

    fn change_restore_tabs_on_startup(
        &mut self,
        restore: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.preparing_exit() || restore == self.settings.restore_tabs_on_startup {
            let selected = self.settings.restore_tabs_on_startup;
            self.settings.startup_select.update(cx, |state, cx| {
                state.set_selected_value(&selected, window, cx);
            });
            return;
        }
        self.settings.restore_tabs_on_startup = restore;
        self.set_restore_tabs_on_startup(window, cx, restore);
        cx.notify();
    }

    pub(super) fn start_update_checks(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.settings.updater.is_none() {
            return;
        }
        self.check_updates(window, cx);
        let executor = cx.background_executor().clone();
        cx.spawn_in(window, async move |library, cx| {
            loop {
                executor.timer(CHECK_INTERVAL).await;
                if library
                    .update_in(cx, |library, window, cx| library.check_updates(window, cx))
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    fn check_updates(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.preparing_exit() || self.settings.work.is_some() || self.settings.save.is_some() {
            return;
        }
        let Some(updater) = self.settings.updater.clone() else {
            return;
        };
        self.settings.message = "Checking GitHub releases…".into();
        self.settings.downloading = None;
        let track = self.settings.track;
        // Keep the installer available to the toast during periodic checks.
        let prepared = self
            .settings
            .prepared
            .as_ref()
            .map(|update| update.candidate().clone());
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let (progress, updates) = async_channel::bounded(102);
        let operation = cx.background_executor().spawn(async move {
            let Some(candidate) = updater.check(track, &worker_cancel)? else {
                return Ok(UpdateCheck::Current);
            };
            if prepared.as_ref() == Some(&candidate) {
                return Ok(UpdateCheck::Unchanged(candidate.version().to_string()));
            }
            let name = candidate.version().to_string();
            let size = candidate.size() as f64;
            let size = if size >= 1024. * 1024. {
                format!("{:.1} MiB", size / (1024. * 1024.))
            } else {
                format!("{:.1} KiB", size / 1024.)
            };
            let _ = progress.try_send((Some(format!("Downloading {name} ({size})…")), 0));
            updater
                .download(candidate, &worker_cancel, |percent| {
                    let _ = progress.try_send((None, percent));
                })
                .map(UpdateCheck::Ready)
        });
        self.settings.work = Some(UpdateWork {
            cancel,
            _task: cx.spawn_in(window, async move |library, cx| {
                while let Ok((label, percent)) = updates.recv().await {
                    let _ = library.update_in(cx, |library, _, cx| {
                        if let Some(label) = label {
                            // A different candidate supersedes the old installer even
                            // if its download subsequently fails.
                            library.settings.prepared = None;
                            library.settings.update_toast = None;
                            library.settings.message = label;
                        }
                        library.settings.downloading = Some(percent);
                        cx.notify();
                    });
                }
                let result = operation.await;
                let _ = library.update_in(cx, |library, window, cx| {
                    let settings = &mut library.settings;
                    settings.work = None;
                    settings.downloading = None;
                    settings.finish_update_check(result);
                    library.resume_navigation(window, cx);
                    cx.notify();
                });
            }),
        });
        cx.notify();
    }

    pub(super) fn update_toast(home: &Entity<Self>, app: &gpui::App) -> Option<Div> {
        let version = home.read(app).settings.update_toast.as_ref()?;
        let palette = Palette::for_theme(app);
        let restart = home.downgrade();
        let dismiss = home.downgrade();
        Some(
            div()
                .absolute()
                .top(px(16.))
                .right(px(16.))
                .occlude()
                .flex()
                .items_center()
                .gap(px(10.))
                .p(px(10.))
                .rounded(px(6.))
                .border_1()
                .border_color(rgb(palette.input_border))
                .bg(rgb(palette.surface))
                .shadow_md()
                .text_size(px(13.))
                .text_color(rgb(palette.text))
                .child(format!("Refract {version} is ready"))
                .child(
                    update_button("toast-restart-update", palette, app).on_click(
                        move |_, window, app| {
                            let _ = restart
                                .update(app, |library, cx| library.restart_for_update(window, cx));
                        },
                    ),
                )
                .child(
                    Button::new("dismiss-update")
                        .debug_selector(|| "dismiss-update".into())
                        .ghost()
                        .cursor_pointer()
                        .size(px(22.))
                        .px(px(0.))
                        .accessibility_label("Dismiss update notification")
                        .child(
                            svg()
                                .path("refract/close.svg")
                                .size(px(12.))
                                .text_color(rgb(palette.sidebar_muted)),
                        )
                        .on_click(move |_, _, app| {
                            let _ = dismiss.update(app, |library, cx| {
                                library.settings.update_toast = None;
                                cx.notify();
                            });
                        }),
                ),
        )
    }

    fn restart_for_update(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings.prepared.is_some() {
            if let Some(tab) = &self.tab {
                tab.defer(window, cx, |tabs, window, cx| {
                    tabs.request_exit(Navigation::RestartForUpdate, window, cx);
                });
            } else {
                self.request_navigation(Navigation::RestartForUpdate, window, cx);
            }
        }
    }

    pub(super) fn launch_prepared_update(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(installer) = self.settings.prepared.take() else {
            self.abort_tabbed_exit(window, cx);
            return;
        };
        self.settings.update_toast = None;
        match installer.launch() {
            Ok(()) => window.remove_window(),
            Err(error) => {
                self.abort_tabbed_exit(window, cx);
                self.settings.message =
                    format!("Update did not finish: {error}. Check for updates to retry.");
                cx.notify();
            }
        }
    }
}

#[cfg(all(
    feature = "ui-tests",
    any(test, target_os = "macos", target_os = "windows")
))]
#[derive(Clone, Copy, Debug)]
#[allow(dead_code)] // Variants serve different capture platforms.
pub(super) enum SettingsFixture {
    Connected,
    Unavailable,
    Downloading(u8),
    Ready,
    StorageDefault,
    StorageCustom,
    StorageConfirmation,
    StorageProgress,
    StorageCompleted,
    StorageError,
    BloodTex(&'static str),
}

#[cfg(all(
    feature = "ui-tests",
    any(test, target_os = "macos", target_os = "windows")
))]
impl Library {
    pub(super) fn open_settings_fixture(
        &mut self,
        fixture: SettingsFixture,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let connected = !matches!(fixture, SettingsFixture::Unavailable);
        let titles = title_model::Fields::fixture(connected, cx);
        self.show_settings_dialog(window, cx, move |dialog| {
            dialog.account.set_fixture_runtime(connected, connected);
            dialog.antigravity_connection = if connected {
                AntigravityConnection::SignedIn
            } else {
                AntigravityConnection::NotInstalled
            };
            dialog.antigravity_status = None;
            dialog.opencode_installed = connected;
            dialog.titles = Some(titles.clone());
            dialog.check_available =
                matches!(fixture, SettingsFixture::Connected | SettingsFixture::Ready);
            let fixture_stats = ProjectsDirStats {
                project_count: 3,
                file_count: 42,
                total_bytes: 12_400_000,
            };
            let moved_dir = dialog
                .storage_projects_dir
                .with_file_name("papers-moved");
            match fixture {
                SettingsFixture::StorageDefault => {
                    dialog.storage_is_custom = false;
                    dialog.storage_stats = Some(fixture_stats);
                }
                SettingsFixture::StorageCustom => {
                    dialog.storage_projects_dir = moved_dir;
                    dialog.storage_is_custom = true;
                    dialog.storage_stats = Some(fixture_stats);
                }
                SettingsFixture::StorageConfirmation => {
                    dialog.storage_stats = Some(fixture_stats);
                    dialog.storage_confirmation = Some(StorageConfirmation {
                        destination: moved_dir,
                        stats: fixture_stats,
                    });
                }
                SettingsFixture::StorageProgress => {
                    dialog.storage_stats = Some(fixture_stats);
                    dialog.storage_move_active = true;
                    dialog.storage_progress = Some(StorageProgress {
                        phase: MovePhase::Moving,
                        percent: 46,
                        display_file: Some(
                            "Conference paper - autumn notes/sections/figures.tex".into(),
                        ),
                        files_done: 19,
                        files_total: 42,
                        bytes_done: 5_700_000,
                        bytes_total: 12_400_000,
                    });
                }
                SettingsFixture::StorageCompleted => {
                    dialog.storage_projects_dir = moved_dir.clone();
                    dialog.storage_is_custom = true;
                    dialog.storage_stats = Some(fixture_stats);
                    dialog.storage_completed = Some(StorageCompleted {
                        destination: moved_dir,
                        stats: fixture_stats,
                        cleanup_warning: None,
                    });
                }
                SettingsFixture::BloodTex(state) => {
                    use self::bloodtex::BloodTexStatus;
                    dialog.bloodtex.version = refract_native::updates::bloodtex::BUNDLED_VERSION.into();
                    dialog.bloodtex.status = match state {
                        "idle" => BloodTexStatus::Idle,
                        "checking" => BloodTexStatus::Checking,
                        "downloading" => BloodTexStatus::Downloading(56),
                        "ready" => BloodTexStatus::Ready("0.0.11".into()),
                        "installing" => BloodTexStatus::Installing,
                        "current" => BloodTexStatus::Current,
                        "installed" => {
                            dialog.bloodtex.version = "0.0.11".into();
                            BloodTexStatus::Installed
                        }
                        "error" => BloodTexStatus::Error("Couldn't check for a BloodTex update. GitHub timed out.".into()),
                        "unsupported" => {
                            dialog.bloodtex.version.clear();
                            BloodTexStatus::Unsupported
                        }
                        _ => unreachable!("unknown BloodTex fixture"),
                    };
                }
                SettingsFixture::StorageError => {
                    dialog.storage_stats = Some(fixture_stats);
                    dialog.storage_error = Some(
                        "The destination already contains a project folder and moving would overwrite it."
                            .into(),
                    );
                }
                _ => {}
            }
            dialog.status = match fixture {
                SettingsFixture::Connected => "Up to date · Checked automatically every 10 min",
                SettingsFixture::Unavailable => DISABLED,
                SettingsFixture::Downloading(percent) => {
                    dialog.downloading = Some(percent);
                    "Downloading the update…"
                }
                SettingsFixture::Ready => {
                    dialog.restart_visible = true;
                    dialog.restart_available = true;
                    "An update is ready to install."
                }
                SettingsFixture::StorageDefault
                | SettingsFixture::StorageCustom
                | SettingsFixture::StorageConfirmation
                | SettingsFixture::StorageProgress
                | SettingsFixture::StorageCompleted
                | SettingsFixture::StorageError
                | SettingsFixture::BloodTex(_) => {
                    "Up to date · Checked automatically every 10 min"
                }
            }
            .into();
        });
    }

    /// Focus the update-check button so the dialog scrolls it into view
    /// for offscreen captures at sizes where Updates starts below the
    /// fold (now that Appearance sits above it).
    #[allow(dead_code)] // Used by the macOS capture harness.
    pub(super) fn focus_settings_check(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.settings.check_focus, cx);
    }

    #[cfg(all(not(test), any(windows, target_os = "macos")))]
    pub(super) fn focus_settings_bloodtex(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings.bloodtex.focus(window, cx);
    }

    #[cfg(all(not(test), any(windows, target_os = "macos")))]
    pub(super) fn scroll_settings_to_bloodtex(&mut self, cx: &mut Context<Self>) {
        if let Some(scroll) = &self.settings.scroll_handle {
            scroll.set_offset(point(px(0.), -scroll.max_offset().y));
            cx.notify();
        }
    }

    /// Focus the storage move button so captures scroll STORAGE into view.
    pub(super) fn focus_settings_storage(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.settings.storage_move_focus, cx);
    }
}

#[cfg(all(test, feature = "ui-tests"))]
mod tests;
