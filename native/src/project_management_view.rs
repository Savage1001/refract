use super::{Library, Palette};
use gpui::{
    Anchor, AnchoredPositionMode, Bounds, Context, Entity, FocusHandle, FontWeight, KeyDownEvent,
    Keystroke, Role, TestSupportExt as _, Window, anchored, deferred, div, point, prelude::*, px,
    rgb, size, svg,
};
use gpui_component::{
    WindowExt,
    input::{Input, InputState},
};
use refract_native::{
    Project, create_project, duplicate_project, list_projects, project_catalog::matches_query,
    rename_project, trash_project,
};
use std::{cell::Cell, io, rc::Rc};

pub(super) const PROJECT_ACTIONS_SIZE: f32 = 32.;

const DUPLICATE_OPEN_PROJECT_MESSAGE: &str =
    "Close the project tab before duplicating the project.";
const DELETE_OPEN_PROJECT_MESSAGE: &str = "Close the project tab before deleting the project.";

pub(super) struct RenameDraft {
    project: Project,
    input: Entity<InputState>,
    invalid: Rc<Cell<bool>>,
}

pub(super) struct ProjectFocus {
    pub(super) open: FocusHandle,
    actions: FocusHandle,
}

impl ProjectFocus {
    fn new(cx: &gpui::App) -> Self {
        Self {
            open: cx.focus_handle().tab_stop(true).tab_index(2),
            actions: cx.focus_handle().tab_stop(true).tab_index(2),
        }
    }
}

#[derive(Clone, Copy)]
enum ProjectAction {
    Duplicate,
    Delete,
}

impl ProjectAction {
    fn label(self) -> &'static str {
        match self {
            Self::Duplicate => "Duplicate",
            Self::Delete => "Delete",
        }
    }

    fn icon(self) -> &'static str {
        match self {
            Self::Duplicate => "refract/copy.svg",
            Self::Delete => "refract/trash.svg",
        }
    }
}

pub(super) fn project_menu_item(
    label: &'static str,
    icon: &'static str,
    palette: Palette,
    enabled: bool,
    cx: &Context<Library>,
    activate: impl Fn(&mut Library, &mut Window, &mut Context<Library>) + Clone + 'static,
) -> impl IntoElement {
    let click = activate.clone();
    div()
        .id(label)
        .debug_selector(|| label.into())
        .role(Role::Button)
        .aria_label(label)
        .tab_index(2)
        .px_3()
        .py_2()
        .rounded_md()
        .flex()
        .items_center()
        .gap_2()
        .whitespace_nowrap()
        .when(enabled, |button| button.cursor_pointer())
        .hover(move |style| style.bg(rgb(palette.selection)))
        .focus(move |style| style.bg(rgb(palette.selection)))
        .child(
            svg()
                .path(icon)
                .size(px(16.))
                .flex_none()
                .text_color(rgb(palette.text)),
        )
        .child(div().text_color(rgb(palette.text)).child(label))
        .on_click(cx.listener(move |library, _, window, cx| {
            cx.stop_propagation();
            click(library, window, cx);
        }))
        .on_key_down(
            cx.listener(move |library, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "enter" || event.keystroke.key == "space" {
                    cx.stop_propagation();
                    activate(library, window, cx);
                }
            }),
        )
}

impl Library {
    pub(super) fn set_projects(
        &mut self,
        mut projects: io::Result<Vec<Project>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Ok(projects) = &mut projects {
            // A catalog read may have started before a different tab published or renamed its project.
            let mut promotions = std::mem::take(&mut self.catalog_promotions);
            for project in projects.iter_mut() {
                if let Some(promoted) = promotions.remove(&project.id) {
                    *project = promoted;
                }
                if let Some(open) = self.open_projects.get(&project.id) {
                    project.clone_from(open);
                }
            }
            projects.extend(promotions.into_values());
            let mut previous = std::mem::take(&mut self.project_focus);
            self.project_focus = projects
                .iter()
                .map(|project| {
                    let focus = previous
                        .remove(&project.id)
                        .unwrap_or_else(|| ProjectFocus::new(cx));
                    (project.id.clone(), focus)
                })
                .collect();
        }
        self.projects = Some(projects);
        self.project_catalog_changed(window, cx);
    }

    pub(super) fn record_published_project(
        &mut self,
        project: Project,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(Ok(projects)) = &mut self.projects else {
            return;
        };
        if !projects.iter().any(|item| item.id == project.id) {
            self.project_focus
                .insert(project.id.clone(), ProjectFocus::new(cx));
            self.catalog_promotions
                .insert(project.id.clone(), project.clone());
            projects.push(project);
            self.project_catalog_changed(window, cx);
            cx.notify();
        }
    }

