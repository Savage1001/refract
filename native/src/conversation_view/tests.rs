use super::*;
use crate::{Root, initialize_app, workspace_motion::LAYOUT_DURATION};
use gpui::{Modifiers, TestAppContext};
use refract_native::create_project;

#[gpui::test]
fn reopening_a_chat_keeps_its_unavailable_provider_and_blocks_sending(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let project = create_project(&projects, "Paper").unwrap();
    let history_path = projects.join(&project.id).join(".refract-chat.json");
    let history = |provider: &str| {
        serde_json::to_vec(&serde_json::json!({
            "provider": provider,
            "sessionId": "example",
            "messages": [{"role": "user", "text": "Previous message"}]
        }))
        .unwrap()
    };
    std::fs::write(&history_path, history("opencode")).unwrap();
    let id = ConversationId::default();
    let save_draft = |provider: Option<&str>| {
        refract_native::conversation::save_conversation_draft(
            &projects,
            &project,
            &id,
            &ConversationDraft {
                text: "New message".into(),
                provider: provider.map(str::to_owned),
                ..Default::default()
            },
        )
        .unwrap();
    };
    save_draft(None);

    cx.update(initialize_app);
    let (library, cx) = crate::test_support::mount_library(cx, projects.clone());
    cx.update(|window, app| {
        library.update(app, |view, cx| {
            view.open_project(project.clone(), window, cx)
        })
    });
    cx.run_until_parked();
    cx.update(|_, app| {
        library.update(app, |view, cx| {
            #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
            let codex = InstalledProvider::CodexAccount(view.settings.account.service());
            #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
            let codex = InstalledProvider::CodexAccount;
            let pane_entity = view.selection.as_mut().unwrap().conversation.clone();
            pane_entity.update(cx, |pane, _| {
                pane.providers = vec![codex];
                pane.providers_loaded = true;
            });
        });
    });

    // The saved provider and a draft's explicit override can each be unavailable.
    for (saved, draft) in [("opencode", None), ("codex", Some("opencode"))] {
        let contents = history(saved);
        std::fs::write(&history_path, &contents).unwrap();
        save_draft(draft);
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.load_project_conversation(id.clone(), window, cx)
            })
        });
        cx.run_until_parked();
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.send_assistant_turn(window, cx);
                let pane = view.selection.as_ref().unwrap().conversation.read(cx);
                assert_eq!(pane.provider, Some(Provider::OpenCode));
                assert!(pane.selected_provider().is_none());
                assert!(pane.running.is_none());
                assert_eq!(
                    pane.composer.as_ref().unwrap().input.read(cx).value(),
                    "New message"
                );
            });
        });
        assert_eq!(std::fs::read(&history_path).unwrap(), contents);
    }
}

#[gpui::test]
fn provider_changes_refresh_open_tabs(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let project = create_project(&projects, "Paper").unwrap();

    cx.update(initialize_app);
    let mut tabs = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| crate::project_tabs::ProjectTabs::new(projects.clone(), window, cx));
        tabs = Some(view.clone());
        Root::new(view, window, cx)
    });
    let tabs = tabs.unwrap();
    cx.update(|window, app| {
        tabs.update(app, |tabs, cx| {
            tabs.open_project(project.clone(), window, cx)
        });
    });
    cx.run_until_parked();

    // Seed the open tab with the stale account-bound provider a turn
    // would have used before the settings change.
    let tab_view = cx.update(|_, app| tabs.read(app).active_view().clone());
    let (pane_id, generation) = cx.update(|_, app| {
        tab_view.update(app, |view, cx| {
            #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
            let codex = InstalledProvider::CodexAccount(view.settings.account.service());
            #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
            let codex = InstalledProvider::CodexAccount;
            let pane_entity = view.selection.as_ref().unwrap().conversation.clone();
            let pane_id = pane_entity.entity_id();
            let generation = pane_entity.update(cx, |pane, _| {
                pane.providers = vec![codex];
                pane.providers_loaded = true;
                pane.provider = Some(Provider::Codex);
                pane.providers_generation
            });
            (pane_id, generation)
        })
    });

    cx.update(|window, app| {
        tabs.update(app, |tabs, cx| tabs.activate(None, window, cx));
    });
    let home = cx.update(|_, app| tabs.read(app).home.clone());
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    cx.update(|_, app| {
        assert!(std::sync::Arc::ptr_eq(
            &home.read(app).settings.account.service(),
            &tab_view.read(app).settings.account.service(),
        ));
    });
    cx.update(|window, app| {
        home.update(app, |view, cx| {
            view.account_action(
                crate::account_settings_view::AccountAction::Select(
                    refract_native::codex_connection::CodexMode::Cli,
                ),
                window,
                cx,
            );
        });
    });
    cx.run_until_parked();
    assert_eq!(
        refract_native::codex_connection::CodexMode::load(profile.path()),
        refract_native::codex_connection::CodexMode::Cli
    );

    let codex_generation = cx.update(|_, app| {
        tab_view.update(app, |view, cx| {
            let pane_entity = view.selection.as_ref().unwrap().conversation.clone();
            // The retained pane (not a recreated one) carries the
            // refreshed providers, so normal tab switching still
            // keeps the tab's work.
            assert_eq!(pane_entity.entity_id(), pane_id);
            let pane = pane_entity.read(cx);
            assert!(pane.providers_loaded);
            assert!(pane.providers_generation > generation);
            assert!(pane.providers.iter().all(|provider| provider.mode()
                != refract_native::assistant_preferences::AssistantConnection::CodexAccount));
            assert!(pane.selected_provider().is_none_or(|provider| {
                provider.mode()
                    != refract_native::assistant_preferences::AssistantConnection::CodexAccount
            }));
            pane.providers_generation
        })
    });

    // Simulate a successful install without modifying the local CLI.
    cx.update(|window, app| {
        home.update(app, |view, cx| {
            view.finish_opencode_install(Ok(()), window, cx)
        });
    });
    cx.run_until_parked();
    let opencode_generation = cx.update(|_, app| {
        let pane = &tab_view.read(app).selection.as_ref().unwrap().conversation;
        assert_eq!(pane.entity_id(), pane_id);
        assert!(pane.read(app).providers_loaded);
        assert!(pane.read(app).providers_generation > codex_generation);
        pane.read(app).providers_generation
    });

    // Simulate an Antigravity sign-in completing in Settings
    // without signing in or installing the live CLI.
    cx.update(|window, app| {
        home.update(app, |view, cx| {
            view.finish_antigravity_connection(true, None, window, cx)
        });
    });
    cx.run_until_parked();
    cx.update(|_, app| {
        let pane = &tab_view.read(app).selection.as_ref().unwrap().conversation;
        assert_eq!(pane.entity_id(), pane_id);
        assert!(pane.read(app).providers_loaded);
        assert!(pane.read(app).providers_generation > opencode_generation);
    });

    // A sign-in from a project picker must reach the other tabs even
    // if the user closes its project while model discovery is pending.
    let second = create_project(&projects, "Appendix").unwrap();
    cx.update(|window, app| {
        tabs.update(app, |tabs, cx| {
            tabs.open_project(second.clone(), window, cx)
        });
    });
    cx.run_until_parked();
    let (pane, previous, signed_in) = cx.update(|window, app| {
        let view = tabs.read(app).active_view().read(app);
        let pane = view.selection.as_ref().unwrap().conversation.clone();
        let previous = pane.read(app).providers_generation;
        let signed_in = tab_view
            .read(app)
            .refresh_tabs_on_provider_sign_in(Provider::Antigravity, window.window_handle(), app)
            .unwrap();
        tabs.update(app, |tabs, cx| tabs.close_project(&project.id, window, cx));
        (pane, previous, signed_in)
    });
    cx.run_until_parked();
    cx.update(|_, app| assert!(tab_view.read(app).selection.is_none()));
    drop(tab_view);
    signed_in.try_send(()).unwrap();
    cx.run_until_parked();
    cx.update(|_, app| {
        let pane = pane.read(app);
        assert!(pane.providers_loaded);
        assert!(pane.providers_generation > previous);
    });
}

