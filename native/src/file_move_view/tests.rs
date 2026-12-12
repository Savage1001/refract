use super::*;
use crate::initialize_app;
use gpui::{Focusable, Modifiers, TestAppContext};
use gpui_component::{Root, input::Position};
use refract_native::{create_project, list_projects};
use std::fs;

#[test]
fn moving_a_folder_keeps_its_order_over_a_deleted_destinations_order() {
    let profile = tempfile::tempdir().unwrap();
    let mut order = FileOrder::load(profile.path(), "paper");
    order.siblings.extend([
        (
            ProjectFilePath::new("draft").unwrap(),
            vec!["b.tex".into(), "a.tex".into()],
        ),
        (
            ProjectFilePath::new("archive/draft").unwrap(),
            vec!["a.tex".into(), "b.tex".into()],
        ),
        (
            ProjectFilePath::new("archive/draft/old").unwrap(),
            vec!["stale.tex".into()],
        ),
    ]);
    let entry = ProjectEntryMove::new("draft", "archive/draft", ProjectEntryKind::Folder).unwrap();
    order.remap(&entry, None).unwrap();
    let saved = FileOrder::load(profile.path(), "paper");
    assert_eq!(saved.siblings["archive/draft"], ["b.tex", "a.tex"]);
    assert!(!saved.siblings.contains_key("archive/draft/old"));
    assert!(!saved.siblings.contains_key("draft"));
}

