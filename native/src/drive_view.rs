//! Google Drive sync and backup controls for the Settings dialog.
//!
//! This module only renders. The parent owns the drive controller: the
//! current state arrives as `Library::drive` and every control below sends
//! an [`Action`] through `Library::drive_action`.

use super::{Library, Palette};
use crate::drive_controller::{Action, DriveState};
use crate::settings_view::{
    accent_button, reveal_control, settings_button, settings_button_styled, settings_controls,
    settings_details, settings_divider, settings_feedback, settings_line, settings_pill,
    settings_row,
};
use gpui::{
    App, Div, FocusHandle, FontWeight, KeyDownEvent, ScrollHandle, SharedString,
    TestSupportExt as _, WeakEntity, Window, div, prelude::*, px, rgb,
};
use gpui_component::{Disableable, button::Button, switch::Switch};
use refract_native::drive::{Backup, Settings};

/// Offered backup intervals, in hours.
const INTERVAL_CHOICES: [u32; 6] = [1, 2, 4, 6, 12, 24];

/// Offered backup retention counts.
const KEEP_CHOICES: [usize; 6] = [2, 5, 7, 10, 20, 30];

/// The drive card's focusable areas, used to scroll the focused control
/// into view the same way the Storage and Updates rows do.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Group {
    Status,
    Toggles,
    Interval,
    Retention,
    Actions,
    Backups,
}

#[derive(Clone, Copy)]
enum Toggle {
    Sync,
    Backup,
    Preferences,
}

impl Toggle {
    fn id(self) -> &'static str {
        match self {
            Self::Sync => "settings-drive-sync-projects",
            Self::Backup => "settings-drive-backup-projects",
            Self::Preferences => "settings-drive-sync-preferences",
        }
    }

    fn apply(self, settings: &mut Settings, on: bool) {
        match self {
            Self::Sync => settings.sync = on,
            Self::Backup => settings.backup = on,
            Self::Preferences => settings.preferences = on,
        }
    }
}

/// Settings-owned state for the drive card: focus handles and the restore
/// picker's open state. The connection itself lives in `Library::drive`.
pub(super) struct Controls {
    /// Connect or Disconnect, Sync now, Back up now, and Refresh.
    action_focus: [FocusHandle; 4],
    status_focus: FocusHandle,
    toggle_focus: [FocusHandle; 3],
    interval_focus: [FocusHandle; INTERVAL_CHOICES.len()],
    keep_focus: [FocusHandle; KEEP_CHOICES.len()],
    restore_focus: FocusHandle,
    pub(super) restore_open: bool,
}

impl Controls {
    pub(super) fn new(cx: &mut Context<Library>) -> Self {
        let status_focus = cx.focus_handle();
        let handle = || cx.focus_handle().tab_stop(true);
        Self {
            action_focus: std::array::from_fn(|_| handle()),
            status_focus,
            toggle_focus: std::array::from_fn(|_| handle()),
            interval_focus: std::array::from_fn(|_| handle()),
            keep_focus: std::array::from_fn(|_| handle()),
            restore_focus: handle(),
            restore_open: false,
        }
    }

    fn group(&self, window: &Window) -> Option<Group> {
        if self.status_focus.is_focused(window) || self.action_focus[3].is_focused(window) {
            Some(Group::Status)
        } else if self.action_focus[..3]
            .iter()
            .any(|focus| focus.is_focused(window))
        {
            Some(Group::Actions)
        } else if self
            .toggle_focus
            .iter()
            .any(|focus| focus.is_focused(window))
        {
            Some(Group::Toggles)
        } else if self
            .interval_focus
            .iter()
            .any(|focus| focus.is_focused(window))
        {
            Some(Group::Interval)
        } else if self.keep_focus.iter().any(|focus| focus.is_focused(window)) {
            Some(Group::Retention)
        } else if self.restore_focus.is_focused(window) {
            Some(Group::Backups)
        } else {
            None
        }
    }

    #[allow(dead_code)] // Used by the offscreen capture harness.
    pub(super) fn focus_status(&self, window: &mut Window, app: &mut App) {
        window.focus(&self.status_focus, app);
    }

    pub(super) fn focused(&self, window: &Window) -> bool {
        self.group(window).is_some()
    }
}