#[gpui::test]
fn closing_a_project_tab_finishes_queued_chat_changes(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let project = create_project(&projects, "Paper").unwrap();
    let chat = create_conversation(&projects, &project).unwrap();

    cx.update(initialize_app);
    let mut tabs = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| crate::project_tabs::ProjectTabs::new(projects.clone(), window, cx));
        tabs = Some(view.clone());
        Root::new(view, window, cx)
    });
    let tabs = tabs.unwrap();
    cx.run_until_parked();
    cx.update(|window, app| {
        tabs.update(app, |tabs, cx| {
            tabs.open_project(project.clone(), window, cx)
        });
    });
    cx.run_until_parked();
    let tab = cx.update(|window, app| {
        let tab = tabs.read(app).active_view().clone();
        tab.update(app, |view, cx| {
            view.entry_write_task = Some(Task::ready(()));
            view.change_conversation(
                Change::Rename {
                    id: chat.clone(),
                    title: "Saved before closing".into(),
                },
                window,
                cx,
            );
            assert!(view.has_pending_conversation_changes(cx));
        });
        tabs.update(app, |tabs, cx| tabs.close_project(&project.id, window, cx));
        tab
    });
    cx.run_until_parked();

    cx.update(|window, app| {
        tab.update(app, |view, cx| {
            view.entry_write_task = None;
            view.resume_navigation(window, cx);
            assert!(view.selection.is_some());
        });
    });
    cx.executor().advance_clock(Duration::from_millis(100));
    cx.run_until_parked();

    assert_eq!(
        load_conversation(&projects, &project, &chat)
            .unwrap()
            .title
            .as_deref(),
        Some("Saved before closing")
    );
    cx.update(|_, app| assert!(tab.read(app).selection.is_none()));
}

