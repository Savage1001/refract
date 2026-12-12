use super::*;
use gpui::{Modifiers, TestAppContext, VisualTestContext, point};
use gpui_component::WindowExt as _;

#[test]
fn restores_the_window_state_saved_at_exit() {
    let profile = tempfile::tempdir().unwrap();
    let bounds = Bounds::new(point(px(0.), px(0.)), size(px(1440.), px(900.)));
    assert!(matches!(
        initial_window_bounds(&Profile::new(profile.path()), bounds),
        WindowBounds::Windowed(_)
    ));
    save_window_maximized(&Profile::new(profile.path()), true).unwrap();
    assert!(matches!(
        initial_window_bounds(&Profile::new(profile.path()), bounds),
        WindowBounds::Maximized(_)
    ));
    save_window_maximized(&Profile::new(profile.path()), false).unwrap();
    assert!(matches!(
        initial_window_bounds(&Profile::new(profile.path()), bounds),
        WindowBounds::Windowed(_)
    ));
}

#[gpui::test]
fn rapid_preference_writes_serialize_and_persist_the_latest(cx: &mut TestAppContext) {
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
    // Back-to-back preference writes must not race or land out of order:
    // the serialized background writer persists only the latest value.
    // The burst starts and ends with different values, so retaining only
    // the first queued write (true) would fail the final assertion.
    cx.update(|_, app| {
        library.update(app, |view, cx| {
            view.set_library_grid(true, cx);
            view.set_library_grid(false, cx);
            view.set_library_grid(true, cx);
            view.set_library_grid(false, cx);
        });
    });
    cx.run_until_parked();
    let path = Profile::new(profile.path()).library_preferences_file();
    let preferences = refract_native::project_catalog::LibraryPreferences::read(&path);
    assert!(!preferences.grid, "latest queued grid choice must persist");
    // Later writes serialize after earlier ones: each lands in order.
    cx.update(|_, app| {
        library.update(app, |view, cx| view.set_library_grid(true, cx));
    });
    cx.run_until_parked();
    assert!(
        refract_native::project_catalog::LibraryPreferences::read(&path).grid,
        "second serialized write must overwrite the first"
    );
    cx.update(|_, app| {
        library.update(app, |view, cx| view.set_library_grid(false, cx));
    });
    cx.run_until_parked();
    assert!(
        !refract_native::project_catalog::LibraryPreferences::read(&path).grid,
        "third serialized write must overwrite the second"
    );
    cx.update(|_, app| {
        let library = library.read(app);
        assert_eq!(library.persistence.critical_error_serial(), 0);
        assert!(!library.persistence.has_critical_errors());
        assert!(library.toasts.is_empty());
    });
}

#[gpui::test]
fn failed_coalesced_folder_writes_restore_the_last_persisted_state(cx: &mut TestAppContext) {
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
    let folders_path = Profile::new(profile.path()).project_folders_file();
    let add_folder = |cx: &mut VisualTestContext, id: &'static str, name: &'static str| {
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.update_project_folders(window, cx, |folders| {
                    folders.names.insert(id.to_owned(), name.to_owned());
                });
            })
        });
    };
    let folder_names = |cx: &mut VisualTestContext| {
        cx.update(|_, app| {
            library
                .read(app)
                .catalog
                .folders
                .names
                .keys()
                .cloned()
                .collect::<Vec<_>>()
        })
    };

    // A successful write advances the last-persisted snapshot.
    add_folder(cx, "alpha", "Alpha");
    cx.run_until_parked();
    assert_eq!(folder_names(cx), ["alpha"]);
    assert!(ProjectFolders::read(&projects).names.contains_key("alpha"));

    // Block the target (a directory squatting on the file path) so the
    // next writes fail. Two edits coalesce behind one another; the
    // failure must roll back to the persisted state ("alpha" only),
    // not to the second edit's optimistic predecessor ("alpha"+"beta").
    fs::remove_file(&folders_path).unwrap();
    fs::create_dir(&folders_path).unwrap();
    cx.update(|window, app| {
        library.update(app, |view, cx| {
            view.update_project_folders(window, cx, |folders| {
                folders.names.insert("beta".into(), "Beta".into());
            });
            view.update_project_folders(window, cx, |folders| {
                folders.names.insert("gamma".into(), "Gamma".into());
            });
        })
    });
    cx.run_until_parked();
    assert_eq!(
        folder_names(cx),
        ["alpha"],
        "failed writes must restore the last-persisted folders"
    );

    // Clearing the obstruction lets a retry of the move persist.
    fs::remove_dir(&folders_path).unwrap();
    add_folder(cx, "gamma", "Gamma");
    cx.run_until_parked();
    assert_eq!(folder_names(cx), ["alpha", "gamma"]);
    let persisted = ProjectFolders::read(&projects);
    assert!(persisted.names.contains_key("alpha"));
    assert!(persisted.names.contains_key("gamma"));
    assert!(!persisted.names.contains_key("beta"));
}

#[gpui::test]
fn exit_rechecks_write_gates_after_the_persistence_drain(cx: &mut TestAppContext) {
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    cx.update(initialize_app);
    let app_cx = cx.clone();
    let mut library = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let app = cx.new(|cx| Library::new(projects, window, cx));
        library = Some(app.clone());
        Root::new(app, window, cx)
    });
    let library = library.unwrap();
    cx.run_until_parked();
    cx.update(|window, app| {
        library.update(app, |library, cx| {
            library.request_navigation(Navigation::CloseWindow, window, cx);
            // The exit has been popped from the navigation queue and is
            // draining in `exit_task`; it still counts as preparing exit.
            assert!(
                library.preparing_exit(),
                "exit_task must count as preparing exit"
            );
            // An edit landing while the exit drain is pending starts an
            // autosave; teardown must not proceed behind it.
            library.save_task = Some(cx.spawn_in(window, async |_, _| {
                std::future::pending::<()>().await;
            }));
        });
    });
    cx.run_until_parked();
    app_cx.update(|app| assert_eq!(app.windows().len(), 1, "exit must wait for the save"));

    cx.update(|window, app| {
        library.update(app, |library, cx| {
            library.save_task = None;
            library.resume_navigation(window, cx);
        });
    });
    cx.run_until_parked();
    app_cx.update(|app| assert!(app.windows().is_empty(), "exit proceeds once gates clear"));
}

#[gpui::test]
fn failed_persistence_write_keeps_the_window_open_at_exit(cx: &mut TestAppContext) {
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    // Block the project-folders file so its background write fails.
    let folders_path = Profile::new(profile.path()).project_folders_file();
    fs::create_dir_all(profile.path()).unwrap();
    fs::create_dir(&folders_path).unwrap();
    cx.update(initialize_app);
    let app_cx = cx.clone();
    let mut library = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let app = cx.new(|cx| Library::new(projects, window, cx));
        library = Some(app.clone());
        Root::new(app, window, cx)
    });
    let library = library.unwrap();
    cx.run_until_parked();
    cx.update(|window, app| {
        library.update(app, |library, cx| {
            library.update_project_folders(window, cx, |folders| {
                folders.names.insert("alpha".into(), "Alpha".into());
            });
        });
    });
    cx.update(|window, app| {
        library.update(app, |library, cx| {
            library.request_navigation(Navigation::CloseWindow, window, cx);
        });
    });
    cx.run_until_parked();
    // The failed folder save keeps the window open so its toast renders
    // and the user can retry, instead of closing unseen.
    app_cx.update(|app| {
        assert_eq!(
            app.windows().len(),
            1,
            "failed write must keep the window open"
        );
        assert!(
            library
                .read(app)
                .toasts
                .iter()
                .any(|toast| toast.message.contains("Could not save project folders")),
            "folder-save error must surface as a toast: {:?}",
            library
                .read(app)
                .toasts
                .iter()
                .map(|toast| toast.message.clone())
                .collect::<Vec<_>>()
        );
    });

    // Clearing the obstruction lets a retry of the close proceed.
    fs::remove_dir(&folders_path).unwrap();
    cx.update(|window, app| {
        library.update(app, |library, cx| {
            library.request_navigation(Navigation::CloseWindow, window, cx);
        });
    });
    cx.run_until_parked();
    app_cx.update(|app| assert!(app.windows().is_empty()));
}

