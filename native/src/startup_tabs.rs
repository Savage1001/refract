use crate::preferences::{Durability, TrailingNewline, save_json};
use crate::{METADATA_LIMIT, is_project_id, read_local_file};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, io, path::Path};

/// Persisted startup tab policy and the last session's open project tabs.
///
/// `restore_tabs_on_startup` is the user-facing switch: `false` (the
/// default) closes every tab on the next launch, while `true` reopens
/// `open_tab_ids` in their saved order and selects `active_tab_id`
/// (`None` selects the home tab). While the switch is on, the app keeps
/// this record current as tabs open, close, reorder, and change
/// selection; while it is off, the record holds only the preferences, so no
/// tab history is kept.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct StartupTabs {
    pub restore_tabs_on_startup: bool,
    pub auto_hide_top_bar: bool,
    pub pdf_stats: bool,
    pub open_tab_ids: Vec<String>,
    pub active_tab_id: Option<String>,
}

/// The subset of a [`StartupTabs`] record that still exists at startup.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RestoredTabs {
    /// Project IDs to reopen, in their saved order.
    pub open: Vec<String>,
    /// The tab to select, or `None` for the home tab.
    pub active: Option<String>,
}

impl StartupTabs {
    /// Read the record at `path`, falling back to the defaults (closing
    /// all tabs) when it is missing or damaged.
    pub fn load(path: &Path) -> Self {
        let root = crate::preferences::directory(path);
        read_local_file(root, path, METADATA_LIMIT)
            .ok()
            .and_then(|contents| serde_json::from_slice(&contents).ok())
            .unwrap_or_default()
    }