#[gpui::test]
fn opens_existing_chats_and_creates_and_renames_a_conversation(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let project = create_project(&projects, "Paper").unwrap();
    let existing = ConversationId::parse("ed02e1d3-c2c1-4bb2-94aa-966d9275ed14").unwrap();
    let project_dir = projects.join(&project.id);
    std::fs::create_dir(project_dir.join(".refract-chats")).unwrap();
    std::fs::write(
        project_dir.join(".refract-chat.json"),
        include_bytes!("../../../test/fixtures/parity-conversation.json"),
    )
    .unwrap();
    let reply = format!(
        "It states $x^2$ as the main result.\n\n$$x^2$$\n\n> $$y^2$$\n\n{}",
        "Details from the methodology section.\n\n".repeat(24),
    );
    std::fs::write(
        project_dir
            .join(".refract-chats")
            .join(format!("{}.json", existing.as_str())),
        serde_json::to_vec(&serde_json::json!({
            "sessionId": "example",
            "provider": "codex",
            "messages": [
                {"role": "user", "text": "Review the introduction."},
                {"role": "assistant", "text": "The introduction is clear."},
                {"role": "user", "text": "Check the abstract."},
                {"role": "assistant", "text": reply}
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    cx.update(initialize_app);
    let mut library = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| Library::new(projects.clone(), window, cx));
        library = Some(view.clone());
        Root::new(view, window, cx)
    });
    cx.simulate_resize(gpui::size(px(1440.), px(900.)));
    let library = library.unwrap();
    cx.update(|window, app| {
        library.update(app, |view, cx| {
            view.open_project(project.clone(), window, cx);
        });
    });
    cx.run_until_parked();
    cx.refresh().unwrap();
    cx.update(|_, app| {
        let chat = library
            .read(app)
            .selection
            .as_ref()
            .unwrap()
            .conversation
            .read(app);
        assert_eq!(chat.active, ConversationId::default());
        assert!(chat.message_list.max_offset_for_scrollbar().y > px(0.));
        assert_eq!(
            chat.message_list.logical_scroll_top(),
            gpui::ListOffset {
                item_ix: 0,
                offset_in_item: px(0.)
            }
        );
    });

    let tabs = cx.debug_bounds("chats-tab").unwrap().center();
    let files_tab = cx.debug_bounds("files-tab").unwrap().center();
    cx.simulate_click(tabs, Modifiers::none());
    cx.run_until_parked();
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("tree/main.tex").is_none());
    let sidebar_opacity = |_: &mut Window, app: &mut gpui::App| {
        library
            .read(app)
            .selection
            .as_ref()
            .unwrap()
            .sidebar_fade
            .current_opacity(app)
    };
    assert_eq!(cx.update(sidebar_opacity), Some(0.8));
    cx.executor().advance_clock(LAYOUT_DURATION / 4);
    cx.update(|window, app| window.simulate_next_frame(app));
    let before_reversal = cx.update(sidebar_opacity).unwrap();
    assert!(before_reversal > 0.8 && before_reversal < 1.0);
    cx.simulate_click(files_tab, Modifiers::none());
    cx.refresh().unwrap();
    assert_eq!(cx.update(sidebar_opacity), Some(before_reversal));
    assert!(cx.debug_bounds("tree/main.tex").is_some());
    assert!(cx.debug_bounds("active-chat-actions").is_none());
    cx.executor().advance_clock(LAYOUT_DURATION / 2);
    cx.simulate_click(files_tab, Modifiers::none());
    cx.executor().advance_clock(LAYOUT_DURATION / 2);
    cx.update(|window, app| window.simulate_next_frame(app));
    assert_eq!(cx.update(sidebar_opacity), None);

    cx.simulate_click(tabs, Modifiers::none());
    cx.run_until_parked();
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("chat-section/Pinned").is_none());
    assert!(cx.debug_bounds("chat-section/Recent").is_none());
    let row = cx
        .debug_bounds("open-chat/ed02e1d3-c2c1-4bb2-94aa-966d9275ed14")
        .unwrap()
        .center();
    cx.simulate_click(row, Modifiers::none());
    cx.run_until_parked();
    cx.refresh().unwrap();
    cx.update(|_, app| {
        let chat = library
            .read(app)
            .selection
            .as_ref()
            .unwrap()
            .conversation
            .read(app);
        assert_eq!(chat.active, existing);
        assert_eq!(chat.history.as_ref().unwrap().messages.len(), 4);
        // The latest prompt (item 2) is the scroll anchor, with its
        // long reply rendered below it.
        assert_eq!(chat.message_list.logical_scroll_top().item_ix, 2);
        assert!(chat.message_list.bounds_for_item(2).is_some());
        assert!(chat.message_list.bounds_for_item(3).is_some());
    });
    let viewport_top = cx.update(|_, app| {
        library
            .read(app)
            .selection
            .as_ref()
            .unwrap()
            .conversation
            .read(app)
            .message_list
            .viewport_bounds()
            .top()
    });
    let prompt = cx.debug_bounds("chat-message-2").unwrap();
    let last_message = cx.debug_bounds("chat-message-3").unwrap();
    // The anchored prompt sits 12px below the viewport top. (The
    // tail spacer after the last message is asserted at
    // scroll-to-end in `virtualized_list_renders_only_visible_messages`.)
    assert_eq!(prompt.top() - viewport_top, px(12.));
    assert!(last_message.bottom() > prompt.bottom());
    let actions = cx.debug_bounds("active-chat-actions").unwrap();
    cx.simulate_mouse_move(actions.center(), gpui::MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    let logo = cx.debug_bounds("active-chat-logo").unwrap();
    let actions = cx.debug_bounds("active-chat-actions").unwrap();
    assert_eq!(logo.size, gpui::size(px(16.), px(16.)));
    assert_eq!(actions.size, gpui::size(px(24.), px(24.)));
    assert_eq!(logo.center().y, actions.center().y);
    assert_eq!(cx.update(sidebar_opacity), Some(0.8));
    cx.update(|window, app| {
        let chat = library
            .read(app)
            .selection
            .as_ref()
            .unwrap()
            .conversation
            .read(app);
        let focus = chat
            .rows
            .as_ref()
            .unwrap()
            .as_ref()
            .unwrap()
            .iter()
            .find(|row| row.summary.id == existing)
            .unwrap()
            .rename_focus
            .clone();
        window.focus(&focus, app);
    });
    cx.simulate_keystrokes("escape");
    cx.refresh().unwrap();
    assert_eq!(cx.update(sidebar_opacity), None);

    let inline = cx.debug_bounds("assistant-inline-math").unwrap();
    let line = cx.debug_bounds("assistant-math-line").unwrap();
    assert!(line.size.height <= px(27.), "{line:?}, formula {inline:?}");
    assert!(
        inline.left() > line.left() + px(35.),
        "{line:?}, formula {inline:?}"
    );
    let start = point(inline.left() + px(1.), inline.center().y);
    let end = point(inline.right() - px(1.), inline.center().y);
    cx.simulate_mouse_down(start, gpui::MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_move(end, gpui::MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_up(end, gpui::MouseButton::Left, Modifiers::none());
    cx.simulate_keystrokes(if cfg!(target_os = "macos") {
        "cmd-c"
    } else {
        "ctrl-c"
    });
    cx.update(|_, app| {
        assert_eq!(
            app.read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some("$x^2$")
        );
    });
    let formula = cx.debug_bounds("assistant-formula-1").unwrap();
    assert!(formula.size.height > px(0.));
    let quote = cx.debug_bounds("assistant-math-quote").unwrap();
    let quoted_formula = cx.debug_bounds("assistant-formula-0").unwrap();
    assert!(quote.contains(&quoted_formula.center()));
    let create = cx.debug_bounds("new-chat").unwrap().center();
    let set_project_busy = |cx: &mut gpui::VisualTestContext, busy: bool| {
        cx.update(|_, app| {
            library.update(app, |view, _| {
                view.entry_write_task = busy.then(|| Task::ready(()));
            });
        });
    };
    set_project_busy(cx, true);
    cx.simulate_click(create, Modifiers::none());
    cx.executor().advance_clock(Duration::from_secs(6));
    cx.run_until_parked();
    set_project_busy(cx, false);
    cx.executor().advance_clock(Duration::from_millis(100));
    cx.run_until_parked();
    cx.update(|_, app| {
        let chat = library
            .read(app)
            .selection
            .as_ref()
            .unwrap()
            .conversation
            .read(app);
        assert_eq!(chat.active, existing);
        assert_eq!(
            chat.error.as_deref(),
            Some("The project is still busy. Try again.")
        );
    });

    set_project_busy(cx, true);
    cx.update(|window, app| {
        library.update(app, |view, cx| {
            view.change_conversation(
                Change::Rename {
                    id: existing.clone(),
                    title: "Queued rename".into(),
                },
                window,
                cx,
            );
        });
    });
    cx.simulate_click(create, Modifiers::none());
    set_project_busy(cx, false);
    cx.executor().advance_clock(Duration::from_millis(100));
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(100));
    cx.run_until_parked();
    assert_eq!(
        load_conversation(&projects, &project, &existing)
            .unwrap()
            .title
            .as_deref(),
        Some("Queued rename")
    );
    cx.refresh().unwrap();
    let created = cx.update(|_, app| {
        let chat = library
            .read(app)
            .selection
            .as_ref()
            .unwrap()
            .conversation
            .read(app);
        assert_eq!(chat.rows.as_ref().unwrap().as_ref().unwrap().len(), 2);
        assert_ne!(chat.active, existing);
        assert_ne!(chat.active, ConversationId::default());
        chat.active.clone()
    });
    cx.update(|window, app| {
        let chat = library
            .read(app)
            .selection
            .as_ref()
            .unwrap()
            .conversation
            .read(app);
        let input = &chat.composer.as_ref().unwrap().input;
        window.focus(&input.read(app).focus_handle(app), app);
    });
    cx.simulate_input("Unsent prompt");
    cx.update(|_, app| {
        library.update(app, |view, cx| {
            assert!(view.flush_chat_draft(cx));
        })
    });
    cx.run_until_parked();
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("chat-section/Drafts").is_some());
    let rename = cx.debug_bounds("active-chat-actions").unwrap().center();
    cx.simulate_click(rename, Modifiers::none());
    cx.refresh().unwrap();
    cx.simulate_keystrokes("down enter");
    cx.run_until_parked();
    cx.refresh().unwrap();
    assert_eq!(
        list_conversations(&projects, &project).unwrap()[0].pin_order,
        Some(0)
    );

    let neighbor = create_conversation(&projects, &project).unwrap();
    rename_conversation(&projects, &project, &neighbor, "Pinned neighbor").unwrap();
    update_chat_sidebar(&projects, &project, &neighbor, ChatSidebarAction::PinFirst).unwrap();
    cx.update(|_, app| library.update(app, |view, cx| view.refresh_conversation_list(cx)));
    cx.run_until_parked();
    cx.refresh().unwrap();

    cx.executor().advance_clock(LAYOUT_DURATION / 4);
    cx.update(|window, app| window.simulate_next_frame(app));
    cx.refresh().unwrap();
    let heading = cx.debug_bounds("chat-section/Pinned").unwrap();
    assert!(heading.size.height > px(0.) && heading.size.height < px(22.));
    cx.executor().advance_clock(LAYOUT_DURATION);
    cx.update(|window, app| window.simulate_next_frame(app));
    cx.refresh().unwrap();
    assert_eq!(
        cx.debug_bounds("chat-section/Pinned").unwrap().size.height,
        px(22.)
    );
    assert!(cx.debug_bounds("chat-section/Recent").is_some());

    cx.executor().advance_clock(LAYOUT_DURATION);
    cx.update(|window, app| window.simulate_next_frame(app));
    cx.refresh().unwrap();

    let row_selector = "open-chat/ed02e1d3-c2c1-4bb2-94aa-966d9275ed14";
    let original = cx.debug_bounds(row_selector).unwrap();
    let source = original.center();
    let target = cx.debug_bounds("chat-section/Pinned").unwrap().center();
    cx.simulate_mouse_down(source, gpui::MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_move(
        source + gpui::point(px(0.), px(-8.)),
        gpui::MouseButton::Left,
        Modifiers::none(),
    );
    let target = target + point(px(24.), px(0.));
    cx.simulate_mouse_move(target, gpui::MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    let expected_cursor = if cfg!(windows) {
        gpui::CursorStyle::PointingHand
    } else {
        gpui::CursorStyle::OpenHand
    };
    assert_eq!(
        cx.update(|_, app| app.active_drag_cursor_style()),
        Some(expected_cursor),
    );
    let lifted = cx.debug_bounds(row_selector).unwrap();
    assert_eq!(lifted.left(), original.left());
    assert_eq!(lifted.size, original.size);
    assert_eq!(lifted.center().y, target.y);
    let gap = cx.debug_bounds("chat-drop-gap").unwrap();
    let target = point(gap.center().x, gap.bottom() - px(4.));
    cx.simulate_mouse_move(target, gpui::MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    assert_eq!(cx.debug_bounds("chat-drop-gap").unwrap(), gap);
    let unpainted = cx.debug_bounds("chat-section/Recent").unwrap().center();
    cx.simulate_mouse_up(unpainted, gpui::MouseButton::Left, Modifiers::none());
    cx.run_until_parked();
    cx.refresh().unwrap();
    assert_eq!(
        list_conversations(&projects, &project).unwrap()[0].id,
        existing
    );
    assert!(cx.debug_bounds("chat-drop-gap").is_none());

    cx.executor().advance_clock(LAYOUT_DURATION);
    cx.update(|window, app| window.simulate_next_frame(app));
    cx.refresh().unwrap();

    let source = cx.debug_bounds(row_selector).unwrap().center();
    let pinned_target = cx.debug_bounds("chat-section/Pinned").unwrap().center();
    let recent_target = cx.debug_bounds("chat-section/Recent").unwrap().center();
    cx.simulate_mouse_down(source, gpui::MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_move(pinned_target, gpui::MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    let pinned_gap = cx.debug_bounds("chat-drop-gap").unwrap();
    cx.simulate_mouse_move(recent_target, gpui::MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    assert_eq!(cx.debug_bounds("chat-drop-gap").unwrap(), pinned_gap);
    cx.executor().advance_clock(LAYOUT_DURATION / 4);
    cx.update(|window, app| window.simulate_next_frame(app));
    cx.refresh().unwrap();
    let moving_gap = cx.debug_bounds("chat-drop-gap").unwrap();
    assert!(moving_gap.top() > pinned_gap.top());
    let release = point(moving_gap.center().x, moving_gap.top() + px(4.));
    cx.simulate_mouse_move(release, gpui::MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    cx.simulate_mouse_up(release, gpui::MouseButton::Left, Modifiers::none());
    cx.run_until_parked();
    cx.refresh().unwrap();
    assert_eq!(
        list_conversations(&projects, &project)
            .unwrap()
            .iter()
            .find(|row| row.id == existing)
            .unwrap()
            .pin_order,
        None
    );

    let released = cx.debug_bounds(row_selector).unwrap().top();
    cx.executor().advance_clock(LAYOUT_DURATION);
    cx.update(|window, app| window.simulate_next_frame(app));
    cx.refresh().unwrap();
    assert_ne!(cx.debug_bounds(row_selector).unwrap().top(), released);
    let source = cx.debug_bounds(row_selector).unwrap().center();
    let target = cx.debug_bounds("chat-section/Pinned").unwrap().center();
    cx.simulate_mouse_down(source, gpui::MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_move(target, gpui::MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("chat-drop-gap").is_some());
    cx.update(|_, app| {
        library.update(app, |view, cx| {
            view.selection
                .as_mut()
                .unwrap()
                .conversation
                .update(cx, |pane, _| pane.list_task = Some(Task::ready(())));
            cx.notify();
        });
    });
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("chat-drop-gap").is_none());
    cx.update(|_, app| {
        library.update(app, |view, cx| {
            view.selection
                .as_mut()
                .unwrap()
                .conversation
                .update(cx, |pane, _| pane.list_task = None);
        });
    });
    cx.simulate_mouse_up(target, gpui::MouseButton::Left, Modifiers::none());
    cx.run_until_parked();
    cx.refresh().unwrap();
    assert_eq!(
        list_conversations(&projects, &project)
            .unwrap()
            .iter()
            .find(|row| row.id == existing)
            .unwrap()
            .pin_order,
        None
    );

    cx.executor().advance_clock(LAYOUT_DURATION);
    cx.update(|window, app| window.simulate_next_frame(app));
    cx.refresh().unwrap();
    cx.update(|window, app| {
        library.update(app, |view, cx| {
            view.load_chat(created.clone(), false, window, cx)
        });
    });
    cx.run_until_parked();
    cx.refresh().unwrap();
    let actions = cx.debug_bounds("active-chat-actions").unwrap().center();
    cx.simulate_click(actions, Modifiers::none());
    cx.refresh().unwrap();
    cx.simulate_keystrokes("down down enter");
    cx.refresh().unwrap();
    cx.update(|window, app| {
        let pane = library
            .read(app)
            .selection
            .as_ref()
            .unwrap()
            .conversation
            .read(app);
        let draft = pane
            .draft
            .as_ref()
            .expect("rename menu should open the input");
        assert_eq!(draft.id, created);
        assert!(draft.input.read(app).focus_handle(app).is_focused(window));
    });
    cx.simulate_input("Literature review");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert_eq!(
        load_conversation(&projects, &project, &created)
            .unwrap()
            .title
            .as_deref(),
        Some("Literature review")
    );
    cx.update(|window, app| {
        let chat = library
            .read(app)
            .selection
            .as_ref()
            .unwrap()
            .conversation
            .read(app);
        assert!(chat.draft.is_none());
        assert!(
            chat.rows
                .as_ref()
                .unwrap()
                .as_ref()
                .unwrap()
                .iter()
                .any(|row| row.summary.id == created && row.rename_focus.is_focused(window))
        );
    });

    update_chat_sidebar(&projects, &project, &neighbor, ChatSidebarAction::Unpin).unwrap();
    cx.update(|_, app| library.update(app, |view, cx| view.refresh_conversation_list(cx)));
    cx.run_until_parked();
    cx.refresh().unwrap();
    cx.executor().advance_clock(LAYOUT_DURATION);
    cx.update(|window, app| window.simulate_next_frame(app));
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("chat-section/Pinned").is_none());
    assert!(cx.debug_bounds("chat-section/Recent").is_none());

    let source = cx.debug_bounds(row_selector).unwrap().center();
    let pin_zone = cx.debug_bounds("chat-pin-drop-zone").unwrap();
    let target = pin_zone.center();
    cx.simulate_mouse_down(source, gpui::MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_move(target, gpui::MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("chat-drop-gap").is_some());
    assert!(cx.debug_bounds("chat-section/Pinned").is_some());
    let expanded_zone = cx.debug_bounds("chat-pin-drop-zone").unwrap();
    let recent_top = point(target.x, expanded_zone.bottom() + px(2.));
    cx.simulate_mouse_move(recent_top, gpui::MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("chat-section/Pinned").is_none());
    cx.update(|_, app| {
        let pane = library
            .read(app)
            .selection
            .as_ref()
            .unwrap()
            .conversation
            .read(app);
        let lift = pane.chat_lift.upgrade().unwrap();
        assert!(
            lift.gap
                .get()
                .is_some_and(|gap| gap.landing == (ChatSection::Recent, 0))
        );
    });
    cx.simulate_mouse_move(target, gpui::MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    cx.simulate_mouse_up(recent_top, gpui::MouseButton::Left, Modifiers::none());
    cx.run_until_parked();
    cx.refresh().unwrap();
    assert!(
        list_conversations(&projects, &project)
            .unwrap()
            .iter()
            .find(|row| row.id == existing)
            .is_some_and(|row| row.pin_order.is_none())
    );

    cx.executor().advance_clock(LAYOUT_DURATION);
    cx.update(|window, app| window.simulate_next_frame(app));
    cx.refresh().unwrap();
    let source = cx.debug_bounds(row_selector).unwrap().center();
    let target = cx.debug_bounds("chat-pin-drop-zone").unwrap().center();
    cx.simulate_mouse_down(source, gpui::MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_move(target, gpui::MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    let expanded_zone = cx.debug_bounds("chat-pin-drop-zone").unwrap();
    let expanded_target = point(target.x, expanded_zone.bottom() - px(2.));
    cx.simulate_mouse_move(expanded_target, gpui::MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    let lifted = cx.debug_bounds(row_selector).unwrap();
    cx.simulate_mouse_up(expanded_target, gpui::MouseButton::Left, Modifiers::none());
    cx.run_until_parked();
    cx.refresh().unwrap();
    assert!((cx.debug_bounds(row_selector).unwrap().top() - lifted.top()).abs() <= px(1.));
    assert!(
        list_conversations(&projects, &project)
            .unwrap()
            .iter()
            .any(|row| row.id == existing && row.pin_order.is_some())
    );
}

#[gpui::test]
fn virtualized_list_renders_only_visible_messages(cx: &mut TestAppContext) {
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let project = create_project(&projects, "Paper").unwrap();
    cx.update(initialize_app);
    let mut library = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| Library::new(projects.clone(), window, cx));
        library = Some(view.clone());
        Root::new(view, window, cx)
    });
    cx.simulate_resize(gpui::size(px(1440.), px(900.)));
    let library = library.unwrap();
    cx.update(|window, app| {
        library.update(app, |view, cx| {
            view.open_project(project.clone(), window, cx)
        });
    });
    cx.run_until_parked();

    // Pump frames until the two-phase prompt anchor resolves
    // (parses landed + repainted); a single refresh can lag the
    // deferred consume frame.
    let settle_anchor = |cx: &mut gpui::VisualTestContext| {
        for _ in 0..10 {
            cx.refresh().unwrap();
            let pending = cx.update(|_, app| {
                library
                    .read(app)
                    .selection
                    .as_ref()
                    .unwrap()
                    .conversation
                    .read(app)
                    .prompt_anchor
                    .get()
                    .is_some()
            });
            if !pending {
                break;
            }
            cx.run_until_parked();
        }
    };

    let has_thumb = |cx: &mut gpui::VisualTestContext| {
        let bounds = cx.debug_bounds("chat-messages").unwrap();
        cx.update(|window, app| {
            let scale = window.scale_factor();
            let edge = bounds.right().scale(scale);
            window.painted_quads().into_iter().any(|quad| {
                quad.bounds.right() <= edge
                    && quad.bounds.left() >= edge - px(12.).scale(scale)
                    && quad.bounds.top() >= bounds.top().scale(scale)
                    && quad.bounds.bottom() <= bounds.bottom().scale(scale)
                    && quad.bounds.size.width == px(6.).scale(scale)
                    && quad.background.as_solid()
                        == Some(rgb(Palette::for_theme(app).input_border).into())
            })
        })
    };
    cx.refresh().unwrap();
    assert!(!has_thumb(cx));

    // 120 messages: 60 unique prompt/reply pairs.
    cx.update(|_window, app| {
        library.update(app, |view, cx| {
            let pane_entity = view.selection.as_mut().unwrap().conversation.clone();
            pane_entity.update(cx, |pane, cx| {
                let mut messages = Vec::new();
                for pair in 0..60 {
                    messages.push(Message::User {
                        text: format!("Unique prompt {pair}"),
                        attachments: None,
                    });
                    messages.push(Message::Assistant {
                        text: if pair == 59 {
                            // A long final reply, so the anchored
                            // prompt's tail fills the viewport and
                            // the 12px anchor holds (short-tail
                            // regimes are exercised below).
                            format!(
                                "Unique reply {pair}\n\n{}",
                                "Supporting detail. ".repeat(60)
                            )
                        } else {
                            format!("Unique reply {pair}")
                        },
                    });
                }
                pane.show_history(Conversation {
                    messages,
                    ..Default::default()
                });
                cx.notify();
            });
        });
    });
    cx.refresh().unwrap();
    // Let background reply parses land (the two-phase anchor waits
    // for them before consuming), then repaint at final heights.
    cx.run_until_parked();
    settle_anchor(cx);

    assert!(has_thumb(cx));

    // Reads back (item count, logical top item, rendered item count,
    // gap to the first item, gap to item 118, whether the last item
    // is rendered, and the gap below the last item).
    let read_state = |cx: &mut gpui::VisualTestContext| {
        let (count, top, rendered, viewport) = cx.update(|_, app| {
            let chat = library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .conversation
                .read(app);
            let count = chat.message_list.item_count();
            (
                count,
                chat.message_list.logical_scroll_top().item_ix,
                (0..count)
                    .filter(|index| chat.message_list.bounds_for_item(*index).is_some())
                    .count(),
                chat.message_list.viewport_bounds(),
            )
        });
        // Measure painted gaps from the message blocks.
        let first_gap = cx
            .debug_bounds("chat-message-0")
            .map(|bounds| bounds.top() - viewport.top());
        let prompt_gap = cx
            .debug_bounds("chat-message-118")
            .map(|bounds| bounds.top() - viewport.top());
        // `debug_bounds` requires a 'static selector.
        let last_selector: &'static str =
            Box::leak(format!("chat-message-{}", count - 1).into_boxed_str());
        let last_bounds = cx.debug_bounds(last_selector);
        let last_present = last_bounds.is_some();
        // Include the final row’s tail spacer.
        let last_gap = last_bounds.map(|bounds| viewport.bottom() - bounds.bottom());
        (
            count,
            top,
            rendered,
            first_gap,
            prompt_gap,
            last_present,
            last_gap,
        )
    };
    // Opening the history anchors the latest prompt (item 118) 12px
    // below the viewport top and renders only a window of items.
    let (count, top, rendered, first_gap, prompt_gap, last_rendered, _) = read_state(cx);
    assert_eq!(count, 120);
    assert_eq!(top, 118);
    assert_eq!(prompt_gap, Some(px(12.)));
    assert_eq!(first_gap, None);
    assert!(last_rendered);
    assert!(
        (1..40).contains(&rendered),
        "expected a window of the 120 messages to render, got {rendered}"
    );
    // Scrolling to the top renders the first messages instead.
    cx.update(|_window, app| {
        library.update(app, |view, cx| {
            let pane_entity = view.selection.as_ref().unwrap().conversation.clone();
            pane_entity.update(cx, |pane, cx| {
                pane.message_list.scroll_to(gpui::ListOffset {
                    item_ix: 0,
                    offset_in_item: px(0.),
                });
                cx.notify();
            });
        });
    });
    cx.refresh().unwrap();
    cx.run_until_parked();
    cx.refresh().unwrap();
    let (count, top, rendered, first_gap, _, last_rendered, _) = read_state(cx);
    assert_eq!(count, 120);
    assert_eq!(top, 0);
    assert_eq!(first_gap, Some(px(12.)));
    assert!(!last_rendered);
    assert!((1..40).contains(&rendered), "rendered {rendered}");

    cx.update(|_, app| {
        let list = &library
            .read(app)
            .selection
            .as_ref()
            .unwrap()
            .conversation
            .read(app)
            .message_list;
        list.scrollbar_drag_started();
        list.set_offset_from_scrollbar(point(px(0.), -list.max_offset_for_scrollbar().y));
        list.scrollbar_drag_ended();
    });
    cx.refresh().unwrap();
    assert!(read_state(cx).6.is_some_and(|gap| gap >= px(16.)));

    // Scrolling to the end shows the last message with the 16px tail
    // spacer below it. Tail-following (the mechanism `show_history`
    // uses for prompt-less histories) keeps the end across frames
    // where reply heights are still async placeholders; a one-shot
    // scroll_to_end would be converted to a walked-up anchor by
    // the placeholder layout and never return to the end.
    cx.update(|_window, app| {
        library.update(app, |view, cx| {
            let pane_entity = view.selection.as_ref().unwrap().conversation.clone();
            pane_entity.update(cx, |pane, cx| {
                pane.message_list.set_follow_mode(gpui::FollowMode::Tail);
                cx.notify();
            });
        });
    });
    cx.refresh().unwrap();
    cx.run_until_parked();
    cx.refresh().unwrap();
    let (count, top, _, first_gap, _, last_rendered, last_gap) = read_state(cx);
    assert_eq!(count, 120);
    assert_eq!(first_gap, None);
    assert!(
        last_rendered,
        "last item not painted at scroll end, top={top}"
    );
    assert!(
        last_gap.is_some_and(|gap| gap >= px(16.)),
        "expected the 16px tail spacer below the last message, got {last_gap:?}"
    );

    // Appending a message splices one item in at the end.
    cx.update(|_window, app| {
        library.update(app, |view, cx| {
            let pane_entity = view.selection.as_ref().unwrap().conversation.clone();
            pane_entity.update(cx, |pane, cx| {
                pane.history
                    .as_mut()
                    .unwrap()
                    .messages
                    .push(Message::Assistant {
                        text: "Unique reply 60".into(),
                    });
                pane.message_list.scroll_to_end();
                cx.notify();
            });
        });
    });
    cx.refresh().unwrap();
    cx.run_until_parked();
    cx.refresh().unwrap();
    let (count, _, _, _, _, last_rendered, last_gap) = read_state(cx);
    assert_eq!(count, 121);
    assert!(last_rendered);
    assert!(
        last_gap.is_some_and(|gap| gap >= px(16.)),
        "expected the 16px tail spacer below the last message, got {last_gap:?}"
    );

    // A conversation that fits the viewport top-packs with its
    // prompt 12px from the top, as the old max-offset clamp did
    // (offset 0 when nothing can scroll).
    cx.update(|_window, app| {
        library.update(app, |view, cx| {
            let pane_entity = view.selection.as_ref().unwrap().conversation.clone();
            pane_entity.update(cx, |pane, cx| {
                pane.show_history(Conversation {
                    messages: vec![
                        Message::User {
                            text: "Short prompt\nSecond line\nThird line".into(),
                            attachments: None,
                        },
                        Message::Assistant {
                            text: "Short reply".into(),
                        },
                    ],
                    ..Default::default()
                });
                cx.notify();
            });
        });
    });
    cx.refresh().unwrap();
    cx.run_until_parked();
    settle_anchor(cx);
    let (count, top, _, first_gap, _, last_rendered, last_gap) = read_state(cx);
    assert_eq!(count, 2);
    assert_eq!(top, 0);
    assert_eq!(first_gap, Some(px(12.)));
    assert!(last_rendered);
    assert!(
        last_gap.is_some_and(|gap| gap >= px(16.)),
        "expected the 16px tail spacer below the last message, got {last_gap:?}"
    );

    assert!(!has_thumb(cx));
    // Shrink until only 8px of the final 32px gap overflows.
    let height = cx.debug_bounds("conversation").unwrap().size.height;
    let resize = |cx: &mut gpui::VisualTestContext, height: Pixels| {
        cx.update(|_, app| {
            library.update(app, |view, cx| {
                view.workspace_layout
                    .resize(Divider::Chat, f32::from(height), 900.);
                cx.notify();
            })
        });
        cx.refresh().unwrap();
    };
    resize(cx, height - last_gap.unwrap() + px(24.));
    assert!(has_thumb(cx));
    resize(cx, height);

    // A long history whose latest exchange is short cannot anchor
    // the prompt 12px from the top either: layout walks up into
    // earlier messages to fill the viewport (again the old clamp
    // outcome), so the prompt sits below the top with earlier
    // messages filling the space above it.
    cx.update(|_window, app| {
        library.update(app, |view, cx| {
            let pane_entity = view.selection.as_ref().unwrap().conversation.clone();
            pane_entity.update(cx, |pane, cx| {
                let mut messages = Vec::new();
                for pair in 0..60 {
                    messages.push(Message::User {
                        text: format!("Unique prompt {pair}"),
                        attachments: None,
                    });
                    messages.push(Message::Assistant {
                        text: format!("Unique reply {pair}"),
                    });
                }
                pane.show_history(Conversation {
                    messages,
                    ..Default::default()
                });
                cx.notify();
            });
        });
    });
    cx.refresh().unwrap();
    cx.run_until_parked();
    settle_anchor(cx);
    let (count, top, _, first_gap, prompt_gap, last_rendered, _) = read_state(cx);
    assert_eq!(count, 120);
    assert!(
        top > 0 && top < 118,
        "expected walk-up above the prompt, top={top}"
    );
    assert_eq!(first_gap, None);
    assert!(
        prompt_gap.is_some_and(|gap| gap > px(12.)),
        "expected the prompt below the viewport top, got {prompt_gap:?}"
    );
    assert!(last_rendered);
}

#[gpui::test]
fn prompt_anchor_survives_first_paint_and_reapplies_after_parses_land(cx: &mut TestAppContext) {
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let project = create_project(&projects, "Paper").unwrap();
    cx.update(initialize_app);
    let mut library = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| Library::new(projects.clone(), window, cx));
        library = Some(view.clone());
        Root::new(view, window, cx)
    });
    cx.simulate_resize(gpui::size(px(1440.), px(900.)));
    let library = library.unwrap();
    cx.update(|window, app| {
        library.update(app, |view, cx| {
            view.open_project(project.clone(), window, cx)
        });
    });
    cx.run_until_parked();

    // 120 messages; the final reply is long, so its landed height
    // (vs. the 0px async placeholder) decides whether the anchored
    // prompt's tail fills the viewport.
    cx.update(|_window, app| {
        library.update(app, |view, cx| {
            let pane_entity = view.selection.as_mut().unwrap().conversation.clone();
            pane_entity.update(cx, |pane, cx| {
                let mut messages = Vec::new();
                for pair in 0..60 {
                    messages.push(Message::User {
                        text: format!("Unique prompt {pair}"),
                        attachments: None,
                    });
                    messages.push(Message::Assistant {
                        text: if pair == 59 {
                            format!(
                                "Unique reply {pair}\n\n{}",
                                "Supporting detail. ".repeat(60)
                            )
                        } else {
                            format!("Unique reply {pair}")
                        },
                    });
                }
                pane.show_history(Conversation {
                    messages,
                    ..Default::default()
                });
                cx.notify();
            });
        });
    });
    let pane_state = |cx: &mut gpui::VisualTestContext| {
        cx.update(|_, app| {
            let chat = library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .conversation
                .read(app);
            (
                chat.prompt_anchor.get(),
                chat.reply_parses.get(),
                chat.message_list.logical_scroll_top().item_ix,
                chat.message_list.viewport_bounds().top(),
            )
        })
    };

    // Frame 1: the list paints with placeholder reply heights, async
    // parses are in flight, and the anchor must survive unconsumed
    // (flipped to painted) instead of being spent against 0px
    // heights. The placeholder tail cannot fill the viewport, so
    // layout walks up above the prompt for now.
    cx.refresh().unwrap();
    let (anchor, parses, top, _) = pane_state(cx);
    assert_eq!(anchor, Some((118, true)), "anchor consumed too early");
    assert!(
        parses > 0,
        "expected in-flight reply parses after first paint"
    );
    assert!(top < 118, "placeholder heights should walk up, top={top}");

    // Parses land: the anchor re-applies against final heights
    // (long tail now fills the viewport) and is consumed, leaving
    // the prompt 12px from the viewport top.
    cx.run_until_parked();
    // Refresh is lazy about deferred frames; pump until the
    // two-phase anchor has resolved (bounded).
    for _ in 0..10 {
        cx.refresh().unwrap();
        if pane_state(cx).0.is_none() {
            break;
        }
        cx.run_until_parked();
    }
    let (anchor, parses, top, viewport_top) = pane_state(cx);
    assert_eq!(
        anchor, None,
        "anchor not consumed: parses={parses} top={top}"
    );
    assert_eq!(parses, 0);
    assert_eq!(top, 118);
    let prompt = cx.debug_bounds("chat-message-118").unwrap();
    assert_eq!(prompt.top() - viewport_top, px(12.));
}

#[gpui::test]
fn image_preview_finishing_in_a_background_tab_keeps_settings_in_front(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let project = create_project(&projects, "Paper").unwrap();
    let mut screenshot = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgba8(1, 1)
        .write_to(&mut screenshot, image::ImageFormat::Png)
        .unwrap();
    let attachment = refract_native::conversation::attach_conversation_image(
        &projects,
        &project,
        screenshot.get_ref(),
    )
    .unwrap();
    cx.update(initialize_app);
    let mut tabs = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| crate::project_tabs::ProjectTabs::new(projects, window, cx));
        tabs = Some(view.clone());
        Root::new(view, window, cx)
    });
    let tabs = tabs.unwrap();
    cx.run_until_parked();
    cx.update(|window, app| {
        tabs.update(app, |tabs, cx| tabs.open_project(project, window, cx));
    });
    cx.run_until_parked();
    let workspace = cx.update(|window, app| {
        let workspace = tabs.read(app).active_view().clone();
        workspace.update(app, |view, cx| {
            view.preview_conversation_image(attachment, window, cx);
        });
        tabs.update(app, |tabs, cx| tabs.activate(None, window, cx));
        let home = tabs.read(app).home.clone();
        home.update(app, |view, cx| {
            view.open_settings_fixture(
                crate::settings_view::SettingsFixture::Unavailable,
                window,
                cx,
            );
        });
        workspace
    });
    cx.run_until_parked();
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("settings-header").is_some());
    assert!(cx.debug_bounds("chat-image-full").is_none());
    cx.update(|_, app| {
        let selection = workspace.read(app).selection.as_ref().unwrap();
        assert!(selection.conversation.read(app).image_task.is_none());
    });
}

#[gpui::test]
fn history_image_attachments_load_thumbnails_in_the_virtualized_list(cx: &mut TestAppContext) {
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let project = create_project(&projects, "Paper").unwrap();
    cx.update(initialize_app);
    let mut library = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| Library::new(projects.clone(), window, cx));
        library = Some(view.clone());
        Root::new(view, window, cx)
    });
    cx.simulate_resize(gpui::size(px(1440.), px(900.)));
    let library = library.unwrap();
    cx.update(|window, app| {
        library.update(app, |view, cx| {
            view.open_project(project.clone(), window, cx)
        });
    });
    cx.run_until_parked();

    let mut screenshot = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgba8(1, 1)
        .write_to(&mut screenshot, image::ImageFormat::Png)
        .unwrap();
    let attachment = refract_native::conversation::attach_conversation_image(
        &projects,
        &project,
        screenshot.get_ref(),
    )
    .unwrap();
    cx.update(|_window, app| {
        library.update(app, |view, cx| {
            let pane_entity = view.selection.as_mut().unwrap().conversation.clone();
            pane_entity.update(cx, |pane, cx| {
                pane.show_history(Conversation {
                    messages: vec![
                        Message::User {
                            text: "Look at this".into(),
                            attachments: Some(vec![attachment.clone()]),
                        },
                        Message::Assistant {
                            text: "Seen.".into(),
                        },
                    ],
                    ..Default::default()
                });
                cx.notify();
            });
        });
    });
    cx.refresh().unwrap();
    cx.run_until_parked();
    cx.refresh().unwrap();

    // The visible history image loads its thumbnail (the preview
    // button only renders once a bitmap is loaded) instead of
    // staying an empty placeholder.
    assert!(cx.debug_bounds("chat-message-0").is_some());
    let thumbnail = cx.debug_bounds("preview-attachment");
    assert!(
        thumbnail.is_some(),
        "history thumbnail never loaded: {thumbnail:?}"
    );
}