#[gpui::test]
fn failed_persistence_write_in_another_tab_keeps_the_window_open_at_exit(cx: &mut TestAppContext) {
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    // Block the target (a directory squatting on the file path) so the
    // other Library's background write fails.
    let blocked = profile.path().join("blocked-workspace-panes.json");
    fs::create_dir_all(profile.path()).unwrap();
    fs::create_dir(&blocked).unwrap();
    cx.update(initialize_app);
    let app_cx = cx.clone();
    let mut library = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| Library::new(projects.clone(), window, cx));
        library = Some(view.clone());
        Root::new(view, window, cx)
    });
    let library = library.unwrap();
    // A second Library sharing Home's writer, as a project tab does in
    // a tabbed window.
    let other = cx.update(|window, app| {
        let shared = library.read(app).persistence.clone();
        app.new(|cx| {
            Library::new_view(
                projects.clone(),
                shared,
                Rc::default(),
                None,
                None,
                window,
                cx,
            )
        })
    });
    cx.run_until_parked();
    // The other Library enqueues a critical workspace-pane write (the
    // same routing `save_panes` uses) that fails on the blocked path.
    cx.update(|_, app| {
        other.update(app, |library, cx| {
            let path = blocked.clone();
            let work_path = blocked.clone();
            library.persistence.enqueue(
                cx,
                path,
                "Couldn’t save the visible workspace panes.",
                move || fs::write(&work_path, "panes"),
                |_, _| {},
                |library, cx, message| library.note_persistence_error(message, cx),
            );
        });
    });
    // Home exits, draining the shared writer the other Library failed on.
    cx.update(|window, app| {
        library.update(app, |library, cx| {
            library.request_navigation(Navigation::CloseWindow, window, cx);
        });
    });
    cx.run_until_parked();
    app_cx.update(|app| {
        assert_eq!(
            app.windows().len(),
            1,
            "other tab's failed write must keep the window open"
        );
        let library = library.read(app);
        assert_eq!(
            library.persistence.critical_error_serial(),
            1,
            "the other Library's failure must bump the shared critical serial"
        );
        assert!(
            !library.persistence.has_critical_errors(),
            "the shared critical error queue must be drained into Home's toast"
        );
        assert_eq!(
            library
                .toasts
                .iter()
                .filter(|toast| toast.message.contains("visible workspace panes"))
                .count(),
            1,
            "other tab's failure must toast once on Home: {:?}",
            library
                .toasts
                .iter()
                .map(|toast| toast.message.clone())
                .collect::<Vec<_>>()
        );
    });

    // The abort happened once and the shared queue was consumed, so a
    // retry of the close proceeds.
    fs::remove_dir(&blocked).unwrap();
    cx.update(|window, app| {
        library.update(app, |library, cx| {
            library.request_navigation(Navigation::CloseWindow, window, cx);
        });
    });
    cx.run_until_parked();
    app_cx.update(|app| assert!(app.windows().is_empty(), "retry after abort must close"));
}

#[gpui::test]
fn failed_persistence_write_while_home_is_hidden_keeps_window_open_with_visible_toast(
    cx: &mut TestAppContext,
) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let first = refract_native::create_project(&projects, "First").unwrap();
    let second = refract_native::create_project(&projects, "Second").unwrap();
    let blocked = profile.path().join("blocked-workspace-panes.json");
    fs::create_dir_all(profile.path()).unwrap();
    fs::create_dir(&blocked).unwrap();
    cx.update(|app| {
        initialize_app(app);
        app.set_reduce_motion(true);
    });
    let app_cx = cx.clone();
    let mut tabs = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| ProjectTabs::new(projects.clone(), window, cx));
        tabs = Some(view.clone());
        Root::new(view, window, cx)
    });
    let tabs = tabs.unwrap();
    cx.run_until_parked();

    let first_id = first.id.clone();
    let second_id = second.id.clone();
    cx.update(|window, app| {
        tabs.update(app, |tabs, cx| {
            tabs.open_project(first, window, cx);
            tabs.open_project(second, window, cx);
            tabs.activate(Some(second_id.clone()), window, cx);
        });
    });
    cx.run_until_parked();

    let (first_tab, second_tab) = cx.update(|_, app| {
        let tabs = tabs.read(app);
        assert_eq!(tabs.active.as_deref(), Some(second_id.as_str()));
        assert!(!tabs.home.read(app).is_active_tab());
        let first_tab = tabs
            .projects
            .iter()
            .find(|tab| tab.id == first_id)
            .unwrap()
            .view
            .clone();
        let second_tab = tabs
            .projects
            .iter()
            .find(|tab| tab.id == second_id)
            .unwrap()
            .view
            .clone();
        (first_tab, second_tab)
    });

    cx.update(|window, app| {
        first_tab.update(app, |library, cx| {
            let path = blocked.clone();
            let work_path = blocked.clone();
            library.persistence.enqueue(
                cx,
                path,
                "Couldn’t save the visible workspace panes.",
                move || fs::write(&work_path, "panes"),
                |_, _| {},
                |library, cx, message| library.note_persistence_error(message, cx),
            );
        });
        tabs.update(app, |tabs, cx| {
            tabs.request_exit(Navigation::CloseWindow, window, cx);
        });
    });
    cx.run_until_parked();

    app_cx.update(|app| {
        assert_eq!(
            app.windows().len(),
            1,
            "failed write in another tab must keep the tabbed window open"
        );
        let tabs_state = tabs.read(app);
        assert_eq!(
            tabs_state.active.as_deref(),
            Some(second_id.as_str()),
            "aborted exit must keep the active project tab visible"
        );
        assert!(
            tabs_state.home.read(app).toasts.is_empty(),
            "toast must not be stranded on hidden Home"
        );
        let home = tabs_state.home.read(app);
        assert_eq!(home.persistence.critical_error_serial(), 1);
        assert!(!home.persistence.has_critical_errors());
        let visible = second_tab.read(app);
        assert_eq!(
            visible
                .toasts
                .iter()
                .filter(|toast| toast.message.contains("visible workspace panes"))
                .count(),
            1,
            "other tab's failure must toast once on the visible tab: {:?}",
            visible
                .toasts
                .iter()
                .map(|toast| toast.message.clone())
                .collect::<Vec<_>>()
        );
    });

    fs::remove_dir(&blocked).unwrap();
    cx.update(|window, app| {
        tabs.update(app, |tabs, cx| {
            tabs.request_exit(Navigation::CloseWindow, window, cx);
        });
    });
    cx.run_until_parked();
    app_cx.update(|app| assert!(app.windows().is_empty(), "retry after abort must close"));
}

#[gpui::test]
fn best_effort_persistence_failure_in_another_tab_does_not_block_exit(cx: &mut TestAppContext) {
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let blocked = profile.path().join("blocked-workspace-panes.json");
    fs::create_dir_all(profile.path()).unwrap();
    fs::create_dir(&blocked).unwrap();
    cx.update(initialize_app);
    let app_cx = cx.clone();
    let mut library = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| Library::new(projects.clone(), window, cx));
        library = Some(view.clone());
        Root::new(view, window, cx)
    });
    let library = library.unwrap();
    let other = cx.update(|window, app| {
        let shared = library.read(app).persistence.clone();
        app.new(|cx| {
            Library::new_view(
                projects.clone(),
                shared,
                Rc::default(),
                None,
                None,
                window,
                cx,
            )
        })
    });
    cx.run_until_parked();
    // A best-effort write (log-only error callback, like the theme and
    // startup-tabs preferences) fails through the shared writer.
    cx.update(|_, app| {
        other.update(app, |library, cx| {
            let path = blocked.clone();
            let work_path = blocked.clone();
            library.persistence.enqueue(
                cx,
                path,
                "Couldn’t save the visible workspace panes.",
                move || fs::write(&work_path, "panes"),
                |_, _| {},
                |_, _, message| eprintln!("{message}"),
            );
        });
    });
    cx.update(|window, app| {
        library.update(app, |library, cx| {
            library.request_navigation(Navigation::CloseWindow, window, cx);
        });
    });
    cx.run_until_parked();
    app_cx.update(|app| {
        assert!(
            app.windows().is_empty(),
            "best-effort failure must not block exit"
        );
        assert_eq!(
            other.read(app).persistence.critical_error_serial(),
            0,
            "best-effort writes must never enter the critical serial"
        );
    });
}

