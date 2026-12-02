use super::{Library, Palette};
use gpui::{AnyElement, Context, SharedString, Window, div, prelude::*, px, rgb, svg};
use gpui_component::{
    WindowExt,
    input::{Input, InputState},
    select::{Select, SelectItem, SelectState},
};
use refract_native::{Project, project_catalog::save_catalog};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::File,
    path::{Path, PathBuf},
};

#[derive(Clone, Default, Deserialize, Serialize)]
pub(super) struct ProjectFolders {
    pub(super) names: BTreeMap<String, String>,
    pub(super) members: BTreeMap<String, String>,
}

impl ProjectFolders {
    fn path(projects: &Path) -> PathBuf {
        projects.with_file_name(".refract-native-project-folders.json")
    }

    pub(super) fn read(projects: &Path) -> Self {
        File::open(Self::path(projects))
            .ok()
            .and_then(|file| serde_json::from_reader(file).ok())
            .unwrap_or_default()
    }
}

#[derive(Clone)]
pub(super) struct ProjectDrag(pub(super) String, pub(super) String);

impl gpui::Render for ProjectDrag {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_3()
            .py_2()
            .rounded_md()
            .bg(rgb(0x30333a))
            .text_color(rgb(0xffffff))
            .child(self.1.clone())
    }
}

#[derive(Clone)]
struct FolderChoice(String, Option<String>);

impl SelectItem for FolderChoice {
    type Value = Option<String>;

    fn title(&self) -> SharedString {
        self.0.clone().into()
    }

    fn value(&self) -> &Self::Value {
        &self.1
    }
}

fn button(label: &'static str, palette: Palette) -> gpui::Stateful<gpui::Div> {
    div()
        .id(label)
        .role(gpui::Role::Button)
        .aria_label(label)
        .tab_index(0)
        .rounded_md()
        .px_3()
        .py_2()
        .cursor_pointer()
        .hover(move |style| style.bg(rgb(palette.selection)))
        .focus(move |style| style.bg(rgb(palette.selection)))
}

impl Library {
    fn update_project_folders(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
        edit: impl FnOnce(&mut ProjectFolders),
    ) -> bool {
        let mut folders = self.catalog.folders.clone();
        edit(&mut folders);
        if let Err(error) = save_catalog(&ProjectFolders::path(&self.projects_dir), &folders) {
            self.show_toast(
                format!("Could not save project folders. {error}"),
                true,
                window,
                cx,
            );
            return false;
        }
        self.catalog.folders = folders;
        cx.notify();
        true
    }

    pub(super) fn new_project_folder_button(
        &self,
        palette: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        button("New folder", palette)
            .tooltip(|window, cx| {
                gpui_component::tooltip::Tooltip::new("New folder").build(window, cx)
            })
            .child(
                svg()
                    .path("refract/folder-plus.svg")
                    .size(px(18.))
                    .text_color(rgb(palette.text)),
            )
            .on_click(
                cx.listener(|library, _, window, cx| library.edit_project_folder(None, window, cx)),
            )
    }

    fn edit_project_folder(
        &mut self,
        folder: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_dialog(cx) {
            return;
        }
        let name = folder
            .as_ref()
            .and_then(|id| self.catalog.folders.names.get(id))
            .cloned()
            .unwrap_or_default();
        let input = cx.new(|cx| InputState::new(window, cx).default_value(name));
        let field = input.clone();
        let library = cx.weak_entity();
        let confirm_focus = cx.focus_handle();
        window.open_dialog(cx, move |dialog, _, _| {
            let submit = library.clone();
            let input = field.clone();
            let folder = folder.clone();
            dialog
                .title(crate::dialog_title(if folder.is_some() {
                    "Rename folder"
                } else {
                    "New folder"
                }))
                .close_button(false)
                .footer(crate::dialog_form_footer(
                    &confirm_focus,
                    if folder.is_some() { "Rename" } else { "Create" },
                ))
                .child("Folder name")
                .child(Input::new(&field))
                .on_ok(move |_, window, app| {
                    let name = input.read(app).value().trim().to_owned();
                    let id = folder
                        .clone()
                        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                    submit
                        .update(app, |library, cx| {
                            let message = if name.is_empty() {
                                Some("Enter a folder name.")
                            } else if library.catalog.folders.names.iter().any(
                                |(other_id, other_name)| {
                                    *other_id != id
                                        && other_name.to_lowercase() == name.to_lowercase()
                                },
                            ) {
                                Some("A folder with that name already exists.")
                            } else {
                                None
                            };
                            if let Some(message) = message {
                                library.show_toast(message, true, window, cx);
                                return false;
                            }
                            library.update_project_folders(window, cx, |folders| {
                                folders.names.insert(id, name);
                            })
                        })
                        .unwrap_or(true)
                })
        });
        window.defer(cx, move |window, app| {
            input.update(app, |state, cx| state.focus(window, cx))
        });
    }

