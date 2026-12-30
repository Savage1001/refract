//! Offscreen captures of every Settings STORAGE state for PR evidence.
//!
//! Run with `--capture-settings-storage <scratch-profile> <output-dir>`;
//! writes one PNG per state and theme into the output directory. The
//! scratch profile only holds disposable fixture projects.

use super::{
    RefractAssets, Root, initialize_app, project_tabs::ProjectTabs, settings_view::SettingsFixture,
};
use gpui::{
    AppContext, HeadlessAppContext,
    platform::{current_headless_renderer, current_platform},
    px, size,
    test::TestWindowExt,
};
use gpui_component::ThemeMode;
use std::{
    env,
    error::Error,
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
};

const BLOODTEX_STATES: [&str; 9] = [
    "idle",
    "checking",
    "downloading",
    "ready",
    "installing",
    "current",
    "installed",
    "error",
    "unsupported",
];

const TITLES: [&str; 3] = [
    "Spectral methods for fluid dynamics",
    "Conference paper - autumn notes",
    "A short introduction to graph theory",
];

fn ensure_fixture_projects(scratch: &Path) -> Result<PathBuf, Box<dyn Error>> {
    let projects = scratch.join("projects");
    fs::create_dir_all(&projects)?;
    for (index, name) in TITLES.into_iter().enumerate() {
        let id = format!("2b98e215-1a9f-4f24-972b-{index:012}");
        let dir = projects.join(&id);
        fs::create_dir_all(&dir)?;
        fs::write(
            dir.join(".refract.json"),
            format!("{{\"id\":\"{id}\",\"name\":\"{name}\",\"rootFile\":\"main.tex\"}}"),
        )?;
        fs::write(dir.join("main.tex"), "\\documentclass{article}\n")?;
    }
    Ok(projects)
}

pub(super) fn run(bloodtex: bool) -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = env::args_os().skip(2).collect();
    let [scratch, output] = args.as_slice() else {
        return Err(
            io::Error::other("Expected a disposable profile and an output directory").into(),
        );
    };
    let projects = ensure_fixture_projects(Path::new(scratch))?;
    let output = Path::new(output);
    fs::create_dir_all(output)?;

    let renderer_error = match current_headless_renderer() {
        Ok(Some(_)) => None,
        Ok(None) => Some("GPUI reported no offscreen renderer".to_owned()),
        Err(error) => Some(error.to_string()),
    };
    let screenshots = renderer_error.is_none();
    let text_system = current_platform(true).text_system();
    let assets = Arc::new(RefractAssets);
    let mut cx = if screenshots {
        HeadlessAppContext::with_platform(text_system, assets, current_headless_renderer)
    } else {
        HeadlessAppContext::with_asset_source(text_system, assets)
    };
    cx.update(|app| {
        initialize_app(app);
        app.set_reduce_motion(true);
    });

    let mut root_tabs = None;
    let handle = cx
        .open_window(size(px(900.), px(900.)), |window, app| {
            let tabs = app.new(|cx| ProjectTabs::new(projects.clone(), window, cx));
            root_tabs = Some(tabs.clone());
            app.new(|cx| Root::new(tabs, window, cx))
        })?
        .into();
    let tabs = root_tabs.expect("opening the offscreen window built the project tabs");
    let home = cx.update(|app| tabs.read(app).home.clone());
    cx.simulate_window_scale_factor_change(handle, 2.);

    let storage: [(&str, SettingsFixture, &[&str]); 6] = [
        (
            "default",
            SettingsFixture::StorageDefault,
            &["settings-projects-dir-path", "settings-open-projects-dir"],
        ),
        (
            "custom",
            SettingsFixture::StorageCustom,
            &["settings-projects-dir-path", "settings-move-projects-dir"],
        ),
        (
            "confirmation",
            SettingsFixture::StorageConfirmation,
            &["settings-projects-dir-confirmation"],
        ),
        (
            "progress",
            SettingsFixture::StorageProgress,
            &["settings-projects-dir-progress"],
        ),
        (
            "completed",
            SettingsFixture::StorageCompleted,
            &["settings-projects-dir-completed"],
        ),
        (
            "error",
            SettingsFixture::StorageError,
            &["settings-projects-dir-error"],
        ),
    ];
    let bloodtex_scenes = BLOODTEX_STATES.map(|state| {
        let ids: &[&str] = if state == "ready" {
            &["check-bloodtex-updates", "install-bloodtex-update"]
        } else {
            &["check-bloodtex-updates"]
        };
        (state, SettingsFixture::BloodTex(state), ids)
    });
    let (section, scenes): (&str, &[_]) = if bloodtex {
        ("bloodtex", &bloodtex_scenes)
    } else {
        ("storage", &storage)
    };
    for theme in [ThemeMode::Light, ThemeMode::Dark] {
        for &(scene, fixture, ids) in scenes {
            cx.update_window(handle, |_, window, app| {
                gpui_component::Theme::change(theme, Some(window), app);
                home.update(app, |view, cx| {
                    view.open_settings_fixture(fixture, window, cx);
                    focus_section(view, fixture, window, cx);
                });
            })?;
            cx.run_until_parked();
            cx.update_window(handle, |_, window, app| window.render_frame(app))?;
            cx.run_until_parked();
            if bloodtex {
                cx.update_window(handle, |_, _, app| {
                    home.update(app, |view, cx| view.scroll_settings_to_bloodtex(cx));
                })?;
            }
            cx.update_window(handle, |_, window, app| {
                window.render_frame(app);
                for id in ids {
                    let element = window.find(*id);
                    assert!(element.visible(), "{id} was hidden in {scene}");
                }
            })?;
            if screenshots {
                let image = cx.capture_screenshot(handle)?;
                image.save(
                    output.join(format!("settings-{section}-{scene}-{}.png", theme.name())),
                )?;
            }
            cx.update_window(handle, |_, window, app| window.press("escape", app))?;
            cx.run_until_parked();
        }
    }
    if let Some(error) = renderer_error {
        eprintln!("Screenshot capture unavailable: {error}");
    }
    Ok(())
}

