//! Windowless opt-in smoke test. Use an isolated Google test account.
//! Never enumerate projects into the test library or prune real backups.
use super::*;
use crate::{create_project, profile_path::Profile};
use std::cell::RefCell;

struct Sandbox {
    api: remote::GoogleDrive,
    owned: RefCell<HashSet<String>>,
}
impl Remote for Sandbox {
    fn list(&self) -> Result<Vec<Item>, String> {
        Ok(self
            .api
            .list()?
            .into_iter()
            .filter(|i| self.owned.borrow().contains(&i.id))
            .collect())
    }
    fn create(&self, name: &str, bytes: &[u8]) -> Result<String, String> {
        let id = self.api.create(name, bytes)?;
        self.owned.borrow_mut().insert(id.clone());
        Ok(id)
    }
    fn download(&self, id: &str) -> Result<Vec<u8>, String> {
        assert!(self.owned.borrow().contains(id));
        self.api.download(id)
    }
    fn delete(&self, id: &str) -> Result<(), String> {
        assert!(self.owned.borrow().contains(id));
        self.api.delete(id)?;
        self.owned.borrow_mut().remove(id);
        Ok(())
    }
    fn quota(&self) -> Result<(u64, Option<u64>), String> {
        self.api.quota()
    }
}
impl Drop for Sandbox {
    fn drop(&mut self) {
        for id in self.owned.get_mut().drain() {
            if self.api.delete(&id).is_err() {
                eprintln!("Could not remove a disposable Drive test file.")
            }
        }
    }
}

#[test]
#[ignore = "Opens browser for a Google test account and creates temporary app data"]
fn live_google_drive() -> Result<(), String> {
    let temp = tempfile::tempdir().unwrap();
    let a = Profile::new(temp.path().join("a"));
    let b = Profile::new(temp.path().join("b"));
    for profile in [&a, &b] {
        std::fs::create_dir_all(profile.projects_dir()).unwrap();
    }
    auth::connect(a.dir(), |url| {
        let opener = if cfg!(target_os = "windows") {
            "rundll32.exe"
        } else if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        let mut command = std::process::Command::new(opener);
        if cfg!(windows) {
            command.arg("url.dll,FileProtocolHandler");
        }
        command.arg(url).status().expect("Open default browser");
    })?;
    assert!(auth::connected(a.dir()));
    let token = auth::token(a.dir())?;
    let remote = Sandbox {
        api: remote::GoogleDrive::new(&token)?,
        owned: RefCell::default(),
    };
    let _quota = remote.quota()?;
    let project = create_project(&a.projects_dir(), "Refract disposable test").unwrap();
    let open = OpenProjects::default();
    let pass = |profile: &Profile, request| {
        let mut state = State::load(profile.dir())?;
        let report = run(
            &remote,
            profile,
            &profile.projects_dir(),
            &open,
            &mut state,
            request,
        )?;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        Ok::<_, String>(report)
    };
    let report = pass(&a, Request::Automatic)?;
    assert_eq!((report.uploaded, report.saved), (1, 1));
    assert!(pass(&b, Request::Sync)?.changed);
    let original = crate::read_source(&b.projects_dir(), &project, "main.tex").unwrap();
    crate::save_source(
        &b.projects_dir(),
        &project,
        "main.tex",
        &original,
        "second device",
    )
    .unwrap();
    assert_eq!(pass(&b, Request::Sync)?.uploaded, 1);
    assert!(pass(&a, Request::Sync)?.changed);
    assert_eq!(
        crate::read_source(&a.projects_dir(), &project, "main.tex").unwrap(),
        "second device"
    );
    let backup = pass(&a, Request::List)?
        .backups
        .pop()
        .expect("Backup on Drive");
    assert!(pass(&a, Request::Restore(backup.id))?.changed);
    let restored = crate::list_projects(&a.projects_dir())
        .unwrap()
        .into_iter()
        .find(|p| p.id != project.id)
        .unwrap();
    assert_eq!(
        crate::read_source(&a.projects_dir(), &restored, "main.tex").unwrap(),
        original
    );
    for item in remote.list()? {
        remote.delete(&item.id)?;
    }
    assert!(remote.list()?.is_empty());
    Ok(())
}