#[gpui::test]
fn exit_after_discarding_unsaved_changes_closes_without_reprompting(cx: &mut TestAppContext) {
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let project = refract_native::create_project(&projects, "Paper").unwrap();
    cx.update(initialize_app);
    let app_cx = cx.clone();
    let mut library = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let app = cx.new(|cx| Library::new(projects.clone(), window, cx));
        library = Some(app.clone());
        Root::new(app, window, cx)
    });
    let library = library.unwrap();
    cx.update(|window, app| library.update(app, |view, cx| view.open_project(project, window, cx)));
    cx.run_until_parked();
    // Mark the open editor unsaved without triggering an autosave.
    cx.update(|_, app| {
        library.update(app, |view, _cx| {
            let selection = view.selection.as_mut().expect("open project");
            let document = selection.tabs[0]
                .editor
                .as_mut()
                .expect("editor tab")
                .as_mut()
                .expect("loaded editor");
            document.saved = "stale".into();
        });
    });
    cx.update(|window, app| {
        library.update(app, |view, cx| {
            view.request_navigation(Navigation::CloseWindow, window, cx);
        });
    });
    cx.run_until_parked();
    app_cx.update(|app| {
        assert_eq!(app.windows().len(), 1, "window waits at the discard prompt");
        assert!(library.read(app).discard_prompt.is_some());
    });

    // Confirming the discard must close the window, not loop back into
    // the prompt after the exit drain re-checks unsaved changes. (Click
    // manually rather than `prompt_view::answer`, whose post-click
    // window update cannot run once the window is gone.)
    cx.refresh().unwrap();
    let confirm = cx
        .debug_bounds("prompt-confirm")
        .expect("discard prompt action is visible");
    cx.simulate_click(confirm.center(), Modifiers::none());
    cx.run_until_parked();
    app_cx.update(|app| {
        assert!(
            app.windows().is_empty(),
            "confirmed discard must exit without re-prompting"
        );
    });
}

#[gpui::test]
fn failed_window_state_write_does_not_block_exit(cx: &mut TestAppContext) {
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    // Squat a directory on the window-maximized file so saving the
    // window state fails (the test window is not maximized, so exit
    // tries to remove the path and gets an error instead).
    let maximized_path = Profile::new(profile.path()).window_maximized_file();
    fs::create_dir_all(profile.path()).unwrap();
    fs::create_dir(&maximized_path).unwrap();
    cx.update(initialize_app);
    let app_cx = cx.clone();
    let mut library = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let app = cx.new(|cx| Library::new(projects, window, cx));
        library = Some(app.clone());
        Root::new(app, window, cx)
    });
    let library = library.unwrap();
    cx.run_until_parked();
    cx.update(|window, app| {
        library.update(app, |view, cx| {
            view.request_navigation(Navigation::CloseWindow, window, cx);
        });
    });
    cx.run_until_parked();
    app_cx.update(|app| {
        assert!(
            app.windows().is_empty(),
            "best-effort window-state failure must not block closing"
        );
    });
}

#[gpui::test]
fn every_write_task_participates_in_the_write_lane_gate(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    cx.update(initialize_app);
    let mut library = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| Library::new(projects, window, cx));
        library = Some(view.clone());
        Root::new(view, window, cx)
    });
    let library = library.unwrap();
    cx.run_until_parked();
    cx.update(|window, app| {
        library.update(app, |library, cx| {
            let pending = |cx: &mut Context<Library>, window: &mut Window| {
                cx.spawn_in(window, async |_, _| {
                    std::future::pending::<()>().await;
                })
            };
            let lanes = [
                WriteLane::ENTRY_READY,
                WriteLane::ENTRY_IDLE,
                WriteLane::PROJECT_READY,
                WriteLane::PROJECT_IDLE,
                WriteLane::SAVE_SNAPSHOT,
                WriteLane::NAVIGATION,
                WriteLane::NAVIGATION_QUEUE,
            ];
            for lane in lanes {
                assert!(!library.busy(lane), "idle library must not be busy");
            }

            library.save_task = Some(pending(cx, window));
            for lane in lanes {
                assert!(library.busy(lane), "save_task must gate {lane:?}");
            }
            library.save_task = None;

            library.snapshot_task = Some(pending(cx, window));
            assert!(library.busy(WriteLane::ENTRY_READY));
            assert!(library.busy(WriteLane::SAVE_SNAPSHOT));
            assert!(library.busy(WriteLane::NAVIGATION));
            assert!(!library.busy(WriteLane::NAVIGATION_QUEUE));
            library.snapshot_task = None;

            library.restore_task = Some(pending(cx, window));
            assert!(library.busy(WriteLane::ENTRY_READY));
            assert!(library.busy(WriteLane::SAVE_SNAPSHOT));
            assert!(library.busy(WriteLane::NAVIGATION_QUEUE));
            library.restore_task = None;

            library.comment_write_task = Some(pending(cx, window));
            assert!(library.busy(WriteLane::ENTRY_READY));
            assert!(library.busy(WriteLane::SAVE_SNAPSHOT));
            library.comment_write_task = None;

            library.entry_write_task = Some(pending(cx, window));
            assert!(library.busy(WriteLane::ENTRY_READY));
            assert!(library.busy(WriteLane::SAVE_SNAPSHOT));
            library.entry_write_task = None;

            library.project_rename_task = Some(pending(cx, window));
            assert!(library.busy(WriteLane::ENTRY_READY));
            assert!(library.busy(WriteLane::NAVIGATION));
            assert!(!library.busy(WriteLane::SAVE_SNAPSHOT));
            library.project_rename_task = None;

            library.discard_prompt = Some(pending(cx, window));
            assert!(library.busy(WriteLane::ENTRY_READY));
            assert!(!library.busy(WriteLane::SAVE_SNAPSHOT));
            assert!(!library.busy(WriteLane::NAVIGATION));
            library.discard_prompt = None;

            library.entry_delete_prompt = Some(pending(cx, window));
            assert!(library.busy(WriteLane::ENTRY_IDLE));
            assert!(library.busy(WriteLane::PROJECT_IDLE));
            assert!(!library.busy(WriteLane::ENTRY_READY));
            library.entry_delete_prompt = None;

            // The build task gates every project lane and the save/snapshot
            // executors, but not the entry-ready lane.
            library.open_project(
                refract_native::create_project(&library.projects_dir, "Held build").unwrap(),
                window,
                cx,
            );
            // Opening the project starts a snapshot; park it so only the
            // held build gates the lanes below.
            library.snapshot_task = None;
            library.snapshot_timer = None;
            library.snapshot_needed = false;
            library.hold_test_build(cx);
            assert!(library.busy(WriteLane::PROJECT_READY));
            assert!(library.busy(WriteLane::PROJECT_IDLE));
            assert!(library.busy(WriteLane::SAVE_SNAPSHOT));
            assert!(library.busy(WriteLane::NAVIGATION));
            assert!(!library.busy(WriteLane::ENTRY_READY));
            library.build_task = None;
            library.return_to_projects(window, cx);

            // The sync task gates entry/project readiness and navigation,
            // but not the save/snapshot executors.
            library.hold_test_sync(cx);
            assert!(library.busy(WriteLane::ENTRY_READY));
            assert!(library.busy(WriteLane::PROJECT_READY));
            assert!(library.busy(WriteLane::NAVIGATION));
            assert!(!library.busy(WriteLane::SAVE_SNAPSHOT));
            library.sync_task = None;

            library.save_queue.push_back(SourceSave {
                file: ProjectFilePath::new("main.tex").unwrap(),
                explicit: false,
            });
            assert!(library.busy(WriteLane::ENTRY_READY));
            assert!(library.busy(WriteLane::NAVIGATION_QUEUE));
            assert!(!library.busy(WriteLane::SAVE_SNAPSHOT));
            library.save_queue.clear();

            for lane in lanes {
                assert!(!library.busy(lane), "cleared library must not be busy");
            }
        });
    });
}

fn click(cx: &mut VisualTestContext, selector: &'static str) {
    cx.refresh().unwrap();
    let bounds = cx.debug_bounds(selector).expect(selector);
    cx.simulate_click(bounds.center(), Modifiers::none());
    cx.run_until_parked();
}

#[gpui::test]
fn project_dates_align_with_the_created_header_in_list_view(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let top_level = "b3b9ffb5-13c0-4d22-b427-545203476841";
    let nested = "b3b9ffb5-13c0-4d22-b427-545203476842";
    for (id, name) in [(top_level, "Top level"), (nested, "Nested")] {
        let project = projects.join(id);
        fs::create_dir_all(&project).unwrap();
        fs::write(
            project.join(".refract.json"),
            serde_json::json!({"id": id, "name": name, "created": "2026-01-01T00:00:00Z"})
                .to_string(),
        )
        .unwrap();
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
    cx.simulate_resize(size(px(1440.), px(900.)));
    cx.update(|_, app| {
        library.update(app, |view, cx| {
            view.catalog
                .folders
                .names
                .insert("papers".into(), "Papers".into());
            view.catalog
                .folders
                .members
                .insert(nested.into(), "papers".into());
            view.catalog.expanded_folders.insert("papers".into());
            cx.notify();
        });
    });
    cx.refresh().unwrap();

    let header = cx.debug_bounds("project-created-header").unwrap();
    let date_selectors = [
        "project-created-b3b9ffb5-13c0-4d22-b427-545203476841",
        "project-created-b3b9ffb5-13c0-4d22-b427-545203476842",
    ];
    for selector in date_selectors {
        let date = cx.debug_bounds(selector).unwrap();
        assert_eq!(header.origin.x, date.origin.x, "{selector}");
    }

    cx.simulate_resize(size(px(800.), px(900.)));
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("project-created-header").is_none());
    for selector in date_selectors {
        assert!(cx.debug_bounds(selector).is_none(), "{selector}");
    }
}

