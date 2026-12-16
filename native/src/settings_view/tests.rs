use super::*;
use gpui::{
    Modifiers, ScrollDelta, ScrollEvent, TestAppContext, VisualTestContext, test::TestWindowExt,
};
use gpui_component::Root;
use refract_native::codex_connection::CodexMode;

fn mount_settings<'a>(
    cx: &'a mut TestAppContext,
    profile: &tempfile::TempDir,
) -> (Entity<Library>, &'a mut VisualTestContext) {
    cx.update(|app| {
        crate::initialize_app(app);
        app.set_reduce_motion(true);
    });
    crate::test_support::mount_library(cx, profile.path().join("projects"))
}

fn open_settings(cx: &mut VisualTestContext) {
    cx.simulate_resize(gpui::size(px(1440.), px(900.)));
    cx.refresh().unwrap();
    let trigger = cx.debug_bounds("settings").unwrap();
    cx.simulate_click(trigger.center(), Modifiers::none());
    cx.refresh().unwrap();
    cx.refresh().unwrap();
}

#[gpui::test]
fn settings_opens_at_its_centered_position_with_motion_enabled(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    cx.update(|app| {
        crate::initialize_app(app);
        app.set_reduce_motion(false);
    });
    let (_, cx) = crate::test_support::mount_library(cx, profile.path().join("projects"));
    cx.simulate_resize(gpui::size(px(1440.), px(900.)));
    cx.refresh().unwrap();
    let trigger = cx.debug_bounds("settings").unwrap();
    cx.simulate_click(trigger.center(), Modifiers::none());
    cx.refresh().unwrap();

    let surface = cx.debug_bounds("dialog-0").expect("Settings surface");
    assert!(
        (surface.center().y - px(450.)).abs() <= px(1.),
        "{surface:?}"
    );
}

#[gpui::test]
fn settings_button_shows_restored_focus_only_for_keyboard_input(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    cx.update(|app| {
        crate::initialize_app(app);
        app.set_reduce_motion(true);
    });
    let (_, cx) = crate::test_support::mount_library(cx, profile.path().join("projects"));
    cx.simulate_resize(gpui::size(px(1440.), px(900.)));
    cx.refresh().unwrap();
    let trigger = cx.debug_bounds("settings").unwrap();
    let is_highlighted = |window: &mut Window, app: &mut gpui::App| {
        let sample =
            point(trigger.left() + px(5.), trigger.center().y).scale(window.scale_factor());
        let selection = rgb(Palette::for_theme(app).selection).into();
        window.painted_quads().iter().any(|quad| {
            quad.bounds.contains(&sample)
                && quad.content_mask.bounds.contains(&sample)
                && quad.background.as_solid() == Some(selection)
        })
    };

    cx.simulate_click(trigger.center(), Modifiers::none());
    cx.run_until_parked();
    cx.refresh().unwrap();
    let settings = cx.debug_bounds("dialog-0").unwrap();
    cx.simulate_event(ScrollEvent {
        position: settings.center(),
        delta: ScrollDelta::Pixels(point(px(0.), px(-400.))),
        ..ScrollEvent::default()
    });
    cx.refresh().unwrap();
    let close = cx.debug_bounds("close-settings").unwrap();
    cx.update(|window, app| window.simulate_mouse_move(close.center(), app));
    assert_eq!(
        cx.read(|app| app.debug_state()["windows"][0]["cursor_style"].clone()),
        serde_json::json!(gpui::CursorStyle::PointingHand),
    );
    let picker = cx.debug_bounds("settings-chat-title-model").unwrap();
    cx.update(|window, app| window.simulate_mouse_move(picker.center(), app));
    assert_eq!(
        cx.read(|app| app.debug_state()["windows"][0]["cursor_style"].clone()),
        serde_json::json!(gpui::CursorStyle::PointingHand),
    );
    cx.update(|window, _| {
        assert_eq!(window.find("check-updates").disabled(), Some(true));
    });
    let close = cx.debug_bounds("close-settings").unwrap();
    cx.update(|window, app| window.simulate_mouse_move(close.center(), app));
    cx.simulate_click(close.center(), Modifiers::none());
    cx.run_until_parked();
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("settings-dialog").is_none());
    assert!(!cx.update(is_highlighted));

    cx.simulate_keystrokes("enter");
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("settings-dialog").is_some());
    cx.simulate_keystrokes("escape");
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("settings-dialog").is_none());
    assert!(cx.update(is_highlighted));
}

#[gpui::test]
fn settings_tabs_from_codex_connection_to_an_account_action(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let (library, cx) = mount_settings(cx, &profile);
    cx.simulate_resize(gpui::size(px(900.), px(200.)));
    cx.update(|window, app| library.update(app, |library, cx| library.open_settings(window, cx)));
    cx.refresh().unwrap();
    cx.refresh().unwrap();
    let viewport = cx.debug_bounds("settings-scroll").unwrap();
    // Opening focuses the Codex selector, which the redesign moved
    // below Appearance and Startup; at this height it starts below
    // the fold, so opening must reveal it (and its row) instead of
    // resetting the scroll to the top with the focus out of view.
    let selector = cx.debug_bounds("settings-codex-connection").unwrap();
    assert!(
        selector.top() >= viewport.top() && selector.bottom() <= viewport.bottom(),
        "{selector:?} {viewport:?}"
    );
    cx.simulate_keystrokes("tab");
    cx.refresh().unwrap();
    cx.refresh().unwrap();
    let revealed = cx.debug_bounds("continue-with-chatgpt").unwrap();
    cx.update(|window, app| {
        assert!(
            library
                .read(app)
                .settings
                .account
                .section()
                .focused_action(window)
                .is_some()
        );
    });
    assert!(
        revealed.top() >= viewport.top() && revealed.bottom() <= viewport.bottom(),
        "{revealed:?} {viewport:?}"
    );
}

#[gpui::test]
fn settings_keeps_sign_out_visible_during_antigravity_refresh(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    cx.update(crate::initialize_app);
    let (library, cx) = crate::test_support::mount_library(cx, profile.path().join("projects"));

    cx.update(|window, app| {
        library.update(app, |library, cx| {
            library.settings.antigravity_connection = AntigravityConnection::SignedIn;
            library.open_settings(window, cx);

            // Inspect the dialog before the background result can be applied.
            let dialog = library.settings.dialog_contents();
            assert_eq!(
                dialog.antigravity_connection,
                AntigravityConnection::SignedIn
            );
            assert!(dialog.antigravity_action.is_none());
            assert!(dialog.antigravity_status.is_none());
        });
    });
}

#[gpui::test]
fn settings_antigravity_install_and_busy_states(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let (library, cx) = mount_settings(cx, &profile);
    cx.simulate_resize(gpui::size(px(1440.), px(900.)));
    cx.update(|window, app| {
        library.update(app, |library, cx| {
            library.open_settings_fixture(SettingsFixture::Unavailable, window, cx);
        })
    });
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("settings-antigravity-feedback").is_none());
    cx.update(|window, _| {
        let button = window.find("settings-antigravity-sign-in");
        assert_eq!(button.label(), Some("Sign in with Google"));
        assert_ne!(button.disabled(), Some(true));
    });
    cx.simulate_keystrokes("escape");
    cx.refresh().unwrap();
    cx.update(|window, app| {
        library.update(app, |library, cx| {
            library.show_settings_dialog(window, cx, |_| {});
        })
    });
    for (connection, action, id, busy_label) in [
        (
            AntigravityConnection::NotInstalled,
            AntigravityAction::SignIn,
            "settings-antigravity-sign-in",
            "Signing in…",
        ),
        (
            AntigravityConnection::SignedIn,
            AntigravityAction::SignOut,
            "settings-antigravity-sign-out",
            "Signing out…",
        ),
    ] {
        cx.update(|_, app| {
            library.update(app, |library, cx| {
                library.settings.antigravity_connection = connection;
                library.settings.antigravity_work = None;
                cx.notify();
            })
        });
        cx.refresh().unwrap();
        cx.update(|window, app| {
            library.update(app, |library, cx| {
                window.focus(&library.settings.antigravity_sign_in_focus, cx);
                library.settings.antigravity_work = Some(AntigravityWork {
                    action,
                    cancel: Arc::new(AtomicBool::new(false)),
                });
                cx.notify();
            })
        });
        cx.refresh().unwrap();
        cx.update(|window, app| {
            let button = window.find(id);
            assert_eq!(button.label(), Some(busy_label));
            assert_eq!(button.disabled(), Some(true));
            assert!(
                library
                    .read(app)
                    .settings
                    .antigravity_sign_in_focus
                    .is_focused(window)
            );
        });
    }
}

#[gpui::test]
fn settings_offers_opencode_install_until_the_cli_is_present(cx: &mut TestAppContext) {
    if !opencode_install_supported() {
        return;
    }
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let (library, cx) = mount_settings(cx, &profile);
    cx.update(|window, app| {
        library.update(app, |library, cx| {
            library.open_settings(window, cx);
            library.settings.opencode_installed = false;
            cx.notify();
        });
    });
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("settings-opencode-install").is_some());

    cx.update(|_, app| {
        library.update(app, |library, cx| {
            library.settings.opencode_installed = true;
            cx.notify();
        });
    });
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("settings-opencode-install").is_none());
}

