mod workspace;

use super::{ProjectTabs, WindowExit};
use crate::{Library, Navigation, initialize_app, synctex_view::SyncResult};
use gpui::{
    AppContext as _, Entity, Focusable as _, KeyUpEvent, Keystroke, Modifiers, MouseButton,
    MouseDownEvent, MouseUpEvent, ScrollDelta, ScrollEvent, Task, TestAppContext,
    VisualTestContext, point, px, size,
};
use gpui_component::{Root, WindowExt as _, input::Position};
use refract_native::{
    ProjectFilePath,
    profile_path::Profile,
    startup_tabs::StartupTabs,
    tex::{
        BuildResult,
        synctex::{PdfPosition, SourcePosition},
    },
};
use std::{
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

const FIRST: &str = "b3b9ffb5-13c0-4d22-b427-54520347684a";
const SECOND: &str = "b3b9ffb5-13c0-4d22-b427-54520347684b";
const FIRST_ROW: &str = "project-created-b3b9ffb5-13c0-4d22-b427-54520347684a";
const SECOND_ROW: &str = "project-created-b3b9ffb5-13c0-4d22-b427-54520347684b";
const FIRST_TAB: &str = "project-tab-b3b9ffb5-13c0-4d22-b427-54520347684a";
const SECOND_TAB: &str = "project-tab-b3b9ffb5-13c0-4d22-b427-54520347684b";
const FIRST_CLOSE: &str = "project-tab-close-b3b9ffb5-13c0-4d22-b427-54520347684a";
const SECOND_CLOSE: &str = "project-tab-close-b3b9ffb5-13c0-4d22-b427-54520347684b";
const DRAG_PREVIEW: &str = "project-tab-drag-preview";
const DROP_SLOT: &str = "project-tab-drop-slot";

fn projects_fixture() -> (tempfile::TempDir, PathBuf) {
    let profile = tempfile::tempdir().unwrap();
    let projects_dir = profile.path().join("projects");
    for (id, name) in [(FIRST, "First"), (SECOND, "Second")] {
        let project_dir = projects_dir.join(id);
        fs::create_dir_all(&project_dir).unwrap();
        fs::write(
            project_dir.join(".refract.json"),
            serde_json::json!({"id": id, "name": name, "created": "2026-01-01T00:00:00Z"})
                .to_string(),
        )
        .unwrap();
        fs::write(project_dir.join("main.tex"), format!("{name}\n")).unwrap();
    }
    (profile, projects_dir)
}

fn write_startup_tabs(projects_dir: &Path, tabs: StartupTabs) {
    tabs.save(&Profile::from_projects_dir(projects_dir).startup_tabs_file())
        .unwrap();
}

fn read_startup_tabs(projects_dir: &Path) -> StartupTabs {
    StartupTabs::load(&Profile::from_projects_dir(projects_dir).startup_tabs_file())
}

fn mount(
    cx: &mut TestAppContext,
    projects_dir: PathBuf,
) -> (Entity<ProjectTabs>, &mut VisualTestContext) {
    cx.update(|app| {
        initialize_app(app);
        app.set_reduce_motion(true);
    });
    let mut tabs = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| ProjectTabs::new(projects_dir, window, cx));
        ProjectTabs::guard_window_close(&view, window, cx);
        tabs = Some(view.clone());
        Root::new(view, window, cx)
    });
    cx.simulate_resize(size(px(1440.), px(900.)));
    cx.run_until_parked();
    (tabs.unwrap(), cx)
}

fn click(cx: &mut VisualTestContext, selector: &'static str) {
    cx.refresh().unwrap();
    let bounds = cx.debug_bounds(selector).expect(selector);
    cx.simulate_click(bounds.center(), Modifiers::none());
    cx.run_until_parked();
}

fn active_view(
    cx: &mut VisualTestContext,
    tabs: &Entity<ProjectTabs>,
    id: &str,
) -> Entity<Library> {
    cx.update(|_, app| {
        let tabs = tabs.read(app);
        assert_eq!(tabs.active.as_deref(), Some(id));
        tabs.projects
            .iter()
            .find(|tab| tab.id == id)
            .unwrap()
            .view
            .clone()
    })
}

fn append_source(cx: &mut VisualTestContext, view: &Entity<Library>, column: u32, text: &str) {
    cx.update(|window, app| {
        let editor = view.read(app).active_editor().expect("source editor");
        editor.update(app, |editor, cx| {
            editor.set_cursor_position(Position::new(0, column), window, cx);
            editor.focus(window, cx);
        });
    });
    cx.simulate_input(text);
}

fn project_order(cx: &mut VisualTestContext, tabs: &Entity<ProjectTabs>) -> Vec<String> {
    cx.update(|_, app| {
        tabs.read(app)
            .projects
            .iter()
            .map(|tab| tab.id.clone())
            .collect()
    })
}

/// The (view, editor) entity IDs backing a project tab, used to prove a
/// drag reorder moves the existing tabs instead of recreating them.
fn tab_entity_ids(
    cx: &mut VisualTestContext,
    tabs: &Entity<ProjectTabs>,
    id: &str,
) -> (gpui::EntityId, gpui::EntityId) {
    cx.update(|_, app| {
        let tabs = tabs.read(app);
        let tab = tabs
            .projects
            .iter()
            .find(|tab| tab.id == id)
            .expect("open project tab");
        (
            tab.view.entity_id(),
            tab.view
                .read(app)
                .active_editor()
                .expect("project editor")
                .entity_id(),
        )
    })
}

/// Open both fixture projects, leaving the second active and first in
/// tab order, and return each tab's (view, editor) entity IDs.
fn open_fixture_tabs(
    cx: &mut VisualTestContext,
    tabs: &Entity<ProjectTabs>,
) -> (
    (gpui::EntityId, gpui::EntityId),
    (gpui::EntityId, gpui::EntityId),
) {
    click(cx, FIRST_ROW);
    active_view(cx, tabs, FIRST);
    let first = tab_entity_ids(cx, tabs, FIRST);
    click(cx, "project-tabs-home");
    click(cx, SECOND_ROW);
    active_view(cx, tabs, SECOND);
    let second = tab_entity_ids(cx, tabs, SECOND);
    assert_eq!(
        project_order(cx, tabs),
        vec![FIRST.to_owned(), SECOND.to_owned()]
    );
    (first, second)
}

#[gpui::test]
fn project_tabs_keep_editors_and_background_saves_isolated(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let (_profile, projects_dir) = projects_fixture();
    let first_source = projects_dir.join(FIRST).join("main.tex");
    let second_source = projects_dir.join(SECOND).join("main.tex");
    let (tabs, cx) = mount(cx, projects_dir);

    click(cx, FIRST_ROW);
    let first = active_view(cx, &tabs, FIRST);
    let first_editor = cx.update(|_, app| first.read(app).active_editor().unwrap());
    append_source(cx, &first, 5, " pending");
    assert_eq!(fs::read_to_string(&first_source).unwrap(), "First\n");

    click(cx, "project-tabs-home");
    cx.update(|_, app| assert!(tabs.read(app).active.is_none()));
    click(cx, SECOND_ROW);
    let second = active_view(cx, &tabs, SECOND);
    let second_editor = cx.update(|_, app| second.read(app).active_editor().unwrap());
    assert_ne!(first_editor.entity_id(), second_editor.entity_id());
    append_source(cx, &second, 6, " changed");

    cx.executor().advance_clock(Duration::from_millis(500));
    cx.run_until_parked();
    assert_eq!(
        fs::read_to_string(&first_source).unwrap(),
        "First pending\n"
    );
    assert_eq!(
        fs::read_to_string(&second_source).unwrap(),
        "Second changed\n"
    );

    click(cx, FIRST_TAB);
    let reopened = active_view(cx, &tabs, FIRST);
    cx.update(|_, app| {
        assert_eq!(
            reopened.read(app).active_editor().unwrap().entity_id(),
            first_editor.entity_id()
        );
    });
    cx.simulate_keystrokes(if cfg!(target_os = "macos") {
        "cmd-f"
    } else {
        "ctrl-f"
    });
    cx.update(|_, app| assert!(reopened.read(app).editor_find.visible));
    click(cx, "project-tabs-home");
    click(cx, FIRST_TAB);
    cx.simulate_keystrokes("escape");
    cx.update(|_, app| assert!(!reopened.read(app).editor_find.visible));
    click(cx, "project-tabs-home");
    click(cx, FIRST_ROW);
    cx.update(|_, app| assert_eq!(tabs.read(app).projects.len(), 2));

    append_source(cx, &first, 13, " closing");
    assert_eq!(
        fs::read_to_string(&first_source).unwrap(),
        "First pending\n"
    );
    click(cx, FIRST_CLOSE);
    assert_eq!(
        fs::read_to_string(&first_source).unwrap(),
        "First pending closing\n"
    );
    assert_eq!(
        active_view(cx, &tabs, SECOND).entity_id(),
        second.entity_id()
    );

    click(cx, SECOND_CLOSE);
    cx.update(|_, app| {
        let tabs = tabs.read(app);
        assert!(tabs.active.is_none());
        assert!(tabs.projects.is_empty());
    });
}

