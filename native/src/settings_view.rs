#[path = "settings_title_model.rs"]
pub(crate) mod title_model;

use super::{Library, Navigation, Palette, monospace_font};
use crate::account_settings_view::{AccountControls, AccountProfile, AccountSection};
use crate::conversation_view::models::provider_logo;
use crate::keybinds_catalog::{catalog as keybind_catalog, filter_catalog};
use gpui::{
    BoxShadow, Context, Div, Entity, FocusHandle, Focusable, FontWeight, KeyDownEvent, Pixels,
    ScrollHandle, SharedString, Size, Subscription, Task, TestSupportExt as _, WeakEntity, Window,
    actions, div, point, prelude::*, px, rgb, svg,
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
    provider_error::ProviderError,
    theme_preference::{THEME_PREFERENCES, ThemePreference},
};
use std::{
    cell::Cell,
    io,
    path::Path,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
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
    theme_preference: ThemePreference,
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
    prepared: Option<PreparedUpdate>,
    pub(super) update_toast: Option<String>,
    work: Option<UpdateWork>,
    save: Option<Task<()>>,
    dialog_is_open: bool,
}

/// Transient render projection of [`SettingsView`], built fresh from live
/// state for each dialog render. It is never stored or synced.
struct SettingsDialog {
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
    theme_preference: ThemePreference,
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
    Startup,
    Track,
    Updates,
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
        projects_dir: &Path,
        account_profile: Option<AccountProfile>,
        window: &mut Window,
        cx: &mut Context<Library>,
    ) -> Self {
        let profile = Profile::from_projects_dir(projects_dir);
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
        let account = AccountControls::new(profile.dir(), account_profile, window, cx);
        let message = if updater.is_some() {
            "Checked automatically every 10 min"
        } else {
            DISABLED
        };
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
            // Synced from the authoritative app-global preference on open,
            // like the startup-tabs record above.
            theme_preference: crate::palette::theme_preference(cx),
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
            prepared: None,
            update_toast: None,
            work: None,
            save: None,
            dialog_is_open: false,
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
            theme_preference: self.theme_preference,
            theme_focuses: self.theme_focuses.clone(),
            theme_thumb_slide: self.theme_thumb_slide,
            theme_hovered: self.theme_hovered,
            close_focus: self.close_focus.clone(),
            check_focus: self.check_focus.clone(),
            restart_focus: self.restart_focus.clone(),
            install_version: self.install_version.clone(),
            status: self.message.clone(),
            error: self.error.clone(),
            downloading: self.downloading,
            track_saving: self.save.is_some(),
            check_available: self.updater.is_some() && !busy,
            restart_visible: self.prepared.is_some(),
            restart_available: self.prepared.is_some() && !busy,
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
    }

    pub(super) fn ready_to_exit(&self) -> bool {
        self.work.is_none()
            && self.save.is_none()
            && !self.account.local_work_pending()
            && self.antigravity_work.is_none()
            && self.antigravity_refresh.is_none()
            && self.opencode_work.is_none()
    }
}

impl SettingsDialog {
    fn tab_switcher(&self, library: WeakEntity<Library>, palette: Palette) -> impl IntoElement {
        let container_bg = palette.card;
        let key_library = library.clone();
        let action_library = library.clone();
        let general_focus = self.general_focus.clone();
        let keybinds_focus = self.keybinds_focus.clone();
        let action_general_focus = self.general_focus.clone();
        let action_keybinds_focus = self.keybinds_focus.clone();
        div()
            .id("settings-tabs")
            .debug_selector(|| "settings-tabs".into())
            .key_context("RefractSettingsTabs")
            .role(gpui::Role::TabList)
            .aria_label("Settings pages")
            .flex()
            .items_center()
            .gap(px(2.))
            .p(px(3.))
            .rounded(px(8.))
            .border_1()
            .border_color(rgb(palette.border))
            .bg(rgb(container_bg))
            // Enter/Space arrive as the ActivateSettingsTab action
            // (bound in this context in init), which dispatches ahead
            // of the dialog layer's Confirm action. Arrows have no
            // competing binding and are handled in capture here.
            .on_action(move |_: &ActivateSettingsTab, window, cx| {
                let focused_tab = if action_general_focus.is_focused(window) {
                    Some(SettingsTab::General)
                } else if action_keybinds_focus.is_focused(window) {
                    Some(SettingsTab::Keybinds)
                } else {
                    None
                };
                if let Some(tab) = focused_tab {
                    cx.stop_propagation();
                    let _ = action_library.update(cx, |library, cx| {
                        library.switch_settings_tab(tab, window, cx);
                    });
                }
            })
            .capture_key_down(move |event: &KeyDownEvent, window, cx| {
                let modifiers = &event.keystroke.modifiers;
                if modifiers.control || modifiers.platform || modifiers.alt || modifiers.shift {
                    return;
                }
                let focused_tab = if general_focus.is_focused(window) {
                    Some(SettingsTab::General)
                } else if keybinds_focus.is_focused(window) {
                    Some(SettingsTab::Keybinds)
                } else {
                    None
                };
                let Some(focused_tab) = focused_tab else {
                    return;
                };
                let (target, target_focus) = match event.keystroke.key.as_str() {
                    "left" | "right" => match focused_tab {
                        SettingsTab::General => {
                            (SettingsTab::Keybinds, Some(keybinds_focus.clone()))
                        }
                        SettingsTab::Keybinds => {
                            (SettingsTab::General, Some(general_focus.clone()))
                        }
                    },
                    _ => return,
                };
                cx.stop_propagation();
                window.prevent_default();
                let _ = key_library.update(cx, |library, cx| {
                    library.switch_settings_tab(target, window, cx);
                });
                if let Some(focus) = &target_focus {
                    window.focus(focus, cx);
                }
            })
            .child(self.tab_button(
                SettingsTab::General,
                "General",
                "settings-tab-general",
                &self.general_focus,
                library.clone(),
                palette,
            ))
            .child(self.tab_button(
                SettingsTab::Keybinds,
                "Keybinds",
                "settings-tab-keybinds",
                &self.keybinds_focus,
                library,
                palette,
            ))
    }

    fn tab_button(
        &self,
        tab: SettingsTab,
        label: &'static str,
        selector: &'static str,
        focus: &FocusHandle,
        library: WeakEntity<Library>,
        palette: Palette,
    ) -> impl IntoElement {
        let active = self.active_tab == tab;
        let click_library = library.clone();
        let border_color: gpui::Hsla = if active {
            rgb(palette.input_border).into()
        } else {
            gpui::transparent_black()
        };
        div()
            .id(selector)
            .debug_selector(move || selector.into())
            .role(gpui::Role::Tab)
            .aria_label(label)
            .aria_selected(active)
            .track_focus(focus)
            // Without this a focused-but-inactive tab is invisible:
            // the active styling shows selection, not keyboard focus.
            .focus_visible(move |style| style.border_color(rgb(palette.focus)))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .px(px(10.))
            .py(px(3.))
            .rounded(px(6.))
            .border_1()
            .border_color(border_color)
            .bg(gpui::transparent_black())
            .when(active, |button| {
                button
                    .bg(rgb(palette.selection))
                    .text_color(rgb(palette.text))
                    .font_weight(FontWeight::SEMIBOLD)
            })
            .when(!active, |button| {
                button
                    .text_color(rgb(palette.sidebar_muted))
                    .hover(|style| style.text_color(rgb(palette.text)))
            })
            .text_size(px(12.5))
            .line_height(px(17.))
            .cursor_pointer()
            .child(label)
            .on_click(move |_, window, app| {
                let _ = click_library.update(app, |library, cx| {
                    library.switch_settings_tab(tab, window, cx);
                });
            })
    }

