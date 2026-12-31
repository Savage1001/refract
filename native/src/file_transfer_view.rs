use super::{Library, Navigation, Palette, WriteLane};
use gpui::{Context, KeyDownEvent, Window, div, prelude::*, px, rgb, svg};
use gpui_component::{WindowExt, tooltip::Tooltip};
use refract_native::{
    Project, ProjectFilePath, download_project_file, export_project_zip, tex::save_compiled_pdf,
};
use std::{
    io,
    path::{Path, PathBuf},
};

#[cfg(windows)]
mod save_dialog;

enum Transfer {
    File(ProjectFilePath),
    Zip,
    Pdf(PathBuf),
}

impl Transfer {
    fn suggested_name(&self) -> &str {
        match self {
            Self::File(path) => path.name(),
            Self::Zip => "project.zip",
            Self::Pdf(_) => "main.pdf",
        }
    }

    fn operation(&self) -> &'static str {
        match self {
            Self::File(_) => "download file",
            Self::Zip => "export project",
            Self::Pdf(_) => "download PDF",
        }
    }

    fn success_message(&self) -> &'static str {
        match self {
            Self::File(_) => "File downloaded",
            Self::Zip => "Project exported",
            Self::Pdf(_) => "PDF downloaded",
        }
    }

    fn write(self, projects: &Path, project: &Project, destination: &Path) -> io::Result<()> {
        match self {
            Self::File(path) => download_project_file(projects, project, &path, destination),
            Self::Zip => export_project_zip(projects, project, destination),
            Self::Pdf(path) => save_compiled_pdf(&path, destination),
        }
    }
}

impl Library {
    pub(super) fn export_project_button(
        &self,
        palette: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        div()
            .id("export-project")
            .debug_selector(|| "export-project".to_owned())
            .tab_index(5)
            .cursor_pointer()
            .w(px(26.))
            .h(px(24.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(5.))
            .border_1()
            .border_color(rgb(palette.input_border))
            .focus(move |style| style.bg(rgb(palette.selection)))
            .hover(move |style| style.bg(rgb(palette.selection)))
            .tooltip(|window, cx| Tooltip::new("Export project").build(window, cx))
            .child(
                svg()
                    .path("refract/export.svg")
                    .size(px(18.))
                    .text_color(rgb(palette.muted)),
            )
            .on_click(cx.listener(|library, _, window, cx| {
                library.start_file_transfer(Transfer::Zip, window, cx)
            }))
            .on_key_down(cx.listener(|library, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "enter" || event.keystroke.key == "space" {
                    library.start_file_transfer(Transfer::Zip, window, cx);
                }
            }))
    }

    pub(super) fn download_file(
        &mut self,
        path: ProjectFilePath,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start_file_transfer(Transfer::File(path), window, cx);
    }

    pub(super) fn download_built_pdf(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(path) = self
            .selection
            .as_ref()
            .and_then(|selection| selection.build.pdf())
            .map(Path::to_path_buf)
        {
            self.start_file_transfer(Transfer::Pdf(path), window, cx);
        }
    }

    fn start_file_transfer(
        &mut self,
        transfer: Transfer,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.has_active_dialog(cx) {
            return;
        }
        let ready = !self.busy(WriteLane::PROJECT_IDLE);
        let scope = match &transfer {
            Transfer::File(path) => Navigation::CloseFile(path.clone()),
            Transfer::Zip | Transfer::Pdf(_) => Navigation::Projects,
        };
        let has_edits = self.has_unsaved_changes(&scope, cx);
        let Some(selection) = &mut self.selection else {
            return;
        };
        let action = transfer.operation();
        if !ready || has_edits {
            self.show_toast(
                format!("Couldn’t {action}. Save pending changes and try again."),
                true,
                window,
                cx,
            );
            cx.notify();
            return;
        }

        let project = selection.project.clone();
        let id = project.id.clone();
        let projects = self.projects_dir.clone();
        let directory = if cfg!(windows) {
            PathBuf::new()
        } else {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_default()
        };
        #[cfg(windows)]
        let native_destination = match &transfer {
            Transfer::Zip => Some(save_dialog::FileType::Zip),
            Transfer::Pdf(_) => Some(save_dialog::FileType::Pdf),
            Transfer::File(path) if path.name().to_ascii_lowercase().ends_with(".pdf") => {
                Some(save_dialog::FileType::Pdf)
            }
            _ => None,
        }
        .and_then(|kind| {
            crate::window_chrome::hwnd(window)
                .map(|owner| save_dialog::prompt(owner, transfer.suggested_name(), kind))
        });
        #[cfg(not(windows))]
        let native_destination = None::<std::future::Ready<Result<Option<PathBuf>, String>>>;
        let destination = native_destination
            .is_none()
            .then(|| cx.prompt_for_new_path(&directory, Some(transfer.suggested_name())));
        let success = transfer.success_message();
        let executor = cx.background_executor().clone();
        self.entry_write_task = Some(cx.spawn_in(window, async move |library, cx| {
            let destination = match native_destination {
                Some(destination) => destination.await,
                None => match destination.expect("GPUI save picker").await {
                    Ok(result) => result.map_err(|error| error.to_string()),
                    Err(_) => Ok(None),
                },
            };
            let result = match destination {
                Ok(Some(path)) => {
                    executor
                        .spawn(async move {
                            transfer
                                .write(&projects, &project, &path)
                                .map(|()| Some(success))
                                .map_err(|error| error.to_string())
                        })
                        .await
                }
                Err(error) => Err(error),
                Ok(None) => Ok(None),
            };
            let _ = library.update_in(cx, |library, window, cx| {
                library.entry_write_task = None;
                if library
                    .selection
                    .as_ref()
                    .is_some_and(|selection| selection.project.id == id)
                {
                    match result {
                        Ok(Some(message)) => library.show_toast(message, false, window, cx),
                        Ok(None) => {}
                        Err(error) => library.show_toast(
                            format!("Couldn’t {action}. {error}"),
                            true,
                            window,
                            cx,
                        ),
                    }
                }
                library.resume_after_write(window, cx);
            });
        }));
        cx.notify();
    }
}