#[gpui::test]
fn synctex_results_for_an_inactive_tab_do_not_steal_focus_or_reveal_panes(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let (_profile, projects_dir) = projects_fixture();
    let pdf_path = projects_dir.join(FIRST).join("main.pdf");
    let (tabs, cx) = mount(cx, projects_dir);

    click(cx, FIRST_ROW);
    let first = active_view(cx, &tabs, FIRST);
    let first_editor = cx.update(|_, app| first.read(app).active_editor().unwrap());
    cx.update(|_, app| {
        first.update(app, |view, _| {
            let selection = view.selection.as_mut().unwrap();
            selection.build.set_outcome(Some(Ok(BuildResult {
                arguments: Vec::new(),
                exit_code: Some(0),
                log: String::new(),
                pdf: Some(pdf_path.clone()),
                cached: false,
                cancelled: false,
            })));
            view.workspace_layout.panes.editor = false;
            view.workspace_layout.panes.preview = false;
        })
    });

    // The active project keeps its existing behavior: the editor is
    // revealed and focused immediately.
    cx.update(|window, app| {
        first.update(app, |view, cx| {
            let sequence = view.project_open_sequence;
            view.apply_synctex_result(
                Ok(SyncResult::Source(
                    SourcePosition {
                        file: "main.tex".into(),
                        line: 1,
                    },
                    None,
                )),
                sequence,
                None,
                window,
                cx,
            );
        })
    });
    cx.run_until_parked();
    cx.update(|window, app| {
        let view = first.read(app);
        assert!(view.workspace_layout.panes.editor);
        assert!(!view.workspace_layout.panes.preview);
        assert!(
            view.selection
                .as_ref()
                .unwrap()
                .pending_source_jump
                .is_none()
        );
        assert!(first_editor.read(app).focus_handle(app).is_focused(window));
        assert_eq!(first_editor.read(app).cursor_position().line, 0);
    });

    // Hide both panes again, then switch to the second project. SyncTeX
    // results that now complete for the first (inactive) project must be
    // preserved there without touching the visible project's focus or panes.
    cx.update(|_, app| {
        first.update(app, |view, _| {
            view.workspace_layout.panes.editor = false;
            view.workspace_layout.panes.preview = false;
        })
    });
    click(cx, "project-tabs-home");
    click(cx, SECOND_ROW);
    let second = active_view(cx, &tabs, SECOND);
    let second_editor = cx.update(|_, app| second.read(app).active_editor().unwrap());
    let (focus_before, second_panes) = cx.update(|window, app| {
        let tabs = tabs.read(app);
        let second_tab = tabs.projects.iter().find(|tab| tab.id == SECOND).unwrap();
        (
            (
                second_tab.focus.is_focused(window),
                second_editor.read(app).focus_handle(app).is_focused(window),
                second.read(app).project_name_focus.is_focused(window),
            ),
            second.read(app).workspace_layout.panes,
        )
    });

    cx.update(|window, app| {
        first.update(app, |view, cx| {
            let sequence = view.project_open_sequence;
            view.apply_synctex_result(
                Ok(SyncResult::Pdf(PdfPosition {
                    page: 2,
                    x: 10.,
                    y: 20.,
                })),
                sequence,
                Some(ProjectFilePath::new("main.tex").unwrap()),
                window,
                cx,
            );
            view.apply_synctex_result(
                Ok(SyncResult::Source(
                    SourcePosition {
                        file: "main.tex".into(),
                        line: 2,
                    },
                    None,
                )),
                sequence,
                None,
                window,
                cx,
            );
            view.apply_synctex_result(
                Err(io::Error::new(io::ErrorKind::NotFound, "no match")),
                sequence,
                None,
                window,
                cx,
            );
        })
    });
    cx.run_until_parked();
    cx.update(|window, app| {
        let tabs = tabs.read(app);
        let second_tab = tabs.projects.iter().find(|tab| tab.id == SECOND).unwrap();
        assert_eq!(
            (
                second_tab.focus.is_focused(window),
                second_editor.read(app).focus_handle(app).is_focused(window),
                second.read(app).project_name_focus.is_focused(window),
            ),
            focus_before
        );
        assert!(!first_editor.read(app).focus_handle(app).is_focused(window));
        assert_eq!(second.read(app).workspace_layout.panes, second_panes);

        let view = first.read(app);
        assert!(!view.workspace_layout.panes.editor);
        assert!(!view.workspace_layout.panes.preview);
        let selection = view.selection.as_ref().unwrap();
        let (target, word) = selection
            .pending_source_jump
            .as_ref()
            .expect("deferred source jump");
        assert_eq!(
            target,
            &SourcePosition {
                file: "main.tex".into(),
                line: 2,
            }
        );
        assert!(word.is_none());
        assert!(selection.build.pending_sync_reveal);
        assert_eq!(
            selection.build.preview.read(app).pending_sync_jump(),
            Some(PdfPosition {
                page: 2,
                x: 10.,
                y: 20.
            })
        );
        assert!(
            selection
                .build
                .sync_error
                .as_deref()
                .is_some_and(|error| error.contains("find PDF source"))
        );
        assert_eq!(first_editor.read(app).cursor_position().line, 0);
    });

    // Returning to the first project replays the deferred results there.
    click(cx, FIRST_TAB);
    active_view(cx, &tabs, FIRST);
    cx.run_until_parked();
    cx.update(|window, app| {
        let view = first.read(app);
        assert!(view.workspace_layout.panes.editor);
        assert!(view.workspace_layout.panes.preview);
        let selection = view.selection.as_ref().unwrap();
        assert!(selection.pending_source_jump.is_none());
        assert!(!selection.build.pending_sync_reveal);
        assert_eq!(
            selection.build.preview.read(app).pending_sync_jump(),
            Some(PdfPosition {
                page: 2,
                x: 10.,
                y: 20.
            })
        );
        assert!(selection.build.sync_error.is_some());
        assert_eq!(second.read(app).workspace_layout.panes, second_panes);
        assert!(first_editor.read(app).focus_handle(app).is_focused(window));
        assert_eq!(first_editor.read(app).cursor_position().line, 1);
    });
}

#[gpui::test]
fn keeping_edits_after_a_background_save_failure_cancels_window_exit(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let (_profile, projects_dir) = projects_fixture();
    let first_source = projects_dir.join(FIRST).join("main.tex");
    let (tabs, cx) = mount(cx, projects_dir);

    click(cx, FIRST_ROW);
    let first = active_view(cx, &tabs, FIRST);
    fs::write(&first_source, "External edit\n").unwrap();
    append_source(cx, &first, 5, " draft");
    click(cx, "project-tabs-home");
    click(cx, SECOND_ROW);
    active_view(cx, &tabs, SECOND);

    cx.update(|window, app| {
        tabs.update(app, |tabs, cx| {
            tabs.request_exit(Navigation::CloseWindow, window, cx);
        });
    });
    cx.run_until_parked();
    cx.update(|window, app| assert!(window.has_active_dialog(app)));
    click(cx, "prompt-cancel");

    cx.update(|window, app| {
        assert!(!window.has_active_dialog(app));
        assert_eq!(tabs.read(app).projects.len(), 2);
        assert_eq!(tabs.read(app).active.as_deref(), Some(SECOND));
        let draft = first.read(app).active_editor().unwrap();
        assert_eq!(draft.read(app).value().as_str(), "First draft\n");
    });
    assert_eq!(
        fs::read_to_string(&first_source).unwrap(),
        "External edit\n"
    );

    fs::write(&first_source, "First\n").unwrap();
    click(cx, FIRST_CLOSE);
    cx.update(|window, app| {
        assert!(!window.has_active_dialog(app));
        let tabs = tabs.read(app);
        assert_eq!(tabs.projects.len(), 1);
        assert_eq!(tabs.active.as_deref(), Some(SECOND));
    });
    assert_eq!(fs::read_to_string(first_source).unwrap(), "First draft\n");
}

#[gpui::test]
fn background_tab_close_keeps_the_active_editor_interactive(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let (_profile, projects_dir) = projects_fixture();
    let second_source = projects_dir.join(SECOND).join("main.tex");
    let app = cx.clone();
    let (tabs, cx) = mount(cx, projects_dir);
    click(cx, FIRST_ROW);
    let first = active_view(cx, &tabs, FIRST);
    click(cx, "project-tabs-home");
    click(cx, SECOND_ROW);
    let second = active_view(cx, &tabs, SECOND);

    let close_focus = cx.update(|window, app| {
        first.update(app, |view, cx| {
            view.save_task = Some(cx.spawn_in(window, async |_, _| {
                std::future::pending::<()>().await;
            }));
        });
        let close_focus = tabs.read(app).projects[0].close_focus.clone();
        window.focus(&close_focus, app);
        close_focus
    });
    cx.refresh().unwrap();
    cx.simulate_keystrokes("enter");
    cx.simulate_event(KeyUpEvent {
        keystroke: Keystroke::parse("enter").unwrap(),
    });
    cx.run_until_parked();
    cx.refresh().unwrap();
    cx.update(|window, app| {
        assert_eq!(tabs.read(app).closing.as_deref(), Some(FIRST));
        assert!(close_focus.is_focused(window));
    });

    append_source(cx, &second, 6, " still editable");
    cx.update(|_, app| {
        let editor = second.read(app).active_editor().unwrap();
        assert_eq!(editor.read(app).value().as_str(), "Second still editable\n");
    });

    assert!(!cx.simulate_close());
    cx.run_until_parked();
    cx.update(|window, app| {
        assert!(tabs.read(app).exit.is_some());
        first.update(app, |view, cx| {
            view.save_task = None;
            view.resume_navigation(window, cx);
        });
    });
    cx.run_until_parked();
    assert!(app.update(|app| app.windows().is_empty()));
    assert_eq!(
        fs::read_to_string(second_source).unwrap(),
        "Second still editable\n"
    );
}

#[gpui::test]
fn keyboard_open_keeps_the_project_name_focus_indicator(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let (_profile, projects_dir) = projects_fixture();
    let (tabs, cx) = mount(cx, projects_dir);
    cx.refresh().unwrap();
    cx.update(|window, app| {
        let focus = tabs.read(app).home.read(app).project_focus[FIRST]
            .open
            .clone();
        window.focus(&focus, app);
    });
    cx.refresh().unwrap();
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();

    let project = active_view(cx, &tabs, FIRST);
    cx.update(|window, app| {
        let project = project.read(app);
        assert!(project.keyboard_focus);
        assert!(project.project_name_focus.is_focused(window));
    });
}

#[gpui::test]
fn home_cannot_open_another_project_until_a_background_tab_finishes_closing(
    cx: &mut TestAppContext,
) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let (_profile, projects_dir) = projects_fixture();
    let (tabs, cx) = mount(cx, projects_dir);
    click(cx, FIRST_ROW);
    let first = active_view(cx, &tabs, FIRST);
    click(cx, "project-tabs-home");
    cx.update(|_, app| {
        first.update(app, |view, _| view.entry_write_task = Some(Task::ready(())));
    });
    click(cx, FIRST_CLOSE);
    click(cx, SECOND_ROW);
    cx.update(|window, app| {
        let tabs = tabs.read(app);
        assert_eq!(tabs.closing.as_deref(), Some(FIRST));
        assert!(tabs.active.is_none());
        assert_eq!(tabs.projects.len(), 1);
        first.update(app, |view, cx| {
            view.entry_write_task = None;
            view.resume_navigation(window, cx);
        });
    });
    cx.run_until_parked();
    click(cx, SECOND_ROW);
    active_view(cx, &tabs, SECOND);
}

#[gpui::test]
fn pdf_stats_toggle_persists_without_a_document(cx: &mut TestAppContext) {
    let (_profile, projects_dir) = projects_fixture();
    let (_tabs, cx) = mount(cx, projects_dir.clone());
    for enabled in [true, false] {
        click(cx, "settings");
        click(cx, "settings-pdf-stats");
        cx.simulate_keystrokes("escape");
        cx.refresh().unwrap();
        assert_eq!(read_startup_tabs(&projects_dir).pdf_stats, enabled);
        assert!(cx.debug_bounds("pdf-stats-panel").is_none());
    }
}

