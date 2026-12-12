use super::*;
use crate::{initialize_app, workspace_motion::LAYOUT_DURATION};
use gpui::{
    Modifiers, MouseButton, TestAppContext, VisualTestContext, point, test::TestWindowExt as _,
};
use gpui_component::Root;
use refract_native::{create_project, list_projects};
use std::time::Duration;

fn advance(cx: &mut VisualTestContext, duration: Duration) {
    cx.executor().advance_clock(duration);
    cx.update(|window, app| window.simulate_next_frame(app));
    cx.refresh().unwrap();
}

#[gpui::test]
fn project_folders_slide_when_switching_library_views(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let member = create_project(
        &projects,
        "A longer project title that wraps onto another line in the grid",
    )
    .unwrap();
    let first = create_project(&projects, "First project").unwrap();
    let second = create_project(&projects, "Second project").unwrap();
    save_catalog(
        &ProjectFolders::path(&projects),
        &ProjectFolders {
            names: BTreeMap::from([
                ("papers".into(), "Papers".into()),
                ("archive".into(), "Z Archive".into()),
            ]),
            members: BTreeMap::from([(member.id.clone(), "papers".into())]),
            ..Default::default()
        },
    )
    .unwrap();
    cx.update(initialize_app);
    let (library, cx) = crate::test_support::mount_library(cx, projects);
    cx.run_until_parked();
    cx.update(|_, app| app.set_reduce_motion(false));
    cx.simulate_resize(gpui::size(px(1024.), px(900.)));
    cx.refresh().unwrap();
    let header = cx.update(|window, _| window.find("project-folder-papers").bounds().origin);
    cx.simulate_click(header + point(px(28.), px(20.)), Modifiers::none());
    advance(cx, LAYOUT_DURATION);

    let top = |cx: &mut VisualTestContext| {
        cx.debug_bounds("project-folder-card/archive")
            .unwrap()
            .top()
    };
    let card = |cx: &mut VisualTestContext, id: &str| {
        cx.update(|window, _| window.find(id.to_owned()).bounds())
    };
    let switch = |cx: &mut VisualTestContext, label| {
        let button = cx.debug_bounds(label).unwrap().center();
        cx.simulate_click(button, Modifiers::none());
        cx.refresh().unwrap();
    };
    let contents = |cx: &mut VisualTestContext, id: &str| {
        cx.update(|window, _| {
            [
                window.find(format!("project-title/{id}")).bounds(),
                window.find(format!("project-created-{id}")).bounds(),
                window.find(format!("project-footer/{id}")).bounds(),
            ]
        })
    };
    let check_frame = |cx: &mut VisualTestContext| {
        let first_bounds = card(cx, &first.id);
        let second_bounds = card(cx, &second.id);
        let member_bounds = card(cx, &member.id);
        let panel = cx.update(|_, app| {
            let view = library.read(app);
            let mut bounds =
                view.project_card_bounds.measured.borrow()[&CardKey::Folder("papers".into())];
            bounds.origin += view.project_scroll.offset();
            bounds
        });
        assert!(!first_bounds.intersects(&second_bounds));
        assert!(
            member_bounds.bottom() <= panel.bottom(),
            "{member_bounds:?} {panel:?}"
        );
        assert!(panel.bottom() <= top(cx));
        for (id, bounds) in [
            (&first.id, first_bounds),
            (&second.id, second_bounds),
            (&member.id, member_bounds),
        ] {
            for content in contents(cx, id) {
                assert!(
                    content.left() >= bounds.left()
                        && content.top() >= bounds.top()
                        && content.right() <= bounds.right()
                        && content.bottom() <= bounds.bottom(),
                    "{bounds:?} {content:?}"
                );
            }
        }
        [first_bounds, second_bounds]
    };
    for label in ["Grid", "List"] {
        let start = top(cx);
        let source = check_frame(cx);
        let title = contents(cx, &member.id)[0];
        switch(cx, label);
        assert_eq!(top(cx), start);
        assert_eq!(check_frame(cx), source);
        assert_eq!(contents(cx, &member.id)[0].size.height, title.size.height);
        let frames: Vec<_> = (0..8)
            .map(|_| {
                advance(cx, LAYOUT_DURATION / 8);
                (top(cx), check_frame(cx))
            })
            .collect();
        let end = top(cx);
        let end_title = contents(cx, &member.id)[0];
        assert_ne!(title.size.height, end_title.size.height);
        let between = |start: Pixels, middle: Pixels, end: Pixels| {
            start.min(end) < middle && middle < start.max(end)
        };
        assert!(frames.iter().any(|(top, _)| between(start, *top, end)));
        let destination = frames.last().unwrap().1;
        for (index, (start, end)) in source.into_iter().zip(destination).enumerate() {
            assert!(frames.iter().any(|(_, cards)| between(
                start.size.width,
                cards[index].size.width,
                end.size.width
            )));
            assert!(frames.iter().any(|(_, cards)| between(
                start.size.height,
                cards[index].size.height,
                end.size.height
            )));
        }
        let rightmost = |[first, second]: [Bounds<Pixels>; 2]| first.left().max(second.left());
        assert!(frames.iter().any(|(_, cards)| between(
            rightmost(source),
            rightmost(*cards),
            rightmost(destination)
        )));
    }

    switch(cx, "Grid");
    advance(cx, LAYOUT_DURATION * 3 / 4);
    let reversing = check_frame(cx);
    let reversing_contents = contents(cx, &first.id);
    cx.executor().advance_clock(LAYOUT_DURATION * 3 / 8);
    // Dispatch the reversal without pointer events that can draw a frame first.
    cx.update(|window, app| {
        library.update(app, |view, cx| view.change_library_view(false, window, cx));
    });
    cx.refresh().unwrap();
    assert_eq!(check_frame(cx), reversing);
    assert_eq!(contents(cx, &first.id), reversing_contents);
    for _ in 0..8 {
        advance(cx, LAYOUT_DURATION / 8);
        check_frame(cx);
    }

    cx.update(|_, app| app.set_reduce_motion(true));
    let list_top = top(cx);
    let list_card = card(cx, &first.id);
    switch(cx, "Grid");
    let grid_top = top(cx);
    let grid_card = card(cx, &first.id);
    assert_ne!(list_top, grid_top);
    assert_ne!(list_card.size, grid_card.size);
    advance(cx, LAYOUT_DURATION / 2);
    assert_eq!(top(cx), grid_top);
    assert_eq!(card(cx, &first.id), grid_card);
}

