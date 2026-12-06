use super::{Library, Palette};
use chrono::{Local, Utc};
use gpui::{
    App, Context, FocusHandle, FontWeight, KeyBinding, KeyDownEvent, TestSupportExt as _,
    WeakEntity, Window, actions, div, prelude::*, px, rgb, svg,
};
use gpui_component::{WindowExt, dialog::DialogEntrance, tooltip::Tooltip};
use refract_native::{
    DeletedProject, list_deleted_projects, list_projects, restore_deleted_project,
};
use std::{cell::RefCell, collections::HashMap, io, rc::Rc};

actions!(deleted_projects, [Activate, NextControl, PreviousControl]);

pub(super) fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("enter", Activate, Some("RecoveryControl")),
        KeyBinding::new("space", Activate, Some("RecoveryControl")),
        KeyBinding::new("tab", NextControl, Some("DeletedProjectsDialog")),
        KeyBinding::new("shift-tab", PreviousControl, Some("DeletedProjectsDialog")),
    ]);
}

pub(super) struct DeletedProjectsDialog {
    items: Option<io::Result<Vec<DeletedProject>>>,
    restore_focus: HashMap<String, FocusHandle>,
    close_focus: FocusHandle,
    busy: bool,
    notice: Option<String>,
}

impl DeletedProjectsDialog {
    fn records(&self) -> &[DeletedProject] {
        self.items
            .as_ref()
            .and_then(|items| items.as_ref().ok())
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    fn set_items(&mut self, items: io::Result<Vec<DeletedProject>>, cx: &mut Context<Library>) {
        let mut old = std::mem::take(&mut self.restore_focus);
        if let Ok(records) = &items {
            self.restore_focus = records
                .iter()
                .map(|record| {
                    let focus = old
                        .remove(&record.id)
                        .unwrap_or_else(|| cx.focus_handle().tab_stop(true));
                    (record.id.clone(), focus)
                })
                .collect();
        }
        self.items = Some(items);
    }

    fn focus_row(&self, index: usize, window: &mut Window, cx: &mut App) {
        let records = self.records();
        let next = records
            .get(index.min(records.len().saturating_sub(1)))
            .and_then(|record| self.restore_focus.get(&record.id));
        window.focus(next.unwrap_or(&self.close_focus), cx);
    }

    fn move_focus(&self, window: &mut Window, backward: bool, cx: &mut App) {
        let controls: Vec<&FocusHandle> = self
            .records()
            .iter()
            .filter_map(|record| self.restore_focus.get(&record.id))
            .chain(std::iter::once(&self.close_focus))
            .collect();
        let position = controls.iter().position(|focus| focus.is_focused(window));
        let next = match position {
            Some(index) if backward => (index + controls.len() - 1) % controls.len(),
            Some(index) => (index + 1) % controls.len(),
            None if backward => controls.len() - 1,
            None => 0,
        };
        window.focus(controls[next], cx);
    }
}

impl Library {
    pub(super) fn deleted_projects_button(
        &self,
        palette: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        div()
            .id("deleted-projects")
            .role(gpui::Role::Button)
            .aria_label("Deleted projects")
            .test_support()
            .track_focus(&self.deleted_projects_focus)
            .rounded_md()
            .size(px(32.))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(move |style| style.bg(rgb(palette.selection)))
            .focus(move |style| style.bg(rgb(palette.selection)))
            .child(
                svg()
                    .path("refract/trash.svg")
                    .size(px(18.))
                    .text_color(rgb(palette.muted)),
            )
            .tooltip(|window, cx| Tooltip::new("Deleted projects").build(window, cx))
            .on_click(
                cx.listener(|library, _, window, cx| library.open_deleted_projects(window, cx)),
            )
            .on_key_down(cx.listener(|library, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "enter" || event.keystroke.key == "space" {
                    library.open_deleted_projects(window, cx);
                }
            }))
    }

    fn open_deleted_projects(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_create_project() {
            return;
        }
        self.dismiss_project_menu(cx);
        let close_focus = cx.focus_handle().tab_stop(true);
        let state = Rc::new(RefCell::new(DeletedProjectsDialog {
            items: None,
            restore_focus: HashMap::new(),
            close_focus: close_focus.clone(),
            busy: true,
            notice: None,
        }));
        self.deleted_projects_dialog = Some(state.clone());
        let library = cx.weak_entity();
        window.open_dialog(cx, move |dialog, _, app| {
            let close = library.clone();
            dialog
                .entrance(DialogEntrance::Fade)
                .title(recovery_title("Deleted projects", Palette::for_theme(app)))
                .close_button(false)
                .child(deleted_projects_contents(
                    &state,
                    library.clone(),
                    Palette::for_theme(app),
                ))
                .on_close(move |_, _, app| {
                    let _ = close.update(app, |library, cx| {
                        library.deleted_projects_dialog = None;
                        cx.notify();
                    });
                })
        });
        window.focus(&close_focus, cx);
        self.update_deleted_projects(None, window, cx);
    }