#[gpui::test]
fn auto_hide_top_bar_follows_the_pointer(cx: &mut TestAppContext) {
    let (_profile, projects_dir) = projects_fixture();
    let (_tabs, cx) = mount(cx, projects_dir.clone());
    assert!(cx.debug_bounds("project-tab-strip").is_some());
    click(cx, "settings");
    click(cx, "settings-auto-hide-top-bar");
    cx.simulate_keystrokes("escape");
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("project-tab-strip").is_none());
    let hidden_top = cx.debug_bounds(FIRST_ROW).unwrap().top();
    for (y, visible) in [(4., true), (25., true), (80., false), (25., false)] {
        cx.simulate_event(gpui::MouseMoveEvent {
            position: point(px(300.), px(y)),
            ..Default::default()
        });
        cx.refresh().unwrap();
        let strip = cx.debug_bounds("project-tab-strip");
        assert_eq!(strip.is_some(), visible);
        let offset = strip.map_or(px(0.), |bounds| bounds.size.height);
        assert_eq!(
            cx.debug_bounds(FIRST_ROW).unwrap().top(),
            hidden_top + offset
        );
    }
    cx.simulate_event(gpui::MouseMoveEvent {
        position: point(px(300.), px(4.)),
        ..Default::default()
    });
    cx.refresh().unwrap();
    let below = point(px(300.), px(95.));
    cx.simulate_mouse_move(below, MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("project-tab-strip").is_some());
    cx.simulate_mouse_up(below, MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("project-tab-strip").is_none());
    assert!(read_startup_tabs(&projects_dir).auto_hide_top_bar);
    click(cx, "settings");
    click(cx, "settings-auto-hide-top-bar");
    cx.simulate_keystrokes("escape");
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("project-tab-strip").is_some());
}

#[gpui::test]
fn settings_dims_the_tab_strip_and_window_close_preserves_project_dialogs(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let (_profile, projects_dir) = projects_fixture();
    let (tabs, cx) = mount(cx, projects_dir);
    click(cx, "settings");
    cx.refresh().unwrap();
    let backdrop = cx.debug_bounds("project-tabs-settings-backdrop").unwrap();
    let strip = cx.debug_bounds("project-tab-strip").unwrap();
    assert!(backdrop.contains(&strip.center()));
    cx.simulate_keystrokes("escape");
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("project-tabs-settings-backdrop").is_none());

    click(cx, FIRST_ROW);
    cx.update(|window, app| {
        tabs.update(app, |tabs, cx| {
            tabs.rename_open_project(FIRST.into(), window, cx)
        });
    });
    cx.run_until_parked();
    assert!(!cx.simulate_close());
    cx.run_until_parked();
    cx.update(|window, app| {
        assert!(window.has_active_dialog(app));
        assert!(tabs.read(app).exit.is_none());
    });
}

#[gpui::test]
fn keyboard_switches_project_tabs_and_pointer_activation_clears_keyboard_mode(
    cx: &mut TestAppContext,
) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let (_profile, projects_dir) = projects_fixture();
    let (tabs, cx) = mount(cx, projects_dir);
    click(cx, FIRST_ROW);
    let first = active_view(cx, &tabs, FIRST);
    click(cx, "project-tabs-home");
    click(cx, SECOND_ROW);
    let second = active_view(cx, &tabs, SECOND);
    cx.update(|window, app| {
        let editor = second.read(app).active_editor().unwrap();
        editor.update(app, |editor, cx| editor.focus(window, cx));
    });
    cx.refresh().unwrap();
    cx.simulate_keystrokes("ctrl-tab");
    cx.update(|window, app| {
        assert_eq!(tabs.read(app).active.as_deref(), Some(FIRST));
        assert!(tabs.read(app).projects[0].focus.is_focused(window));
        assert!(first.read(app).keyboard_focus);
    });
    cx.refresh().unwrap();
    cx.simulate_keystrokes("right");
    cx.update(|_, app| assert_eq!(tabs.read(app).active.as_deref(), Some(SECOND)));
    cx.refresh().unwrap();
    cx.simulate_keystrokes("left");
    cx.update(|_, app| assert_eq!(tabs.read(app).active.as_deref(), Some(FIRST)));
    cx.refresh().unwrap();
    cx.simulate_keystrokes("ctrl-shift-tab");
    cx.update(|_, app| {
        assert_eq!(tabs.read(app).active.as_deref(), Some(SECOND));
        assert!(second.read(app).keyboard_focus);
    });

    click(cx, FIRST_TAB);
    cx.update(|_, app| assert!(!first.read(app).keyboard_focus));
    cx.refresh().unwrap();
    cx.simulate_keystrokes("ctrl-tab");
    click(cx, "project-tabs-home");
    cx.update(|_, app| assert!(!tabs.read(app).home.read(app).keyboard_focus));

    let (new_tab, close_tab) = if cfg!(target_os = "macos") {
        ("cmd-t", "cmd-w")
    } else {
        ("ctrl-t", "ctrl-w")
    };
    cx.refresh().unwrap();
    cx.simulate_keystrokes(new_tab);
    let draft = cx.update(|_, app| {
        let tabs = tabs.read(app);
        let tab = &tabs.projects[2];
        assert!(tab.is_draft);
        assert_eq!(tabs.active.as_deref(), Some(tab.id.as_str()));
        tab.id.clone()
    });
    cx.refresh().unwrap();
    cx.simulate_keystrokes(close_tab);
    cx.update(|_, app| assert!(tabs.read(app).projects.iter().all(|tab| tab.id != draft)));

    cx.refresh().unwrap();
    let position = cx.debug_bounds(SECOND_TAB).unwrap().center();
    cx.simulate_event(MouseDownEvent {
        position,
        button: MouseButton::Middle,
        modifiers: Modifiers::none(),
        click_count: 1,
        first_mouse: false,
    });
    cx.simulate_event(MouseUpEvent {
        position,
        button: MouseButton::Middle,
        modifiers: Modifiers::none(),
        click_count: 1,
    });
    cx.run_until_parked();
    cx.update(|_, app| {
        let tabs = tabs.read(app);
        assert_eq!(tabs.active.as_deref(), Some(FIRST));
        assert_eq!(tabs.projects.len(), 1);
    });
}

#[gpui::test]
fn keyboard_aliases_jump_and_move_project_tabs(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let (_profile, projects_dir) = projects_fixture();
    let (tabs, cx) = mount(cx, projects_dir.clone());
    let (first_ids, second_ids) = open_fixture_tabs(cx, &tabs);
    let second = active_view(cx, &tabs, SECOND);
    cx.update(|window, app| {
        tabs.update(app, |tabs, cx| tabs.set_restore_tabs_on_startup(true, cx));
        let editor = second.read(app).active_editor().unwrap();
        editor.update(app, |editor, cx| editor.focus(window, cx));
    });
    cx.run_until_parked();

    let (jump_first, jump_second, jump_third, jump_last) = if cfg!(target_os = "macos") {
        ("cmd-1", "cmd-2", "cmd-3", "cmd-9")
    } else {
        ("ctrl-1", "ctrl-2", "ctrl-3", "ctrl-9")
    };

    // The PageUp/PageDown aliases cycle like Ctrl+Tab, even from the editor.
    cx.refresh().unwrap();
    cx.simulate_keystrokes("ctrl-pagedown");
    cx.update(|_, app| assert_eq!(tabs.read(app).active.as_deref(), Some(FIRST)));
    cx.refresh().unwrap();
    cx.simulate_keystrokes("ctrl-pageup");
    cx.update(|_, app| assert_eq!(tabs.read(app).active.as_deref(), Some(SECOND)));

    // Number keys jump to project tabs (Home is not numbered), the last
    // key goes to the rightmost tab, and unused numbers are no-ops.
    cx.refresh().unwrap();
    cx.simulate_keystrokes(jump_first);
    active_view(cx, &tabs, FIRST);
    cx.refresh().unwrap();
    cx.simulate_keystrokes(jump_third);
    active_view(cx, &tabs, FIRST);
    cx.refresh().unwrap();
    cx.simulate_keystrokes(jump_last);
    active_view(cx, &tabs, SECOND);
    cx.refresh().unwrap();
    cx.simulate_keystrokes(jump_second);
    active_view(cx, &tabs, SECOND);
    cx.refresh().unwrap();
    cx.simulate_keystrokes(jump_first);
    active_view(cx, &tabs, FIRST);

    // Moving swaps neighbours without recreating either tab, persists
    // the new order, and stops at the ends.
    cx.refresh().unwrap();
    cx.simulate_keystrokes("ctrl-shift-pagedown");
    cx.run_until_parked();
    assert_eq!(
        project_order(cx, &tabs),
        vec![SECOND.to_owned(), FIRST.to_owned()]
    );
    active_view(cx, &tabs, FIRST);
    assert_eq!(tab_entity_ids(cx, &tabs, FIRST), first_ids);
    assert_eq!(tab_entity_ids(cx, &tabs, SECOND), second_ids);
    assert_eq!(
        read_startup_tabs(&projects_dir).open_tab_ids,
        [SECOND, FIRST]
    );
    cx.refresh().unwrap();
    cx.simulate_keystrokes("ctrl-shift-pagedown");
    assert_eq!(
        project_order(cx, &tabs),
        vec![SECOND.to_owned(), FIRST.to_owned()]
    );
    cx.refresh().unwrap();
    cx.simulate_keystrokes("ctrl-shift-pageup");
    assert_eq!(
        project_order(cx, &tabs),
        vec![FIRST.to_owned(), SECOND.to_owned()]
    );
    cx.refresh().unwrap();
    cx.simulate_keystrokes("ctrl-shift-pageup");
    assert_eq!(
        project_order(cx, &tabs),
        vec![FIRST.to_owned(), SECOND.to_owned()]
    );
    active_view(cx, &tabs, FIRST);
}