#[gpui::test]
fn settings_read_and_save_the_existing_update_track(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    UpdateTrack::Beta.save(profile.path()).unwrap();
    let (library, cx) = mount_settings(cx, &profile);
    open_settings(cx);
    let surface = cx.debug_bounds("dialog-0").expect("Settings surface");
    assert!(
        (surface.center().y - px(450.)).abs() <= px(1.),
        "{surface:?}"
    );
    cx.update(|window, app| {
        let settings = &library.read(app).settings;
        let selector = settings.track_select.read(app);
        assert_eq!(selector.selected_value(), Some(&UpdateTrack::Beta));
        assert!(settings.account.focus_handle(app).is_focused(window));
        assert!(settings.updater.is_none());
        assert!(!settings.dialog_contents().check_available);
    });
    cx.run_until_parked();
    cx.update(|_, app| {
        use crate::conversation_view::models::{Model, ModelPicker};
        use refract_native::{assistant_preferences::AssistantConnection, conversation::Provider};

        library.update(app, |library, cx| {
            let provider = Provider::Antigravity;
            let picker = ModelPicker::title_catalog(
                provider,
                AssistantConnection::Antigravity,
                vec![Model::antigravity_title_fixture()],
                profile.path(),
                None,
                cx,
            );
            library.settings.title_controls.as_mut().unwrap().sources = vec![(provider, picker)];
            cx.notify();
        });
    });
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("reset-title-model").is_none());
    // STORAGE sits above AI PROVIDERS now, so reveal the title picker
    // by focusing it (the same path keyboard tabbing takes) before
    // clicking it at the capture size.
    cx.update(|window, app| {
        let focus = library
            .read(app)
            .settings
            .title_controls
            .as_ref()
            .unwrap()
            .focus()
            .clone();
        window.focus(&focus, app);
    });
    cx.refresh().unwrap();
    cx.refresh().unwrap();
    let title_model = cx.debug_bounds("settings-chat-title-model").unwrap();
    cx.simulate_click(title_model.center(), Modifiers::none());
    cx.refresh().unwrap();
    let menu = cx.debug_bounds("model-menu").unwrap();
    let overlap = menu.intersect(&surface);
    assert!(overlap.size.width > px(0.) && overlap.size.height > px(0.));
    cx.update(|window, _| {
        let scale = window.scale_factor();
        let quads = window.painted_quads();
        let sample = overlap.center().scale(scale);
        let draw_order = |bounds: gpui::Bounds<Pixels>| {
            let bounds = bounds.scale(scale);
            quads
                .iter()
                .find(|quad| {
                    quad.background.as_solid().is_some()
                        && quad.content_mask.bounds.contains(&sample)
                        && f64::from(quad.bounds.left() - bounds.left()).abs() <= 1.
                        && f64::from(quad.bounds.top() - bounds.top()).abs() <= 1.
                        && f64::from(quad.bounds.right() - bounds.right()).abs() <= 1.
                        && f64::from(quad.bounds.bottom() - bounds.bottom()).abs() <= 1.
                })
                .unwrap_or_else(|| panic!("Missing surface quad at {bounds:?}"))
                .order
        };
        assert!(draw_order(menu) > draw_order(surface));
    });
    let filter = cx.debug_bounds("filter-antigravity").unwrap();
    cx.simulate_click(filter.center(), Modifiers::none());
    cx.refresh().unwrap();
    let model = cx.debug_bounds("model/antigravity/gemini-title").unwrap();
    cx.simulate_click(model.center(), Modifiers::none());
    cx.refresh().unwrap();
    let selected = crate::conversation_view::titles::TitleSettings::load(profile.path()).unwrap();
    assert_eq!(selected.provider, "antigravity");
    assert_eq!(selected.model, "gemini-title");
    assert_eq!(selected.effort.as_deref(), Some("low"));
    cx.simulate_keystrokes("escape");
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("model-menu").is_none());
    assert!(cx.debug_bounds("settings-dialog").is_some());
    let title_model = cx.debug_bounds("settings-chat-title-model").unwrap();
    let reset = cx.debug_bounds("reset-title-model").unwrap();
    assert_eq!(title_model.center().y, reset.center().y);
    assert!(title_model.right() < reset.left());
    cx.simulate_click(reset.center(), Modifiers::none());
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("reset-title-model").is_none());
    assert!(crate::conversation_view::titles::TitleSettings::load(profile.path()).is_none());
    cx.update(|window, app| {
        let settings = &library.read(app).settings;
        assert!(
            settings
                .title_controls
                .as_ref()
                .unwrap()
                .focus()
                .is_focused(window)
        );
    });
    let track = cx.debug_bounds("settings-update-track").unwrap();
    assert_eq!(track.size.width, px(150.));
    assert_eq!(surface.size.width, px(560.));

    cx.simulate_resize(gpui::size(px(900.), px(650.)));
    cx.refresh().unwrap();
    cx.refresh().unwrap();
    let compact = cx.debug_bounds("dialog-0").unwrap();
    assert!((compact.center().y - px(325.)).abs() <= px(1.));
    assert!((compact.size.height - px(552.5)).abs() <= px(1.));
    let header = cx.debug_bounds("settings-header").unwrap();
    let body = cx.debug_bounds("settings-scroll").unwrap();
    cx.update(|window, _| {
        assert_eq!(window.find("settings-header").bounds(), header);
    });
    let close = cx.debug_bounds("close-settings").unwrap();
    let initial_check = cx.debug_bounds("check-updates").unwrap();
    assert!(header.bottom() <= body.top());
    assert!(header.contains(&close.center()));
    assert!(initial_check.bottom() > body.bottom());
    cx.simulate_event(ScrollEvent {
        position: body.center(),
        delta: ScrollDelta::Pixels(point(px(0.), -body.size.height)),
        ..ScrollEvent::default()
    });
    cx.refresh().unwrap();
    let scrolled = cx.debug_bounds("check-updates").unwrap();
    assert!(scrolled.top() < initial_check.top());
    assert!(scrolled.bottom() <= body.bottom());
    assert_eq!(cx.debug_bounds("settings-header"), Some(header));
    cx.update(|window, app| {
        library.update(app, |library, cx| {
            window.focus(&library.settings.close_focus, cx)
        });
    });
    cx.refresh().unwrap();
    assert_eq!(cx.debug_bounds("close-settings"), Some(close));
    assert_eq!(cx.debug_bounds("check-updates"), Some(scrolled));

    cx.simulate_resize(gpui::size(px(1440.), px(900.)));
    cx.refresh().unwrap();
    cx.refresh().unwrap();
    let track = cx.debug_bounds("settings-update-track").unwrap();
    cx.simulate_click(
        gpui::point(track.right() - px(12.), track.center().y),
        Modifiers::none(),
    );
    cx.refresh().unwrap();
    cx.update(|window, app| {
        use gpui::Focusable;
        let settings = &library.read(app).settings;
        assert!(
            settings
                .track_select
                .read(app)
                .focus_handle(app)
                .is_focused(window)
        );
    });
    cx.simulate_keystrokes("up enter");
    cx.run_until_parked();
    cx.update(|window, app| {
        library.update(app, |library, cx| {
            library.account_action(
                crate::account_settings_view::AccountAction::Select(CodexMode::Cli),
                window,
                cx,
            );
        });
    });
    cx.run_until_parked();
    assert_eq!(UpdateTrack::load(profile.path()), UpdateTrack::Stable);
    assert_eq!(CodexMode::load(profile.path()), CodexMode::Cli);
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    cx.update(|window, app| {
        let settings = &library.read(app).settings;
        assert!(!settings.dialog_open());
        assert!(settings.open_focus.is_focused(window));
    });
}

#[gpui::test]
fn settings_ready_update_actions_are_grouped_and_paint_in_both_themes(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let (library, cx) = mount_settings(cx, &profile);
    cx.simulate_resize(gpui::size(px(1440.), px(900.)));
    cx.refresh().unwrap();
    cx.update(|window, app| {
        library.update(app, |library, cx| {
            library.open_settings_fixture(SettingsFixture::Ready, window, cx);
        })
    });
    // Startup sits above Updates, so scroll the updates row into view.
    let surface = cx.debug_bounds("dialog-0").unwrap();
    cx.simulate_event(ScrollEvent {
        position: surface.center(),
        delta: ScrollDelta::Pixels(point(px(0.), px(-1000.))),
        ..ScrollEvent::default()
    });
    cx.refresh().unwrap();
    for theme in [
        gpui_component::ThemeMode::Dark,
        gpui_component::ThemeMode::Light,
    ] {
        cx.update(|window, app| Theme::change(theme, Some(window), app));
        cx.refresh().unwrap();
        cx.refresh().unwrap();
        let updates = cx.debug_bounds("settings-updates").unwrap();
        let row = cx.debug_bounds("settings-version-row").unwrap();
        let version = cx.debug_bounds("settings-installed-version").unwrap();
        let status = cx.debug_bounds("settings-update-status").unwrap();
        let actions = cx.debug_bounds("settings-update-actions").unwrap();
        let check = cx.debug_bounds("check-updates").unwrap();
        let restart = cx.debug_bounds("restart-update").unwrap();
        assert!(updates.contains(&row.center()));
        assert!(row.contains(&check.center()) && row.contains(&restart.center()));
        assert!(version.contains(&status.center()));
        assert!(actions.top() >= version.bottom() + px(10.));
        assert_eq!(check.center().y, restart.center().y);
        assert!(check.right() < restart.left() && restart.right() == actions.right());
        cx.update(|window, app| {
            let palette = Palette::for_theme(app);
            let sample =
                point(restart.left() + px(6.), restart.center().y).scale(window.scale_factor());
            assert!(window.painted_quads().iter().any(|quad| {
                quad.bounds.contains(&sample)
                    && quad.content_mask.bounds.contains(&sample)
                    && quad.background.as_solid() == Some(rgb(palette.accent).into())
            }));
        });
    }
    cx.simulate_resize(gpui::size(px(900.), px(510.)));
    cx.refresh().unwrap();
    cx.refresh().unwrap();
    let header = cx.debug_bounds("settings-header").unwrap();
    let body = cx.debug_bounds("settings-scroll").unwrap();
    let initial_check = cx.debug_bounds("check-updates").unwrap();
    assert!(initial_check.bottom() > body.bottom());
    cx.update(|window, app| {
        library.update(app, |library, cx| {
            window.focus(&library.settings.track_select.read(cx).focus_handle(cx), cx);
        })
    });
    cx.refresh().unwrap();
    cx.simulate_keystrokes("tab");
    cx.refresh().unwrap();
    cx.refresh().unwrap();
    cx.update(|window, app| {
        assert!(library.read(app).settings.check_focus.is_focused(window));
    });
    assert!(cx.debug_bounds("check-updates").unwrap().bottom() <= body.bottom());
    assert_eq!(cx.debug_bounds("settings-header"), Some(header));
}

#[gpui::test]
fn settings_downloading_progress_is_contained_in_both_themes(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let (library, cx) = mount_settings(cx, &profile);
    cx.simulate_resize(gpui::size(px(1440.), px(900.)));
    for theme in [
        gpui_component::ThemeMode::Dark,
        gpui_component::ThemeMode::Light,
    ] {
        for percent in [64, 150] {
            cx.update(|window, app| {
                Theme::change(theme, Some(window), app);
                library.update(app, |library, cx| {
                    library.open_settings_fixture(
                        SettingsFixture::Downloading(percent),
                        window,
                        cx,
                    );
                });
            });
            cx.refresh().unwrap();
            // Startup sits above Updates, so scroll the updates row into view.
            let surface = cx.debug_bounds("dialog-0").unwrap();
            cx.simulate_event(ScrollEvent {
                position: surface.center(),
                delta: ScrollDelta::Pixels(point(px(0.), px(-1000.))),
                ..ScrollEvent::default()
            });
            cx.refresh().unwrap();
            let row = cx.debug_bounds("settings-version-row").unwrap();
            let status = cx.debug_bounds("settings-update-status").unwrap();
            let progress = cx.debug_bounds("settings-update-progress").unwrap();
            assert!(row.contains(&status.center()));
            assert_eq!(progress.intersect(&row), progress);
            cx.update(|window, app| {
                assert_eq!(window.find("check-updates").disabled(), Some(true));
                let palette = Palette::for_theme(app);
                let progress = progress.scale(window.scale_factor());
                let quads = window.painted_quads();
                let bar = |color| {
                    quads
                        .iter()
                        .find(|quad| {
                            quad.background.as_solid() == Some(rgb(color).into())
                                && progress.contains(&quad.bounds.center())
                        })
                        .unwrap()
                        .bounds
                };
                let track = bar(palette.input_border);
                let fill = bar(palette.focus);
                let expected_width = track.size.width.0 * f32::from(percent.min(100)) / 100.;
                assert_eq!(fill.left(), track.left());
                assert!(fill.right() <= track.right());
                assert!((fill.size.width.0 - expected_width).abs() < 1.1);
            });
            cx.simulate_keystrokes("escape");
            cx.refresh().unwrap();
        }
    }
}

#[gpui::test]
fn settings_codex_session_without_runtime_needs_setup(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let (library, cx) = mount_settings(cx, &profile);
    cx.simulate_resize(gpui::size(px(1440.), px(900.)));
    cx.update(|window, app| {
        library.update(app, |library, cx| {
            library.open_settings_fixture(SettingsFixture::Connected, window, cx);
            let mut account = library.settings.account.section();
            account.set_fixture_runtime(false, true);
            let (status, _, connected) = account.connection_status();
            assert_eq!(status, "Setup needed");
            assert!(!connected);
        });
    });
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("reset-title-model").is_some());
}