#[gpui::test]
fn library_exposes_search_and_project_actions_to_accesskit(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    cx.update(initialize_app);
    let (_, cx) = cx.add_window_view(|window, cx| {
        let app = cx.new(|cx| Library::new(projects, window, cx));
        Root::new(app, window, cx)
    });
    cx.run_until_parked();
    cx.refresh().unwrap();
    cx.update(|window, _| {
        let nodes = gpui::base::test_support::snapshots(window);
        let node = |label| {
            nodes
                .iter()
                .find(|node| node.label() == Some(label))
                .unwrap_or_else(|| panic!("missing {label} in the control snapshots: {nodes:?}"))
        };
        assert_eq!(node("Search projects").role(), Some(gpui::Role::TextInput));
        assert_eq!(node("New project").role(), Some(gpui::Role::Button));
        assert_eq!(node("Import ZIP").role(), Some(gpui::Role::Button));

        let settings = node("Settings").bounds();
        let import = node("Import ZIP").bounds();
        let trash = node("Deleted projects").bounds();
        let folder = node("New folder").bounds();
        assert_eq!(import.size, settings.size);
        assert_eq!(import.center().y, settings.center().y);
        assert_eq!(import.center().y, folder.center().y);
        assert_eq!(import.center().y, trash.center().y);
        assert!(node("New project").bounds().bottom() < trash.top());
    });
}

#[gpui::test]
fn closing_waits_for_project_writes(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let marker = profile.path().join("write-completed");
    let saved = marker.clone();
    let (finish, wait) = async_channel::bounded::<()>(1);

    let instance = instance::Instance::claim(profile.path()).unwrap().unwrap();
    cx.update(|app| {
        initialize_app(app);
        quit_when_last_window_closes(app, instance);
    });
    let mut library = None;
    let (_, view) = cx.add_window_view(|window, cx| {
        let app = cx.new(|cx| Library::new(projects, window, cx));
        library = Some(app.clone());
        Root::new(app, window, cx)
    });
    let library = library.unwrap();
    view.update(|window, app| {
        library.update(app, |library, cx| {
            library.entry_write_task = Some(cx.spawn_in(window, async move |library, cx| {
                wait.recv().await.unwrap();
                fs::write(saved, "Saved").unwrap();
                library
                    .update_in(cx, |library, window, cx| {
                        library.entry_write_task = None;
                        library.resume_navigation(window, cx);
                    })
                    .unwrap();
            }));
            library.request_navigation(Navigation::CloseWindow, window, cx);
            library.request_navigation(Navigation::Projects, window, cx);
            assert!(library.preparing_exit());
        });
    });
    cx.run_until_parked();
    assert!(!marker.exists());
    cx.update(|app| assert_eq!(app.windows().len(), 1));

    finish.try_send(()).unwrap();
    cx.run_until_parked();
    assert_eq!(fs::read_to_string(marker).unwrap(), "Saved");
    assert!(instance::Instance::claim(profile.path()).unwrap().is_some());
    cx.update(|app| assert!(app.windows().is_empty()));
}

#[gpui::test]
fn source_can_be_selected_and_copied_during_a_project_write(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let project = refract_native::create_project(&projects, "Paper").unwrap();
    let source = "Sample source";
    let file = projects.join(&project.id).join("main.tex");
    fs::write(&file, source).unwrap();

    cx.update(initialize_app);
    let mut library = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| Library::new(projects, window, cx));
        library = Some(view.clone());
        Root::new(view, window, cx)
    });
    let library = library.unwrap();
    cx.update(|window, app| library.update(app, |view, cx| view.open_project(project, window, cx)));
    cx.run_until_parked();
    cx.update(|window, app| {
        library.update(app, |view, cx| {
            view.entry_write_task = Some(cx.spawn_in(window, async |_, _| {
                std::future::pending::<()>().await;
            }));
            view.active_editor().unwrap().update(cx, |editor, cx| {
                editor.set_cursor_position(gpui_component::input::Position::new(0, 6), window, cx);
            });
            cx.notify();
        });
    });
    cx.refresh().unwrap();

    cx.simulate_keystrokes(&["shift-left"; 6].join(" "));
    cx.simulate_input("This would overwrite the selection");
    cx.simulate_keystrokes(if cfg!(target_os = "macos") {
        "cmd-c"
    } else {
        "ctrl-c"
    });
    cx.update(|_, app| {
        let editor = library.read(app).active_editor().unwrap();
        assert_eq!(editor.read(app).value().as_ref(), source);
        assert_eq!(
            app.read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some("Sample")
        );
    });
    assert_eq!(fs::read_to_string(file).unwrap(), source);
}

#[gpui::test]
fn first_file_tab_starts_at_the_source_pane_left_edge(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let project = refract_native::create_project(&projects, "File tabs").unwrap();

    cx.update(initialize_app);
    let mut library = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| Library::new(projects, window, cx));
        library = Some(view.clone());
        Root::new(view, window, cx)
    });
    cx.update(|window, app| {
        library
            .unwrap()
            .update(app, |view, cx| view.open_project(project, window, cx));
    });
    cx.run_until_parked();
    cx.refresh().unwrap();

    let pane = cx.debug_bounds("source-pane").unwrap();
    let first_tab = cx.debug_bounds("tab/main.tex").unwrap();
    assert_eq!(first_tab.origin.x, pane.origin.x);
}

#[gpui::test]
fn reopening_source_restores_selection_and_viewport_without_reusing_old_text(
    cx: &mut TestAppContext,
) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    use gpui::{EntityInputHandler, MouseMoveEvent, ScrollDelta, ScrollEvent, point};
    use gpui_component::input::RopeExt;

    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let project = refract_native::create_project(&projects, "Source views").unwrap();
    let file = projects.join(&project.id).join("main.tex");
    let source = (0..160)
        .map(|line| format!("Line {line:03}: Source view fixture.\n"))
        .collect::<String>();
    fs::write(&file, &source).unwrap();

    cx.update(initialize_app);
    let mut library = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| Library::new(projects, window, cx));
        library = Some(view.clone());
        Root::new(view, window, cx)
    });
    let library = library.unwrap();
    let open_project = |cx: &mut VisualTestContext| {
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.open_project(project.clone(), window, cx)
            });
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
    };
    let read_view = |cx: &mut VisualTestContext| {
        cx.update(|window, app| {
            let editor = library.read(app).active_editor().unwrap();
            editor.update(app, |input, cx| {
                let selection = input.selected_text_range(false, window, cx).unwrap();
                let top = input.scroll_offset().y;
                // GPUI's platform selection reports a normalized range. The caret
                // identifies the moving end of the selection in this ASCII fixture.
                (selection.range, input.cursor(), top)
            })
        })
    };
    open_project(cx);
    cx.update(|window, app| {
        library
            .read(app)
            .active_editor()
            .unwrap()
            .update(app, |input, cx| {
                let position = input.text().offset_to_position(8);
                input.set_cursor_position(position, window, cx);
            });
    });
    cx.simulate_keystrokes("shift-left shift-left");
    cx.refresh().unwrap();
    let initial_view = read_view(cx);
    let editor_bounds = cx.debug_bounds("document-editor").unwrap();
    let pointer = editor_bounds.center();
    cx.simulate_event(MouseMoveEvent {
        position: pointer,
        ..MouseMoveEvent::default()
    });
    cx.simulate_event(ScrollEvent {
        position: pointer,
        delta: ScrollDelta::Pixels(point(px(0.), px(-460.))),
        ..ScrollEvent::default()
    });
    cx.refresh().unwrap();
    let first_view = read_view(cx);
    assert_eq!(first_view.0, 6..8);
    assert_eq!(first_view.1, first_view.0.start);
    assert!(
        first_view.2 < initial_view.2 - px(250.),
        "Expected the wheel to move the viewport, before {initial_view:?}, after {first_view:?}"
    );

    cx.update(|window, app| {
        library.update(app, |view, cx| {
            view.request_navigation(
                Navigation::CloseFile(ProjectFilePath::new("main.tex").unwrap()),
                window,
                cx,
            );
            view.open_file(ProjectFilePath::new("main.tex").unwrap(), window, cx);
        });
    });
    cx.run_until_parked();
    cx.refresh().unwrap();
    assert_eq!(read_view(cx), first_view);

    let go_home = |cx: &mut VisualTestContext| {
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.request_navigation(Navigation::Projects, window, cx)
            });
        });
        cx.run_until_parked();
    };
    go_home(cx);
    open_project(cx);
    assert_eq!(read_view(cx), first_view);

    go_home(cx);
    fs::write(&file, "Changed outside Refract.\n").unwrap();
    open_project(cx);
    cx.update(|_, app| {
        let editor = library.read(app).active_editor().unwrap();
        assert_eq!(
            editor.read(app).value().as_ref(),
            "Changed outside Refract.\n"
        );
    });
}