    fn restore_deleted(&mut self, token: &str, window: &Window, cx: &mut Context<Self>) {
        if self.project_library_task.is_some() {
            return;
        }
        let Some(state) = &self.deleted_projects_dialog else {
            return;
        };
        let item = {
            let mut view = state.borrow_mut();
            let Some((index, record)) = view
                .records()
                .iter()
                .enumerate()
                .find(|(_, record)| record.id == token)
            else {
                return;
            };
            let item = (index, record.clone());
            view.busy = true;
            view.notice = None;
            item
        };
        self.update_deleted_projects(Some(item), window, cx);
    }

    fn update_deleted_projects(
        &mut self,
        restore: Option<(usize, DeletedProject)>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(dialog) = self.deleted_projects_dialog.as_ref().cloned() else {
            return;
        };
        let path = self.projects_dir.clone();
        let operation = cx.background_executor().spawn(async move {
            let restored = restore.map(|(index, record)| {
                let result = restore_deleted_project(&path, &record.id);
                (index, record, result, list_projects(&path))
            });
            (restored, list_deleted_projects(&path))
        });
        self.project_library_task = Some(cx.spawn_in(window, async move |library, cx| {
            let (restored, items) = operation.await;
            let _ = library.update_in(cx, |library, window, cx| {
                library.project_library_task = None;
                let focus = restored.map(|(index, record, result, projects)| {
                    library.set_projects(projects, window, cx);
                    (index, record, result)
                });
                if library
                    .deleted_projects_dialog
                    .as_ref()
                    .is_some_and(|active| Rc::ptr_eq(active, &dialog))
                {
                    let mut state = dialog.borrow_mut();
                    state.busy = false;
                    let mut focus_row = None;
                    if let Some((index, record, result)) = focus {
                        if state
                            .restore_focus
                            .get(&record.id)
                            .is_some_and(|focus| focus.is_focused(window))
                        {
                            focus_row = Some(index);
                        }
                        state.notice = Some(match result {
                            Ok(_) => format!("Restored {}.", record.name),
                            Err(error) => format!("Couldn’t restore project. {error}"),
                        });
                    } else if state.close_focus.is_focused(window) {
                        focus_row = Some(0);
                    }
                    state.set_items(items, cx);
                    if let Some(index) = focus_row {
                        state.focus_row(index, window, cx);
                    }
                }
                library.resume_navigation(window, cx);
                cx.notify();
            });
        }));
        cx.notify();
    }
}

fn deleted_projects_contents(
    state: &Rc<RefCell<DeletedProjectsDialog>>,
    library: WeakEntity<Library>,
    palette: Palette,
) -> impl IntoElement {
    let data = state.borrow();
    let next = state.clone();
    let previous = state.clone();
    let contents = recovery_list("deleted-projects-list", palette);
    let contents = match &data.items {
        None => contents.child("Loading deleted projects…"),
        Some(Err(error)) => contents.child(format!("Couldn’t load deleted projects. {error}")),
        Some(Ok(items)) if items.is_empty() => contents.child(recovery_empty(
            "No deleted projects",
            "Projects you delete appear here for up to 30 days.",
            palette,
        )),
        Some(Ok(items)) => {
            let now = Utc::now();
            contents.children(items.iter().map(|record| {
                let date = record.deleted_at().map_or_else(
                    || "Deletion date unavailable".into(),
                    |date| {
                        format!(
                            "Deleted {}",
                            date.with_timezone(&Local).format("%-m/%-d/%Y, %-I:%M %p")
                        )
                    },
                );
                let remaining = record
                    .days_remaining(now)
                    .map(|days| format!("{days} days remaining"));
                let restore = library.clone();
                let token = record.id.clone();
                recovery_row(record.id.clone(), "refract/folder.svg", palette)
                    .child(recovery_details(
                        record.name.clone(),
                        date,
                        remaining,
                        palette,
                    ))
                    .child(recovery_button(
                        "restore",
                        "Restore",
                        &data.restore_focus[&record.id],
                        palette,
                        !data.busy,
                        move |window, app| {
                            let _ = restore.update(app, |library, cx| {
                                library.restore_deleted(&token, window, cx)
                            });
                        },
                    ))
            }))
        }
    };
    div()
        .key_context("DeletedProjectsDialog")
        .flex()
        .flex_col()
        .gap_3()
        .on_action(move |_: &NextControl, window, cx| next.borrow().move_focus(window, false, cx))
        .on_action(move |_: &PreviousControl, window, cx| {
            previous.borrow().move_focus(window, true, cx)
        })
        .children(data.notice.clone())
        .child(contents)
        .child(recovery_footer(palette).child(recovery_button(
            "close",
            "Close",
            &data.close_focus,
            palette,
            true,
            move |window, app| {
                let _ = library.update(app, |library, cx| {
                    library.deleted_projects_dialog = None;
                    window.close_dialog(cx);
                    cx.notify();
                });
            },
        )))
}