#[gpui::test]
fn settings_startup_behavior_syncs_on_open_and_persists_through_the_picker(
    cx: &mut TestAppContext,
) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let startup_path =
        refract_native::profile_path::Profile::new(profile.path()).startup_tabs_file();
    refract_native::startup_tabs::StartupTabs {
        restore_tabs_on_startup: true,
        ..Default::default()
    }
    .save(&startup_path)
    .unwrap();
    let (library, cx) = mount_settings(cx, &profile);
    open_settings(cx);
    // Startup sits below Appearance, and opening synced the picker from
    // the persisted record rather than the construction-time default.
    let startup = cx.debug_bounds("settings-startup").unwrap();
    let behavior = cx.debug_bounds("settings-startup-behavior").unwrap();
    assert!(startup.contains(&behavior.center()));
    cx.update(|_, app| {
        let settings = &library.read(app).settings;
        assert!(settings.restore_tabs_on_startup);
        let selector = settings.startup_select.read(app);
        assert_eq!(selector.selected_value(), Some(&true));
    });
    // Expand the picker and choose "Close all tabs" (up from Remember).
    cx.simulate_click(
        gpui::point(behavior.right() - px(12.), behavior.center().y),
        Modifiers::none(),
    );
    cx.refresh().unwrap();
    cx.update(|window, app| {
        use gpui::Focusable;
        let settings = &library.read(app).settings;
        assert!(
            settings
                .startup_select
                .read(app)
                .focus_handle(app)
                .is_focused(window)
        );
    });
    cx.simulate_keystrokes("up enter");
    cx.run_until_parked();
    cx.refresh().unwrap();
    cx.update(|_, app| {
        let settings = &library.read(app).settings;
        assert!(!settings.restore_tabs_on_startup);
        let selector = settings.startup_select.read(app);
        assert_eq!(selector.selected_value(), Some(&false));
    });
    assert!(
        !refract_native::startup_tabs::StartupTabs::load(&startup_path).restore_tabs_on_startup
    );
    // Expand again and choose "Remember open tabs" (down from Close).
    let behavior = cx.debug_bounds("settings-startup-behavior").unwrap();
    cx.simulate_click(
        gpui::point(behavior.right() - px(12.), behavior.center().y),
        Modifiers::none(),
    );
    cx.refresh().unwrap();
    cx.simulate_keystrokes("down enter");
    cx.run_until_parked();
    cx.refresh().unwrap();
    cx.update(|_, app| {
        let settings = &library.read(app).settings;
        assert!(settings.restore_tabs_on_startup);
        let selector = settings.startup_select.read(app);
        assert_eq!(selector.selected_value(), Some(&true));
    });
    assert!(refract_native::startup_tabs::StartupTabs::load(&startup_path).restore_tabs_on_startup);
}

#[gpui::test]
fn settings_keybinds_tab_switches_filters_and_resets(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    use gpui::Focusable as _;

    let profile = tempfile::tempdir().unwrap();
    let (library, cx) = mount_settings(cx, &profile);
    cx.simulate_resize(gpui::size(px(1440.), px(900.)));
    cx.refresh().unwrap();
    let trigger = cx.debug_bounds("settings").unwrap();
    cx.simulate_click(trigger.center(), Modifiers::none());
    cx.refresh().unwrap();

    // General is active by default, with no count badge on Keybinds.
    assert!(cx.debug_bounds("settings-tabs").is_some());
    assert!(cx.debug_bounds("settings-tab-keybinds-count").is_none());
    assert!(cx.debug_bounds("settings-startup").is_some());
    cx.update(|_, app| {
        assert_eq!(library.read(app).settings.active_tab, SettingsTab::General);
    });

    // Switch to Keybinds by click; shortcut rows render.
    let keybinds_tab = cx.debug_bounds("settings-tab-keybinds").unwrap();
    cx.simulate_click(keybinds_tab.center(), Modifiers::none());
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("settings-keybind-project.reopen").is_some());
    assert!(cx.debug_bounds("settings-keybind-project.search").is_some());
    assert!(cx.debug_bounds("settings-keybind-pdf.synctex").is_some());
    assert!(cx.debug_bounds("settings-startup").is_none());
    cx.update(|_, app| {
        assert_eq!(library.read(app).settings.active_tab, SettingsTab::Keybinds);
    });

    // Scroll down, then keyboard-switch tabs: the scroll resets.
    let surface = cx.debug_bounds("dialog-0").unwrap();
    cx.simulate_event(ScrollEvent {
        position: surface.center(),
        delta: ScrollDelta::Pixels(point(px(0.), px(-400.))),
        ..ScrollEvent::default()
    });
    cx.refresh().unwrap();
    cx.update(|window, app| {
        let (offset_y, general_focus) = {
            let settings = &library.read(app).settings;
            (
                settings.scroll_handle.as_ref().unwrap().offset().y,
                settings.general_focus.clone(),
            )
        };
        assert!(offset_y < px(0.));
        window.focus(&general_focus, app);
    });
    cx.refresh().unwrap();
    cx.simulate_keystrokes("right");
    cx.refresh().unwrap();
    cx.update(|window, app| {
        let settings = &library.read(app).settings;
        assert_eq!(settings.active_tab, SettingsTab::Keybinds);
        assert!(settings.keybinds_focus.is_focused(window));
        assert_eq!(
            settings.scroll_handle.as_ref().unwrap().offset(),
            point(px(0.), px(0.))
        );
    });
    cx.simulate_keystrokes("left");
    cx.refresh().unwrap();
    cx.update(|window, app| {
        let settings = &library.read(app).settings;
        assert_eq!(settings.active_tab, SettingsTab::General);
        assert!(settings.general_focus.is_focused(window));
    });
    // Modified arrows are not tab shortcuts and must not switch
    // (a plain Right from here would go to Keybinds).
    cx.simulate_keystrokes("ctrl-right");
    cx.refresh().unwrap();
    cx.update(|_, app| {
        assert_eq!(library.read(app).settings.active_tab, SettingsTab::General);
    });
    cx.simulate_keystrokes("shift-right");
    cx.refresh().unwrap();
    cx.update(|_, app| {
        assert_eq!(library.read(app).settings.active_tab, SettingsTab::General);
    });
    cx.simulate_keystrokes("enter");
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("settings-startup").is_some());
    cx.simulate_keystrokes("right");
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("settings-keybind-project.reopen").is_some());

    // Filter by the reopen shortcut: only that row remains.
    let filter = cx.debug_bounds("settings-keybinds-filter").unwrap();
    cx.simulate_click(filter.center(), Modifiers::none());
    cx.refresh().unwrap();
    cx.update(|window, app| {
        let query = library.read(app).settings.keybinds_query.clone();
        assert!(query.read(app).focus_handle(app).is_focused(window));
    });
    cx.simulate_input("reopen");
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("settings-keybind-project.reopen").is_some());
    assert!(cx.debug_bounds("settings-keybind-project.new").is_none());
    assert!(cx.debug_bounds("settings-keybind-project.search").is_none());

    // Escape clears the filter instead of closing Settings.
    cx.simulate_keystrokes("escape");
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("dialog-0").is_some());
    assert!(cx.debug_bounds("settings-keybind-project.new").is_some());
    cx.update(|_, app| {
        let settings = &library.read(app).settings;
        assert_eq!(settings.active_tab, SettingsTab::Keybinds);
        assert!(settings.keybinds_query.read(app).value().is_empty());
    });

    // Whitespace-only text is still clearable: the × shows, and
    // Escape clears it without closing Settings.
    cx.simulate_input(" ");
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("settings-keybinds-clear").is_some());
    cx.simulate_keystrokes("escape");
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("dialog-0").is_some());
    assert!(cx.debug_bounds("settings-keybind-project.new").is_some());
    cx.update(|_, app| {
        assert!(
            library
                .read(app)
                .settings
                .keybinds_query
                .read(app)
                .value()
                .is_empty()
        );
    });

    // An unmatched query shows the empty state; its button clears.
    cx.simulate_input("zzzz");
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("settings-keybinds-empty").is_some());
    let clear = cx.debug_bounds("settings-keybinds-clear-filter").unwrap();
    cx.simulate_click(clear.center(), Modifiers::none());
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("settings-keybinds-empty").is_none());
    assert!(cx.debug_bounds("settings-keybind-project.reopen").is_some());

    // Escape with an empty filter closes Settings as usual, and
    // reopening resets to General with an empty filter.
    cx.simulate_keystrokes("escape");
    cx.refresh().unwrap();
    cx.update(|_, app| assert!(!library.read(app).settings.dialog_open()));
    let trigger = cx.debug_bounds("settings").unwrap();
    cx.simulate_click(trigger.center(), Modifiers::none());
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("settings-startup").is_some());
    cx.update(|_, app| {
        let settings = &library.read(app).settings;
        assert_eq!(settings.active_tab, SettingsTab::General);
        assert!(settings.keybinds_query.read(app).value().is_empty());
    });
}

#[gpui::test]
fn settings_theme_segments_persist_and_apply_each_preference(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let theme_path = Profile::new(profile.path()).theme_preference_file();
    let (library, cx) = mount_settings(cx, &profile);
    cx.simulate_resize(gpui::size(px(1440.), px(900.)));
    cx.refresh().unwrap();
    // The test window appearance is Light, and the default Follow
    // system preference syncs to it when the home tab is created.
    cx.update(|_, app| {
        assert_eq!(
            crate::palette::theme_preference(app),
            ThemePreference::System
        );
        assert_eq!(Theme::global(app).mode, gpui_component::ThemeMode::Light);
    });
    assert_eq!(
        theme_subtitle(ThemePreference::System, false),
        "Follows your system appearance (currently Light)."
    );
    assert_eq!(
        theme_subtitle(ThemePreference::System, true),
        "Follows your system appearance (currently Dark)."
    );
    assert_eq!(
        theme_subtitle(ThemePreference::Light, true),
        "Always use light appearance."
    );
    assert_eq!(
        theme_subtitle(ThemePreference::Dark, false),
        "Always use dark appearance."
    );

    let trigger = cx.debug_bounds("settings").unwrap();
    cx.simulate_click(trigger.center(), Modifiers::none());
    cx.refresh().unwrap();
    cx.refresh().unwrap();
    let appearance = cx.debug_bounds("settings-appearance").unwrap();
    let track = cx.debug_bounds("settings-theme").unwrap();
    assert_eq!(track.size.height, px(32.));
    assert!(appearance.contains(&track.center()));
    let light = cx.debug_bounds("settings-theme-light").unwrap();
    let dark = cx.debug_bounds("settings-theme-dark").unwrap();
    let system = cx.debug_bounds("settings-theme-system").unwrap();
    for segment in [light, dark, system] {
        assert_eq!(segment.size.width, px(32.));
        assert_eq!(segment.size.height, px(24.));
        assert_eq!(segment.center().y, track.center().y);
    }
    assert!(light.right() <= dark.left() && dark.right() <= system.left());
    // Follow system is selected initially, so the thumb sits on it.
    let thumb = cx.debug_bounds("settings-theme-thumb").unwrap();
    assert_eq!(thumb.left(), system.left());
    assert_eq!(thumb.top(), system.top());

    // Hovering a segment marks it hovered (its icon shifts from
    // muted to text color on the next render).
    cx.update(|window, app| window.simulate_mouse_move(dark.center(), app));
    cx.refresh().unwrap();
    cx.update(|_, app| {
        assert_eq!(
            library.read(app).settings.dialog_contents().theme_hovered,
            Some(ThemePreference::Dark)
        );
    });

    // Dark segment: preference, theme, palette, subtitle, and the
    // persisted record all follow the click.
    cx.simulate_click(dark.center(), Modifiers::none());
    cx.refresh().unwrap();
    cx.update(|_, app| {
        assert_eq!(crate::palette::theme_preference(app), ThemePreference::Dark);
        assert_eq!(Theme::global(app).mode, gpui_component::ThemeMode::Dark);
        assert_eq!(Palette::for_theme(app), Palette::dark());
        let settings = &library.read(app).settings;
        assert_eq!(settings.theme_preference, ThemePreference::Dark);
        assert_eq!(
            settings.dialog_contents().theme_preference,
            ThemePreference::Dark
        );
    });
    cx.run_until_parked();
    assert_eq!(ThemePreference::load(&theme_path), ThemePreference::Dark);
    assert_eq!(cx.debug_bounds("settings-theme-thumb").unwrap(), dark);

    // Light segment.
    let light = cx.debug_bounds("settings-theme-light").unwrap();
    cx.simulate_click(light.center(), Modifiers::none());
    cx.refresh().unwrap();
    cx.update(|_, app| {
        assert_eq!(
            crate::palette::theme_preference(app),
            ThemePreference::Light
        );
        assert_eq!(Theme::global(app).mode, gpui_component::ThemeMode::Light);
        assert_eq!(Palette::for_theme(app), Palette::light());
    });
    cx.run_until_parked();
    assert_eq!(ThemePreference::load(&theme_path), ThemePreference::Light);
    assert_eq!(cx.debug_bounds("settings-theme-thumb").unwrap(), light);

    // Follow system segment resolves against the (Light) window.
    let system = cx.debug_bounds("settings-theme-system").unwrap();
    cx.simulate_click(system.center(), Modifiers::none());
    cx.refresh().unwrap();
    cx.update(|_, app| {
        assert_eq!(
            crate::palette::theme_preference(app),
            ThemePreference::System
        );
        assert_eq!(Theme::global(app).mode, gpui_component::ThemeMode::Light);
    });
    cx.run_until_parked();
    assert_eq!(ThemePreference::load(&theme_path), ThemePreference::System);
    assert_eq!(cx.debug_bounds("settings-theme-thumb").unwrap(), system);
}

