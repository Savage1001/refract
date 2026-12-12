use super::*;
use crate::{Library, Root, initialize_app};
use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext, px, size};
use std::{fs, path::Path, time::Duration};

fn mount<'a>(
    cx: &'a mut TestAppContext,
    projects: &Path,
) -> (Entity<ProjectTabs>, &'a mut VisualTestContext) {
    cx.update(initialize_app);
    let mut tabs = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| ProjectTabs::new(projects.to_path_buf(), window, cx));
        ProjectTabs::guard_window_close(&view, window, cx);
        tabs = Some(view.clone());
        Root::new(view, window, cx)
    });
    cx.simulate_resize(size(px(1440.), px(900.)));
    cx.run_until_parked();
    (tabs.unwrap(), cx)
}

fn click_add(cx: &mut VisualTestContext) {
    cx.refresh().unwrap();
    let bounds = cx
        .debug_bounds("project-tabs-open")
        .expect("new project button");
    cx.simulate_click(bounds.center(), Modifiers::none());
    cx.run_until_parked();
}

fn close_active_tab(tabs: &Entity<ProjectTabs>, cx: &mut VisualTestContext) {
    cx.update(|window, app| {
        tabs.update(app, |tabs, cx| {
            let id = tabs.active.clone().expect("project tab is active");
            tabs.close_project(&id, window, cx);
        });
    });
    cx.run_until_parked();
}

fn active_library(tabs: &Entity<ProjectTabs>, cx: &mut VisualTestContext) -> Entity<Library> {
    cx.update(|_, app| {
        let tabs = tabs.read(app);
        let id = tabs.active.as_ref().expect("new project tab is active");
        tabs.projects
            .iter()
            .find(|tab| &tab.id == id)
            .expect("active project tab exists")
            .view
            .clone()
    })
}

// Read through a fresh Home library as well as the backend, so a stale
// controller catalog cannot hide a project accidentally persisted on disk.
fn home_library(projects: &Path, cx: &mut VisualTestContext) -> Entity<Library> {
    let home =
        cx.update(|window, app| app.new(|cx| Library::new(projects.to_path_buf(), window, cx)));
    cx.run_until_parked();
    home
}

#[gpui::test]
fn closing_untouched_draft_after_startup_snapshot_discards_it(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let (tabs, cx) = mount(cx, &projects);
    click_add(cx);
    let library = active_library(&tabs, cx);
    let directory = cx.update(|_, app| {
        library
            .read(app)
            .selection
            .as_ref()
            .unwrap()
            .project_directory
            .clone()
    });

    // Startup snapshots must not count as a user edit or promote a draft.
    cx.executor().advance_clock(Duration::from_secs(3));
    cx.run_until_parked();
    cx.update(|_, app| {
        let library = library.read(app);
        assert!(library.snapshot_timer.is_none());
        assert!(library.snapshot_task.is_none());
        assert!(!library.snapshot_needed);
    });
    close_active_tab(&tabs, cx);
    cx.update(|_, app| {
        assert!(tabs.read(app).active.is_none());
        assert!(tabs.read(app).projects.is_empty());
    });
    assert!(
        !directory.exists(),
        "discard must remove the draft directory"
    );
    assert!(refract_native::list_projects(&projects).unwrap().is_empty());
    assert!(
        refract_native::list_deleted_projects(&projects)
            .unwrap()
            .is_empty()
    );
    let home = home_library(&projects, cx);
    cx.update(|_, app| {
        assert!(
            home.read(app)
                .projects
                .as_ref()
                .unwrap()
                .as_ref()
                .unwrap()
                .is_empty()
        );
    });
}

#[gpui::test]
fn closing_edited_draft_flushes_debounce_and_preserves_reopenable_source(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let (tabs, cx) = mount(cx, &projects);
    click_add(cx);
    let library = active_library(&tabs, cx);
    cx.update(|window, app| {
        let editor = library
            .read(app)
            .active_editor()
            .expect("blank draft source editor");
        editor.update(app, |editor, cx| editor.focus(window, cx));
    });
    cx.simulate_input("% draft must survive closing before autosave\n");
    let expected = cx.update(|_, app| {
        let library = library.read(app);
        assert!(library.save_debounce_timer.is_some());
        assert!(library.save_task.is_none());
        assert!(!library.save_queue.is_empty());
        library
            .active_editor()
            .unwrap()
            .read(app)
            .value()
            .to_string()
    });
    // No clock advance: closing must flush the pending edit itself.
    close_active_tab(&tabs, cx);
    cx.update(|_, app| {
        assert!(tabs.read(app).active.is_none());
        assert!(tabs.read(app).projects.is_empty());
    });
    let catalog = refract_native::list_projects(&projects).unwrap();
    assert_eq!(catalog.len(), 1, "edited draft must become a real project");
    let project = catalog.into_iter().next().unwrap();
    cx.update(|_, app| {
        let home = tabs.read(app).home.read(app);
        let listed = home.projects.as_ref().unwrap().as_ref().unwrap();
        assert!(listed.iter().any(|item| item.id == project.id));
    });
    assert!(
        refract_native::list_deleted_projects(&projects)
            .unwrap()
            .is_empty()
    );
    let home = home_library(&projects, cx);
    cx.update(|window, app| {
        home.update(app, |home, cx| {
            let catalog = home.projects.as_ref().unwrap().as_ref().unwrap();
            assert_eq!(catalog.len(), 1);
            assert_eq!(catalog[0].id, project.id);
            home.open_project(project, window, cx);
        });
    });
    cx.run_until_parked();
    cx.update(|_, app| {
        let home = home.read(app);
        assert_eq!(
            home.active_editor().unwrap().read(app).value().as_ref(),
            expected
        );
        let directory = &home.selection.as_ref().unwrap().project_directory;
        assert_eq!(
            fs::read_to_string(directory.join("main.tex")).unwrap(),
            expected
        );
    });
}