/// Open a throwaway project at desktop size and settle the initial
/// conversation load. Returns the Library entity.
fn open_test_project(
    cx: &mut TestAppContext,
) -> (
    tempfile::TempDir,
    refract_native::Project,
    Entity<Library>,
    &mut gpui::VisualTestContext,
) {
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let project = create_project(&projects, "Paper").unwrap();
    cx.update(initialize_app);
    let mut library = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let view = cx.new(|cx| Library::new(projects, window, cx));
        library = Some(view.clone());
        Root::new(view, window, cx)
    });
    cx.simulate_resize(gpui::size(px(1440.), px(900.)));
    let library = library.unwrap();
    cx.update(|window, app| {
        library.update(app, |view, cx| {
            view.open_project(project.clone(), window, cx)
        });
    });
    cx.run_until_parked();
    cx.refresh().unwrap();
    (profile, project, library, cx)
}

fn settle_slide(cx: &mut gpui::VisualTestContext) {
    for _ in 0..4 {
        cx.executor().advance_clock(Duration::from_millis(100));
        cx.update(|window, app| window.simulate_next_frame(app));
        cx.refresh().unwrap();
    }
    cx.run_until_parked();
    cx.refresh().unwrap();
}

#[gpui::test]
fn split_sheet_and_expanded_flush_header_layouts(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let (_profile, _project, library, cx) = open_test_project(cx);
    cx.refresh().unwrap();

    // Split mode: floating sheet with 10px side margins below the
    // editor, the docked empty-chat height, the compact handle strip,
    // and the untouched model picker trigger in the composer.
    assert!(cx.debug_bounds("chat-header-label").is_some());
    assert!(cx.debug_bounds("chat-title").is_none());
    let split = cx.debug_bounds("conversation").unwrap();
    assert_eq!(split.size.height, px(280.));
    // The split column is the editor-width half of the workspace
    // (604px), less the sheet's 10px side margins.
    assert_eq!(split.size.width, px(584.));
    assert_eq!(split.left(), px(232. + 10.));
    assert!(cx.debug_bounds("model-picker-trigger").is_some());
    assert!(cx.debug_bounds("chat-grab-pill").is_some());

    // Expanded mode: Clean Flush header (title + active file on one
    // baseline, no pill around the title, no split label) and the
    // sheet filling the whole left column with no card inset.
    let expand = cx.debug_bounds("expand-chat").unwrap().center();
    cx.simulate_click(expand, Modifiers::none());
    settle_slide(cx);
    assert!(cx.debug_bounds("chat-title").is_some());
    assert!(cx.debug_bounds("chat-active-file").is_some());
    assert!(cx.debug_bounds("chat-header-label").is_none());
    assert!(cx.debug_bounds("chat-grab-pill").is_none());
    let expanded = cx.debug_bounds("conversation").unwrap();
    // Standalone fixture: the shell sits below the 42px actions bar.
    // With the preview still beside it, the agent column keeps the
    // editor width (604px) but fills it flush with no card inset.
    assert_eq!(expanded.size.height, px(858.));
    assert_eq!(expanded.size.width, px(604.));
    assert_eq!(expanded.left(), px(232.));
    assert!(cx.debug_bounds("model-picker-trigger").is_some());

    // Back to split: the flush title and grab pill swap roles again.
    let show_editor = cx.debug_bounds("expand-chat").unwrap().center();
    cx.simulate_click(show_editor, Modifiers::none());
    cx.refresh().unwrap();
    cx.executor().advance_clock(Duration::from_millis(199));
    cx.update(|window, app| window.simulate_next_frame(app));
    cx.refresh().unwrap();
    let last_frame = cx.debug_bounds("conversation").unwrap();
    settle_slide(cx);
    assert_eq!(cx.debug_bounds("conversation").unwrap(), split);
    assert!((last_frame.top() - split.top()).abs() <= px(1.));
    assert!((last_frame.bottom() - split.bottom()).abs() <= px(1.));
    assert!(cx.debug_bounds("chat-title").is_none());
    assert!(cx.debug_bounds("chat-header-label").is_some());
    assert!(cx.debug_bounds("chat-grab-pill").is_some());
    let button = cx.debug_bounds("pane-preview").unwrap().center();
    cx.simulate_click(button, Modifiers::none());
    settle_slide(cx);
    cx.update(|_, app| {
        library.update(app, |view, cx| {
            view.selection.as_mut().unwrap().build.sync_error = Some("SyncTeX unavailable".into());
            cx.notify();
        })
    });
    cx.refresh().unwrap();
    let button = cx.debug_bounds("expand-chat").unwrap().center();
    cx.simulate_click(button, Modifiers::none());
    settle_slide(cx);
    let with_banner = cx.debug_bounds("conversation").unwrap();
    assert!(with_banner.top() > expanded.top());
    assert_eq!(with_banner.bottom(), expanded.bottom());
}

