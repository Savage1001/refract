use crate::{METADATA_LIMIT, read_local_file};
use serde::{Deserialize, Serialize};
use std::{fs, io, io::Write, path::Path};

/// The user's persisted appearance choice: always light, always dark, or
/// follow the operating system (the default).
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemePreference {
    Light,
    Dark,
    #[default]
    System,
}

#[derive(Deserialize, Serialize)]
struct ThemePreferenceFile {
    theme: ThemePreference,
}

/// The three preferences in segmented-control order: Light, Dark, Follow
/// system.
pub const THEME_PREFERENCES: [ThemePreference; 3] = [
    ThemePreference::Light,
    ThemePreference::Dark,
    ThemePreference::System,
];

impl ThemePreference {
    /// Read the preference at `path`, falling back to
    /// [`ThemePreference::System`] when it is missing or damaged.
    pub fn load(path: &Path) -> Self {
        let root = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        read_local_file(root, path, METADATA_LIMIT)
            .ok()
            .and_then(|contents| {
                // Editors on Windows may save the dotfile with a UTF-8
                // BOM, which serde_json rejects; strip it so an otherwise
                // valid record still loads instead of falling back.
                let body: &[u8] = if contents.starts_with(b"\xef\xbb\xbf") {
                    &contents[3..]
                } else {
                    &contents
                };
                serde_json::from_slice::<ThemePreferenceFile>(body).ok()
            })
            .map_or(Self::default(), |file| file.theme)
    }

    /// Atomically replace the preference at `path`. Like the other UI
    /// preferences this skips `fsync`: losing the last change to a crash
    /// only means reopening with the previous appearance.
    pub fn save(self, path: &Path) -> io::Result<()> {
        let root = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(root)?;
        let mut stage = tempfile::NamedTempFile::new_in(root)?;
        serde_json::to_writer(&mut stage, &ThemePreferenceFile { theme: self })?;
        stage.write_all(b"\n")?;
        stage.flush()?;
        stage.persist(path).map(|_| ()).map_err(|error| error.error)
    }

    /// Whether this preference follows the operating system appearance.
    pub fn is_system(self) -> bool {
        matches!(self, Self::System)
    }

    /// The explicit darkness this preference asks for: `Some(true)` for
    /// Dark, `Some(false)` for Light, and `None` when following the system.
    pub fn explicit_dark(self) -> Option<bool> {
        match self {
            Self::Light => Some(false),
            Self::Dark => Some(true),
            Self::System => None,
        }
    }

    /// Resolve this preference against the system appearance: the system
    /// appearance wins only for [`ThemePreference::System`].
    pub fn resolved_dark(self, system_dark: bool) -> bool {
        self.explicit_dark().unwrap_or(system_dark)
    }

    /// This preference's segment index in the Light / Dark / Follow system
    /// segmented control.
    pub fn index(self) -> usize {
        THEME_PREFERENCES
            .iter()
            .position(|preference| *preference == self)
            .unwrap_or(2)
    }

    /// The preference at a segmented-control index, clamped into range.
    pub fn from_index(index: usize) -> Self {
        THEME_PREFERENCES[index.min(THEME_PREFERENCES.len() - 1)]
    }

    /// Step this preference cyclically through the segmented control:
    /// forward (`true`) moves Light → Dark → System → Light, backward
    /// reverses that order.
    pub fn shifted(self, forward: bool) -> Self {
        let len = THEME_PREFERENCES.len();
        let next = if forward {
            (self.index() + 1) % len
        } else {
            (self.index() + len - 1) % len
        };
        Self::from_index(next)
    }

    /// The short label shown as the segment tooltip.
    pub fn label(self) -> &'static str {
        match self {
            Self::Light => "Light",
            Self::Dark => "Dark",
            Self::System => "Follow system",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preference_path(home: &Path) -> std::path::PathBuf {
        home.join("nested").join("theme-preference.json")
    }

    #[test]
    fn defaults_to_system_when_the_record_is_missing_or_damaged() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("theme-preference.json");
        assert_eq!(ThemePreference::load(&path), ThemePreference::System);

        fs::write(&path, b"{").unwrap();
        assert_eq!(ThemePreference::load(&path), ThemePreference::System);
        fs::write(&path, br#"{"theme":"sepia"}"#).unwrap();
        assert_eq!(ThemePreference::load(&path), ThemePreference::System);
        fs::write(&path, br#"{"theme":123}"#).unwrap();
        assert_eq!(ThemePreference::load(&path), ThemePreference::System);
        fs::write(&path, br#"{"other":"dark"}"#).unwrap();
        assert_eq!(ThemePreference::load(&path), ThemePreference::System);
    }

    #[test]
    fn loads_a_preference_saved_with_a_utf8_bom() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("theme-preference.json");
        fs::write(&path, b"\xef\xbb\xbf{\"theme\":\"dark\"}\n").unwrap();
        assert_eq!(ThemePreference::load(&path), ThemePreference::Dark);
    }

    #[test]
    fn round_trips_each_preference_atomically() {
        let home = tempfile::tempdir().unwrap();
        let path = preference_path(home.path());
        for preference in THEME_PREFERENCES {
            preference.save(&path).unwrap();
            assert_eq!(ThemePreference::load(&path), preference);
        }

        ThemePreference::Dark.save(&path).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\"theme\":\"dark\"}\n");
        ThemePreference::Light.save(&path).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "{\"theme\":\"light\"}\n"
        );
        ThemePreference::System.save(&path).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "{\"theme\":\"system\"}\n"
        );
    }

    #[test]
    fn resolves_against_the_system_only_when_following_it() {
        assert!(ThemePreference::System.resolved_dark(true));
        assert!(!ThemePreference::System.resolved_dark(false));
        assert!(!ThemePreference::Light.resolved_dark(true));
        assert!(ThemePreference::Dark.resolved_dark(false));
        assert_eq!(ThemePreference::Light.explicit_dark(), Some(false));
        assert_eq!(ThemePreference::Dark.explicit_dark(), Some(true));
        assert_eq!(ThemePreference::System.explicit_dark(), None);
    }

    #[test]
    fn segments_cycle_in_light_dark_system_order() {
        assert_eq!(ThemePreference::Light.index(), 0);
        assert_eq!(ThemePreference::Dark.index(), 1);
        assert_eq!(ThemePreference::System.index(), 2);
        assert_eq!(ThemePreference::from_index(0), ThemePreference::Light);
        assert_eq!(ThemePreference::from_index(99), ThemePreference::System);

        assert_eq!(ThemePreference::Light.shifted(true), ThemePreference::Dark);
        assert_eq!(ThemePreference::Dark.shifted(true), ThemePreference::System);
        assert_eq!(
            ThemePreference::System.shifted(true),
            ThemePreference::Light
        );
        assert_eq!(
            ThemePreference::Light.shifted(false),
            ThemePreference::System
        );
        assert_eq!(
            ThemePreference::System.shifted(false),
            ThemePreference::Dark
        );
    }
}
