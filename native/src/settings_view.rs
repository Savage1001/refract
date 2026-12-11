#[path = "settings_title_model.rs"]
pub(crate) mod title_model;

use super::{Library, Navigation, Palette, deleted_projects_view::recovery_button};
use crate::account_settings_view::{AccountControls, AccountSection};
use gpui::{
    AnyElement, Context, Entity, FocusHandle, FontWeight, KeyDownEvent, Pixels, ScrollHandle,
    SharedString, Size, Subscription, Task, TestSupportExt as _, WeakEntity, Window, div, point,
    prelude::*, px, rgb, svg,
};
use gpui_component::{
    WindowExt,
    dialog::{DialogEntrance, DialogTitle},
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
    profile_path::Profile,
    provider_error::ProviderError,
};
use std::{
    cell::Cell,
    path::Path,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

const DISABLED: &str =
    "Automatic updates are available in the installed Windows and Apple Silicon macOS apps.";
const INSTALL_UPDATE: &str = if cfg!(target_os = "macos") {
    "Install update"
} else {
    "Restart to update"
};
const TRACK_DESCRIPTION: &str = "Stable receives stable releases. Pre-release receives the newest pre-release or stable version. Updates are checked every 10 minutes and download automatically.";
const DIALOG_PADDING: Pixels = px(28.);
const SCROLLBAR_GUTTER: Pixels = px(10.);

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

#[derive(Clone, Copy, PartialEq)]
enum AntigravityAction {
    SignIn,
    SignOut,
}

pub(super) struct SettingsView {
    pub(crate) profile: Profile,
    pub(crate) title_controls: Option<title_model::Controls>,
    pub(super) account: AccountControls,
    antigravity_sign_in_focus: FocusHandle,
    antigravity_work: Option<Arc<AtomicBool>>,
    antigravity_refresh: Option<Arc<AtomicBool>>,
    antigravity_refresh_pending: bool,
    antigravity_signed_in: Option<bool>,
    antigravity_status: Option<String>,
    opencode_install_focus: FocusHandle,
    opencode_work: Option<Arc<AtomicBool>>,
    opencode_installed: bool,
    opencode_error: Option<String>,
    track: UpdateTrack,
    track_select: Entity<SelectState<Vec<TrackChoice>>>,
    _track_subscription: Subscription,
    open_focus: FocusHandle,
    close_focus: FocusHandle,
    check_focus: FocusHandle,
    restart_focus: FocusHandle,
    install_version: String,
    message: String,
    error: Option<String>,
    downloading: Option<u8>,
    updater: Option<DesktopUpdater>,
    prepared: Option<PreparedUpdate>,
    work: Option<UpdateWork>,
    save: Option<Task<()>>,
    dialog_is_open: bool,
}

/// Transient render projection of [`SettingsView`], built fresh from live
/// state for each dialog render. It is never stored or synced.
struct SettingsDialog {
    account: AccountSection,
    antigravity_sign_in_focus: FocusHandle,
    antigravity_busy: bool,
    antigravity_signed_in: Option<bool>,
    antigravity_status: Option<String>,
    opencode_install_focus: FocusHandle,
    opencode_busy: bool,
    opencode_installed: bool,
    opencode_error: Option<String>,
    titles: Option<title_model::Fields>,
    track_select: Entity<SelectState<Vec<TrackChoice>>>,
    close_focus: FocusHandle,
    check_focus: FocusHandle,
    restart_focus: FocusHandle,
    status: String,
    error: Option<String>,
    downloading: Option<u8>,
    track_saving: bool,
    check_available: bool,
    restart_visible: bool,
    restart_available: bool,
}

struct SettingsScroll {
    handle: ScrollHandle,
    viewport: Cell<Option<Size<Pixels>>>,
    focused_edge: Cell<Option<ScrollEdge>>,
    account_focus: FocusHandle,
}

#[derive(Clone, Copy, PartialEq)]
enum ScrollEdge {
    Top,
    Antigravity,
    OpenCode,
    Bottom,
}

impl SettingsScroll {
    fn contents(
        &self,
        settings: &SettingsDialog,
        library: WeakEntity<Library>,
        width: Pixels,
        palette: Palette,
        window: &Window,
    ) -> AnyElement {
        let focused_edge = if self.account_focus.is_focused(window) {
            Some(ScrollEdge::Top)
        } else if settings.antigravity_sign_in_focus.is_focused(window) {
            Some(ScrollEdge::Antigravity)
        } else if settings.opencode_install_focus.is_focused(window) {
            Some(ScrollEdge::OpenCode)
        } else if [
            &settings.close_focus,
            &settings.check_focus,
            &settings.restart_focus,
        ]
        .into_iter()
        .any(|focus| focus.is_focused(window))
        {
            Some(ScrollEdge::Bottom)
        } else {
            None
        };
        let focus_changed = self.focused_edge.replace(focused_edge) != focused_edge;
        if focus_changed {
            match focused_edge {
                Some(ScrollEdge::Top) => self.handle.set_offset(point(px(0.), px(0.))),
                Some(ScrollEdge::Bottom) => self.handle.scroll_to_bottom(),
                Some(ScrollEdge::Antigravity | ScrollEdge::OpenCode) | None => {}
            }
        }

        let viewport = window.viewport_size();
        let unchanged_viewport = self.viewport.replace(Some(viewport)) == Some(viewport);
        let reserve_gutter =
            !cfg!(target_os = "macos") && unchanged_viewport && self.handle.max_offset().y > px(0.);
        let gutter = if reserve_gutter {
            SCROLLBAR_GUTTER
        } else {
            px(0.)
        };
        let content_width = (width - DIALOG_PADDING * 2. - px(2.) - gutter).max(px(0.));
        // Apply the height limit below the dialog surface, which owns its own maximum size.
        let max_height = (viewport.height * 0.85 - px(2.)).max(px(0.));
        let measured = self.handle.clone();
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
                    .w_full()
                    .max_h(max_height)
                    .flex()
                    .flex_col()
                    .overflow_y_scroll()
                    .track_scroll(&self.handle)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_none()
                            .gap(px(24.))
                            .p(DIALOG_PADDING)
                            .pr(DIALOG_PADDING + gutter)
                            .child(DialogTitle::new().child(crate::dialog_title("Settings")))
                            .child(settings.contents(
                                library,
                                palette,
                                content_width,
                                focus_changed.then_some(focused_edge).flatten(),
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
                                    track.width(SCROLLBAR_GUTTER).bg(gpui::transparent_black())
                                })
                                .thumb(|thumb| {
                                    thumb
                                        .width(px(6.))
                                        .radius(px(3.))
                                        .bg(rgb(palette.input_border))
                                })
                        }),
                ),
            )
            .into_any_element()
    }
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
    pub(super) fn new(projects_dir: &Path, window: &mut Window, cx: &mut Context<Library>) -> Self {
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
        let updater = DesktopUpdater::installed(profile.dir());
        let account = AccountControls::new(profile.dir(), window, cx);
        let message = if updater.is_some() {
            "Updates are checked every 10 minutes."
        } else {
            DISABLED
        };
        Self {
            profile,
            title_controls: None,
            account,
            antigravity_sign_in_focus: cx.focus_handle().tab_stop(true),
            antigravity_work: None,
            antigravity_refresh: None,
            antigravity_refresh_pending: false,
            antigravity_signed_in: None,
            antigravity_status: None,
            opencode_install_focus: cx.focus_handle().tab_stop(true),
            opencode_work: None,
            opencode_installed: false,
            opencode_error: None,
            track,
            track_select: selector,
            _track_subscription: subscription,
            open_focus: cx.focus_handle().tab_stop(true).tab_index(1),
            close_focus: cx.focus_handle().tab_stop(true),
            check_focus: cx.focus_handle().tab_stop(true),
            restart_focus: cx.focus_handle().tab_stop(true),
            install_version: installed_version().to_string(),
            message: message.to_owned(),
            error: None,
            downloading: None,
            updater,
            prepared: None,
            work: None,
            save: None,
            dialog_is_open: false,
        }
    }

    fn dialog_contents(&self) -> SettingsDialog {
        let busy = self.save.is_some() || self.work.is_some();
        SettingsDialog {
            account: self.account.section(),
            antigravity_sign_in_focus: self.antigravity_sign_in_focus.clone(),
            antigravity_busy: self.antigravity_work.is_some(),
            antigravity_signed_in: self.antigravity_signed_in,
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
            close_focus: self.close_focus.clone(),
            check_focus: self.check_focus.clone(),
            restart_focus: self.restart_focus.clone(),
            status: format!("Installed: {}. {}", self.install_version, self.message),
            error: self.error.clone(),
            downloading: self.downloading,
            track_saving: self.save.is_some(),
            check_available: !busy,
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
        if let Some(cancel) = &self.antigravity_work {
            cancel.store(true, Ordering::Relaxed);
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
            && !self.account.busy()
            && self.antigravity_work.is_none()
            && self.antigravity_refresh.is_none()
            && self.opencode_work.is_none()
    }
}

impl SettingsDialog {
    fn contents(
        &self,
        library: WeakEntity<Library>,
        palette: Palette,
        width: Pixels,
        reveal: Option<ScrollEdge>,
        scroll: &ScrollHandle,
    ) -> AnyElement {
        let antigravity = library.clone();
        let antigravity_connected = self.antigravity_signed_in == Some(true);
        let antigravity_action = (!self.antigravity_busy).then(|| {
            let (id, label) = if antigravity_connected {
                ("settings-antigravity-sign-out", "Sign out")
            } else {
                ("settings-antigravity-sign-in", "Sign in with Google")
            };
            let action = settings_action(
                id,
                label,
                &self.antigravity_sign_in_focus,
                palette,
                false,
                true,
                move |window, app| {
                    let _ = antigravity.update(app, |library, cx| {
                        let action = if antigravity_connected {
                            AntigravityAction::SignOut
                        } else {
                            AntigravityAction::SignIn
                        };
                        library.update_antigravity_connection(action, window, cx);
                    });
                },
            );
            settings_action_row(
                action,
                (reveal == Some(ScrollEdge::Antigravity)).then(|| scroll.clone()),
            )
        });
        let check = library.clone();
        let restart = library.clone();
        div()
            .w(width)
            .flex()
            .flex_col()
            .gap(px(8.))
            .debug_selector(|| "settings-dialog".into())
            .child(self.account.contents(library.clone(), palette, width))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .child("Antigravity connection"),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .line_height(px(18.))
                            .min_h(px(36.))
                            .child(match self.antigravity_signed_in {
                                Some(true) => "Connected through the installed Antigravity CLI. Signing out disconnects the shared Antigravity account.",
                                Some(false) => {
                                    "Sign in with Google or use the Antigravity CLI to connect."
                                }
                                None => "Refract connects through the installed Antigravity CLI.",
                            }),
                    )
                    .child(div().min_h(px(36.)).children(antigravity_action))
                    .children(
                        self.antigravity_status
                            .clone()
                            .map(|status| div().text_size(px(12.)).child(status)),
                    ),
            )
            .child(self.opencode_section(
                library.clone(),
                palette,
                (reveal == Some(ScrollEdge::OpenCode)).then(|| scroll.clone()),
            ))
            .children(
                self.titles
                    .clone()
                    .map(|fields| fields.contents(library.clone(), palette, width)),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .line_height(px(18.))
                    .font_weight(FontWeight::MEDIUM)
                    .child("Update track"),
            )
            .child(settings_select(
                "settings-update-track",
                "Update track",
                &self.track_select,
                palette,
                width,
                self.track_saving,
            ))
            .child(
                div()
                    .mt(px(4.))
                    .text_size(px(13.))
                    .line_height(px(20.8))
                    .text_color(rgb(palette.muted))
                    .child(TRACK_DESCRIPTION),
            )
            .child(
                div()
                    .mt(px(5.))
                    .text_size(px(13.))
                    .line_height(px(20.8))
                    .text_color(rgb(palette.muted))
                    .child(self.status.clone()),
            )
            .when_some(self.error.clone(), |view, error| {
                view.child(div().text_color(rgb(palette.warning)).child(error))
            })
            .when_some(self.downloading, |view, percent| {
                view.child(
                    div()
                        .flex()
                        .gap(px(8.))
                        .items_center()
                        .child(
                            div()
                                .flex_1()
                                .h(px(6.))
                                .rounded_md()
                                .bg(rgb(palette.selection))
                                .child(
                                    div()
                                        .h_full()
                                        .w(gpui::relative(f32::from(percent) / 100.))
                                        .rounded_md()
                                        .bg(rgb(palette.focus)),
                                ),
                        )
                        .child(div().text_size(px(13.)).child(format!("{percent}%"))),
                )
            })
            .child(
                div()
                    .debug_selector(|| "settings-actions".into())
                    .flex()
                    .flex_wrap()
                    .justify_end()
                    .gap(px(6.))
                    .mt(px(16.))
                    .pt(px(16.))
                    .border_t_1()
                    .border_color(rgb(palette.border))
                    .when(self.restart_visible, |actions| {
                        actions.child(settings_action(
                            "restart-update",
                            INSTALL_UPDATE,
                            &self.restart_focus,
                            palette,
                            true,
                            self.restart_available,
                            move |window, app| {
                                let _ = restart.update(app, |library, cx| {
                                    library.restart_for_update(window, cx)
                                });
                            },
                        ))
                    })
                    .child(settings_action(
                        "check-updates",
                        "Check for updates",
                        &self.check_focus,
                        palette,
                        false,
                        self.check_available,
                        move |window, app| {
                            let _ =
                                check.update(app, |library, cx| library.check_updates(window, cx));
                        },
                    ))
                    .child(settings_action(
                        "close-settings",
                        "Close",
                        &self.close_focus,
                        palette,
                        false,
                        true,
                        move |window, app| {
                            let _ = library.update(app, |library, cx| {
                                window.close_dialog(cx);
                                library.settings_closed(window, cx);
                            });
                        },
                    )),
            )
            .into_any_element()
    }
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
        .h(px(36.))
        .flex_none()
        .child(
            Select::new(state)
                .when(!disabled, |select| select.cursor_pointer())
                .accessibility_label(label)
                .w(width)
                .h(px(36.))
                .pl(px(14.))
                .pr(px(3.))
                .text_size(px(13.))
                .text_color(rgb(palette.text))
                .bg(rgb(palette.surface))
                .border_color(rgb(palette.form_border))
                .disabled(disabled),
        )
}

