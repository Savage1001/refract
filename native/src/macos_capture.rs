use super::{
    RefractAssets, Root, initialize_app, project_tabs::ProjectTabs, settings_view::SettingsFixture,
};
use gpui::{
    AnyWindowHandle, App, AppContext, ElementId, HeadlessAppContext, Window,
    platform::{current_headless_renderer, current_platform},
    px, size,
    test::TestWindowExt,
};
use gpui_component::{Theme, ThemeMode};
use serde_json::{Value, json};
use std::{env, error::Error, fs, io, path::Path, path::PathBuf, sync::Arc};

const SOURCE: &str = include_str!("../../test/fixtures/parity-document.tex");
const DIAGRAM: &[u8] = include_bytes!("../../test/fixtures/parity-document.svg");
const TITLES: [&str; 3] = [
    "Spectral methods for fluid dynamics",
    "Conference paper - autumn notes",
    "A short introduction to graph theory",
];

pub(super) fn run() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = env::args_os().skip(2).collect();
    let [scratch, output] = args.as_slice() else {
        return Err(
            io::Error::other("Expected a disposable profile and an output directory").into(),
        );
    };
    let projects = PathBuf::from(scratch).join("projects");
    let output = Path::new(output);
    fs::create_dir(&projects)?;
    fs::create_dir_all(output)?;

    let mut ids = Vec::new();
    for (index, name) in TITLES.into_iter().enumerate() {
        let id = format!("2b98e215-1a9f-4f24-972b-{index:012}");
        let dir = projects.join(&id);
        fs::create_dir_all(dir.join("sections"))?;
        fs::write(
            dir.join(".refract.json"),
            serde_json::to_vec(&json!({
                "id": id,
                "name": name,
                "created": "2026-01-01T12:00:00.000Z",
                "rootFile": "main.tex",
            }))?,
        )?;
        fs::write(dir.join("main.tex"), SOURCE)?;
        fs::write(
            dir.join("sections/abstract.tex"),
            "% Research notes\nA stable spectral approximation.\n",
        )?;
        fs::write(dir.join("sections/diagram.svg"), DIAGRAM)?;
        ids.push(id);
    }

    // Some virtual machines have Core Text available without a Metal device.
    // Keep actual layout evidence in that case and report the missing images.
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
    let mut layouts = serde_json::Map::new();
    for theme in [ThemeMode::Light, ThemeMode::Dark] {
        let compact = capture_viewport(&mut cx, &projects, output, screenshots, &ids, theme, true)?;
        let desktop =
            capture_viewport(&mut cx, &projects, output, screenshots, &ids, theme, false)?;
        layouts.insert(
            theme.name().to_owned(),
            json!({
                "compact": compact,
                "desktop": desktop,
            }),
        );
    }
    capture_settings_fixtures(&mut cx, &projects, output, screenshots)?;
    fs::write(
        output.join("native-layout.json"),
        serde_json::to_vec_pretty(&json!({
            "imageCaptureError": renderer_error,
            "fontFamily": cx.update(|cx| Theme::global(cx).font_family.to_string()),
            "monospaceFamily": super::monospace_font(),
            "themes": layouts,
        }))?,
    )?;
    Ok(())
}

fn capture_settings_fixtures(
    cx: &mut HeadlessAppContext,
    projects: &Path,
    output: &Path,
    screenshots: bool,
) -> Result<(), Box<dyn Error>> {
    let mut root_tabs = None;
    let handle = cx
        .open_window(size(px(900.), px(900.)), |window, app| {
            let tabs = app.new(|cx| ProjectTabs::new(projects.to_path_buf(), window, cx));
            root_tabs = Some(tabs.clone());
            app.new(|cx| Root::new(tabs, window, cx))
        })?
        .into();
    let tabs = root_tabs.expect("opening the offscreen window built the project tabs");
    let home = cx.update(|app| tabs.read(app).home.clone());
    cx.simulate_window_scale_factor_change(handle, 2.);
    cx.run_until_parked();
    for (theme, fixture, scene) in [
        (
            ThemeMode::Dark,
            SettingsFixture::Connected,
            "settings-redesign",
        ),
        (
            ThemeMode::Light,
            SettingsFixture::Unavailable,
            "settings-redesign",
        ),
        (
            ThemeMode::Dark,
            SettingsFixture::Downloading(64),
            "settings-updates-downloading",
        ),
        (
            ThemeMode::Dark,
            SettingsFixture::Ready,
            "settings-updates-ready",
        ),
    ] {
        cx.update_window(handle, |_, window, app| {
            Theme::change(theme, Some(window), app);
            home.update(app, |view, cx| {
                view.open_settings_fixture(fixture, window, cx);
                // Updates sits below the fold at this size now that
                // Appearance is above it; focusing Check scrolls it in.
                view.focus_settings_check(window, cx);
            });
        })?;
        cx.run_until_parked();
        capture(
            cx,
            handle,
            output,
            scene,
            theme,
            screenshots,
            &["settings-header".into(), "check-updates".into()],
        )?;
        cx.update_window(handle, |_, window, app| window.press("escape", app))?;
    }
    Ok(())
}