pub(super) fn recovery_title(title: &'static str, palette: Palette) -> gpui::Div {
    div()
        .flex()
        .items_center()
        .gap_2()
        .child(
            div()
                .size(px(30.))
                .flex()
                .items_center()
                .justify_center()
                .rounded_md()
                .bg(rgb(palette.selection))
                .child(recovery_icon("refract/trash.svg", palette)),
        )
        .child(crate::dialog_title(title))
}

pub(super) fn recovery_list(id: &'static str, palette: Palette) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .min_h(px(96.))
        .max_h(px(320.))
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap_2()
        .border_t_1()
        .border_color(rgb(palette.input_border))
        .pt_3()
}

pub(super) fn recovery_empty(
    title: &'static str,
    description: &'static str,
    palette: Palette,
) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .rounded_md()
        .border_1()
        .border_color(rgb(palette.input_border))
        .p_3()
        .text_center()
        .text_sm()
        .child(div().font_weight(FontWeight::SEMIBOLD).child(title))
        .child(
            div()
                .text_xs()
                .text_color(rgb(palette.sidebar_muted))
                .child(description),
        )
}

pub(super) fn recovery_row(
    id: String,
    icon: &'static str,
    palette: Palette,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(gpui::SharedString::from(id))
        .flex()
        .items_center()
        .gap_2()
        .rounded_md()
        .border_1()
        .border_color(rgb(palette.input_border))
        .bg(rgb(palette.message))
        .p_2()
        .flex_shrink_0()
        .child(recovery_icon(icon, palette))
}

fn recovery_icon(path: &'static str, palette: Palette) -> gpui::Svg {
    svg()
        .path(path)
        .size(px(16.))
        .flex_shrink_0()
        .text_color(rgb(palette.sidebar_muted))
}

pub(super) fn recovery_details(
    name: String,
    detail: String,
    remaining: Option<String>,
    palette: Palette,
) -> gpui::Div {
    div()
        .flex_1()
        .min_w(px(0.))
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .child(name),
        )
        .children(std::iter::once(detail).chain(remaining).map(|label| {
            div()
                .text_xs()
                .text_color(rgb(palette.sidebar_muted))
                .child(label)
        }))
}

pub(super) fn recovery_footer(palette: Palette) -> gpui::Div {
    div()
        .flex()
        .justify_end()
        .border_t_1()
        .border_color(rgb(palette.input_border))
        .pt_2()
}

pub(super) fn recovery_button(
    id: &'static str,
    label: &'static str,
    focus: &FocusHandle,
    palette: Palette,
    enabled: bool,
    activate: impl Fn(&mut Window, &mut App) + Clone + 'static,
) -> gpui::Stateful<gpui::Div> {
    let keyboard = activate.clone();
    div()
        .id(id)
        .role(gpui::Role::Button)
        .aria_label(label)
        .track_focus(focus)
        .key_context("RecoveryControl")
        .rounded_md()
        .border_1()
        .border_color(rgb(palette.border))
        .px_3()
        .py_1()
        .when(id == "restore", |button| {
            button.flex().items_center().gap_1().child(
                svg()
                    .path("refract/restore.svg")
                    .size(px(14.))
                    .text_color(rgb(if enabled { 0xffffff } else { palette.muted })),
            )
        })
        .child(label)
        .when(matches!(id, "restore" | "close"), |button| {
            button
                .flex_shrink_0()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
        })
        .when(id == "close", |button| button.bg(rgb(palette.selection)))
        .when(id == "restore" && enabled, |button| {
            button
                .bg(rgb(palette.accent))
                .text_color(rgb(0xffffff))
                .hover(move |style| style.bg(rgb(palette.accent_hover)))
        })
        .focus(move |style| {
            if matches!(id, "restore" | "close") {
                style.border_color(rgb(palette.focus))
            } else {
                style.bg(rgb(palette.selection))
            }
        })
        .when(enabled, |button| button.cursor_pointer())
        .when(!enabled, |button| button.text_color(rgb(palette.muted)))
        .on_click(move |_, window, app| {
            if enabled {
                activate(window, app);
            }
        })
        .on_action(move |_: &Activate, window, app| {
            if enabled {
                keyboard(window, app);
            }
        })
}