#[gpui::test]
fn confirms_version_restores_and_reloads_the_editor(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let projects = tempfile::tempdir().unwrap();
    let id = "b3b9ffb5-13c0-4d22-b427-54520347684a";
    let folder = projects.path().join(id);
    fs::create_dir(&folder).unwrap();
    fs::write(
        folder.join(".refract.json"),
        serde_json::json!({"id": id, "name": "Paper"}).to_string(),
    )
    .unwrap();
    let source = folder.join("main.tex");
    fs::write(&source, "Original\n").unwrap();
    let project = list_projects(projects.path()).unwrap().pop().unwrap();
    let version = refract_native::versions::snapshot_project(projects.path(), &project).unwrap();
    fs::write(&source, "Current\n").unwrap();
    let notes = folder.join("notes.tex");
    fs::write(&notes, "Later notes").unwrap();

    cx.update(initialize_app);
    let mut library = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| Library::new(projects.path().to_path_buf(), window, cx));
        library = Some(view.clone());
        Root::new(view, window, cx)
    });
    let library = library.unwrap();
    cx.update(|window, app| {
        library.update(app, |library, cx| {
            library.open_project(project, window, cx);
            library.select_workspace_tool(WorkspaceTool::Versions, window, cx);
        })
    });
    cx.run_until_parked();
    cx.refresh().unwrap();
    assert_eq!(
        cx.debug_bounds("compare-version-1").unwrap().size.height,
        px(34.)
    );
    let request = |window: &mut Window, app: &mut App| {
        library.update(app, |library, cx| {
            library.request_version_restore(&version.id, RestoreKind::File, window, cx)
        });
    };
    cx.update(request);
    prompt_view::answer(cx, false);
    cx.run_until_parked();
    assert_eq!(fs::read_to_string(&source).unwrap(), "Current\n");

    cx.update(request);
    prompt_view::answer(cx, true);
    cx.run_until_parked();
    assert_eq!(fs::read_to_string(&source).unwrap(), "Original\n");
    cx.update(|_, app| {
        let selection = library.read(app).selection.as_ref().unwrap();
        let document = selection.tabs[0].editor.as_ref().unwrap().as_ref().unwrap();
        assert_eq!(document.state.read(app).value().as_ref(), "Original\n");
        assert_eq!(&*document.saved, "Original\n");
        assert_eq!(
            selection.versions.as_ref().unwrap().as_ref().unwrap().len(),
            3
        );
        assert!(selection.restore_error.is_none());
    });
    cx.update(|window, app| {
        library.update(app, |library, cx| {
            library.open_file(ProjectFilePath::new("notes.tex").unwrap(), window, cx)
        });
    });
    cx.run_until_parked();
    cx.update(|window, app| {
        library.update(app, |library, cx| {
            library.request_version_restore(&version.id, RestoreKind::Project, window, cx)
        });
    });
    prompt_view::answer(cx, true);
    cx.run_until_parked();
    assert!(!notes.exists());
    cx.update(|_, app| {
        let selection = library.read(app).selection.as_ref().unwrap();
        assert_eq!(selection.file.as_deref(), Some("main.tex"));
        assert_eq!(selection.tabs.len(), 1);
        let document = selection.tabs[0].editor.as_ref().unwrap().as_ref().unwrap();
        assert_eq!(document.state.read(app).value().as_ref(), "Original\n");
        assert!(selection.restore_error.is_none());
    });
}