#[gpui::test]
fn reopen_closed_project_tab_restores_tabs_in_reverse_close_order(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let (_profile, projects_dir) = projects_fixture();
    let (tabs, cx) = mount(cx, projects_dir);
    open_fixture_tabs(cx, &tabs);

    let (new_tab, close_tab, reopen_tab) = if cfg!(target_os = "macos") {
        ("cmd-t", "cmd-w", "cmd-shift-t")
    } else {
        ("ctrl-t", "ctrl-w", "ctrl-shift-t")
    };

    // Close Second, then First.
    cx.refresh().unwrap();
    cx.simulate_keystrokes(close_tab);
    cx.run_until_parked();
    assert_eq!(project_order(cx, &tabs), vec![FIRST.to_owned()]);
    active_view(cx, &tabs, FIRST);
    cx.refresh().unwrap();
    cx.simulate_keystrokes(close_tab);
    cx.run_until_parked();
    assert!(project_order(cx, &tabs).is_empty());
    cx.update(|_, app| assert!(tabs.read(app).active.is_none()));

    // Reopening walks back through the closures, most recent first,
    // restoring each tab at its original position and activating it.
    cx.refresh().unwrap();
    cx.simulate_keystrokes(reopen_tab);
    cx.run_until_parked();
    assert_eq!(project_order(cx, &tabs), vec![FIRST.to_owned()]);
    active_view(cx, &tabs, FIRST);
    cx.refresh().unwrap();
    cx.simulate_keystrokes(reopen_tab);
    cx.run_until_parked();
    assert_eq!(
        project_order(cx, &tabs),
        vec![FIRST.to_owned(), SECOND.to_owned()]
    );
    active_view(cx, &tabs, SECOND);

    // With the stack drained, reopening is a no-op.
    cx.refresh().unwrap();
    cx.simulate_keystrokes(reopen_tab);
    cx.run_until_parked();
    assert_eq!(
        project_order(cx, &tabs),
        vec![FIRST.to_owned(), SECOND.to_owned()]
    );
    active_view(cx, &tabs, SECOND);

    // A discarded untouched draft is not reopenable.
    cx.refresh().unwrap();
    cx.simulate_keystrokes(new_tab);
    cx.run_until_parked();
    let draft = cx.update(|_, app| {
        let tabs = tabs.read(app);
        let tab = tabs.projects.last().unwrap();
        assert!(tab.is_draft);
        tab.id.clone()
    });
    cx.refresh().unwrap();
    cx.simulate_keystrokes(close_tab);
    cx.run_until_parked();
    assert_eq!(
        project_order(cx, &tabs),
        vec![FIRST.to_owned(), SECOND.to_owned()]
    );
    cx.refresh().unwrap();
    cx.simulate_keystrokes(reopen_tab);
    cx.run_until_parked();
    assert_eq!(
        project_order(cx, &tabs),
        vec![FIRST.to_owned(), SECOND.to_owned()]
    );
    cx.update(|_, app| {
        let tabs = tabs.read(app);
        assert!(tabs.projects.iter().all(|tab| tab.id != draft));
        assert!(tabs.closed_tabs.is_empty());
    });
}

fn mount_with_open_projects<'a>(
    cx: &'a mut gpui::TestAppContext,
    names: &[&str],
    open_count: usize,
) -> (
    tempfile::TempDir,
    Entity<ProjectTabs>,
    &'a mut VisualTestContext,
    Vec<refract_native::Project>,
) {
    let profile = tempfile::tempdir().unwrap();
    let projects_dir = profile.path().join("projects");
    let projects: Vec<refract_native::Project> = names
        .iter()
        .map(|name| refract_native::create_project(&projects_dir, name).unwrap())
        .collect();
    let (tabs, cx) = mount(cx, projects_dir);
    cx.update(|window, app| {
        tabs.update(app, |tabs, cx| {
            for project in &projects[..open_count] {
                tabs.open_project(project.clone(), window, cx);
            }
            if let Some(active) = open_count
                .checked_sub(1)
                .and_then(|index| projects.get(index))
            {
                tabs.activate(Some(active.id.clone()), window, cx);
            }
        });
    });
    cx.run_until_parked();
    (profile, tabs, cx, projects)
}

fn search_row_bounds(
    cx: &mut VisualTestContext,
    flat: usize,
) -> Option<gpui::Bounds<gpui::Pixels>> {
    let selector = match flat {
        0 => "project-tab-search-row-0",
        1 => "project-tab-search-row-1",
        2 => "project-tab-search-row-2",
        3 => "project-tab-search-row-3",
        _ => return None,
    };
    cx.refresh().unwrap();
    cx.debug_bounds(selector)
}

fn search_shortcut() -> &'static str {
    if cfg!(target_os = "macos") {
        "cmd-shift-a"
    } else {
        "ctrl-shift-a"
    }
}

fn assert_search_picker_blocks_tabs(
    cx: &mut VisualTestContext,
    tabs: &Entity<ProjectTabs>,
    order: &[String],
    active: &str,
) {
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("project-tab-search-dialog").is_some());
    assert_eq!(project_order(cx, tabs), order);
    active_view(cx, tabs, active);
}

#[gpui::test]
fn search_picker_opens_from_strip_and_shortcut_listing_only_open_tabs(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let (_profile, tabs, cx, projects) =
        mount_with_open_projects(cx, &["Alpha", "Beta", "Gamma"], 2);
    let beta = projects[1].id.clone();
    let beta_focus = cx.update(|window, app| {
        let focus = tabs.read(app).projects[1].focus.clone();
        window.focus(&focus, app);
        focus
    });

    click(cx, "project-tabs-search");
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("project-tab-search-dialog").is_some());
    assert!(search_row_bounds(cx, 0).is_some());
    assert!(search_row_bounds(cx, 1).is_some());
    assert!(
        search_row_bounds(cx, 2).is_none(),
        "closed projects stay hidden until the user types"
    );
    cx.update(|window, app| {
        let tabs = tabs.read(app);
        let search = tabs.tab_search.as_ref().unwrap();
        assert!(search.query.read(app).focus_handle(app).is_focused(window));
        assert_eq!(search.selected, 1, "selection starts on the active tab");
    });

    // Clicking the button focused it first, so closing returns focus
    // there; opening from the keyboard restores the tab focus instead.
    cx.simulate_keystrokes("escape");
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("project-tab-search-dialog").is_none());
    cx.update(|window, app| {
        assert!(tabs.read(app).search_focus.is_focused(window));
    });
    active_view(cx, &tabs, &beta);

    cx.update(|window, _app| window.focus(&beta_focus, _app));
    cx.simulate_keystrokes(search_shortcut());
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("project-tab-search-dialog").is_some());
    cx.simulate_keystrokes("escape");
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("project-tab-search-dialog").is_none());
    cx.update(|window, _app| assert!(beta_focus.is_focused(window)));

    // The shortcut toggles: press once to open, again to close.
    cx.simulate_keystrokes(search_shortcut());
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("project-tab-search-dialog").is_some());
    cx.simulate_keystrokes(search_shortcut());
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("project-tab-search-dialog").is_none());
    active_view(cx, &tabs, &beta);
}

#[gpui::test]
fn search_picker_filters_both_sections_and_opens_closed_projects(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let (_profile, tabs, cx, projects) =
        mount_with_open_projects(cx, &["Alpha", "Beta", "Gamma", "Delta"], 2);
    let [alpha, beta, gamma, delta] = projects
        .iter()
        .map(|project| project.id.clone())
        .collect::<Vec<_>>()
        .try_into()
        .unwrap();

    cx.simulate_keystrokes(search_shortcut());
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("project-tab-search-dialog").is_some());

    // "amm" matches only the closed Gamma project.
    cx.simulate_input("amm");
    cx.refresh().unwrap();
    assert!(search_row_bounds(cx, 0).is_some());
    assert!(search_row_bounds(cx, 1).is_none());
    assert!(
        cx.debug_bounds("project-tab-search-header-projects")
            .is_some()
    );
    assert!(cx.debug_bounds("project-tab-search-header-open").is_none());
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(cx.debug_bounds("project-tab-search-dialog").is_none());
    assert_eq!(
        project_order(cx, &tabs),
        vec![alpha.clone(), beta.clone(), gamma.clone()]
    );
    active_view(cx, &tabs, &gamma);

    // "et" matches only the open Beta tab.
    cx.simulate_keystrokes(search_shortcut());
    cx.simulate_input("et");
    cx.refresh().unwrap();
    assert!(search_row_bounds(cx, 0).is_some());
    assert!(search_row_bounds(cx, 1).is_none());
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(cx.debug_bounds("project-tab-search-dialog").is_none());
    active_view(cx, &tabs, &beta);

    // "a" matches everything: three open tabs, then Delta closed.
    // Navigation wraps across the section boundary.
    cx.simulate_keystrokes(search_shortcut());
    cx.simulate_input("a");
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("project-tab-search-header-open").is_some());
    assert!(
        cx.debug_bounds("project-tab-search-header-projects")
            .is_some()
    );
    for flat in 0..4 {
        assert!(search_row_bounds(cx, flat).is_some(), "row {flat}");
    }
    assert!(search_row_bounds(cx, 4).is_none());
    cx.simulate_keystrokes("down");
    cx.simulate_keystrokes("down");
    cx.simulate_keystrokes("down");
    cx.simulate_keystrokes("down");
    cx.update(|_, app| {
        assert_eq!(tabs.read(app).tab_search.as_ref().unwrap().selected, 0);
    });
    cx.simulate_keystrokes("up");
    cx.update(|_, app| {
        assert_eq!(tabs.read(app).tab_search.as_ref().unwrap().selected, 3);
    });
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(cx.debug_bounds("project-tab-search-dialog").is_none());
    assert_eq!(
        project_order(cx, &tabs),
        vec![alpha.clone(), beta.clone(), gamma.clone(), delta.clone()]
    );
    active_view(cx, &tabs, &delta);
}

