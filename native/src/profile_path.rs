use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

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
        "update-settings.json",
        ".refract-native-library.json",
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
