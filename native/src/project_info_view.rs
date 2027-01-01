use super::{DESKTOP_SCROLLBAR_WIDTH, Library, Palette, Selection, WriteLane, desktop_scrollbar};
use chrono::Local;
use gpui::{
    Context, Entity, KeyDownEvent, ScrollHandle, SharedString, Subscription, Window, div,
    prelude::*, px, rgb,
};
use gpui_component::{
    scroll::ScrollbarAxis,
    select::{Select, SelectEvent, SelectItem, SelectState},
};
use refract_native::{Project, ProjectSetting, tex::LatexEngine, update_project_setting};
use std::collections::VecDeque;

#[derive(Clone)]
struct EngineChoice(LatexEngine);

impl SelectItem for EngineChoice {
    type Value = LatexEngine;

    fn title(&self) -> SharedString {
        match self.0 {
            LatexEngine::PdfLatex => "pdfLaTeX",
            LatexEngine::XeLatex => "XeLaTeX",
            LatexEngine::LuaLatex => "LuaLaTeX",
            LatexEngine::BloodTex => "BloodTex (Experimental)",
        }
        .into()
    }

    fn value(&self) -> &LatexEngine {
        &self.0
    }
}

pub(super) struct ProjectInfoState {
    engine: Entity<SelectState<Vec<EngineChoice>>>,
    scroll: ScrollHandle,
    _engine_change: Subscription,
}

/// The lightweight queue behind project-setting writes (the LaTeX engine
/// and draft mode). It lives on `Selection`, not on
/// [`ProjectInfoState`], so settings such as draft mode can be changed
/// from the PDF preview toolbar before Project Info is ever opened;
/// `ProjectInfoState` only holds the Project Info widgets.
#[derive(Default)]
pub(super) struct ProjectSettingsState {
    pub(super) pending: VecDeque<ProjectSetting>,
    pub(super) writing: Option<ProjectSetting>,
    pub(super) error: Option<String>,
}

impl ProjectSettingsState {
    pub(super) fn draft_mode(&self, saved: bool) -> bool {
        self.pending
            .iter()
            .rev()
            .copied()
            .chain(self.writing)
            .find_map(|setting| match setting {
                ProjectSetting::DraftMode(enabled) => Some(enabled),
                ProjectSetting::Engine(_) => None,
            })
            .unwrap_or(saved)
    }

    pub(super) fn is_pending(&self, mut matches: impl FnMut(ProjectSetting) -> bool) -> bool {
        self.pending
            .iter()
            .copied()
            .chain(self.writing)
            .any(&mut matches)
    }

    pub(super) fn draft_pending(&self) -> bool {
        self.is_pending(|setting| matches!(setting, ProjectSetting::DraftMode(_)))
    }

    pub(super) fn engine_pending(&self) -> bool {
        self.is_pending(|setting| matches!(setting, ProjectSetting::Engine(_)))
    }
}

impl Library {
    pub(super) fn apply_assistant_engine_change(
        &mut self,
        project: Project,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(selection) = self
            .selection
            .as_mut()
            .filter(|s| s.project.id == project.id)
        else {
            return;
        };
        selection.project = project.clone();
        selection.build.invalidate(cx);
        if !selection.project_settings.engine_pending()
            && let Some(info) = &selection.project_info
            && let Ok(engine) = project.latex_engine()
        {
            info.engine.update(cx, |state, cx| {
                state.set_selected_value(&engine, window, cx);
            });
        }
        self.cancel_realtime_preview();
        self.publish_project_settings(project, window, cx);
        cx.notify();
    }

    fn publish_project_settings(
        &mut self,
        project: Project,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(tab) = self.tab.as_ref().filter(|tab| !tab.is_home()) {
            tab.defer(window, cx, move |tabs, _, cx| {
                tabs.update_project(project, cx);
            });
        } else if let Some(Ok(projects)) = &mut self.projects {
            self.catalog.replace_project(projects, project);
        }
    }

