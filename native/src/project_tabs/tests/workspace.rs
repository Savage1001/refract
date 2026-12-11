use super::*;
use refract_native::workspace_layout::PaneVisibility;

#[gpui::test]
fn double_clicking_a_project_tab_renames_it_and_f2_escape_cancels_without_persisting(
    cx: &mut TestAppContext,
) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let (_profile, projects_dir) = projects_fixture();
    let (tabs, cx) = mount(cx, projects_dir.clone());

    open_fixture_tabs(cx, &tabs);
    cx.refresh().unwrap();
    let first_tab = cx.debug_bounds(FIRST_TAB).expect(FIRST_TAB);
    cx.simulate_event(MouseDownEvent {
        position: first_tab.center(),
        button: MouseButton::Left,
        modifiers: Modifiers::none(),
        click_count: 2,
        first_mouse: false,
    });
    cx.run_until_parked();
    active_view(cx, &tabs, FIRST);
    cx.update(|window, app| {
        assert!(
            window.has_active_dialog(app),
            "double-clicking a project tab should open the rename dialog"
        )
    });

    cx.simulate_input("  First renamed  ");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    cx.update(|window, app| {
        let tab = &tabs.read(app).projects[0];
        assert_eq!(tab.name, "First renamed");
        assert!(tab.focus.is_focused(window));
    });
    cx.refresh().unwrap();
    cx.simulate_keystrokes("f2");
    cx.run_until_parked();
    cx.update(|window, app| assert!(window.has_active_dialog(app)));
    cx.simulate_input("Discarded name");
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    cx.update(|window, app| assert!(!window.has_active_dialog(app)));
    let projects = refract_native::list_projects(&projects_dir).unwrap();
    assert_eq!(
        projects.iter().find(|p| p.id == FIRST).unwrap().name,
        "First renamed"
    );
}

#[gpui::test]
fn right_clicking_an_inactive_tab_opens_rename_for_that_project(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let (_profile, projects_dir) = projects_fixture();
    let (tabs, cx) = mount(cx, projects_dir);
    open_fixture_tabs(cx, &tabs);
    let second = active_view(cx, &tabs, SECOND);
    cx.refresh().unwrap();
    let first_tab = cx.debug_bounds(FIRST_TAB).expect(FIRST_TAB);
    cx.simulate_mouse_down(first_tab.center(), MouseButton::Right, Modifiers::none());
    cx.simulate_mouse_up(first_tab.center(), MouseButton::Right, Modifiers::none());
    cx.run_until_parked();
    cx.refresh().unwrap();
    // Opening the menu alone must not activate the tab or open a dialog.
    cx.update(|window, app| {
        assert!(!window.has_active_dialog(app));
        assert_eq!(tabs.read(app).active.as_deref(), Some(SECOND));
    });

    // The menu has a single item, Rename.
    cx.simulate_keystrokes("down enter");
    cx.run_until_parked();
    cx.refresh().unwrap();

    // Choosing Rename targets the right-clicked (inactive) project: it
    // becomes active with the rename dialog open on it, and the other
    // tab gets no dialog.
    let first = active_view(cx, &tabs, FIRST);
    cx.update(|window, app| {
        assert!(window.has_active_dialog(app));
        assert!(first.read(app).rename_draft.is_some());
        assert!(second.read(app).rename_draft.is_none());
    });
}

#[gpui::test]
fn workspace_controls_follow_the_active_project(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let (_profile, projects_dir) = projects_fixture();
    let (tabs, cx) = mount(cx, projects_dir);
    open_fixture_tabs(cx, &tabs);
    let controls = [
        "project-tools",
        "export-project",
        "pane-agent",
        "pane-editor",
        "pane-preview",
    ];
    for width in [1440., 800.] {
        cx.simulate_resize(size(px(width), px(900.)));
        cx.refresh().unwrap();
        let strip = cx.debug_bounds("project-tab-strip").unwrap();
        let mut edge = cx.debug_bounds("project-tabs-open").unwrap().right();
        for selector in controls {
            let bounds = cx.debug_bounds(selector).expect(selector);
            assert!(bounds.left() >= edge && bounds.right() <= strip.right());
            assert!(bounds.top() >= strip.top() && bounds.bottom() <= strip.bottom());
            edge = bounds.right();
        }
        #[cfg(windows)]
        assert!(edge <= strip.right() - px(137.));
        click(cx, "project-tabs-home");
        cx.refresh().unwrap();
        for selector in controls {
            assert!(cx.debug_bounds(selector).is_none());
        }
        click(cx, FIRST_TAB);
    }
    cx.simulate_resize(size(px(325.), px(900.)));
    click(cx, "workspace-overflow-toggle");
    cx.refresh().unwrap();
    for selector in controls {
        assert!(cx.debug_bounds(selector).is_some(), "{selector}");
    }
}

fn panes_of(cx: &mut VisualTestContext, view: &Entity<Library>) -> PaneVisibility {
    cx.update(|_, app| view.read(app).workspace_layout.panes)
}

#[gpui::test]
fn agent_and_preview_toggles_persist_independently_per_project(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let (_profile, projects_dir) = projects_fixture();
    let profile = Profile::from_projects_dir(&projects_dir);
    let first_layout = profile.project_workspace_layout_file(FIRST);
    let second_layout = profile.project_workspace_layout_file(SECOND);
    let (tabs, cx) = mount(cx, projects_dir);

    // The first project hides only its agent pane.
    click(cx, FIRST_ROW);
    let first = active_view(cx, &tabs, FIRST);
    assert_eq!(panes_of(cx, &first), PaneVisibility::default());
    click(cx, "pane-agent");
    let first_panes = PaneVisibility {
        agent: false,
        editor: true,
        preview: true,
    };
    assert_eq!(panes_of(cx, &first), first_panes);
    assert_eq!(PaneVisibility::read(&first_layout), first_panes);

    // The second project hides only its preview. That choice must not
    // leak into the first project's panes or persisted layout.
    click(cx, "project-tabs-home");
    click(cx, SECOND_ROW);
    let second = active_view(cx, &tabs, SECOND);
    assert_eq!(panes_of(cx, &second), PaneVisibility::default());
    click(cx, "pane-preview");
    let second_panes = PaneVisibility {
        agent: true,
        editor: true,
        preview: false,
    };
    assert_eq!(panes_of(cx, &second), second_panes);
    assert_eq!(panes_of(cx, &first), first_panes);
    assert_eq!(PaneVisibility::read(&first_layout), first_panes);
    assert_eq!(PaneVisibility::read(&second_layout), second_panes);

    // Close both tabs; neither reopen may borrow the other's panes.
    click(cx, FIRST_CLOSE);
    assert_eq!(project_order(cx, &tabs), vec![SECOND.to_owned()]);
    assert_eq!(panes_of(cx, &second), second_panes);
    click(cx, SECOND_CLOSE);
    cx.update(|_, app| {
        let tabs = tabs.read(app);
        assert!(tabs.active.is_none());
        assert!(tabs.projects.is_empty());
    });

    click(cx, FIRST_ROW);
    let reopened_first = active_view(cx, &tabs, FIRST);
    assert_eq!(panes_of(cx, &reopened_first), first_panes);

    click(cx, "project-tabs-home");
    click(cx, SECOND_ROW);
    let reopened_second = active_view(cx, &tabs, SECOND);
    assert_eq!(panes_of(cx, &reopened_second), second_panes);
    assert_eq!(panes_of(cx, &reopened_first), first_panes);
    assert_eq!(PaneVisibility::read(&first_layout), first_panes);
    assert_eq!(PaneVisibility::read(&second_layout), second_panes);
}