    fn project_catalog_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.catalog.projects_revision += 1;
        self.refresh_project_edits(cx);
        self.refresh_project_thumbnails(window, cx);
    }

    pub(super) fn can_create_project(&self) -> bool {
        self.projects.is_some()
            && self.selection.is_none()
            && self.project_library_task.is_none()
            && self.project_rename_task.is_none()
            && self.project_action_prompt.is_none()
            && self.deleted_projects_dialog.is_none()
            && self.import_draft.is_none()
    }

    fn can_rename_project(&self) -> bool {
        self.project_rename_task.is_none()
            && self.project_library_task.is_none()
            && self.restore_task.is_none()
    }

    fn create_new_project(&mut self, window: &Window, cx: &mut Context<Self>) {
        if !self.can_create_project() {
            return;
        }
        self.start_library_operation(None, window, cx);
    }

    fn start_library_operation(
        &mut self,
        source: Option<(Project, ProjectAction)>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        // Commit-time recheck: the project may have opened in a tab
        // since its menu item was chosen, and duplicating then would
        // copy the on-disk files behind the tab's editors, while
        // deleting then would trash the folder under the open tab.
        if let Some((project, action)) = &source
            && self.open_projects.contains_key(&project.id)
        {
            let message = match action {
                ProjectAction::Duplicate => DUPLICATE_OPEN_PROJECT_MESSAGE,
                ProjectAction::Delete => DELETE_OPEN_PROJECT_MESSAGE,
            };
            self.project_menu = None;
            self.show_toast(message, false, window, cx);
            return;
        }
        self.project_menu = None;
        self.project_action_source = source.as_ref().map(|(project, _)| project.id.clone());
        let action = match &source {
            Some((_, ProjectAction::Duplicate)) => "duplicate",
            Some((_, ProjectAction::Delete)) => "delete",
            None => "create",
        };
        let sequence = self.project_open_sequence;
        let path = self.projects_dir.clone();
        let create = cx.background_executor().spawn(async move {
            let project = match source {
                Some((project, ProjectAction::Duplicate)) => {
                    Some(duplicate_project(&path, &project)?)
                }
                Some((project, ProjectAction::Delete)) => {
                    trash_project(&path, &project)?;
                    None
                }
                None => Some(create_project(&path, "New Project")?),
            };
            Ok::<_, io::Error>((project, list_projects(&path)))
        });
        self.project_library_task = Some(cx.spawn_in(window, async move |library, cx| {
            let result = create.await;
            let _ = library.update_in(cx, |library, window, cx| {
                library.project_library_task = None;
                let source = library.project_action_source.take();
                match result {
                    Ok((project, projects)) => {
                        if action == "delete"
                            && let Some(id) = &source
                        {
                            library.catalog_promotions.remove(id);
                        }
                        library.set_projects(projects, window, cx);
                        if library.selection.is_none()
                            && library.project_open_sequence == sequence
                            && !library.preparing_exit()
                        {
                            if let Some(project) = project {
                                library.open_project(project, window, cx);
                            } else if library.is_active_tab() {
                                let next = library
                                    .projects
                                    .as_ref()
                                    .and_then(|projects| projects.as_ref().ok())
                                    .and_then(|projects| projects.first())
                                    .and_then(|project| library.project_focus.get(&project.id));
                                window.focus(
                                    next.map_or(&library.deleted_projects_focus, |focus| {
                                        &focus.open
                                    }),
                                    cx,
                                );
                            }
                        }
                    }
                    Err(error) => {
                        library.show_toast(
                            format!("Couldn’t {action} project. {error}"),
                            true,
                            window,
                            cx,
                        );
                        if library.is_active_tab()
                            && library.selection.is_none()
                            && library.project_open_sequence == sequence
                            && let Some(focus) =
                                source.and_then(|id| library.project_focus.get(&id))
                        {
                            window.focus(&focus.actions, cx);
                        }
                    }
                }
                library.resume_navigation(window, cx);
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub(super) fn dismiss_project_menu(&mut self, cx: &mut Context<Self>) {
        if self.project_menu.take().is_some() {
            cx.notify();
        }
    }

    fn toggle_project_menu(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.project_menu.as_deref() == Some(id) {
            self.dismiss_project_menu(cx);
        } else {
            self.project_menu = Some(id.to_owned());
            cx.notify();
        }
    }

    fn confirm_project_action(
        &mut self,
        project: Project,
        action: ProjectAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_create_project() || self.project_menu.as_deref() != Some(project.id.as_str()) {
            return;
        }
        if self.open_projects.contains_key(&project.id) {
            let message = match action {
                ProjectAction::Duplicate => DUPLICATE_OPEN_PROJECT_MESSAGE,
                ProjectAction::Delete => DELETE_OPEN_PROJECT_MESSAGE,
            };
            self.dismiss_project_menu(cx);
            self.show_toast(message, false, window, cx);
            return;
        }
        let (title, confirm) = match action {
            ProjectAction::Duplicate => (format!("Duplicate {}?", project.name), "Duplicate"),
            ProjectAction::Delete => (
                format!("Move {} to Deleted projects?", project.name),
                "Delete project",
            ),
        };
        let answer = crate::prompt_view::open(window, cx, title, None, confirm, Some("Cancel"));
        self.project_action_prompt = Some(cx.spawn_in(window, async move |library, cx| {
            let confirmed = answer.recv().await.unwrap_or(false);
            let _ = library.update_in(cx, |library, window, cx| {
                library.project_action_prompt = None;
                if confirmed
                    && library.can_create_project()
                    && library.project_menu.as_deref() == Some(project.id.as_str())
                {
                    library.start_library_operation(Some((project, action)), window, cx);
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub(super) fn project_actions_icon(palette: Palette) -> gpui::Div {
        div()
            .rounded(px(5.))
            .size(px(PROJECT_ACTIONS_SIZE))
            .border_1()
            .border_color(gpui::transparent_black())
            .flex()
            .items_center()
            .justify_center()
            .child(
                svg()
                    .path("refract/ellipsis.svg")
                    .size(px(18.))
                    .text_color(rgb(palette.muted)),
            )
    }

    pub(super) fn project_actions(
        &self,
        project: &Project,
        palette: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let id = project.id.clone();
        let click_id = id.clone();
        let key_id = id.clone();
        let rename_project = project.clone();
        let open = self.project_menu.as_deref() == Some(id.as_str());
        div()
            .when(open, |actions| {
                let library = cx.weak_entity();
                let project_id = id.clone();
                actions.on_children_prepainted(move |bounds, window, app| {
                    if bounds
                        .first()
                        .is_some_and(|button| !window.content_mask().bounds.intersects(button))
                    {
                        let library = library.clone();
                        let project_id = project_id.clone();
                        window.defer(app, move |_, app| {
                            let _ = library.update(app, |library, cx| {
                                if library.project_menu.as_deref() == Some(project_id.as_str()) {
                                    library.dismiss_project_menu(cx);
                                }
                            });
                        });
                    }
                })
            })
            .id("project-actions")
            .relative()
            .flex_none()
            .on_click(|_, _, cx| cx.stop_propagation())
            .on_mouse_down(gpui::MouseButton::Middle, |_, _, cx| cx.stop_propagation())
            .on_key_down(
                cx.listener(move |library, event: &KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape"
                        && library.project_menu.as_deref() == Some(id.as_str())
                    {
                        cx.stop_propagation();
                        library.dismiss_project_menu(cx);
                        if let Some(focus) = library.project_focus.get(&id) {
                            window.focus(&focus.actions, cx);
                        }
                    }
                }),
            )
            .child(
                Self::project_actions_icon(palette)
                    .id("project-actions-toggle")
                    .debug_selector(|| "project-actions-toggle".into())
                    .track_focus(&self.project_focus[&project.id].actions)
                    .cursor_pointer()
                    .hover(move |style| style.border_color(rgb(palette.muted)))
                    .focus(move |style| style.bg(rgb(palette.selection)))
                    .on_click(cx.listener(move |library, _, _, cx| {
                        cx.stop_propagation();
                        library.toggle_project_menu(&click_id, cx);
                    }))
                    .on_key_down(cx.listener(move |library, event: &KeyDownEvent, _, cx| {
                        if event.keystroke.key == "enter" || event.keystroke.key == "space" {
                            cx.stop_propagation();
                            library.toggle_project_menu(&key_id, cx);
                        }
                    })),
            )
            .when(open, |actions| {
                let button_size = px(PROJECT_ACTIONS_SIZE);
                let menu = deferred(
                    anchored()
                        .position_mode(AnchoredPositionMode::Local)
                        .anchor(Anchor::TopRight)
                        .attach(
                            Bounds::new(point(px(0.), px(0.)), size(button_size, button_size)),
                            Anchor::BottomRight,
                        )
                        .child(
                            div()
                                .id("project-actions-menu")
                                .debug_selector(|| "project-actions-menu".into())
                                .min_w(px(140.))
                                .occlude()
                                .rounded_md()
                                .border_1()
                                .border_color(rgb(palette.border))
                                .bg(rgb(palette.surface))
                                .shadow_sm()
                                .children(self.move_project_folder_button(project, palette, cx))
                                .children(
                                    self.move_project_out_of_folder_button(project, palette, cx),
                                )
                                .child(project_menu_item(
                                    "Rename",
                                    "refract/pencil.svg",
                                    palette,
                                    self.can_create_project() && self.can_rename_project(),
                                    cx,
                                    move |library, window, cx| {
                                        let id = &rename_project.id;
                                        if library.can_create_project()
                                            && library.project_menu.as_deref() == Some(id.as_str())
                                            && let Some(focus) = library.project_focus.get(id)
                                        {
                                            library.open_rename_dialog(
                                                rename_project.clone(),
                                                focus.actions.clone(),
                                                window,
                                                cx,
                                            );
                                        }
                                    },
                                ))
                                .children(
                                    [ProjectAction::Duplicate, ProjectAction::Delete]
                                        .into_iter()
                                        .map(|action| {
                                            let project = project.clone();
                                            let palette = if matches!(action, ProjectAction::Delete)
                                            {
                                                Palette {
                                                    text: palette.error,
                                                    ..palette
                                                }
                                            } else {
                                                palette
                                            };
                                            project_menu_item(
                                                action.label(),
                                                action.icon(),
                                                palette,
                                                self.can_create_project(),
                                                cx,
                                                move |library, window, cx| {
                                                    library.confirm_project_action(
                                                        project.clone(),
                                                        action,
                                                        window,
                                                        cx,
                                                    );
                                                },
                                            )
                                        }),
                                ),
                        ),
                );
                actions.child(div().absolute().top_0().left_0().child(menu))
            })
    }

    pub(super) fn create_project_button(
        &self,
        id: &'static str,
        label: &'static str,
        palette: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let enabled = self.can_create_project();
        div()
            .id(id)
            .role(gpui::Role::Button)
            .aria_label(label)
            .accessibility_id(id)
            .test_support()
            .rounded_md()
            .h(px(40.))
            .px_4()
            .flex()
            .items_center()
            .justify_center()
            .gap_2()
            .text_size(px(13.))
            .font_weight(FontWeight::SEMIBOLD)
            .bg(rgb(palette.accent))
            .text_color(rgb(0xffffff))
            .when(id == "new-project", |button| {
                button.w(px(136.)).child(
                    svg()
                        .path("refract/create-project.svg")
                        .size(px(18.))
                        .text_color(rgb(0xffffff)),
                )
            })
            .child(label)
            .when(!enabled, |button| button.opacity(0.5))
            .when(enabled, |button| {
                button
                    .tab_index(1)
                    .cursor_pointer()
                    .hover(move |style| style.bg(rgb(palette.accent_hover)))
                    .focus(move |style| style.border_1().border_color(rgb(palette.input_border)))
                    .on_click(
                        cx.listener(|library, _, window, cx| {
                            library.create_new_project(window, cx)
                        }),
                    )
                    .on_key_down(cx.listener(|library, event: &KeyDownEvent, window, cx| {
                        if event.keystroke.key == "enter" || event.keystroke.key == "space" {
                            library.create_new_project(window, cx);
                        }
                    }))
            })
    }

    pub(super) fn open_rename_dialog(
        &mut self,
        project: Project,
        return_focus: FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.rename_draft.is_some() || !self.can_rename_project() || window.has_active_dialog(cx)
        {
            return;
        }
        self.dismiss_project_menu(cx);
        if self.open_projects.contains_key(&project.id)
            && let Some(tab) = &self.tab
        {
            tab.defer(window, cx, move |tabs, window, cx| {
                tabs.rename_open_project(project.id, window, cx);
            });
            return;
        }
        let name = project.name.clone();
        let input = cx.new(|cx| InputState::new(window, cx).default_value(name));
        let invalid = Rc::new(Cell::new(false));
        self.rename_draft = Some(RenameDraft {
            project,
            input: input.clone(),
            invalid: invalid.clone(),
        });
        let library = cx.weak_entity();
        let field = input.clone();
        let confirm_focus = cx.focus_handle();
        window.open_dialog(cx, move |dialog, _, _| {
            let submit = library.clone();
            let close = library.clone();
            let return_focus = return_focus.clone();
            dialog
                .title(crate::dialog_title("Rename project"))
                .close_button(false)
                .footer(crate::dialog_form_footer(&confirm_focus, "Rename"))
                .child("Project name")
                .child(Input::new(&field))
                .when(invalid.get(), |dialog| {
                    dialog.child("Project name is required")
                })
                .on_ok(move |_, window, app| {
                    submit
                        .update(app, |library, cx| library.submit_project_name(window, cx))
                        .unwrap_or(true)
                })
                .on_close(move |_, window, app| {
                    let _ = close.update(app, |library, cx| {
                        library.rename_draft = None;
                        let focus = return_focus.clone();
                        window.defer(cx, move |window, app| {
                            if !window.has_active_dialog(app) {
                                window.focus(&focus, app);
                            }
                        });
                        cx.notify();
                    });
                })
        });
        window.defer(cx, move |window, app| {
            input.update(app, |state, cx| state.focus(window, cx));
            let select_all = if cfg!(target_os = "macos") {
                "cmd-a"
            } else {
                "ctrl-a"
            };
            window.dispatch_keystroke(
                Keystroke::parse(select_all).expect("valid select-all shortcut"),
                app,
            );
        });
        cx.notify();
    }

    fn submit_project_name(&mut self, window: &Window, cx: &mut Context<Self>) -> bool {
        if !self.can_rename_project() {
            return false;
        }
        let Some(draft) = &self.rename_draft else {
            return true;
        };
        let value = draft.input.read(cx).value();
        let name = value.trim();
        if name.is_empty() {
            draft.invalid.set(true);
            cx.notify();
            return false;
        }
        let name = name.to_owned();
        let project = draft.project.clone();

        let path = self.projects_dir.clone();
        let rename = cx.background_executor().spawn(async move {
            let project = rename_project(&path, &project, &name)?;
            Ok::<_, io::Error>((project, list_projects(&path)))
        });
        self.project_rename_task = Some(cx.spawn_in(window, async move |library, cx| {
            let result = rename.await;
            let _ = library.update_in(cx, |library, window, cx| {
                library.project_rename_task = None;
                match result {
                    Ok((project, projects)) => {
                        let query = library.project_query.read(cx).value().to_lowercase();
                        if library.selection.is_none()
                            && !matches_query(&project, &query)
                            && library
                                .project_focus
                                .get(&project.id)
                                .is_some_and(|focus| focus.actions.is_focused(window))
                        {
                            library
                                .project_query
                                .update(cx, |input, cx| input.focus(window, cx));
                        }
                        if let Some(selection) = &mut library.selection
                            && selection.project.id == project.id
                        {
                            selection.project = project.clone();
                        }
                        if let Some(tab) = library.tab.as_ref().filter(|tab| !tab.is_home()) {
                            tab.defer(window, cx, move |tabs, _, cx| {
                                tabs.update_project(project, cx);
                            });
                        } else {
                            library.catalog_promotions.remove(&project.id);
                            library.set_projects(projects, window, cx);
                        }
                    }
                    Err(error) => library.show_toast(
                        format!("Couldn’t rename project. {error}"),
                        true,
                        window,
                        cx,
                    ),
                }
                library.resume_navigation(window, cx);
                cx.notify();
            });
        }));
        cx.notify();
        true
    }
}

#[cfg(all(test, feature = "ui-tests"))]
mod tests {
    use super::*;
    use crate::initialize_app;
    use gpui::{Focusable, TestAppContext};
    use gpui_component::Root;

    #[gpui::test]
    fn outlines_the_project_actions_button_only_while_hovered(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        create_project(&projects, "Paper").unwrap();
        cx.update(initialize_app);
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects, window, cx));
            Root::new(view, window, cx)
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        let button = cx.debug_bounds("project-actions-toggle").unwrap();
        let has_outline = |cx: &mut gpui::VisualTestContext| {
            cx.update(|window, app| {
                let bounds = button.scale(window.scale_factor());
                let color: gpui::Hsla = rgb(Palette::for_theme(app).muted).into();
                window.painted_quads().iter().any(|quad| {
                    quad.bounds.size == bounds.size
                        && quad.bounds.contains(&bounds.center())
                        && quad.border_color == color
                        && quad.border_widths.top == px(1.).scale(window.scale_factor())
                })
            })
        };

        assert!(!has_outline(cx));
        cx.update(|window, app| window.simulate_mouse_move(button.center(), app));
        cx.refresh().unwrap();
        assert!(has_outline(cx));
        let row = gpui::point(button.left() - px(8.), button.center().y);
        cx.update(|window, app| window.simulate_mouse_move(row, app));
        cx.refresh().unwrap();
        assert!(!has_outline(cx));
    }

    #[gpui::test]
    fn opens_the_project_menu_above_the_button_at_the_bottom_edge(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        create_project(&projects, "Paper").unwrap();
        cx.update(initialize_app);
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects, window, cx));
            Root::new(view, window, cx)
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        let button = cx.debug_bounds("project-actions-toggle").unwrap();
        cx.simulate_resize(size(px(1024.), button.bottom() + px(8.)));
        cx.refresh().unwrap();
        let button = cx.debug_bounds("project-actions-toggle").unwrap();
        cx.simulate_click(button.center(), gpui::Modifiers::none());
        cx.refresh().unwrap();
        let menu = cx.debug_bounds("project-actions-menu").unwrap();
        // GPUI snaps the menu and its trigger to physical pixels separately.
        assert!(f32::from(menu.bottom() - button.top()).abs() <= 1.);
        assert!(f32::from(menu.right() - button.right()).abs() <= 1.);
        cx.simulate_click(
            point(menu.center().x, menu.top() + px(12.)),
            gpui::Modifiers::none(),
        );
        cx.update(|window, app| assert!(window.has_active_dialog(app)));
    }

    #[gpui::test]
    fn dismisses_the_project_menu_when_its_button_scrolls_out_of_view(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        for index in 0..20 {
            create_project(&projects, &format!("Paper {index}")).unwrap();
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
        cx.update(|_, app| {
            library.update(app, |view, cx| {
                let records = view.projects.as_ref().unwrap().as_ref().unwrap();
                let indices = view.catalog.visible_project_indices(records, "");
                let id = records[indices[0]].id.clone();
                view.toggle_project_menu(&id, cx);
            });
        });
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("project-actions-menu").is_some());
        cx.update(|window, app| {
            let scroll = &library.read(app).project_scroll;
            assert!(scroll.max_offset().y > px(0.));
            scroll.set_offset(point(px(0.), -scroll.max_offset().y));
            window.refresh();
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        cx.update(|_, app| assert!(library.read(app).project_menu.is_none()));
    }

    #[gpui::test]
    fn moves_a_project_to_deleted_projects_and_restores_it_by_keyboard(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let original = create_project(&projects, "Paper").unwrap();
        cx.update(initialize_app);
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects.clone(), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.run_until_parked();
        cx.update(|window, app| {
            let focus = library.read(app).project_focus[&original.id]
                .actions
                .clone();
            window.focus(&focus, app);
        });
        cx.simulate_keystrokes("enter tab tab tab enter");
        crate::prompt_view::answer(cx, true);
        cx.run_until_parked();
        assert!(list_projects(&projects).unwrap().is_empty());
        assert_eq!(
            refract_native::list_deleted_projects(&projects).unwrap()[0].project_id,
            original.id
        );
        cx.update(|window, app| {
            assert!(library.read(app).deleted_projects_focus.is_focused(window))
        });

        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.update(|window, app| assert!(window.has_active_dialog(app)));
        cx.simulate_keystrokes("tab shift-tab enter");
        cx.run_until_parked();
        assert_eq!(list_projects(&projects).unwrap()[0].id, original.id);
        assert!(
            refract_native::list_deleted_projects(&projects)
                .unwrap()
                .is_empty()
        );
        cx.simulate_keystrokes("enter");
        cx.update(|window, app| {
            assert!(!window.has_active_dialog(app));
            let view = library.read(app);
            assert!(view.deleted_projects_dialog.is_none());
            assert!(view.deleted_projects_focus.is_focused(window));
            assert!(view.project_focus.contains_key(&original.id));
        });
    }

    #[gpui::test]
    fn opens_the_project_copy_after_confirmation_and_keeps_the_original(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let original = create_project(&projects, "Paper").unwrap();
        create_project(&projects, "Other project").unwrap();
        cx.update(initialize_app);
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects.clone(), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.run_until_parked();
        cx.update(|window, app| {
            let focus = library.read(app).project_focus[&original.id]
                .actions
                .clone();
            window.focus(&focus, app);
        });
        cx.simulate_keystrokes("enter");
        cx.update(|_, app| {
            let view = library.read(app);
            assert_eq!(view.project_menu.as_deref(), Some(original.id.as_str()));
            assert!(view.selection.is_none());
        });
        cx.simulate_keystrokes("tab tab enter");
        crate::prompt_view::answer(cx, false);
        cx.run_until_parked();
        assert_eq!(list_projects(&projects).unwrap().len(), 2);
        cx.simulate_keystrokes("escape");
        cx.update(|window, app| {
            let view = library.read(app);
            assert!(view.project_menu.is_none());
            assert!(view.project_focus[&original.id].actions.is_focused(window));
        });

        cx.update(|_, app| library.update(app, |view, cx| view.set_library_grid(true, cx)));
        cx.simulate_keystrokes("enter tab tab enter");
        crate::prompt_view::answer(cx, true);
        cx.run_until_parked();
        cx.update(|window, app| {
            let view = library.read(app);
            let selection = view.selection.as_ref().unwrap();
            assert_eq!(selection.project.name, "Paper (copy)");
            assert_ne!(selection.project.id, original.id);
            assert_eq!(selection.file.as_deref(), Some("main.tex"));
            assert!(view.project_name_focus.is_focused(window));
        });
        let projects = list_projects(&projects).unwrap();
        assert_eq!(projects.len(), 3);
        assert!(
            projects
                .iter()
                .any(|project| project.name == "Paper" && project.id == original.id)
        );
    }

    #[gpui::test]
    fn duplicating_a_project_open_in_a_tab_is_blocked(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let original = create_project(&projects, "Paper").unwrap();
        cx.update(initialize_app);
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects.clone(), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.run_until_parked();

        // Choosing Duplicate for a project open in a tab is blocked
        // before the confirmation prompt, with a toast explaining why.
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.open_projects
                    .insert(original.id.clone(), original.clone());
                view.project_menu = Some(original.id.clone());
                view.confirm_project_action(original.clone(), ProjectAction::Duplicate, window, cx);
            });
        });
        cx.run_until_parked();
        cx.update(|window, app| {
            assert!(!window.has_active_dialog(app));
            let view = library.read(app);
            assert!(view.project_menu.is_none());
            assert!(view.project_action_prompt.is_none());
            assert_eq!(view.toasts.len(), 1);
            assert_eq!(
                view.toasts[0].message,
                "Close the project tab before duplicating the project."
            );
        });
        assert_eq!(list_projects(&projects).unwrap().len(), 1);

        // The worker entry point rechecks at commit time, so a project
        // that opened in a tab after the menu item was chosen is still
        // not duplicated.
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.toasts.clear();
                view.start_library_operation(
                    Some((original.clone(), ProjectAction::Duplicate)),
                    window,
                    cx,
                );
            });
        });
        cx.run_until_parked();
        cx.update(|_, app| {
            let view = library.read(app);
            assert!(view.project_action_source.is_none());
            assert_eq!(view.toasts.len(), 1);
            assert_eq!(
                view.toasts[0].message,
                "Close the project tab before duplicating the project."
            );
        });
        assert_eq!(list_projects(&projects).unwrap().len(), 1);
    }

    #[gpui::test]
    fn deleting_a_project_open_in_a_tab_is_blocked(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let original = create_project(&projects, "Paper").unwrap();
        cx.update(initialize_app);
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects.clone(), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.run_until_parked();

        // Choosing Delete for a project open in a tab is blocked
        // before the confirmation prompt, with a toast explaining why.
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.open_projects
                    .insert(original.id.clone(), original.clone());
                view.project_menu = Some(original.id.clone());
                view.confirm_project_action(original.clone(), ProjectAction::Delete, window, cx);
            });
        });
        cx.run_until_parked();
        cx.update(|window, app| {
            assert!(!window.has_active_dialog(app));
            let view = library.read(app);
            assert!(view.project_menu.is_none());
            assert!(view.project_action_prompt.is_none());
            assert_eq!(view.toasts.len(), 1);
            assert_eq!(
                view.toasts[0].message,
                "Close the project tab before deleting the project."
            );
        });
        assert_eq!(list_projects(&projects).unwrap().len(), 1);
        assert!(
            refract_native::list_deleted_projects(&projects)
                .unwrap()
                .is_empty()
        );

        // The worker entry point rechecks at commit time, so a project
        // that opened in a tab after the menu item was chosen is still
        // not trashed from under its editors.
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.toasts.clear();
                view.start_library_operation(
                    Some((original.clone(), ProjectAction::Delete)),
                    window,
                    cx,
                );
            });
        });
        cx.run_until_parked();
        cx.update(|_, app| {
            let view = library.read(app);
            assert!(view.project_action_source.is_none());
            assert!(view.project_library_task.is_none());
            assert_eq!(view.toasts.len(), 1);
            assert_eq!(
                view.toasts[0].message,
                "Close the project tab before deleting the project."
            );
        });
        assert_eq!(list_projects(&projects).unwrap().len(), 1);
        assert!(
            refract_native::list_deleted_projects(&projects)
                .unwrap()
                .is_empty()
        );
    }

    #[gpui::test]
    fn renames_the_project_from_its_library_menu(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let original = create_project(&projects, "Paper").unwrap();
        let other = create_project(&projects, "Other project").unwrap();
        cx.update(initialize_app);
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects.clone(), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.run_until_parked();
        cx.update(|window, app| {
            let focus = library.read(app).project_focus[&original.id]
                .actions
                .clone();
            window.focus(&focus, app);
        });

        cx.simulate_keystrokes("enter tab enter");
        cx.update(|window, app| {
            assert!(window.has_active_dialog(app));
            let view = library.read(app);
            assert!(view.project_menu.is_none());
            assert!(view.selection.is_none());
        });
        cx.simulate_keystrokes("escape");
        cx.update(|window, app| {
            assert!(!window.has_active_dialog(app));
            assert!(
                library.read(app).project_focus[&original.id]
                    .actions
                    .is_focused(window)
            );
        });

        cx.simulate_keystrokes("enter tab enter");
        cx.simulate_input("  Spectral methods  ");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.update(|window, app| {
            assert!(!window.has_active_dialog(app));
            let view = library.read(app);
            assert!(view.selection.is_none());
            assert!(view.project_focus[&original.id].actions.is_focused(window));
            let records = view.projects.as_ref().unwrap().as_ref().unwrap();
            assert!(
                records
                    .iter()
                    .any(|p| p.id == original.id && p.name == "Spectral methods")
            );
        });
        let records = list_projects(&projects).unwrap();
        assert!(
            records
                .iter()
                .any(|p| p.id == original.id && p.name == "Spectral methods")
        );
        assert!(
            records
                .iter()
                .any(|p| p.id == other.id && p.name == "Other project")
        );

        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.project_query.update(cx, |input, cx| {
                    input.set_value("Spectral", window, cx);
                });
            });
        });
        cx.simulate_keystrokes("enter tab enter");
        cx.simulate_input("Mechanics");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.update(|window, app| {
            let query = library.read(app).project_query.read(app);
            assert_eq!(query.value().as_ref(), "Spectral");
            assert!(query.focus_handle(app).is_focused(window));
        });
        assert!(
            list_projects(&projects)
                .unwrap()
                .iter()
                .any(|p| p.id == original.id && p.name == "Mechanics")
        );
    }

    #[gpui::test]
    fn creates_once_and_submits_the_rename_dialog(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        cx.update(initialize_app);
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects.clone(), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        let library = library.unwrap();
        cx.run_until_parked();
        cx.update(|window, app| {
            library.update(app, |library, cx| {
                library.create_new_project(window, cx);
                library.create_new_project(window, cx);
            });
        });
        cx.run_until_parked();
        let records = list_projects(&projects).unwrap();
        assert_eq!(records.len(), 1);
        let id = records[0].id.clone();
        cx.update(|window, app| {
            let view = library.read(app);
            let selection = view.selection.as_ref().unwrap();
            assert_eq!(selection.project.id, id);
            assert_eq!(selection.project.name, "New Project");
            assert_eq!(selection.file.as_deref(), Some("main.tex"));
            assert!(view.project_name_focus.is_focused(window));
        });

        cx.update(|window, app| {
            library.update(app, |view, cx| {
                let project = view.selection.as_ref().unwrap().project.clone();
                view.open_rename_dialog(project, view.project_name_focus.clone(), window, cx);
            });
        });
        cx.simulate_input("  Spectral methods  ");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let records = list_projects(&projects).unwrap();
        assert_eq!(records[0].name, "Spectral methods");
        cx.update(|window, app| {
            assert!(!window.has_active_dialog(app));
            let view = library.read(app);
            assert_eq!(
                view.selection.as_ref().unwrap().project.name,
                "Spectral methods"
            );
            assert!(view.project_name_focus.is_focused(window));
            let focus = view.home_focus.clone();
            window.focus(&focus, app);
        });
        cx.simulate_keystrokes("enter");
        cx.update(|window, app| {
            let view = library.read(app);
            assert!(view.selection.is_none());
            assert_eq!(
                view.projects.as_ref().unwrap().as_ref().unwrap()[0].name,
                "Spectral methods"
            );
            assert!(view.project_focus[&id].open.is_focused(window));
        });
    }
}