#[gpui::test]
fn search_picker_rows_close_tabs_backdrop_dismisses_and_thumbnails_fall_back(
    cx: &mut TestAppContext,
) {
    use crate::project_tab_search::ProjectSearchRow;

    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let (_profile, tabs, cx, projects) =
        mount_with_open_projects(cx, &["Alpha", "Beta", "Gamma"], 2);
    let [alpha, beta, gamma] = projects
        .iter()
        .map(|project| project.id.clone())
        .collect::<Vec<_>>()
        .try_into()
        .unwrap();

    // Seed Beta's live PDF page and Gamma's cached first-page
    // thumbnail; Alpha has neither and keeps the placeholder frame.
    let beta_image = crate::asset_image::frame_image(image::RgbaImage::new(2, 3));
    let gamma_image = crate::asset_image::frame_image(image::RgbaImage::new(2, 3));
    let beta_view = active_view(cx, &tabs, &beta);
    cx.update(|_, app| {
        let preview = beta_view
            .read(app)
            .selection
            .as_ref()
            .unwrap()
            .build
            .preview
            .clone();
        preview.update(app, |preview, _| {
            preview.seed_frame_for_test(0, beta_image.clone());
        });
        let home = tabs.read(app).home.clone();
        home.update(app, |home, _| {
            home.thumbnails.insert_for_test(&gamma, gamma_image.clone());
        });
    });
    cx.update(|_, app| {
        let tabs = tabs.read(app);
        let beta_row = ProjectSearchRow::Open {
            id: beta.clone(),
            name: "Beta".into(),
        };
        let gamma_row = ProjectSearchRow::Closed {
            id: gamma.clone(),
            name: "Gamma".into(),
        };
        let alpha_row = ProjectSearchRow::Open {
            id: alpha.clone(),
            name: "Alpha".into(),
        };
        assert!(std::sync::Arc::ptr_eq(
            &tabs.search_thumbnail(&beta_row, app).unwrap(),
            &beta_image
        ));
        assert!(std::sync::Arc::ptr_eq(
            &tabs.search_thumbnail(&gamma_row, app).unwrap(),
            &gamma_image
        ));
        assert!(tabs.search_thumbnail(&alpha_row, app).is_none());
    });

    cx.simulate_keystrokes(search_shortcut());
    cx.simulate_input("a");
    cx.refresh().unwrap();
    assert!(
        cx.debug_bounds("project-tab-search-thumb-placeholder-0")
            .is_some()
    );
    assert!(
        cx.debug_bounds("project-tab-search-thumb-placeholder-1")
            .is_none()
    );
    assert!(
        cx.debug_bounds("project-tab-search-thumb-placeholder-2")
            .is_none()
    );
    assert!(cx.debug_bounds("project-tab-search-thumb-1").is_some());
    assert!(cx.debug_bounds("project-tab-search-thumb-2").is_some());
    // The picker renders project names only: no internal-state badge
    // element exists for any row.
    assert!(cx.debug_bounds("project-tab-search-draft-badge").is_none());

    // The row close button closes Alpha without activating it and
    // keeps the picker open.
    let close = cx
        .debug_bounds("project-tab-search-close-0")
        .expect("Alpha row close button");
    cx.simulate_click(close.center(), Modifiers::none());
    cx.run_until_parked();
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("project-tab-search-dialog").is_some());
    assert_eq!(project_order(cx, &tabs), vec![beta.clone()]);
    active_view(cx, &tabs, &beta);

    // Reopen and narrow to Alpha alone; clicking its closed row
    // reopens it in a new tab and dismisses the picker.
    cx.simulate_keystrokes("escape");
    cx.simulate_keystrokes(search_shortcut());
    cx.simulate_input("Alp");
    cx.refresh().unwrap();
    let alpha_row = search_row_bounds(cx, 0).expect("closed Alpha row");
    cx.simulate_click(alpha_row.center(), Modifiers::none());
    cx.run_until_parked();
    assert!(cx.debug_bounds("project-tab-search-dialog").is_none());
    assert_eq!(project_order(cx, &tabs), vec![beta.clone(), alpha.clone()]);
    active_view(cx, &tabs, &alpha);

    // A backdrop click dismisses without changing tabs.
    cx.simulate_keystrokes(search_shortcut());
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("project-tab-search-dialog").is_some());
    cx.simulate_click(point(px(8.), px(8.)), Modifiers::none());
    cx.run_until_parked();
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("project-tab-search-dialog").is_none());
    assert_eq!(project_order(cx, &tabs), vec![beta.clone(), alpha.clone()]);
    active_view(cx, &tabs, &alpha);
}

#[gpui::test]
fn search_picker_closing_the_active_tab_keeps_input_focus_and_keys_working(
    cx: &mut TestAppContext,
) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let (_profile, tabs, cx, projects) =
        mount_with_open_projects(cx, &["Alpha", "Beta", "Gamma"], 2);
    let alpha = projects[0].id.clone();

    cx.simulate_keystrokes(search_shortcut());
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("project-tab-search-dialog").is_some());
    // Navigation works before the close (selection starts on Beta).
    cx.simulate_keystrokes("down");
    cx.update(|_, app| {
        assert_eq!(tabs.read(app).tab_search.as_ref().unwrap().selected, 0);
    });
    cx.simulate_keystrokes("up");
    cx.update(|_, app| {
        assert_eq!(tabs.read(app).tab_search.as_ref().unwrap().selected, 1);
    });

    // Close the active tab (Beta, flat row 1) from inside the picker.
    let close = cx
        .debug_bounds("project-tab-search-close-1")
        .expect("Beta row close button");
    cx.simulate_click(close.center(), Modifiers::none());
    cx.run_until_parked();
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("project-tab-search-dialog").is_some());
    assert_eq!(project_order(cx, &tabs), vec![alpha.clone()]);
    active_view(cx, &tabs, &alpha);
    // Focus stayed in the picker input instead of moving to Alpha's
    // tab handle when the active tab switched underneath.
    cx.update(|window, app| {
        let search = tabs.read(app).tab_search.as_ref().unwrap();
        assert!(search.query.read(app).focus_handle(app).is_focused(window));
    });

    // Navigation, typing, and Enter still work with the one row left.
    cx.simulate_keystrokes("down");
    cx.update(|_, app| {
        assert_eq!(tabs.read(app).tab_search.as_ref().unwrap().selected, 0);
    });
    cx.simulate_input("Alp");
    cx.refresh().unwrap();
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(cx.debug_bounds("project-tab-search-dialog").is_none());
    active_view(cx, &tabs, &alpha);

    // Escape still dismisses a freshly opened picker.
    cx.simulate_keystrokes(search_shortcut());
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("project-tab-search-dialog").is_some());
    cx.simulate_keystrokes("escape");
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("project-tab-search-dialog").is_none());
    active_view(cx, &tabs, &alpha);
}

#[gpui::test]
fn search_picker_closing_beta_keeps_picker_focus_over_alphas_visible_find(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let (_profile, tabs, cx, projects) = mount_with_open_projects(cx, &["Alpha", "Beta"], 2);
    let alpha = projects[0].id.clone();
    let beta = projects[1].id.clone();

    // Open editor Find on Alpha, then switch away and back: with no
    // picker open, returning to Alpha restores focus to its Find.
    cx.update(|window, app| {
        tabs.update(app, |tabs, cx| {
            tabs.activate(Some(alpha.clone()), window, cx);
        });
    });
    cx.run_until_parked();
    cx.refresh().unwrap();
    cx.simulate_keystrokes(if cfg!(target_os = "macos") {
        "cmd-f"
    } else {
        "ctrl-f"
    });
    cx.run_until_parked();
    cx.refresh().unwrap();
    let alpha_view = active_view(cx, &tabs, &alpha);
    cx.update(|_, app| assert!(alpha_view.read(app).editor_find.visible));
    let alpha_find_focus = cx.update(|window, app| window.focused(app).expect("Alpha Find query"));
    cx.update(|window, app| {
        tabs.update(app, |tabs, cx| {
            tabs.activate(Some(beta.clone()), window, cx);
        });
    });
    cx.refresh().unwrap();
    cx.update(|window, app| {
        tabs.update(app, |tabs, cx| {
            tabs.activate(Some(alpha.clone()), window, cx);
        });
    });
    cx.refresh().unwrap();
    cx.update(|window, _app| assert!(alpha_find_focus.is_focused(window)));

    // Switch to Beta, open the tab search there, and close Beta from
    // the picker. Alpha becomes active underneath, and activating it
    // would normally restore its still-visible Find.
    cx.update(|window, app| {
        tabs.update(app, |tabs, cx| {
            tabs.activate(Some(beta.clone()), window, cx);
        });
    });
    cx.refresh().unwrap();
    cx.simulate_keystrokes(search_shortcut());
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("project-tab-search-dialog").is_some());
    cx.update(|window, app| {
        let search = tabs.read(app).tab_search.as_ref().unwrap();
        assert!(search.query.read(app).focus_handle(app).is_focused(window));
    });

    let close = cx
        .debug_bounds("project-tab-search-close-1")
        .expect("Beta row close button");
    cx.simulate_click(close.center(), Modifiers::none());
    cx.run_until_parked();
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("project-tab-search-dialog").is_some());
    assert_eq!(project_order(cx, &tabs), vec![alpha.clone()]);
    active_view(cx, &tabs, &alpha);
    // The picker keeps focus instead of Alpha's restored Find, whose
    // visible state is preserved for when the picker closes.
    cx.update(|window, app| {
        let tabs = tabs.read(app);
        let search = tabs.tab_search.as_ref().unwrap();
        assert!(search.query.read(app).focus_handle(app).is_focused(window));
        assert!(!alpha_find_focus.is_focused(window));
        assert!(alpha_view.read(app).editor_find.visible);
    });

    // Typing and Enter still go to the picker with Alpha alone left.
    cx.simulate_input("Alp");
    cx.refresh().unwrap();
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(cx.debug_bounds("project-tab-search-dialog").is_none());
    active_view(cx, &tabs, &alpha);
}

#[gpui::test]
fn search_picker_blocks_tab_actions_behind_the_overlay(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let (_profile, tabs, cx, projects) =
        mount_with_open_projects(cx, &["Alpha", "Beta", "Gamma"], 3);
    let alpha = projects[0].id.clone();
    let beta = projects[1].id.clone();
    let gamma = projects[2].id.clone();
    let order_ab = vec![alpha.clone(), beta.clone()];

    let (new_tab, close_tab, reopen_tab, jump_first) = if cfg!(target_os = "macos") {
        ("cmd-t", "cmd-w", "cmd-shift-t", "cmd-1")
    } else {
        ("ctrl-t", "ctrl-w", "ctrl-shift-t", "ctrl-1")
    };

    // Close Gamma for real so the reopen stack has an entry to tempt.
    cx.refresh().unwrap();
    cx.simulate_keystrokes(close_tab);
    cx.run_until_parked();
    assert_eq!(project_order(cx, &tabs), order_ab);
    active_view(cx, &tabs, &beta);

    cx.simulate_keystrokes(search_shortcut());
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("project-tab-search-dialog").is_some());

    cx.simulate_keystrokes(close_tab);
    cx.run_until_parked();
    assert_search_picker_blocks_tabs(cx, &tabs, &order_ab, &beta);

    cx.simulate_keystrokes(new_tab);
    cx.run_until_parked();
    assert_search_picker_blocks_tabs(cx, &tabs, &order_ab, &beta);

    cx.simulate_keystrokes(jump_first);
    assert_search_picker_blocks_tabs(cx, &tabs, &order_ab, &beta);

    cx.simulate_keystrokes("ctrl-tab");
    assert_search_picker_blocks_tabs(cx, &tabs, &order_ab, &beta);

    cx.simulate_keystrokes("ctrl-shift-pagedown");
    assert_search_picker_blocks_tabs(cx, &tabs, &order_ab, &beta);
    cx.simulate_keystrokes("ctrl-shift-pageup");
    assert_search_picker_blocks_tabs(cx, &tabs, &order_ab, &beta);

    cx.simulate_keystrokes(reopen_tab);
    cx.run_until_parked();
    assert_search_picker_blocks_tabs(cx, &tabs, &order_ab, &beta);

    // With the picker dismissed, the same reopen shortcut works again.
    cx.simulate_keystrokes("escape");
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("project-tab-search-dialog").is_none());
    cx.simulate_keystrokes(reopen_tab);
    cx.run_until_parked();
    assert_eq!(
        project_order(cx, &tabs),
        vec![alpha.clone(), beta.clone(), gamma.clone()]
    );
    active_view(cx, &tabs, &gamma);
}

