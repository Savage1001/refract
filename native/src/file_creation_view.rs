use super::{Library, Palette, WriteLane};
use gpui::{
    App, Context, Entity, KeyBinding, KeyDownEvent, PathPromptOptions, SharedString, Subscription,
    Window, actions, div, prelude::*, px, rgb, svg,
};
use gpui_component::{
    Selectable, WindowExt,
    button::Button,
    input::{Input, InputEvent, InputState},
    select::{Select, SelectItem, SelectState},
    tooltip::Tooltip,
};
use refract_native::{
    Project, ProjectEntry, ProjectEntryKind, ProjectFilePath, create_project_entry, project_tree,
    upload_project_files, upload_project_folder,
};
use std::{
    cell::{Cell, RefCell},
    io,
    path::{Path, PathBuf},
    rc::Rc,
};

actions!(workspace_creation, [ActivateAlternative]);

pub(super) fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new(
            "enter",
            ActivateAlternative,
            Some("FileCreationAlternative"),
        ),
        KeyBinding::new(
            "space",
            ActivateAlternative,
            Some("FileCreationAlternative"),
        ),
    ]);
}

#[derive(Clone)]
struct FolderChoice(ProjectFilePath);

impl SelectItem for FolderChoice {
    type Value = ProjectFilePath;

    fn title(&self) -> SharedString {
        if self.0.is_root() {
            "Project root".into()
        } else {
            self.0.as_str().into()
        }
    }

    fn value(&self) -> &ProjectFilePath {
        &self.0
    }
}

pub(super) struct EntryDraft {
    name: Entity<InputState>,
    destination: Entity<SelectState<Vec<FolderChoice>>>,
    error: Rc<RefCell<Option<String>>>,
    _watch_input: Subscription,
}

impl EntryDraft {
    fn selected_folder(&self, cx: &App) -> ProjectFilePath {
        self.destination
            .read(cx)
            .selected_value()
            .cloned()
            .unwrap_or_default()
    }
}

#[derive(Clone, Copy)]
enum Upload {
    Files,
    Folder,
}

impl Upload {
    fn label(self) -> &'static str {
        match self {
            Self::Files => "Upload file",
            Self::Folder => "Upload folder",
        }
    }

    fn apply(
        self,
        projects: &Path,
        project: &Project,
        folder: &ProjectFilePath,
        paths: &[PathBuf],
    ) -> io::Result<()> {
        match self {
            Self::Files => {
                upload_project_files(projects, project, folder.as_str(), paths).map(|_| ())
            }
            Self::Folder => match paths.first() {
                Some(path) => upload_project_folder(projects, project, folder, path).map(|_| ()),
                None => Ok(()),
            },
        }
    }
}