    pub(super) fn load_project_info(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(selection) = &mut self.selection else {
            return;
        };
        if selection.project_info.is_none() {
            let current = selection.project.latex_engine().ok();
            let choices = [
                LatexEngine::PdfLatex,
                LatexEngine::XeLatex,
                LatexEngine::LuaLatex,
                #[cfg(all(windows, target_arch = "x86_64"))]
                LatexEngine::BloodTex,
            ]
            .into_iter()
            .map(EngineChoice)
            .collect::<Vec<_>>();
            let engine = cx.new(|cx| {
                let mut state = SelectState::new(choices, None, window, cx);
                if let Some(engine) = current {
                    state.set_selected_value(&engine, window, cx);
                }
                state
            });
            let engine_change = cx.subscribe_in(
                &engine,
                window,
                |library, _, event: &SelectEvent<Vec<EngineChoice>>, window, cx| {
                    if let SelectEvent::Confirm(Some(engine)) = event {
                        library.queue_project_setting(ProjectSetting::Engine(*engine), window, cx);
                    }
                },
            );
            selection.project_info = Some(ProjectInfoState {
                engine,
                scroll: ScrollHandle::new(),
                _engine_change: engine_change,
            });
        }
        cx.notify();
    }

    fn queue_project_setting(
        &mut self,
        setting: ProjectSetting,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(selection) = &mut self.selection else {
            return;
        };
        let saved = match setting {
            ProjectSetting::Engine(engine) => selection.project.latex_engine().ok() == Some(engine),
            ProjectSetting::DraftMode(enabled) => selection.project.draft_mode() == enabled,
        };
        {
            let queue = &mut selection.project_settings;
            if saved && queue.writing.is_none() && queue.pending.is_empty() {
                return;
            }
            queue.pending.retain(|queued| {
                std::mem::discriminant(queued) != std::mem::discriminant(&setting)
            });
            queue.pending.push_back(setting);
            queue.error = None;
        }
        selection.build.invalidate(cx);
        self.cancel_realtime_preview();
        self.saved_build_revision = self.preview_revision;
        self.displayed_preview_revision = self.preview_revision;
        self.start_pending_project_setting(window, cx);
        cx.notify();
    }