#[gpui::test]
fn search_picker_is_ignored_while_a_dialog_is_open(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let (_profile, projects_dir) = projects_fixture();
    let (tabs, cx) = mount(cx, projects_dir);
    click(cx, FIRST_ROW);
    active_view(cx, &tabs, FIRST);
    click(cx, "project-tabs-home");
    cx.update(|window, app| {
        tabs.update(app, |tabs, cx| {
            tabs.rename_open_project(FIRST.into(), window, cx)
        });
    });
    cx.run_until_parked();
    cx.update(|window, app| assert!(window.has_active_dialog(app)));

    cx.simulate_keystrokes(search_shortcut());
    cx.refresh().unwrap();
    cx.update(|_, app| assert!(tabs.read(app).tab_search.is_none()));
    assert!(cx.debug_bounds("project-tab-search-dialog").is_none());
}

#[gpui::test]
fn middle_click_opens_a_project_tab_in_the_background(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let (_profile, projects_dir) = projects_fixture();
    let (tabs, cx) = mount(cx, projects_dir);
    cx.update(|_, app| assert!(tabs.read(app).active.is_none()));

    let middle_click = |cx: &mut VisualTestContext, selector: &'static str| {
        cx.refresh().unwrap();
        let position = cx.debug_bounds(selector).expect(selector).center();
        cx.simulate_event(MouseDownEvent {
            position,
            button: MouseButton::Middle,
            modifiers: Modifiers::none(),
            click_count: 1,
            first_mouse: false,
        });
        cx.simulate_event(MouseUpEvent {
            position,
            button: MouseButton::Middle,
            modifiers: Modifiers::none(),
            click_count: 1,
        });
        cx.run_until_parked();
    };

    // Middle-clicking a home project opens its tab in the background:
    // attached, but Home stays active.
    middle_click(cx, FIRST_ROW);
    assert_eq!(project_order(cx, &tabs), vec![FIRST.to_owned()]);
    cx.update(|_, app| assert!(tabs.read(app).active.is_none()));

    middle_click(cx, SECOND_ROW);
    assert_eq!(
        project_order(cx, &tabs),
        vec![FIRST.to_owned(), SECOND.to_owned()]
    );
    cx.update(|_, app| assert!(tabs.read(app).active.is_none()));

    // Middle-clicking an already-open project neither duplicates nor
    // focuses its tab.
    middle_click(cx, FIRST_ROW);
    assert_eq!(
        project_order(cx, &tabs),
        vec![FIRST.to_owned(), SECOND.to_owned()]
    );
    cx.update(|_, app| assert!(tabs.read(app).active.is_none()));

    // A normal click still activates the background tab.
    click(cx, SECOND_ROW);
    active_view(cx, &tabs, SECOND);
}

fn middle_click_at(cx: &mut VisualTestContext, position: gpui::Point<gpui::Pixels>) {
    cx.simulate_event(MouseDownEvent {
        position,
        button: MouseButton::Middle,
        modifiers: Modifiers::none(),
        click_count: 1,
        first_mouse: false,
    });
    cx.simulate_event(MouseUpEvent {
        position,
        button: MouseButton::Middle,
        modifiers: Modifiers::none(),
        click_count: 1,
    });
    cx.run_until_parked();
}

#[gpui::test]
fn middle_click_on_project_actions_button_does_not_open_in_background(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let (_profile, projects_dir) = projects_fixture();
    let (tabs, cx) = mount(cx, projects_dir);

    // The `...` button (and its menu) swallow middle presses: no tab.
    let toggle = cx.debug_bounds("project-actions-toggle").unwrap();
    middle_click_at(cx, toggle.center());
    assert!(project_order(cx, &tabs).is_empty());
    cx.update(|_, app| assert!(tabs.read(app).active.is_none()));

    // Open a row's menu, then middle-click the other row: the menu is
    // dismissed and that project opens in the background, staying on
    // Home. (Which row owns the shared toggle selector depends on
    // rendered order, so derive it from the open menu.)
    click(cx, "project-actions-toggle");
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("project-actions-menu").is_some());
    let (other_row, other_id) = cx.update(|_, app| {
        let menu_project = tabs.read(app).home.read(app).project_menu.clone().unwrap();
        if menu_project == FIRST {
            (SECOND_ROW, SECOND)
        } else {
            (FIRST_ROW, FIRST)
        }
    });
    let other_bounds = cx.debug_bounds(other_row).unwrap();
    middle_click_at(cx, other_bounds.center());
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("project-actions-menu").is_none());
    cx.update(|_, app| {
        assert!(tabs.read(app).home.read(app).project_menu.is_none());
        assert!(tabs.read(app).active.is_none());
    });
    assert_eq!(project_order(cx, &tabs), vec![other_id.to_owned()]);
}