fn settings_action(
    id: &'static str,
    label: &'static str,
    focus: &FocusHandle,
    palette: Palette,
    primary: bool,
    enabled: bool,
    activate: impl Fn(&mut Window, &mut gpui::App) + Clone + 'static,
) -> impl IntoElement {
    recovery_button(id, label, focus, palette, enabled, activate)
        .debug_selector(move || id.into())
        .flex()
        .items_center()
        .justify_center()
        .min_w(px(76.))
        .h(px(36.))
        .text_size(px(12.))
        .line_height(px(18.))
        .border_color(rgb(palette.input_border))
        .when(primary, |button| {
            button
                .bg(rgb(palette.accent))
                .border_color(rgb(palette.accent))
                .text_color(rgb(0xffffff))
                .font_weight(FontWeight::SEMIBOLD)
                .focus(move |style| style.border_color(rgb(palette.text)))
                .when(!enabled, |button| button.opacity(0.45))
                .when(enabled, |button| {
                    button.hover(move |style| style.bg(rgb(palette.accent_hover)))
                })
        })
}

fn settings_action_row(action: impl IntoElement, scroll: Option<ScrollHandle>) -> impl IntoElement {
    div().child(action).when_some(scroll, |row, scroll| {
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
            if delta != px(0.) {
                let offset = scroll.offset();
                let y = (offset.y + delta).clamp(-scroll.max_offset().y, px(0.));
                scroll.set_offset(point(offset.x, y));
                window.defer(app, |window, _| window.refresh());
            }
        })
    })
}