#[test]
fn file_order_load_falls_back_when_the_file_is_oversized() {
    let profile = tempfile::tempdir().unwrap();
    let folder = profile.path().join(".file-order");
    fs::create_dir_all(&folder).unwrap();
    let path = folder.join("paper.json");
    fs::write(&path, vec![b'x'; (MAX_FILE_ORDER_BYTES + 1) as usize]).unwrap();
    assert!(FileOrder::load(profile.path(), "paper").siblings.is_empty());
    fs::write(&path, r#"{"":["b.tex","a.tex"]}"#).unwrap();
    let order = FileOrder::load(profile.path(), "paper");
    assert_eq!(order.siblings[&ProjectFilePath::ROOT], ["b.tex", "a.tex"]);
}

#[gpui::test]
fn moving_a_file_remaps_a_comment_tab_opened_during_the_move(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    use gpui::EntityInputHandler as _;
    use refract_native::comments::{CommentSelection, CommentUpdate, update_comments};

    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let project = create_project(&projects, "Paper").unwrap();
    let folder = projects.join(&project.id);
    fs::write(folder.join("notes.tex"), "Move this source").unwrap();
    fs::create_dir(folder.join("archive")).unwrap();
    let name = if folder.join("NOTES.tex").is_file() {
        "NOTES.tex"
    } else {
        "notes.tex"
    };
    let comments = update_comments(
        &projects,
        &project,
        CommentUpdate::Create {
            file: name.into(),
            text: "Review".into(),
            selection: Some(CommentSelection {
                quote: "this".into(),
                range: 5..9,
            }),
        },
    )
    .unwrap();
    cx.update(initialize_app);
    let (library, cx) = crate::test_support::mount_library(cx, projects.clone());
    cx.update(|window, app| {
        library.update(app, |view, cx| {
            view.open_project(project, window, cx);
            view.selection.as_mut().unwrap().comments = Some(Ok(comments.clone()));
        })
    });
    cx.run_until_parked();
    cx.update(|window, app| {
        library.update(app, |view, cx| {
            let entry =
                ProjectEntryMove::new("notes.tex", "archive/notes.tex", ProjectEntryKind::File)
                    .unwrap();
            let drop = EntryDrop {
                bounds: Bounds::default(),
                landing: None,
            };
            view.start_entry_move(entry, Some(drop), window, cx)
                .unwrap();
            view.open_comment(&comments[0].id, window, cx);
            assert_eq!(view.selection.as_ref().unwrap().file.as_deref(), Some(name));
        })
    });
    cx.run_until_parked();
    cx.update(|window, app| {
        let selection = library.read(app).selection.as_ref().unwrap();
        assert_eq!(selection.file.as_deref(), Some("archive/notes.tex"));
        assert_eq!(
            selection.comments.as_ref().unwrap().as_ref().unwrap()[0].file,
            "archive/notes.tex"
        );
        let editor = selection.tabs[1].editor.as_ref().unwrap().as_ref().unwrap();
        assert_eq!(editor.state.read(app).value().as_ref(), "Move this source");
        let editor = editor.state.clone();
        editor.update(app, |editor, cx| {
            assert_eq!(
                editor.selected_text_range(false, window, cx).unwrap().range,
                5..5
            );
        });
    });
}

#[gpui::test]
fn dragging_file_tree_entries_moves_them_between_folders_and_root(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let project = create_project(&projects, "Paper").unwrap();
    let folder = projects.join(&project.id);
    fs::create_dir(folder.join("sections")).unwrap();
    fs::create_dir(folder.join("archive")).unwrap();
    fs::write(folder.join("sections/intro.tex"), "Introduction").unwrap();
    cx.update(|app| {
        initialize_app(app);
        app.set_reduce_motion(true);
    });
    let (library, cx) = crate::test_support::mount_library(cx, projects.clone());
    cx.update(|window, app| {
        library.update(app, |view, cx| {
            view.open_project(project.clone(), window, cx)
        });
    });
    cx.run_until_parked();
    cx.refresh().unwrap();

    let archive = cx.debug_bounds("tree/archive").unwrap().center();
    cx.simulate_click(archive, Modifiers::none());
    cx.refresh().unwrap();
    let sections = cx.debug_bounds("tree/sections").unwrap().center();
    let archive = cx.debug_bounds("tree/archive").unwrap().center();
    cx.simulate_mouse_down(sections, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_move(archive, MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    cx.simulate_mouse_up(archive, MouseButton::Left, Modifiers::none());
    cx.run_until_parked();
    cx.refresh().unwrap();
    assert!(folder.join("sections").is_dir());
    assert!(!folder.join("archive/sections").exists());
    let folder_row = cx.debug_bounds("tree/archive").unwrap().center();
    cx.simulate_click(folder_row, Modifiers::none());
    cx.refresh().unwrap();

    let start = cx.debug_bounds("tree/sections").unwrap().center();
    let end = cx.debug_bounds("tree/archive").unwrap().center();
    cx.simulate_mouse_down(start, gpui::MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_move(end, gpui::MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    cx.simulate_mouse_up(end, gpui::MouseButton::Left, Modifiers::none());
    cx.run_until_parked();
    cx.refresh().unwrap();
    assert!(!folder.join("sections").exists());
    assert_eq!(
        fs::read_to_string(folder.join("archive/sections/intro.tex")).unwrap(),
        "Introduction"
    );
    assert!(cx.debug_bounds("tree/archive/sections").is_some());

    let folder_row = cx.debug_bounds("tree/archive/sections").unwrap().center();
    cx.simulate_click(folder_row, Modifiers::none());
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("tree/archive/sections/intro.tex").is_none());

    let start = cx.debug_bounds("tree/main.tex").unwrap().center();
    let end = cx.debug_bounds("tree/archive/sections").unwrap().center();
    cx.simulate_mouse_down(start, gpui::MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_move(end, gpui::MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    cx.simulate_mouse_up(end, gpui::MouseButton::Left, Modifiers::none());
    cx.run_until_parked();
    cx.refresh().unwrap();
    assert!(!folder.join("main.tex").exists());
    assert!(folder.join("archive/sections/main.tex").is_file());
    assert!(cx.debug_bounds("tree/archive/sections/main.tex").is_some());

    for (path, selector) in [
        (
            "archive/sections/main.tex",
            "tree/archive/sections/main.tex",
        ),
        ("archive/sections", "tree/archive/sections"),
    ] {
        let start = cx.debug_bounds(selector).unwrap().center();
        let end = cx.debug_bounds("file-tree-background").unwrap().center();
        cx.simulate_mouse_down(start, gpui::MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(end, gpui::MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(
            end + point(px(1.), px(0.)),
            MouseButton::Left,
            Modifiers::none(),
        );
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("file-tree-root-slot").is_some());
        cx.simulate_mouse_up(end, gpui::MouseButton::Left, Modifiers::none());
        cx.run_until_parked();
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("file-tree-root-slot").is_none());
        assert!(!folder.join(path).exists());
    }
    assert!(folder.join("main.tex").is_file());
    assert!(folder.join("sections/intro.tex").is_file());
    assert_eq!(list_projects(&projects).unwrap()[0].root_file(), "main.tex");
    for reopen in [false, true] {
        if reopen {
            cx.update(|window, app| {
                library.update(app, |view, cx| {
                    view.open_project(project.clone(), window, cx)
                });
            });
            cx.run_until_parked();
            cx.refresh().unwrap();
        }
        assert!(
            cx.debug_bounds("tree/archive").unwrap().top()
                < cx.debug_bounds("tree/main.tex").unwrap().top()
        );
        assert!(
            cx.debug_bounds("tree/main.tex").unwrap().top()
                < cx.debug_bounds("tree/sections").unwrap().top()
        );
    }
}

#[gpui::test]
fn dragging_folder_edges_reorders_siblings_and_saves_order(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let project = create_project(&projects, "Paper").unwrap();
    let folder = projects.join(&project.id);
    fs::create_dir(folder.join("archive")).unwrap();
    fs::create_dir(folder.join("sections")).unwrap();
    cx.update(|app| {
        initialize_app(app);
        app.set_reduce_motion(true);
    });
    let (_, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| Library::new(projects.clone(), window, cx));
        view.update(cx, |view, cx| {
            view.open_project(project.clone(), window, cx)
        });
        Root::new(view, window, cx)
    });
    cx.run_until_parked();
    cx.refresh().unwrap();

    let start = cx.debug_bounds("tree/sections").unwrap().center();
    let archive = cx.debug_bounds("tree/archive").unwrap();
    let end = point(archive.center().x, archive.top() + px(3.));
    cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_move(end, MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("file-tree-reorder-gap").is_some());
    assert!(cx.debug_bounds("tree/archive").unwrap().top() > archive.top());
    assert_eq!(
        project_tree(&projects, &project).unwrap()[0].name,
        "archive"
    );
    let shifted_archive = cx.debug_bounds("tree/archive").unwrap().center();
    cx.simulate_mouse_move(shifted_archive, MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("file-tree-nesting/archive").is_some());
    cx.simulate_keystrokes("escape");
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("file-tree-reorder-gap").is_none());
    assert_eq!(
        cx.debug_bounds("tree/archive").unwrap().top(),
        archive.top()
    );

    cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_move(end, MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::none());
    cx.run_until_parked();
    cx.refresh().unwrap();
    assert!(
        cx.debug_bounds("tree/sections").unwrap().top()
            < cx.debug_bounds("tree/archive").unwrap().top()
    );
    assert!(folder.join("sections").is_dir());
    assert!(!folder.join("archive/sections").exists());
    let mut tree = project_tree(&projects, &project).unwrap();
    FileOrder::load(&projects, &project.id).apply(&ProjectFilePath::ROOT, &mut tree);
    assert_eq!(tree[0].name, "sections");
}

#[gpui::test]
fn file_drag_rearms_after_scroll_and_tree_change(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let project = create_project(&projects, "Paper").unwrap();
    let folder = projects.join(&project.id);
    fs::create_dir(folder.join("archive")).unwrap();
    fs::create_dir(folder.join("sections")).unwrap();
    cx.update(|app| {
        initialize_app(app);
        app.set_reduce_motion(true);
    });
    let (library, cx) = crate::test_support::mount_library(cx, projects.clone());
    cx.update(|window, app| {
        library.update(app, |view, cx| {
            view.open_project(project.clone(), window, cx)
        });
    });
    cx.run_until_parked();
    cx.refresh().unwrap();

    let start = cx.debug_bounds("tree/sections").unwrap().center();
    let archive = cx.debug_bounds("tree/archive").unwrap();
    let end = point(archive.center().x, archive.top() + px(3.));
    cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_move(end, MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("file-tree-reorder-gap").is_some());
    let pending = |cx: &mut gpui::VisualTestContext| {
        cx.update(|_, app| {
            library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .file_drag
                .as_ref()
                .is_some_and(|motion| motion.snapshot_pending())
        })
    };
    assert!(!pending(cx), "first drag frame should take the snapshot");

    cx.update(|window, app| {
        library.update(app, |view, cx| {
            view.handle_file_tree_scrolled(window, cx);
            assert!(
                view.selection
                    .as_ref()
                    .unwrap()
                    .file_drag
                    .as_ref()
                    .is_some_and(|motion| motion.snapshot_pending()),
                "scroll should re-arm the row snapshot"
            );
        });
    });
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("file-tree-reorder-gap").is_some());
    assert!(!pending(cx), "re-armed snapshot should be retaken once");

    cx.update(|_, app| {
        library.update(app, |view, cx| {
            view.selection
                .as_mut()
                .unwrap()
                .set_tree(project_tree(&projects, &project), cx);
            assert!(
                view.selection
                    .as_ref()
                    .unwrap()
                    .file_drag
                    .as_ref()
                    .is_some_and(|motion| motion.snapshot_pending()),
                "tree change should re-arm the row snapshot"
            );
        });
    });
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("file-tree-reorder-gap").is_some());
    assert!(!pending(cx));
    cx.update(|_, app| {
        let selection = library.read(app).selection.as_ref().unwrap();
        assert!(!selection.file_drag_measure_scheduled.get());
    });

    cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::none());
    cx.run_until_parked();
    cx.refresh().unwrap();
    assert!(
        cx.debug_bounds("tree/sections").unwrap().top()
            < cx.debug_bounds("tree/archive").unwrap().top()
    );
    cx.update(|_, app| {
        let selection = library.read(app).selection.as_ref().unwrap();
        let names: Vec<&str> = selection
            .tree
            .as_ref()
            .unwrap()
            .as_ref()
            .unwrap()
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        assert_eq!(selection.tree_root_names.as_ref(), names.as_slice());
    });

    for index in 0..79 {
        fs::create_dir(folder.join(format!("z-{index:02}"))).unwrap();
    }
    fs::create_dir(folder.join("z-destination")).unwrap();
    cx.update(|_, app| {
        library.update(app, |view, cx| {
            let selection = view.selection.as_mut().unwrap();
            selection
                .expanded_folders
                .insert(ProjectFilePath::new("z-destination").unwrap());
            selection.set_tree(project_tree(&projects, &project), cx);
        });
    });
    cx.refresh().unwrap();
    let start = cx.debug_bounds("tree/sections").unwrap().center();
    cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_move(
        point(start.x + px(25.), start.y),
        MouseButton::Left,
        Modifiers::none(),
    );
    cx.refresh().unwrap();
    assert!(!pending(cx));
    cx.update(|window, app| {
        let pane = library
            .read(app)
            .selection
            .as_ref()
            .unwrap()
            .file_tree
            .clone();
        pane.update(app, |pane, cx| {
            pane.reveal_row(&ProjectFilePath::new("z-destination").unwrap(), cx);
        });
        library.update(app, |view, cx| view.handle_file_tree_scrolled(window, cx));
    });
    cx.refresh().unwrap();
    assert!(!pending(cx));
    cx.update(|_, app| {
        let selection = library.read(app).selection.as_ref().unwrap();
        let motion = selection.file_drag.as_ref().unwrap();
        assert!(!motion.rows.contains_key(&motion.source));
        assert!(motion.rows.contains_key("z-destination"));
    });
    let destination = cx.debug_bounds("tree/z-destination").unwrap().center();
    cx.simulate_mouse_move(destination, MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    cx.simulate_mouse_up(destination, MouseButton::Left, Modifiers::none());
    cx.run_until_parked();
    assert!(folder.join("z-destination/sections").is_dir());
}

#[gpui::test]
fn tree_name_cache_follows_set_tree_and_in_place_reorder(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let project = create_project(&projects, "Paper").unwrap();
    let folder = projects.join(&project.id);
    fs::create_dir(folder.join("sections")).unwrap();
    fs::write(folder.join("sections/intro.tex"), "Introduction").unwrap();
    cx.update(initialize_app);
    let (library, cx) = crate::test_support::mount_library(cx, projects.clone());
    cx.update(|window, app| {
        library.update(app, |view, cx| {
            view.open_project(project.clone(), window, cx)
        });
    });
    cx.run_until_parked();
    cx.update(|_, app| {
        let selection = library.read(app).selection.as_ref().unwrap();
        assert!(!selection.tree_child_names["sections"].is_empty());
        assert_eq!(
            selection.tree_child_names["sections"].as_ref(),
            ["intro.tex".to_owned()].as_slice()
        );
        assert!(
            selection
                .tree_root_names
                .iter()
                .any(|name| name == "sections")
        );
    });

    fs::create_dir(folder.join("appendix")).unwrap();
    cx.update(|_, app| {
        library.update(app, |view, cx| {
            view.selection
                .as_mut()
                .unwrap()
                .set_tree(project_tree(&projects, &project), cx);
        });
    });
    cx.update(|_, app| {
        let selection = library.read(app).selection.as_ref().unwrap();
        assert!(
            selection
                .tree_root_names
                .iter()
                .any(|name| name == "appendix"),
            "set_tree should rebuild the root-name cache"
        );
    });

    cx.update(|_, app| {
        library.update(app, |view, _cx| {
            let selection = view.selection.as_mut().unwrap();
            selection.tree.as_mut().unwrap().as_mut().unwrap().reverse();
            selection.refresh_tree_name_cache();
        });
    });
    cx.update(|_, app| {
        let selection = library.read(app).selection.as_ref().unwrap();
        let names: Vec<String> = selection
            .tree
            .as_ref()
            .unwrap()
            .as_ref()
            .unwrap()
            .iter()
            .map(|entry| entry.name.clone())
            .collect();
        assert_eq!(selection.tree_root_names.as_ref(), names.as_slice());
    });
}

#[gpui::test]
fn tree_context_menu_restores_focus_and_dispatches_actions(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let project = create_project(&projects, "Paper").unwrap();
    fs::create_dir(projects.join(&project.id).join("sections")).unwrap();
    fs::create_dir(projects.join(&project.id).join("archive")).unwrap();
    cx.update(initialize_app);
    let (library, cx) = crate::test_support::mount_library(cx, projects.clone());
    cx.update(|window, app| {
        library.update(app, |view, cx| view.open_project(project, window, cx));
    });
    cx.run_until_parked();

    for (row_selector, actions_selector) in [
        ("tree/main.tex", "file-actions/main.tex"),
        ("tree/sections", "file-actions/sections"),
    ] {
        let row = cx.debug_bounds(row_selector).unwrap();
        let actions = cx.debug_bounds(actions_selector).unwrap();
        assert!((actions.center().y - row.center().y).abs() <= px(0.5));
    }

    let folder_row = cx.debug_bounds("tree/sections").unwrap();
    cx.simulate_click(folder_row.center(), Modifiers::none());
    cx.refresh().unwrap();
    let folder_row = cx.debug_bounds("tree/sections").unwrap();
    let folder_focus = cx.update(|window, app| window.focused(app).unwrap());
    cx.simulate_keystrokes("shift-f10");
    cx.update(|window, app| {
        let menu = library.read(app).entry_menu.as_ref().unwrap();
        assert_eq!(menu.path, "sections");
        assert_eq!(menu.position.x, folder_row.left());
        assert!((menu.position.y - folder_row.bottom()).abs() <= px(2.));
        assert!(menu.actions[0].1.is_focused(window));
    });
    assert!(cx.debug_bounds("entry-menu").is_some());
    cx.simulate_keystrokes("up");
    cx.update(|window, app| {
        let menu = library.read(app).entry_menu.as_ref().unwrap();
        assert!(menu.actions.last().unwrap().1.is_focused(window));
    });
    cx.simulate_keystrokes("down escape");
    cx.update(|window, app| {
        assert!(library.read(app).entry_menu.is_none());
        assert!(folder_focus.is_focused(window));
    });
    cx.simulate_keystrokes("menu down enter");
    cx.update(|window, app| {
        let view = library.read(app);
        assert!(view.entry_menu.is_none());
        let draft = view.move_draft.as_ref().unwrap();
        assert_eq!(draft.source, "sections");
        assert!(window.has_active_dialog(app));
    });
    cx.simulate_keystrokes("escape");

    let file_row = cx.debug_bounds("tree/main.tex").unwrap();
    cx.simulate_mouse_down(file_row.center(), MouseButton::Right, Modifiers::none());
    cx.simulate_mouse_up(file_row.center(), MouseButton::Right, Modifiers::none());
    cx.update(|window, app| {
        let menu = library.read(app).entry_menu.as_ref().unwrap();
        assert_eq!(menu.path, "main.tex");
        assert_eq!(menu.position, file_row.center());
        assert!(menu.actions[0].1.is_focused(window));
    });
    cx.simulate_keystrokes("escape shift-f10 enter");
    cx.update(|window, app| {
        let view = library.read(app);
        assert!(view.entry_menu.is_none());
        assert_eq!(view.move_draft.as_ref().unwrap().source, "main.tex");
        assert!(window.has_active_dialog(app));
    });
    cx.simulate_keystrokes("escape");
    cx.refresh().unwrap();
    let action = cx.debug_bounds("file-actions/main.tex").unwrap().center();
    cx.simulate_click(action, Modifiers::none());
    cx.update(|window, app| {
        let menu = library.read(app).entry_menu.as_ref().unwrap();
        assert_eq!(menu.path, "main.tex");
        assert!(menu.actions[0].1.is_focused(window));
    });
    cx.simulate_keystrokes("escape");
    cx.refresh().unwrap();
    let archive = cx.debug_bounds("tree/archive").unwrap();
    cx.simulate_click(archive.center(), Modifiers::none());
    cx.update(|_, app| {
        assert!(
            !library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .expanded_folders
                .contains("archive")
        );
    });
    let sections = cx.debug_bounds("file-actions/sections").unwrap();
    cx.simulate_click(sections.center(), Modifiers::none());
    cx.simulate_keystrokes("down enter");
    cx.simulate_input("archive/sections");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    cx.refresh().unwrap();
    cx.update(|window, app| {
        let selection = library.read(app).selection.as_ref().unwrap();
        assert!(selection.expanded_folders.contains("archive"));
        let (path, focus) = selection.entry_action_focus.as_ref().unwrap();
        assert_eq!(path, "archive/sections");
        assert!(focus.is_focused(window));
    });
    cx.simulate_keystrokes("shift-f10");
    cx.update(|_, app| {
        assert_eq!(
            library.read(app).entry_menu.as_ref().unwrap().path,
            "archive/sections"
        );
    });
    cx.simulate_keystrokes("down enter");
    cx.simulate_input("archive/appendix");
    let editor = cx.update(|window, app| {
        library.update(app, |view, cx| {
            assert!(!view.submit_entry_move(window, cx));
            let editor = view.active_editor().unwrap();
            editor.update(cx, |input, cx| input.focus(window, cx));
            editor
        })
    });
    cx.run_until_parked();
    cx.update(|window, app| {
        let selection = library.read(app).selection.as_ref().unwrap();
        assert_eq!(
            selection.entry_action_focus.as_ref().unwrap().0,
            "archive/appendix"
        );
        assert!(editor.read(app).focus_handle(app).is_focused(window));
        assert_eq!(selection.file.as_deref(), Some("main.tex"));
    });
}

#[gpui::test]
fn renames_and_moves_open_files_without_losing_editor_state(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let mut project = create_project(&projects, "Paper").unwrap();
    let folder = projects.join(&project.id);
    let has_root_alias = folder.join("MAIN.tex").is_file();
    if has_root_alias {
        let path = folder.join(".refract.json");
        let mut metadata: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        metadata["rootFile"] = "MAIN.tex".into();
        fs::write(path, serde_json::to_vec(&metadata).unwrap()).unwrap();
        project = serde_json::from_value(metadata).unwrap();
    }
    fs::create_dir(folder.join("sections")).unwrap();
    fs::write(folder.join("sections/intro.tex"), "Introduction\n").unwrap();
    cx.update(initialize_app);
    let (library, cx) = crate::test_support::mount_library(cx, projects.clone());
    cx.update(|window, app| library.update(app, |view, cx| view.open_project(project, window, cx)));
    cx.run_until_parked();
    let main_editor = cx.update(|window, app| {
        if has_root_alias {
            library.update(app, |view, cx| {
                view.open_file(ProjectFilePath::new("main.tex").unwrap(), window, cx);
                view.open_file(ProjectFilePath::new("MAIN.tex").unwrap(), window, cx);
            });
        }
        let editor = library.read(app).selection.as_ref().unwrap().tabs[0]
            .editor
            .as_ref()
            .unwrap()
            .as_ref()
            .unwrap()
            .state
            .clone();
        library.update(app, |view, cx| {
            view.open_entry_move_dialog(
                &ProjectFilePath::new("main.tex").unwrap(),
                ProjectEntryKind::File,
                window,
                cx,
            )
        });
        editor
    });
    cx.simulate_input("sections/invalid.tex");
    cx.simulate_keystrokes("enter");
    cx.update(|window, app| {
        assert!(window.has_active_dialog(app));
        let draft = library.read(app).move_draft.as_ref().unwrap();
        assert_eq!(
            draft.error.borrow().as_deref(),
            Some("Enter a file name without a folder path.")
        );
    });
    cx.simulate_keystrokes(if cfg!(target_os = "macos") {
        "cmd-a"
    } else {
        "ctrl-a"
    });
    cx.simulate_input("paper.tex");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    cx.update(|window, app| {
        assert!(!window.has_active_dialog(app));
        let selection = library.read(app).selection.as_ref().unwrap();
        assert_eq!(selection.project.root_file(), "paper.tex");
        assert_eq!(selection.file.as_deref(), Some("paper.tex"));
        assert_eq!(selection.tabs.len(), 1);
        assert_eq!(
            selection.tabs[0]
                .editor
                .as_ref()
                .unwrap()
                .as_ref()
                .unwrap()
                .state
                .entity_id(),
            main_editor.entity_id()
        );
        library.update(app, |view, cx| {
            view.open_file(
                ProjectFilePath::new("sections/intro.tex").unwrap(),
                window,
                cx,
            )
        });
    });
    assert!(!folder.join("main.tex").exists());
    cx.run_until_parked();
    let intro_editor = cx.update(|window, app| {
        let editor = library.read(app).selection.as_ref().unwrap().tabs[1]
            .editor
            .as_ref()
            .unwrap()
            .as_ref()
            .unwrap()
            .state
            .clone();
        library.update(app, |view, cx| {
            view.open_entry_move_dialog(
                &ProjectFilePath::new("sections").unwrap(),
                ProjectEntryKind::Folder,
                window,
                cx,
            )
        });
        editor
    });
    cx.simulate_input("chapters");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    cx.update(|window, app| {
        assert!(!window.has_active_dialog(app));
        let selection = library.read(app).selection.as_ref().unwrap();
        assert_eq!(selection.file.as_deref(), Some("chapters/intro.tex"));
        assert!(selection.expanded_folders.contains("chapters"));
        assert_eq!(
            selection.tabs[1]
                .editor
                .as_ref()
                .unwrap()
                .as_ref()
                .unwrap()
                .state
                .entity_id(),
            intro_editor.entity_id()
        );
        intro_editor.update(app, |editor, cx| {
            editor.set_cursor_position(Position::new(0, 0), window, cx);
            editor.focus(window, cx);
        });
    });
    cx.simulate_input("Updated ");
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(500));
    cx.run_until_parked();
    assert_eq!(
        fs::read_to_string(folder.join("chapters/intro.tex")).unwrap(),
        "Updated Introduction\n"
    );
    assert!(!folder.join("sections").exists());
    assert_eq!(
        list_projects(&projects).unwrap()[0].root_file(),
        "paper.tex"
    );
}