/// Real-window fallback for platforms without a headless renderer:
/// open one fixture state in a visible window and stay open until the
/// window is closed (an external screenshot script drives this).
/// Args: `--show-settings-storage <scratch> <state> <light|dark>`.
pub(super) fn show(bloodtex: bool) -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = env::args_os().skip(2).collect();
    let [scratch, state, theme] = args.as_slice() else {
        return Err(io::Error::other(
            "Expected a disposable profile, a fixture state, and a theme",
        )
        .into());
    };
    let fixture = if bloodtex {
        let state = BLOODTEX_STATES
            .into_iter()
            .find(|name| state == *name)
            .ok_or_else(|| io::Error::other("Unknown BloodTex fixture state"))?;
        SettingsFixture::BloodTex(state)
    } else {
        match state.to_str() {
            Some("default") => SettingsFixture::StorageDefault,
            Some("custom") => SettingsFixture::StorageCustom,
            Some("confirmation") => SettingsFixture::StorageConfirmation,
            Some("progress") => SettingsFixture::StorageProgress,
            Some("completed") => SettingsFixture::StorageCompleted,
            Some("error") => SettingsFixture::StorageError,
            _ => return Err(io::Error::other("Unknown storage fixture state").into()),
        }
    };
    let dark = theme.to_str() == Some("dark");
    let projects = ensure_fixture_projects(Path::new(scratch))?;
    let app = gpui::application().with_assets(RefractAssets);
    app.run(move |cx| {
        initialize_app(cx);
        cx.on_window_closed(|cx, _| cx.quit()).detach();
        let bounds = gpui::Bounds::centered(None, size(px(900.), px(900.)), cx);
        let captured_home = std::rc::Rc::new(std::cell::RefCell::new(None));
        let captured = captured_home.clone();
        let window = cx.open_window(
            gpui::WindowOptions {
                window_bounds: Some(gpui::WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            |window, cx| {
                window.set_window_title("Refract");
                let tabs = cx.new(|cx| ProjectTabs::new(projects.clone(), window, cx));
                *captured.borrow_mut() = Some(tabs.read(cx).home.clone());
                cx.new(|cx| Root::new(tabs, window, cx))
            },
        );
        if let Ok(window) = window {
            let home = captured_home.borrow().clone().expect("home captured");
            window
                .update(cx, |_, window, cx| {
                    window.defer(cx, move |window, app| {
                        if dark {
                            gpui_component::Theme::change(ThemeMode::Dark, Some(window), app);
                        } else {
                            gpui_component::Theme::change(ThemeMode::Light, Some(window), app);
                        }
                        home.update(app, |view, cx| {
                            view.open_settings_fixture(fixture, window, cx);
                            focus_section(view, fixture, window, cx);
                        });
                        if bloodtex {
                            let home = home.clone();
                            window.on_next_frame(move |window, _| {
                                window.on_next_frame(move |_, app| {
                                    home.update(app, |view, cx| {
                                        view.scroll_settings_to_bloodtex(cx)
                                    });
                                });
                            });
                        }
                    });
                    window.activate_window();
                })
                .ok();
        }
    });
    Ok(())
}

fn focus_section(
    view: &mut super::Library,
    fixture: SettingsFixture,
    window: &mut gpui::Window,
    cx: &mut gpui::Context<super::Library>,
) {
    if matches!(fixture, SettingsFixture::BloodTex(_)) {
        view.focus_settings_bloodtex(window, cx);
    } else {
        view.focus_settings_storage(window, cx);
    }
}