    /// Atomically replace the record at `path`. Like the other UI
    /// preferences this skips `fsync`: losing the last tab change to a
    /// crash only means reopening with slightly older tabs. While
    /// remembering is off only the preferences are stored, so a stale tab
    /// list left in the record (by an older build, or by a caller that
    /// rewrote just the flag) is dropped instead of resurrecting when
    /// remembering is turned back on.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        let snapshot = if self.restore_tabs_on_startup {
            self
        } else {
            &Self {
                auto_hide_top_bar: self.auto_hide_top_bar,
                pdf_stats: self.pdf_stats,
                ..Self::default()
            }
        };
        save_json(path, snapshot, Durability::Atomic, TrailingNewline::Yes)
    }

    /// Resolve the saved tabs against the projects that still exist,
    /// preserving order: malformed and duplicate IDs are dropped, IDs
    /// whose projects are gone are dropped, and a selection pointing at
    /// a dropped tab falls back to the home tab (`None`). While
    /// remembering is off the plan is always empty, regardless of any
    /// stale IDs still present in the record.
    pub fn plan(&self, available: &[String]) -> RestoredTabs {
        if !self.restore_tabs_on_startup {
            return RestoredTabs::default();
        }
        let available: HashSet<&str> = available.iter().map(String::as_str).collect();
        let mut seen = HashSet::new();
        let open: Vec<String> = self
            .open_tab_ids
            .iter()
            .filter(|id| is_project_id(id) && available.contains(id.as_str()))
            .filter(|id| seen.insert(id.as_str()))
            .cloned()
            .collect();
        let active = self
            .active_tab_id
            .as_ref()
            .filter(|id| open.contains(id))
            .cloned();
        RestoredTabs { open, active }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const FIRST: &str = "b3b9ffb5-13c0-4d22-b427-54520347684a";
    const SECOND: &str = "b3b9ffb5-13c0-4d22-b427-54520347684b";
    const THIRD: &str = "b3b9ffb5-13c0-4d22-b427-54520347684c";

    fn available() -> Vec<String> {
        vec![FIRST.to_owned(), SECOND.to_owned(), THIRD.to_owned()]
    }

    #[test]
    fn defaults_to_closing_all_tabs_when_the_record_is_missing_or_damaged() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("startup-tabs.json");
        assert_eq!(StartupTabs::load(&path), StartupTabs::default());
        assert!(!StartupTabs::load(&path).restore_tabs_on_startup);

        fs::write(&path, b"{").unwrap();
        assert_eq!(StartupTabs::load(&path), StartupTabs::default());
        fs::write(&path, br#"{"restore_tabs_on_startup":"yes"}"#).unwrap();
        assert_eq!(StartupTabs::load(&path), StartupTabs::default());
    }

    #[test]
    fn round_trips_the_policy_order_and_selection() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("nested").join("startup-tabs.json");
        let tabs = StartupTabs {
            auto_hide_top_bar: false,
            pdf_stats: false,
            restore_tabs_on_startup: true,
            open_tab_ids: vec![SECOND.to_owned(), FIRST.to_owned()],
            active_tab_id: Some(FIRST.to_owned()),
        };
        tabs.save(&path).unwrap();
        assert_eq!(StartupTabs::load(&path), tabs);
    }

    #[test]
    fn plan_keeps_the_saved_order_and_selection() {
        let tabs = StartupTabs {
            auto_hide_top_bar: false,
            pdf_stats: false,
            restore_tabs_on_startup: true,
            open_tab_ids: vec![SECOND.to_owned(), FIRST.to_owned()],
            active_tab_id: Some(FIRST.to_owned()),
        };
        assert_eq!(
            tabs.plan(&available()),
            RestoredTabs {
                open: vec![SECOND.to_owned(), FIRST.to_owned()],
                active: Some(FIRST.to_owned()),
            }
        );
    }

    #[test]
    fn plan_drops_missing_duplicate_and_malformed_tabs_and_falls_back_home() {
        let tabs = StartupTabs {
            auto_hide_top_bar: false,
            pdf_stats: false,
            restore_tabs_on_startup: true,
            open_tab_ids: vec![
                FIRST.to_owned(),
                "not-a-project-id".to_owned(),
                FIRST.to_owned(),
                "b3b9ffb5-13c0-4d22-b427-54520347684d".to_owned(),
                SECOND.to_owned(),
            ],
            active_tab_id: Some("b3b9ffb5-13c0-4d22-b427-54520347684d".to_owned()),
        };
        assert_eq!(
            tabs.plan(&available()),
            RestoredTabs {
                open: vec![FIRST.to_owned(), SECOND.to_owned()],
                active: None,
            }
        );

        // Selecting the home tab survives as no selection.
        let tabs = StartupTabs {
            open_tab_ids: vec![FIRST.to_owned()],
            ..StartupTabs::default()
        };
        assert_eq!(tabs.plan(&available()).active, None);
    }

    #[test]
    fn plan_is_empty_while_remembering_is_off() {
        // A record left over from an enabled session (or rewritten with
        // only the flag changed) must not reopen tabs once the user has
        // turned remembering off.
        let tabs = StartupTabs {
            auto_hide_top_bar: false,
            pdf_stats: false,
            restore_tabs_on_startup: false,
            open_tab_ids: vec![FIRST.to_owned(), SECOND.to_owned()],
            active_tab_id: Some(FIRST.to_owned()),
        };
        assert_eq!(tabs.plan(&available()), RestoredTabs::default());
    }

    #[test]
    fn stats_default_off_and_persist_without_session_restore() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("startup-tabs.json");
        std::fs::write(&path, "{}").unwrap();
        let mut tabs = StartupTabs::load(&path);
        assert!(!tabs.pdf_stats);
        tabs.pdf_stats = true;
        tabs.save(&path).unwrap();
        assert_eq!(StartupTabs::load(&path), tabs);
    }

    #[test]
    fn save_keeps_only_the_switch_while_remembering_is_off() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("startup-tabs.json");
        StartupTabs {
            auto_hide_top_bar: false,
            pdf_stats: false,
            restore_tabs_on_startup: false,
            open_tab_ids: vec![FIRST.to_owned()],
            active_tab_id: Some(FIRST.to_owned()),
        }
        .save(&path)
        .unwrap();
        assert_eq!(StartupTabs::load(&path), StartupTabs::default());
    }
}