#[gpui::test]
fn settings_theme_keyboard_arrows_cycle_and_select(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let (library, cx) = mount_settings(cx, &profile);
    open_settings(cx);

    // Focus the selected (Follow system) segment and arrow through
    // the modes; focus follows selection.
    cx.update(|window, app| {
        let focus = library.read(app).settings.theme_focuses[2].clone();
        window.focus(&focus, app);
    });
    cx.refresh().unwrap();
    let assert_state = |cx: &mut VisualTestContext, preference: ThemePreference| {
        cx.refresh().unwrap();
        cx.update(|window, app| {
            assert_eq!(crate::palette::theme_preference(app), preference);
            assert!(
                library
                    .read(app)
                    .settings
                    .theme_focuses
                    .iter()
                    .any(|focus| focus.is_focused(window))
            );
        });
    };
    cx.simulate_keystrokes("right"); // System -> Light (wraps)
    assert_state(cx, ThemePreference::Light);
    cx.simulate_keystrokes("right"); // Light -> Dark
    assert_state(cx, ThemePreference::Dark);
    cx.update(|_, app| {
        assert_eq!(Theme::global(app).mode, gpui_component::ThemeMode::Dark);
    });
    cx.simulate_keystrokes("left"); // Dark -> Light
    assert_state(cx, ThemePreference::Light);
    cx.simulate_keystrokes("left"); // Light -> System (wraps back)
    assert_state(cx, ThemePreference::System);

    // Space selects the focused segment even when focus was moved
    // without an arrow key.
    cx.update(|window, app| {
        let focus = library.read(app).settings.theme_focuses[1].clone();
        window.focus(&focus, app);
    });
    cx.simulate_keystrokes("space");
    assert_state(cx, ThemePreference::Dark);
}

#[gpui::test]
fn settings_theme_system_follows_appearance_and_explicit_preferences_override(
    cx: &mut TestAppContext,
) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let (_, cx) = mount_settings(cx, &profile);
    open_settings(cx);

    // An explicit Dark preference ignores later system appearances.
    // The window-appearance observer calls exactly this sync with the
    // window's appearance mapped to a ThemeMode.
    let dark = cx.debug_bounds("settings-theme-dark").unwrap();
    cx.simulate_click(dark.center(), Modifiers::none());
    cx.refresh().unwrap();
    cx.update(|window, app| {
        let applied =
            crate::palette::sync_system_theme(app, Some(window), gpui_component::ThemeMode::Light);
        assert!(!applied);
        assert_eq!(Theme::global(app).mode, gpui_component::ThemeMode::Dark);
        assert_eq!(crate::palette::theme_preference(app), ThemePreference::Dark);
    });

    // Back to Follow system: it resolves against the window now, and
    // later appearances move the theme again.
    let system = cx.debug_bounds("settings-theme-system").unwrap();
    cx.simulate_click(system.center(), Modifiers::none());
    cx.refresh().unwrap();
    cx.update(|_, app| {
        assert_eq!(
            crate::palette::theme_preference(app),
            ThemePreference::System
        );
        assert_eq!(Theme::global(app).mode, gpui_component::ThemeMode::Light);
    });
    cx.update(|window, app| {
        let applied =
            crate::palette::sync_system_theme(app, Some(window), gpui_component::ThemeMode::Dark);
        assert!(applied);
        assert_eq!(Theme::global(app).mode, gpui_component::ThemeMode::Dark);
        assert_eq!(Palette::for_theme(app), Palette::dark());
        let applied =
            crate::palette::sync_system_theme(app, Some(window), gpui_component::ThemeMode::Light);
        assert!(applied);
        assert_eq!(Palette::for_theme(app), Palette::light());
    });
}

#[gpui::test]
fn settings_theme_reduced_motion_snaps_and_motion_settles(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let (_, cx) = mount_settings(cx, &profile);
    open_settings(cx);

    // Reduced motion: theme and thumb snap with no transition left
    // in flight.
    let dark = cx.debug_bounds("settings-theme-dark").unwrap();
    cx.simulate_click(dark.center(), Modifiers::none());
    cx.refresh().unwrap();
    cx.update(|_, app| {
        assert!(!crate::palette::theme_transition_active(app));
        assert_eq!(Palette::for_theme(app), Palette::dark());
    });
    assert_eq!(cx.debug_bounds("settings-theme-thumb").unwrap(), dark);

    let light = cx.debug_bounds("settings-theme-light").unwrap();
    cx.simulate_click(light.center(), Modifiers::none());
    cx.refresh().unwrap();
    cx.update(|_, app| {
        assert!(!crate::palette::theme_transition_active(app));
        assert_eq!(Palette::for_theme(app), Palette::light());
    });

    // Motion enabled: switching to Dark starts a cross-fade and the
    // sliding thumb begins from the Light segment.
    cx.update(|_, app| app.set_reduce_motion(false));
    let dark = cx.debug_bounds("settings-theme-dark").unwrap();
    cx.simulate_click(dark.center(), Modifiers::none());
    cx.refresh().unwrap();
    cx.update(|_, app| {
        assert!(crate::palette::theme_transition_active(app));
        assert_eq!(Theme::global(app).mode, gpui_component::ThemeMode::Dark);
        assert_ne!(Palette::for_theme(app), Palette::dark());
    });
    let thumb = cx.debug_bounds("settings-theme-thumb").unwrap();
    assert_eq!(thumb.left(), light.left());

    // Half-way through (eased), both the palette and the thumb are
    // between the endpoints.
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(100));
    cx.update(|window, app| window.simulate_next_frame(app));
    cx.refresh().unwrap();
    cx.update(|_, app| {
        assert!(crate::palette::theme_transition_active(app));
        let canvas = Palette::for_theme(app).canvas;
        assert!(
            canvas > Palette::dark().canvas && canvas < Palette::light().canvas,
            "{canvas:#x}"
        );
    });
    let thumb = cx.debug_bounds("settings-theme-thumb").unwrap();
    assert!(thumb.left() > light.left() && thumb.left() < dark.left());

    // Past the duration the transition settles cleanly on the exact
    // target palette and thumb segment.
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(250));
    cx.update(|window, app| window.simulate_next_frame(app));
    cx.refresh().unwrap();
    cx.refresh().unwrap();
    cx.update(|_, app| {
        assert!(!crate::palette::theme_transition_active(app));
        assert_eq!(Palette::for_theme(app), Palette::dark());
    });
    assert_eq!(cx.debug_bounds("settings-theme-thumb").unwrap(), dark);
}

#[gpui::test]
fn settings_check_button_reveals_into_view_on_focus_at_capture_size(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let (library, cx) = mount_settings(cx, &profile);
    // The macOS offscreen fixture size: with Appearance above
    // Updates, the version row starts near or below the fold.
    cx.simulate_resize(gpui::size(px(900.), px(900.)));
    cx.update(|window, app| {
        library.update(app, |library, cx| {
            library.open_settings_fixture(SettingsFixture::Connected, window, cx);
        });
    });
    cx.refresh().unwrap();
    cx.refresh().unwrap();
    let viewport = cx.debug_bounds("settings-scroll").unwrap();
    cx.update(|window, app| {
        library.update(app, |library, cx| library.focus_settings_check(window, cx));
    });
    cx.refresh().unwrap();
    cx.refresh().unwrap();
    let revealed = cx.debug_bounds("check-updates").unwrap();
    assert!(
        revealed.top() >= viewport.top() && revealed.bottom() <= viewport.bottom(),
        "{revealed:?} {viewport:?}"
    );
    cx.update(|window, app| {
        assert!(library.read(app).settings.check_focus.is_focused(window));
    });
}

#[gpui::test]
fn settings_theme_hover_moves_between_adjacent_segments(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let (library, cx) = mount_settings(cx, &profile);
    open_settings(cx);

    let hovered = |cx: &mut VisualTestContext| {
        cx.refresh().unwrap();
        cx.update(|_, app| library.read(app).settings.theme_hovered)
    };
    let light = cx.debug_bounds("settings-theme-light").unwrap();
    cx.update(|window, app| window.simulate_mouse_move(light.center(), app));
    assert_eq!(hovered(cx), Some(ThemePreference::Light));

    // Moving straight from Light to Dark: Light's leave must not wipe
    // Dark's enter.
    let dark = cx.debug_bounds("settings-theme-dark").unwrap();
    cx.update(|window, app| window.simulate_mouse_move(dark.center(), app));
    assert_eq!(hovered(cx), Some(ThemePreference::Dark));

    let system = cx.debug_bounds("settings-theme-system").unwrap();
    cx.update(|window, app| window.simulate_mouse_move(system.center(), app));
    assert_eq!(hovered(cx), Some(ThemePreference::System));

    // Leaving the control entirely clears the hover mark.
    let card = cx.debug_bounds("settings-appearance").unwrap();
    let away = gpui::point(card.left() + px(8.), card.top() + px(8.));
    cx.update(|window, app| window.simulate_mouse_move(away, app));
    assert_eq!(hovered(cx), None);
}

#[gpui::test]
fn settings_theme_thumb_reversal_starts_from_current_offset(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    cx.update(|app| {
        crate::initialize_app(app);
        app.set_reduce_motion(false);
    });
    let (library, cx) = crate::test_support::mount_library(cx, profile.path().join("projects"));
    open_settings(cx);

    // Follow system (index 2) is selected; slide toward Light (0),
    // then reverse toward Dark (1) half-way through the 200ms slide.
    // Ease-out cubic at t=0.5 is 0.875, so the thumb sits at
    // 2 - 2 * 0.875 = 0.25 when the reversal is captured.
    let light = cx.debug_bounds("settings-theme-light").unwrap();
    cx.simulate_click(light.center(), Modifiers::none());
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(100));
    let dark = cx.debug_bounds("settings-theme-dark").unwrap();
    cx.simulate_click(dark.center(), Modifiers::none());
    cx.update(|_, app| {
        let slide = library
            .read(app)
            .settings
            .theme_thumb_slide
            .expect("reversal starts a new slide");
        assert!(
            (slide.from - 0.25).abs() < 0.06,
            "slide starts at {}, expected near 0.25",
            slide.from
        );
        assert_eq!(slide.to, ThemePreference::Dark.index());
    });

    // Once settled, the slide is cleared and the thumb rests on Dark.
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(250));
    cx.update(|window, app| window.simulate_next_frame(app));
    cx.refresh().unwrap();
    cx.refresh().unwrap();
    cx.run_until_parked();
    cx.update(|_, app| {
        assert!(library.read(app).settings.theme_thumb_slide.is_none());
    });
    assert_eq!(cx.debug_bounds("settings-theme-thumb").unwrap(), dark);
}