#[cfg(all(test, feature = "ui-tests"))]
mod tests {
    use super::*;
    use crate::initialize_app;
    use gpui::{Modifiers, MouseButton, TestAppContext};
    use refract_native::create_project;
    use std::fs;
    use zip::ZipArchive;

    #[gpui::test]
    fn downloads_binary_files_and_exports_the_zip_through_the_save_picker(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        fs::write(projects.join(&project.id).join("attachment.bin"), [0, 255]).unwrap();
        cx.update(initialize_app);
        let (library, cx) = crate::test_support::mount_library(cx, projects.clone());
        cx.update(|window, app| {
            library.update(app, |view, cx| view.open_project(project, window, cx));
        });
        cx.run_until_parked();

        let row = cx.debug_bounds("tree/attachment.bin").unwrap();
        cx.simulate_mouse_down(row.center(), MouseButton::Right, Modifiers::none());
        cx.simulate_mouse_up(row.center(), MouseButton::Right, Modifiers::none());
        cx.simulate_keystrokes("down enter");
        let download = profile.path().join("download.bin");
        cx.simulate_new_path_selection(|_| Some(download.clone()));
        cx.run_until_parked();
        assert_eq!(fs::read(download).unwrap(), [0, 255]);

        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.save_queue.push_back(crate::SourceSave {
                    file: ProjectFilePath::new("main.tex").unwrap(),
                    explicit: false,
                });
                view.start_file_transfer(Transfer::Zip, window, cx);
                view.save_queue.clear();
                assert_eq!(view.toasts.len(), 2);
                assert_eq!(view.toasts[0].message, "File downloaded");
                assert_eq!(
                    view.toasts[1].message,
                    "Couldn’t export project. Save pending changes and try again."
                );
                assert!(view.toasts[1].error);
            });
        });
        cx.executor()
            .advance_clock(crate::workspace_motion::LAYOUT_DURATION / 4);
        cx.refresh().unwrap();
        let dismiss = cx
            .debug_bounds(
                "dismiss-toast/Couldn’t export project. Save pending changes and try again.",
            )
            .unwrap();
        cx.simulate_click(dismiss.center(), Modifiers::none());
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                assert_eq!(view.toasts.len(), 2);
                assert_eq!(view.toasts[0].message, "File downloaded");
                assert!(view.toasts[1].exit_at <= cx.background_executor().now());
                view.show_toast("Export blocked", true, window, cx);
            });
        });
        cx.executor().advance_clock(
            crate::workspace_motion::LAYOUT_DURATION - std::time::Duration::from_millis(1),
        );
        cx.run_until_parked();
        cx.update(|_, app| assert_eq!(library.read(app).toasts.len(), 3));
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(1));
        cx.run_until_parked();
        cx.update(|_, app| {
            let view = library.read(app);
            assert_eq!(view.toasts.len(), 2);
            assert_eq!(view.toasts[0].message, "File downloaded");
            assert_eq!(view.toasts[1].message, "Export blocked");
        });
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(2250));
        cx.run_until_parked();
        cx.update(|_, app| {
            let view = library.read(app);
            assert_eq!(view.toasts.len(), 1);
            assert!(view.toasts[0].error);
        });
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(4));
        cx.run_until_parked();
        cx.update(|_, app| assert!(library.read(app).toasts.is_empty()));

        let button = cx.debug_bounds("export-project").unwrap();
        cx.simulate_click(button.center(), Modifiers::none());
        cx.simulate_new_path_selection(|_| None);
        cx.run_until_parked();
        cx.update(|_, app| {
            let view = library.read(app);
            assert!(view.entry_write_task.is_none());
            assert!(view.toasts.iter().all(|toast| !toast.error));
        });
        cx.simulate_keystrokes("enter");
        let zip = profile.path().join("paper.zip");
        cx.simulate_new_path_selection(|_| Some(zip.clone()));
        cx.run_until_parked();
        let mut archive = ZipArchive::new(fs::File::open(zip).unwrap()).unwrap();
        assert!(archive.by_name("attachment.bin").is_ok());
        assert!(archive.by_name("main.tex").is_ok());
        cx.update(|_, app| assert_eq!(library.read(app).toasts[0].message, "Project exported"));
    }
}