    fn header(&self, library: WeakEntity<Library>, palette: Palette) -> impl IntoElement {
        let switcher_library = library.clone();
        let close = move |window: &mut Window, app: &mut gpui::App| {
            let _ = library.update(app, |library, cx| {
                window.close_dialog(cx);
                library.settings_closed(window, cx);
            });
        };
        let keyboard_close = close.clone();
        div()
            .id("settings-header")
            .test_support()
            .debug_selector(|| "settings-header".into())
            .flex_none()
            .h(HEADER_HEIGHT)
            .flex()
            .items_center()
            .justify_between()
            .px(DIALOG_PADDING)
            .border_b_1()
            .border_color(rgb(palette.border))
            .child(DialogTitle::new().child(crate::dialog_title("Settings")))
            .child(
                div()
                    .flex_1()
                    .flex()
                    .justify_center()
                    .child(self.tab_switcher(switcher_library, palette)),
            )
            .child(
                div()
                    .id("close-settings")
                    .debug_selector(|| "close-settings".into())
                    .role(gpui::Role::Button)
                    .aria_label("Close settings")
                    .track_focus(&self.close_focus)
                    .size(px(30.))
                    .rounded_md()
                    .border_1()
                    .border_color(gpui::transparent_black())
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(21.))
                    .line_height(px(24.))
                    .text_color(rgb(palette.muted))
                    .cursor_pointer()
                    .hover(move |style| style.bg(rgb(palette.hover)).text_color(rgb(palette.text)))
                    .focus_visible(move |style| style.border_color(rgb(palette.focus)))
                    .child("×")
                    .on_click(move |_, window, app| close(window, app))
                    .on_key_down(move |event: &KeyDownEvent, window, app| {
                        if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                            app.stop_propagation();
                            keyboard_close(window, app);
                        }
                    }),
            )
    }

    fn contents(
        &self,
        library: WeakEntity<Library>,
        palette: Palette,
        app: &gpui::App,
        width: Pixels,
        reveal: Option<ScrollEdge>,
        scroll: &ScrollHandle,
    ) -> impl IntoElement {
        let card_color = palette.card;
        let card = || {
            div()
                .rounded(px(10.))
                .border_1()
                .border_color(rgb(palette.border))
                .bg(rgb(card_color))
        };
        let reveal = reveal.as_ref();
        let account_reveal = match reveal {
            Some(ScrollEdge::AccountAction(focus)) => Some((focus, scroll)),
            _ => None,
        };
        if self.active_tab == SettingsTab::Keybinds {
            return self
                .keybinds_contents(
                    library,
                    palette,
                    app,
                    reveal_scroll(reveal, ScrollEdge::KeybindsEmptyClear, scroll),
                )
                .into_any_element();
        }
        div()
            .flex()
            .flex_col()
            .gap(px(20.))
            .child(settings_section(
                "APPEARANCE",
                card()
                    .debug_selector(|| "settings-appearance".into())
                    .child(self.appearance_row(
                        library.clone(),
                        palette,
                        app,
                        reveal_scroll(reveal, ScrollEdge::Appearance, scroll),
                    )),
                palette,
            ))
            .child(settings_section(
                "STARTUP",
                card().debug_selector(|| "settings-startup".into()).child(
                    self.startup_row(palette, reveal_scroll(reveal, ScrollEdge::Startup, scroll)),
                ),
                palette,
            ))
            .child(settings_section(
                "AI PROVIDERS",
                card()
                    .child(reveal_control(
                        self.account
                            .contents(library.clone(), palette, account_reveal),
                        reveal_scroll(reveal, ScrollEdge::AccountSelector, scroll),
                    ))
                    .child(settings_divider(palette))
                    .child(self.antigravity_row(
                        library.clone(),
                        palette,
                        reveal_scroll(reveal, ScrollEdge::Antigravity, scroll),
                    ))
                    .child(settings_divider(palette))
                    .child(self.opencode_row(
                        library.clone(),
                        palette,
                        reveal_scroll(reveal, ScrollEdge::OpenCode, scroll),
                    )),
                palette,
            ))
            .when_some(self.titles.clone(), |body, fields| {
                body.child(settings_section(
                    "ASSISTANT",
                    card().child(reveal_control(
                        fields.contents(library.clone(), palette, width),
                        reveal_scroll(reveal, ScrollEdge::TitleModel, scroll),
                    )),
                    palette,
                ))
            })
            .child(settings_section(
                "UPDATES",
                card()
                    .debug_selector(|| "settings-updates".into())
                    .child(
                        settings_row().child(
                            settings_line()
                                .child(settings_details(
                                    "Update track",
                                    "Pre-release gets early builds; Stable gets tested releases.",
                                    None,
                                    None,
                                    palette,
                                ))
                                .child(
                                    reveal_control(
                                        settings_select(
                                            "settings-update-track",
                                            "Update track",
                                            &self.track_select,
                                            palette,
                                            px(150.),
                                            self.track_saving,
                                        ),
                                        reveal_scroll(reveal, ScrollEdge::Track, scroll),
                                    )
                                    .ml_auto(),
                                ),
                        ),
                    )
                    .child(settings_divider(palette))
                    .child(self.update_version_row(
                        library,
                        palette,
                        app,
                        reveal_scroll(reveal, ScrollEdge::Updates, scroll),
                    )),
                palette,
            ))
            .into_any_element()
    }

    fn keybinds_contents(
        &self,
        library: WeakEntity<Library>,
        palette: Palette,
        app: &gpui::App,
        scroll: Option<ScrollHandle>,
    ) -> impl IntoElement {
        let dark = Theme::global(app).mode.is_dark();
        let card_color = palette.card;
        let chip_fill: u32 = if dark { 0x18181b } else { 0xf4f4f5 };
        let query = self.keybinds_query.read(app).value().to_string();
        let sections = filter_catalog(&keybind_catalog(cfg!(target_os = "macos")), &query);
        if sections.is_empty() {
            div()
                .id("settings-keybinds-empty")
                .debug_selector(|| "settings-keybinds-empty".into())
                .rounded(px(10.))
                .border_1()
                .border_color(rgb(palette.border))
                .bg(rgb(card_color))
                .flex()
                .flex_col()
                .items_center()
                .gap(px(10.))
                .py(px(28.))
                .px(px(16.))
                .child(
                    div()
                        .text_size(px(12.5))
                        .text_color(rgb(palette.muted))
                        .child(format!("No keybinds matching \"{}\"", query.trim())),
                )
                .child(reveal_control(
                    keybinds_clear_button(
                        "settings-keybinds-clear-filter",
                        &self.keybinds_empty_clear_focus,
                        library,
                        palette,
                    )
                    .label("Clear filter"),
                    scroll,
                ))
                .into_any_element()
        } else {
            div()
                .flex()
                .flex_col()
                .gap(px(20.))
                .children(sections.iter().map(|section| {
                    let mut card = div()
                        .rounded(px(10.))
                        .border_1()
                        .border_color(rgb(palette.border))
                        .bg(rgb(card_color));
                    for (index, entry) in section.entries.iter().enumerate() {
                        if index > 0 {
                            card = card.child(settings_divider(palette));
                        }
                        card = card.child(keybind_row(entry, chip_fill, palette));
                    }
                    settings_section(section.name, card, palette)
                }))
                .into_any_element()
        }
    }

    /// The Keybinds filter bar, rendered pinned above the scroll
    /// area by `SettingsScroll::contents` so it stays reachable
    /// while the shortcut list scrolls.
    fn keybinds_filter_bar(
        &self,
        library: WeakEntity<Library>,
        palette: Palette,
        app: &gpui::App,
    ) -> impl IntoElement {
        let dark = Theme::global(app).mode.is_dark();
        let query = self.keybinds_query.read(app).value().to_string();
        div()
            .id("settings-keybinds-filter")
            .debug_selector(|| "settings-keybinds-filter".into())
            .flex()
            .items_center()
            .gap(px(8.))
            .h(px(34.))
            .rounded(px(8.))
            .border_1()
            .border_color(rgb(palette.input_border))
            .bg(rgb(if dark {
                palette.canvas
            } else {
                palette.surface
            }))
            .px(px(10.))
            .child(
                svg()
                    .path("refract/search.svg")
                    .size(px(14.))
                    .flex_none()
                    .text_color(rgb(palette.muted)),
            )
            .child(
                div().flex_1().min_w_0().h_full().child(
                    Input::new(&self.keybinds_query)
                        .aria_label("Filter keybinds")
                        .appearance(false)
                        .h_full()
                        .px(px(0.))
                        .text_size(px(13.)),
                ),
            )
            .when(!query.is_empty(), |bar| {
                bar.child(
                    keybinds_clear_button(
                        "settings-keybinds-clear",
                        &self.keybinds_clear_focus,
                        library,
                        palette,
                    )
                    .accessibility_label("Clear filter")
                    .flex_none()
                    .w(px(22.))
                    .h(px(22.))
                    .px(px(0.))
                    .text_color(rgb(palette.muted))
                    .child(svg().path("refract/close.svg").size(px(12.))),
                )
            })
    }

    fn antigravity_row(
        &self,
        library: WeakEntity<Library>,
        palette: Palette,
        scroll: Option<ScrollHandle>,
    ) -> impl IntoElement {
        use AntigravityConnection::{NotInstalled, SignedIn, SignedOut, Unknown};

        let connection = self.antigravity_connection;
        let (status, subtitle) = match connection {
            SignedIn => (Some("Connected"), "Connected via shared Antigravity CLI"),
            SignedOut => (Some("Not connected"), "Sign in with Google to connect"),
            NotInstalled => (
                Some("Not installed"),
                "Sign in to download and install the Antigravity CLI",
            ),
            Unknown => (None, "Connects through the installed Antigravity CLI"),
        };
        let action = self
            .antigravity_action
            .unwrap_or(if connection == SignedIn {
                AntigravityAction::SignOut
            } else {
                AntigravityAction::SignIn
            });
        let busy = self.antigravity_action.is_some();
        let (id, label) = match (action, busy) {
            (AntigravityAction::SignOut, true) => ("settings-antigravity-sign-out", "Signing out…"),
            (AntigravityAction::SignOut, false) => ("settings-antigravity-sign-out", "Sign out"),
            (AntigravityAction::SignIn, true) => ("settings-antigravity-sign-in", "Signing in…"),
            (AntigravityAction::SignIn, false) => {
                ("settings-antigravity-sign-in", "Sign in with Google")
            }
        };
        let button = settings_button(id, palette)
            .label(label)
            .track_focus(&self.antigravity_sign_in_focus)
            .disabled(busy)
            .when(busy, |button| button.opacity(0.55).cursor_default())
            .when(action == AntigravityAction::SignOut, |button| {
                button.tooltip("Signing out disconnects the shared Antigravity account")
            })
            .on_click(move |_, window, app| {
                let _ = library.update(app, |library, cx| {
                    library.update_antigravity_connection(action, window, cx);
                });
            });
        settings_row()
            .child(
                settings_line()
                    .child(settings_details(
                        "Antigravity",
                        subtitle,
                        Some(Provider::Antigravity),
                        status.map(|status| {
                            settings_connection_pill(status, connection == SignedIn, palette)
                        }),
                        palette,
                    ))
                    .child(reveal_control(button, scroll).ml_auto()),
            )
            .when_some(self.antigravity_status.clone(), |row, status| {
                row.child(
                    settings_feedback(palette).child(
                        div()
                            .debug_selector(|| "settings-antigravity-feedback".into())
                            .when(!busy, |message| message.text_color(rgb(palette.warning)))
                            .child(status),
                    ),
                )
            })
    }

    fn opencode_row(
        &self,
        library: WeakEntity<Library>,
        palette: Palette,
        scroll: Option<ScrollHandle>,
    ) -> impl IntoElement {
        let supported = opencode_install_supported();
        let (status, subtitle) = match (self.opencode_installed, supported) {
            (true, _) => ("Installed", "CLI detected on this device"),
            (false, true) => ("Not installed", "Install the OpenCode CLI to enable models"),
            (false, false) => (
                "Unavailable",
                "Automatic installation is unavailable on this platform.",
            ),
        };
        settings_row()
            .child(
                settings_line()
                    .child(settings_details(
                        "OpenCode",
                        subtitle,
                        Some(Provider::OpenCode),
                        Some(settings_connection_pill(
                            status,
                            self.opencode_installed,
                            palette,
                        )),
                        palette,
                    ))
                    .when(self.opencode_installed, |row| {
                        row.child(
                            div()
                                .flex_none()
                                .ml_auto()
                                .text_size(px(12.))
                                .text_color(rgb(palette.muted))
                                .child("Active"),
                        )
                    })
                    .when(supported && !self.opencode_installed, |row| {
                        let label = if self.opencode_busy {
                            "Installing…"
                        } else {
                            "Install"
                        };
                        row.child(
                            reveal_control(
                                settings_button("settings-opencode-install", palette)
                                    .label(label)
                                    .accessibility_label(if self.opencode_busy {
                                        "Installing OpenCode…"
                                    } else {
                                        "Install OpenCode"
                                    })
                                    .track_focus(&self.opencode_install_focus)
                                    .disabled(self.opencode_busy)
                                    .when(self.opencode_busy, |button| {
                                        button.cursor_default().opacity(0.55)
                                    })
                                    .on_click(move |_, window, app| {
                                        let _ = library.update(app, |library, cx| {
                                            library.install_opencode(window, cx);
                                        });
                                    }),
                                scroll,
                            )
                            .ml_auto(),
                        )
                    }),
            )
            .when_some(self.opencode_error.clone(), |row, error| {
                row.child(
                    settings_feedback(palette)
                        .child(div().text_color(rgb(palette.warning)).child(error)),
                )
            })
    }

    fn appearance_row(
        &self,
        library: WeakEntity<Library>,
        palette: Palette,
        app: &gpui::App,
        scroll: Option<ScrollHandle>,
    ) -> impl IntoElement {
        let preference = self.theme_preference;
        let subtitle = theme_subtitle(preference, Theme::global(app).mode.is_dark());
        let now = app.background_executor().now();
        let reduce_motion = app.reduce_motion();
        let thumb_offset = self
            .theme_thumb_slide
            .map_or(preference.index() as f32, |slide| {
                slide.offset_at(now, reduce_motion)
            });
        let segments: Vec<_> = THEME_PREFERENCES
            .iter()
            .enumerate()
            .map(|(index, segment)| {
                let segment = *segment;
                let selected = segment == preference;
                let focus = self.theme_focuses[index].clone();
                let color = if selected || self.theme_hovered == Some(segment) {
                    palette.text
                } else {
                    palette.muted
                };
                let click_library = library.clone();
                let key_library = library.clone();
                let hover_library = library.clone();
                let key_focuses = self.theme_focuses.clone();
                div()
                    .id(theme_segment_id(segment))
                    .debug_selector(move || theme_segment_id(segment).into())
                    .role(gpui::Role::RadioButton)
                    .aria_label(segment.label())
                    .aria_toggled(selected.into())
                    // The selected segment's handle is the roving tab
                    // stop (maintained on SettingsView); the element-level
                    // tab_stop would be overridden by the handle's flag.
                    .track_focus(&focus)
                    .flex_none()
                    .w(THEME_SEGMENT_WIDTH)
                    .h(THEME_SEGMENT_HEIGHT)
                    .rounded(px(5.))
                    .border_1()
                    .border_color(gpui::transparent_black())
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .text_color(rgb(color))
                    .focus_visible(move |style| style.border_color(rgb(palette.focus)))
                    .tooltip(move |window, cx| Tooltip::new(segment.label()).build(window, cx))
                    .child(
                        svg()
                            .path(theme_icon(segment))
                            .size(px(15.))
                            .text_color(rgb(color)),
                    )
                    .on_hover(move |hovered, _, app| {
                        let _ = hover_library.update(app, |library, cx| {
                            // Adjacent segments: a leave from the previous
                            // segment can arrive after the next segment's
                            // enter, so only clear when leaving the segment
                            // that is actually marked hovered.
                            let next = if *hovered {
                                Some(segment)
                            } else if library.settings.theme_hovered == Some(segment) {
                                None
                            } else {
                                library.settings.theme_hovered
                            };
                            if library.settings.theme_hovered != next {
                                library.settings.theme_hovered = next;
                                cx.notify();
                            }
                        });
                    })
                    .on_click(move |_, window, app| {
                        let _ = click_library.update(app, |library, cx| {
                            library.change_theme_preference(segment, window, cx);
                        });
                    })
                    .on_key_down(move |event: &KeyDownEvent, window, app| {
                        let modifiers = event.keystroke.modifiers;
                        if modifiers.control
                            || modifiers.alt
                            || modifiers.platform
                            || modifiers.shift
                        {
                            return;
                        }
                        // Enter/Space select through the track's
                        // ActivateThemeSegment action (see `init`):
                        // the dialog's Confirm action dispatches
                        // before this bubble-phase handler and would
                        // otherwise close Settings on Enter.
                        let target = match event.keystroke.key.as_str() {
                            "right" | "down" => Some(segment.shifted(true)),
                            "left" | "up" => Some(segment.shifted(false)),
                            "home" => Some(ThemePreference::Light),
                            "end" => Some(ThemePreference::System),
                            _ => None,
                        };
                        let Some(target) = target else {
                            return;
                        };
                        app.stop_propagation();
                        window.prevent_default();
                        window.focus(&key_focuses[target.index()], app);
                        let _ = key_library.update(app, |library, cx| {
                            library.change_theme_preference(target, window, cx);
                        });
                    })
            })
            .collect();
        // The thumb's drop shadow fades in with the light palette
        // (thumb fill 0xffffff) instead of snapping with the theme mode;
        // in dark mode the alpha is small enough to disappear.
        let thumb_shadow_alpha = ((palette.theme_thumb >> 16) & 0xff) as f32 / 255. * 0.22;
        let thumb = div()
            .debug_selector(|| "settings-theme-thumb".into())
            .absolute()
            .left(THEME_TRACK_PADDING + THEME_SEGMENT_WIDTH * thumb_offset)
            // Vertically centered in the track's content box, matching
            // where the segments themselves sit.
            .top(
                THEME_TRACK_PADDING
                    + (THEME_TRACK_HEIGHT
                        - THEME_SEGMENT_HEIGHT
                        - THEME_TRACK_PADDING * 2.
                        - px(2.))
                        / 2.,
            )
            .w(THEME_SEGMENT_WIDTH)
            .h(THEME_SEGMENT_HEIGHT)
            .rounded(px(5.))
            .bg(rgb(palette.theme_thumb))
            .border_1()
            .border_color(rgb(palette.theme_thumb_border))
            .shadow(vec![BoxShadow {
                color: gpui::Hsla::from(rgb(0x000000)).opacity(thumb_shadow_alpha),
                offset: point(px(0.), px(1.)),
                blur_radius: px(2.),
                spread_radius: px(0.),
                inset: false,
            }]);
        let theme_action_library = library.clone();
        let theme_action_focuses = self.theme_focuses.clone();
        settings_row().child(
            settings_line()
                .child(settings_details("Theme", subtitle, None, None, palette))
                .child(
                    reveal_control(
                        div()
                            .id("settings-theme")
                            .debug_selector(|| "settings-theme".into())
                            .key_context("RefractSettingsTheme")
                            .role(gpui::Role::RadioGroup)
                            .aria_label("Theme")
                            .on_action(move |_: &ActivateThemeSegment, window, cx| {
                                let Some(index) = theme_action_focuses
                                    .iter()
                                    .position(|focus| focus.is_focused(window))
                                else {
                                    return;
                                };
                                cx.stop_propagation();
                                let preference = THEME_PREFERENCES[index];
                                let _ = theme_action_library.update(cx, |library, cx| {
                                    library.change_theme_preference(preference, window, cx);
                                });
                            })
                            .relative()
                            .flex_none()
                            .h(THEME_TRACK_HEIGHT)
                            .px(THEME_TRACK_PADDING)
                            .py(THEME_TRACK_PADDING)
                            .rounded(px(8.))
                            .border_1()
                            .border_color(rgb(palette.input_border))
                            .bg(rgb(palette.theme_track))
                            .flex()
                            .items_center()
                            .child(thumb)
                            .children(segments),
                        scroll,
                    )
                    .ml_auto(),
                ),
        )
    }

    fn startup_row(&self, palette: Palette, scroll: Option<ScrollHandle>) -> impl IntoElement {
        settings_row().child(
            settings_line()
                .child(settings_details(
                    "On startup",
                    "Reopen the previous session, or start fresh with no tabs open.",
                    None,
                    None,
                    palette,
                ))
                .child(
                    reveal_control(
                        settings_select(
                            "settings-startup-behavior",
                            "On startup",
                            &self.startup_select,
                            palette,
                            px(180.),
                            false,
                        ),
                        scroll,
                    )
                    .ml_auto(),
                ),
        )
    }

    fn update_version_row(
        &self,
        library: WeakEntity<Library>,
        palette: Palette,
        app: &gpui::App,
        scroll: Option<ScrollHandle>,
    ) -> impl IntoElement {
        let status = if self.downloading.is_some() {
            Some("Downloading")
        } else {
            self.restart_visible.then_some("Update ready")
        };
        let version = settings_details(
            format!("Version {}", self.install_version),
            self.status.clone(),
            None,
            status.map(|label| {
                settings_pill(label, palette.focus, rgb(palette.focus).opacity(0.13))
                    .debug_selector(|| "settings-update-status".into())
            }),
            palette,
        )
        .debug_selector(|| "settings-installed-version".into());
        let check = library.clone();
        let check_button = settings_button("check-updates", palette)
            .label("Check for updates")
            .track_focus(&self.check_focus)
            .disabled(!self.check_available)
            .when(!self.check_available, |button| {
                button.opacity(0.55).cursor_default()
            })
            .on_click(move |_, window, app| {
                let _ = check.update(app, |library, cx| library.check_updates(window, cx));
            });
        let row = settings_row().debug_selector(|| "settings-version-row".into());
        let row = if self.restart_visible {
            let accent = rgb(palette.accent);
            let hover = rgb(palette.accent_hover);
            let foreground = rgb(0xffffff);
            let restart_button = settings_button("restart-update", palette)
                .label(INSTALL_UPDATE)
                .custom(
                    ButtonCustomVariant::new(app)
                        .color(accent.into())
                        .foreground(foreground.into())
                        .hover(hover.into())
                        .active(hover.into()),
                )
                .track_focus(&self.restart_focus)
                .bg(accent)
                .border_color(accent)
                .text_color(foreground)
                .font_weight(FontWeight::SEMIBOLD)
                .disabled(!self.restart_available)
                .when(!self.restart_available, |button| {
                    button.opacity(0.45).cursor_default()
                })
                .on_click(move |_, window, app| {
                    let _ =
                        library.update(app, |library, cx| library.restart_for_update(window, cx));
                });
            row.child(version).child(reveal_control(
                settings_controls()
                    .debug_selector(|| "settings-update-actions".into())
                    .w_full()
                    .mt(px(10.))
                    .child(check_button)
                    .child(restart_button),
                scroll,
            ))
        } else {
            row.child(
                settings_line()
                    .child(version)
                    .child(reveal_control(check_button, scroll).ml_auto()),
            )
        };
        row.when(self.downloading.is_some() || self.error.is_some(), |row| {
            row.child(
                settings_feedback(palette)
                    .when_some(self.downloading, |feedback, percent| {
                        feedback.child(
                            settings_progress(percent, palette)
                                .debug_selector(|| "settings-update-progress".into()),
                        )
                    })
                    .when_some(self.error.clone(), |feedback, error| {
                        feedback.child(div().text_color(rgb(palette.warning)).child(error))
                    }),
            )
        })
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
        self.show_settings_dialog(window, cx, |_| {});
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
                    if !library.settings.dialog_is_open
                        || library.settings.active_tab != SettingsTab::Keybinds
                        || event.keystroke.key != "escape"
                    {
                        return;
                    }
                    let modifiers = &event.keystroke.modifiers;
                    if modifiers.control || modifiers.platform || modifiers.alt || modifiers.shift {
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
        self.settings.dialog_is_open = false;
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
                    settings_button("toast-restart-update", palette)
                        .label(INSTALL_UPDATE)
                        .on_click(move |_, window, app| {
                            let _ = restart
                                .update(app, |library, cx| library.restart_for_update(window, cx));
                        }),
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

#[cfg(all(feature = "ui-tests", any(test, target_os = "macos")))]
#[derive(Clone, Copy)]
pub(super) enum SettingsFixture {
    Connected,
    Unavailable,
    Downloading(u8),
    Ready,
}

#[cfg(all(feature = "ui-tests", any(test, target_os = "macos")))]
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
            }
            .into();
        });
    }

    /// Focus the update-check button so the dialog scrolls it into view
    /// for offscreen captures at sizes where Updates starts below the
    /// fold (now that Appearance sits above it).
    pub(super) fn focus_settings_check(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.settings.check_focus, cx);
    }
}

