use std::{
    env, fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

pub const LIBRARY_PREFERENCES_FILE: &str = ".refract-native-library.json";
pub const OUTLINE_HEIGHT_FILE: &str = ".refract-native-outline-height";
pub const PROJECT_FOLDERS_FILE: &str = ".refract-native-project-folders.json";
pub const PROJECT_THUMBNAILS_FILE: &str = ".refract-native-thumbnails.json";
pub const PROJECT_WORKSPACE_LAYOUTS_DIR: &str = ".refract-native-workspaces";
pub const STARTUP_TABS_FILE: &str = ".refract-native-startup-tabs.json";
pub const THEME_PREFERENCE_FILE: &str = ".refract-native-theme-preference.json";
pub const WINDOW_MAXIMIZED_FILE: &str = "window-maximized";
pub const WORKSPACE_LAYOUT_FILE: &str = ".refract-native-workspace.json";

/// A Refract configuration profile: the directory that contains `projects`
/// plus the sibling dotfiles the app persists next to it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Profile {
    dir: PathBuf,
}

impl Profile {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// The profile directory itself.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn projects_dir(&self) -> PathBuf {
        self.dir.join("projects")
    }

    /// Recover the profile from a `projects` directory path. This is the one
    /// place that knows `projects` lives directly inside the profile.
    pub fn from_projects_dir(projects_dir: &Path) -> Self {
        Self::new(
            projects_dir
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| projects_dir.to_path_buf()),
        )
    }

    /// Discover the active profile from the environment, mirroring the
    /// historical `projects_dir` resolution.
    pub fn discover() -> Option<Self> {
        if let Some(profile) = env::var_os("REFRACT_DATA_DIR").filter(|path| !path.is_empty()) {
            return Some(Self::new(PathBuf::from(profile)));
        }
        if cfg!(target_os = "windows") {
            return env::var_os("APPDATA").map(|dir| Self::new(PathBuf::from(dir).join("Refract")));
        }
        let config_dir = if cfg!(target_os = "macos") {
            env::var_os("HOME").map(|home| PathBuf::from(home).join("Library/Application Support"))
        } else {
            env::var_os("XDG_CONFIG_HOME")
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
                .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        };
        config_dir.map(|dir| Self::new(unix_profile_dir(&dir)))
    }

    fn file(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    pub fn library_preferences_file(&self) -> PathBuf {
        self.file(LIBRARY_PREFERENCES_FILE)
    }

    pub fn outline_height_file(&self) -> PathBuf {
        self.file(OUTLINE_HEIGHT_FILE)
    }

    pub fn project_folders_file(&self) -> PathBuf {
        self.file(PROJECT_FOLDERS_FILE)
    }

    pub fn project_thumbnails_file(&self) -> PathBuf {
        self.file(PROJECT_THUMBNAILS_FILE)
    }

    pub fn startup_tabs_file(&self) -> PathBuf {
        self.file(STARTUP_TABS_FILE)
    }

    pub fn theme_preference_file(&self) -> PathBuf {
        self.file(THEME_PREFERENCE_FILE)
    }

    pub fn window_maximized_file(&self) -> PathBuf {
        self.file(WINDOW_MAXIMIZED_FILE)
    }

    pub fn workspace_layout_file(&self) -> PathBuf {
        self.file(WORKSPACE_LAYOUT_FILE)
    }

    /// Project-specific workspace layout under
    /// `.refract-native-workspaces/<project_id>.json`. `project_id` comes
    /// from the validated project store.
    pub fn project_workspace_layout_file(&self, project_id: &str) -> PathBuf {
        self.dir
            .join(PROJECT_WORKSPACE_LAYOUTS_DIR)
            .join(format!("{project_id}.json"))
    }
}

/// Resolve the configuration directory used by current and earlier releases.
/// Prefer the profile with projects and use the lowercase spelling for ties.
pub fn unix_profile_dir(config_dir: &Path) -> PathBuf {
    let default = config_dir.join("refract");
    let alternate = config_dir.join("Refract");
    preferred_profile(&default, &alternate).to_path_buf()
}