#[test]
fn nested_folder_paths_and_promotion_conflicts() {
    let mut folders: ProjectFolders = serde_json::from_str(
        r#"{"names":{"research":"Research","root-drafts":"drafts"},"members":{}}"#,
    )
    .unwrap();
    assert!(folders.parents.is_empty());
    folders.names.insert("drafts".into(), "Drafts".into());
    folders.parents.insert("drafts".into(), "research".into());
    assert_eq!(folders.display_path("drafts"), "Research / Drafts");
    assert_eq!(folders.display_path("root-drafts"), "drafts");
    assert!(folders.has_promotion_conflict("research"));
    folders.reorder("drafts", "root-drafts");
    assert!(folders.order.is_empty());
    folders.names.insert("root-drafts".into(), "Archive".into());
    assert!(!folders.has_promotion_conflict("research"));
}

#[test]
fn folder_catalog_recovers_unreachable_folders_and_projects() {
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let folders = ProjectFolders {
        names: BTreeMap::from([
            ("a".into(), "Alpha".into()),
            ("b".into(), "Beta".into()),
            ("c".into(), "Child".into()),
            ("d".into(), "Detached".into()),
        ]),
        parents: BTreeMap::from([
            ("a".into(), "b".into()),
            ("b".into(), "a".into()),
            ("c".into(), "a".into()),
            ("d".into(), "missing".into()),
            ("missing".into(), "a".into()),
        ]),
        members: BTreeMap::from([
            ("visible".into(), "c".into()),
            ("orphan".into(), "missing".into()),
        ]),
        ..Default::default()
    };
    save_catalog(&ProjectFolders::path(&projects), &folders).unwrap();
    let recovered = ProjectFolders::read(&projects);
    assert_eq!(recovered.display_path("c"), "Beta / Alpha / Child");
    assert_eq!(recovered.display_path("d"), "Detached");
    assert_eq!(recovered.members["visible"], "c");
    assert!(!recovered.members.contains_key("orphan"));
    assert!(!recovered.parents.contains_key("missing"));
}

#[test]
fn rendered_order_lists_expanded_folder_cards_before_root_cards() {
    let profile = tempfile::tempdir().unwrap();
    let projects_dir = profile.path().join("projects");
    let in_expanded = create_project(&projects_dir, "In expanded").unwrap();
    let in_subfolder = create_project(&projects_dir, "In subfolder").unwrap();
    let in_collapsed_subfolder = create_project(&projects_dir, "In collapsed subfolder").unwrap();
    let in_collapsed = create_project(&projects_dir, "In collapsed").unwrap();
    let root = create_project(&projects_dir, "Root").unwrap();
    let folders = ProjectFolders {
        names: BTreeMap::from([
            ("alpha".into(), "Alpha".into()),
            ("child".into(), "Child".into()),
            ("hiddensub".into(), "Hidden subfolder".into()),
            ("hidden".into(), "Hidden".into()),
        ]),
        parents: BTreeMap::from([
            ("child".into(), "alpha".into()),
            ("hiddensub".into(), "alpha".into()),
        ]),
        members: BTreeMap::from([
            (in_expanded.id.clone(), "alpha".into()),
            (in_subfolder.id.clone(), "child".into()),
            (in_collapsed_subfolder.id.clone(), "hiddensub".into()),
            (in_collapsed.id.clone(), "hidden".into()),
        ]),
        ..Default::default()
    };
    // Sort order interleaves hidden projects between rendered ones.
    let visible: Vec<&Project> = vec![
        &in_collapsed,
        &root,
        &in_collapsed_subfolder,
        &in_subfolder,
        &in_expanded,
    ];
    let expanded: HashSet<String> = ["alpha".into(), "child".into()].into_iter().collect();
    assert_eq!(
        folders.rendered_order(&visible, &expanded, false),
        [
            in_subfolder.id.clone(),
            in_expanded.id.clone(),
            root.id.clone()
        ]
    );
    assert_eq!(
        folders.rendered_order(&visible, &expanded, true),
        visible
            .iter()
            .map(|project| project.id.clone())
            .collect::<Vec<_>>()
    );
}