#[gpui::test]
fn grab_pill_animates_on_hover_and_drag_and_height_clamps(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let (_profile, _project, library, cx) = open_test_project(cx);
    cx.refresh().unwrap();

    let pill = cx.debug_bounds("chat-grab-pill").unwrap();
    assert_eq!(pill.size, gpui::size(px(44.), px(3.)), "resting pill");

    // Hover eases the pill to its active width over ~160ms.
    cx.simulate_mouse_move(pill.center(), gpui::MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    cx.executor().advance_clock(Duration::from_millis(200));
    cx.update(|window, app| window.simulate_next_frame(app));
    cx.refresh().unwrap();
    assert_eq!(
        cx.debug_bounds("chat-grab-pill").unwrap().size,
        gpui::size(px(56.), px(3.)),
        "hovered pill"
    );

    cx.update(|window, app| window.simulate_mouse_move(point(px(10.), px(10.)), app));
    cx.refresh().unwrap();
    cx.executor().advance_clock(Duration::from_millis(200));
    cx.update(|window, app| window.simulate_next_frame(app));
    cx.refresh().unwrap();
    assert_eq!(cx.debug_bounds("chat-grab-pill").unwrap().size, pill.size);

    // Dragging far up clamps at the chat-height maximum (65% of the
    // 900px workspace height) and keeps the pill active mid-drag.
    let handle = cx.debug_bounds("chat-resize").unwrap().center();
    cx.simulate_mouse_down(handle, gpui::MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    cx.simulate_mouse_move(
        point(handle.x, handle.y - px(80.)),
        gpui::MouseButton::Left,
        Modifiers::none(),
    );
    cx.simulate_mouse_move(
        point(handle.x, px(20.)),
        gpui::MouseButton::Left,
        Modifiers::none(),
    );
    cx.refresh().unwrap();
    cx.executor().advance_clock(Duration::from_millis(200));
    cx.update(|window, app| window.simulate_next_frame(app));
    cx.refresh().unwrap();
    assert_eq!(
        cx.debug_bounds("chat-grab-pill").unwrap().size.width,
        px(56.),
        "pill stays active while dragging"
    );
    assert_eq!(
        cx.debug_bounds("conversation").unwrap().size.height,
        px(585.)
    );
    cx.simulate_mouse_up(
        point(handle.x, px(20.)),
        gpui::MouseButton::Left,
        Modifiers::none(),
    );
    cx.refresh().unwrap();
    cx.executor().advance_clock(Duration::from_millis(200));
    cx.update(|window, app| window.simulate_next_frame(app));
    cx.refresh().unwrap();

    assert_eq!(cx.debug_bounds("chat-grab-pill").unwrap().size, pill.size);

    // Dragging far down clamps at the chat minimum height.
    let handle = cx.debug_bounds("chat-resize").unwrap().center();
    cx.simulate_mouse_down(handle, gpui::MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    cx.simulate_mouse_move(
        point(handle.x, handle.y + px(80.)),
        gpui::MouseButton::Left,
        Modifiers::none(),
    );
    cx.simulate_mouse_move(
        point(handle.x, px(890.)),
        gpui::MouseButton::Left,
        Modifiers::none(),
    );
    cx.simulate_mouse_up(
        point(handle.x, px(890.)),
        gpui::MouseButton::Left,
        Modifiers::none(),
    );
    cx.refresh().unwrap();
    assert_eq!(
        cx.debug_bounds("conversation").unwrap().size.height,
        px(220.)
    );

    // Keyboard focus also activates the pill, and arrow keys resize
    // by their usual 10px step.
    cx.update(|window, app| {
        library.update(app, |view, cx| {
            window.focus(&view.chat_resize_focus, cx);
        });
    });
    cx.simulate_keystrokes("up");
    cx.refresh().unwrap();
    cx.executor().advance_clock(Duration::from_millis(200));
    cx.update(|window, app| window.simulate_next_frame(app));
    cx.refresh().unwrap();
    assert_eq!(
        cx.debug_bounds("chat-grab-pill").unwrap().size.width,
        px(56.),
        "focused pill"
    );
    assert_eq!(
        cx.debug_bounds("conversation").unwrap().size.height,
        px(230.)
    );
}

#[gpui::test]
fn grab_pill_hover_resets_across_expand_collapse(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let (_profile, _project, library, cx) = open_test_project(cx);
    cx.refresh().unwrap();

    // Hover to the active width, then expand via the header button
    // without the pointer ever leaving the handle: MouseExit never
    // fires for the unmounted pill, so the reset must come from the
    // mode flip itself.
    let pill = cx.debug_bounds("chat-grab-pill").unwrap();
    cx.simulate_mouse_move(pill.center(), gpui::MouseButton::Left, Modifiers::none());
    cx.refresh().unwrap();
    cx.executor().advance_clock(Duration::from_millis(200));
    cx.update(|window, app| window.simulate_next_frame(app));
    cx.refresh().unwrap();
    assert_eq!(
        cx.debug_bounds("chat-grab-pill").unwrap().size.width,
        px(56.),
        "hovered pill"
    );
    let pane = cx.update(|_, app| {
        library
            .read(app)
            .selection
            .as_ref()
            .unwrap()
            .conversation
            .clone()
    });
    assert!(cx.update(|_, app| pane.read(app).grab_hovered.get()));

    let expand = cx.debug_bounds("expand-chat").unwrap().center();
    cx.simulate_click(expand, Modifiers::none());
    settle_slide(cx);
    assert!(
        !cx.update(|_, app| pane.read(app).grab_hovered.get()),
        "expanded mode must clear the stuck hover state"
    );

    // Back in split mode the pill rests at its narrow width again
    // instead of appearing stuck active.
    let show_editor = cx.debug_bounds("expand-chat").unwrap().center();
    cx.simulate_click(show_editor, Modifiers::none());
    settle_slide(cx);
    cx.refresh().unwrap();
    assert_eq!(
        cx.debug_bounds("chat-grab-pill").unwrap().size,
        gpui::size(px(44.), px(3.)),
        "pill resets to resting width after collapse/expand round trip"
    );
    let _ = library;
}

#[gpui::test]
fn empty_state_adapts_to_available_height_without_overlapping_composer(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let (_profile, _project, library, cx) = open_test_project(cx);
    cx.refresh().unwrap();

    let set_chat_height = |cx: &mut gpui::VisualTestContext, height: f32| {
        cx.update(|_window, app| {
            library.update(app, |view, cx| {
                view.workspace_layout.resize(
                    refract_native::workspace_layout::Divider::Chat,
                    height,
                    900.,
                );
                cx.notify();
            });
        });
        cx.refresh().unwrap();
        cx.refresh().unwrap();
    };

    assert!(cx.debug_bounds("dismiss-welcome").is_none());

    // Tall: badge, heading, and description, clear of the composer.
    set_chat_height(cx, 340.);
    assert!(cx.debug_bounds("empty-badge").is_some(), "tall badge");
    assert!(
        cx.debug_bounds("empty-description").is_some(),
        "tall description"
    );
    let heading = cx.debug_bounds("empty-heading").unwrap();
    let composer = cx.debug_bounds("chat-composer").unwrap();
    assert!(
        heading.bottom() < composer.top(),
        "tall heading above composer"
    );
    assert!(
        cx.debug_bounds("empty-state").unwrap().bottom() <= composer.top(),
        "empty state never overlaps the composer"
    );

    // Compact: heading only.
    set_chat_height(cx, 270.);
    assert!(
        cx.debug_bounds("empty-badge").is_none(),
        "compact hides badge"
    );
    assert!(
        cx.debug_bounds("empty-description").is_none(),
        "compact hides description"
    );
    let heading = cx.debug_bounds("empty-heading").unwrap();
    assert!(
        heading.bottom() < composer.top(),
        "compact heading above composer"
    );

    // Ultra-compact: a single subtle heading line.
    set_chat_height(cx, 220.);
    assert!(
        cx.debug_bounds("empty-badge").is_none(),
        "ultra hides badge"
    );
    assert!(
        cx.debug_bounds("empty-description").is_none(),
        "ultra hides description"
    );
    let heading = cx.debug_bounds("empty-heading").unwrap();
    let composer = cx.debug_bounds("chat-composer").unwrap();
    assert!(
        heading.bottom() <= composer.top(),
        "ultra heading above composer"
    );
}

#[gpui::test]
fn empty_state_after_conversation_switch_uses_current_pane_height(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let (_profile, _project, library, cx) = open_test_project(cx);
    cx.refresh().unwrap();

    let set_chat_height = |cx: &mut gpui::VisualTestContext, height: f32| {
        cx.update(|_window, app| {
            library.update(app, |view, cx| {
                view.workspace_layout.resize(
                    refract_native::workspace_layout::Divider::Chat,
                    height,
                    900.,
                );
                cx.notify();
            });
        });
        cx.refresh().unwrap();
        cx.refresh().unwrap();
    };
    let show_history = |cx: &mut gpui::VisualTestContext, history: Conversation| {
        cx.update(|_window, app| {
            library.update(app, |view, cx| {
                let pane_entity = view.selection.as_mut().unwrap().conversation.clone();
                pane_entity.update(cx, |pane, cx| {
                    pane.show_history(history);
                    cx.notify();
                });
            });
        });
        cx.refresh().unwrap();
        cx.refresh().unwrap();
    };

    // Tall pane: the measured height records the Tall band.
    set_chat_height(cx, 340.);
    assert!(cx.debug_bounds("empty-badge").is_some(), "tall badge");

    // Show a non-empty conversation in a short pane (measurement
    // stops, and the pane geometry no longer matches the recorded
    // Tall measurement), then a new empty conversation there. The
    // new empty state must estimate and measure against the short
    // pane instead of inheriting the stale Tall band, which would
    // paint the badge and description over the composer.
    show_history(
        cx,
        Conversation {
            messages: vec![
                Message::User {
                    text: "Review please.".into(),
                    attachments: None,
                },
                Message::Assistant {
                    text: "Done.".into(),
                },
            ],
            ..Default::default()
        },
    );
    set_chat_height(cx, 220.);
    show_history(cx, Conversation::default());

    assert!(
        cx.debug_bounds("empty-badge").is_none(),
        "ultra hides badge after conversation switch"
    );
    assert!(
        cx.debug_bounds("empty-description").is_none(),
        "ultra hides description after conversation switch"
    );
    let heading = cx.debug_bounds("empty-heading").unwrap();
    let composer = cx.debug_bounds("chat-composer").unwrap();
    assert!(
        heading.bottom() <= composer.top(),
        "heading above composer after conversation switch"
    );
}

#[gpui::test]
fn expanded_mode_uses_centered_reading_column_and_right_aligned_bubbles(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let (_profile, _project, library, cx) = open_test_project(cx);
    cx.refresh().unwrap();

    // Widen the agent column (it keeps the editor width beside the
    // preview) so the 600px reading column has room to center.
    cx.update(|_window, app| {
        library.update(app, |view, cx| {
            view.workspace_layout.resize(
                refract_native::workspace_layout::Divider::Editor,
                900.,
                1440.,
            );
            cx.notify();
        });
    });
    cx.refresh().unwrap();

    let expand = cx.debug_bounds("expand-chat").unwrap().center();
    cx.simulate_click(expand, Modifiers::none());
    settle_slide(cx);
    assert_eq!(
        cx.debug_bounds("conversation").unwrap().size.width,
        px(900.),
        "expanded column width"
    );

    cx.update(|_window, app| {
        library.update(app, |view, cx| {
            let pane_entity = view.selection.as_mut().unwrap().conversation.clone();
            pane_entity.update(cx, |pane, cx| {
                pane.show_history(Conversation {
                    messages: vec![
                        Message::User {
                            text: "Review the introduction please.".into(),
                            attachments: None,
                        },
                        Message::Assistant {
                            text: "The introduction is clear and well scoped.".into(),
                        },
                    ],
                    ..Default::default()
                });
                cx.notify();
            });
        });
    });
    cx.refresh().unwrap();
    cx.run_until_parked();
    cx.refresh().unwrap();

    // Both rows sit in the centered 600px reading column.
    for (index, selector) in ["chat-message-0", "chat-message-1"].iter().enumerate() {
        let row = cx.debug_bounds(selector).unwrap();
        assert_eq!(row.size.width, px(600.), "reading column row {index}");
    }
    // The user bubble hugs the right edge of the column and never
    // exceeds 82% of its width.
    let row = cx.debug_bounds("chat-message-0").unwrap();
    let bubble = cx.debug_bounds("chat-user-bubble").unwrap();
    assert_eq!(bubble.right(), row.right(), "bubble hugs the right edge");
    assert!(
        bubble.size.width <= (row.size.width * 0.82) + px(1.),
        "bubble within 82%: {bubble:?} in {row:?}"
    );
    assert!(bubble.size.width < row.size.width);
    // The model picker trigger is wired exactly as before.
    assert!(cx.debug_bounds("model-picker-trigger").is_some());
}