fn capture_viewport(
    cx: &mut HeadlessAppContext,
    projects: &Path,
    output: &Path,
    screenshots: bool,
    ids: &[String],
    theme: ThemeMode,
    compact: bool,
) -> Result<Value, Box<dyn Error>> {
    let (width, height) = if compact { (900., 650.) } else { (1440., 900.) };
    let mut root_tabs = None;
    let handle = cx.open_window(size(px(width), px(height)), |window, app| {
        let tabs = app.new(|cx| ProjectTabs::new(projects.to_path_buf(), window, cx));
        root_tabs = Some(tabs.clone());
        app.new(|cx| Root::new(tabs, window, cx))
    })?;
    let handle = handle.into();
    let tabs = root_tabs.expect("opening the offscreen window built the project tabs");
    let home = cx.update(|app| tabs.read(app).home.clone());
    cx.simulate_window_scale_factor_change(handle, 2.);
    cx.run_until_parked();
    cx.update(|app| {
        // Let the simulated window deliver its initial light appearance before
        // selecting the fixture theme.
        Theme::change(theme, None, app);
        home.update(app, |view, cx| view.set_library_grid(false, cx));
    });
    let library_layout = capture(
        cx,
        handle,
        output,
        if compact {
            "library-compact"
        } else {
            "library-list"
        },
        theme,
        screenshots,
        &["projects".into(), "settings".into(), ids[0].clone().into()],
    )?;

    cx.update_window(handle, |_, window, app| {
        home.update(app, |view, cx| view.set_library_grid(true, cx));
        window.render_frame(app);
        window.click("settings", app);
    })?;
    cx.run_until_parked();
    let settings_layout = capture(
        cx,
        handle,
        output,
        if compact {
            "settings-compact"
        } else {
            "settings"
        },
        theme,
        screenshots,
        &["settings-header".into(), "settings-scroll".into()],
    )?;
    cx.update_window(handle, |_, window, cx| window.press("escape", cx))?;
    cx.update_window(handle, |_, window, cx| {
        window.click(gpui::SharedString::from(ids[0].clone()), cx);
    })?;
    cx.run_until_parked();
    cx.update(|cx| -> io::Result<()> {
        let library = tabs.read(cx).active_view().read(cx);
        let editor = library.active_editor().expect("opened the fixture source");
        assert_eq!(editor.read(cx).value().as_ref(), SOURCE);
        let build = &library
            .selection
            .as_ref()
            .expect("opened the project")
            .build;
        let pdf = build.pdf().ok_or_else(|| {
            io::Error::other(format!("The fixture PDF was not built: {:?}", build.log()))
        })?;
        let reference = env::var_os("REFRACT_CAPTURE_PDF")
            .ok_or_else(|| io::Error::other("Expected a shared fixture PDF"))?;
        assert_eq!(fs::read(pdf)?, fs::read(reference)?);
        Ok(())
    })?;
    let mut workspace_ids = vec![
        "pane-editor".into(),
        "document-editor".into(),
        "chat-composer".into(),
    ];
    if !compact {
        workspace_ids.push(("pdf-page", 0usize).into());
    }
    let workspace_layout = capture(
        cx,
        handle,
        output,
        if compact {
            "workspace-compact"
        } else {
            "workspace"
        },
        theme,
        screenshots,
        &workspace_ids,
    )?;
    Ok(json!({
        "library": library_layout,
        "settings": settings_layout,
        "workspace": workspace_layout,
    }))
}

fn capture(
    cx: &mut HeadlessAppContext,
    handle: AnyWindowHandle,
    output: &Path,
    scene: &str,
    theme: ThemeMode,
    screenshots: bool,
    ids: &[ElementId],
) -> Result<Vec<Value>, Box<dyn Error>> {
    cx.update_window(handle, |_, window, app| window.render_frame(app))?;
    cx.run_until_parked();
    let (bounds, dimensions, settings_probe) = cx.update_window(handle, |_, window: &mut Window, app: &mut App| {
        assert_eq!(
            Theme::global(app).mode,
            theme,
            "{scene} selected the wrong theme"
        );
        window.render_frame(app);
        let bounds = ids.iter()
            .map(|id| {
                let element = window.find(id.clone());
                assert!(element.visible(), "{id} was hidden in {scene}");
                let rect = element.bounds();
                json!({"id": id.to_string(), "left": f32::from(rect.origin.x), "top": f32::from(rect.origin.y),
                    "width": f32::from(rect.size.width), "height": f32::from(rect.size.height)})
            })
            .collect();
        let viewport = window.viewport_size();
        let scale = window.scale_factor();
        let dimensions = (
            (f32::from(viewport.width) * scale).round() as u32,
            (f32::from(viewport.height) * scale).round() as u32,
        );
        let settings_probe = (scene == "settings-compact").then(|| {
            // Probe the header's left padding rather than its center:
            // the center now carries the General | Keybinds switcher,
            // whose text pixels are not the dialog surface.
            let header = window.find("settings-header").bounds();
            (
                (f32::from(header.left() + px(5.)) * scale).round() as u32,
                (f32::from(header.center().y) * scale).round() as u32,
            )
        });
        (bounds, dimensions, settings_probe)
    })?;
    if screenshots {
        let image = cx.capture_screenshot(handle)?;
        assert_eq!(image.dimensions(), dimensions);
        image.save(output.join(format!("{}-{scene}.png", theme.name())))?;
        if let Some((x, y)) = settings_probe {
            let [red, green, blue, _] = image.get_pixel(x, y).0;
            let surface = [red, green, blue];
            assert!(
                surface.into_iter().all(|value| if theme.is_dark() {
                    value <= 24
                } else {
                    value >= 240
                }),
                "The {} Settings surface did not paint before capture: {surface:?}",
                theme.name()
            );
        }
    }
    Ok(bounds)
}