#[cfg(all(test, feature = "ui-tests"))]
mod tests {
    use super::*;
    use gpui::{
        Modifiers, ScrollDelta, ScrollEvent, TestAppContext, VisualTestContext, test::TestWindowExt,
    };
    use gpui_component::Root;
    use refract_native::codex_connection::CodexMode;

    #[gpui::test]
    fn settings_opens_at_its_centered_position_with_motion_enabled(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        cx.update(|app| {
            crate::initialize_app(app);
            app.set_reduce_motion(false);
        });
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(profile.path().join("projects"), window, cx));
            Root::new(view, window, cx)
        });
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        cx.refresh().unwrap();
        let trigger = cx.debug_bounds("settings").unwrap();
        cx.simulate_click(trigger.center(), Modifiers::none());
        cx.refresh().unwrap();

        let surface = cx.debug_bounds("dialog-0").expect("Settings surface");
        assert!(
            (surface.center().y - px(450.)).abs() <= px(1.),
            "{surface:?}"
        );
    }

    #[gpui::test]
    fn settings_button_shows_restored_focus_only_for_keyboard_input(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        cx.update(|app| {
            crate::initialize_app(app);
            app.set_reduce_motion(true);
        });
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(profile.path().join("projects"), window, cx));
            Root::new(view, window, cx)
        });
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        cx.refresh().unwrap();
        let trigger = cx.debug_bounds("settings").unwrap();
        let is_highlighted = |window: &mut Window, app: &mut gpui::App| {
            let sample =
                point(trigger.left() + px(5.), trigger.center().y).scale(window.scale_factor());
            let selection = rgb(Palette::for_theme(app).selection).into();
            window.painted_quads().iter().any(|quad| {
                quad.bounds.contains(&sample)
                    && quad.content_mask.bounds.contains(&sample)
                    && quad.background.as_solid() == Some(selection)
            })
        };

        cx.simulate_click(trigger.center(), Modifiers::none());
        cx.run_until_parked();
        cx.refresh().unwrap();
        let settings = cx.debug_bounds("dialog-0").unwrap();
        cx.simulate_event(ScrollEvent {
            position: settings.center(),
            delta: ScrollDelta::Pixels(point(px(0.), px(-400.))),
            ..ScrollEvent::default()
        });
        cx.refresh().unwrap();
        let close = cx.debug_bounds("close-settings").unwrap();
        cx.update(|window, app| window.simulate_mouse_move(close.center(), app));
        assert_eq!(
            cx.read(|app| app.debug_state()["windows"][0]["cursor_style"].clone()),
            serde_json::json!(gpui::CursorStyle::PointingHand),
        );
        let picker = cx.debug_bounds("settings-chat-title-model").unwrap();
        cx.update(|window, app| window.simulate_mouse_move(picker.center(), app));
        assert_eq!(
            cx.read(|app| app.debug_state()["windows"][0]["cursor_style"].clone()),
            serde_json::json!(gpui::CursorStyle::PointingHand),
        );
        cx.update(|window, _| {
            assert_eq!(window.find("check-updates").disabled(), Some(true));
        });
        let close = cx.debug_bounds("close-settings").unwrap();
        cx.update(|window, app| window.simulate_mouse_move(close.center(), app));
        cx.simulate_click(close.center(), Modifiers::none());
        cx.run_until_parked();
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("settings-dialog").is_none());
        assert!(!cx.update(is_highlighted));

        cx.simulate_keystrokes("enter");
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("settings-dialog").is_some());
        cx.simulate_keystrokes("escape");
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("settings-dialog").is_none());
        assert!(cx.update(is_highlighted));
    }

    #[gpui::test]
    fn settings_tabs_from_codex_connection_to_an_account_action(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        cx.update(|app| {
            crate::initialize_app(app);
            app.set_reduce_motion(true);
        });
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(profile.path().join("projects"), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.simulate_resize(gpui::size(px(900.), px(200.)));
        cx.update(|window, app| {
            library.update(app, |library, cx| library.open_settings(window, cx))
        });
        cx.refresh().unwrap();
        cx.refresh().unwrap();
        let viewport = cx.debug_bounds("settings-scroll").unwrap();
        // Opening focuses the Codex selector, which the redesign moved
        // below Appearance and Startup; at this height it starts below
        // the fold, so opening must reveal it (and its row) instead of
        // resetting the scroll to the top with the focus out of view.
        let selector = cx.debug_bounds("settings-codex-connection").unwrap();
        assert!(
            selector.top() >= viewport.top() && selector.bottom() <= viewport.bottom(),
            "{selector:?} {viewport:?}"
        );
        cx.simulate_keystrokes("tab");
        cx.refresh().unwrap();
        cx.refresh().unwrap();
        let revealed = cx.debug_bounds("continue-with-chatgpt").unwrap();
        cx.update(|window, app| {
            assert!(
                library
                    .read(app)
                    .settings
                    .account
                    .section()
                    .focused_action(window)
                    .is_some()
            );
        });
        assert!(
            revealed.top() >= viewport.top() && revealed.bottom() <= viewport.bottom(),
            "{revealed:?} {viewport:?}"
        );
    }

    #[gpui::test]
    fn settings_keeps_sign_out_visible_during_antigravity_refresh(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        cx.update(crate::initialize_app);
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(profile.path().join("projects"), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();

        cx.update(|window, app| {
            library.update(app, |library, cx| {
                library.settings.antigravity_connection = AntigravityConnection::SignedIn;
                library.open_settings(window, cx);

                // Inspect the dialog before the background result can be applied.
                let dialog = library.settings.dialog_contents();
                assert_eq!(
                    dialog.antigravity_connection,
                    AntigravityConnection::SignedIn
                );
                assert!(dialog.antigravity_action.is_none());
                assert!(dialog.antigravity_status.is_none());
            });
        });
    }

    #[gpui::test]
    fn settings_antigravity_install_and_busy_states(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        cx.update(|app| {
            crate::initialize_app(app);
            app.set_reduce_motion(true);
        });
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(profile.path().join("projects"), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        cx.update(|window, app| {
            library.update(app, |library, cx| {
                library.open_settings_fixture(SettingsFixture::Unavailable, window, cx);
            })
        });
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("settings-antigravity-feedback").is_none());
        cx.update(|window, _| {
            let button = window.find("settings-antigravity-sign-in");
            assert_eq!(button.label(), Some("Sign in with Google"));
            assert_ne!(button.disabled(), Some(true));
        });
        cx.simulate_keystrokes("escape");
        cx.refresh().unwrap();
        cx.update(|window, app| {
            library.update(app, |library, cx| {
                library.show_settings_dialog(window, cx, |_| {});
            })
        });
        for (connection, action, id, busy_label) in [
            (
                AntigravityConnection::NotInstalled,
                AntigravityAction::SignIn,
                "settings-antigravity-sign-in",
                "Signing in…",
            ),
            (
                AntigravityConnection::SignedIn,
                AntigravityAction::SignOut,
                "settings-antigravity-sign-out",
                "Signing out…",
            ),
        ] {
            cx.update(|_, app| {
                library.update(app, |library, cx| {
                    library.settings.antigravity_connection = connection;
                    library.settings.antigravity_work = None;
                    cx.notify();
                })
            });
            cx.refresh().unwrap();
            cx.update(|window, app| {
                library.update(app, |library, cx| {
                    window.focus(&library.settings.antigravity_sign_in_focus, cx);
                    library.settings.antigravity_work = Some(AntigravityWork {
                        action,
                        cancel: Arc::new(AtomicBool::new(false)),
                    });
                    cx.notify();
                })
            });
            cx.refresh().unwrap();
            cx.update(|window, app| {
                let button = window.find(id);
                assert_eq!(button.label(), Some(busy_label));
                assert_eq!(button.disabled(), Some(true));
                assert!(
                    library
                        .read(app)
                        .settings
                        .antigravity_sign_in_focus
                        .is_focused(window)
                );
            });
        }
    }

    #[gpui::test]
    fn settings_offers_opencode_install_until_the_cli_is_present(cx: &mut TestAppContext) {
        if !opencode_install_supported() {
            return;
        }
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        cx.update(|app| {
            crate::initialize_app(app);
            app.set_reduce_motion(true);
        });
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(profile.path().join("projects"), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.update(|window, app| {
            library.update(app, |library, cx| {
                library.open_settings(window, cx);
                library.settings.opencode_installed = false;
                cx.notify();
            });
        });
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("settings-opencode-install").is_some());

        cx.update(|_, app| {
            library.update(app, |library, cx| {
                library.settings.opencode_installed = true;
                cx.notify();
            });
        });
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("settings-opencode-install").is_none());
    }

    #[gpui::test]
    fn settings_read_and_save_the_existing_update_track(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        UpdateTrack::Beta.save(profile.path()).unwrap();
        cx.update(|app| {
            crate::initialize_app(app);
            app.set_reduce_motion(true);
        });
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(profile.path().join("projects"), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        cx.refresh().unwrap();
        let trigger = cx.debug_bounds("settings").unwrap();
        cx.simulate_click(trigger.center(), Modifiers::none());
        cx.refresh().unwrap();
        cx.refresh().unwrap();
        let surface = cx.debug_bounds("dialog-0").expect("Settings surface");
        assert!(
            (surface.center().y - px(450.)).abs() <= px(1.),
            "{surface:?}"
        );
        cx.update(|window, app| {
            let settings = &library.read(app).settings;
            let selector = settings.track_select.read(app);
            assert_eq!(selector.selected_value(), Some(&UpdateTrack::Beta));
            assert!(settings.account.focus_handle(app).is_focused(window));
            assert!(settings.updater.is_none());
            assert!(!settings.dialog_contents().check_available);
        });
        cx.run_until_parked();
        cx.update(|_, app| {
            use crate::conversation_view::models::{Model, ModelPicker};
            use refract_native::{
                assistant_preferences::AssistantConnection, conversation::Provider,
            };

            library.update(app, |library, cx| {
                let provider = Provider::Antigravity;
                let picker = ModelPicker::title_catalog(
                    provider,
                    AssistantConnection::Antigravity,
                    vec![Model::antigravity_title_fixture()],
                    profile.path(),
                    None,
                    cx,
                );
                library.settings.title_controls.as_mut().unwrap().sources =
                    vec![(provider, picker)];
                cx.notify();
            });
        });
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("reset-title-model").is_none());
        let title_model = cx.debug_bounds("settings-chat-title-model").unwrap();
        cx.simulate_click(title_model.center(), Modifiers::none());
        cx.refresh().unwrap();
        let menu = cx.debug_bounds("model-menu").unwrap();
        let overlap = menu.intersect(&surface);
        assert!(overlap.size.width > px(0.) && overlap.size.height > px(0.));
        cx.update(|window, _| {
            let scale = window.scale_factor();
            let quads = window.painted_quads();
            let sample = overlap.center().scale(scale);
            let draw_order = |bounds: gpui::Bounds<Pixels>| {
                let bounds = bounds.scale(scale);
                quads
                    .iter()
                    .find(|quad| {
                        quad.background.as_solid().is_some()
                            && quad.content_mask.bounds.contains(&sample)
                            && f64::from(quad.bounds.left() - bounds.left()).abs() <= 1.
                            && f64::from(quad.bounds.top() - bounds.top()).abs() <= 1.
                            && f64::from(quad.bounds.right() - bounds.right()).abs() <= 1.
                            && f64::from(quad.bounds.bottom() - bounds.bottom()).abs() <= 1.
                    })
                    .unwrap_or_else(|| panic!("Missing surface quad at {bounds:?}"))
                    .order
            };
            assert!(draw_order(menu) > draw_order(surface));
        });
        let filter = cx.debug_bounds("filter-antigravity").unwrap();
        cx.simulate_click(filter.center(), Modifiers::none());
        cx.refresh().unwrap();
        let model = cx.debug_bounds("model/antigravity/gemini-title").unwrap();
        cx.simulate_click(model.center(), Modifiers::none());
        cx.refresh().unwrap();
        let selected =
            crate::conversation_view::titles::TitleSettings::load(profile.path()).unwrap();
        assert_eq!(selected.provider, "antigravity");
        assert_eq!(selected.model, "gemini-title");
        assert_eq!(selected.effort.as_deref(), Some("low"));
        cx.simulate_keystrokes("escape");
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("model-menu").is_none());
        assert!(cx.debug_bounds("settings-dialog").is_some());
        let title_model = cx.debug_bounds("settings-chat-title-model").unwrap();
        let reset = cx.debug_bounds("reset-title-model").unwrap();
        assert_eq!(title_model.center().y, reset.center().y);
        assert!(title_model.right() < reset.left());
        cx.simulate_click(reset.center(), Modifiers::none());
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("reset-title-model").is_none());
        assert!(crate::conversation_view::titles::TitleSettings::load(profile.path()).is_none());
        cx.update(|window, app| {
            let settings = &library.read(app).settings;
            assert!(
                settings
                    .title_controls
                    .as_ref()
                    .unwrap()
                    .focus()
                    .is_focused(window)
            );
        });
        let track = cx.debug_bounds("settings-update-track").unwrap();
        assert_eq!(track.size.width, px(150.));
        assert_eq!(surface.size.width, px(560.));

        cx.simulate_resize(gpui::size(px(900.), px(650.)));
        cx.refresh().unwrap();
        cx.refresh().unwrap();
        let compact = cx.debug_bounds("dialog-0").unwrap();
        assert!((compact.center().y - px(325.)).abs() <= px(1.));
        assert!((compact.size.height - px(552.5)).abs() <= px(1.));
        let header = cx.debug_bounds("settings-header").unwrap();
        let body = cx.debug_bounds("settings-scroll").unwrap();
        cx.update(|window, _| {
            assert_eq!(window.find("settings-header").bounds(), header);
        });
        let close = cx.debug_bounds("close-settings").unwrap();
        let initial_check = cx.debug_bounds("check-updates").unwrap();
        assert!(header.bottom() <= body.top());
        assert!(header.contains(&close.center()));
        assert!(initial_check.bottom() > body.bottom());
        cx.simulate_event(ScrollEvent {
            position: body.center(),
            delta: ScrollDelta::Pixels(point(px(0.), -body.size.height)),
            ..ScrollEvent::default()
        });
        cx.refresh().unwrap();
        let scrolled = cx.debug_bounds("check-updates").unwrap();
        assert!(scrolled.top() < initial_check.top());
        assert!(scrolled.bottom() <= body.bottom());
        assert_eq!(cx.debug_bounds("settings-header"), Some(header));
        cx.update(|window, app| {
            library.update(app, |library, cx| {
                window.focus(&library.settings.close_focus, cx)
            });
        });
        cx.refresh().unwrap();
        assert_eq!(cx.debug_bounds("close-settings"), Some(close));
        assert_eq!(cx.debug_bounds("check-updates"), Some(scrolled));

        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        cx.refresh().unwrap();
        cx.refresh().unwrap();
        let track = cx.debug_bounds("settings-update-track").unwrap();
        cx.simulate_click(
            gpui::point(track.right() - px(12.), track.center().y),
            Modifiers::none(),
        );
        cx.refresh().unwrap();
        cx.update(|window, app| {
            use gpui::Focusable;
            let settings = &library.read(app).settings;
            assert!(
                settings
                    .track_select
                    .read(app)
                    .focus_handle(app)
                    .is_focused(window)
            );
        });
        cx.simulate_keystrokes("up enter");
        cx.run_until_parked();
        cx.update(|window, app| {
            library.update(app, |library, cx| {
                library.account_action(
                    crate::account_settings_view::AccountAction::Select(CodexMode::Cli),
                    window,
                    cx,
                );
            });
        });
        cx.run_until_parked();
        assert_eq!(UpdateTrack::load(profile.path()), UpdateTrack::Stable);
        assert_eq!(CodexMode::load(profile.path()), CodexMode::Cli);
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        cx.update(|window, app| {
            let settings = &library.read(app).settings;
            assert!(!settings.dialog_open());
            assert!(settings.open_focus.is_focused(window));
        });
    }

    #[gpui::test]
    fn settings_ready_update_actions_are_grouped_and_paint_in_both_themes(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        cx.update(|app| {
            crate::initialize_app(app);
            app.set_reduce_motion(true);
        });
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(profile.path().join("projects"), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        cx.refresh().unwrap();
        cx.update(|window, app| {
            library.update(app, |library, cx| {
                library.open_settings_fixture(SettingsFixture::Ready, window, cx);
            })
        });
        // Startup sits above Updates, so scroll the updates row into view.
        let surface = cx.debug_bounds("dialog-0").unwrap();
        cx.simulate_event(ScrollEvent {
            position: surface.center(),
            delta: ScrollDelta::Pixels(point(px(0.), px(-1000.))),
            ..ScrollEvent::default()
        });
        cx.refresh().unwrap();
        for theme in [
            gpui_component::ThemeMode::Dark,
            gpui_component::ThemeMode::Light,
        ] {
            cx.update(|window, app| Theme::change(theme, Some(window), app));
            cx.refresh().unwrap();
            cx.refresh().unwrap();
            let updates = cx.debug_bounds("settings-updates").unwrap();
            let row = cx.debug_bounds("settings-version-row").unwrap();
            let version = cx.debug_bounds("settings-installed-version").unwrap();
            let status = cx.debug_bounds("settings-update-status").unwrap();
            let actions = cx.debug_bounds("settings-update-actions").unwrap();
            let check = cx.debug_bounds("check-updates").unwrap();
            let restart = cx.debug_bounds("restart-update").unwrap();
            assert!(updates.contains(&row.center()));
            assert!(row.contains(&check.center()) && row.contains(&restart.center()));
            assert!(version.contains(&status.center()));
            assert!(actions.top() >= version.bottom() + px(10.));
            assert_eq!(check.center().y, restart.center().y);
            assert!(check.right() < restart.left() && restart.right() == actions.right());
            cx.update(|window, app| {
                let palette = Palette::for_theme(app);
                let sample =
                    point(restart.left() + px(6.), restart.center().y).scale(window.scale_factor());
                assert!(window.painted_quads().iter().any(|quad| {
                    quad.bounds.contains(&sample)
                        && quad.content_mask.bounds.contains(&sample)
                        && quad.background.as_solid() == Some(rgb(palette.accent).into())
                }));
            });
        }
        cx.simulate_resize(gpui::size(px(900.), px(510.)));
        cx.refresh().unwrap();
        cx.refresh().unwrap();
        let header = cx.debug_bounds("settings-header").unwrap();
        let body = cx.debug_bounds("settings-scroll").unwrap();
        let initial_check = cx.debug_bounds("check-updates").unwrap();
        assert!(initial_check.bottom() > body.bottom());
        cx.update(|window, app| {
            library.update(app, |library, cx| {
                window.focus(&library.settings.track_select.read(cx).focus_handle(cx), cx);
            })
        });
        cx.refresh().unwrap();
        cx.simulate_keystrokes("tab");
        cx.refresh().unwrap();
        cx.refresh().unwrap();
        cx.update(|window, app| {
            assert!(library.read(app).settings.check_focus.is_focused(window));
        });
        assert!(cx.debug_bounds("check-updates").unwrap().bottom() <= body.bottom());
        assert_eq!(cx.debug_bounds("settings-header"), Some(header));
    }

    #[gpui::test]
    fn settings_downloading_progress_is_contained_in_both_themes(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        cx.update(|app| {
            crate::initialize_app(app);
            app.set_reduce_motion(true);
        });
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(profile.path().join("projects"), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        for theme in [
            gpui_component::ThemeMode::Dark,
            gpui_component::ThemeMode::Light,
        ] {
            for percent in [64, 150] {
                cx.update(|window, app| {
                    Theme::change(theme, Some(window), app);
                    library.update(app, |library, cx| {
                        library.open_settings_fixture(
                            SettingsFixture::Downloading(percent),
                            window,
                            cx,
                        );
                    });
                });
                cx.refresh().unwrap();
                // Startup sits above Updates, so scroll the updates row into view.
                let surface = cx.debug_bounds("dialog-0").unwrap();
                cx.simulate_event(ScrollEvent {
                    position: surface.center(),
                    delta: ScrollDelta::Pixels(point(px(0.), px(-1000.))),
                    ..ScrollEvent::default()
                });
                cx.refresh().unwrap();
                let row = cx.debug_bounds("settings-version-row").unwrap();
                let status = cx.debug_bounds("settings-update-status").unwrap();
                let progress = cx.debug_bounds("settings-update-progress").unwrap();
                assert!(row.contains(&status.center()));
                assert_eq!(progress.intersect(&row), progress);
                cx.update(|window, app| {
                    assert_eq!(window.find("check-updates").disabled(), Some(true));
                    let palette = Palette::for_theme(app);
                    let progress = progress.scale(window.scale_factor());
                    let quads = window.painted_quads();
                    let bar = |color| {
                        quads
                            .iter()
                            .find(|quad| {
                                quad.background.as_solid() == Some(rgb(color).into())
                                    && progress.contains(&quad.bounds.center())
                            })
                            .unwrap()
                            .bounds
                    };
                    let track = bar(palette.input_border);
                    let fill = bar(palette.focus);
                    let expected_width = track.size.width.0 * f32::from(percent.min(100)) / 100.;
                    assert_eq!(fill.left(), track.left());
                    assert!(fill.right() <= track.right());
                    assert!((fill.size.width.0 - expected_width).abs() < 1.1);
                });
                cx.simulate_keystrokes("escape");
                cx.refresh().unwrap();
            }
        }
    }

    #[gpui::test]
    fn settings_codex_session_without_runtime_needs_setup(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        cx.update(|app| {
            crate::initialize_app(app);
            app.set_reduce_motion(true);
        });
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(profile.path().join("projects"), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        cx.update(|window, app| {
            library.update(app, |library, cx| {
                library.open_settings_fixture(SettingsFixture::Connected, window, cx);
                let mut account = library.settings.account.section();
                account.set_fixture_runtime(false, true);
                let (status, _, connected) = account.connection_status();
                assert_eq!(status, "Setup needed");
                assert!(!connected);
            });
        });
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("reset-title-model").is_some());
    }

    #[gpui::test]
    fn settings_startup_behavior_syncs_on_open_and_persists_through_the_picker(
        cx: &mut TestAppContext,
    ) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let startup_path =
            refract_native::profile_path::Profile::new(profile.path()).startup_tabs_file();
        refract_native::startup_tabs::StartupTabs {
            restore_tabs_on_startup: true,
            ..Default::default()
        }
        .save(&startup_path)
        .unwrap();
        cx.update(|app| {
            crate::initialize_app(app);
            app.set_reduce_motion(true);
        });
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(profile.path().join("projects"), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        cx.refresh().unwrap();
        let trigger = cx.debug_bounds("settings").unwrap();
        cx.simulate_click(trigger.center(), Modifiers::none());
        cx.refresh().unwrap();
        cx.refresh().unwrap();
        // Startup sits below Appearance, and opening synced the picker from
        // the persisted record rather than the construction-time default.
        let startup = cx.debug_bounds("settings-startup").unwrap();
        let behavior = cx.debug_bounds("settings-startup-behavior").unwrap();
        assert!(startup.contains(&behavior.center()));
        cx.update(|_, app| {
            let settings = &library.read(app).settings;
            assert!(settings.restore_tabs_on_startup);
            let selector = settings.startup_select.read(app);
            assert_eq!(selector.selected_value(), Some(&true));
        });
        // Expand the picker and choose "Close all tabs" (up from Remember).
        cx.simulate_click(
            gpui::point(behavior.right() - px(12.), behavior.center().y),
            Modifiers::none(),
        );
        cx.refresh().unwrap();
        cx.update(|window, app| {
            use gpui::Focusable;
            let settings = &library.read(app).settings;
            assert!(
                settings
                    .startup_select
                    .read(app)
                    .focus_handle(app)
                    .is_focused(window)
            );
        });
        cx.simulate_keystrokes("up enter");
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.update(|_, app| {
            let settings = &library.read(app).settings;
            assert!(!settings.restore_tabs_on_startup);
            let selector = settings.startup_select.read(app);
            assert_eq!(selector.selected_value(), Some(&false));
        });
        assert!(
            !refract_native::startup_tabs::StartupTabs::load(&startup_path).restore_tabs_on_startup
        );
        // Expand again and choose "Remember open tabs" (down from Close).
        let behavior = cx.debug_bounds("settings-startup-behavior").unwrap();
        cx.simulate_click(
            gpui::point(behavior.right() - px(12.), behavior.center().y),
            Modifiers::none(),
        );
        cx.refresh().unwrap();
        cx.simulate_keystrokes("down enter");
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.update(|_, app| {
            let settings = &library.read(app).settings;
            assert!(settings.restore_tabs_on_startup);
            let selector = settings.startup_select.read(app);
            assert_eq!(selector.selected_value(), Some(&true));
        });
        assert!(
            refract_native::startup_tabs::StartupTabs::load(&startup_path).restore_tabs_on_startup
        );
    }

    #[gpui::test]
    fn settings_keybinds_tab_switches_filters_and_resets(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        use gpui::Focusable as _;

        let profile = tempfile::tempdir().unwrap();
        cx.update(|app| {
            crate::initialize_app(app);
            app.set_reduce_motion(true);
        });
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(profile.path().join("projects"), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        cx.refresh().unwrap();
        let trigger = cx.debug_bounds("settings").unwrap();
        cx.simulate_click(trigger.center(), Modifiers::none());
        cx.refresh().unwrap();

        // General is active by default, with no count badge on Keybinds.
        assert!(cx.debug_bounds("settings-tabs").is_some());
        assert!(cx.debug_bounds("settings-tab-keybinds-count").is_none());
        assert!(cx.debug_bounds("settings-startup").is_some());
        cx.update(|_, app| {
            assert_eq!(library.read(app).settings.active_tab, SettingsTab::General);
        });

        // Switch to Keybinds by click; shortcut rows render.
        let keybinds_tab = cx.debug_bounds("settings-tab-keybinds").unwrap();
        cx.simulate_click(keybinds_tab.center(), Modifiers::none());
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("settings-keybind-project.reopen").is_some());
        assert!(cx.debug_bounds("settings-keybind-project.search").is_some());
        assert!(cx.debug_bounds("settings-keybind-pdf.synctex").is_some());
        assert!(cx.debug_bounds("settings-startup").is_none());
        cx.update(|_, app| {
            assert_eq!(library.read(app).settings.active_tab, SettingsTab::Keybinds);
        });

        // Scroll down, then keyboard-switch tabs: the scroll resets.
        let surface = cx.debug_bounds("dialog-0").unwrap();
        cx.simulate_event(ScrollEvent {
            position: surface.center(),
            delta: ScrollDelta::Pixels(point(px(0.), px(-400.))),
            ..ScrollEvent::default()
        });
        cx.refresh().unwrap();
        cx.update(|window, app| {
            let (offset_y, general_focus) = {
                let settings = &library.read(app).settings;
                (
                    settings.scroll_handle.as_ref().unwrap().offset().y,
                    settings.general_focus.clone(),
                )
            };
            assert!(offset_y < px(0.));
            window.focus(&general_focus, app);
        });
        cx.refresh().unwrap();
        cx.simulate_keystrokes("right");
        cx.refresh().unwrap();
        cx.update(|window, app| {
            let settings = &library.read(app).settings;
            assert_eq!(settings.active_tab, SettingsTab::Keybinds);
            assert!(settings.keybinds_focus.is_focused(window));
            assert_eq!(
                settings.scroll_handle.as_ref().unwrap().offset(),
                point(px(0.), px(0.))
            );
        });
        cx.simulate_keystrokes("left");
        cx.refresh().unwrap();
        cx.update(|window, app| {
            let settings = &library.read(app).settings;
            assert_eq!(settings.active_tab, SettingsTab::General);
            assert!(settings.general_focus.is_focused(window));
        });
        // Modified arrows are not tab shortcuts and must not switch
        // (a plain Right from here would go to Keybinds).
        cx.simulate_keystrokes("ctrl-right");
        cx.refresh().unwrap();
        cx.update(|_, app| {
            assert_eq!(library.read(app).settings.active_tab, SettingsTab::General);
        });
        cx.simulate_keystrokes("shift-right");
        cx.refresh().unwrap();
        cx.update(|_, app| {
            assert_eq!(library.read(app).settings.active_tab, SettingsTab::General);
        });
        cx.simulate_keystrokes("enter");
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("settings-startup").is_some());
        cx.simulate_keystrokes("right");
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("settings-keybind-project.reopen").is_some());

        // Filter by the reopen shortcut: only that row remains.
        let filter = cx.debug_bounds("settings-keybinds-filter").unwrap();
        cx.simulate_click(filter.center(), Modifiers::none());
        cx.refresh().unwrap();
        cx.update(|window, app| {
            let query = library.read(app).settings.keybinds_query.clone();
            assert!(query.read(app).focus_handle(app).is_focused(window));
        });
        cx.simulate_input("reopen");
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("settings-keybind-project.reopen").is_some());
        assert!(cx.debug_bounds("settings-keybind-project.new").is_none());
        assert!(cx.debug_bounds("settings-keybind-project.search").is_none());

        // Escape clears the filter instead of closing Settings.
        cx.simulate_keystrokes("escape");
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("dialog-0").is_some());
        assert!(cx.debug_bounds("settings-keybind-project.new").is_some());
        cx.update(|_, app| {
            let settings = &library.read(app).settings;
            assert_eq!(settings.active_tab, SettingsTab::Keybinds);
            assert!(settings.keybinds_query.read(app).value().is_empty());
        });

        // Whitespace-only text is still clearable: the × shows, and
        // Escape clears it without closing Settings.
        cx.simulate_input(" ");
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("settings-keybinds-clear").is_some());
        cx.simulate_keystrokes("escape");
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("dialog-0").is_some());
        assert!(cx.debug_bounds("settings-keybind-project.new").is_some());
        cx.update(|_, app| {
            assert!(
                library
                    .read(app)
                    .settings
                    .keybinds_query
                    .read(app)
                    .value()
                    .is_empty()
            );
        });

        // An unmatched query shows the empty state; its button clears.
        cx.simulate_input("zzzz");
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("settings-keybinds-empty").is_some());
        let clear = cx.debug_bounds("settings-keybinds-clear-filter").unwrap();
        cx.simulate_click(clear.center(), Modifiers::none());
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("settings-keybinds-empty").is_none());
        assert!(cx.debug_bounds("settings-keybind-project.reopen").is_some());

        // Escape with an empty filter closes Settings as usual, and
        // reopening resets to General with an empty filter.
        cx.simulate_keystrokes("escape");
        cx.refresh().unwrap();
        cx.update(|_, app| assert!(!library.read(app).settings.dialog_open()));
        let trigger = cx.debug_bounds("settings").unwrap();
        cx.simulate_click(trigger.center(), Modifiers::none());
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("settings-startup").is_some());
        cx.update(|_, app| {
            let settings = &library.read(app).settings;
            assert_eq!(settings.active_tab, SettingsTab::General);
            assert!(settings.keybinds_query.read(app).value().is_empty());
        });
    }

    #[gpui::test]
    fn settings_theme_segments_persist_and_apply_each_preference(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let theme_path = Profile::new(profile.path()).theme_preference_file();
        cx.update(|app| {
            crate::initialize_app(app);
            app.set_reduce_motion(true);
        });
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(profile.path().join("projects"), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        cx.refresh().unwrap();
        // The test window appearance is Light, and the default Follow
        // system preference syncs to it when the home tab is created.
        cx.update(|_, app| {
            assert_eq!(
                crate::palette::theme_preference(app),
                ThemePreference::System
            );
            assert_eq!(Theme::global(app).mode, gpui_component::ThemeMode::Light);
        });
        assert_eq!(
            theme_subtitle(ThemePreference::System, false),
            "Follows your system appearance (currently Light)."
        );
        assert_eq!(
            theme_subtitle(ThemePreference::System, true),
            "Follows your system appearance (currently Dark)."
        );
        assert_eq!(
            theme_subtitle(ThemePreference::Light, true),
            "Always use light appearance."
        );
        assert_eq!(
            theme_subtitle(ThemePreference::Dark, false),
            "Always use dark appearance."
        );

        let trigger = cx.debug_bounds("settings").unwrap();
        cx.simulate_click(trigger.center(), Modifiers::none());
        cx.refresh().unwrap();
        cx.refresh().unwrap();
        let appearance = cx.debug_bounds("settings-appearance").unwrap();
        let track = cx.debug_bounds("settings-theme").unwrap();
        assert_eq!(track.size.height, px(32.));
        assert!(appearance.contains(&track.center()));
        let light = cx.debug_bounds("settings-theme-light").unwrap();
        let dark = cx.debug_bounds("settings-theme-dark").unwrap();
        let system = cx.debug_bounds("settings-theme-system").unwrap();
        for segment in [light, dark, system] {
            assert_eq!(segment.size.width, px(32.));
            assert_eq!(segment.size.height, px(24.));
            assert_eq!(segment.center().y, track.center().y);
        }
        assert!(light.right() <= dark.left() && dark.right() <= system.left());
        // Follow system is selected initially, so the thumb sits on it.
        let thumb = cx.debug_bounds("settings-theme-thumb").unwrap();
        assert_eq!(thumb.left(), system.left());
        assert_eq!(thumb.top(), system.top());

        // Hovering a segment marks it hovered (its icon shifts from
        // muted to text color on the next render).
        cx.update(|window, app| window.simulate_mouse_move(dark.center(), app));
        cx.refresh().unwrap();
        cx.update(|_, app| {
            assert_eq!(
                library.read(app).settings.dialog_contents().theme_hovered,
                Some(ThemePreference::Dark)
            );
        });

        // Dark segment: preference, theme, palette, subtitle, and the
        // persisted record all follow the click.
        cx.simulate_click(dark.center(), Modifiers::none());
        cx.refresh().unwrap();
        cx.update(|_, app| {
            assert_eq!(crate::palette::theme_preference(app), ThemePreference::Dark);
            assert_eq!(Theme::global(app).mode, gpui_component::ThemeMode::Dark);
            assert_eq!(Palette::for_theme(app), Palette::dark());
            let settings = &library.read(app).settings;
            assert_eq!(settings.theme_preference, ThemePreference::Dark);
            assert_eq!(
                settings.dialog_contents().theme_preference,
                ThemePreference::Dark
            );
        });
        cx.run_until_parked();
        assert_eq!(ThemePreference::load(&theme_path), ThemePreference::Dark);
        assert_eq!(cx.debug_bounds("settings-theme-thumb").unwrap(), dark);

        // Light segment.
        let light = cx.debug_bounds("settings-theme-light").unwrap();
        cx.simulate_click(light.center(), Modifiers::none());
        cx.refresh().unwrap();
        cx.update(|_, app| {
            assert_eq!(
                crate::palette::theme_preference(app),
                ThemePreference::Light
            );
            assert_eq!(Theme::global(app).mode, gpui_component::ThemeMode::Light);
            assert_eq!(Palette::for_theme(app), Palette::light());
        });
        cx.run_until_parked();
        assert_eq!(ThemePreference::load(&theme_path), ThemePreference::Light);
        assert_eq!(cx.debug_bounds("settings-theme-thumb").unwrap(), light);

        // Follow system segment resolves against the (Light) window.
        let system = cx.debug_bounds("settings-theme-system").unwrap();
        cx.simulate_click(system.center(), Modifiers::none());
        cx.refresh().unwrap();
        cx.update(|_, app| {
            assert_eq!(
                crate::palette::theme_preference(app),
                ThemePreference::System
            );
            assert_eq!(Theme::global(app).mode, gpui_component::ThemeMode::Light);
        });
        cx.run_until_parked();
        assert_eq!(ThemePreference::load(&theme_path), ThemePreference::System);
        assert_eq!(cx.debug_bounds("settings-theme-thumb").unwrap(), system);
    }

    #[gpui::test]
    fn settings_theme_keyboard_arrows_cycle_and_select(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        cx.update(|app| {
            crate::initialize_app(app);
            app.set_reduce_motion(true);
        });
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(profile.path().join("projects"), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        cx.refresh().unwrap();
        let trigger = cx.debug_bounds("settings").unwrap();
        cx.simulate_click(trigger.center(), Modifiers::none());
        cx.refresh().unwrap();
        cx.refresh().unwrap();

        // Focus the selected (Follow system) segment and arrow through
        // the modes; focus follows selection.
        cx.update(|window, app| {
            let focus = library.read(app).settings.theme_focuses[2].clone();
            window.focus(&focus, app);
        });
        cx.refresh().unwrap();
        let assert_state = |cx: &mut VisualTestContext, preference: ThemePreference| {
            cx.refresh().unwrap();
            cx.update(|window, app| {
                assert_eq!(crate::palette::theme_preference(app), preference);
                assert!(
                    library
                        .read(app)
                        .settings
                        .theme_focuses
                        .iter()
                        .any(|focus| focus.is_focused(window))
                );
            });
        };
        cx.simulate_keystrokes("right"); // System -> Light (wraps)
        assert_state(cx, ThemePreference::Light);
        cx.simulate_keystrokes("right"); // Light -> Dark
        assert_state(cx, ThemePreference::Dark);
        cx.update(|_, app| {
            assert_eq!(Theme::global(app).mode, gpui_component::ThemeMode::Dark);
        });
        cx.simulate_keystrokes("left"); // Dark -> Light
        assert_state(cx, ThemePreference::Light);
        cx.simulate_keystrokes("left"); // Light -> System (wraps back)
        assert_state(cx, ThemePreference::System);

        // Space selects the focused segment even when focus was moved
        // without an arrow key.
        cx.update(|window, app| {
            let focus = library.read(app).settings.theme_focuses[1].clone();
            window.focus(&focus, app);
        });
        cx.simulate_keystrokes("space");
        assert_state(cx, ThemePreference::Dark);
    }

    #[gpui::test]
    fn settings_theme_system_follows_appearance_and_explicit_preferences_override(
        cx: &mut TestAppContext,
    ) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        cx.update(|app| {
            crate::initialize_app(app);
            app.set_reduce_motion(true);
        });
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(profile.path().join("projects"), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let _library = library.unwrap();
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        cx.refresh().unwrap();
        let trigger = cx.debug_bounds("settings").unwrap();
        cx.simulate_click(trigger.center(), Modifiers::none());
        cx.refresh().unwrap();
        cx.refresh().unwrap();

        // An explicit Dark preference ignores later system appearances.
        // The window-appearance observer calls exactly this sync with the
        // window's appearance mapped to a ThemeMode.
        let dark = cx.debug_bounds("settings-theme-dark").unwrap();
        cx.simulate_click(dark.center(), Modifiers::none());
        cx.refresh().unwrap();
        cx.update(|window, app| {
            let applied = crate::palette::sync_system_theme(
                app,
                Some(window),
                gpui_component::ThemeMode::Light,
            );
            assert!(!applied);
            assert_eq!(Theme::global(app).mode, gpui_component::ThemeMode::Dark);
            assert_eq!(crate::palette::theme_preference(app), ThemePreference::Dark);
        });

        // Back to Follow system: it resolves against the window now, and
        // later appearances move the theme again.
        let system = cx.debug_bounds("settings-theme-system").unwrap();
        cx.simulate_click(system.center(), Modifiers::none());
        cx.refresh().unwrap();
        cx.update(|_, app| {
            assert_eq!(
                crate::palette::theme_preference(app),
                ThemePreference::System
            );
            assert_eq!(Theme::global(app).mode, gpui_component::ThemeMode::Light);
        });
        cx.update(|window, app| {
            let applied = crate::palette::sync_system_theme(
                app,
                Some(window),
                gpui_component::ThemeMode::Dark,
            );
            assert!(applied);
            assert_eq!(Theme::global(app).mode, gpui_component::ThemeMode::Dark);
            assert_eq!(Palette::for_theme(app), Palette::dark());
            let applied = crate::palette::sync_system_theme(
                app,
                Some(window),
                gpui_component::ThemeMode::Light,
            );
            assert!(applied);
            assert_eq!(Palette::for_theme(app), Palette::light());
        });
    }

    #[gpui::test]
    fn settings_theme_reduced_motion_snaps_and_motion_settles(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        cx.update(|app| {
            crate::initialize_app(app);
            app.set_reduce_motion(true);
        });
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(profile.path().join("projects"), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let _library = library.unwrap();
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        cx.refresh().unwrap();
        let trigger = cx.debug_bounds("settings").unwrap();
        cx.simulate_click(trigger.center(), Modifiers::none());
        cx.refresh().unwrap();
        cx.refresh().unwrap();

        // Reduced motion: theme and thumb snap with no transition left
        // in flight.
        let dark = cx.debug_bounds("settings-theme-dark").unwrap();
        cx.simulate_click(dark.center(), Modifiers::none());
        cx.refresh().unwrap();
        cx.update(|_, app| {
            assert!(!crate::palette::theme_transition_active(app));
            assert_eq!(Palette::for_theme(app), Palette::dark());
        });
        assert_eq!(cx.debug_bounds("settings-theme-thumb").unwrap(), dark);

        let light = cx.debug_bounds("settings-theme-light").unwrap();
        cx.simulate_click(light.center(), Modifiers::none());
        cx.refresh().unwrap();
        cx.update(|_, app| {
            assert!(!crate::palette::theme_transition_active(app));
            assert_eq!(Palette::for_theme(app), Palette::light());
        });

        // Motion enabled: switching to Dark starts a cross-fade and the
        // sliding thumb begins from the Light segment.
        cx.update(|_, app| app.set_reduce_motion(false));
        let dark = cx.debug_bounds("settings-theme-dark").unwrap();
        cx.simulate_click(dark.center(), Modifiers::none());
        cx.refresh().unwrap();
        cx.update(|_, app| {
            assert!(crate::palette::theme_transition_active(app));
            assert_eq!(Theme::global(app).mode, gpui_component::ThemeMode::Dark);
            assert_ne!(Palette::for_theme(app), Palette::dark());
        });
        let thumb = cx.debug_bounds("settings-theme-thumb").unwrap();
        assert_eq!(thumb.left(), light.left());

        // Half-way through (eased), both the palette and the thumb are
        // between the endpoints.
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(100));
        cx.update(|window, app| window.simulate_next_frame(app));
        cx.refresh().unwrap();
        cx.update(|_, app| {
            assert!(crate::palette::theme_transition_active(app));
            let canvas = Palette::for_theme(app).canvas;
            assert!(
                canvas > Palette::dark().canvas && canvas < Palette::light().canvas,
                "{canvas:#x}"
            );
        });
        let thumb = cx.debug_bounds("settings-theme-thumb").unwrap();
        assert!(thumb.left() > light.left() && thumb.left() < dark.left());

        // Past the duration the transition settles cleanly on the exact
        // target palette and thumb segment.
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(250));
        cx.update(|window, app| window.simulate_next_frame(app));
        cx.refresh().unwrap();
        cx.refresh().unwrap();
        cx.update(|_, app| {
            assert!(!crate::palette::theme_transition_active(app));
            assert_eq!(Palette::for_theme(app), Palette::dark());
        });
        assert_eq!(cx.debug_bounds("settings-theme-thumb").unwrap(), dark);
    }

    #[gpui::test]
    fn settings_check_button_reveals_into_view_on_focus_at_capture_size(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        cx.update(|app| {
            crate::initialize_app(app);
            app.set_reduce_motion(true);
        });
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(profile.path().join("projects"), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        // The macOS offscreen fixture size: with Appearance above
        // Updates, the version row starts near or below the fold.
        cx.simulate_resize(gpui::size(px(900.), px(900.)));
        cx.update(|window, app| {
            library.update(app, |library, cx| {
                library.open_settings_fixture(SettingsFixture::Connected, window, cx);
            });
        });
        cx.refresh().unwrap();
        cx.refresh().unwrap();
        let viewport = cx.debug_bounds("settings-scroll").unwrap();
        cx.update(|window, app| {
            library.update(app, |library, cx| library.focus_settings_check(window, cx));
        });
        cx.refresh().unwrap();
        cx.refresh().unwrap();
        let revealed = cx.debug_bounds("check-updates").unwrap();
        assert!(
            revealed.top() >= viewport.top() && revealed.bottom() <= viewport.bottom(),
            "{revealed:?} {viewport:?}"
        );
        cx.update(|window, app| {
            assert!(library.read(app).settings.check_focus.is_focused(window));
        });
    }

    #[gpui::test]
    fn settings_theme_hover_moves_between_adjacent_segments(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        cx.update(|app| {
            crate::initialize_app(app);
            app.set_reduce_motion(true);
        });
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(profile.path().join("projects"), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        cx.refresh().unwrap();
        let trigger = cx.debug_bounds("settings").unwrap();
        cx.simulate_click(trigger.center(), Modifiers::none());
        cx.refresh().unwrap();
        cx.refresh().unwrap();

        let hovered = |cx: &mut VisualTestContext| {
            cx.refresh().unwrap();
            cx.update(|_, app| library.read(app).settings.theme_hovered)
        };
        let light = cx.debug_bounds("settings-theme-light").unwrap();
        cx.update(|window, app| window.simulate_mouse_move(light.center(), app));
        assert_eq!(hovered(cx), Some(ThemePreference::Light));

        // Moving straight from Light to Dark: Light's leave must not wipe
        // Dark's enter.
        let dark = cx.debug_bounds("settings-theme-dark").unwrap();
        cx.update(|window, app| window.simulate_mouse_move(dark.center(), app));
        assert_eq!(hovered(cx), Some(ThemePreference::Dark));

        let system = cx.debug_bounds("settings-theme-system").unwrap();
        cx.update(|window, app| window.simulate_mouse_move(system.center(), app));
        assert_eq!(hovered(cx), Some(ThemePreference::System));

        // Leaving the control entirely clears the hover mark.
        let card = cx.debug_bounds("settings-appearance").unwrap();
        let away = gpui::point(card.left() + px(8.), card.top() + px(8.));
        cx.update(|window, app| window.simulate_mouse_move(away, app));
        assert_eq!(hovered(cx), None);
    }

    #[gpui::test]
    fn settings_theme_thumb_reversal_starts_from_current_offset(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        cx.update(|app| {
            crate::initialize_app(app);
            app.set_reduce_motion(false);
        });
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(profile.path().join("projects"), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        cx.refresh().unwrap();
        let trigger = cx.debug_bounds("settings").unwrap();
        cx.simulate_click(trigger.center(), Modifiers::none());
        cx.refresh().unwrap();
        cx.refresh().unwrap();

        // Follow system (index 2) is selected; slide toward Light (0),
        // then reverse toward Dark (1) half-way through the 200ms slide.
        // Ease-out cubic at t=0.5 is 0.875, so the thumb sits at
        // 2 - 2 * 0.875 = 0.25 when the reversal is captured.
        let light = cx.debug_bounds("settings-theme-light").unwrap();
        cx.simulate_click(light.center(), Modifiers::none());
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(100));
        let dark = cx.debug_bounds("settings-theme-dark").unwrap();
        cx.simulate_click(dark.center(), Modifiers::none());
        cx.update(|_, app| {
            let slide = library
                .read(app)
                .settings
                .theme_thumb_slide
                .expect("reversal starts a new slide");
            assert!(
                (slide.from - 0.25).abs() < 0.06,
                "slide starts at {}, expected near 0.25",
                slide.from
            );
            assert_eq!(slide.to, ThemePreference::Dark.index());
        });

        // Once settled, the slide is cleared and the thumb rests on Dark.
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(250));
        cx.update(|window, app| window.simulate_next_frame(app));
        cx.refresh().unwrap();
        cx.refresh().unwrap();
        cx.run_until_parked();
        cx.update(|_, app| {
            assert!(library.read(app).settings.theme_thumb_slide.is_none());
        });
        assert_eq!(cx.debug_bounds("settings-theme-thumb").unwrap(), dark);
    }

    #[gpui::test]
    fn settings_theme_tab_reaches_selected_segment_and_skips_unselected(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        cx.update(|app| {
            crate::initialize_app(app);
            app.set_reduce_motion(true);
        });
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(profile.path().join("projects"), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        cx.refresh().unwrap();
        let trigger = cx.debug_bounds("settings").unwrap();
        cx.simulate_click(trigger.center(), Modifiers::none());
        cx.refresh().unwrap();
        cx.refresh().unwrap();

        let focused_segment = |cx: &mut VisualTestContext| {
            cx.update(|window, app| {
                let settings = &library.read(app).settings;
                THEME_PREFERENCES.iter().copied().find(|preference| {
                    settings.theme_focuses[preference.index()].is_focused(window)
                })
            })
        };
        // Tab (never window.focus) until a theme segment takes focus;
        // only the selected segment (Follow system here) may be visited.
        let mut visited = Vec::new();
        for _ in 0..48 {
            cx.simulate_keystrokes("tab");
            cx.refresh().unwrap();
            if let Some(preference) = focused_segment(cx) {
                visited.push(preference);
                break;
            }
        }
        assert_eq!(visited, vec![ThemePreference::System]);
        // The next Tab leaves the segmented control again.
        cx.simulate_keystrokes("tab");
        cx.refresh().unwrap();
        assert_eq!(focused_segment(cx), None);
    }

    #[gpui::test]
    fn settings_theme_transition_tick_reports_settled_once(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        cx.update(|app| {
            crate::initialize_app(app);
            app.set_reduce_motion(true);
        });
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(profile.path().join("projects"), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        cx.refresh().unwrap();
        let trigger = cx.debug_bounds("settings").unwrap();
        cx.simulate_click(trigger.center(), Modifiers::none());
        cx.refresh().unwrap();
        cx.refresh().unwrap();

        let dark = cx.debug_bounds("settings-theme-dark").unwrap();
        cx.simulate_click(dark.center(), Modifiers::none());
        cx.refresh().unwrap();
        cx.update(|_, app| {
            assert!(!crate::palette::theme_transition_active(app));
            assert_eq!(Theme::global(app).mode, gpui_component::ThemeMode::Dark);
        });

        // With motion enabled, switching to Light starts a cross-fade
        // whose gpui_component colors begin at the dark palette.
        cx.update(|_, app| app.set_reduce_motion(false));
        let light = cx.debug_bounds("settings-theme-light").unwrap();
        cx.simulate_click(light.center(), Modifiers::none());
        let first = cx.update(|_, app| crate::palette::advance_theme_transition(app, true));
        assert!(first.animating && !first.settled);
        cx.update(|_, app| {
            assert!(crate::palette::theme_transition_active(app));
            assert_eq!(
                Theme::global(app).background,
                rgb(Palette::dark().surface).into()
            );
        });

        // Past the duration, the next tick settles exactly once and
        // restores the exact target theme.
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(250));
        let settled = cx.update(|_, app| crate::palette::advance_theme_transition(app, true));
        assert!(settled.settled && !settled.animating);
        cx.update(|_, app| {
            assert!(!crate::palette::theme_transition_active(app));
            assert_eq!(
                library.read(app).settings.theme_preference,
                ThemePreference::Light
            );
            assert_eq!(Theme::global(app).mode, gpui_component::ThemeMode::Light);
            assert_eq!(
                Theme::global(app).background,
                rgb(Palette::light().surface).into()
            );
            assert_eq!(Palette::for_theme(app), Palette::light());
        });
        let after = cx.update(|_, app| crate::palette::advance_theme_transition(app, true));
        assert!(!after.settled && !after.animating);
    }

    #[gpui::test]
    fn settings_theme_card_has_no_frame_zero_flash(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        cx.update(|app| {
            crate::initialize_app(app);
            app.set_reduce_motion(true);
        });
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(profile.path().join("projects"), window, cx));
            Root::new(view, window, cx)
        });
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        cx.refresh().unwrap();

        // Settle on Dark first (reduced motion: exact and instant).
        cx.update(|window, app| {
            crate::palette::set_theme_preference(
                app,
                Some(window),
                ThemePreference::Dark,
                gpui_component::ThemeMode::Light,
            );
        });
        cx.update(|_, app| {
            assert_eq!(Palette::for_theme(app).card, Palette::dark().card);
        });

        // Switching to Light with motion enabled starts at the dark card
        // color on frame 0 (no flash to the light card), then lerps.
        cx.update(|_, app| app.set_reduce_motion(false));
        cx.update(|window, app| {
            crate::palette::set_theme_preference(
                app,
                Some(window),
                ThemePreference::Light,
                gpui_component::ThemeMode::Dark,
            );
        });
        cx.update(|_, app| {
            assert!(crate::palette::theme_transition_active(app));
            assert_eq!(
                Palette::for_theme(app).card,
                Palette::dark().card,
                "frame 0 must start from the dark card color"
            );
        });
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(100));
        cx.update(|_, app| {
            let card = Palette::for_theme(app).card;
            let channel = (card >> 16) & 0xff;
            assert!(
                channel > 0x0a && channel < 0xfa,
                "card {card:#x} should be mid-fade"
            );
        });
    }

    #[gpui::test]
    fn settings_theme_enter_selects_focused_segment_without_closing(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        cx.update(|app| {
            crate::initialize_app(app);
            app.set_reduce_motion(true);
        });
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(profile.path().join("projects"), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        cx.refresh().unwrap();
        let trigger = cx.debug_bounds("settings").unwrap();
        cx.simulate_click(trigger.center(), Modifiers::none());
        cx.refresh().unwrap();
        cx.refresh().unwrap();

        // Focus Dark without selecting it; Shift+Right is not a
        // selection shortcut and must leave the preference alone.
        cx.update(|window, app| {
            let focus = library.read(app).settings.theme_focuses[1].clone();
            window.focus(&focus, app);
        });
        cx.refresh().unwrap();
        cx.simulate_keystrokes("shift-right");
        cx.refresh().unwrap();
        cx.update(|_, app| {
            assert_eq!(
                crate::palette::theme_preference(app),
                ThemePreference::System
            );
        });
        assert!(cx.debug_bounds("settings-dialog").is_some());

        // Enter selects the focused segment. Before the key-context
        // action, the dialog layer's Confirm action dispatched first
        // and closed Settings instead.
        cx.simulate_keystrokes("enter");
        cx.refresh().unwrap();
        cx.update(|_, app| {
            assert_eq!(crate::palette::theme_preference(app), ThemePreference::Dark);
            assert_eq!(
                library.read(app).settings.theme_preference,
                ThemePreference::Dark
            );
        });
        assert!(cx.debug_bounds("settings-dialog").is_some());

        // Enter on the already-selected segment is a no-op, not a close.
        cx.simulate_keystrokes("enter");
        cx.refresh().unwrap();
        cx.update(|_, app| {
            assert_eq!(crate::palette::theme_preference(app), ThemePreference::Dark);
        });
        assert!(cx.debug_bounds("settings-dialog").is_some());
    }

    #[gpui::test]
    fn settings_tab_buttons_show_keyboard_focus(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        cx.update(|app| {
            crate::initialize_app(app);
            app.set_reduce_motion(true);
        });
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(profile.path().join("projects"), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        cx.refresh().unwrap();
        let trigger = cx.debug_bounds("settings").unwrap();
        cx.simulate_click(trigger.center(), Modifiers::none());
        cx.refresh().unwrap();
        cx.refresh().unwrap();

        // Tab (never window.focus) until the General tab takes focus.
        let mut focused = false;
        for _ in 0..48 {
            cx.simulate_keystrokes("tab");
            cx.refresh().unwrap();
            focused = cx
                .update(|window, app| library.read(app).settings.general_focus.is_focused(window));
            if focused {
                break;
            }
        }
        assert!(focused, "Tab never reached the General tab button");
        cx.refresh().unwrap();
        let tab = cx.debug_bounds("settings-tab-general").unwrap();
        cx.update(|window, app| {
            let scaled = tab.scale(window.scale_factor());
            let focus = gpui::Hsla::from(rgb(Palette::for_theme(app).focus));
            assert!(
                window.painted_quads().iter().any(|quad| {
                    quad.border_color == focus
                        && quad.bounds.intersect(&scaled).size.width
                            > px(0.).scale(window.scale_factor())
                        && quad.bounds.intersect(&scaled).size.height
                            > px(0.).scale(window.scale_factor())
                }),
                "focused tab button paints no focus border: {tab:?}"
            );
        });
    }

    #[gpui::test]
    fn settings_opencode_install_completion_moves_focus_to_title_picker(cx: &mut TestAppContext) {
        if !opencode_install_supported() {
            return;
        }
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        cx.update(|app| {
            crate::initialize_app(app);
            app.set_reduce_motion(true);
        });
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(profile.path().join("projects"), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        cx.update(|window, app| {
            library.update(app, |library, cx| {
                library.open_settings(window, cx);
                library.settings.opencode_installed = false;
                cx.notify();
            });
        });
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("settings-opencode-install").is_some());

        cx.update(|window, app| {
            library.update(app, |library, cx| {
                let focus = library.settings.opencode_install_focus.clone();
                window.focus(&focus, cx);
                library.finish_opencode_install(Ok(()), window, cx);
            });
        });
        cx.refresh().unwrap();
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("settings-opencode-install").is_none());
        cx.update(|window, app| {
            let settings = &library.read(app).settings;
            assert!(
                settings
                    .title_controls
                    .as_ref()
                    .unwrap()
                    .focus()
                    .is_focused(window),
                "focus must move on when the Install button unmounts"
            );
        });
    }

    #[gpui::test]
    fn settings_keybinds_clear_controls_are_keyboard_operable(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        use gpui::Focusable as _;

        let profile = tempfile::tempdir().unwrap();
        cx.update(|app| {
            crate::initialize_app(app);
            app.set_reduce_motion(true);
        });
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(profile.path().join("projects"), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        cx.refresh().unwrap();
        let trigger = cx.debug_bounds("settings").unwrap();
        cx.simulate_click(trigger.center(), Modifiers::none());
        cx.refresh().unwrap();
        let keybinds_tab = cx.debug_bounds("settings-tab-keybinds").unwrap();
        cx.simulate_click(keybinds_tab.center(), Modifiers::none());
        cx.refresh().unwrap();
        let filter = cx.debug_bounds("settings-keybinds-filter").unwrap();
        cx.simulate_click(filter.center(), Modifiers::none());
        cx.refresh().unwrap();
        let assert_input_focused = |cx: &mut VisualTestContext| {
            cx.update(|window, app| {
                let query = library.read(app).settings.keybinds_query.clone();
                assert!(query.read(app).focus_handle(app).is_focused(window));
            });
        };
        assert_input_focused(cx);

        // Both the pinned × and the empty state's Clear filter button are
        // reachable by Tab and handle Enter and Space without closing
        // Settings, returning focus to the filter input.
        for key in ["enter", "space"] {
            cx.simulate_input("reopen");
            cx.refresh().unwrap();
            assert!(cx.debug_bounds("settings-keybinds-clear").is_some());
            cx.simulate_keystrokes("tab");
            cx.refresh().unwrap();
            cx.update(|window, app| {
                assert!(
                    library
                        .read(app)
                        .settings
                        .keybinds_clear_focus
                        .is_focused(window)
                );
            });
            cx.simulate_keystrokes(key);
            cx.refresh().unwrap();
            assert!(cx.debug_bounds("dialog-0").is_some());
            assert_input_focused(cx);
            cx.update(|_, app| {
                assert!(
                    library
                        .read(app)
                        .settings
                        .keybinds_query
                        .read(app)
                        .value()
                        .is_empty()
                );
            });

            cx.simulate_input("zzzz");
            cx.refresh().unwrap();
            assert!(cx.debug_bounds("settings-keybinds-clear-filter").is_some());
            cx.simulate_keystrokes("tab");
            cx.refresh().unwrap();
            cx.simulate_keystrokes("tab");
            cx.refresh().unwrap();
            cx.update(|window, app| {
                assert!(
                    library
                        .read(app)
                        .settings
                        .keybinds_empty_clear_focus
                        .is_focused(window)
                );
            });
            cx.simulate_keystrokes(key);
            cx.refresh().unwrap();
            assert!(cx.debug_bounds("dialog-0").is_some());
            assert!(cx.debug_bounds("settings-keybind-project.new").is_some());
            assert_input_focused(cx);
            cx.update(|_, app| {
                assert!(
                    library
                        .read(app)
                        .settings
                        .keybinds_query
                        .read(app)
                        .value()
                        .is_empty()
                );
            });
        }
    }

    #[gpui::test]
    fn settings_theme_hover_clears_when_switching_to_keybinds(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        cx.update(|app| {
            crate::initialize_app(app);
            app.set_reduce_motion(true);
        });
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(profile.path().join("projects"), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        cx.refresh().unwrap();
        let trigger = cx.debug_bounds("settings").unwrap();
        cx.simulate_click(trigger.center(), Modifiers::none());
        cx.refresh().unwrap();
        cx.refresh().unwrap();

        let dark = cx.debug_bounds("settings-theme-dark").unwrap();
        cx.update(|window, app| window.simulate_mouse_move(dark.center(), app));
        cx.refresh().unwrap();
        cx.update(|_, app| {
            assert_eq!(
                library.read(app).settings.dialog_contents().theme_hovered,
                Some(ThemePreference::Dark)
            );
        });

        // Keyboard-switching tabs unmounts the appearance row without
        // a hover-leave event; the hovered mark must not survive it.
        cx.update(|window, app| {
            let focus = library.read(app).settings.general_focus.clone();
            window.focus(&focus, app);
        });
        cx.refresh().unwrap();
        cx.simulate_keystrokes("right");
        cx.refresh().unwrap();
        cx.update(|_, app| {
            let settings = &library.read(app).settings;
            assert_eq!(settings.active_tab, SettingsTab::Keybinds);
            assert_eq!(settings.dialog_contents().theme_hovered, None);
        });
    }

    #[gpui::test]
    fn settings_enter_on_check_updates_and_keybinds_filter_keeps_dialog_open(
        cx: &mut TestAppContext,
    ) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        use gpui::{KeyUpEvent, Keystroke};

        let profile = tempfile::tempdir().unwrap();
        cx.update(|app| {
            crate::initialize_app(app);
            app.set_reduce_motion(true);
        });
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(profile.path().join("projects"), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        cx.update(|window, app| {
            library.update(app, |library, cx| {
                library.open_settings_fixture(SettingsFixture::Connected, window, cx);
            });
        });
        cx.refresh().unwrap();
        cx.refresh().unwrap();

        let press_enter = |cx: &mut VisualTestContext| {
            let os = cx.update(|_, cx| cx.platform_info().os);
            let keystroke = Keystroke::parse_with_os("enter", os).unwrap();
            cx.simulate_event(KeyDownEvent {
                keystroke: keystroke.clone(),
                is_held: false,
                prefer_character_input: false,
            });
            cx.simulate_event(KeyUpEvent { keystroke });
            cx.refresh().unwrap();
        };

        // Focused settings_button ("Check for updates") must not close
        // Settings via dialog Confirm on Enter.
        cx.update(|window, app| {
            let check_focus = {
                let settings = &library.read(app).settings;
                assert!(settings.updater.is_none());
                settings.check_focus.clone()
            };
            window.focus(&check_focus, app);
        });
        cx.refresh().unwrap();
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("check-updates").is_some());
        press_enter(cx);
        assert!(cx.debug_bounds("dialog-0").is_some());
        assert!(cx.debug_bounds("settings-dialog").is_some());
        cx.update(|window, app| {
            let settings = &library.read(app).settings;
            assert!(settings.dialog_open());
            assert!(settings.check_focus.is_focused(window));
        });

        // Switch to Keybinds and focus the filter input: pressing Enter
        // propagates from the single-line Input and must not close
        // Settings (both when empty and with a query).
        let keybinds_tab = cx.debug_bounds("settings-tab-keybinds").unwrap();
        cx.simulate_click(keybinds_tab.center(), Modifiers::none());
        cx.refresh().unwrap();
        let filter = cx.debug_bounds("settings-keybinds-filter").unwrap();
        cx.simulate_click(filter.center(), Modifiers::none());
        cx.refresh().unwrap();
        let assert_filter_open = |cx: &mut VisualTestContext, expected: &str| {
            assert!(cx.debug_bounds("dialog-0").is_some());
            assert!(cx.debug_bounds("settings-dialog").is_some());
            cx.update(|window, app| {
                let settings = &library.read(app).settings;
                assert!(settings.dialog_open());
                assert_eq!(settings.active_tab, SettingsTab::Keybinds);
                assert_eq!(settings.keybinds_query.read(app).value(), expected);
                assert!(
                    settings
                        .keybinds_query
                        .read(app)
                        .focus_handle(app)
                        .is_focused(window)
                );
            });
        };
        assert_filter_open(cx, "");
        cx.simulate_keystrokes("enter");
        cx.refresh().unwrap();
        assert_filter_open(cx, "");

        cx.simulate_input("reopen");
        cx.refresh().unwrap();
        cx.simulate_keystrokes("enter");
        cx.refresh().unwrap();
        assert_filter_open(cx, "reopen");

        // Enter still reaches inner controls such as the header close
        // button rather than being swallowed by an unconditional veto.
        cx.update(|window, app| {
            let focus = library.read(app).settings.close_focus.clone();
            window.focus(&focus, app);
        });
        cx.refresh().unwrap();
        press_enter(cx);
        cx.update(|_, app| {
            assert!(!library.read(app).settings.dialog_open());
        });
        assert!(cx.debug_bounds("settings-dialog").is_none());
    }

    #[gpui::test]
    fn settings_button_enter_activates_on_click_inside_settings_dialog(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        use gpui::{KeyUpEvent, Keystroke};

        struct MockHost;
        impl Render for MockHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().size_full()
            }
        }

        cx.update(|app| {
            crate::initialize_app(app);
            app.set_reduce_motion(true);
        });
        let (_, cx) = cx.add_window_view(|window, cx| {
            let host = cx.new(|_| MockHost);
            Root::new(host, window, cx)
        });
        cx.simulate_resize(gpui::size(px(800.), px(600.)));
        cx.refresh().unwrap();

        let clicks = Rc::new(Cell::new(0));
        let button_focus = cx.update(|_, app| app.focus_handle().tab_stop(true));
        cx.update(|window, app| {
            let focus = button_focus.clone();
            let count = clicks.clone();
            window.open_dialog(app, move |dialog, _, app| {
                let focus = focus.clone();
                let count = count.clone();
                let palette = Palette::for_theme(app);
                dialog
                    .close_button(false)
                    .on_ok(|_, _, _| false)
                    .content(move |content, _, _| {
                        let focus = focus.clone();
                        let count = count.clone();
                        let button = settings_button("mock-settings-button", palette)
                            .label("Check for updates")
                            .track_focus(&focus)
                            .on_click(move |_, _, _| count.set(count.get() + 1));
                        content.child(div().key_context("RefractSettingsDialog").child(button))
                    })
            });
        });
        cx.refresh().unwrap();
        cx.update(|window, app| window.focus(&button_focus, app));
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("dialog-0").is_some());
        assert!(cx.debug_bounds("mock-settings-button").is_some());

        let os = cx.update(|_, cx| cx.platform_info().os);
        let keystroke = Keystroke::parse_with_os("enter", os).unwrap();
        cx.simulate_event(KeyDownEvent {
            keystroke: keystroke.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        cx.simulate_event(KeyUpEvent { keystroke });
        cx.refresh().unwrap();

        assert_eq!(clicks.get(), 1);
        assert!(cx.debug_bounds("dialog-0").is_some());
        cx.update(|window, _| assert!(button_focus.is_focused(window)));
    }
}