fn preferred_profile<'a>(default: &'a Path, alternate: &'a Path) -> &'a Path {
    if contents(alternate) > contents(default) {
        alternate
    } else {
        default
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum ProfileContents {
    Missing,
    Directory,
    Preferences,
    LegacyProjects,
    Projects,
}

fn contents(profile: &Path) -> ProfileContents {
    let has_project_entries = match fs::read_dir(profile.join("projects")) {
        Ok(mut entries) => entries.next().is_some(),
        // Keep inaccessible data on the same path so startup can report the error.
        Err(error) => !matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory),
    };
    if has_project_entries {
        return ProfileContents::Projects;
    }
    if exists(&profile.join("projects.json")) {
        return ProfileContents::LegacyProjects;
    }
    let has_preferences = [
        "Local Storage/leveldb",
        "codex-account",
        "codex-preferences.json",
        "codex-account-preferences.json",
        "opencode-preferences.json",
        "antigravity-preferences.json",
        "update-settings.json",
        ".refract-native-library.json",
        ".refract-native-startup-tabs.json",
        ".refract-native-theme-preference.json",
        ".refract-native-workspace.json",
        ".refract-native-outline-height",
    ]
    .iter()
    .any(|file| exists(&profile.join(file)));
    if has_preferences {
        ProfileContents::Preferences
    } else if exists(profile) {
        ProfileContents::Directory
    } else {
        ProfileContents::Missing
    }
}

fn exists(path: &Path) -> bool {
    !fs::metadata(path)
        .is_err_and(|error| matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_lowercase_spelling_for_a_new_configuration() {
        let config = tempfile::tempdir().unwrap();
        assert_eq!(
            unix_profile_dir(config.path()),
            config.path().join("refract")
        );
    }

    #[test]
    fn keeps_populated_projects_when_the_other_profile_contains_only_preferences() {
        let config = tempfile::tempdir().unwrap();
        let default = config.path().join("default");
        let alternate = config.path().join("alternate");
        fs::create_dir_all(default.join("Local Storage/leveldb")).unwrap();
        fs::create_dir_all(alternate.join("projects/.refract-project-trash")).unwrap();
        assert_eq!(preferred_profile(&default, &alternate), alternate);

        fs::create_dir(default.join("projects")).unwrap();
        assert_eq!(preferred_profile(&default, &alternate), alternate);
    }

    #[test]
    fn uses_the_lowercase_profile_if_both_contain_projects() {
        let config = tempfile::tempdir().unwrap();
        let default = config.path().join("default");
        let alternate = config.path().join("alternate");
        fs::create_dir_all(default.join("projects/fixture")).unwrap();
        fs::create_dir_all(alternate.join("projects/fixture")).unwrap();
        assert_eq!(preferred_profile(&default, &alternate), default);
        assert!(alternate.join("projects/fixture").is_dir());
    }

    #[test]
    fn profile_paths_resolve_inside_the_profile_directory() {
        let root = tempfile::tempdir().unwrap();
        let profile = Profile::new(root.path());
        assert_eq!(profile.projects_dir(), root.path().join("projects"));
        assert_eq!(
            profile.workspace_layout_file(),
            root.path().join(WORKSPACE_LAYOUT_FILE)
        );
        assert_eq!(
            profile.theme_preference_file(),
            root.path().join(THEME_PREFERENCE_FILE)
        );
        assert_eq!(
            profile.window_maximized_file(),
            root.path().join(WINDOW_MAXIMIZED_FILE)
        );
        assert_eq!(Profile::from_projects_dir(&profile.projects_dir()), profile);
        assert_eq!(
            Profile::from_projects_dir(Path::new("projects")).dir(),
            Path::new("")
        );
    }

    #[test]
    fn keeps_a_alternate_profile_with_preferences_when_the_default_is_empty() {
        let config = tempfile::tempdir().unwrap();
        let default = config.path().join("default");
        let alternate = config.path().join("alternate");
        fs::create_dir(&default).unwrap();
        fs::create_dir(&alternate).unwrap();
        fs::write(
            alternate.join("update-settings.json"),
            "{\"track\":\"beta\"}",
        )
        .unwrap();
        assert_eq!(preferred_profile(&default, &alternate), alternate);
    }
}
