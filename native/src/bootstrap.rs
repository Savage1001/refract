use super::*;

/// Discover the configuration profile and resolve the active projects
/// directory from its preference (a custom location when the user has
/// moved it, otherwise the default directly inside the profile).
pub(crate) fn profile_and_projects_dir() -> Option<(Profile, PathBuf)> {
    Profile::discover().map(|profile| {
        let projects_dir = profile.configured_projects_dir();
        (profile, projects_dir)
    })
}

pub(crate) fn initialize_app(cx: &mut App) {
    gpui_component::init(cx);
    source_theme::init(cx);
    palette::init_theme_state(cx);
    conversation_view::init(cx);
    commands_view::init(cx);
    editor_find_view::init(cx);
    pdf_view::init(cx);
    file_trash_view::init(cx);
    comments_view::init(cx);
    deleted_projects_view::init(cx);
    file_creation_view::init(cx);
    settings_view::init(cx);
    project_tabs::init(cx);
    cx.bind_keys([KeyBinding::new(
        if cfg!(target_os = "macos") {
            "cmd-s"
        } else {
            "ctrl-s"
        },
        SaveSource,
        None,
    )]);
}

pub(crate) fn quit_when_last_window_closes(cx: &mut App, instance: instance::Instance) {
    let mut instance = Some(instance);
    cx.on_window_closed(move |cx, _| {
        if cx.windows().is_empty() {
            // All guarded writes have finished. Release the profile before
            // platform teardown so a new launch can open its own window.
            drop(instance.take());
            cx.quit();
        }
    })
    .detach();
}

pub(crate) fn save_window_maximized(profile: &Profile, maximized: bool) -> io::Result<()> {
    // Window maximized state is a non-critical UI preference: atomic
    // temp-file + persist rename, without `fsync`.
    let path = profile.window_maximized_file();
    if maximized {
        fs::create_dir_all(profile.dir())?;
        let stage = tempfile::NamedTempFile::new_in(profile.dir())?;
        stage
            .persist(&path)
            .map(|_| ())
            .map_err(|error| error.error)
    } else if let Err(error) = fs::remove_file(path) {
        if error.kind() != io::ErrorKind::NotFound {
            return Err(error);
        }
        Ok(())
    } else {
        Ok(())
    }
}

pub(crate) fn initial_window_bounds(profile: &Profile, bounds: Bounds<Pixels>) -> WindowBounds {
    if profile.window_maximized_file().is_file() {
        WindowBounds::Maximized(bounds)
    } else {
        WindowBounds::Windowed(bounds)
    }
}