#[gpui::test]
fn autosaves_edit_bursts_and_keeps_conflicting_drafts_until_confirmed(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let id = "b3b9ffb5-13c0-4d22-b427-54520347684a";
    let project = projects.join(id);
    fs::create_dir_all(&project).unwrap();
    fs::write(
        project.join(".refract.json"),
        serde_json::json!({"id": id, "name": "A paper", "created": "2026-01-01T00:00:00Z"})
            .to_string(),
    )
    .unwrap();
    fs::write(project.join("main.tex"), "A line of LaTeX\n").unwrap();
    fs::create_dir(project.join("sections")).unwrap();
    fs::write(project.join("sections/abstract.tex"), "An abstract\n").unwrap();
    fs::write(
            project.join(".refract-comments.json"),
            serde_json::json!([{
                "id": "fixture-comment",
                "file": "sections/abstract.tex",
                "quote": "abstract",
                "text": "Check this statement",
                "resolved": true,
            "replies": [{"text": "Checked"}],
            "anchor": {"start": 3, "end": 11, "prefix": "An ", "suffix": "\n", "sourceHash": "", "status": "attached"}
            }])
            .to_string(),
        )
        .unwrap();

    cx.update(initialize_app);
    let mut library = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| Library::new(projects, window, cx));
        library = Some(view.clone());
        Root::new(view, window, cx)
    });
    let library = library.unwrap();
    cx.refresh().unwrap();
    click(cx, "project-search");
    cx.simulate_input("Missing project");
    click(cx, "clear-project-search");
    cx.update(|_, app| assert!(library.read(app).project_query.read(app).value().is_empty()));
    cx.simulate_input("PAPER");
    cx.refresh().unwrap();
    let list_bounds = cx.debug_bounds("List").unwrap();
    let grid_bounds = cx.debug_bounds("Grid").unwrap();
    assert_eq!(
        cx.debug_bounds("project-view-highlight").unwrap(),
        list_bounds
    );
    click(cx, "Grid");
    cx.update(|_, app| {
        assert!(library.read(app).catalog.is_grid());
        assert_eq!(
            library.read(app).project_list_fade.current_opacity(app),
            Some(0.72)
        );
    });
    cx.executor()
        .advance_clock(workspace_motion::LAYOUT_DURATION / 2);
    cx.update(|window, app| window.simulate_next_frame(app));
    let before = cx.update(|_, app| library.read(app).project_list_fade.current_opacity(app));
    cx.refresh().unwrap();
    let highlight = cx.debug_bounds("project-view-highlight").unwrap();
    assert!(list_bounds.origin.x < highlight.origin.x);
    assert!(highlight.origin.x < grid_bounds.origin.x);
    click(cx, "List");
    cx.refresh().unwrap();
    assert_eq!(
        cx.debug_bounds("project-view-highlight").unwrap(),
        highlight
    );
    cx.update(|_, app| {
        assert!(!library.read(app).catalog.is_grid());
        assert_eq!(
            library.read(app).project_list_fade.current_opacity(app),
            before
        );
    });
    cx.executor()
        .advance_clock(workspace_motion::LAYOUT_DURATION / 2);
    cx.update(|window, app| window.simulate_next_frame(app));
    let reversing = cx.debug_bounds("project-view-highlight").unwrap();
    assert!(list_bounds.origin.x < reversing.origin.x);
    assert!(reversing.origin.x < highlight.origin.x);
    cx.executor()
        .advance_clock(workspace_motion::LAYOUT_DURATION / 2);
    cx.update(|window, app| window.simulate_next_frame(app));
    assert_eq!(
        cx.debug_bounds("project-view-highlight").unwrap(),
        list_bounds
    );

    click(cx, "Grid");
    cx.update(|_, app| app.set_reduce_motion(true));
    cx.refresh().unwrap();
    assert_eq!(
        cx.debug_bounds("project-view-highlight").unwrap(),
        grid_bounds
    );
    cx.update(|_, app| app.set_reduce_motion(false));
    cx.refresh().unwrap();
    assert_eq!(
        cx.debug_bounds("project-view-highlight").unwrap(),
        grid_bounds
    );

    cx.update(|_, app| app.set_reduce_motion(true));
    click(cx, "List");
    click(cx, "Grid");
    cx.update(|_, app| {
        assert!(library.read(app).catalog.is_grid());
        assert!(
            library
                .read(app)
                .project_list_fade
                .current_opacity(app)
                .is_none()
        );
        app.set_reduce_motion(false);
    });
    cx.refresh().unwrap();
    assert_eq!(
        cx.debug_bounds("project-view-highlight").unwrap(),
        grid_bounds
    );
    cx.update(|window, app| {
        let focus = library.read(app).project_focus[id].open.clone();
        window.focus(&focus, app);
    });
    cx.simulate_keystrokes("enter");
    cx.update(|_, app| {
        let selection = library.read(app).selection.as_ref().expect("open project");
        assert_eq!(selection.project.id, id);
        let editor = selection.tabs[0].editor.as_ref().unwrap().as_ref().unwrap();
        assert_eq!(editor.state.read(app).value().as_ref(), "A line of LaTeX\n");
    });
    click(cx, "tree/sections");
    cx.update(|_, app| {
        let selection = library.read(app).selection.as_ref().unwrap();
        assert!(!selection.expanded_folders.contains("sections"));
    });
    cx.simulate_keystrokes("space");
    cx.update(|_, app| {
        let selection = library.read(app).selection.as_ref().unwrap();
        assert!(selection.expanded_folders.contains("sections"));
    });
    // Draw the expanded tree before tabbing into it: tab stops
    // come from the last drawn frame, and the harness does not
    // draw between the space dispatch above and this tab. The
    // update flushes pending foreground work, then draws it.
    cx.update(|window, app| {
        let _ = window.draw(app);
    });
    cx.simulate_keystrokes("tab enter");
    cx.update(|window, app| {
        let selection = library.read(app).selection.as_ref().unwrap();
        assert_eq!(selection.file.as_deref(), Some("sections/abstract.tex"));
        assert_eq!(selection.tabs.len(), 2);
        let editor = selection.tabs[1]
            .editor
            .as_ref()
            .unwrap()
            .as_ref()
            .unwrap()
            .state
            .clone();
        assert_eq!(editor.read(app).value().as_ref(), "An abstract\n");
        editor.update(app, |editor, cx| {
            editor.set_cursor_position(gpui_component::input::Position::new(0, 11), window, cx);
        });
    });
    cx.update(|window, app| {
        window.dispatch_keystroke(gpui::Keystroke::parse("enter").unwrap(), app);
    });
    cx.update(|window, app| {
        // Autosave is debounced: the edit queues behind the timer instead
        // of starting a write immediately.
        assert!(library.read(app).save_task.is_none());
        assert!(library.read(app).save_debounce_timer.is_some());
        window.dispatch_keystroke(gpui::Keystroke::parse("A").unwrap(), app);
    });
    cx.update(|_, app| assert_eq!(library.read(app).save_queue.len(), 1));
    cx.simulate_input(" draft");
    assert_eq!(
        fs::read_to_string(project.join("sections/abstract.tex")).unwrap(),
        "An abstract\n"
    );
    cx.executor().advance_clock(Duration::from_millis(500));
    cx.run_until_parked();
    assert_eq!(
        fs::read_to_string(project.join("sections/abstract.tex")).unwrap(),
        "An abstract\nA draft\n"
    );
    cx.update(|window, app| {
        library.update(app, |library, cx| {
            assert!(library.toasts.is_empty());
            library.save_active_file(window, cx);
            assert_eq!(library.toasts[0].message, "File saved");
        });
    });
    cx.executor().advance_clock(Duration::from_secs(3));
    cx.run_until_parked();
    cx.update(|_, app| {
        assert!(library.read(app).toasts.is_empty());
        let selection = library.read(app).selection.as_ref().unwrap();
        let versions = selection.versions.as_ref().unwrap().as_ref().unwrap();
        assert_eq!(versions.len(), 2);
        assert_eq!(versions[0].sequence, 2);
    });
    cx.update(|window, app| {
        let selection = library.read(app).selection.as_ref().unwrap();
        let focus = selection.tabs[0].open_focus.clone();
        window.focus(&focus, app);
    });
    cx.simulate_keystrokes("enter");
    cx.update(|_, app| {
        let selection = library.read(app).selection.as_ref().unwrap();
        assert_eq!(selection.file.as_deref(), Some("main.tex"));
        assert_eq!(selection.tabs.len(), 2);
    });
    cx.simulate_keystrokes("tab enter");
    cx.update(|window, app| {
        let selection = library.read(app).selection.as_ref().unwrap();
        assert_eq!(selection.file.as_deref(), Some("sections/abstract.tex"));
        assert_eq!(selection.tabs.len(), 1);
        assert!(selection.tabs[0].open_focus.is_focused(window));
        let editor = selection.tabs[0].editor.as_ref().unwrap().as_ref().unwrap();
        assert_eq!(
            editor.state.read(app).value().as_ref(),
            "An abstract\nA draft\n"
        );
    });
    cx.simulate_keystrokes("tab enter");
    cx.update(|window, app| {
        let library = library.read(app);
        let selection = library.selection.as_ref().unwrap();
        assert!(selection.file.is_none());
        assert!(selection.tabs.is_empty());
        assert!(library.home_focus.is_focused(window));
    });
    click(cx, "project-tools");
    cx.update(|_, app| {
        let selection = library.read(app).selection.as_ref().unwrap();
        assert_eq!(selection.tool, Some(WorkspaceTool::Logs));
    });
    click(cx, "tool-versions");
    cx.update(|_, app| {
        let selection = library.read(app).selection.as_ref().unwrap();
        assert_eq!(selection.tool, Some(WorkspaceTool::Versions));
    });
    click(cx, "compare-version-1");
    cx.update(|_, app| {
        let selection = library.read(app).selection.as_ref().unwrap();
        let comparison = selection.comparisons.values().next().unwrap();
        let changes = comparison.changes.as_ref().unwrap().as_ref().unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].name, "sections/abstract.tex");
    });
    click(cx, "compared-file-1-0");
    cx.update(|_, app| {
        let selection = library.read(app).selection.as_ref().unwrap();
        let comparison = selection.comparisons.values().next().unwrap();
        let file = &comparison.files[&0];
        let lines = file.lines.as_ref().unwrap().as_ref().unwrap();
        let current = &lines.current.as_ref().unwrap().content;
        assert_eq!(current.lines[current.changed_indices[0]].text, "A draft");
    });
    click(cx, "tool-comments");
    cx.update(|_, app| {
        let selection = library.read(app).selection.as_ref().unwrap();
        assert_eq!(selection.tool, Some(WorkspaceTool::Comments));
        let comments = selection.comments.as_ref().unwrap().as_ref().unwrap();
        assert_eq!(comments[0].replies[0].text, "Checked");
        assert!(comments[0].resolved);
    });
    click(cx, "comment-reference-fixture-comment");
    cx.update(|_, app| {
        let library = library.read(app);
        let selection = library.selection.as_ref().unwrap();
        assert_eq!(selection.file.as_deref(), Some("sections/abstract.tex"));
        let editor = selection.tabs[0].editor.as_ref().unwrap().as_ref().unwrap();
        assert_eq!(
            editor.state.read(app).cursor_position(),
            gpui_component::input::Position::new(0, 3)
        );
        assert!(selection.comment_status.is_none());
    });
    fs::write(project.join("sections/abstract.tex"), "An external edit\n").unwrap();
    cx.simulate_input("x");
    cx.executor().advance_clock(Duration::from_millis(500));
    cx.run_until_parked();
    cx.update(|window, app| {
        let library = library.read(app);
        let selection = library.selection.as_ref().unwrap();
        let editor = selection.tabs[0].editor.as_ref().unwrap().as_ref().unwrap();
        assert!(
            editor
                .save_error
                .as_ref()
                .unwrap()
                .contains("changed on disk")
        );
        assert!(
            editor
                .state
                .read(app)
                .value()
                .as_ref()
                .contains("xabstract")
        );
        let focus = library.home_focus.clone();
        window.focus(&focus, app);
    });
    cx.simulate_keystrokes("enter");
    prompt_view::answer(cx, false);
    cx.run_until_parked();
    cx.update(|_, app| assert!(library.read(app).selection.is_some()));
    cx.simulate_keystrokes("enter");
    cx.refresh().unwrap();
    cx.update(|window, app| assert!(window.has_active_dialog(app)));
    cx.simulate_keystrokes("tab space");
    cx.update(|window, app| assert!(!window.has_active_dialog(app)));
    cx.run_until_parked();
    cx.update(|window, app| {
        let library = library.read(app);
        assert!(library.selection.is_none());
        assert!(library.catalog.is_grid());
        assert!(library.project_focus[id].open.is_focused(window));
    });
    assert_eq!(
        fs::read_to_string(project.join("sections/abstract.tex")).unwrap(),
        "An external edit\n"
    );
}

