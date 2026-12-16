use super::*;
use crate::{create_project, list_projects, profile_path::Profile, read_source, save_source};
use std::cell::{Cell, RefCell};

type StoredFile = (String, Vec<u8>, i64);
#[derive(Default)]
struct Memory {
    files: RefCell<HashMap<String, StoredFile>>,
    serial: Cell<i64>,
    offline: Cell<bool>,
}
impl Remote for Memory {
    fn list(&self) -> Result<Vec<Item>, String> {
        if self.offline.get() {
            return Err("Offline".into());
        }
        Ok(self
            .files
            .borrow()
            .iter()
            .map(|(id, (name, _, created))| Item {
                id: id.clone(),
                name: name.clone(),
                created: *created,
            })
            .collect())
    }
    fn create(&self, name: &str, data: &[u8]) -> Result<String, String> {
        let serial = self.serial.get() + 1;
        self.serial.set(serial);
        let id = serial.to_string();
        self.files.borrow_mut().insert(
            id.clone(),
            (
                name.into(),
                data.to_vec(),
                chrono::Utc::now().timestamp() + serial,
            ),
        );
        Ok(id)
    }
    fn download(&self, id: &str) -> Result<Vec<u8>, String> {
        self.files
            .borrow()
            .get(id)
            .map(|f| f.1.clone())
            .ok_or("Missing file".into())
    }
    fn delete(&self, id: &str) -> Result<(), String> {
        self.files.borrow_mut().remove(id);
        Ok(())
    }
    fn quota(&self) -> Result<(u64, Option<u64>), String> {
        Ok((0, None))
    }
}

struct Device {
    _temp: tempfile::TempDir,
    profile: Profile,
    open: OpenProjects,
}
impl Device {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let profile = Profile::new(temp.path());
        std::fs::create_dir(profile.projects_dir()).unwrap();
        Self {
            _temp: temp,
            profile,
            open: OpenProjects::default(),
        }
    }
    fn run(&self, remote: &Memory, request: Request) -> Report {
        let mut state = State::load(self.profile.dir()).unwrap();
        let report = run(
            remote,
            &self.profile,
            &self.profile.projects_dir(),
            &self.open,
            &mut state,
            request,
        )
        .unwrap();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        report
    }
    fn edit(&self, project: &crate::Project, text: &str) {
        let dir = self.profile.projects_dir();
        let old = read_source(&dir, project, "main.tex").unwrap();
        save_source(&dir, project, "main.tex", &old, text).unwrap();
    }
    fn texts(&self) -> Vec<String> {
        let dir = self.profile.projects_dir();
        let mut texts: Vec<_> = list_projects(&dir)
            .unwrap()
            .iter()
            .map(|p| read_source(&dir, p, "main.tex").unwrap())
            .collect();
        texts.sort();
        texts
    }
}

#[test]
fn two_devices_defer_open_projects_and_preserve_offline_conflicts() {
    let remote = Memory::default();
    let a = Device::new();
    let b = Device::new();
    let p = create_project(&a.profile.projects_dir(), "Study").unwrap();
    a.edit(&p, "one");
    a.run(&remote, Request::Sync);
    b.run(&remote, Request::Sync);
    assert_eq!(b.texts(), ["one"]);
    assert_eq!(b.run(&remote, Request::Sync).uploaded, 0);
    assert!(b.open.try_open(&p.id));
    a.edit(&p, "two");
    a.run(&remote, Request::Sync);
    assert_eq!(b.run(&remote, Request::Sync).pending, 1);
    assert_eq!(b.texts(), ["one"]);
    b.open.close(&p.id);
    b.run(&remote, Request::Sync);
    assert_eq!(b.texts(), ["two"]);
    remote.offline.set(true);
    b.edit(&p, "offline");
    assert!(
        run(
            &remote,
            &b.profile,
            &b.profile.projects_dir(),
            &b.open,
            &mut State::default(),
            Request::Sync
        )
        .is_err()
    );
    remote.offline.set(false);
    a.edit(&p, "desktop");
    a.run(&remote, Request::Sync);
    assert_eq!(b.run(&remote, Request::Sync).conflicts, 1);
    assert_eq!(b.texts(), ["desktop", "offline"]);
    b.run(&remote, Request::Sync);
    a.run(&remote, Request::Sync);
    assert_eq!(a.texts(), b.texts());
}