#[gpui::test]
fn settings_theme_tab_reaches_selected_segment_and_skips_unselected(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let (library, cx) = mount_settings(cx, &profile);
    open_settings(cx);

    let focused_segment = |cx: &mut VisualTestContext| {
        cx.update(|window, app| {
            let settings = &library.read(app).settings;
            THEME_PREFERENCES
                .iter()
                .copied()
                .find(|preference| settings.theme_focuses[preference.index()].is_focused(window))
        })
    };
    // Tab (never window.focus) until a theme segment takes focus;
    // only the selected segment (Follow system here) may be visited.
    let mut visited = Vec::new();
    for _ in 0..48 {
        cx.simulate_keystrokes("tab");
        cx.refresh().unwrap();
        if let Some(preference) = focused_segment(cx) {
            visited.push(preference);
            break;
        }
    }
    assert_eq!(visited, vec![ThemePreference::System]);
    // The next Tab should reveal the switch even in a short dialog.
    cx.simulate_resize(gpui::size(px(900.), px(200.)));
    cx.refresh().unwrap();
    cx.refresh().unwrap();
    cx.simulate_keystrokes("tab");
    cx.refresh().unwrap();
    assert_eq!(focused_segment(cx), None);
    cx.refresh().unwrap();
    cx.update(|window, app| {
        assert!(
            library
                .read(app)
                .settings
                .top_bar_focus
                .contains_focused(window, app)
        );
    });
    let switch = cx.debug_bounds("settings-auto-hide-top-bar").unwrap();
    let viewport = cx.debug_bounds("settings-scroll").unwrap();
    assert!(switch.top() >= viewport.top() && switch.bottom() <= viewport.bottom());
}

#[gpui::test]
fn settings_theme_transition_tick_reports_settled_once(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let (library, cx) = mount_settings(cx, &profile);
    open_settings(cx);

    let dark = cx.debug_bounds("settings-theme-dark").unwrap();
    cx.simulate_click(dark.center(), Modifiers::none());
    cx.refresh().unwrap();
    cx.update(|_, app| {
        assert!(!crate::palette::theme_transition_active(app));
        assert_eq!(Theme::global(app).mode, gpui_component::ThemeMode::Dark);
    });

    // With motion enabled, switching to Light starts a cross-fade
    // whose gpui_component colors begin at the dark palette.
    cx.update(|_, app| app.set_reduce_motion(false));
    let light = cx.debug_bounds("settings-theme-light").unwrap();
    cx.simulate_click(light.center(), Modifiers::none());
    let first = cx.update(|_, app| crate::palette::advance_theme_transition(app, true));
    assert!(first.animating && !first.settled);
    cx.update(|_, app| {
        assert!(crate::palette::theme_transition_active(app));
        assert_eq!(
            Theme::global(app).background,
            rgb(Palette::dark().surface).into()
        );
    });

    // Past the duration, the next tick settles exactly once and
    // restores the exact target theme.
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(250));
    let settled = cx.update(|_, app| crate::palette::advance_theme_transition(app, true));
    assert!(settled.settled && !settled.animating);
    cx.update(|_, app| {
        assert!(!crate::palette::theme_transition_active(app));
        assert_eq!(
            library.read(app).settings.theme_preference,
            ThemePreference::Light
        );
        assert_eq!(Theme::global(app).mode, gpui_component::ThemeMode::Light);
        assert_eq!(
            Theme::global(app).background,
            rgb(Palette::light().surface).into()
        );
        assert_eq!(Palette::for_theme(app), Palette::light());
    });
    let after = cx.update(|_, app| crate::palette::advance_theme_transition(app, true));
    assert!(!after.settled && !after.animating);
}

#[gpui::test]
fn settings_theme_card_has_no_frame_zero_flash(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    cx.update(|app| {
        crate::initialize_app(app);
        app.set_reduce_motion(true);
    });
    let (_, cx) = crate::test_support::mount_library(cx, profile.path().join("projects"));
    cx.simulate_resize(gpui::size(px(1440.), px(900.)));
    cx.refresh().unwrap();

    // Settle on Dark first (reduced motion: exact and instant).
    cx.update(|window, app| {
        crate::palette::set_theme_preference(
            app,
            Some(window),
            ThemePreference::Dark,
            gpui_component::ThemeMode::Light,
        );
    });
    cx.update(|_, app| {
        assert_eq!(Palette::for_theme(app).card, Palette::dark().card);
    });

    // Switching to Light with motion enabled starts at the dark card
    // color on frame 0 (no flash to the light card), then lerps.
    cx.update(|_, app| app.set_reduce_motion(false));
    cx.update(|window, app| {
        crate::palette::set_theme_preference(
            app,
            Some(window),
            ThemePreference::Light,
            gpui_component::ThemeMode::Dark,
        );
    });
    cx.update(|_, app| {
        assert!(crate::palette::theme_transition_active(app));
        assert_eq!(
            Palette::for_theme(app).card,
            Palette::dark().card,
            "frame 0 must start from the dark card color"
        );
    });
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(100));
    cx.update(|_, app| {
        let card = Palette::for_theme(app).card;
        let channel = (card >> 16) & 0xff;
        assert!(
            channel > 0x0a && channel < 0xfa,
            "card {card:#x} should be mid-fade"
        );
    });
}

#[gpui::test]
fn settings_theme_enter_selects_focused_segment_without_closing(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let (library, cx) = mount_settings(cx, &profile);
    open_settings(cx);

    // Focus Dark without selecting it; Shift+Right is not a
    // selection shortcut and must leave the preference alone.
    cx.update(|window, app| {
        let focus = library.read(app).settings.theme_focuses[1].clone();
        window.focus(&focus, app);
    });
    cx.refresh().unwrap();
    cx.simulate_keystrokes("shift-right");
    cx.refresh().unwrap();
    cx.update(|_, app| {
        assert_eq!(
            crate::palette::theme_preference(app),
            ThemePreference::System
        );
    });
    assert!(cx.debug_bounds("settings-dialog").is_some());

    // Enter selects the focused segment. Before the key-context
    // action, the dialog layer's Confirm action dispatched first
    // and closed Settings instead.
    cx.simulate_keystrokes("enter");
    cx.refresh().unwrap();
    cx.update(|_, app| {
        assert_eq!(crate::palette::theme_preference(app), ThemePreference::Dark);
        assert_eq!(
            library.read(app).settings.theme_preference,
            ThemePreference::Dark
        );
    });
    assert!(cx.debug_bounds("settings-dialog").is_some());

    // Enter on the already-selected segment is a no-op, not a close.
    cx.simulate_keystrokes("enter");
    cx.refresh().unwrap();
    cx.update(|_, app| {
        assert_eq!(crate::palette::theme_preference(app), ThemePreference::Dark);
    });
    assert!(cx.debug_bounds("settings-dialog").is_some());
}

#[gpui::test]
fn settings_tab_buttons_show_keyboard_focus(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let (library, cx) = mount_settings(cx, &profile);
    open_settings(cx);

    // Tab (never window.focus) until the General tab takes focus.
    let mut focused = false;
    for _ in 0..48 {
        cx.simulate_keystrokes("tab");
        cx.refresh().unwrap();
        focused =
            cx.update(|window, app| library.read(app).settings.general_focus.is_focused(window));
        if focused {
            break;
        }
    }
    assert!(focused, "Tab never reached the General tab button");
    cx.refresh().unwrap();
    let tab = cx.debug_bounds("settings-tab-general").unwrap();
    cx.update(|window, app| {
        let scaled = tab.scale(window.scale_factor());
        let focus = gpui::Hsla::from(rgb(Palette::for_theme(app).focus));
        assert!(
            window.painted_quads().iter().any(|quad| {
                quad.border_color == focus
                    && quad.bounds.intersect(&scaled).size.width
                        > px(0.).scale(window.scale_factor())
                    && quad.bounds.intersect(&scaled).size.height
                        > px(0.).scale(window.scale_factor())
            }),
            "focused tab button paints no focus border: {tab:?}"
        );
    });
}

#[gpui::test]
fn settings_opencode_install_completion_moves_focus_to_title_picker(cx: &mut TestAppContext) {
    if !opencode_install_supported() {
        return;
    }
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let (library, cx) = mount_settings(cx, &profile);
    cx.simulate_resize(gpui::size(px(1440.), px(900.)));
    cx.update(|window, app| {
        library.update(app, |library, cx| {
            library.open_settings(window, cx);
            library.settings.opencode_installed = false;
            cx.notify();
        });
    });
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("settings-opencode-install").is_some());

    cx.update(|window, app| {
        library.update(app, |library, cx| {
            let focus = library.settings.opencode_install_focus.clone();
            window.focus(&focus, cx);
            library.finish_opencode_install(Ok(()), window, cx);
        });
    });
    cx.refresh().unwrap();
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("settings-opencode-install").is_none());
    cx.update(|window, app| {
        let settings = &library.read(app).settings;
        assert!(
            settings
                .title_controls
                .as_ref()
                .unwrap()
                .focus()
                .is_focused(window),
            "focus must move on when the Install button unmounts"
        );
    });
}

#[gpui::test]
fn settings_keybinds_clear_controls_are_keyboard_operable(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    use gpui::Focusable as _;

    let profile = tempfile::tempdir().unwrap();
    let (library, cx) = mount_settings(cx, &profile);
    cx.simulate_resize(gpui::size(px(1440.), px(900.)));
    cx.refresh().unwrap();
    let trigger = cx.debug_bounds("settings").unwrap();
    cx.simulate_click(trigger.center(), Modifiers::none());
    cx.refresh().unwrap();
    let keybinds_tab = cx.debug_bounds("settings-tab-keybinds").unwrap();
    cx.simulate_click(keybinds_tab.center(), Modifiers::none());
    cx.refresh().unwrap();
    let filter = cx.debug_bounds("settings-keybinds-filter").unwrap();
    cx.simulate_click(filter.center(), Modifiers::none());
    cx.refresh().unwrap();
    let assert_input_focused = |cx: &mut VisualTestContext| {
        cx.update(|window, app| {
            let query = library.read(app).settings.keybinds_query.clone();
            assert!(query.read(app).focus_handle(app).is_focused(window));
        });
    };
    assert_input_focused(cx);

    // Both the pinned × and the empty state's Clear filter button are
    // reachable by Tab and handle Enter and Space without closing
    // Settings, returning focus to the filter input.
    for key in ["enter", "space"] {
        cx.simulate_input("reopen");
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("settings-keybinds-clear").is_some());
        cx.simulate_keystrokes("tab");
        cx.refresh().unwrap();
        cx.update(|window, app| {
            assert!(
                library
                    .read(app)
                    .settings
                    .keybinds_clear_focus
                    .is_focused(window)
            );
        });
        cx.simulate_keystrokes(key);
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("dialog-0").is_some());
        assert_input_focused(cx);
        cx.update(|_, app| {
            assert!(
                library
                    .read(app)
                    .settings
                    .keybinds_query
                    .read(app)
                    .value()
                    .is_empty()
            );
        });

        cx.simulate_input("zzzz");
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("settings-keybinds-clear-filter").is_some());
        cx.simulate_keystrokes("tab");
        cx.refresh().unwrap();
        cx.simulate_keystrokes("tab");
        cx.refresh().unwrap();
        cx.update(|window, app| {
            assert!(
                library
                    .read(app)
                    .settings
                    .keybinds_empty_clear_focus
                    .is_focused(window)
            );
        });
        cx.simulate_keystrokes(key);
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("dialog-0").is_some());
        assert!(cx.debug_bounds("settings-keybind-project.new").is_some());
        assert_input_focused(cx);
        cx.update(|_, app| {
            assert!(
                library
                    .read(app)
                    .settings
                    .keybinds_query
                    .read(app)
                    .value()
                    .is_empty()
            );
        });
    }
}