impl Clone for Controls {
    fn clone(&self) -> Self {
        Self {
            action_focus: self.action_focus.clone(),
            status_focus: self.status_focus.clone(),
            toggle_focus: self.toggle_focus.clone(),
            interval_focus: self.interval_focus.clone(),
            keep_focus: self.keep_focus.clone(),
            restore_focus: self.restore_focus.clone(),
            restore_open: self.restore_open,
        }
    }
}

/// Renders the Google Drive card body for the Settings dialog.
pub(super) fn contents(
    controls: &Controls,
    library: WeakEntity<Library>,
    palette: Palette,
    window: &Window,
    app: &App,
    scroll: Option<ScrollHandle>,
) -> Div {
    let Some(owner) = library.upgrade() else {
        return settings_row().child(notice("Google Drive is unavailable right now.", palette));
    };
    let drive = &owner.read(app).drive;
    Renderer {
        controls,
        drive,
        library,
        palette,
        app,
        window,
        scroll,
    }
    .card()
}

struct Renderer<'a> {
    controls: &'a Controls,
    drive: &'a DriveState,
    library: WeakEntity<Library>,
    palette: Palette,
    app: &'a App,
    window: &'a Window,
    scroll: Option<ScrollHandle>,
}

impl Renderer<'_> {
    fn card(&self) -> Div {
        let palette = self.palette;
        let locked = self.drive.busy;
        div()
            .flex()
            .flex_col()
            .child(self.status_row())
            .child(settings_divider(palette))
            .child(self.modes_row(locked))
            .child(settings_divider(palette))
            .child(self.interval_row(locked))
            .child(settings_divider(palette))
            .child(self.retention_row(locked))
            .child(settings_divider(palette))
            .child(self.actions_row(locked))
            .child(settings_divider(palette))
            .child(self.backups_row(locked))
            .child(settings_divider(palette))
            .child(self.notes())
    }

    fn reveal(&self, group: Group) -> Option<ScrollHandle> {
        if self.controls.group(self.window) == Some(group) {
            self.scroll.clone()
        } else {
            None
        }
    }

    fn status_row(&self) -> Div {
        let palette = self.palette;
        let drive = self.drive;
        let status = if drive.status.trim().is_empty() {
            if drive.connected {
                "Connected to Google Drive."
            } else {
                "Not connected. Connect Google Drive to sync projects across computers."
            }
        } else {
            drive.status.as_str()
        };
        let pill = if drive.busy {
            settings_pill("Working", palette.focus, rgb(palette.focus).opacity(0.13))
        } else if drive.connected {
            settings_pill("Connected", palette.success, rgb(palette.success_surface))
        } else {
            settings_pill("Not connected", palette.muted, rgb(palette.selection))
        };
        let refresh = self.action_button(
            "settings-drive-refresh",
            "Refresh",
            &self.controls.action_focus[3],
            || Action::Refresh,
            drive.connected && !drive.busy,
        );
        let last_success = drive
            .last_success
            .map(format_timestamp)
            .unwrap_or_else(|| "Not yet".into());
        let quota = drive
            .quota
            .map(format_quota)
            .unwrap_or_else(|| "Unavailable".into());
        reveal_control(settings_row()
            .debug_selector(|| "settings-drive-status".into())
            .track_focus(&self.controls.status_focus)
            .child(
                settings_line()
                    .child(settings_details("Google Drive", status, None, Some(pill), palette))
                    .child(reveal_control(refresh, self.reveal(Group::Status)).ml_auto()),
            )
            .when(!drive.connected, |row| row.child(
                div().mt(px(8.)).child(notice(
                    "Connecting uploads all projects in your library to Google Drive when sync or backup is enabled.",
                    palette,
                )),
            ))
            .child(
                div()
                    .mt(px(10.))
                    .flex()
                    .flex_wrap()
                    .gap_x(px(24.))
                    .gap_y(px(6.))
                    .child(metric(
                        "Last sync",
                        last_success,
                        "settings-drive-last-success",
                        palette,
                    ))
                    .child(metric("Drive storage", quota, "settings-drive-quota", palette)),
            ), self.reveal(Group::Status))
    }

    fn modes_row(&self, locked: bool) -> Div {
        let settings = &self.drive.settings;
        let toggles = [
            (
                Toggle::Sync,
                "Sync projects",
                "Keep every project's files in sync on each computer signed in to this Drive account.",
                settings.sync,
            ),
            (
                Toggle::Backup,
                "Back up projects",
                "Save dated copies of every project. Backups stay independent of sync.",
                settings.backup,
            ),
            (
                Toggle::Preferences,
                "Sync preferences",
                "Share the theme and library sort order and view.",
                settings.preferences,
            ),
        ];
        settings_row()
            .debug_selector(|| "settings-drive-modes".into())
            .child(div().flex().flex_col().gap(px(12.)).children(
                toggles.into_iter().enumerate().map(
                    |(index, (toggle, title, subtitle, checked))| {
                        reveal_control(
                            self.toggle_row(
                                toggle,
                                title,
                                subtitle,
                                checked,
                                !locked,
                                &self.controls.toggle_focus[index],
                            ),
                            self.reveal(Group::Toggles),
                        )
                    },
                ),
            ))
    }

    fn toggle_row(
        &self,
        toggle: Toggle,
        title: &'static str,
        subtitle: &'static str,
        checked: bool,
        enabled: bool,
        focus: &FocusHandle,
    ) -> Div {
        let settings = self.drive.settings.clone();
        let library = self.library.clone();
        settings_line()
            .debug_selector(move || toggle.id().into())
            .child(settings_details(title, subtitle, None, None, self.palette))
            .child(
                div().ml_auto().flex_none().track_focus(focus).child(
                    Switch::new(toggle.id())
                        .checked(checked)
                        .disabled(!enabled)
                        .accessibility_label(title)
                        .on_change(move |&on, _window, app| {
                            let mut next = settings.clone();
                            toggle.apply(&mut next, on);
                            send_action(library.clone(), Action::Configure(next), app);
                        }),
                ),
            )
    }

    fn interval_row(&self, locked: bool) -> Div {
        let settings = &self.drive.settings;
        let chips = settings_controls()
            .debug_selector(|| "settings-drive-interval".into())
            .children(INTERVAL_CHOICES.iter().enumerate().map(|(index, hours)| {
                let mut next = settings.clone();
                next.interval_hours = *hours;
                self.choice_chip(
                    format!("settings-drive-interval-{hours}"),
                    format!("{hours}h"),
                    format!("Back up every {hours} hour{}", plural(*hours as usize)),
                    settings.interval_hours == *hours,
                    !locked,
                    &self.controls.interval_focus[index],
                    next,
                )
            }));
        settings_row()
            .debug_selector(|| "settings-drive-interval-row".into())
            .child(
                settings_line()
                    .child(settings_details(
                        "Backup frequency",
                        "How often Refract saves automatic backups. Sync checks every 15 seconds.",
                        None,
                        None,
                        self.palette,
                    ))
                    .child(reveal_control(chips, self.reveal(Group::Interval)).ml_auto()),
            )
    }

    fn retention_row(&self, locked: bool) -> Div {
        let settings = &self.drive.settings;
        let chips = settings_controls()
            .debug_selector(|| "settings-drive-keep".into())
            .children(KEEP_CHOICES.iter().enumerate().map(|(index, keep)| {
                let mut next = settings.clone();
                next.keep = *keep;
                self.choice_chip(
                    format!("settings-drive-keep-{keep}"),
                    keep.to_string(),
                    format!("Keep {keep} backup{}", plural(*keep)),
                    settings.keep == *keep,
                    !locked,
                    &self.controls.keep_focus[index],
                    next,
                )
            }));
        settings_row()
            .debug_selector(|| "settings-drive-keep-row".into())
            .child(
                settings_line()
                    .child(settings_details(
                        "Backups to keep",
                        "Older backups, including manual ones, expire after this many copies per project.",
                        None,
                        None,
                        self.palette,
                    ))
                    .child(reveal_control(chips, self.reveal(Group::Retention)).ml_auto()),
            )
    }

    fn actions_row(&self, locked: bool) -> Div {
        let drive = self.drive;
        let mut actions = settings_controls().w_full();
        if drive.connected {
            actions = actions
                .child(self.primary_action(
                    "Sync now",
                    &self.controls.action_focus[1],
                    || Action::SyncNow,
                    !locked,
                ))
                .child(self.action_button(
                    "settings-drive-backup-now",
                    "Back up now",
                    &self.controls.action_focus[2],
                    || Action::BackupNow,
                    !locked,
                ))
                .child(self.action_button(
                    "settings-drive-disconnect",
                    "Disconnect",
                    &self.controls.action_focus[0],
                    || Action::Disconnect,
                    !locked,
                ));
        } else {
            actions = actions.child(self.primary_action(
                "Connect",
                &self.controls.action_focus[0],
                || Action::Connect,
                !locked,
            ));
        }
        settings_row()
            .debug_selector(|| "settings-drive-actions".into())
            .child(reveal_control(actions, self.reveal(Group::Actions)))
    }

    fn backups_row(&self, locked: bool) -> Div {
        let palette = self.palette;
        let drive = self.drive;
        let count = drive.backups.len();
        let subtitle = if count == 0 {
            "Backups appear here after the first one.".to_string()
        } else {
            format!("{count} backup{} available.", plural(count))
        };
        let open = self.controls.restore_open;
        let toggle_library = self.library.clone();
        let toggle = settings_button("settings-drive-restore-toggle", palette)
            .label(if open {
                "Hide backups"
            } else {
                "Restore a backup"
            })
            .accessibility_label(if open {
                "Hide backups"
            } else {
                "Restore a backup"
            })
            .disabled(!drive.connected || locked || (count == 0 && !open))
            .track_focus(&self.controls.restore_focus)
            .on_click(move |_, _window, app| {
                let _ = toggle_library.update(app, |library, cx| {
                    library.settings.drive.restore_open = !library.settings.drive.restore_open;
                    cx.notify();
                });
            });
        let enabled = drive.connected && !locked;
        settings_row()
            .debug_selector(|| "settings-drive-backups".into())
            .child(
                settings_line()
                    .child(settings_details(
                        "Restore a backup",
                        subtitle,
                        None,
                        None,
                        palette,
                    ))
                    .child(reveal_control(toggle, self.reveal(Group::Backups)).ml_auto()),
            )
            .when(open, |row| {
                row.child(
                    div()
                        .mt(px(10.))
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .when(drive.backups.is_empty(), |list| {
                            list.child(notice(
                                "No backups yet. Back up now creates the first one.",
                                palette,
                            ))
                        })
                        .children(
                            drive
                                .backups
                                .iter()
                                .map(|backup| self.backup_row(backup, enabled)),
                        )
                        .child(notice(
                            "Projects restore as copies. Restoring preferences replaces the theme and library view on this computer.",
                            palette,
                        )),
                )
            })
    }

    fn backup_row(&self, backup: &Backup, enabled: bool) -> Div {
        let palette = self.palette;
        let restore_id = backup.id.clone();
        let library = self.library.clone();
        let id = format!("settings-drive-restore-{}", backup.id);
        div()
            .debug_selector({
                let id = id.clone();
                move || id.clone()
            })
            .flex()
            .items_center()
            .gap(px(10.))
            .rounded(px(8.))
            .border_1()
            .border_color(rgb(palette.input_border))
            .bg(rgb(palette.theme_track))
            .px(px(10.))
            .py(px(7.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(1.))
                    .child(
                        div()
                            .truncate()
                            .text_size(px(12.))
                            .line_height(px(16.))
                            .text_color(rgb(palette.text))
                            .child(backup.name.clone()),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .line_height(px(15.))
                            .text_color(rgb(palette.muted))
                            .child(format_timestamp(backup.created)),
                    ),
            )
            .child(
                settings_button_styled(Button::new(id), palette)
                    .label("Restore")
                    .accessibility_label(format!("Restore {}", backup.name))
                    .disabled(!enabled)
                    .when(!enabled, |button| button.opacity(0.55).cursor_default())
                    .on_click(move |_, _window, app| {
                        send_action(library.clone(), Action::Restore(restore_id.clone()), app);
                    }),
            )
    }

    fn notes(&self) -> Div {
        let palette = self.palette;
        settings_row()
            .debug_selector(|| "settings-drive-notes".into())
            .child(
                settings_feedback(palette)
                    .child(div().child(
                        "Deleting a project locally does not delete it from other computers or Drive.",
                    ))
                    .child(div().child(
                        "Close a project tab to receive changes from another computer.",
                    ))
                    .child(div().child(
                        "Backups are independent of sync, so one can be restored without turning sync on.",
                    )),
            )
    }

    fn primary_action(
        &self,
        label: &'static str,
        focus: &FocusHandle,
        action: fn() -> Action,
        enabled: bool,
    ) -> Button {
        let library = self.library.clone();
        accent_button("settings-drive-primary", label, self.palette, self.app)
            .track_focus(focus)
            .disabled(!enabled)
            .when(!enabled, |button| button.opacity(0.55).cursor_default())
            .on_click(move |_, _window, app| send_action(library.clone(), action(), app))
    }

    fn action_button(
        &self,
        id: &'static str,
        label: &'static str,
        focus: &FocusHandle,
        action: fn() -> Action,
        enabled: bool,
    ) -> Button {
        let library = self.library.clone();
        settings_button(id, self.palette)
            .label(label)
            .accessibility_label(label)
            .track_focus(focus)
            .disabled(!enabled)
            .when(!enabled, |button| button.opacity(0.55).cursor_default())
            .on_click(move |_, _window, app| send_action(library.clone(), action(), app))
    }

    #[allow(clippy::too_many_arguments)]
    fn choice_chip(
        &self,
        id: String,
        label: String,
        aria_label: String,
        selected: bool,
        enabled: bool,
        focus: &FocusHandle,
        settings: Settings,
    ) -> impl IntoElement + use<> {
        let palette = self.palette;
        let click_library = self.library.clone();
        let key_library = self.library.clone();
        let click_settings = settings.clone();
        let key_settings = settings;
        div()
            .id(id.clone())
            .debug_selector({
                let id = id.clone();
                move || id.clone()
            })
            .test_support()
            .role(gpui::Role::RadioButton)
            .aria_label(aria_label)
            .aria_toggled(selected.into())
            .track_focus(focus)
            .flex_none()
            .h(px(26.))
            .px(px(8.))
            .rounded(px(6.))
            .border_1()
            .border_color(rgb(if selected {
                palette.focus
            } else {
                palette.input_border
            }))
            .bg(rgb(if selected {
                palette.selection
            } else {
                palette.surface
            }))
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(12.))
            .line_height(px(16.))
            .text_color(rgb(if selected {
                palette.text
            } else {
                palette.muted
            }))
            .cursor_pointer()
            .hover(move |style| style.bg(rgb(palette.hover)).text_color(rgb(palette.text)))
            .focus_visible(move |style| style.border_color(rgb(palette.focus)))
            .when(!enabled, |chip| chip.opacity(0.55).cursor_default())
            .child(label)
            .on_click(move |_, _window, app| {
                if enabled {
                    send_action(
                        click_library.clone(),
                        Action::Configure(click_settings.clone()),
                        app,
                    );
                }
            })
            .on_key_down(move |event: &KeyDownEvent, _window, app| {
                if !enabled {
                    return;
                }
                if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                    app.stop_propagation();
                    send_action(
                        key_library.clone(),
                        Action::Configure(key_settings.clone()),
                        app,
                    );
                }
            })
    }
}