#[gpui::test]
fn project_tabs_keep_their_widths_and_scroll_between_fixed_controls(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects_dir = profile.path().join("projects");
    let projects = [
        "Notes",
        "Conference results and supplemental figures",
        "Supplementary tables for the journal",
        "Field observations and appendices",
        "Revision notes for the spring draft",
    ]
    .map(|name| refract_native::create_project(&projects_dir, name).unwrap());
    let first = projects[0].id.clone();
    let last = projects.last().unwrap().id.clone();
    let count = projects.len();
    let (tabs, cx) = mount(cx, projects_dir);
    cx.update(|window, app| {
        tabs.update(app, |tabs, cx| {
            for project in projects {
                tabs.open_project(project, window, cx);
            }
            tabs.activate(Some(first), window, cx);
        });
    });
    cx.run_until_parked();
    cx.refresh().unwrap();
    let widths = |cx: &mut VisualTestContext| {
        cx.update(|_, app| {
            let scroll = &tabs.read(app).scroll;
            (0..count)
                .map(|index| scroll.bounds_for_item(index).unwrap().size.width)
                .collect::<Vec<_>>()
        })
    };
    // Include room for the fixed workspace controls and the fixed
    // search button (28px + gap) alongside all five tabs.
    cx.simulate_resize(size(px(1714.), px(900.)));
    cx.refresh().unwrap();
    let wide = widths(cx);
    assert!(wide[0] < wide[1], "tab widths should follow their labels");
    cx.update(|_, app| assert_eq!(tabs.read(app).scroll.max_offset().x, px(0.)));

    // A keyboard-focused close button can belong to an inactive tab.
    cx.update(|window, app| {
        let tabs = tabs.read(app);
        assert_ne!(tabs.active.as_deref(), Some(last.as_str()));
        let close = tabs.projects.last().unwrap().close_focus.clone();
        window.focus(&close, app);
    });
    cx.refresh().unwrap();
    // Main's 720px plus the fixed search button (28px + gap) beside
    // the new-tab button, keeping the same project-viewport width.
    cx.simulate_resize(size(px(754.), px(900.)));
    cx.run_until_parked();
    cx.refresh().unwrap();
    assert_eq!(widths(cx), wide, "overflow must not shrink project tabs");
    cx.update(|_, app| {
        let scroll = &tabs.read(app).scroll;
        assert!(scroll.max_offset().x > px(0.));
        let focused_tab = scroll.bounds_for_item(count - 1).unwrap();
        assert!(
            focused_tab.right() + scroll.offset().x <= scroll.bounds().right() + px(1.),
            "resizing should keep the focused close button visible"
        );
    });
    let home = cx.debug_bounds("project-tabs-home").unwrap();
    let add = cx.debug_bounds("project-tabs-open").unwrap();

    cx.update(|window, app| {
        tabs.update(app, |tabs, cx| {
            tabs.activate(Some(last.clone()), window, cx)
        });
    });
    cx.refresh().unwrap();
    cx.update(|_, app| {
        let scroll = &tabs.read(app).scroll;
        let offset = scroll.offset().x;
        let viewport = scroll.bounds();
        let tab = scroll.bounds_for_item(count - 1).unwrap();
        assert!(
            offset < px(0.),
            "activating an overflowed tab should scroll"
        );
        assert!(tab.left() + offset >= viewport.left() - px(1.));
        assert!(tab.right() + offset <= viewport.right() + px(1.));
    });
    assert_eq!(cx.debug_bounds("project-tabs-home"), Some(home));
    assert_eq!(cx.debug_bounds("project-tabs-open"), Some(add));

    let (position, offset) = cx.update(|_, app| {
        let scroll = &tabs.read(app).scroll;
        (scroll.bounds().center(), scroll.offset().x)
    });
    cx.simulate_event(ScrollEvent {
        position,
        delta: ScrollDelta::Lines(point(0., 4.)),
        ..ScrollEvent::default()
    });
    cx.refresh().unwrap();
    cx.update(|_, app| {
        let scroll = &tabs.read(app).scroll;
        assert!(scroll.offset().x > offset);
        assert!(scroll.offset().x <= px(0.));
    });
    assert_eq!(cx.debug_bounds("project-tabs-home"), Some(home));
    assert_eq!(cx.debug_bounds("project-tabs-open"), Some(add));

    // Clicking the track below the tab labels scrolls without activating a tab.
    let (track, before) = cx.update(|_, app| {
        let scroll = &tabs.read(app).scroll;
        (
            scroll.bounds().bottom_left() + point(px(3.), -px(3.)),
            scroll.offset().x,
        )
    });
    cx.simulate_click(track, Modifiers::none());
    cx.refresh().unwrap();
    cx.update(|_, app| {
        let tabs = tabs.read(app);
        assert!(tabs.scroll.offset().x > before);
        assert_eq!(tabs.active.as_ref(), Some(&last));
    });

    // A lifted tab can be wider than the viewport. Its preview must not
    // grow the scroll range when positioned at the far end of the strip.
    // (325px plus the fixed search button, as above.)
    cx.simulate_resize(size(px(359.), px(900.)));
    cx.refresh().unwrap();
    let (viewport, max_offset) = cx.update(|_, app| {
        let scroll = &tabs.read(app).scroll;
        let viewport = scroll.bounds();
        assert!(wide[count - 1] > viewport.size.width);
        (viewport, scroll.max_offset().x)
    });
    cx.simulate_mouse_down(viewport.center(), MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    cx.update(|_, app| tabs.read(app).scroll.set_offset(point(-max_offset, px(0.))));
    let past_edge = point(viewport.right() + px(8.), viewport.center().y);
    cx.simulate_mouse_move(past_edge, MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    assert!(cx.debug_bounds(DRAG_PREVIEW).is_some());
    cx.update(|_, app| assert_eq!(tabs.read(app).scroll.max_offset().x, max_offset));
    cx.simulate_mouse_up(past_edge, MouseButton::Left, Modifiers::none());
}

#[gpui::test]
fn dragging_an_inactive_project_tab_activates_on_mouse_down_and_reorders_on_release(
    cx: &mut TestAppContext,
) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let (_profile, projects_dir) = projects_fixture();
    let (tabs, cx) = mount(cx, projects_dir);
    let (first_ids, second_ids) = open_fixture_tabs(cx, &tabs);

    cx.refresh().unwrap();
    let first_tab = cx.debug_bounds(FIRST_TAB).expect(FIRST_TAB);
    let second_tab = cx.debug_bounds(SECOND_TAB).expect(SECOND_TAB);
    let second_close = cx.debug_bounds(SECOND_CLOSE).expect(SECOND_CLOSE);
    let strip = cx
        .debug_bounds("project-tab-strip")
        .expect("project-tab-strip");
    // Past the second tab's centre (over its close button), so a drag
    // ending here drops the first tab after the second.
    let past_second_x = second_close.right() - px(4.);
    assert!(past_second_x > second_tab.center().x);
    let content_y = strip.bottom() + px(360.);
    let original_order = vec![FIRST.to_owned(), SECOND.to_owned()];

    // Mouse-down activates the inactive project immediately, before any
    // mouse-up, and does not reorder anything yet.
    cx.simulate_mouse_down(first_tab.center(), MouseButton::Left, Modifiers::none());
    cx.run_until_parked();
    assert_eq!(active_view(cx, &tabs, FIRST).entity_id(), first_ids.0);
    assert_eq!(tab_entity_ids(cx, &tabs, FIRST), first_ids);
    assert_eq!(tab_entity_ids(cx, &tabs, SECOND), second_ids);
    assert_eq!(project_order(cx, &tabs), original_order);
    cx.update(|_, app| app.set_reduce_motion(false));

    // Horizontal movement shows the drag preview and drop slot past the
    // second tab, but the project order only changes on release.
    cx.simulate_mouse_move(
        point(past_second_x, first_tab.center().y),
        MouseButton::Left,
        Modifiers::none(),
    );
    cx.refresh().unwrap();
    assert_eq!(project_order(cx, &tabs), original_order);
    let preview = cx.debug_bounds(DRAG_PREVIEW).expect(DRAG_PREVIEW);
    assert!(preview.origin.x > first_tab.origin.x);
    let drop_slot = cx.debug_bounds(DROP_SLOT).expect(DROP_SLOT);
    assert!(drop_slot.center().x > second_tab.center().x);
    let preview_y = preview.origin.y;
    let drop_slot_y = drop_slot.origin.y;
    assert_eq!(
        cx.debug_bounds(SECOND_TAB).unwrap().left(),
        second_tab.left()
    );
    cx.executor().advance_clock(Duration::from_millis(40));
    cx.update(|window, app| window.simulate_next_frame(app));
    cx.refresh().unwrap();
    let moving_peer = cx.debug_bounds(SECOND_TAB).unwrap().left();
    assert!(moving_peer < second_tab.left() && moving_peer > first_tab.left());

    // Moving diagonally down into the content keeps the preview and drop
    // slot at their fixed strip height, still without reordering.
    cx.simulate_mouse_move(
        point(past_second_x, content_y),
        MouseButton::Left,
        Modifiers::none(),
    );
    cx.refresh().unwrap();
    assert_eq!(project_order(cx, &tabs), original_order);
    let preview = cx.debug_bounds(DRAG_PREVIEW).expect(DRAG_PREVIEW);
    assert_eq!(
        preview.origin.y, preview_y,
        "drag preview must stay at its strip height when the pointer moves diagonally"
    );
    let drop_slot = cx.debug_bounds(DROP_SLOT).expect(DROP_SLOT);
    assert_eq!(drop_slot.origin.y, drop_slot_y);
    assert!(drop_slot.center().x > second_tab.center().x);

    // Releasing with the pointer vertically in the content still snaps
    // the tab to the slot chosen by its X position.
    cx.update(|_, app| app.set_reduce_motion(true));
    cx.simulate_mouse_up(
        point(past_second_x, content_y),
        MouseButton::Left,
        Modifiers::none(),
    );
    cx.run_until_parked();
    cx.refresh().unwrap();
    assert_eq!(
        project_order(cx, &tabs),
        vec![SECOND.to_owned(), FIRST.to_owned()]
    );
    assert_eq!(active_view(cx, &tabs, FIRST).entity_id(), first_ids.0);
    assert_eq!(tab_entity_ids(cx, &tabs, FIRST), first_ids);
    assert_eq!(tab_entity_ids(cx, &tabs, SECOND), second_ids);
    assert!(cx.debug_bounds(DRAG_PREVIEW).is_none());
    assert!(cx.debug_bounds(DROP_SLOT).is_none());
    assert!(
        cx.debug_bounds(FIRST_TAB).expect(FIRST_TAB).center().x
            > cx.debug_bounds(SECOND_TAB).expect(SECOND_TAB).center().x,
        "visual tab order should follow the reordered projects"
    );

    // Close still works through the existing click path after a drag.
    click(cx, FIRST_CLOSE);
    assert_eq!(project_order(cx, &tabs), vec![SECOND.to_owned()]);
    assert_eq!(active_view(cx, &tabs, SECOND).entity_id(), second_ids.0);
}

#[gpui::test]
fn escape_cancels_a_project_tab_drag_without_reordering(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let (_profile, projects_dir) = projects_fixture();
    let (tabs, cx) = mount(cx, projects_dir);
    let (first_ids, second_ids) = open_fixture_tabs(cx, &tabs);

    cx.refresh().unwrap();
    let first_tab = cx.debug_bounds(FIRST_TAB).expect(FIRST_TAB);
    let second_tab = cx.debug_bounds(SECOND_TAB).expect(SECOND_TAB);
    let second_close = cx.debug_bounds(SECOND_CLOSE).expect(SECOND_CLOSE);
    let past_second_x = second_close.right() - px(4.);
    assert!(past_second_x > second_tab.center().x);
    let original_order = vec![FIRST.to_owned(), SECOND.to_owned()];

    cx.simulate_mouse_down(first_tab.center(), MouseButton::Left, Modifiers::none());
    cx.run_until_parked();
    assert_eq!(active_view(cx, &tabs, FIRST).entity_id(), first_ids.0);
    cx.simulate_mouse_move(
        point(past_second_x, first_tab.center().y),
        MouseButton::Left,
        Modifiers::none(),
    );
    cx.refresh().unwrap();
    assert!(cx.debug_bounds(DRAG_PREVIEW).is_some());
    assert_eq!(project_order(cx, &tabs), original_order);

    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    cx.refresh().unwrap();
    assert!(cx.debug_bounds(DRAG_PREVIEW).is_none());
    assert!(cx.debug_bounds(DROP_SLOT).is_none());
    assert_eq!(project_order(cx, &tabs), original_order);
    assert_eq!(tab_entity_ids(cx, &tabs, FIRST), first_ids);
    assert_eq!(tab_entity_ids(cx, &tabs, SECOND), second_ids);

    // Releasing after Escape must not apply the cancelled drag, though
    // the project activated on mouse-down stays active.
    cx.simulate_mouse_up(
        point(past_second_x, first_tab.center().y),
        MouseButton::Left,
        Modifiers::none(),
    );
    cx.run_until_parked();
    assert_eq!(project_order(cx, &tabs), original_order);
    assert_eq!(active_view(cx, &tabs, FIRST).entity_id(), first_ids.0);
    assert_eq!(tab_entity_ids(cx, &tabs, FIRST), first_ids);
    assert_eq!(tab_entity_ids(cx, &tabs, SECOND), second_ids);
}

#[gpui::test]
fn startup_closes_all_tabs_by_default(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let (_profile, projects_dir) = projects_fixture();
    let (tabs, cx) = mount(cx, projects_dir.clone());
    cx.update(|_, app| {
        let tabs = tabs.read(app);
        assert!(tabs.projects.is_empty());
        assert!(tabs.active.is_none());
        assert!(!tabs.restore_tabs_on_startup());
    });
    assert_eq!(read_startup_tabs(&projects_dir), StartupTabs::default());
}

#[gpui::test]
fn startup_reopens_remembered_tabs_in_order_with_the_saved_selection(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let (_profile, projects_dir) = projects_fixture();
    write_startup_tabs(
        &projects_dir,
        StartupTabs {
            auto_hide_top_bar: false,
            pdf_stats: false,
            restore_tabs_on_startup: true,
            open_tab_ids: vec![SECOND.to_owned(), FIRST.to_owned()],
            active_tab_id: Some(FIRST.to_owned()),
        },
    );
    let (tabs, cx) = mount(cx, projects_dir.clone());
    assert_eq!(
        project_order(cx, &tabs),
        vec![SECOND.to_owned(), FIRST.to_owned()]
    );
    let first = active_view(cx, &tabs, FIRST);
    cx.update(|_, app| {
        assert_eq!(
            first.read(app).selection.as_ref().unwrap().project.id,
            FIRST
        );
        assert!(tabs.read(app).restore_tabs_on_startup());
    });
    // The restored session replaces the saved record with the canonical
    // list of tabs that actually reopened.
    let saved = read_startup_tabs(&projects_dir);
    assert!(saved.restore_tabs_on_startup);
    assert_eq!(saved.open_tab_ids, [SECOND, FIRST]);
    assert_eq!(saved.active_tab_id.as_deref(), Some(FIRST));
}

#[gpui::test]
fn startup_restore_skips_missing_projects_and_falls_back_to_home(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let (_profile, projects_dir) = projects_fixture();
    const MISSING: &str = "b3b9ffb5-13c0-4d22-b427-54520347684d";
    write_startup_tabs(
        &projects_dir,
        StartupTabs {
            auto_hide_top_bar: false,
            pdf_stats: false,
            restore_tabs_on_startup: true,
            open_tab_ids: vec![FIRST.to_owned(), MISSING.to_owned(), SECOND.to_owned()],
            active_tab_id: Some(MISSING.to_owned()),
        },
    );
    let (tabs, cx) = mount(cx, projects_dir.clone());
    assert_eq!(
        project_order(cx, &tabs),
        vec![FIRST.to_owned(), SECOND.to_owned()]
    );
    cx.update(|_, app| assert!(tabs.read(app).active.is_none()));
    // The missing project is forgotten rather than retried every launch.
    let saved = read_startup_tabs(&projects_dir);
    assert_eq!(saved.open_tab_ids, [FIRST, SECOND]);
    assert_eq!(saved.active_tab_id, None);
}

#[gpui::test]
fn tab_history_starts_with_the_open_tabs_when_remembering_is_enabled(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let (_profile, projects_dir) = projects_fixture();
    let (tabs, cx) = mount(cx, projects_dir.clone());

    click(cx, FIRST_ROW);
    click(cx, "project-tabs-home");
    click(cx, SECOND_ROW);
    click(cx, FIRST_TAB);
    active_view(cx, &tabs, FIRST);
    cx.run_until_parked();

    // While the policy is off, no session snapshot is kept.
    let saved = read_startup_tabs(&projects_dir);
    assert!(!saved.restore_tabs_on_startup);
    assert!(saved.open_tab_ids.is_empty());
    assert_eq!(saved.active_tab_id, None);

    // Enabling captures the tabs open at that moment, and later changes
    // are remembered from then on.
    cx.update(|_, app| {
        tabs.update(app, |tabs, cx| tabs.set_restore_tabs_on_startup(true, cx));
    });
    cx.run_until_parked();
    let saved = read_startup_tabs(&projects_dir);
    assert!(saved.restore_tabs_on_startup);
    assert_eq!(saved.open_tab_ids, [FIRST, SECOND]);
    assert_eq!(saved.active_tab_id.as_deref(), Some(FIRST));
    cx.update(|_, app| assert!(tabs.read(app).restore_tabs_on_startup()));

    click(cx, SECOND_CLOSE);
    cx.run_until_parked();
    let saved = read_startup_tabs(&projects_dir);
    assert_eq!(saved.open_tab_ids, [FIRST]);
    assert_eq!(saved.active_tab_id.as_deref(), Some(FIRST));
}

#[gpui::test]
fn remembered_order_follows_tab_reorders(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let (_profile, projects_dir) = projects_fixture();
    let (tabs, cx) = mount(cx, projects_dir.clone());
    open_fixture_tabs(cx, &tabs);
    cx.update(|_, app| {
        tabs.update(app, |tabs, cx| tabs.set_restore_tabs_on_startup(true, cx));
    });
    cx.run_until_parked();
    assert_eq!(
        read_startup_tabs(&projects_dir).open_tab_ids,
        [FIRST, SECOND]
    );

    cx.refresh().unwrap();
    let first_tab = cx.debug_bounds(FIRST_TAB).expect(FIRST_TAB);
    let second_close = cx.debug_bounds(SECOND_CLOSE).expect(SECOND_CLOSE);
    let past_second_x = second_close.right() - px(4.);
    cx.simulate_mouse_down(first_tab.center(), MouseButton::Left, Modifiers::none());
    cx.run_until_parked();
    cx.simulate_mouse_move(
        point(past_second_x, first_tab.center().y),
        MouseButton::Left,
        Modifiers::none(),
    );
    cx.refresh().unwrap();
    cx.simulate_mouse_up(
        point(past_second_x, first_tab.center().y),
        MouseButton::Left,
        Modifiers::none(),
    );
    cx.run_until_parked();
    assert_eq!(
        project_order(cx, &tabs),
        vec![SECOND.to_owned(), FIRST.to_owned()]
    );

    let saved = read_startup_tabs(&projects_dir);
    assert_eq!(saved.open_tab_ids, [SECOND, FIRST]);
    assert_eq!(saved.active_tab_id.as_deref(), Some(FIRST));
}

#[gpui::test]
fn closing_active_tab_preserves_keyboard_focus_and_deactivates_its_view(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let (_profile, projects_dir) = projects_fixture();
    let (tabs, cx) = mount(cx, projects_dir);
    open_fixture_tabs(cx, &tabs);
    let second = active_view(cx, &tabs, SECOND);
    cx.refresh().unwrap();
    cx.simulate_keystrokes("ctrl-tab");
    let first = active_view(cx, &tabs, FIRST);
    cx.update(|_, app| assert!(first.read(app).keyboard_focus));

    let close_tab = if cfg!(target_os = "macos") {
        "cmd-w"
    } else {
        "ctrl-w"
    };
    cx.refresh().unwrap();
    cx.simulate_keystrokes(close_tab);
    cx.run_until_parked();
    assert_eq!(project_order(cx, &tabs), vec![SECOND.to_owned()]);
    let second_after = active_view(cx, &tabs, SECOND);
    assert_eq!(second_after.entity_id(), second.entity_id());
    cx.update(|window, app| {
        assert!(
            second.read(app).keyboard_focus,
            "a keyboard close must keep keyboard mode on the next tab"
        );
        assert!(second.read(app).is_active_tab());
        assert!(
            !first.read(app).is_active_tab(),
            "the closed tab's view must be deactivated"
        );
        let second_tab = tabs
            .read(app)
            .projects
            .iter()
            .find(|tab| tab.id == SECOND)
            .unwrap();
        assert!(second_tab.focus.is_focused(window));
    });

    // Closing the last project hands Home the same keyboard mode.
    cx.refresh().unwrap();
    cx.simulate_keystrokes(close_tab);
    cx.run_until_parked();
    assert!(project_order(cx, &tabs).is_empty());
    cx.update(|window, app| {
        let tabs = tabs.read(app);
        assert!(tabs.active.is_none());
        assert!(tabs.home.read(app).keyboard_focus);
        assert!(tabs.home_focus.is_focused(window));
        assert!(!second.read(app).is_active_tab());
    });
}

#[gpui::test]
fn reopening_a_project_from_home_supersedes_its_closed_tab_entry(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let (_profile, projects_dir) = projects_fixture();
    let (tabs, cx) = mount(cx, projects_dir);
    open_fixture_tabs(cx, &tabs);

    let (close_tab, reopen_tab) = if cfg!(target_os = "macos") {
        ("cmd-w", "cmd-shift-t")
    } else {
        ("ctrl-w", "ctrl-shift-t")
    };
    cx.refresh().unwrap();
    cx.simulate_keystrokes(close_tab);
    cx.run_until_parked();
    assert_eq!(project_order(cx, &tabs), vec![FIRST.to_owned()]);
    active_view(cx, &tabs, FIRST);

    // Reopen Second from Home instead of through the reopen shortcut.
    click(cx, "project-tabs-home");
    click(cx, SECOND_ROW);
    active_view(cx, &tabs, SECOND);
    click(cx, FIRST_TAB);
    active_view(cx, &tabs, FIRST);

    // The closed-tab entry was superseded by the Home reopen, so the
    // shortcut is a no-op rather than re-activating the open tab.
    cx.refresh().unwrap();
    cx.simulate_keystrokes(reopen_tab);
    cx.run_until_parked();
    assert_eq!(
        project_order(cx, &tabs),
        vec![FIRST.to_owned(), SECOND.to_owned()]
    );
    active_view(cx, &tabs, FIRST);
    cx.update(|_, app| assert!(tabs.read(app).closed_tabs.is_empty()));
}

#[gpui::test]
fn search_closed_row_does_not_activate_while_a_background_tab_is_closing(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let (_profile, tabs, cx, projects) =
        mount_with_open_projects(cx, &["Alpha", "Beta", "Gamma"], 2);
    let [alpha, beta, gamma] = projects
        .iter()
        .map(|project| project.id.clone())
        .collect::<Vec<_>>()
        .try_into()
        .unwrap();
    let alpha_view = cx.update(|_, app| {
        tabs.read(app)
            .projects
            .iter()
            .find(|tab| tab.id == alpha)
            .unwrap()
            .view
            .clone()
    });

    // Make Alpha's close hang on a pending save, so it stays pending
    // while the picker is used.
    cx.update(|window, app| {
        alpha_view.update(app, |view, cx| {
            view.save_task = Some(cx.spawn_in(window, async |_, _| {
                std::future::pending::<()>().await;
            }));
        });
    });
    cx.refresh().unwrap();
    cx.simulate_keystrokes(search_shortcut());
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("project-tab-search-dialog").is_some());

    let alpha_close = cx
        .debug_bounds("project-tab-search-close-0")
        .expect("Alpha row close button");
    cx.simulate_click(alpha_close.center(), Modifiers::none());
    cx.run_until_parked();
    cx.update(|window, app| {
        let tabs = tabs.read(app);
        assert_eq!(tabs.closing.as_deref(), Some(alpha.as_str()));
        assert_eq!(tabs.active.as_deref(), Some(beta.as_str()));
        let search = tabs.tab_search.as_ref().unwrap();
        assert!(search.query.read(app).focus_handle(app).is_focused(window));
    });

    // Gamma is a closed project: clicking its row must not activate
    // it while Alpha's close is still pending.
    cx.simulate_input("amm");
    cx.refresh().unwrap();
    let gamma_row = search_row_bounds(cx, 0).expect("closed Gamma row");
    cx.simulate_click(gamma_row.center(), Modifiers::none());
    cx.run_until_parked();
    assert_eq!(
        project_order(cx, &tabs),
        vec![alpha.clone(), beta.clone(), gamma.clone()]
    );
    active_view(cx, &tabs, &beta);
    cx.update(|_, app| assert_eq!(tabs.read(app).closing.as_deref(), Some(alpha.as_str())));

    // Let Alpha finish closing in the background; Beta stays active.
    cx.update(|window, app| {
        alpha_view.update(app, |view, cx| {
            view.save_task = None;
            view.resume_navigation(window, cx);
        });
    });
    cx.run_until_parked();
    assert_eq!(project_order(cx, &tabs), vec![beta.clone(), gamma.clone()]);
    active_view(cx, &tabs, &beta);
}