#[gpui::test]
fn settings_theme_hover_clears_when_switching_to_keybinds(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let (library, cx) = mount_settings(cx, &profile);
    open_settings(cx);

    let dark = cx.debug_bounds("settings-theme-dark").unwrap();
    cx.update(|window, app| window.simulate_mouse_move(dark.center(), app));
    cx.refresh().unwrap();
    cx.update(|_, app| {
        assert_eq!(
            library.read(app).settings.dialog_contents().theme_hovered,
            Some(ThemePreference::Dark)
        );
    });

    // Keyboard-switching tabs unmounts the appearance row without
    // a hover-leave event; the hovered mark must not survive it.
    cx.update(|window, app| {
        let focus = library.read(app).settings.general_focus.clone();
        window.focus(&focus, app);
    });
    cx.refresh().unwrap();
    cx.simulate_keystrokes("right");
    cx.refresh().unwrap();
    cx.update(|_, app| {
        let settings = &library.read(app).settings;
        assert_eq!(settings.active_tab, SettingsTab::Keybinds);
        assert_eq!(settings.dialog_contents().theme_hovered, None);
    });
}

#[gpui::test]
fn settings_enter_on_check_updates_and_keybinds_filter_keeps_dialog_open(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    use gpui::{KeyUpEvent, Keystroke};

    let profile = tempfile::tempdir().unwrap();
    let (library, cx) = mount_settings(cx, &profile);
    cx.simulate_resize(gpui::size(px(1440.), px(900.)));
    cx.update(|window, app| {
        library.update(app, |library, cx| {
            library.open_settings_fixture(SettingsFixture::Connected, window, cx);
        });
    });
    cx.refresh().unwrap();
    cx.refresh().unwrap();

    let press_enter = |cx: &mut VisualTestContext| {
        let os = cx.update(|_, cx| cx.platform_info().os);
        let keystroke = Keystroke::parse_with_os("enter", os).unwrap();
        cx.simulate_event(KeyDownEvent {
            keystroke: keystroke.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        cx.simulate_event(KeyUpEvent { keystroke });
        cx.refresh().unwrap();
    };

    // Focused settings_button ("Check for updates") must not close
    // Settings via dialog Confirm on Enter.
    cx.update(|window, app| {
        let check_focus = {
            let settings = &library.read(app).settings;
            assert!(settings.updater.is_none());
            settings.check_focus.clone()
        };
        window.focus(&check_focus, app);
    });
    cx.refresh().unwrap();
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("check-updates").is_some());
    press_enter(cx);
    assert!(cx.debug_bounds("dialog-0").is_some());
    assert!(cx.debug_bounds("settings-dialog").is_some());
    cx.update(|window, app| {
        let settings = &library.read(app).settings;
        assert!(settings.dialog_open());
        assert!(settings.check_focus.is_focused(window));
    });

    // Switch to Keybinds and focus the filter input: pressing Enter
    // propagates from the single-line Input and must not close
    // Settings (both when empty and with a query).
    let keybinds_tab = cx.debug_bounds("settings-tab-keybinds").unwrap();
    cx.simulate_click(keybinds_tab.center(), Modifiers::none());
    cx.refresh().unwrap();
    let filter = cx.debug_bounds("settings-keybinds-filter").unwrap();
    cx.simulate_click(filter.center(), Modifiers::none());
    cx.refresh().unwrap();
    let assert_filter_open = |cx: &mut VisualTestContext, expected: &str| {
        assert!(cx.debug_bounds("dialog-0").is_some());
        assert!(cx.debug_bounds("settings-dialog").is_some());
        cx.update(|window, app| {
            let settings = &library.read(app).settings;
            assert!(settings.dialog_open());
            assert_eq!(settings.active_tab, SettingsTab::Keybinds);
            assert_eq!(settings.keybinds_query.read(app).value(), expected);
            assert!(
                settings
                    .keybinds_query
                    .read(app)
                    .focus_handle(app)
                    .is_focused(window)
            );
        });
    };
    assert_filter_open(cx, "");
    cx.simulate_keystrokes("enter");
    cx.refresh().unwrap();
    assert_filter_open(cx, "");

    cx.simulate_input("reopen");
    cx.refresh().unwrap();
    cx.simulate_keystrokes("enter");
    cx.refresh().unwrap();
    assert_filter_open(cx, "reopen");

    // Enter still reaches inner controls such as the header close
    // button rather than being swallowed by an unconditional veto.
    cx.update(|window, app| {
        let focus = library.read(app).settings.close_focus.clone();
        window.focus(&focus, app);
    });
    cx.refresh().unwrap();
    press_enter(cx);
    cx.update(|_, app| {
        assert!(!library.read(app).settings.dialog_open());
    });
    assert!(cx.debug_bounds("settings-dialog").is_none());
}

#[gpui::test]
fn settings_button_enter_activates_on_click_inside_settings_dialog(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    use gpui::{KeyUpEvent, Keystroke};

    struct MockHost;
    impl Render for MockHost {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full()
        }
    }

    cx.update(|app| {
        crate::initialize_app(app);
        app.set_reduce_motion(true);
    });
    let (_, cx) = cx.add_window_view(|window, cx| {
        let host = cx.new(|_| MockHost);
        Root::new(host, window, cx)
    });
    cx.simulate_resize(gpui::size(px(800.), px(600.)));
    cx.refresh().unwrap();

    let clicks = Rc::new(Cell::new(0));
    let button_focus = cx.update(|_, app| app.focus_handle().tab_stop(true));
    cx.update(|window, app| {
        let focus = button_focus.clone();
        let count = clicks.clone();
        window.open_dialog(app, move |dialog, _, app| {
            let focus = focus.clone();
            let count = count.clone();
            let palette = Palette::for_theme(app);
            dialog
                .close_button(false)
                .on_ok(|_, _, _| false)
                .content(move |content, _, _| {
                    let focus = focus.clone();
                    let count = count.clone();
                    let button = settings_button("mock-settings-button", palette)
                        .label("Check for updates")
                        .track_focus(&focus)
                        .on_click(move |_, _, _| count.set(count.get() + 1));
                    content.child(div().key_context("RefractSettingsDialog").child(button))
                })
        });
    });
    cx.refresh().unwrap();
    cx.update(|window, app| window.focus(&button_focus, app));
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("dialog-0").is_some());
    assert!(cx.debug_bounds("mock-settings-button").is_some());

    let os = cx.update(|_, cx| cx.platform_info().os);
    let keystroke = Keystroke::parse_with_os("enter", os).unwrap();
    cx.simulate_event(KeyDownEvent {
        keystroke: keystroke.clone(),
        is_held: false,
        prefer_character_input: false,
    });
    cx.simulate_event(KeyUpEvent { keystroke });
    cx.refresh().unwrap();

    assert_eq!(clicks.get(), 1);
    assert!(cx.debug_bounds("dialog-0").is_some());
    cx.update(|window, _| assert!(button_focus.is_focused(window)));
}

#[gpui::test]
fn settings_storage_shows_default_path_pill_and_stats(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    refract_native::create_project(&projects, "Alpha").unwrap();
    let (library, cx) = mount_settings(cx, &profile);
    open_settings(cx);
    cx.run_until_parked();
    cx.update(|window, app| {
        library.update(app, |library, cx| {
            window.focus(&library.settings.storage_move_focus, cx);
        })
    });
    cx.refresh().unwrap();
    cx.refresh().unwrap();

    assert!(cx.debug_bounds("settings-storage").is_some());
    assert!(cx.debug_bounds("settings-projects-dir-path").is_some());
    assert!(cx.debug_bounds("settings-projects-dir-default").is_some());
    assert!(cx.debug_bounds("settings-projects-dir-stats").is_some());
    assert!(cx.debug_bounds("settings-open-projects-dir").is_some());
    assert!(cx.debug_bounds("settings-move-projects-dir").is_some());
    cx.update(|_, app| {
        let library = library.read(app);
        assert_eq!(library.settings.projects_dir, projects);
        assert!(!library.settings.storage_is_custom);
        let stats = library.settings.storage_stats.expect("stats loaded");
        assert_eq!(stats.project_count, 1);
        assert!(stats.file_count >= 2);
        let dialog = library.settings.dialog_contents();
        assert!(!dialog.storage_is_custom);
        assert_eq!(dialog.storage_projects_dir, projects);
    });
}

#[gpui::test]
fn settings_storage_move_confirms_transfers_and_switches_live(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let target_root = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let alpha = refract_native::create_project(&projects, "Alpha").unwrap();
    refract_native::create_project(&projects, "Beta").unwrap();
    std::fs::create_dir_all(projects.join(&alpha.id).join("sections")).unwrap();
    std::fs::write(projects.join(&alpha.id).join("sections/note.tex"), "nested").unwrap();
    let (library, cx) = mount_settings(cx, &profile);
    open_settings(cx);
    cx.run_until_parked();

    let destination = target_root.path().join("papers");
    cx.update(|window, app| {
        library.update(app, |library, cx| {
            library.handle_picked_projects_dir(destination.clone(), window, cx)
        })
    });
    cx.run_until_parked();
    cx.refresh().unwrap();
    cx.refresh().unwrap();
    assert!(
        cx.debug_bounds("settings-projects-dir-confirmation")
            .is_some()
    );
    cx.update(|_, app| {
        let confirmation = library
            .read(app)
            .settings
            .storage_confirmation
            .as_ref()
            .expect("confirmation staged");
        assert_eq!(confirmation.stats.project_count, 2);
    });

    let confirm = cx
        .debug_bounds("settings-move-projects-dir-confirm")
        .unwrap();
    cx.simulate_click(confirm.center(), Modifiers::none());
    cx.run_until_parked();
    cx.refresh().unwrap();
    cx.refresh().unwrap();

    assert!(cx.debug_bounds("settings-projects-dir-completed").is_some());
    cx.update(|_, app| {
        let library = library.read(app);
        let completed = library
            .settings
            .storage_completed
            .as_ref()
            .expect("completed state");
        assert_eq!(library.projects_dir, completed.destination);
        assert!(library.settings.storage_is_custom);
        assert_eq!(completed.stats.project_count, 2);
        assert!(completed.cleanup_warning.is_none());
        let dialog = library.settings.dialog_contents();
        assert!(dialog.storage_is_custom);
        assert_eq!(dialog.storage_projects_dir, completed.destination);
        match &library.projects {
            Some(Ok(projects)) => assert_eq!(projects.len(), 2),
            other => panic!("project list reloaded from the new directory: {other:?}"),
        }
    });
    let moved = refract_native::list_projects(&target_root.path().join("papers")).unwrap();
    assert_eq!(moved.len(), 2);
    assert_eq!(
        std::fs::read_to_string(
            target_root
                .path()
                .join("papers")
                .join(&alpha.id)
                .join("sections/note.tex")
        )
        .unwrap(),
        "nested"
    );
    assert!(!projects.join(&alpha.id).exists());
    // The preference lives in the profile; the profile itself did not move.
    let reloaded = refract_native::profile_path::Profile::new(profile.path());
    assert!(reloaded.projects_dir_is_custom());
    assert_eq!(reloaded.default_projects_dir(), projects);
    assert!(
        profile
            .path()
            .join(".refract-native-projects-dir.json")
            .is_file()
    );
}