#[cfg(all(test, feature = "ui-tests"))]
fn debounce_fixture_compile(
    projects: &std::path::Path,
    project: &Project,
    _cancel: &std::sync::atomic::AtomicBool,
    _force: bool,
) -> io::Result<refract_native::tex::BuildResult> {
    let root = projects.join(&project.id);
    let source = fs::read_to_string(root.join("main.tex"))?;
    let pdf = root.join(".refract-build/main.pdf");
    fs::create_dir_all(pdf.parent().unwrap())?;
    fs::write(&pdf, format!("%PDF-fixture\n{source}"))?;
    Ok(refract_native::tex::BuildResult {
        cached: false,
        arguments: Vec::new(),
        exit_code: Some(0),
        log: "Fixture build output".into(),
        pdf: Some(pdf),
        cancelled: false,
    })
}

#[gpui::test]
fn debounced_autosave_coalesces_bursts_and_flushes_on_save_compile_and_close(
    cx: &mut TestAppContext,
) {
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let id = "b3b9ffb5-13c0-4d22-b427-54520347684a";
    let project_dir = projects.join(id);
    fs::create_dir_all(&project_dir).unwrap();
    fs::write(
        project_dir.join(".refract.json"),
        serde_json::json!({"id": id, "name": "Paper"}).to_string(),
    )
    .unwrap();
    let source_path = project_dir.join("main.tex");
    fs::write(&source_path, "Original\n").unwrap();
    let project = list_projects(&projects).unwrap().pop().unwrap();

    cx.update(initialize_app);
    let mut library = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| Library::new(projects.clone(), window, cx));
        library = Some(view.clone());
        Root::new(view, window, cx)
    });
    let library = library.unwrap();
    cx.update(|window, app| {
        library.update(app, |view, cx| {
            view.test_compiler = Some(debounce_fixture_compile);
            view.open_project(project, window, cx);
        });
    });
    cx.run_until_parked();
    cx.refresh().unwrap();
    cx.update(|window, app| {
        let editor = library.read(app).active_editor().unwrap();
        editor.update(app, |editor, cx| {
            editor.set_cursor_position(gpui_component::input::Position::new(0, 8), window, cx);
            editor.focus(window, cx);
        });
    });
    let disk = || fs::read_to_string(&source_path).unwrap();

    // Rapid edits reset the debounce timer: no write at A+500ms, one
    // coalesced write carries both edits at B+500ms.
    cx.simulate_input("A");
    cx.update(|_, app| {
        let library = library.read(app);
        assert!(library.save_task.is_none());
        assert!(library.save_debounce_timer.is_some());
        assert_eq!(library.save_queue.len(), 1);
    });
    assert_eq!(disk(), "Original\n");
    cx.executor().advance_clock(Duration::from_millis(300));
    cx.run_until_parked();
    cx.simulate_input("B");
    assert_eq!(disk(), "Original\n");
    cx.executor().advance_clock(Duration::from_millis(300));
    cx.run_until_parked();
    assert_eq!(disk(), "Original\n");
    cx.executor().advance_clock(Duration::from_millis(200));
    cx.run_until_parked();
    assert_eq!(disk(), "OriginalAB\n");
    cx.update(|_, app| {
        let library = library.read(app);
        assert!(library.save_debounce_timer.is_none());
        assert!(library.save_queue.is_empty());
        let document = library.selection.as_ref().unwrap().tabs[0]
            .editor
            .as_ref()
            .unwrap()
            .as_ref()
            .unwrap();
        assert!(!document.dirty);
        assert_eq!(&*document.saved, "OriginalAB\n");
    });

    // Explicit save flushes the pending debounce immediately.
    cx.simulate_input("C");
    assert_eq!(disk(), "OriginalAB\n");
    cx.simulate_keystrokes(if cfg!(target_os = "macos") {
        "cmd-s"
    } else {
        "ctrl-s"
    });
    cx.run_until_parked();
    assert_eq!(disk(), "OriginalABC\n");
    cx.update(|_, app| {
        assert!(
            library
                .read(app)
                .toasts
                .iter()
                .any(|toast| toast.message == "File saved")
        );
    });

    // Compiling flushes first, so the build reads the latest text from disk.
    cx.simulate_input("D");
    assert_eq!(disk(), "OriginalABC\n");
    click(cx, "compile");
    cx.run_until_parked();
    assert_eq!(disk(), "OriginalABCD\n");
    cx.update(|_, app| {
        let selection = library.read(app).selection.as_ref().unwrap();
        let pdf = selection.build.pdf().expect("build should have run");
        assert!(fs::read_to_string(pdf).unwrap().contains("OriginalABCD\n"));
    });

    // Lane-completion callbacks must not bypass an armed debounce, and a
    // burst undone back to the saved text must still resume the queued
    // build when the timer drains the queue without starting a write.
    cx.update(|window, app| {
        let editor = library.read(app).active_editor().unwrap();
        editor.update(app, |editor, cx| editor.focus(window, cx));
    });
    cx.simulate_input("X");
    assert_eq!(disk(), "OriginalABCD\n");
    cx.update(|window, app| {
        library.update(app, |library, cx| {
            library.start_next_save(window, cx);
            assert!(library.save_task.is_none());
        });
        let editor = library.read(app).active_editor().unwrap();
        let cursor = crate::editor_find_view::selected_bytes(&editor, window, app).start;
        crate::editor_find_view::replace_editor_bytes(&editor, cursor - 1..cursor, "", window, app);
    });
    cx.executor().advance_clock(Duration::from_millis(500));
    cx.run_until_parked();
    assert_eq!(disk(), "OriginalABCD\n");
    cx.update(|_, app| {
        let library = library.read(app);
        assert!(library.save_queue.is_empty());
        assert!(library.save_debounce_timer.is_none());
        let selection = library.selection.as_ref().unwrap();
        assert!(!selection.build.queued);
        assert!(selection.build.pdf().is_some());
        let document = selection.tabs[0].editor.as_ref().unwrap().as_ref().unwrap();
        assert!(!document.dirty);
    });

    // Closing the tab flushes the pending debounce before the tab goes away.
    cx.update(|window, app| {
        let editor = library.read(app).active_editor().unwrap();
        editor.update(app, |editor, cx| editor.focus(window, cx));
    });
    cx.simulate_input("E");
    assert_eq!(disk(), "OriginalABCD\n");
    cx.update(|window, app| {
        library.update(app, |view, cx| {
            view.request_navigation(
                Navigation::CloseFile(ProjectFilePath::new("main.tex").unwrap()),
                window,
                cx,
            );
        });
    });
    cx.run_until_parked();
    assert_eq!(disk(), "OriginalABCDE\n");
    cx.update(|_, app| {
        let library = library.read(app);
        assert!(library.save_debounce_timer.is_none());
        let selection = library.selection.as_ref().unwrap();
        assert!(selection.tabs.is_empty());
        assert!(selection.file.is_none());
    });

    // Closing a tab whose debounced save drains without a write (edits
    // undone back to the saved text) must still resume the queued build.
    cx.update(|window, app| {
        library.update(app, |view, cx| {
            view.open_file(ProjectFilePath::new("main.tex").unwrap(), window, cx);
        });
    });
    cx.run_until_parked();
    cx.update(|window, app| {
        let editor = library.read(app).active_editor().unwrap();
        editor.update(app, |editor, cx| {
            editor.set_cursor_position(gpui_component::input::Position::new(0, 13), window, cx);
            editor.focus(window, cx);
        });
    });
    cx.simulate_input("Y");
    cx.update(|window, app| {
        let editor = library.read(app).active_editor().unwrap();
        let cursor = crate::editor_find_view::selected_bytes(&editor, window, app).start;
        crate::editor_find_view::replace_editor_bytes(&editor, cursor - 1..cursor, "", window, app);
        library.update(app, |view, cx| {
            assert!(view.selection.as_ref().unwrap().build.queued);
            view.request_navigation(
                Navigation::CloseFile(ProjectFilePath::new("main.tex").unwrap()),
                window,
                cx,
            );
        });
    });
    cx.run_until_parked();
    assert_eq!(disk(), "OriginalABCDE\n");
    cx.update(|_, app| {
        let library = library.read(app);
        assert!(library.save_debounce_timer.is_none());
        assert!(library.save_queue.is_empty());
        let selection = library.selection.as_ref().unwrap();
        assert!(selection.tabs.is_empty());
        assert!(!selection.build.queued);
        assert!(selection.build.pdf().is_some());
    });
}

