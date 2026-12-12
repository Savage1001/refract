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
        Self::discover_from(|name| env::var_os(name))
    }

    /// Environment lookup for [`Profile::discover`], split out so tests
    /// can exercise explicit launch paths without mutating the process
    /// environment. Empty values are treated as unset on every path:
    /// an empty `APPDATA` or `HOME` would otherwise yield a profile
    /// relative to the working directory, silently changing with
    /// where the app happens to be launched from.
    fn discover_from(get: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<Self> {
        if let Some(profile) = get("REFRACT_DATA_DIR").filter(|path| !path.is_empty()) {
            return Some(Self::new(PathBuf::from(profile)));
        }
        if cfg!(target_os = "windows") {
            return get("APPDATA")
                .filter(|path| !path.is_empty())
                .map(|dir| Self::new(PathBuf::from(dir).join("Refract")));
        }
        let config_dir = if cfg!(target_os = "macos") {
            get("HOME")
                .filter(|path| !path.is_empty())
                .map(|home| PathBuf::from(home).join("Library/Application Support"))
        } else {
            get("XDG_CONFIG_HOME")
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
                .or_else(|| {
                    get("HOME")
                        .filter(|path| !path.is_empty())
                        .map(|home| PathBuf::from(home).join(".config"))
                })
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
        ".refract-native-project-folders.json",
        ".refract-native-startup-tabs.json",
        ".refract-native-theme-preference.json",
        ".refract-native-thumbnails.json",
        ".refract-native-workspace.json",
        ".refract-native-workspaces",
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
            profile.startup_tabs_file(),
            root.path().join(STARTUP_TABS_FILE)
        );
        assert_eq!(
            profile.project_workspace_layout_file("b3b9ffb5-13c0-4d22-b427-54520347684a"),
            root.path()
                .join(PROJECT_WORKSPACE_LAYOUTS_DIR)
                .join("b3b9ffb5-13c0-4d22-b427-54520347684a.json")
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

    #[test]
    fn keeps_a_profile_whose_only_evidence_is_a_newer_preference_file() {
        // Every dotfile persisted in the profile counts as evidence
        // when choosing between the lowercase and capitalized
        // spellings; a profile holding only one of the newer files
        // must not lose to an empty directory.
        for marker in [
            ".refract-native-project-folders.json",
            ".refract-native-startup-tabs.json",
            ".refract-native-theme-preference.json",
            ".refract-native-thumbnails.json",
        ] {
            let config = tempfile::tempdir().unwrap();
            let default = config.path().join("default");
            let alternate = config.path().join("alternate");
            fs::create_dir(&default).unwrap();
            fs::create_dir(&alternate).unwrap();
            fs::write(alternate.join(marker), "{}").unwrap();
            assert_eq!(
                preferred_profile(&default, &alternate),
                alternate,
                "{marker}"
            );
        }

        // Per-project workspace layouts live in their own directory;
        // the directory alone is evidence of a used profile.
        let config = tempfile::tempdir().unwrap();
        let default = config.path().join("default");
        let alternate = config.path().join("alternate");
        fs::create_dir(&default).unwrap();
        fs::create_dir_all(alternate.join(PROJECT_WORKSPACE_LAYOUTS_DIR)).unwrap();
        fs::write(
            alternate
                .join(PROJECT_WORKSPACE_LAYOUTS_DIR)
                .join("b3b9ffb5-13c0-4d22-b427-54520347684a.json"),
            "{}",
        )
        .unwrap();
        assert_eq!(preferred_profile(&default, &alternate), alternate);
    }

    #[test]
    fn discover_treats_empty_environment_values_as_unset() {
        let empty = Some(std::ffi::OsString::new());
        assert_eq!(Profile::discover_from(|_| empty.clone()), None);
    }

    #[test]
    fn discover_prefers_an_explicit_refract_data_dir() {
        let explicit = std::ffi::OsString::from("/explicit/profile");
        let profile = Profile::discover_from(|name| {
            if name == "REFRACT_DATA_DIR" {
                Some(explicit.clone())
            } else {
                Some(std::ffi::OsString::from("/somewhere/else"))
            }
        })
        .unwrap();
        assert_eq!(profile.dir(), Path::new("/explicit/profile"));
        assert_eq!(
            profile.projects_dir(),
            Path::new("/explicit/profile/projects")
        );
        assert_eq!(
            profile.startup_tabs_file(),
            Path::new("/explicit/profile").join(STARTUP_TABS_FILE)
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn discover_uses_appdata_when_no_explicit_profile_is_set() {
        let appdata = tempfile::tempdir().unwrap();
        let appdata_value = std::ffi::OsString::from(appdata.path());
        let profile = Profile::discover_from(|name| {
            if name == "APPDATA" {
                Some(appdata_value.clone())
            } else {
                None
            }
        })
        .unwrap();
        assert_eq!(profile.dir(), appdata.path().join("Refract").as_path());
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn discover_uses_the_config_home_when_no_explicit_profile_is_set() {
        let config = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let xdg = std::ffi::OsString::from(config.path());
        let home_value = std::ffi::OsString::from(home.path());
        let profile = Profile::discover_from(|name| match name {
            "XDG_CONFIG_HOME" if !cfg!(target_os = "macos") => Some(xdg.clone()),
            "HOME" => Some(home_value.clone()),
            _ => None,
        })
        .unwrap();
        let expected = if cfg!(target_os = "macos") {
            home.path().join("Library/Application Support/refract")
        } else {
            config.path().join("refract")
        };
        assert_eq!(profile.dir(), expected.as_path());
    }
}
