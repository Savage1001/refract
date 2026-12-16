//! Whole-project sync. Each upload gets a new Drive ID. Only retire IDs
//! observed before publishing, so racing writers leave both versions intact.
pub mod auth;
mod engine;
pub mod remote;
mod snapshot;

pub fn recover(projects: &Path) -> Result<(), String> {
    snapshot::recover_all(projects)
}

use crate::preferences::{Durability, TrailingNewline, save_json};
pub use engine::run;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::{Arc, Mutex},
};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct Settings {
    pub sync: bool,
    pub backup: bool,
    pub preferences: bool,
    pub interval_hours: u32,
    pub keep: usize,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            sync: true,
            backup: true,
            preferences: false,
            interval_hours: 24,
            keep: 7,
        }
    }
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
pub struct State {
    pub settings: Settings,
    pub last_success: Option<i64>,
    bases: HashMap<String, String>,
    suppressed: HashSet<String>,
}
impl State {
    pub fn load(profile: &Path) -> Result<Self, String> {
        let path = profile.join(".refract-drive.json");
        match crate::read_local_file(profile, &path, 8 * 1024 * 1024) {
            Ok(bytes) => {
                serde_json::from_slice(&bytes).map_err(|_| "Cannot read Drive sync state.".into())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.to_string()),
        }
    }
    pub fn save(&self, profile: &Path) -> Result<(), String> {
        save_json(
            &profile.join(".refract-drive.json"),
            self,
            Durability::Sync,
            TrailingNewline::Yes,
        )
        .map_err(|e| e.to_string())
    }
    pub fn reset_account(&mut self) {
        self.bases.clear();
        self.suppressed.clear();
        self.last_success = None;
    }
}

#[derive(Debug)]
pub struct Item {
    pub id: String,
    pub name: String,
    pub created: i64,
}
pub trait Remote {
    fn list(&self) -> Result<Vec<Item>, String>;
    fn download(&self, id: &str) -> Result<Vec<u8>, String>;
    fn create(&self, name: &str, data: &[u8]) -> Result<String, String>;
    fn delete(&self, id: &str) -> Result<(), String>;
    fn quota(&self) -> Result<(u64, Option<u64>), String>;
}
#[derive(Clone)]
pub struct Backup {
    pub id: String,
    pub name: String,
    pub created: i64,
}

pub enum Request {
    Automatic,
    Sync,
    Backup,
    List,
    Restore(String),
}
#[derive(Default)]
pub struct Report {
    pub backups: Vec<Backup>,
    pub changed: bool,
    pub pending: usize,
    pub conflicts: usize,
    pub errors: Vec<String>,
    pub uploaded: usize,
    pub saved: usize,
    pub preferences_changed: bool,
}

/// Opening a tab and applying a remote snapshot are mutually exclusive.
/// The UI only tries the lock, so disk work never blocks the event loop.
#[derive(Clone, Default)]
pub struct OpenProjects {
    open: Arc<Mutex<HashSet<String>>>,
    cache: Arc<Mutex<HashMap<String, (blake3::Hash, String)>>>,
}
struct Reservation<'a>(&'a OpenProjects, &'a str);
impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        self.0.close(self.1);
    }
}
impl OpenProjects {
    pub fn try_open(&self, id: &str) -> bool {
        let Ok(mut set) = self.open.try_lock() else {
            return false;
        };
        set.insert(id.to_owned())
    }
    pub fn close(&self, id: &str) {
        self.open
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
    }
}
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_live;