    pub(super) fn move_project_folder_button(
        &self,
        project: &Project,
        palette: Palette,
        cx: &Context<Self>,
    ) -> Option<impl IntoElement> {
        let id = project.id.clone();
        (!self.catalog.folders.names.is_empty()).then(|| {
            button("Move to folder", palette)
                .child("Move to folder")
                .on_click(cx.listener(move |library, _, window, cx| {
                    cx.stop_propagation();
                    library.dismiss_project_menu(cx);
                    library.choose_project_folder(&id, window, cx);
                }))
        })
    }

    fn choose_project_folder(
        &mut self,
        project: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_dialog(cx) {
            return;
        }
        let mut choices: Vec<_> = self
            .catalog
            .folders
            .names
            .iter()
            .map(|(id, name)| FolderChoice(format!("In {name}"), Some(id.clone())))
            .collect();
        choices.sort_by_cached_key(|choice| choice.0.to_lowercase());
        choices.insert(0, FolderChoice("Your projects".into(), None));
        let current = self.catalog.folders.members.get(project).cloned();
        let select = cx.new(|cx| {
            let mut state = SelectState::new(choices, None, window, cx);
            state.set_selected_value(&current, window, cx);
            state
        });
        let project = project.to_owned();
        let library = cx.weak_entity();
        let confirm_focus = cx.focus_handle();
        window.open_dialog(cx, move |dialog, _, _| {
            let submit = library.clone();
            let project = project.clone();
            let destination = select.clone();
            dialog
                .title(crate::dialog_title("Move to folder"))
                .close_button(false)
                .footer(crate::dialog_form_footer(&confirm_focus, "Move"))
                .child(Select::new(&select))
                .on_ok(move |_, window, app| {
                    let Some(folder) = destination.read(app).selected_value().cloned() else {
                        return false;
                    };
                    submit
                        .update(app, |library, cx| {
                            library.move_project_to_folder(&project, folder, window, cx)
                        })
                        .unwrap_or(true)
                })
        });
    }

    fn move_project_to_folder(
        &mut self,
        project: &str,
        folder: Option<String>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let saved = self.update_project_folders(window, cx, |folders| {
            if let Some(id) = &folder {
                folders.members.insert(project.to_owned(), id.clone());
            } else {
                folders.members.remove(project);
            }
        });
        if saved {
            self.catalog.expanded_folders.extend(folder);
        }
        saved
    }