#[gpui::test]
fn move_finishing_in_an_inactive_tab_defers_its_comment_jump(cx: &mut TestAppContext) {
    use crate::project_tabs::ProjectTabs;
    use gpui::size;
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let first = create_project(&projects, "First").unwrap();
    let second = create_project(&projects, "Second").unwrap();
    let folder = projects.join(&first.id);
    fs::write(folder.join("notes.tex"), "Move this source").unwrap();
    fs::create_dir(folder.join("archive")).unwrap();
    cx.update(|app| {
        initialize_app(app);
        app.set_reduce_motion(true);
    });
    let mut tabs = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| ProjectTabs::new(projects.clone(), window, cx));
        ProjectTabs::guard_window_close(&view, window, cx);
        tabs = Some(view.clone());
        Root::new(view, window, cx)
    });
    cx.simulate_resize(size(px(1440.), px(900.)));
    cx.run_until_parked();
    let tabs = tabs.unwrap();
    cx.update(|window, app| {
        tabs.update(app, |tabs, cx| {
            tabs.open_project(first.clone(), window, cx);
            tabs.open_project_in_background(second.clone(), window, cx);
        });
    });
    cx.run_until_parked();
    let first_view = cx.update(|_, app| {
        tabs.read(app)
            .projects
            .iter()
            .find(|tab| tab.id == first.id)
            .unwrap()
            .view
            .clone()
    });
    let (_cancel, release) =
        cx.update(|_, app| first_view.update(app, |view, cx| view.hold_test_build(cx)));
    cx.update(|window, app| {
        first_view.update(app, |view, cx| {
            view.open_file(ProjectFilePath::new("notes.tex").unwrap(), window, cx)
        });
    });
    cx.run_until_parked();
    // A pending comment whose quote is no longer in the file: jumping
    // to it focuses the editor, so applying it while this tab is
    // inactive would steal focus into a hidden editor.
    let comment: refract_native::comments::Comment = serde_json::from_value(serde_json::json!({
        "id": "pending", "file": "notes.tex", "quote": "absent", "text": "Review",
        "anchor": {
            "start": 5, "end": 11, "prefix": "Move ", "suffix": " source",
            "sourceHash": "", "status": "attached",
        }
    }))
    .unwrap();
    cx.update(|window, app| {
        first_view.update(app, |view, cx| {
            view.selection.as_mut().unwrap().pending_comment = Some(comment.clone());
            let entry =
                ProjectEntryMove::new("notes.tex", "archive/notes.tex", ProjectEntryKind::File)
                    .unwrap();
            let drop = EntryDrop {
                bounds: Bounds::default(),
                landing: None,
            };
            view.start_entry_move(entry, Some(drop), window, cx)
                .unwrap();
        });
    });
    cx.update(|window, app| {
        tabs.update(app, |tabs, cx| {
            tabs.activate(Some(second.id.clone()), window, cx)
        });
    });
    cx.run_until_parked();
    cx.update(|_, app| {
        first_view.update(app, |view, _cx| {
            view.build_task = None;
            release.close();
        });
    });
    cx.run_until_parked();
    cx.update(|window, app| {
        let view = first_view.read(app);
        let selection = view.selection.as_ref().unwrap();
        assert_eq!(selection.file.as_deref(), Some("archive/notes.tex"));
        assert!(
            selection.pending_comment.is_some(),
            "an inactive tab must defer the comment jump until it is active again"
        );
        let editor = view.active_editor().unwrap();
        assert!(!editor.read(app).focus_handle(app).is_focused(window));
    });
    cx.update(|window, app| {
        tabs.update(app, |tabs, cx| {
            tabs.activate(Some(first.id.clone()), window, cx)
        });
    });
    cx.run_until_parked();
    cx.update(|window, app| {
        let view = first_view.read(app);
        let selection = view.selection.as_ref().unwrap();
        assert!(selection.pending_comment.is_none());
        assert!(selection.comment_status.is_some());
        let editor = view.active_editor().unwrap();
        assert!(editor.read(app).focus_handle(app).is_focused(window));
    });
}