#[gpui::test]
fn settings_storage_rejects_same_directory_and_cancels_confirmation(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    refract_native::create_project(&projects, "Alpha").unwrap();
    let (library, cx) = mount_settings(cx, &profile);
    open_settings(cx);
    cx.run_until_parked();

    cx.update(|window, app| {
        library.update(app, |library, cx| {
            library.handle_picked_projects_dir(projects.clone(), window, cx)
        })
    });
    cx.run_until_parked();
    cx.update(|_, app| {
        let library = library.read(app);
        assert!(library.settings.storage_confirmation.is_none());
        let error = library.settings.storage_error.as_deref().unwrap_or("");
        assert!(error.contains("same as the current"), "{error}");
    });

    let destination = profile.path().join("elsewhere");
    cx.update(|window, app| {
        library.update(app, |library, cx| {
            library.handle_picked_projects_dir(destination, window, cx)
        })
    });
    cx.run_until_parked();
    cx.refresh().unwrap();
    assert!(
        cx.debug_bounds("settings-projects-dir-confirmation")
            .is_some()
    );
    let cancel = cx
        .debug_bounds("settings-projects-dir-confirm-cancel")
        .unwrap();
    cx.simulate_click(cancel.center(), Modifiers::none());
    cx.refresh().unwrap();
    cx.update(|_, app| {
        let library = library.read(app);
        assert!(library.settings.storage_confirmation.is_none());
        assert!(library.settings.storage_completed.is_none());
        assert_eq!(library.projects_dir, projects);
    });
    assert_eq!(
        refract_native::list_projects(&projects).unwrap().len(),
        1,
        "cancelling confirmation leaves the source untouched"
    );
}

#[gpui::test]
fn settings_storage_progress_fixture_disables_actions(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let (library, cx) = mount_settings(cx, &profile);
    cx.simulate_resize(gpui::size(px(1440.), px(900.)));
    cx.update(|window, app| {
        library.update(app, |library, cx| {
            library.open_settings_fixture(SettingsFixture::StorageProgress, window, cx);
            window.focus(&library.settings.storage_move_cancel_focus, cx);
        })
    });
    cx.refresh().unwrap();
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("settings-projects-dir-progress").is_some());
    assert!(
        cx.debug_bounds("settings-projects-dir-move-cancel")
            .is_some()
    );
    cx.update(|window, _| {
        assert_eq!(
            window.find("settings-open-projects-dir").disabled(),
            Some(true)
        );
        assert_eq!(
            window.find("settings-move-projects-dir").disabled(),
            Some(true)
        );
    });
}

#[gpui::test]
fn settings_storage_fixture_states_render(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let (library, cx) = mount_settings(cx, &profile);
    cx.simulate_resize(gpui::size(px(1440.), px(900.)));
    // The test platform has no OS folder picker, so the picker-cancel
    // path (a resolved `None` leaving Settings untouched) is covered by
    // the handler's empty-pick arm; here every STORAGE state renders.
    for (fixture, selector) in [
        (
            SettingsFixture::StorageDefault,
            "settings-projects-dir-default",
        ),
        (
            SettingsFixture::StorageCustom,
            "settings-projects-dir-custom",
        ),
        (
            SettingsFixture::StorageConfirmation,
            "settings-projects-dir-confirmation",
        ),
        (
            SettingsFixture::StorageProgress,
            "settings-projects-dir-progress",
        ),
        (
            SettingsFixture::StorageCompleted,
            "settings-projects-dir-completed",
        ),
        (SettingsFixture::StorageError, "settings-projects-dir-error"),
    ] {
        cx.update(|window, app| {
            library.update(app, |library, cx| {
                library.open_settings_fixture(fixture, window, cx);
                library.focus_settings_storage(window, cx);
            })
        });
        cx.refresh().unwrap();
        cx.refresh().unwrap();
        assert!(
            cx.debug_bounds(selector).is_some(),
            "{selector} should render for {fixture:?}"
        );
        cx.simulate_keystrokes("escape");
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("settings-dialog").is_none());
    }
}

#[gpui::test]
fn settings_storage_move_with_open_project_tab_switches_every_view(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let target_root = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let alpha = refract_native::create_project(&projects, "Alpha").unwrap();
    let destination = target_root.path().join("papers");

    cx.update(|app| {
        crate::initialize_app(app);
        app.set_reduce_motion(true);
    });
    let mut tabs_entity = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let tabs = cx.new(|cx| crate::project_tabs::ProjectTabs::new(projects.clone(), window, cx));
        crate::project_tabs::ProjectTabs::guard_window_close(&tabs, window, cx);
        tabs_entity = Some(tabs.clone());
        Root::new(tabs, window, cx)
    });
    let tabs = tabs_entity.unwrap();
    cx.simulate_resize(gpui::size(px(1440.), px(900.)));
    cx.run_until_parked();

    cx.refresh().unwrap();
    cx.update(|window, app| {
        window.click(SharedString::from(alpha.id.clone()), app);
    });
    cx.run_until_parked();
    let tab_view = cx.update(|_, app| {
        let tabs = tabs.read(app);
        assert_eq!(tabs.active.as_deref(), Some(alpha.id.as_str()));
        tabs.projects[0].view.clone()
    });
    // Leave a debounced edit unsaved: the move must flush it from the
    // open tab before transferring (and must not read the home Library
    // back through ProjectTabs while it is being updated).
    cx.update(|window, app| {
        let editor = tab_view.read(app).active_editor().unwrap().clone();
        editor.update(app, |state, cx| {
            state.set_value("Edited in the open tab\n", window, cx);
        });
    });

    let home = cx.update(|_, app| tabs.read(app).home.clone());
    cx.update(|window, app| {
        home.update(app, |library, cx| {
            library.open_settings(window, cx);
            library.handle_picked_projects_dir(destination.clone(), window, cx);
        })
    });
    cx.run_until_parked();
    cx.refresh().unwrap();
    cx.refresh().unwrap();
    let confirm = cx
        .debug_bounds("settings-move-projects-dir-confirm")
        .expect("confirmation");
    cx.simulate_click(confirm.center(), Modifiers::none());
    // The coordinator polls view idleness on a 25ms timer while the
    // open tab's save drains; pump the virtual clock until it settles.
    for _ in 0..40 {
        cx.run_until_parked();
        let completed = cx.update(|_, app| {
            home.read(app).settings.storage_completed.is_some()
                || home.read(app).settings.storage_error.is_some()
        });
        if completed {
            break;
        }
        cx.executor().advance_clock(Duration::from_millis(50));
    }
    cx.run_until_parked();
    cx.refresh().unwrap();

    cx.update(|_, app| {
        // The stored destination is normalized (Windows short-path
        // components and macOS /var canonicalize), so compare against
        // the completed move's destination, not the raw temp path.
        let dest = home
            .read(app)
            .settings
            .storage_completed
            .as_ref()
            .expect("completed move")
            .destination
            .clone();
        assert_eq!(home.read(app).projects_dir, dest);
        let tab = tab_view.read(app);
        assert_eq!(tab.projects_dir, dest);
        let selection = tab.selection.as_ref().expect("project still open");
        assert_eq!(selection.project_directory, dest.join(&alpha.id));
    });
    assert_eq!(
        std::fs::read_to_string(destination.join(&alpha.id).join("main.tex")).unwrap(),
        "Edited in the open tab\n",
        "the debounced edit was flushed before the transfer"
    );
    assert!(!projects.join(&alpha.id).exists());
}

#[gpui::test]
fn settings_storage_idle_waits_for_snapshot_and_prepare_clears_its_timer(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let (library, cx) = mount_settings(cx, &profile);
    cx.update(|window, app| {
        library.update(app, |library, cx| {
            let timer = cx.background_executor().timer(Duration::from_secs(60));
            library.snapshot_task = Some(cx.spawn_in(window, async move |_, _| {
                timer.await;
            }));
            assert!(!library.projects_dir_idle(cx), "snapshot blocks idle");
            library.snapshot_task = None;
            assert!(library.projects_dir_idle(cx));

            let timer = cx.background_executor().timer(Duration::from_secs(60));
            library.snapshot_timer = Some(cx.spawn_in(window, async move |_, _| {
                timer.await;
            }));
            library.prepare_projects_dir_move(window, cx);
            assert!(
                library.snapshot_timer.is_none(),
                "prepare drops the snapshot debounce so it cannot fire mid-move"
            );
            assert!(library.projects_dir_idle(cx));
        })
    });
}

#[gpui::test]
fn settings_storage_validating_state_is_busy(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    refract_native::create_project(&projects, "Alpha").unwrap();
    let (library, cx) = mount_settings(cx, &profile);
    open_settings(cx);
    cx.run_until_parked();
    let destination = profile.path().join("elsewhere");
    cx.update(|window, app| {
        library.update(app, |library, cx| {
            library.handle_picked_projects_dir(destination.clone(), window, cx);
            let dialog = library.settings.dialog_contents();
            assert!(dialog.storage_validate_active, "validating reads busy");
            assert!(!dialog.storage_move_active);
        })
    });
    cx.run_until_parked();
    cx.update(|_, app| {
        let dialog = library.read(app).settings.dialog_contents();
        assert!(!dialog.storage_validate_active);
        assert!(dialog.storage_confirmation.is_some());
    });
}

#[gpui::test]
fn settings_storage_escape_during_move_keeps_settings_open(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let (library, cx) = mount_settings(cx, &profile);
    open_settings(cx);
    cx.run_until_parked();
    cx.update(|window, app| {
        library.update(app, |library, cx| {
            let timer = cx.background_executor().timer(Duration::from_secs(60));
            library.settings.storage_move_task = Some(cx.spawn_in(window, async move |_, _| {
                timer.await;
            }));
        })
    });
    cx.simulate_keystrokes("escape");
    cx.refresh().unwrap();
    assert!(
        cx.debug_bounds("settings-dialog").is_some(),
        "Escape is swallowed while a move is active (no close/reopen flash)"
    );
    cx.update(|_, app| {
        library.update(app, |library, _| {
            library.settings.storage_move_task = None;
        })
    });
    cx.simulate_keystrokes("escape");
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("settings-dialog").is_none());
}

#[gpui::test]
fn settings_storage_reset_to_default_moves_back(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let target_root = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let alpha = refract_native::create_project(&projects, "Alpha").unwrap();
    let (library, cx) = mount_settings(cx, &profile);
    open_settings(cx);
    cx.run_until_parked();

    let finish_move = |cx: &mut VisualTestContext| {
        cx.refresh().unwrap();
        let confirm = cx
            .debug_bounds("settings-move-projects-dir-confirm")
            .expect("confirmation");
        cx.simulate_click(confirm.center(), Modifiers::none());
        for _ in 0..40 {
            cx.run_until_parked();
            let settled = cx.update(|_, app| {
                let settings = &library.read(app).settings;
                settings.storage_completed.is_some() || settings.storage_error.is_some()
            });
            if settled {
                break;
            }
            cx.executor().advance_clock(Duration::from_millis(50));
        }
        cx.run_until_parked();
        cx.refresh().unwrap();
    };

    let custom = target_root.path().join("papers");
    cx.update(|window, app| {
        library.update(app, |library, cx| {
            library.handle_picked_projects_dir(custom.clone(), window, cx);
        })
    });
    cx.run_until_parked();
    finish_move(cx);
    cx.update(|_, app| {
        assert!(library.read(app).settings.storage_is_custom);
    });

    // The Reset action appears for a custom directory and routes the
    // profile's default through the same validation/confirmation flow.
    cx.update(|window, app| {
        library.update(app, |library, cx| {
            window.focus(&library.settings.storage_reset_focus, cx);
        })
    });
    cx.refresh().unwrap();
    cx.refresh().unwrap();
    assert!(cx.debug_bounds("settings-reset-projects-dir").is_some());
    let reset = cx.debug_bounds("settings-reset-projects-dir").unwrap();
    cx.simulate_click(reset.center(), Modifiers::none());
    cx.run_until_parked();
    cx.update(|_, app| {
        let confirmation = library
            .read(app)
            .settings
            .storage_confirmation
            .as_ref()
            .expect("reset confirmation staged");
        assert_eq!(
            confirmation
                .destination
                .file_name()
                .and_then(|name| name.to_str()),
            Some("projects")
        );
    });
    finish_move(cx);
    cx.update(|_, app| {
        let library = library.read(app);
        assert!(!library.settings.storage_is_custom);
        assert!(!library.settings.dialog_contents().storage_is_custom);
        assert_eq!(
            library
                .projects_dir
                .file_name()
                .and_then(|name| name.to_str()),
            Some("projects")
        );
        match &library.projects {
            Some(Ok(projects)) => assert_eq!(projects.len(), 1),
            other => panic!("project list lives in the default directory: {other:?}"),
        }
    });
    assert!(projects.join(&alpha.id).join("main.tex").is_file());
}