    pub(super) fn project_folder_rows(
        &self,
        projects: &[&Project],
        query: &str,
        show_date: bool,
        columns: u16,
        palette: Palette,
        cx: &Context<Self>,
    ) -> Vec<AnyElement> {
        let mut folders: Vec<_> = self
            .catalog
            .folders
            .names
            .iter()
            .filter(|(_, name)| name.to_lowercase().contains(query))
            .collect();
        folders.sort_by_cached_key(|(_, name)| name.to_lowercase());
        folders
            .into_iter()
            .map(|(id, name)| {
                let expanded = query.is_empty() && self.catalog.expanded_folders.contains(id);
                let toggle = id.clone();
                let rename = id.clone();
                let remove = id.clone();
                let drop_folder = id.clone();
                div()
                    .id(SharedString::from(format!("project-folder-{id}")))
                    .when(self.catalog.is_grid(), |row| row.col_span_full())
                    .border_b_1()
                    .border_color(rgb(palette.border))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                button("Open folder", palette)
                                    .debug_selector(|| "project-folder-toggle".into())
                                    .drag_over::<ProjectDrag>(move |style, _, _, _| {
                                        style.bg(rgb(palette.selection))
                                    })
                                    .on_drop(cx.listener(
                                        move |library, drag: &ProjectDrag, window, cx| {
                                            library.move_project_to_folder(
                                                &drag.0,
                                                Some(drop_folder.clone()),
                                                window,
                                                cx,
                                            );
                                        },
                                    ))
                                    .aria_label(format!("Open {name}"))
                                    .flex_1()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        svg()
                                            .path(if expanded {
                                                "refract/chevron-down.svg"
                                            } else {
                                                "refract/chevron-right.svg"
                                            })
                                            .size(px(14.))
                                            .text_color(rgb(palette.muted)),
                                    )
                                    .child(
                                        svg()
                                            .path("refract/folder.svg")
                                            .size(px(18.))
                                            .text_color(rgb(palette.text)),
                                    )
                                    .child(name.clone())
                                    .on_click(cx.listener(move |library, _, window, cx| {
                                        if !library.project_query.read(cx).value().is_empty() {
                                            library.project_query.update(cx, |input, cx| {
                                                input.set_value("", window, cx)
                                            });
                                            library.catalog.expanded_folders.insert(toggle.clone());
                                        } else if !library.catalog.expanded_folders.remove(&toggle)
                                        {
                                            library.catalog.expanded_folders.insert(toggle.clone());
                                        }
                                        cx.notify();
                                    })),
                            )
                            .child(button("Rename folder", palette).child("Rename").on_click(
                                cx.listener(move |library, _, window, cx| {
                                    library.edit_project_folder(Some(rename.clone()), window, cx);
                                }),
                            ))
                            .child(button("Remove folder", palette).child("Remove").on_click(
                                cx.listener(move |library, _, window, cx| {
                                    library.remove_project_folder(&remove, window, cx);
                                }),
                            )),
                    )
                    .when(expanded, |folder| {
                        folder.child(
                            div()
                                .pl_3()
                                .when(self.catalog.is_grid(), |grid| {
                                    grid.grid().grid_cols(columns).gap(px(16.))
                                })
                                .children(
                                    projects
                                        .iter()
                                        .filter(|project| {
                                            self.catalog.folders.members.get(&project.id)
                                                == Some(id)
                                        })
                                        .map(|project| {
                                            self.project_row(project, show_date, palette, cx)
                                        }),
                                ),
                        )
                    })
                    .into_any_element()
            })
            .collect()
    }

    fn remove_project_folder(&mut self, folder: &str, window: &mut Window, cx: &mut Context<Self>) {
        if window.has_active_dialog(cx) {
            return;
        }
        let library = cx.weak_entity();
        let folder = folder.to_owned();
        let confirm_focus = cx.focus_handle();
        window.open_dialog(cx, move |dialog, _, _| {
            let submit = library.clone();
            let folder = folder.clone();
            dialog
                .title(crate::dialog_title("Remove folder?"))
                .close_button(false)
                .footer(crate::dialog_form_footer(&confirm_focus, "Remove folder"))
                .child("Projects in this folder will return to Your projects.")
                .on_ok(move |_, window, app| {
                    submit
                        .update(app, |library, cx| {
                            library.update_project_folders(window, cx, |folders| {
                                folders.names.remove(&folder);
                                folders.members.retain(|_, id| id != &folder);
                            })
                        })
                        .unwrap_or(true)
                })
        });
    }
}

#[cfg(all(test, feature = "ui-tests"))]
mod tests {
    use super::*;
    use crate::initialize_app;
    use gpui::TestAppContext;
    use gpui_component::Root;
    use refract_native::{create_project, list_projects};

    #[gpui::test]
    fn project_folders_group_multiple_projects_without_moving_their_files(cx: &mut TestAppContext) {
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let first = create_project(&projects, "First").unwrap();
        let second = create_project(&projects, "Second").unwrap();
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
            library.update(app, |view, cx| {
                assert!(view.update_project_folders(window, cx, |folders| {
                    folders.names.insert("papers".into(), "Papers".into());
                }));
                for project in [&first, &second] {
                    assert!(view.move_project_to_folder(
                        &project.id,
                        Some("papers".into()),
                        window,
                        cx
                    ));
                }
            });
        });
        cx.refresh().unwrap();
        let toggle = cx.debug_bounds("project-folder-toggle").unwrap();
        cx.simulate_click(toggle.center(), gpui::Modifiers::none());
        cx.refresh().unwrap();
        cx.update(|_, app| assert!(library.read(app).catalog.expanded_folders.is_empty()));
        let stored = ProjectFolders::read(&projects);
        assert_eq!(stored.names["papers"], "Papers");
        assert_eq!(stored.members[&first.id], "papers");
        assert_eq!(stored.members[&second.id], "papers");

        cx.update(|window, app| {
            library.update(app, |view, cx| {
                assert!(view.move_project_to_folder(&first.id, None, window, cx));
                view.remove_project_folder("papers", window, cx);
            });
        });
        cx.refresh().unwrap();
        cx.update(|window, app| {
            window.dispatch_action(
                Box::new(gpui_component::dialog::Confirm { secondary: false }),
                app,
            );
        });
        cx.run_until_parked();
        let stored = ProjectFolders::read(&projects);
        assert!(stored.names.is_empty());
        assert!(stored.members.is_empty());
        assert_eq!(list_projects(&projects).unwrap().len(), 2);
    }
}