#[gpui::test]
fn window_close_discards_untouched_drafts_and_keeps_edited_ones(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let app = cx.clone();
    let (tabs, cx) = mount(cx, &projects);
    click_add(cx);
    let untouched = cx.update(|_, app| tabs.read(app).active.clone().unwrap());
    click_add(cx);
    let edited = active_library(&tabs, cx);
    cx.update(|window, app| {
        let editor = edited.read(app).active_editor().unwrap();
        editor.update(app, |editor, cx| editor.focus(window, cx));
    });
    cx.simulate_input("% kept on window close");
    cx.update(|_, app| assert!(edited.read(app).save_debounce_timer.is_some()));
    assert!(!cx.simulate_close());
    cx.run_until_parked();

    assert!(app.update(|app| app.windows().is_empty()));
    assert!(!projects.join(untouched).exists());
    let catalog = refract_native::list_projects(&projects).unwrap();
    assert_eq!(catalog.len(), 1);
    let saved = refract_native::read_source(&projects, &catalog[0], "main.tex").unwrap();
    assert!(saved.contains("% kept on window close"));
}

#[gpui::test]
fn a_stale_library_read_keeps_the_new_name_of_a_published_draft(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let (tabs, cx) = mount(cx, &projects);
    let published = refract_native::create_project(&projects, "Starter").unwrap();
    let renamed = refract_native::rename_project(&projects, &published, "Saved draft").unwrap();
    cx.update(|window, app| {
        tabs.update(app, |tabs, cx| {
            tabs.home.update(cx, |home, cx| {
                home.record_published_project(published.clone(), window, cx);
            });
            tabs.update_project(renamed, cx);
            tabs.home.update(cx, |home, cx| {
                home.set_projects(Ok(vec![published]), window, cx);
                let projects = home.projects.as_ref().unwrap().as_ref().unwrap();
                assert_eq!(projects.len(), 1);
                assert_eq!(projects[0].name, "Saved draft");
            });
        });
    });
}

#[gpui::test]
fn window_close_remembers_promoted_draft_alongside_mixed_drafts(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let normal = refract_native::create_project(&projects, "Existing").unwrap();
    let app = cx.clone();
    let (tabs, cx) = mount(cx, &projects);
    cx.update(|window, app| {
        tabs.update(app, |tabs, cx| {
            tabs.open_project(normal.clone(), window, cx);
            tabs.set_restore_tabs_on_startup(true, cx);
        });
    });
    cx.run_until_parked();
    click_add(cx);
    click_add(cx);
    let order: Vec<String> = cx.update(|_, app| {
        tabs.read(app)
            .projects
            .iter()
            .map(|tab| tab.id.clone())
            .collect()
    });
    assert_eq!(order.len(), 3);
    assert_eq!(order[0], normal.id);
    let untouched = order[1].clone();
    let edited_id = order[2].clone();
    let edited = active_library(&tabs, cx);
    cx.update(|window, app| {
        let editor = edited.read(app).active_editor().unwrap();
        editor.update(app, |editor, cx| editor.focus(window, cx));
    });
    cx.simulate_input("% promoted on window close");
    cx.update(|_, app| assert!(edited.read(app).save_debounce_timer.is_some()));
    assert!(!cx.simulate_close());
    cx.run_until_parked();

    assert!(app.update(|app| app.windows().is_empty()));
    assert!(!projects.join(&untouched).exists());
    let catalog = refract_native::list_projects(&projects).unwrap();
    assert_eq!(catalog.len(), 2);
    // The edited draft was promoted during the exit, after the last
    // pre-exit record excluded it as a draft: it must be remembered in
    // tab order and stay selected, while the discarded draft is absent.
    let saved = refract_native::startup_tabs::StartupTabs::load(
        &refract_native::profile_path::Profile::from_projects_dir(&projects).startup_tabs_file(),
    );
    assert!(saved.restore_tabs_on_startup);
    assert_eq!(saved.open_tab_ids, [normal.id, edited_id.clone()]);
    assert_eq!(saved.active_tab_id.as_deref(), Some(edited_id.as_str()));
}