impl Library {
    pub(super) fn add_items_button(
        &self,
        palette: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        div()
            .id("add-items")
            .tab_index(1)
            .cursor_pointer()
            .rounded_md()
            .w(px(28.))
            .h(px(32.))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .hover(move |style| style.bg(rgb(palette.selection)))
            .focus(move |style| style.bg(rgb(palette.selection)))
            .tooltip(|window, cx| Tooltip::new("Add file or folder").build(window, cx))
            .child(
                svg()
                    .path("refract/plus.svg")
                    .size(px(18.))
                    .text_color(rgb(palette.muted)),
            )
            .on_click(cx.listener(|library, _, window, cx| {
                library.open_create_entry_dialog("", window, cx)
            }))
            .on_key_down(cx.listener(|library, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "enter" || event.keystroke.key == "space" {
                    library.open_create_entry_dialog("", window, cx);
                }
            }))
    }

    pub(super) fn open_create_entry_dialog(
        &mut self,
        folder: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_add_items_dialog(folder, ProjectEntryKind::File, window, cx);
    }

    pub(super) fn open_add_items_dialog(
        &mut self,
        folder: &str,
        initial_kind: ProjectEntryKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy(WriteLane::ENTRY_IDLE) || window.has_active_dialog(cx) {
            return;
        }
        let Some(selection) = &self.selection else {
            return;
        };
        let Some(Ok(tree)) = &selection.tree else {
            return;
        };
        let mut choices = vec![FolderChoice(ProjectFilePath::ROOT)];
        collect_folders(tree, &mut choices);
        let folder = ProjectFilePath::new(folder).unwrap_or_default();
        let folder = if choices.iter().any(|choice| choice.0 == folder) {
            folder
        } else {
            ProjectFilePath::ROOT
        };
        let destination = cx.new(|cx| {
            let mut select = SelectState::new(choices, None, window, cx);
            select.set_selected_value(&folder, window, cx);
            select
        });
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("Enter a name"));
        let error = Rc::new(RefCell::new(None::<String>));
        let clear_error = error.clone();
        let watch_input = cx.subscribe(&name, move |_, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) && clear_error.borrow_mut().take().is_some() {
                cx.notify();
            }
        });
        self.entry_draft = Some(EntryDraft {
            name: name.clone(),
            destination: destination.clone(),
            error: error.clone(),
            _watch_input: watch_input,
        });

        let library = cx.weak_entity();
        let field = name.clone();
        let kind = Rc::new(Cell::new(initial_kind));
        let confirm_focus = cx.focus_handle();
        window.open_dialog(cx, move |dialog, _, app| {
            let submit = library.clone();
            let close = library.clone();
            let palette = Palette::for_theme(app);
            let selected = kind.get();
            let (name_label, create_label) = match selected {
                ProjectEntryKind::File => ("File name", "Create file"),
                ProjectEntryKind::Folder => ("Folder name", "Create folder"),
            };
            let submit_kind = kind.clone();
            let modes = [
                ("create-file-mode", "File", ProjectEntryKind::File),
                ("create-folder-mode", "Folder", ProjectEntryKind::Folder),
            ]
            .into_iter()
            .map(|(id, label, option)| {
                let kind = kind.clone();
                let library = library.clone();
                let error = error.clone();
                panel_button(id, label, move |_, app| {
                    if kind.replace(option) != option {
                        error.borrow_mut().take();
                        let _ = library.update(app, |_, cx| cx.notify());
                    }
                })
                .selected(selected == option)
                .toggled(selected == option)
            });
            let uploads = [
                ("upload-files", Upload::Files),
                ("upload-folder", Upload::Folder),
            ]
            .into_iter()
            .map(|(id, upload)| {
                let library = library.clone();
                panel_button(id, upload.label(), move |window, app| {
                    let _ =
                        library.update(app, |library, cx| library.pick_upload(upload, window, cx));
                })
            });
            dialog
                .title(crate::dialog_title("Add to project"))
                .close_button(false)
                .footer(crate::dialog_form_footer(&confirm_focus, create_label))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_4()
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_2()
                                .child(section_label("Destination", palette))
                                .child(Select::new(&destination).cursor_pointer()),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_2()
                                .child(section_label("Create new", palette))
                                .child(div().flex().gap_2().children(modes))
                                .child(section_label(name_label, palette))
                                .child(Input::new(&field).aria_label(name_label))
                                .children(error.borrow().clone()),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_2()
                                .border_t_1()
                                .border_color(rgb(palette.border))
                                .pt_3()
                                .child(section_label("Upload existing", palette))
                                .child(div().flex().gap_2().children(uploads)),
                        ),
                )
                .on_ok(move |_, window, app| {
                    submit
                        .update(app, |library, cx| {
                            library.submit_create_entry(submit_kind.get(), window, cx)
                        })
                        .unwrap_or(true)
                })
                .on_close(move |_, window, app| {
                    let _ = close.update(app, |library, cx| {
                        library.entry_draft = None;
                        cx.notify();
                    });
                    let owner = close.clone();
                    window.defer(app, move |window, app| {
                        let _ = owner.update(app, |library, cx| {
                            library.resume_navigation(window, cx);
                        });
                    });
                })
        });
        window.defer(cx, move |window, app| {
            name.update(app, |state, cx| state.focus(window, cx))
        });
        cx.notify();
    }

    fn submit_create_entry(
        &mut self,
        kind: ProjectEntryKind,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let (Some(draft), Some(selection)) = (&self.entry_draft, &mut self.selection) else {
            return true;
        };
        let value = draft.name.read(cx).value();
        let name = value.trim();
        if name.is_empty() {
            *draft.error.borrow_mut() = Some("Enter a file or folder name.".into());
            cx.notify();
            return false;
        }
        if name.contains(['/', '\\']) {
            *draft.error.borrow_mut() = Some("Enter a file or folder name without a slash.".into());
            cx.notify();
            return false;
        }
        if ProjectFilePath::validate_component(name).is_err() {
            *draft.error.borrow_mut() = Some(if name.starts_with('.') {
                "Choose a name that begins with a character other than a dot.".into()
            } else {
                "Choose a valid file or folder name.".into()
            });
            cx.notify();
            return false;
        }
        let destination = draft.selected_folder(cx);
        let path = match destination.join_component(name) {
            Ok(path) => path,
            Err(_) => {
                *draft.error.borrow_mut() = Some("Choose a valid file or folder name.".into());
                cx.notify();
                return false;
            }
        };
        let project = selection.project.clone();
        if self.busy(WriteLane::ENTRY_READY) {
            return false;
        }
        let id = project.id.clone();
        let projects = self.projects_dir.clone();
        let build_finished = self.prepare_entry_write();
        let create = cx.background_executor().spawn(async move {
            build_finished.await;
            let result = create_project_entry(&projects, &project, &path, kind);
            (result, project_tree(&projects, &project))
        });
        self.entry_write_task = Some(cx.spawn_in(window, async move |library, cx| {
            let (result, tree) = create.await;
            let _ = library.update_in(cx, |library, window, cx| {
                library.entry_write_task = None;
                if let Some(selection) = &mut library.selection
                    && selection.project.id == id
                {
                    selection.set_tree(tree, cx);
                    match result {
                        Ok(path) => {
                            selection.build.invalidate(cx);
                            selection.expanded_folders.extend(path.ancestors());
                            if kind == ProjectEntryKind::File {
                                library.open_file(path, window, cx);
                            }
                        }
                        Err(error) => {
                            let item = if kind == ProjectEntryKind::File {
                                "file"
                            } else {
                                "folder"
                            };
                            library.show_toast(
                                format!("Couldn’t create {item}. {error}"),
                                true,
                                window,
                                cx,
                            );
                        }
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
        true
    }

    fn pick_upload(&mut self, upload: Upload, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(draft), Some(selection)) = (&self.entry_draft, &self.selection) else {
            return;
        };
        if self.busy(WriteLane::ENTRY_READY) {
            *draft.error.borrow_mut() =
                Some("Wait for the current project operation to finish.".into());
            cx.notify();
            return;
        }
        let folder = draft.selected_folder(cx);
        let project = selection.project.clone();
        let project_id = project.id.clone();
        let projects = self.projects_dir.clone();
        self.entry_draft = None;
        window.close_dialog(cx);
        let select_files = matches!(upload, Upload::Files);
        let pick = cx.prompt_for_paths(PathPromptOptions {
            files: select_files,
            directories: !select_files,
            multiple: select_files,
            prompt: Some(upload.label().into()),
        });
        let executor = cx.background_executor().clone();
        self.entry_write_task = Some(cx.spawn_in(window, async move |library, cx| {
            let (error, tree) = match pick.await {
                Ok(Ok(Some(paths))) if !paths.is_empty() => {
                    let Ok(build_finished) =
                        library.update(cx, |library, _| library.prepare_entry_write())
                    else {
                        return;
                    };
                    build_finished.await;
                    executor
                        .spawn(async move {
                            let error = upload
                                .apply(&projects, &project, &folder, &paths)
                                .err()
                                .map(|error| error.to_string());
                            (error, Some(project_tree(&projects, &project)))
                        })
                        .await
                }
                Ok(Err(error)) => (Some(error.to_string()), None),
                _ => (None, None),
            };
            let _ = library.update_in(cx, |library, window, cx| {
                library.entry_write_task = None;
                if let Some(selection) = &mut library.selection
                    && selection.project.id == project_id
                {
                    if let Some(tree) = tree {
                        library.tree_task = None;
                        selection.set_tree(tree, cx);
                        selection.build.invalidate(cx);
                    }
                    if let Some(error) = error {
                        let action = if select_files {
                            "upload files"
                        } else {
                            "upload folder"
                        };
                        library.show_toast(format!("Couldn’t {action}. {error}"), true, window, cx);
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
}

fn collect_folders(entries: &[ProjectEntry], folders: &mut Vec<FolderChoice>) {
    for entry in entries {
        if let Some(children) = &entry.children {
            folders.push(FolderChoice(entry.path.clone()));
            collect_folders(children, folders);
        }
    }
}

fn panel_button(
    id: &'static str,
    label: &'static str,
    activate: impl Fn(&mut Window, &mut App) + Clone + 'static,
) -> Button {
    let keyboard = activate.clone();
    Button::new(id)
        .cursor_pointer()
        .outline()
        .label(label)
        .key_context("FileCreationAlternative")
        .on_action(move |_: &ActivateAlternative, window, app| keyboard(window, app))
        .on_click(move |_, window, app| activate(window, app))
}

fn section_label(label: &'static str, palette: Palette) -> impl IntoElement {
    div().text_sm().text_color(rgb(palette.muted)).child(label)
}

#[cfg(all(test, feature = "ui-tests"))]
mod tests {
    use super::*;
    use crate::initialize_app;
    use gpui::TestAppContext;
    use gpui_component::Root;
    use refract_native::create_project;
    use std::fs;

    #[gpui::test]
    fn creates_a_folder_and_opens_a_new_file_in_the_chosen_folder(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        let folder = projects.join(&project.id);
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
        let (cancel, release) =
            cx.update(|_, app| library.update(app, |view, cx| view.hold_test_build(cx)));
        // From the sidebar toggle, Tab reaches Files, Chats, then Add.
        cx.update(|window, app| {
            let focus = library.read(app).sidebar_collapse_focus.clone();
            window.focus(&focus, app);
        });
        cx.simulate_keystrokes("tab tab tab enter");
        cx.update(|window, app| assert!(window.has_active_dialog(app)));
        cx.simulate_keystrokes("enter");
        cx.update(|window, app| {
            assert!(window.has_active_dialog(app));
            let draft = library.read(app).entry_draft.as_ref().unwrap();
            assert_eq!(
                draft.error.borrow().as_deref(),
                Some("Enter a file or folder name.")
            );
        });
        // The creation modes precede the name field in tab order.
        cx.simulate_keystrokes("shift-tab enter");
        cx.update(|window, app| {
            assert!(window.has_active_dialog(app));
            assert!(
                library
                    .read(app)
                    .entry_draft
                    .as_ref()
                    .unwrap()
                    .error
                    .borrow()
                    .is_none()
            );
        });
        cx.simulate_keystrokes("tab");
        cx.simulate_input("sections");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(cancel.load(std::sync::atomic::Ordering::Relaxed));
        assert!(!folder.join("sections").exists());
        cx.update(|_, app| {
            library.update(app, |view, _| {
                assert!(view.selection.as_ref().unwrap().build.queued);
                view.build_task = None;
                release.close();
            });
        });
        cx.run_until_parked();
        assert!(folder.join("sections").is_dir());
        cx.update(|window, app| {
            assert!(!window.has_active_dialog(app));
            assert_eq!(
                library
                    .read(app)
                    .selection
                    .as_ref()
                    .unwrap()
                    .file
                    .as_deref(),
                Some("main.tex")
            );
            library.update(app, |view, cx| {
                view.open_create_entry_dialog("sections", window, cx)
            });
        });
        cx.update(|_, app| {
            let draft = library.read(app).entry_draft.as_ref().unwrap();
            assert_eq!(
                draft
                    .destination
                    .read(app)
                    .selected_value()
                    .map(|path| path.as_str()),
                Some("sections")
            );
        });
        cx.simulate_input("references.bib");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(
            fs::read(folder.join("sections/references.bib"))
                .unwrap()
                .is_empty()
        );
        cx.update(|window, app| {
            assert!(!window.has_active_dialog(app));
            let selection = library.read(app).selection.as_ref().unwrap();
            assert_eq!(selection.file.as_deref(), Some("sections/references.bib"));
            assert!(selection.expanded_folders.contains("sections"));
            assert_eq!(selection.tabs.len(), 2);
        });
        for (parent, action, name) in [
            ("sections", "file-actions/sections", "appendices"),
            (
                "sections/appendices",
                "file-actions/sections/appendices",
                "figures",
            ),
        ] {
            cx.refresh().unwrap();
            // Flush the creation completion and draw it: the
            // harness does not draw between the parked completion
            // task and this bounds read.
            cx.update(|window, app| {
                let _ = window.draw(app);
            });
            let actions = cx.debug_bounds(action).unwrap();
            cx.simulate_click(actions.center(), gpui::Modifiers::none());
            cx.simulate_keystrokes("up up enter");
            cx.simulate_input(name);
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
            assert!(folder.join(parent).join(name).is_dir());
        }
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.open_create_entry_dialog("", window, cx)
            });
        });
        cx.simulate_input("discarded.tex");
        let outside = gpui::point(px(8.), px(80.));
        cx.update(|window, app| {
            assert!(window.has_active_dialog(app));
            let draft = library.read(app).entry_draft.as_ref().unwrap();
            assert_eq!(draft.name.read(app).value().as_str(), "discarded.tex");
            window.draw(app).clear(app);
        });
        cx.simulate_click(outside, gpui::Modifiers::default());
        cx.run_until_parked();
        cx.update(|window, app| {
            assert!(!window.has_active_dialog(app));
            assert!(library.read(app).entry_draft.is_none());
        });
        assert!(!folder.join("discarded.tex").exists());
    }
}