#[gpui::test]
fn settings_storage_missing_destination_is_not_stranded_on_close_or_cancel(
    cx: &mut TestAppContext,
) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let target_root = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    refract_native::create_project(&projects, "Alpha").unwrap();
    let (library, cx) = mount_settings(cx, &profile);
    open_settings(cx);
    cx.run_until_parked();

    let destination = target_root.path().join("nested/papers");
    cx.update(|window, app| {
        library.update(app, |library, cx| {
            library.handle_picked_projects_dir(destination.clone(), window, cx)
        })
    });
    cx.run_until_parked();
    cx.update(|_, app| {
        assert!(library.read(app).settings.storage_confirmation.is_some());
    });
    assert!(
        !target_root.path().join("nested").exists(),
        "validating a missing destination must not leave empty folders behind"
    );

    // Closing Settings discards the staged confirmation.
    cx.simulate_keystrokes("escape");
    cx.refresh().unwrap();
    cx.update(|_, app| {
        assert!(library.read(app).settings.storage_confirmation.is_none());
    });
    assert!(!target_root.path().join("nested").exists());

    // Starting a move and cancelling while idle-waiting also leaves no folder.
    open_settings(cx);
    cx.run_until_parked();
    cx.update(|window, app| {
        library.update(app, |library, cx| {
            let timer = cx.background_executor().timer(Duration::from_secs(60));
            library.snapshot_task = Some(cx.spawn_in(window, async move |_, _| {
                timer.await;
            }));
            library.handle_picked_projects_dir(destination.clone(), window, cx);
        })
    });
    cx.run_until_parked();
    cx.refresh().unwrap();
    let confirm = cx
        .debug_bounds("settings-move-projects-dir-confirm")
        .expect("confirmation");
    cx.simulate_click(confirm.center(), Modifiers::none());
    cx.refresh().unwrap();
    let cancel = cx
        .debug_bounds("settings-projects-dir-move-cancel")
        .expect("cancel during move");
    cx.simulate_click(cancel.center(), Modifiers::none());
    for _ in 0..10 {
        cx.run_until_parked();
        let settled = cx.update(|_, app| library.read(app).settings.storage_move_task.is_none());
        if settled {
            break;
        }
        cx.executor().advance_clock(Duration::from_millis(50));
    }
    cx.update(|_, app| {
        let library = library.read(app);
        assert!(library.settings.storage_move_task.is_none());
        assert!(
            library
                .settings
                .storage_error
                .as_deref()
                .is_some_and(|message| message.contains("cancelled"))
        );
    });
    assert!(!target_root.path().join("nested").exists());
}

#[gpui::test]
fn settings_storage_failed_save_aborts_move_without_spinning(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let target_root = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let alpha = refract_native::create_project(&projects, "Alpha").unwrap();
    let destination = target_root.path().join("papers");

    cx.update(|app| {
        crate::initialize_app(app);
        app.set_reduce_motion(true);
    });
    let mut tabs_entity = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let tabs = cx.new(|cx| crate::project_tabs::ProjectTabs::new(projects.clone(), window, cx));
        crate::project_tabs::ProjectTabs::guard_window_close(&tabs, window, cx);
        tabs_entity = Some(tabs.clone());
        Root::new(tabs, window, cx)
    });
    let tabs = tabs_entity.unwrap();
    cx.simulate_resize(gpui::size(px(1440.), px(900.)));
    cx.run_until_parked();

    cx.refresh().unwrap();
    cx.update(|window, app| {
        window.click(SharedString::from(alpha.id.clone()), app);
    });
    cx.run_until_parked();
    let tab_view = cx.update(|_, app| tabs.read(app).projects[0].view.clone());
    // Edit the buffer and change the file on disk externally so flushing
    // the save fails with a conflict instead of succeeding.
    cx.update(|window, app| {
        let editor = tab_view.read(app).active_editor().unwrap().clone();
        editor.update(app, |state, cx| {
            state.set_value("Unsaved local edit\n", window, cx);
        });
    });
    std::fs::write(
        projects.join(&alpha.id).join("main.tex"),
        "External conflicting edit\n",
    )
    .unwrap();

    let home = cx.update(|_, app| tabs.read(app).home.clone());
    cx.update(|window, app| {
        home.update(app, |library, cx| {
            library.open_settings(window, cx);
            library.handle_picked_projects_dir(destination.clone(), window, cx);
        })
    });
    cx.run_until_parked();
    cx.refresh().unwrap();
    cx.refresh().unwrap();
    let confirm = cx
        .debug_bounds("settings-move-projects-dir-confirm")
        .expect("confirmation");
    cx.simulate_click(confirm.center(), Modifiers::none());
    for _ in 0..20 {
        cx.run_until_parked();
        let settled = cx.update(|_, app| home.read(app).settings.storage_move_task.is_none());
        if settled {
            break;
        }
        cx.executor().advance_clock(Duration::from_millis(50));
    }
    cx.run_until_parked();
    cx.update(|_, app| {
        let home = home.read(app);
        assert!(
            home.settings.storage_move_task.is_none(),
            "move must abort when save settles dirty"
        );
        assert!(home.settings.storage_completed.is_none());
        let error = home.settings.storage_error.as_deref().unwrap_or("");
        assert!(error.contains("Couldn’t save"), "{error}");
        assert_eq!(home.projects_dir, projects);
        assert!(tabs.read(app).can_switch());
    });
    assert!(!destination.exists());
}

#[gpui::test]
fn settings_storage_reset_to_default_stays_visible_and_disabled_while_busy(
    cx: &mut TestAppContext,
) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let (library, cx) = mount_settings(cx, &profile);
    cx.simulate_resize(gpui::size(px(1440.), px(900.)));
    cx.update(|window, app| {
        library.update(app, |library, cx| {
            library.open_settings_fixture(SettingsFixture::StorageCustom, window, cx);
            let timer = cx.background_executor().timer(Duration::from_secs(60));
            library.settings.storage_move_task = Some(cx.spawn_in(window, async move |_, _| {
                timer.await;
            }));
            window.focus(&library.settings.storage_reset_focus, cx);
        })
    });
    cx.refresh().unwrap();
    cx.refresh().unwrap();
    assert!(
        cx.debug_bounds("settings-reset-projects-dir").is_some(),
        "Reset to default stays rendered while busy so the action row does not jump"
    );
    cx.update(|window, _| {
        assert_eq!(
            window.find("settings-reset-projects-dir").disabled(),
            Some(true)
        );
        assert_eq!(
            window.find("settings-open-projects-dir").disabled(),
            Some(true)
        );
        assert_eq!(
            window.find("settings-move-projects-dir").disabled(),
            Some(true)
        );
    });
}

#[gpui::test]
fn settings_storage_active_assistant_turn_refuses_move_upfront(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let target_root = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let alpha = refract_native::create_project(&projects, "Alpha").unwrap();
    let destination = target_root.path().join("papers");

    cx.update(|app| {
        crate::initialize_app(app);
        app.set_reduce_motion(true);
    });
    let mut tabs_entity = None;
    let (_, cx) = cx.add_window_view(|window, cx| {
        let tabs = cx.new(|cx| crate::project_tabs::ProjectTabs::new(projects.clone(), window, cx));
        crate::project_tabs::ProjectTabs::guard_window_close(&tabs, window, cx);
        tabs_entity = Some(tabs.clone());
        Root::new(tabs, window, cx)
    });
    let tabs = tabs_entity.unwrap();
    cx.simulate_resize(gpui::size(px(1440.), px(900.)));
    cx.run_until_parked();
    cx.refresh().unwrap();
    cx.update(|window, app| {
        window.click(SharedString::from(alpha.id.clone()), app);
    });
    cx.run_until_parked();
    let tab_view = cx.update(|_, app| tabs.read(app).projects[0].view.clone());
    cx.update(|_, app| {
        let conversation = tab_view
            .read(app)
            .selection
            .as_ref()
            .unwrap()
            .conversation
            .clone();
        conversation.update(app, |pane, cx| pane.set_running_turn_for_test(true, cx));
    });

    let home = cx.update(|_, app| tabs.read(app).home.clone());
    cx.update(|window, app| {
        home.update(app, |library, cx| {
            library.open_settings(window, cx);
            library.handle_picked_projects_dir(destination.clone(), window, cx);
        })
    });
    cx.run_until_parked();
    cx.refresh().unwrap();
    cx.refresh().unwrap();
    let confirm = cx
        .debug_bounds("settings-move-projects-dir-confirm")
        .expect("confirmation");
    cx.simulate_click(confirm.center(), Modifiers::none());
    cx.refresh().unwrap();
    cx.update(|_, app| {
        let home = home.read(app);
        assert!(home.settings.storage_move_task.is_none());
        assert!(home.settings.storage_confirmation.is_some());
        let error = home.settings.storage_error.as_deref().unwrap_or("");
        assert!(error.contains("active assistant response"), "{error}");
    });
    assert!(!destination.exists());

    // Once the assistant turn finishes, clicking Move again proceeds.
    cx.update(|_, app| {
        let conversation = tab_view
            .read(app)
            .selection
            .as_ref()
            .unwrap()
            .conversation
            .clone();
        conversation.update(app, |pane, cx| pane.set_running_turn_for_test(false, cx));
    });
    let confirm = cx
        .debug_bounds("settings-move-projects-dir-confirm")
        .expect("confirmation still staged");
    cx.simulate_click(confirm.center(), Modifiers::none());
    for _ in 0..40 {
        cx.run_until_parked();
        let settled = cx.update(|_, app| {
            home.read(app).settings.storage_completed.is_some()
                || home.read(app).settings.storage_error.is_some()
        });
        if settled {
            break;
        }
        cx.executor().advance_clock(Duration::from_millis(50));
    }
    cx.run_until_parked();
    cx.update(|_, app| {
        let dest = home
            .read(app)
            .settings
            .storage_completed
            .as_ref()
            .expect("completed move")
            .destination
            .clone();
        assert_eq!(tab_view.read(app).projects_dir, dest);
    });
}

#[gpui::test]
fn drive_fixtures_show_connection_state_and_default_retention(cx: &mut TestAppContext) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let (library, cx) = mount_settings(cx, &profile);
    cx.simulate_resize(gpui::size(px(1440.), px(900.)));
    for (fixture, connected) in [
        (SettingsFixture::DriveDisconnected, false),
        (SettingsFixture::DriveConnected, true),
    ] {
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.open_settings_fixture(fixture, window, cx);
                view.focus_settings_drive(window, cx);
            });
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.update(|window, _| {
            assert!(window.find("settings-drive-refresh").visible());
            assert_eq!(
                window
                    .find("settings-drive-refresh")
                    .disabled()
                    .unwrap_or(false),
                !connected
            );
        });
        cx.read(|app| {
            assert_eq!(library.read(app).drive.connected, connected);
            assert_eq!(library.read(app).drive.settings.keep, 7);
        });
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
    }
}