#[gpui::test]
fn dragging_expanded_folder_moves_card_and_marks_saved_order(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let member = create_project(&projects, "Folder member").unwrap();
    let names: BTreeMap<String, String> = BTreeMap::from([
        ("alpha".into(), "Alpha".into()),
        ("beta".into(), "Beta".into()),
        ("child".into(), "Child".into()),
        ("gamma".into(), "Gamma".into()),
    ]);
    save_catalog(
        &ProjectFolders::path(&projects),
        &ProjectFolders {
            names,
            parents: BTreeMap::from([("child".into(), "alpha".into())]),
            members: BTreeMap::from([(member.id, "alpha".into())]),
            ..Default::default()
        },
    )
    .unwrap();
    cx.update(initialize_app);
    let (library, cx) = crate::test_support::mount_library(cx, projects.clone());
    cx.run_until_parked();
    let center =
        |cx: &mut VisualTestContext, id| cx.update(|window, _| window.find(id).bounds().center());
    let start = center(cx, "project-folder-alpha");
    cx.simulate_click(start, Modifiers::none());
    advance(cx, Duration::from_secs(1));
    let start_card = cx.debug_bounds("project-folder-card/alpha").unwrap();
    let gamma = cx.debug_bounds("project-folder-card/gamma").unwrap();
    let end = gamma.center();
    let child = center(cx, "project-folder-child");
    cx.simulate_mouse_down(child, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_move(end, MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("project-folder-drop-gap").is_none());
    cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    assert!(ProjectFolders::read(&projects).order.is_empty());

    assert!(start.y < end.y);
    cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_move(end, MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    let lifted = cx.debug_bounds("project-folder-card/alpha").unwrap();
    let translation_error = lifted.top() - start_card.top() - (end.y - start.y);
    assert!(translation_error.abs() <= px(1.), "{translation_error:?}");
    assert_eq!(lifted.size, start_card.size);
    assert!(cx.debug_bounds("project-folder-drop-gap").is_some());
    let release_top = lifted.top();
    cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    assert!(
        (cx.debug_bounds("project-folder-card/alpha").unwrap().top() - release_top).abs() <= px(1.)
    );
    advance(cx, Duration::from_secs(1));
    assert!(center(cx, "project-folder-alpha").y > center(cx, "project-folder-gamma").y);
    assert_eq!(
        ProjectFolders::read(&projects).order,
        ["beta", "child", "gamma", "alpha"]
    );

    let gamma_toggle = center(cx, "project-folder-gamma");
    cx.simulate_click(gamma_toggle, Modifiers::none());
    advance(cx, Duration::from_secs(1));
    let start =
        cx.debug_bounds("project-folder-card/alpha").unwrap().origin + point(px(30.), px(16.));
    let gamma = cx.debug_bounds("project-folder-card/gamma").unwrap();
    let edge = point(gamma.center().x, gamma.top() + px(3.));
    cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_move(edge, MouseButton::Left, Modifiers::none());
    advance(cx, Duration::from_secs(1));
    assert!(cx.debug_bounds("project-folder-drop-gap").is_some());
    // The reorder gap has displaced Gamma. Continue into the header's
    // original center, as a pointer traveling towards Gamma would.
    let end = point(gamma.center().x, gamma.top() + px(17.));
    cx.simulate_mouse_move(end, MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    let released = cx.debug_bounds("project-folder-card/alpha").unwrap();
    cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    let landed = cx.debug_bounds("project-folder-card/alpha").unwrap();
    assert!((landed.top() - released.top()).abs() <= px(1.));
    assert!((landed.left() - released.left()).abs() <= px(1.));
    assert!((landed.right() - released.right()).abs() <= px(1.));
    let folders = ProjectFolders::read(&projects);
    assert_eq!(folders.parents["alpha"], "gamma");
    assert_eq!(folders.parents["child"], "alpha");
    assert!(!folders.can_nest("gamma", "child"));

    advance(cx, LAYOUT_DURATION / 2);
    let moving = cx.debug_bounds("project-folder-card/alpha").unwrap();
    advance(cx, Duration::from_secs(1));
    let settled = cx.debug_bounds("project-folder-card/alpha").unwrap();
    assert!(settled.size.width < moving.size.width);
    assert!(moving.size.width < landed.size.width);
    let destination = cx.debug_bounds("project-folder-card/gamma").unwrap();
    assert!(settled.top() > destination.top());
    assert!(settled.left() > landed.left());

    let start = settled.origin + point(px(30.), px(16.));
    let outside = point(start.x, px(30.));
    cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_move(outside, MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    let held = cx.debug_bounds("project-folder-card/alpha").unwrap();
    cx.simulate_mouse_up(outside, MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    let returning = cx.debug_bounds("project-folder-card/alpha").unwrap();
    assert!((returning.top() - held.top()).abs() <= px(1.));
    advance(cx, Duration::from_secs(1));
    let restored = cx.debug_bounds("project-folder-card/alpha").unwrap();
    let slot = cx.update(|_, app| library.read(app).catalog.folder_bounds.borrow()["alpha"]);
    assert!((restored.top() - returning.top()).abs() > px(1.));
    assert!((restored.top() - slot.top()).abs() <= px(1.));
    assert_eq!(restored.left(), settled.left());
    assert_eq!(restored.size, settled.size);
    assert_eq!(ProjectFolders::read(&projects).parents["alpha"], "gamma");

    let start = restored.origin + point(px(30.), px(16.));
    let end = start + point(px(0.), px(24.));
    cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_move(end, MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    let lifted = cx.debug_bounds("project-folder-card/alpha").unwrap();
    assert!(lifted.top() > restored.top());
    cx.simulate_keystrokes("escape");
    cx.refresh().unwrap();
    assert!(!cx.update(|_, app| app.has_active_drag()));
    assert_eq!(cx.debug_bounds("project-folder-card/alpha"), Some(lifted));
    cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::none());
    advance(cx, Duration::from_secs(1));
    assert_eq!(cx.debug_bounds("project-folder-card/alpha"), Some(restored));
    assert_eq!(ProjectFolders::read(&projects).parents["alpha"], "gamma");

    let start = restored.origin + point(px(30.), px(16.));
    let bottom = cx.update(|_, app| library.read(app).project_scroll.bounds().bottom());
    let root = point(start.x, bottom - px(5.));
    cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_move(root, MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    let root_slot = cx.debug_bounds("project-folder-root-drop-slot").unwrap();
    let root = root_slot.center();
    cx.simulate_mouse_move(root, MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    assert_eq!(
        cx.debug_bounds("project-folder-root-drop-slot"),
        Some(root_slot)
    );
    let held = cx.debug_bounds("project-folder-card/alpha").unwrap();
    cx.simulate_mouse_up(root, MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("project-folder-root-drop-slot").is_none());
    let released = cx.debug_bounds("project-folder-card/alpha").unwrap();
    assert!((released.origin - held.origin).magnitude() <= 1.);
    assert!(
        (released.size.width - held.size.width).abs() <= px(1.),
        "released width {:?}, held width {:?}, slot width {:?}",
        released.size.width,
        held.size.width,
        root_slot.size.width
    );
    advance(cx, Duration::from_secs(1));
    let promoted = cx.debug_bounds("project-folder-card/alpha").unwrap();
    assert!(
        (promoted.origin - root_slot.origin).magnitude() <= 1.,
        "promoted origin {:?}, slot origin {:?}",
        promoted.origin,
        root_slot.origin
    );
    assert!((promoted.size.width - root_slot.size.width).abs() <= px(1.));
    let saved = ProjectFolders::read(&projects);
    assert!(!saved.parents.contains_key("alpha"));
    assert_eq!(saved.parents["child"], "alpha");

    let alpha = cx.debug_bounds("project-folder-card/alpha").unwrap();
    let edge = point(alpha.center().x, alpha.top() + px(3.));
    let beta = center(cx, "project-folder-beta");
    cx.simulate_mouse_down(beta, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_move(edge, MouseButton::Left, Modifiers::none());
    advance(cx, Duration::from_secs(1));
    let body = cx.debug_bounds("project-folder-body/alpha").unwrap();
    let target = point(body.left() + px(4.), body.center().y);
    cx.simulate_mouse_move(target, MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("folder-nesting-target/alpha").is_some());
    cx.simulate_mouse_up(target, MouseButton::Left, Modifiers::none());
    assert_eq!(ProjectFolders::read(&projects).parents["beta"], "alpha");

    advance(cx, Duration::from_secs(1));
    let (gamma, beta) = cx.update(|_, app| {
        let headers = library.read(app).catalog.folder_headers.borrow();
        (headers["gamma"].center(), headers["beta"].center())
    });
    cx.simulate_mouse_down(gamma, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_move(beta, MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("folder-nesting-target/alpha").is_none());
    cx.simulate_mouse_up(beta, MouseButton::Left, Modifiers::none());
    assert!(
        !ProjectFolders::read(&projects)
            .parents
            .contains_key("gamma")
    );
}

#[gpui::test]
fn project_folder_and_project_stay_aligned_during_collapse(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let member = create_project(&projects, "Paper in a folder").unwrap();
    let following = create_project(&projects, "Following project").unwrap();
    save_catalog(
        &ProjectFolders::path(&projects),
        &ProjectFolders {
            names: BTreeMap::from([
                ("papers".into(), "Papers".into()),
                ("research".into(), "Research".into()),
                ("archive".into(), "Z Archive".into()),
            ]),
            parents: BTreeMap::from([("papers".into(), "research".into())]),
            members: BTreeMap::from([(member.id.clone(), "papers".into())]),
            ..Default::default()
        },
    )
    .unwrap();
    cx.update(initialize_app);
    let (library, cx) = crate::test_support::mount_library(cx, projects);
    cx.run_until_parked();
    cx.update(|_, app| {
        library.update(app, |view, cx| {
            view.catalog.expanded_folders.insert("research".into());
            view.catalog.expanded_folders.insert("papers".into());
            cx.notify();
        })
    });

    for grid in [false, true] {
        cx.update(|_, app| {
            app.set_reduce_motion(false);
            library.update(app, |view, cx| {
                view.set_library_grid(grid, cx);
                view.catalog.expanded_folders.insert("papers".into());
                view.catalog.folder_motion_scope = Some(None);
                cx.notify();
            });
        });
        cx.refresh().unwrap();
        advance(cx, LAYOUT_DURATION);

        let positions = |cx: &mut VisualTestContext| {
            let folder = cx
                .debug_bounds("project-folder-card/archive")
                .unwrap()
                .top();
            let project = cx.update(|window, _| window.find(following.id.clone()).bounds().top());
            (folder, project)
        };
        let (open_folder, open_project) = positions(cx);
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.catalog.expanded_folders.remove("papers");
                view.start_project_folder_slide("papers", false, window, cx);
                cx.notify();
            });
        });
        cx.refresh().unwrap();
        advance(cx, LAYOUT_DURATION / 2);
        let (closing_folder, closing_project) = positions(cx);
        assert!(closing_project < open_project);
        assert!(
            ((open_folder - closing_folder) - (open_project - closing_project)).abs() <= px(1.)
        );
        advance(cx, LAYOUT_DURATION);
    }
}

#[gpui::test]
fn project_folder_disclosure_animates_list_and_grid(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let member = create_project(&projects, "Paper in a folder").unwrap();
    let following = create_project(&projects, "Following project").unwrap();
    save_catalog(
        &ProjectFolders::path(&projects),
        &ProjectFolders {
            names: BTreeMap::from([
                ("papers".into(), "Papers".into()),
                ("research".into(), "Research".into()),
            ]),
            parents: BTreeMap::from([("papers".into(), "research".into())]),
            members: BTreeMap::from([(member.id.clone(), "papers".into())]),
            ..Default::default()
        },
    )
    .unwrap();
    cx.update(initialize_app);
    let (library, cx) = crate::test_support::mount_library(cx, projects);
    cx.run_until_parked();
    cx.update(|_, app| {
        library.update(app, |view, cx| {
            view.catalog.expanded_folders.insert("research".into());
            cx.notify();
        })
    });

    for grid in [false, true] {
        cx.update(|_, app| {
            app.set_reduce_motion(false);
            library.update(app, |view, cx| view.set_library_grid(grid, cx));
        });
        cx.refresh().unwrap();
        let toggle = cx.update(|window, _| window.find("project-folder-papers").bounds().origin)
            + point(px(30.), px(16.));
        let body = "project-folder-body/papers";
        let following_top = |cx: &mut VisualTestContext| {
            cx.update(|window, _| window.find(following.id.clone()).bounds().top())
        };
        let closed_top = following_top(cx);

        cx.simulate_click(toggle, Modifiers::none());
        cx.refresh().unwrap();
        assert_eq!(cx.debug_bounds(body).unwrap().size.height, px(0.));
        advance(cx, LAYOUT_DURATION / 2);
        let opening_top = following_top(cx);
        assert!(opening_top > closed_top);
        let opening_height = cx.debug_bounds(body).unwrap().size.height;
        let parent_toggle = cx
            .debug_bounds("project-folder-card/research")
            .unwrap()
            .origin
            + point(px(30.), px(16.));
        cx.simulate_click(parent_toggle, Modifiers::none());
        cx.refresh().unwrap();
        assert_eq!(cx.debug_bounds(body).unwrap().size.height, opening_height);
        let parent_body = "project-folder-body/research";
        let parent_height = cx.debug_bounds(parent_body).unwrap().size.height;
        advance(cx, LAYOUT_DURATION / 8);
        assert!(cx.debug_bounds(parent_body).unwrap().size.height < parent_height);
        advance(cx, LAYOUT_DURATION / 8);
        let expected = parent_height * (1. - crate::workspace_motion::layout_ease(0.25));
        assert!((cx.debug_bounds(parent_body).unwrap().size.height - expected).abs() <= px(1.));
        let opening_height = cx.debug_bounds(body).unwrap().size.height;
        cx.simulate_click(parent_toggle, Modifiers::none());
        cx.refresh().unwrap();
        assert_eq!(cx.debug_bounds(body).unwrap().size.height, opening_height);
        advance(cx, LAYOUT_DURATION);
        let open_top = following_top(cx);
        assert!(open_top > opening_top);

        cx.simulate_click(toggle, Modifiers::none());
        cx.refresh().unwrap();
        assert!((following_top(cx) - open_top).abs() <= px(1.));
        cx.update(|window, _| {
            assert!(
                !gpui::base::test_support::snapshots(window)
                    .iter()
                    .any(|node| node.label() == Some("Open Paper in a folder"))
            );
        });
        advance(cx, LAYOUT_DURATION / 2);
        let closing_top = following_top(cx);
        assert!(closed_top < closing_top && closing_top < open_top);
        cx.simulate_click(toggle, Modifiers::none());
        cx.refresh().unwrap();
        assert!((following_top(cx) - closing_top).abs() <= px(1.));
        advance(cx, LAYOUT_DURATION);
        assert_eq!(following_top(cx), open_top);

        cx.update(|_, app| app.set_reduce_motion(true));
        cx.simulate_click(toggle, Modifiers::none());
        cx.refresh().unwrap();
        assert!(cx.debug_bounds(body).is_none());
        assert_eq!(following_top(cx), closed_top);

        cx.update(|_, app| app.set_reduce_motion(false));
        cx.simulate_click(toggle, Modifiers::none());
        cx.refresh().unwrap();
        assert_eq!(cx.debug_bounds(body).unwrap().size.height, px(0.));
        cx.update(|window, app| {
            let focus = library.read(app).project_focus[&following.id].open.clone();
            window.focus(&focus, app);
        });
        cx.refresh().unwrap();
        cx.simulate_keystrokes("shift-tab");
        cx.refresh().unwrap();
        cx.update(|window, app| {
            assert!(
                library.read(app).project_focus[&member.id]
                    .open
                    .contains_focused(window, app)
            );
        });
        assert_eq!(following_top(cx), open_top);

        cx.update(|_, app| app.set_reduce_motion(true));
        cx.simulate_click(toggle, Modifiers::none());
        cx.refresh().unwrap();
        assert!(cx.debug_bounds(body).is_none());
    }

    cx.update(|_, app| app.set_reduce_motion(false));
    let toggle = cx.update(|window, _| window.find("project-folder-papers").bounds().origin)
        + point(px(30.), px(16.));
    cx.simulate_click(toggle, Modifiers::none());
    cx.refresh().unwrap();
    advance(cx, LAYOUT_DURATION / 8);
    let following_bounds = |cx: &mut VisualTestContext| {
        cx.update(|window, _| window.find(following.id.clone()).bounds())
    };
    let row = following_bounds(cx);
    let hit = point(row.center().x, row.top() + px(6.));
    cx.simulate_mouse_down(hit, MouseButton::Left, Modifiers::none());
    advance(cx, LAYOUT_DURATION);
    assert_eq!(following_bounds(cx), row);
    cx.simulate_mouse_up(
        point(px(-5.), px(-5.)),
        MouseButton::Left,
        Modifiers::none(),
    );
    advance(cx, LAYOUT_DURATION / 8);
    let row = following_bounds(cx);
    assert!(row.top() > hit.y);

    let hit = point(row.center().x, row.top() + px(6.));
    cx.simulate_mouse_down(hit, MouseButton::Left, Modifiers::none());
    advance(cx, LAYOUT_DURATION);
    assert_eq!(following_bounds(cx), row);
    cx.simulate_mouse_up(hit, MouseButton::Left, Modifiers::none());
    cx.run_until_parked();
    cx.update(|_, app| {
        assert_eq!(
            library.read(app).selection.as_ref().unwrap().project.id,
            following.id
        )
    });
}

#[gpui::test]
fn project_menu_moves_project_out_of_nested_folder(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let project = create_project(&projects, "Paper").unwrap();
    cx.update(|app| {
        initialize_app(app);
        app.set_reduce_motion(true);
    });
    let (_, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| {
            let mut library = Library::new(projects.clone(), window, cx);
            assert!(library.update_project_folders(window, cx, |folders| {
                folders.names.insert("research".into(), "Research".into());
                folders.names.insert("drafts".into(), "Drafts".into());
                folders.parents.insert("drafts".into(), "research".into());
            }));
            assert!(library.move_project_to_folder(&project.id, Some("drafts".into()), window, cx));
            library
        });
        Root::new(view, window, cx)
    });
    cx.run_until_parked();
    cx.refresh().unwrap();
    let actions = cx.debug_bounds("project-actions-toggle").unwrap();
    cx.update(|window, app| window.simulate_mouse_move(actions.center(), app));
    cx.refresh().unwrap();
    cx.simulate_click(actions.center(), gpui::Modifiers::none());
    cx.refresh().unwrap();
    let move_out = cx.debug_bounds("Move out of folder").unwrap();
    cx.simulate_click(move_out.center(), gpui::Modifiers::none());
    cx.refresh().unwrap();

    let stored = ProjectFolders::read(&projects);
    assert!(!stored.members.contains_key(&project.id));
    assert_eq!(stored.parents["drafts"], "research");
    assert_eq!(list_projects(&projects).unwrap().len(), 1);
}

#[gpui::test]
fn project_drag_tracks_the_cursor_and_lands_in_a_folder(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let project = create_project(&projects, "Draft").unwrap();
    cx.update(initialize_app);
    let (library, cx) = crate::test_support::mount_library(cx, projects.clone());
    cx.run_until_parked();
    cx.update(|window, app| {
        library.update(app, |view, cx| {
            assert!(view.update_project_folders(window, cx, |folders| {
                folders.names.insert("drafts".into(), "Drafts".into());
                folders.names.insert("papers".into(), "Papers".into());
                folders.members.insert(project.id.clone(), "drafts".into());
            }));
            view.catalog.expanded_folders.insert("drafts".into());
        });
    });
    cx.refresh().unwrap();

    let row = cx.update(|window, _| window.find(project.id.clone()).bounds());
    let start = point(row.left() + px(40.), row.center().y);
    let pickup = start + point(px(12.), px(0.));
    let folder = cx.update(|_, app| library.read(app).catalog.folder_headers.borrow()["papers"]);
    let source = cx.debug_bounds("project-folder-card/drafts").unwrap();
    assert!(cx.debug_bounds("project-folder-body/papers").is_none());
    let target = point(folder.left() + px(90.), folder.center().y);
    cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_move(pickup, MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("project-drop-slot").is_none());
    let lifted = cx.debug_bounds("project-drag-card").unwrap();
    assert!(lifted.size.width < px(180.));
    assert!((lifted.origin - pickup).magnitude() < 1.);

    advance(cx, Duration::from_millis(75));
    let held = cx.debug_bounds("project-drag-card").unwrap();
    assert!(held.size.width > lifted.size.width && held.size.width < px(180.));
    cx.simulate_mouse_move(target, MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    let over_folder = cx.debug_bounds("project-drag-card").unwrap();
    assert!((over_folder.origin - target - (held.origin - pickup)).magnitude() < 1.);

    let body = cx.debug_bounds("project-folder-body/papers").unwrap();
    assert_eq!(body.size.height, px(0.));
    assert!(
        cx.debug_bounds("project-folder-card/drafts")
            .unwrap()
            .size
            .height
            < source.size.height
    );
    assert_eq!(
        ProjectFolders::read(&projects).members[&project.id],
        "drafts"
    );
    advance(cx, Duration::from_millis(50));
    let preview_body = cx.debug_bounds("project-folder-body/papers").unwrap();
    let slot = cx.debug_bounds("project-drop-slot").unwrap();
    assert!(preview_body.size.height > body.size.height);
    assert!(preview_body.size.height < slot.size.height);
    let released = cx.debug_bounds("project-drag-card").unwrap();
    cx.simulate_mouse_up(target, MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    let landed = cx.debug_bounds("project-drag-card").unwrap();
    assert!((landed.origin - released.origin).magnitude() <= 1.);
    assert_eq!(landed.size, released.size);
    let opening = cx.debug_bounds("project-folder-body/papers").unwrap();
    assert!((opening.size.height - preview_body.size.height).abs() <= px(1.));
    assert_eq!(
        ProjectFolders::read(&projects).members[&project.id],
        "papers"
    );
    advance(cx, Duration::from_millis(90));
    let landing = cx.debug_bounds("project-drag-card").unwrap();
    assert!(landing.size.width > released.size.width);
    assert!(landing.size.width < slot.size.width);
    assert!(
        cx.debug_bounds("project-folder-body/papers")
            .unwrap()
            .size
            .height
            > opening.size.height
    );
    assert!(
        (landing.center() - slot.center()).magnitude()
            < (released.center() - slot.center()).magnitude()
    );
    cx.executor().advance_clock(Duration::from_millis(135));
    cx.simulate_resize(gpui::size(px(1000.), px(900.)));
    cx.refresh().unwrap();
    let landing = cx.debug_bounds("project-drag-card").unwrap();
    let resized_slot = cx.debug_bounds("project-drop-slot").unwrap();
    assert_ne!(resized_slot.size.width, slot.size.width);
    assert!((landing.origin - resized_slot.origin).magnitude() < 1.);
    assert!((landing.size.width - resized_slot.size.width).abs() < px(1.));
    assert!((landing.size.height - resized_slot.size.height).abs() < px(1.));
    advance(cx, Duration::from_millis(25));
    assert!(cx.debug_bounds("project-drag-card").is_none());
    assert!(cx.debug_bounds("project-drop-slot").is_none());

    let row = cx.update(|window, _| window.find(project.id.clone()).bounds());
    let start = point(row.left() + px(40.), row.center().y);
    cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_move(
        start + point(px(12.), px(0.)),
        MouseButton::Left,
        Modifiers::none(),
    );
    cx.refresh().unwrap();
    let folder = cx.debug_bounds("project-folder-card/papers").unwrap();
    let outside = point(folder.left() + px(90.), folder.bottom() + px(20.));
    assert!(cx.debug_bounds("project-drag-card").unwrap().size.width < px(180.));
    cx.update(|_, app| app.set_reduce_motion(true));
    cx.refresh().unwrap();
    assert_eq!(
        cx.debug_bounds("project-drag-card").unwrap().size.width,
        px(180.)
    );
    cx.update(|_, app| app.set_reduce_motion(false));
    cx.simulate_mouse_move(outside, MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    let smaller = cx.debug_bounds("project-folder-card/papers").unwrap();
    let slot = cx.debug_bounds("project-drop-slot").unwrap();
    assert!(smaller.size.height < folder.size.height);
    assert!(slot.top() >= smaller.bottom());
    assert_eq!(
        ProjectFolders::read(&projects).members[&project.id],
        "papers"
    );

    let root = slot.center();
    cx.simulate_mouse_move(root, MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    assert_eq!(cx.debug_bounds("project-drop-slot"), Some(slot));
    let held = cx.debug_bounds("project-drag-card").unwrap();
    assert_eq!(held.size.width, px(180.));

    cx.simulate_mouse_up(root, MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    assert_eq!(cx.debug_bounds("project-drag-card"), Some(held));
    assert!(
        !ProjectFolders::read(&projects)
            .members
            .contains_key(&project.id)
    );
    advance(cx, Duration::from_millis(90));
    let landing = cx.debug_bounds("project-drag-card").unwrap();
    assert!(landing.size.width > held.size.width);
    assert!(landing.size.width < slot.size.width);
    assert!((landing.center() - root).magnitude() < (held.center() - root).magnitude());
    advance(cx, Duration::from_millis(160));
    assert!(cx.debug_bounds("project-drag-card").is_none());
    assert!(cx.debug_bounds("project-drop-slot").is_none());
}

#[gpui::test]
fn project_hover_reverses_a_closing_folder(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let moving = create_project(&projects, "Draft").unwrap();
    let resident = create_project(&projects, "Paper").unwrap();
    cx.update(initialize_app);
    let (_, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| {
            let mut view = Library::new(projects.clone(), window, cx);
            assert!(view.update_project_folders(window, cx, |folders| {
                folders.names.insert("papers".into(), "Papers".into());
                folders.members.insert(resident.id.clone(), "papers".into());
            }));
            view.catalog.expanded_folders.insert("papers".into());
            view
        });
        Root::new(view, window, cx)
    });
    cx.run_until_parked();

    let full = cx.debug_bounds("project-folder-body/papers").unwrap();
    let header = cx.debug_bounds("project-folder-toggle").unwrap();
    cx.simulate_click(header.center(), Modifiers::none());
    advance(cx, LAYOUT_DURATION / 4);
    let closing = cx.debug_bounds("project-folder-body/papers").unwrap();
    assert!(closing.size.height > px(0.) && closing.size.height < full.size.height);

    let row = cx.update(|window, _| window.find(moving.id.clone()).bounds());
    let start = point(row.left() + px(40.), row.center().y);
    cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_move(
        start + point(px(12.), px(0.)),
        MouseButton::Left,
        Modifiers::none(),
    );
    cx.simulate_mouse_move(header.center(), MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    let reversed = cx.debug_bounds("project-folder-body/papers").unwrap();
    assert!((reversed.size.height - closing.size.height).abs() <= px(1.));
    advance(cx, LAYOUT_DURATION / 4);
    let opening = cx.debug_bounds("project-folder-body/papers").unwrap();
    assert!(opening.size.height > reversed.size.height);
    cx.simulate_keystrokes("escape");
    cx.refresh().unwrap();
    assert!(!cx.update(|_, app| app.has_active_drag()));
    let returning = cx.debug_bounds("project-folder-body/papers").unwrap();
    assert!((returning.size.height - opening.size.height).abs() <= px(1.));
    advance(cx, LAYOUT_DURATION / 4);
    let closing = cx.debug_bounds("project-folder-body/papers").unwrap();
    assert!(closing.size.height < returning.size.height);
    cx.simulate_mouse_up(header.center(), MouseButton::Left, Modifiers::none());
    advance(cx, Duration::from_secs(1));
    assert!(cx.debug_bounds("project-folder-body/papers").is_none());
    assert!(
        !ProjectFolders::read(&projects)
            .members
            .contains_key(&moving.id)
    );
}

#[gpui::test]
fn grid_project_drop_stays_in_the_previewed_folder_after_the_source_shrinks(
    cx: &mut TestAppContext,
) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let moving = create_project(&projects, "Draft").unwrap();
    let resident = create_project(&projects, "Paper").unwrap();
    cx.update(initialize_app);
    let (_, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| {
            let mut view = Library::new(projects.clone(), window, cx);
            view.set_library_grid(true, cx);
            assert!(view.update_project_folders(window, cx, |folders| {
                folders.names.insert("drafts".into(), "Drafts".into());
                folders.names.insert("papers".into(), "Papers".into());
                folders.members.insert(moving.id.clone(), "drafts".into());
                folders.members.insert(resident.id.clone(), "papers".into());
            }));
            view.catalog
                .expanded_folders
                .extend(["drafts".into(), "papers".into()]);
            view
        });
        Root::new(view, window, cx)
    });
    cx.run_until_parked();
    cx.refresh().unwrap();

    let row = cx.update(|window, _| window.find(moving.id.clone()).bounds());
    let papers = cx.debug_bounds("project-folder-card/papers").unwrap();
    let target = point(papers.left() + px(90.), papers.bottom() - px(20.));
    cx.simulate_mouse_down(row.center(), MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_move(
        row.center() + point(px(15.), px(0.)),
        MouseButton::Left,
        Modifiers::none(),
    );
    cx.simulate_mouse_move(target, MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    let folder = cx.debug_bounds("project-folder-card/papers").unwrap();
    assert!(!folder.contains(&target));
    let slot = cx.debug_bounds("project-drop-slot").unwrap();
    assert!(folder.contains(&slot.center()));

    let release = target + point(px(0.), px(4.));
    cx.simulate_mouse_move(release, MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    assert_eq!(cx.debug_bounds("project-drop-slot"), Some(slot));
    let held = cx.debug_bounds("project-drag-card").unwrap();
    cx.simulate_mouse_up(release, MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    let released = cx.debug_bounds("project-drag-card").unwrap();
    assert!((released.origin - held.origin).magnitude() <= 1.);
    assert_eq!(released.size, held.size);
    assert_eq!(
        ProjectFolders::read(&projects).members[&moving.id],
        "papers"
    );

    advance(cx, Duration::from_millis(90));
    let expanding = cx.debug_bounds("project-drag-card").unwrap();
    assert!(expanding.size.height > held.size.height);
    assert!(expanding.size.height < slot.size.height);
    advance(cx, Duration::from_millis(160));
    assert!(cx.debug_bounds("project-drag-card").is_none());
    let row = cx.update(|window, _| window.find(moving.id.clone()).bounds());
    assert!((row.origin - slot.origin).magnitude() <= 1.);
    assert_eq!(row.size, slot.size);
}

#[gpui::test]
fn project_folders_group_multiple_projects_without_moving_their_files(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let first = create_project(&projects, "First").unwrap();
    let second = create_project(&projects, "Second").unwrap();
    cx.update(|app| {
        initialize_app(app);
        app.set_reduce_motion(true);
    });
    let (library, cx) = crate::test_support::mount_library(cx, projects.clone());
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
    for grid in [true, false] {
        cx.update(|_, app| library.update(app, |view, cx| view.set_library_grid(grid, cx)));
        cx.refresh().unwrap();
        let toggle = cx.debug_bounds("project-folder-toggle").unwrap();
        let actions = cx.debug_bounds("project-folder-actions").unwrap();
        assert!(actions.left() >= toggle.right());
        assert!(toggle.contains(&gpui::point(toggle.center().x, actions.center().y)));
        cx.update(|window, app| {
            let panel = window.find("project-folder-papers").bounds();
            for project in [&first, &second] {
                let child = window.find(project.id.clone()).bounds();
                assert!(child.left() >= panel.left() + px(16.));
                assert!(child.top() >= toggle.bottom());
                assert!(child.right() <= panel.right());
                assert!(child.bottom() <= panel.bottom());
            }
            let rail = Hsla::from(rgb(Palette::for_theme(app).focus)).opacity(0.55);
            assert!(!window.painted_quads().iter().any(|quad| {
                quad.border_color == rail
                    && quad.border_widths.left == px(2.).scale(window.scale_factor())
            }));
        });
    }
    let toggle = cx.debug_bounds("project-folder-toggle").unwrap();
    cx.simulate_click(toggle.center(), gpui::Modifiers::none());
    cx.refresh().unwrap();
    cx.update(|_, app| assert!(library.read(app).catalog.expanded_folders.is_empty()));
    let stored = ProjectFolders::read(&projects);
    assert_eq!(stored.names["papers"], "Papers");
    assert_eq!(stored.members[&first.id], "papers");
    assert_eq!(stored.members[&second.id], "papers");

    let actions = cx.debug_bounds("project-folder-actions").unwrap();
    cx.simulate_click(actions.center(), gpui::Modifiers::none());
    cx.refresh().unwrap();
    cx.simulate_keystrokes("down enter");
    cx.run_until_parked();
    cx.update(|window, app| {
        assert!(window.has_active_dialog(app));
        assert!(library.read(app).catalog.expanded_folders.is_empty());
    });
    cx.simulate_keystrokes(if cfg!(target_os = "macos") {
        "cmd-a"
    } else {
        "ctrl-a"
    });
    cx.simulate_input("Research");
    cx.simulate_keystrokes("enter");
    assert_eq!(ProjectFolders::read(&projects).names["papers"], "Research");

    cx.refresh().unwrap();
    let actions = cx.debug_bounds("project-folder-actions").unwrap();
    cx.simulate_click(actions.center(), gpui::Modifiers::none());
    cx.refresh().unwrap();
    cx.simulate_keystrokes("down down down enter");
    cx.simulate_input("Experiments");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    let stored = ProjectFolders::read(&projects);
    let child = stored
        .names
        .iter()
        .find(|(_, name)| *name == "Experiments")
        .unwrap()
        .0
        .clone();
    assert_eq!(stored.parents[&child], "papers");
    cx.update(|_, app| {
        assert!(
            library
                .read(app)
                .catalog
                .expanded_folders
                .contains("papers")
        );
    });
    cx.refresh().unwrap();
    let parent = cx.update(|window, _| window.find("project-folder-papers").bounds());
    cx.simulate_click(
        parent.origin + point(px(30.), px(16.)),
        gpui::Modifiers::none(),
    );

    cx.update(|window, app| {
        library.update(app, |view, cx| {
            assert!(view.move_project_to_folder(&first.id, None, window, cx));
        });
    });
    cx.refresh().unwrap();
    let actions = cx.debug_bounds("project-folder-actions").unwrap();
    cx.simulate_click(actions.center(), gpui::Modifiers::none());
    cx.refresh().unwrap();
    cx.simulate_keystrokes("down down enter");
    cx.refresh().unwrap();
    cx.update(|window, app| {
        window.dispatch_action(
            Box::new(gpui_component::dialog::Confirm { secondary: false }),
            app,
        );
    });
    cx.run_until_parked();
    let stored = ProjectFolders::read(&projects);
    assert_eq!(stored.names.len(), 1);
    assert_eq!(stored.names[&child], "Experiments");
    assert!(stored.parents.is_empty());
    assert!(stored.members.is_empty());
    assert_eq!(list_projects(&projects).unwrap().len(), 2);
}

#[test]
fn project_folders_read_falls_back_when_the_file_is_oversized() {
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    std::fs::create_dir_all(&projects).unwrap();
    let path = ProjectFolders::path(&projects);
    std::fs::write(&path, vec![b'x'; (MAX_PROJECT_FOLDERS_BYTES + 1) as usize]).unwrap();
    assert!(ProjectFolders::read(&projects).names.is_empty());
    // A valid object followed by trailing content past the limit is also
    // oversized, not a truncated-but-valid read.
    let mut padded =
        br#"{"names":{"folder-a":"Research"},"members":{},"order":[],"parents":{}}"#.to_vec();
    padded.resize((MAX_PROJECT_FOLDERS_BYTES + 1) as usize, b' ');
    std::fs::write(&path, &padded).unwrap();
    assert!(ProjectFolders::read(&projects).names.is_empty());
    std::fs::write(
        &path,
        r#"{"names":{"folder-a":"Research"},"members":{},"order":[],"parents":{}}"#,
    )
    .unwrap();
    assert_eq!(ProjectFolders::read(&projects).names.len(), 1);
}