    pub(super) fn toggle_draft_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(next) = self.selection.as_ref().map(|selection| {
            !selection
                .project_settings
                .draft_mode(selection.project.draft_mode())
        }) else {
            return;
        };
        self.queue_project_setting(ProjectSetting::DraftMode(next), window, cx);
    }

    pub(super) fn start_pending_project_setting(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy(WriteLane::PROJECT_IDLE) {
            return;
        }
        let Some(selection) = &mut self.selection else {
            return;
        };
        let Some(setting) = selection.project_settings.pending.pop_front() else {
            return;
        };
        selection.project_settings.writing = Some(setting);
        let project = selection.project.clone();
        let id = project.id.clone();
        let projects = self.projects_dir.clone();
        let write = cx
            .background_executor()
            .spawn(async move { update_project_setting(&projects, &project, setting) });
        self.entry_write_task = Some(cx.spawn_in(window, async move |library, cx| {
            let updated = write.await;
            let _ = library.update_in(cx, |library, window, cx| {
                library.entry_write_task = None;
                if let Some(selection) = &mut library.selection
                    && selection.project.id == id
                {
                    selection.project_settings.writing = None;
                    match updated {
                        Ok(project) => {
                            selection.project_settings.error = None;
                            selection.project = project.clone();
                            library.publish_project_settings(project, window, cx);
                        }
                        Err(error) => {
                            let revert_engine = matches!(setting, ProjectSetting::Engine(_))
                                && !selection.project_settings.engine_pending()
                                && selection.project_info.is_some();
                            selection.project_settings.error =
                                Some(format!("Couldn’t update project settings. {error}"));
                            if revert_engine
                                && let Some(info) = &selection.project_info
                                && let Ok(engine) = selection.project.latex_engine()
                            {
                                let engine_state = info.engine.clone();
                                engine_state.update(cx, |state, cx| {
                                    state.set_selected_value(&engine, window, cx)
                                });
                            }
                        }
                    }
                }
                library.resume_after_write(window, cx);
            });
        }));
        cx.notify();
    }

    fn reveal_root_document(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(selection) = &self.selection else {
            return;
        };
        let root = selection.project.root_path().unwrap_or_else(|| {
            refract_native::ProjectFilePath::new("main.tex").expect("valid fallback root")
        });
        self.reveal_workspace_pane(refract_native::workspace_layout::Pane::Editor, window, cx);
        self.open_file(root.clone(), window, cx);
        let Some(selection) = &mut self.selection else {
            return;
        };
        if let Some(Ok(editor)) = selection
            .tabs
            .iter()
            .find(|tab| tab.path == root)
            .and_then(|tab| tab.editor.as_ref())
        {
            let editor = editor.state.clone();
            window.defer(cx, move |window, cx| {
                editor.update(cx, |input, cx| input.focus(window, cx))
            });
        } else {
            selection.focus_source_on_load = true;
        }
    }

    pub(super) fn project_info_pane(
        &self,
        selection: &Selection,
        palette: Palette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let created = selection
            .project
            .created_utc
            .map(|date| date.with_timezone(&Local).format("%-m/%-d/%Y").to_string())
            .unwrap_or_else(|| "Invalid Date".into());
        let project = &selection.project;
        let facts = div()
            .overflow_hidden()
            .rounded(px(8.))
            .border_1()
            .border_color(rgb(palette.border))
            .text_size(px(12.))
            .mb(px(24.))
            .child(fact("Name", project.name.clone(), palette).border_b_1())
            .child(
                fact(
                    "Root file",
                    div()
                        .id("root-file")
                        .role(gpui::Role::Button)
                        .aria_label(project.root_file().to_owned())
                        .tab_index(5)
                        .cursor_pointer()
                        .underline()
                        .text_color(rgb(palette.focus))
                        .focus(move |style| style.bg(rgb(palette.selection)))
                        .child(project.root_file().to_owned())
                        .on_click(cx.listener(|library, _, window, cx| {
                            library.reveal_root_document(window, cx)
                        }))
                        .on_key_down(cx.listener(|library, event: &KeyDownEvent, window, cx| {
                            if event.keystroke.key == "enter" || event.keystroke.key == "space" {
                                library.reveal_root_document(window, cx);
                            }
                        })),
                    palette,
                )
                .border_b_1(),
            )
            .child(fact("Created", created, palette));
        let body = div()
            .w_full()
            .flex()
            .flex_col()
            .p(px(24.))
            .when(!cfg!(target_os = "macos"), |body| {
                body.pr(px(24.) + DESKTOP_SCROLLBAR_WIDTH)
            })
            .child(div().mb(px(20.)).child(crate::tool_heading("Project Info")))
            .child(facts)
            .children(selection.project_info.as_ref().map(|info| {
                let engine_pending = selection.project_settings.engine_pending();
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .max_w(px(600.))
                    .text_size(px(12.))
                    .child("LaTeX engine")
                    .child(
                        Select::new(&info.engine)
                            .when(!engine_pending, |select| select.cursor_pointer())
                            .accessibility_label("LaTeX engine")
                            .w(px(240.))
                            .max_w_full()
                            .h(px(36.))
                            .text_size(px(12.))
                            .border_color(rgb(palette.form_border))
                            .disabled(engine_pending),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(rgb(palette.muted))
                            .child("Choose the compiler used to build this project."),
                    )
                    .children(
                        selection
                            .project_settings
                            .error
                            .clone()
                            .map(|error| div().text_color(rgb(palette.warning)).child(error)),
                    )
            }));
        div()
            .id("project-info")
            .size_full()
            .relative()
            .child(
                div()
                    .id("project-info-scroll")
                    .size_full()
                    .overflow_y_scroll()
                    .when_some(selection.project_info.as_ref(), |area, info| {
                        area.track_scroll(&info.scroll)
                    })
                    .child(body),
            )
            .children(
                selection.project_info.as_ref().map(|info| {
                    desktop_scrollbar(&info.scroll, palette).axis(ScrollbarAxis::Vertical)
                }),
            )
    }
}

fn fact(label: &'static str, value: impl IntoElement, palette: Palette) -> gpui::Div {
    div()
        .flex()
        .items_start()
        .px(px(14.))
        .py(px(12.))
        .gap(px(12.))
        .border_color(rgb(palette.border))
        .child(
            div()
                .flex_1()
                .min_w(px(85.))
                .text_color(rgb(palette.muted))
                .child(label),
        )
        .child(div().flex_1().flex_grow(2.).min_w(px(0.)).child(value))
}