fn send_action(library: WeakEntity<Library>, action: Action, app: &mut App) {
    let _ = library.update(app, |library, cx| library.drive_action(action, cx));
}

fn metric(label: &'static str, value: String, selector: &'static str, palette: Palette) -> Div {
    div()
        .debug_selector(move || selector.into())
        .flex()
        .flex_col()
        .gap(px(2.))
        .child(
            div()
                .text_size(px(11.))
                .line_height(px(15.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(palette.muted))
                .child(label),
        )
        .child(
            div()
                .text_size(px(12.))
                .line_height(px(16.))
                .text_color(rgb(palette.text))
                .child(value),
        )
}

fn notice(text: impl Into<SharedString>, palette: Palette) -> Div {
    div()
        .text_size(px(12.))
        .line_height(px(16.))
        .text_color(rgb(palette.muted))
        .child(text.into())
}

fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

fn format_timestamp(seconds: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp(seconds, 0)
        .map(|utc| {
            utc.with_timezone(&chrono::Local)
                .format("%-m/%-d/%Y, %-I:%M %p")
                .to_string()
        })
        .unwrap_or_else(|| "Unknown time".into())
}

fn format_quota((used, total): (u64, Option<u64>)) -> String {
    match total {
        Some(total) if total > 0 => format!("{} of {}", format_size(used), format_size(total)),
        _ => format!("{} used", format_size(used)),
    }
}

fn format_size(bytes: u64) -> String {
    let value = bytes as f64;
    let gb = 1024. * 1024. * 1024.;
    let mb = 1024. * 1024.;
    if value >= gb {
        format!("{:.1} GB", value / gb)
    } else if value >= mb {
        format!("{:.0} MB", value / mb)
    } else if value >= 1024. {
        format!("{:.0} KB", value / 1024.)
    } else {
        format!("{bytes} B")
    }
}