#[cfg(all(test, feature = "ui-tests"))]
fn pane_fixture_pdf() -> Vec<u8> {
    let text = "BT /F1 12 Tf 30 390 Td (Retained text) Tj ET\n";
    let objects: [String; 6] = [
        "<< /Type /Catalog /Pages 2 0 R >>".into(),
        "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 450] /Resources << /Font << /F1 6 0 R >> >> /Contents 5 0 R >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 450] /Resources << /Font << /F1 6 0 R >> >> /Contents 5 0 R >>".into(),
        format!("<< /Length {} >>\nstream\n{text}endstream", text.len()),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
    ];
    crate::pdf_test_fixture::document(&objects)
}

#[cfg(all(test, feature = "ui-tests"))]
fn pane_fixture_compile(
    projects: &std::path::Path,
    project: &Project,
    _cancel: &std::sync::atomic::AtomicBool,
    _force: bool,
) -> io::Result<refract_native::tex::BuildResult> {
    let pdf = projects.join(&project.id).join(".refract-build/main.pdf");
    fs::create_dir_all(pdf.parent().unwrap())?;
    fs::write(&pdf, pane_fixture_pdf())?;
    Ok(refract_native::tex::BuildResult {
        cached: false,
        arguments: Vec::new(),
        exit_code: Some(0),
        log: "Fixture build output".into(),
        pdf: Some(pdf),
        cancelled: false,
    })
}

/// A pane-only notification must re-render that pane and skip its cached
/// siblings (the PDF preview and conversation pane). The outline is
/// content-sized and stays uncached, so it may re-render on sibling
/// notifications; the expensive subtrees must not.
#[gpui::test]
fn pane_notifications_skip_sibling_renders(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let project = refract_native::create_project(&projects, "Paper").unwrap();
    cx.update(|app| {
        initialize_app(app);
        app.set_reduce_motion(true);
    });
    let mut library = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| Library::new(projects, window, cx));
        library = Some(view.clone());
        Root::new(view, window, cx)
    });
    let library = library.unwrap();
    cx.simulate_resize(size(px(1440.), px(900.)));
    cx.update(|window, app| {
        library.update(app, |view, cx| {
            view.test_compiler = Some(pane_fixture_compile);
            view.open_project(project, window, cx);
        });
    });
    cx.run_until_parked();
    cx.refresh().unwrap();
    let (outline, conversation, preview) = cx.update(|_, app| {
        let library = library.read(app);
        let selection = library.selection.as_ref().unwrap();
        (
            library.outline.clone(),
            selection.conversation.clone(),
            selection.build.preview.clone(),
        )
    });
    let counts = |cx: &mut VisualTestContext| {
        cx.update(|_, app| {
            (
                outline.read(app).render_count,
                conversation.read(app).render_count,
                preview.read(app).render_count,
            )
        })
    };
    let (outline0, conversation0, preview0) = counts(cx);
    cx.update(|_, app| outline.update(app, |_, cx| cx.notify()));
    cx.refresh().unwrap();
    let (outline1, conversation1, preview1) = counts(cx);
    assert!(
        outline1 > outline0,
        "outline should re-render: {outline0} -> {outline1}"
    );
    assert_eq!(
        conversation1, conversation0,
        "conversation must skip outline render"
    );
    assert_eq!(preview1, preview0, "preview must skip outline render");

    cx.update(|_, app| preview.update(app, |_, cx| cx.notify()));
    cx.refresh().unwrap();
    let (outline2, conversation2, preview2) = counts(cx);
    assert!(
        preview2 > preview1,
        "preview should re-render: {preview1} -> {preview2}"
    );
    // The preview's fresh paint schedules one follow-up frame on this
    // backend (paint-phase animation request), and that frame runs with
    // `refreshing` set, which busts sibling caches exactly once. So a
    // preview notification re-renders the conversation at most once per
    // refresh cycle — bounded, not per-frame — while an outline
    // notification (above) skips it entirely on every frame.
    assert!(
        conversation2 <= conversation1 + 1,
        "conversation must skip preview render modulo one backend follow-up frame: {conversation1} -> {conversation2}"
    );
    let _ = outline2;

    // Steady state: after transient motions expire (the virtual clock
    // must advance, or disclosure/fade animations request frames
    // forever) and focus is blurred (caret blink also requests frames),
    // an idle refresh re-renders each cached pane at most once: the
    // backend's paint-phase opacity prediction schedules one follow-up
    // frame per fresh paint, and that frame runs with `refreshing` set,
    // busting sibling caches exactly once (gpui-pre view.rs
    // prepaint_view/paint_view). The outline is uncached and always
    // re-renders on a window draw, so it is excluded here.
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(1));
    cx.update(|window, app| window.blur(app));
    cx.refresh().unwrap();
    cx.refresh().unwrap();
    let (_, conversation3, preview3) = counts(cx);
    cx.refresh().unwrap();
    let (_, conversation4, preview4) = counts(cx);
    assert!(
        conversation4 <= conversation3 + 1,
        "conversation must skip idle frames modulo one backend follow-up: {conversation3} -> {conversation4}"
    );
    assert!(
        preview4 <= preview3 + 1,
        "preview must skip idle frames modulo one backend follow-up: {preview3} -> {preview4}"
    );

    // Scrolling the PDF re-renders the preview (backend notifies the
    // viewport on offset change) and leaves the conversation cached apart
    // from the same bounded follow-up frame.
    let page_bounds = cx.debug_bounds("pdf-page-0").unwrap();
    let page = page_bounds.center();
    cx.simulate_event(gpui::ScrollEvent {
        position: page,
        delta: gpui::ScrollDelta::Pixels(point(px(0.), px(-300.))),
        modifiers: Modifiers::none(),
        touch_phase: gpui::TouchPhase::Moved,
        source: gpui::ScrollSource::Pointer,
    });
    cx.refresh().unwrap();
    let (_, conversation5, preview5) = counts(cx);
    assert!(
        cx.debug_bounds("pdf-page-0").unwrap().top() < page_bounds.top(),
        "scroll event should move the PDF page up"
    );
    assert!(
        preview5 > preview4,
        "preview should re-render on scroll: {preview4} -> {preview5}"
    );
    assert!(
        conversation5 <= conversation4 + 1,
        "conversation must skip PDF scroll modulo one follow-up frame: {conversation4} -> {conversation5}"
    );
}

/// Cached pane subtrees do not include palette colors in their cache
/// key, so a global theme change must invalidate them explicitly via
/// their observe_global subscriptions; otherwise the PDF and
/// conversation keep painting the previous theme at the same bounds.
#[gpui::test]
fn cached_panes_rerender_on_theme_toggle(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let project = refract_native::create_project(&projects, "Paper").unwrap();
    cx.update(|app| {
        initialize_app(app);
        app.set_reduce_motion(true);
    });
    let mut library = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| Library::new(projects, window, cx));
        library = Some(view.clone());
        Root::new(view, window, cx)
    });
    let library = library.unwrap();
    cx.simulate_resize(size(px(1440.), px(900.)));
    cx.update(|window, app| {
        library.update(app, |view, cx| {
            view.test_compiler = Some(pane_fixture_compile);
            view.open_project(project, window, cx);
        });
    });
    cx.run_until_parked();
    cx.refresh().unwrap();
    let (conversation, preview) = cx.update(|_, app| {
        let library = library.read(app);
        let selection = library.selection.as_ref().unwrap();
        (
            selection.conversation.clone(),
            selection.build.preview.clone(),
        )
    });
    let counts = |cx: &mut VisualTestContext| {
        cx.update(|_, app| {
            (
                conversation.read(app).render_count,
                preview.read(app).render_count,
            )
        })
    };
    let (conversation0, preview0) = counts(cx);
    cx.update(|_, app| {
        Theme::change(ThemeMode::Dark, None, app);
        assert_eq!(Palette::for_theme(app).canvas, 0x0a0a0a);
    });
    cx.refresh().unwrap();
    let (conversation1, preview1) = counts(cx);
    assert!(
        conversation1 > conversation0,
        "conversation must re-render on dark toggle: {conversation0} -> {conversation1}"
    );
    assert!(
        preview1 > preview0,
        "preview must re-render on dark toggle: {preview0} -> {preview1}"
    );
    cx.update(|_, app| {
        Theme::change(ThemeMode::Light, None, app);
        assert_eq!(Palette::for_theme(app).canvas, 0xfcfcfc);
    });
    cx.refresh().unwrap();
    let (conversation2, preview2) = counts(cx);
    assert!(
        conversation2 > conversation1,
        "conversation must re-render on light toggle: {conversation1} -> {conversation2}"
    );
    assert!(
        preview2 > preview1,
        "preview must re-render on light toggle: {preview1} -> {preview2}"
    );
}