#[cfg(all(test, feature = "ui-tests"))]
mod tests {
    use super::*;
    use crate::initialize_app;
    use gpui::{Modifiers, TestAppContext};
    use gpui_component::Root;
    use refract_native::{
        assistant_tools::AssistantTools,
        conversation::ConversationId,
        create_project,
        tex::{BuildResult, build_settings},
    };
    use std::{
        fs, io,
        path::Path,
        sync::{Arc, atomic::AtomicBool},
    };

    fn fixture_compile(
        path: &Path,
        project: &Project,
        _: &AtomicBool,
        _: bool,
    ) -> io::Result<BuildResult> {
        let config = build_settings(path, project)?;
        let pdf = path.join(&project.id).join(".refract-build/main.pdf");
        fs::create_dir_all(pdf.parent().unwrap())?;
        fs::write(
            &pdf,
            format!(
                "%PDF-fixture\n{} draft={}",
                config.engine.name(),
                config.draft_mode
            ),
        )?;
        Ok(BuildResult {
            cached: false,
            arguments: Vec::new(),
            exit_code: Some(0),
            log: String::new(),
            pdf: Some(pdf),
            cancelled: false,
        })
    }

    #[gpui::test]
    fn project_info_tracks_agent_engine_changes_while_open(cx: &mut TestAppContext) {
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        cx.update(initialize_app);
        let (library, cx) = crate::test_support::mount_library(cx, projects.clone());
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.open_project(project.clone(), window, cx);
                view.load_project_info(window, cx);
            });
        });
        let (send, changes) = std::sync::mpsc::channel();
        let mut tools = AssistantTools::new(
            projects,
            project,
            ConversationId::default(),
            Arc::new(AtomicBool::new(false)),
        )
        .with_engine_change_handler(move |project| send.send(project).unwrap());

        for engine in [LatexEngine::XeLatex, LatexEngine::PdfLatex] {
            tools
                .call(
                    "project_set_engine",
                    serde_json::json!({"engine": engine.name()}),
                )
                .unwrap();
            let project = changes.try_recv().unwrap();
            cx.update(|window, app| {
                library.update(app, |view, cx| {
                    view.apply_assistant_engine_change(project, window, cx);
                    let selection = view.selection.as_ref().unwrap();
                    let selector = selection.project_info.as_ref().unwrap().engine.read(cx);
                    assert_eq!(selector.selected_value(), Some(&engine));
                    assert_eq!(selection.project.latex_engine().unwrap(), engine);
                    assert!(!selection.project_settings.engine_pending());
                });
            });
        }
    }

    #[gpui::test]
    fn project_info_applies_saved_engine_to_the_next_build(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        cx.update(initialize_app);
        let (library, cx) = crate::test_support::mount_library(cx, projects.clone());
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.test_compiler = Some(fixture_compile);
                view.open_project(project, window, cx);
            });
        });
        cx.run_until_parked();
        let tools = cx.debug_bounds("project-tools").unwrap();
        cx.simulate_click(tools.center(), Modifiers::none());
        let info = cx.debug_bounds("tool-info").unwrap();
        cx.simulate_click(info.center(), Modifiers::none());
        cx.update(|window, app| {
            let view = library.read(app);
            let selection = view.selection.as_ref().unwrap();
            assert_eq!(selection.tool, Some(crate::WorkspaceTool::ProjectInfo));
            let engine = selection.project_info.as_ref().unwrap().engine.clone();
            engine.update(app, |state, cx| {
                state.set_selected_value(&LatexEngine::XeLatex, window, cx);
                cx.emit(SelectEvent::Confirm(Some(LatexEngine::XeLatex)));
            });
        });
        cx.run_until_parked();
        cx.update(|_, app| {
            let selection = library.read(app).selection.as_ref().unwrap();
            assert_eq!(
                selection.project.latex_engine().unwrap(),
                LatexEngine::XeLatex
            );
            assert!(!selection.project.draft_mode());
            let pdf = selection
                .build
                .pdf()
                .expect("new settings should trigger a build");
            assert!(
                fs::read_to_string(pdf)
                    .unwrap()
                    .contains("xelatex draft=false")
            );
        });
    }

    #[gpui::test]
    fn project_info_change_updates_the_home_record_of_an_open_tab(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        let id = project.id.clone();
        cx.update(initialize_app);
        let mut tabs = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view =
                cx.new(|cx| crate::project_tabs::ProjectTabs::new(projects.clone(), window, cx));
            tabs = Some(view.clone());
            Root::new(view, window, cx)
        });
        let tabs = tabs.unwrap();
        cx.update(|window, app| {
            tabs.update(app, |tabs, cx| tabs.open_project(project, window, cx));
        });
        cx.run_until_parked();
        let tab_view = cx.update(|_, app| tabs.read(app).active_view().clone());
        cx.update(|window, app| {
            tab_view.update(app, |view, cx| {
                view.test_compiler = Some(fixture_compile);
                view.load_project_info(window, cx);
            });
            let engine = tab_view
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .project_info
                .as_ref()
                .unwrap()
                .engine
                .clone();
            engine.update(app, |state, cx| {
                state.set_selected_value(&LatexEngine::XeLatex, window, cx);
                cx.emit(SelectEvent::Confirm(Some(LatexEngine::XeLatex)));
            });
        });
        cx.run_until_parked();

        let home = cx.update(|_, app| tabs.read(app).home.clone());
        cx.update(|_, app| {
            let home = home.read(app);
            assert_eq!(
                home.open_projects[&id].latex_engine().unwrap(),
                LatexEngine::XeLatex
            );
            let records = home.projects.as_ref().unwrap().as_ref().unwrap();
            assert_eq!(
                records
                    .iter()
                    .find(|record| record.id == id)
                    .unwrap()
                    .latex_engine()
                    .unwrap(),
                LatexEngine::XeLatex
            );
            assert_eq!(
                tab_view
                    .read(app)
                    .selection
                    .as_ref()
                    .unwrap()
                    .project
                    .latex_engine()
                    .unwrap(),
                LatexEngine::XeLatex
            );
        });
    }

    #[gpui::test]
    fn draft_mode_without_project_info_updates_the_home_record_of_an_open_tab(
        cx: &mut TestAppContext,
    ) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        let id = project.id.clone();
        cx.update(initialize_app);
        let mut tabs = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view =
                cx.new(|cx| crate::project_tabs::ProjectTabs::new(projects.clone(), window, cx));
            tabs = Some(view.clone());
            Root::new(view, window, cx)
        });
        let tabs = tabs.unwrap();
        cx.update(|window, app| {
            tabs.update(app, |tabs, cx| tabs.open_project(project, window, cx));
        });
        cx.run_until_parked();
        let tab_view = cx.update(|_, app| tabs.read(app).active_view().clone());
        // Draft mode is toggled without ever opening Project Info: the
        // settings queue lives on the selection, not on the (absent)
        // Project Info state.
        cx.update(|window, app| {
            tab_view.update(app, |view, cx| {
                view.test_compiler = Some(fixture_compile);
                assert!(view.selection.as_ref().unwrap().project_info.is_none());
                view.toggle_draft_mode(window, cx);
            });
        });
        cx.run_until_parked();

        let home = cx.update(|_, app| tabs.read(app).home.clone());
        cx.update(|_, app| {
            let home = home.read(app);
            assert!(home.open_projects[&id].draft_mode());
            let records = home.projects.as_ref().unwrap().as_ref().unwrap();
            assert!(
                records
                    .iter()
                    .find(|record| record.id == id)
                    .unwrap()
                    .draft_mode()
            );
            let selection = tab_view.read(app).selection.as_ref().unwrap();
            assert!(selection.project_info.is_none());
            assert!(selection.project.draft_mode());
            let pdf = selection
                .build
                .pdf()
                .expect("draft mode should trigger a build");
            assert!(fs::read_to_string(pdf).unwrap().contains("draft=true"));
        });

        cx.update(|window, app| {
            tab_view.update(app, |view, cx| view.toggle_draft_mode(window, cx));
        });
        cx.run_until_parked();
        cx.update(|_, app| {
            let home = home.read(app);
            assert!(!home.open_projects[&id].draft_mode());
            let selection = tab_view.read(app).selection.as_ref().unwrap();
            assert!(!selection.project.draft_mode());
            let pdf = selection
                .build
                .pdf()
                .expect("draft mode should trigger a build");
            assert!(fs::read_to_string(pdf).unwrap().contains("draft=false"));
        });
    }
}