#[test]
fn retention_and_restore_are_independent_of_live_files() {
    let remote = Memory::default();
    let a = Device::new();
    let p = create_project(&a.profile.projects_dir(), "Study").unwrap();
    let mut state = State::default();
    state.settings.keep = 2;
    state.save(a.profile.dir()).unwrap();
    for text in ["first", "second", "third"] {
        a.edit(&p, text);
        a.run(&remote, Request::Backup);
    }
    let report = a.run(&remote, Request::List);
    assert_eq!(report.backups.len(), 2);
    assert_eq!(remote.list().unwrap().len(), 2);
    a.run(&remote, Request::Restore(report.backups[1].id.clone()));
    assert_eq!(a.texts(), ["second", "third"]);
}

#[test]
fn local_trash_never_erases_cloud_or_resurrects_on_next_pass() {
    let remote = Memory::default();
    let a = Device::new();
    let p = create_project(&a.profile.projects_dir(), "Study").unwrap();
    a.edit(&p, "source");
    a.run(&remote, Request::Automatic);
    crate::trash_project(&a.profile.projects_dir(), &p).unwrap();
    a.run(&remote, Request::Automatic);
    assert!(a.texts().is_empty());
    let b = Device::new();
    b.run(&remote, Request::Automatic);
    assert_eq!(b.texts(), ["source"]);
    assert_eq!(remote.list().unwrap().len(), 2);
}

#[test]
fn reject_corrupt_snapshots_before_install() {
    let remote = Memory::default();
    let a = Device::new();
    create_project(&a.profile.projects_dir(), "Study").unwrap();
    a.run(&remote, Request::Sync);
    remote.files.borrow_mut().get_mut("1").unwrap().1.push(0);
    let b = Device::new();
    let report = run(
        &remote,
        &b.profile,
        &b.profile.projects_dir(),
        &b.open,
        &mut State::default(),
        Request::Sync,
    )
    .unwrap();
    assert_eq!(report.errors.len(), 1);
    assert!(b.texts().is_empty());
}

#[test]
fn automatic_passes_respect_preferences_and_independent_backup_schedule() {
    use crate::theme_preference::ThemePreference;
    let remote = Memory::default();
    let a = Device::new();
    let b = Device::new();
    let project = create_project(&a.profile.projects_dir(), "Study").unwrap();
    ThemePreference::Dark
        .save(&a.profile.theme_preference_file())
        .unwrap();
    let mut state = State::default();
    state.settings.sync = false;
    state.save(a.profile.dir()).unwrap();
    assert_eq!(a.run(&remote, Request::Automatic).saved, 1);
    a.edit(&project, "another change");
    assert_eq!(a.run(&remote, Request::Automatic).saved, 0);
    assert_eq!(remote.list().unwrap().len(), 1);
    b.run(&remote, Request::Sync);
    assert!(b.texts().is_empty());
    state.settings.sync = true;
    state.settings.backup = false;
    state.settings.preferences = true;
    state.save(a.profile.dir()).unwrap();
    assert_eq!(a.run(&remote, Request::Automatic).uploaded, 2);
    b.run(&remote, Request::Sync);
    assert_eq!(
        ThemePreference::load(&b.profile.theme_preference_file()),
        ThemePreference::System
    );
    let mut other = State::load(b.profile.dir()).unwrap();
    other.settings.preferences = true;
    other.save(b.profile.dir()).unwrap();
    assert!(b.run(&remote, Request::Sync).preferences_changed);
    assert_eq!(
        ThemePreference::load(&b.profile.theme_preference_file()),
        ThemePreference::Dark
    );
    assert_eq!(b.texts(), ["another change"]);
}

#[test]
fn racing_uploads_are_kept_as_separate_projects() {
    let remote = Memory::default();
    let a = Device::new();
    let b = Device::new();
    let project = create_project(&a.profile.projects_dir(), "Study").unwrap();
    for text in ["first writer", "second writer"] {
        a.edit(&project, text);
        let data = snapshot::pack(&a.profile.projects_dir(), &project).unwrap();
        remote
            .create(
                &format!("sync1.{}.{}", project.id, blake3::hash(&data).to_hex()),
                &data,
            )
            .unwrap();
        if text == "first writer" {
            b.run(&remote, Request::Sync);
            assert_eq!(b.texts(), ["first writer"]);
        }
    }
    assert_eq!(b.run(&remote, Request::Sync).conflicts, 1);
    assert_eq!(b.texts(), ["first writer", "second writer"]);
    assert_eq!(b.run(&remote, Request::Sync).uploaded, 1);
    assert_eq!(remote.list().unwrap().len(), 2);
}