impl SettingsDialog {
    fn opencode_section(
        &self,
        library: WeakEntity<Library>,
        palette: Palette,
        scroll: Option<ScrollHandle>,
    ) -> impl IntoElement {
        let supported = opencode_install_supported();
        let status = if self.opencode_installed {
            Some("OpenCode is installed.")
        } else if !supported {
            Some("Automatic installation is unavailable on this platform.")
        } else {
            self.opencode_error.as_deref()
        };
        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(div().font_weight(FontWeight::MEDIUM).child("OpenCode CLI"))
            .text_size(px(12.))
            .children(status.map(|status| div().child(status.to_owned())))
            .when(supported && !self.opencode_installed, |section| {
                let action = settings_action(
                    "settings-opencode-install",
                    if self.opencode_busy {
                        "Installing OpenCode…"
                    } else {
                        "Install OpenCode"
                    },
                    &self.opencode_install_focus,
                    palette,
                    false,
                    !self.opencode_busy,
                    move |window, app| {
                        let _ = library.update(app, |library, cx| {
                            library.install_opencode(window, cx);
                        });
                    },
                );
                section.child(settings_action_row(action, scroll))
            })
    }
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
                library.settings.opencode_work = None;
                match result {
                    Ok(()) => library.settings.opencode_installed = true,
                    Err(error) => {
                        library.settings.opencode_error =
                            Some(format!("Could not install OpenCode. {error}"));
                    }
                }
                library.resume_navigation(window, cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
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
            match discover_antigravity_cli() {
                Ok(cli) => cli.is_signed_in(&cwd, &job_cancel),
                Err(_) => Err(ProviderError::other(
                    "Sign in to download and install the Antigravity CLI.",
                )),
            }
        });
        cx.spawn_in(window, async move |library, cx| {
            let result = probe.await;
            let _ = library.update_in(cx, |library, window, cx| {
                library.settings.antigravity_refresh = None;
                if !cancel.load(Ordering::Relaxed) {
                    let (signed_in, status) = match result {
                        Ok(signed_in) => (Some(signed_in), None),
                        Err(error) => (None, Some(error.message().to_owned())),
                    };
                    if library.settings.antigravity_signed_in != signed_in
                        || library.settings.antigravity_status != status
                    {
                        library.settings.antigravity_signed_in = signed_in;
                        library.settings.antigravity_status = status;
                        cx.notify();
                    }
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
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.preparing_exit() || self.settings.antigravity_work.is_some() {
            return;
        }
        if let Some(cancel) = &self.settings.antigravity_refresh {
            cancel.store(true, Ordering::Relaxed);
        }
        let cli = discover_antigravity_cli().ok();
        if cli.is_none() && action != AntigravityAction::SignIn {
            self.settings.antigravity_signed_in = None;
            self.settings.antigravity_status =
                Some("Sign in to download and install the Antigravity CLI.".into());
            cx.notify();
            return;
        }
        let cwd = self.settings.profile.dir().to_owned();
        let cancel = Arc::new(AtomicBool::new(false));
        let job_cancel = cancel.clone();
        self.settings.antigravity_signed_in = None;
        self.settings.antigravity_work = Some(cancel);
        self.settings.antigravity_status = match action {
            AntigravityAction::SignIn if cli.is_none() => {
                Some("Downloading Antigravity CLI...".into())
            }
            AntigravityAction::SignIn => Some("Complete Google sign-in in your browser.".into()),
            AntigravityAction::SignOut => Some("Signing out of Antigravity...".into()),
        };
        let (progress, updates) = async_channel::bounded(8);
        let operation = cx.background_executor().spawn(async move {
            let cli = match cli {
                Some(cli) => cli,
                None => match install_antigravity_cli(&job_cancel, |message| {
                    let _ = progress.send_blocking(message);
                }) {
                    Ok(cli) => cli,
                    Err(error) => {
                        return (
                            Err(ProviderError::other(format!(
                                "Could not install Antigravity CLI. {error}"
                            ))),
                            None,
                        );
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
            match action_result {
                Ok(()) => (cli.is_signed_in(&cwd, &job_cancel), None),
                Err(error) => (
                    Err(error),
                    (action == AntigravityAction::SignOut).then_some(true),
                ),
            }
        });
        cx.spawn_in(window, async move |library, cx| {
            while let Ok(status) = updates.recv().await {
                let _ = library.update_in(cx, |library, _, cx| {
                    library.settings.antigravity_status = Some(status);
                    cx.notify();
                });
            }
            let (result, previous_connection) = operation.await;
            let _ = library.update_in(cx, |library, window, cx| {
                library.settings.antigravity_work = None;
                match result {
                    Ok(signed_in) => {
                        library.settings.antigravity_signed_in = Some(signed_in);
                        library.settings.antigravity_status = (signed_in
                            && action == AntigravityAction::SignOut)
                            .then(|| "The Antigravity CLI still reports a connection.".into());
                    }
                    Err(error) => {
                        library.settings.antigravity_signed_in = previous_connection;
                        library.settings.antigravity_status = Some(error.message().to_owned());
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

    fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.selection.is_some() || window.has_active_dialog(cx) {
            return;
        }
        self.dismiss_project_menu(cx);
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
        let owner = cx.weak_entity();
        self.settings.dialog_is_open = true;
        let account_focus = self.settings.account.focus_handle(cx);
        let scroll = Rc::new(SettingsScroll {
            handle: ScrollHandle::new(),
            viewport: Cell::new(None),
            focused_edge: Cell::new(None),
            account_focus: account_focus.clone(),
        });
        window.open_dialog(cx, move |dialog, window, app| {
            let close = owner.clone();
            let viewport = window.viewport_size();
            let width = (viewport.width - px(48.)).max(px(0.)).min(px(440.));
            let palette = Palette::for_theme(app);
            let scroll = scroll.clone();
            let body_owner = owner.clone();
            dialog
                .w(width)
                .centered()
                .entrance(DialogEntrance::Fade)
                .p_0()
                .rounded(px(12.))
                .bg(rgb(palette.surface))
                .border_color(rgb(palette.input_border))
                .close_button(false)
                .content(move |content, window, app| {
                    // Build the dialog projection from the live settings on
                    // every render; there is no stored copy to resync.
                    let dialog = body_owner
                        .upgrade()
                        .expect("the settings dialog owner is alive")
                        .read(app)
                        .settings
                        .dialog_contents();
                    content.gap_0().child(scroll.contents(
                        &dialog,
                        body_owner.clone(),
                        width,
                        palette,
                        window,
                    ))
                })
                .on_close(move |_, window, app| {
                    let _ = close.update(app, |library, cx| library.settings_closed(window, cx));
                })
        });
        window.focus(&account_focus, cx);
    }

    fn settings_closed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings.dialog_is_open = false;
        self.settings.title_controls = None;
        window.focus(&self.settings.open_focus, cx);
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
        let prepared = self.settings.prepared.take();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let (progress, updates) = async_channel::bounded(102);
        let operation = cx.background_executor().spawn(async move {
            let Some(candidate) = updater.check(track, &worker_cancel)? else {
                return Ok(None);
            };
            if prepared
                .as_ref()
                .is_some_and(|prepared| prepared.candidate() == &candidate)
            {
                return Ok(prepared);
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
                .map(Some)
        });
        self.settings.work = Some(UpdateWork {
            cancel,
            _task: cx.spawn_in(window, async move |library, cx| {
                while let Ok((label, percent)) = updates.recv().await {
                    let _ = library.update_in(cx, |library, _, cx| {
                        if let Some(label) = label {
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
                    settings.message = match result {
                        Ok(Some(update)) => {
                            let version = update.candidate().version().to_string();
                            settings.prepared = Some(update);
                            format!("{version} is ready. Click {INSTALL_UPDATE} to install it.")
                        }
                        Ok(None) => "You are up to date. Checking every 10 minutes.".into(),
                        Err(error) => format!("{error}. Updates will retry in 10 minutes."),
                    };
                    library.resume_navigation(window, cx);
                    cx.notify();
                });
            }),
        });
        cx.notify();
    }

    fn restart_for_update(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings.prepared.is_some() {
            self.request_navigation(Navigation::RestartForUpdate, window, cx);
        }
    }

    pub(super) fn launch_prepared_update(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(installer) = self.settings.prepared.take() else {
            return;
        };
        match installer.launch() {
            Ok(()) => window.remove_window(),
            Err(error) => {
                self.settings.message =
                    format!("Update did not finish: {error}. Check for updates to retry.");
                cx.notify();
            }
        }
    }
}

#[cfg(all(test, feature = "ui-tests"))]
mod tests {
    use super::*;
    use gpui::{Modifiers, ScrollDelta, ScrollEvent, TestAppContext};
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
        let check = cx.debug_bounds("check-updates").unwrap();
        cx.update(|window, app| window.simulate_mouse_move(check.center(), app));
        assert_eq!(
            cx.read(|app| app.debug_state()["windows"][0]["cursor_style"].clone()),
            serde_json::json!(gpui::CursorStyle::PointingHand),
        );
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
                library.settings.antigravity_signed_in = Some(true);
                library.open_settings(window, cx);

                // Inspect the dialog before the background result can be applied.
                let dialog = library.settings.dialog_contents();
                assert_eq!(dialog.antigravity_signed_in, Some(true));
                assert!(!dialog.antigravity_busy);
                assert!(dialog.antigravity_status.is_none());
            });
        });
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
        cx.update(|_, app| {
            library.update(app, |library, cx| library.save_title_settings(None, cx))
        });
        cx.simulate_keystrokes("escape");
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("model-menu").is_none());
        assert!(cx.debug_bounds("settings-dialog").is_some());
        let track = cx.debug_bounds("settings-update-track").unwrap();
        let dialog = cx.debug_bounds("settings-dialog").unwrap();
        assert_eq!(track.size.width, dialog.size.width);

        cx.simulate_resize(gpui::size(px(900.), px(650.)));
        cx.refresh().unwrap();
        cx.refresh().unwrap();
        let compact = cx.debug_bounds("dialog-0").unwrap();
        assert!((compact.center().y - px(325.)).abs() <= px(1.));
        assert!((compact.size.height - px(552.5)).abs() <= px(1.));
        let actions = cx.debug_bounds("settings-actions").unwrap();
        cx.simulate_event(ScrollEvent {
            position: compact.center(),
            delta: ScrollDelta::Pixels(point(px(0.), -compact.size.height)),
            ..ScrollEvent::default()
        });
        cx.refresh().unwrap();
        let scrolled = cx.debug_bounds("settings-actions").unwrap();
        assert!(scrolled.top() < actions.top() - px(5.));
        assert!(scrolled.bottom() < compact.bottom() - px(20.));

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
    fn ready_update_action_paints_the_primary_color(cx: &mut TestAppContext) {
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
        // Render the ready state without creating or launching an installer.
        cx.update(|window, app| {
            let mut settings = library.read(app).settings.dialog_contents();
            settings.restart_visible = true;
            settings.restart_available = true;
            window.open_dialog(app, move |dialog, _, app| {
                dialog.child(settings.contents(
                    library.downgrade(),
                    Palette::for_theme(app),
                    px(380.),
                    None,
                    &ScrollHandle::new(),
                ))
            });
        });
        cx.refresh().unwrap();
        cx.refresh().unwrap();
        let restart = cx.debug_bounds("restart-update").unwrap();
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
}