#[gpui::test]
fn aborting_window_exit_keeps_a_still_open_active_tab_active(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let (_profile, projects_dir) = projects_fixture();
    let (tabs, cx) = mount(cx, projects_dir);
    open_fixture_tabs(cx, &tabs);

    // Simulate reaching the abort path with a tab still open (for
    // example an edited draft promoted during the exit).
    cx.update(|window, app| {
        tabs.update(app, |tabs, cx| {
            tabs.exit = Some(WindowExit {
                navigation: Navigation::CloseWindow,
                remaining: std::collections::VecDeque::new(),
            });
            tabs.abort_exit(window, cx);
        });
    });
    cx.run_until_parked();

    assert_eq!(
        project_order(cx, &tabs),
        vec![FIRST.to_owned(), SECOND.to_owned()]
    );
    active_view(cx, &tabs, SECOND);
    cx.update(|_, app| assert!(tabs.read(app).exit.is_none()));
}

#[gpui::test]
fn update_toast_survives_time_and_tab_changes_until_dismissed(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let (_profile, projects_dir) = projects_fixture();
    let (tabs, cx) = mount(cx, projects_dir);
    let home = cx.update(|_, app| tabs.read(app).home.clone());
    let ready = |cx: &mut VisualTestContext, version: &str| {
        cx.update(|_, app| {
            home.update(app, |view, cx| {
                view.settings.update_toast = Some(version.into());
                cx.notify();
            })
        });
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("toast-restart-update").is_some());
    };
    ready(cx, "0.4.4");
    click(cx, FIRST_ROW);
    cx.executor().advance_clock(Duration::from_secs(1200));
    cx.run_until_parked();
    click(cx, "dismiss-update");
    cx.update(|_, app| {
        home.update(app, |view, cx| {
            view.settings
                .finish_update_check(Ok(crate::settings_view::UpdateCheck::Unchanged(
                    "0.4.4".into(),
                )));
            cx.notify();
        })
    });
    click(cx, "project-tabs-home");
    assert!(cx.debug_bounds("toast-restart-update").is_none());
    ready(cx, "0.4.5");
}
