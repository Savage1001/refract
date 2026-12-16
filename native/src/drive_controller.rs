use crate::Library;
use gpui::{Context, Task, Window};
use refract_native::{
    drive::{
        self, Backup, OpenProjects, Remote, Request, Settings, State, auth, remote::GoogleDrive,
    },
    profile_path::Profile,
};
use std::{path::PathBuf, time::Duration};

pub(super) enum Action {
    Connect,
    Disconnect,
    SyncNow,
    BackupNow,
    Refresh,
    Restore(String),
    Configure(Settings),
    Automatic,
    Initialize,
}

#[derive(Default)]
pub(super) struct DriveState {
    pub connected: bool,
    pub busy: bool,
    pub status: String,
    pub last_success: Option<i64>,
    pub quota: Option<(u64, Option<u64>)>,
    pub settings: Settings,
    pub backups: Vec<Backup>,
    pub open: OpenProjects,
    sender: Option<async_channel::Sender<Action>>,
    _worker: Option<Task<()>>,
    timer: Option<Task<()>>,
    failures: u32,
}

struct Job {
    action: Action,
    profile: Profile,
    dir: PathBuf,
    open: OpenProjects,
}
#[derive(Default)]
struct Output {
    connected: bool,
    settings: Settings,
    last_success: Option<i64>,
    status: String,
    quota: Option<(u64, Option<u64>)>,
    report: Option<drive::Report>,
}
impl Job {
    fn execute(self, urls: async_channel::Sender<String>) -> Result<Output, String> {
        let path = self.profile.dir();
        let mut state = State::load(path)?;
        let mut output = Output {
            settings: state.settings.clone(),
            last_success: state.last_success,
            ..Default::default()
        };
        let automatic = matches!(self.action, Action::Automatic);
        let request = match self.action {
            Action::Initialize => {
                output.connected = auth::connected(path);
                if output.connected {
                    output.status = "Waiting for sync".into();
                }
                return Ok(output);
            }
            Action::Configure(settings) => {
                state.settings = settings.clone();
                state.save(path)?;
                output.connected = auth::connected(path);
                output.settings = settings;
                output.status = "Settings saved".into();
                return Ok(output);
            }
            Action::Disconnect => {
                auth::disconnect(path)?;
                state.reset_account();
                state.save(path)?;
                return Ok(Output {
                    settings: state.settings,
                    status: "Disconnected. Your local projects and Drive data are unchanged."
                        .into(),
                    ..Default::default()
                });
            }
            Action::Connect => {
                auth::connect(path, move |url| {
                    let _ = urls.try_send(url);
                })?;
                state.reset_account();
                state.save(path)?;
                output.connected = true;
                output.last_success = None;
                output.status = "Connected to Google Drive".into();
                return Ok(output);
            }
            Action::Automatic => Request::Automatic,
            Action::SyncNow => Request::Sync,
            Action::BackupNow => Request::Backup,
            Action::Refresh => Request::List,
            Action::Restore(id) => Request::Restore(id),
        };
        let token = match auth::token(path) {
            Ok(token) => token,
            Err(error) if !auth::connected(path) => {
                output.status = error;
                output.last_success = None;
                return Ok(output);
            }
            Err(error) => return Err(error),
        };
        output.connected = true;
        let remote = GoogleDrive::new(&token)?;
        let report = drive::run(
            &remote,
            &self.profile,
            &self.dir,
            &self.open,
            &mut state,
            request,
        )?;
        output.last_success = state.last_success;
        output.status = if let Some(error) = report.errors.first() {
            format!("{} failed. {error}", report.errors.len())
        } else if report.pending > 0 {
            format!(
                "Close {} open project(s) to receive changes.",
                report.pending
            )
        } else if report.conflicts > 0 {
            format!(
                "Kept {} conflicting edit(s) as separate projects.",
                report.conflicts
            )
        } else if report.preferences_changed {
            "Preferences received. Restart to apply them.".into()
        } else if report.saved > 0 {
            format!("Saved {} backup(s)", report.saved)
        } else if report.changed {
            "Library updated".into()
        } else if report.uploaded > 0 {
            format!("Uploaded {} change(s)", report.uploaded)
        } else {
            "Up to date".into()
        };
        if !automatic || report.saved > 0 || report.uploaded > 0 {
            output.quota = remote.quota().ok();
        }
        output.report = Some(report);
        Ok(output)
    }
}

impl Library {
    pub(super) fn start_drive(window: &Window, cx: &mut Context<Self>) -> DriveState {
        let (sender, receiver) = async_channel::bounded::<Action>(1);
        let executor = cx.background_executor().clone();
        let worker = cx.spawn_in(window, async move |library, cx| {
            while let Ok(action) = receiver.recv().await {
                let init = matches!(action, Action::Initialize | Action::Connect);
                let Ok(job) = library.update(cx, |view, _| Job {
                    profile: view.profile.clone(),
                    dir: view.projects_dir.clone(),
                    open: view.drive.open.clone(),
                    action,
                }) else {
                    break;
                };
                let (urls, browser) = async_channel::bounded(1);
                let work = executor.spawn(async move {
                    let dir = job.dir.clone();
                    let result = job.execute(urls);
                    let projects = result
                        .as_ref()
                        .ok()
                        .and_then(|o| o.report.as_ref())
                        .filter(|r| r.changed)
                        .map(|_| refract_native::list_projects(&dir));
                    (result, projects)
                });
                if let Ok(url) = browser.recv().await {
                    let _ = cx.update(|_, app| app.open_url(&url));
                }
                let (result, projects) = work.await;
                let updated = library.update_in(cx, |view, window, cx| {
                    view.drive.busy = false;
                    match result {
                        Ok(out) => view.apply_drive_result(out, window, cx),
                        Err(error) => {
                            view.drive.status = error;
                            view.drive.failures = view.drive.failures.saturating_add(1);
                        }
                    }
                    if let Some(projects) = projects {
                        view.set_projects(projects, window, cx);
                    }
                    view.schedule_drive(init, cx);
                    cx.notify();
                });
                if updated.is_err() {
                    break;
                }
            }
        });
        let _ = sender.try_send(Action::Initialize);
        DriveState {
            sender: Some(sender),
            _worker: Some(worker),
            busy: true,
            ..Default::default()
        }
    }

    fn apply_drive_result(&mut self, out: Output, window: &Window, cx: &mut Context<Self>) {
        self.drive.settings = out.settings;
        self.drive.connected = out.connected;
        self.drive.last_success = out.last_success;
        self.drive.status = out.status;
        self.drive.failures = 0;
        if !out.connected {
            self.drive.backups.clear();
            self.drive.quota = None;
        }
        if out.quota.is_some() {
            self.drive.quota = out.quota;
        }
        if let Some(report) = out.report {
            if !report.errors.is_empty() {
                self.drive.failures = 1;
            }
            if report.conflicts > 0 {
                self.show_toast(
                    "Drive found conflicting edits. Both versions are in your library.",
                    false,
                    window,
                    cx,
                );
            }
            self.drive.backups = report.backups;
        }
    }

    fn schedule_drive(&mut self, soon: bool, cx: &mut Context<Self>) {
        self.drive.timer = None;
        if !self.drive.connected || !(self.drive.settings.sync || self.drive.settings.backup) {
            return;
        }
        let delay = if soon {
            2
        } else if self.drive.settings.sync {
            15_u64 << self.drive.failures.min(5)
        } else {
            300
        };
        let timer = cx.background_executor().timer(Duration::from_secs(delay));
        self.drive.timer = Some(cx.spawn(async move |library, cx| {
            timer.await;
            let _ = library.update(cx, |view, cx| view.drive_action(Action::Automatic, cx));
        }));
    }

    pub(super) fn drive_action(&mut self, action: Action, cx: &mut Context<Self>) {
        if self.drive.busy || self.preparing_exit() {
            return;
        }
        if self.storage_move_active()
            || !matches!(self.projects, Some(Ok(_)))
            || self.project_library_task.is_some()
            || self.project_rename_task.is_some()
        {
            self.drive.status = "Waiting for the project library".into();
            self.schedule_drive(false, cx);
            cx.notify();
            return;
        }
        if let Some(sender) = &self.drive.sender
            && sender.try_send(action).is_ok()
        {
            self.drive.busy = true;
            self.drive.timer = None;
            cx.notify();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_grant_returns_disconnected_state_for_reconnect() {
        let root = tempfile::tempdir().unwrap();
        let profile = Profile::new(root.path());
        let job = Job {
            action: Action::Automatic,
            dir: profile.projects_dir(),
            profile,
            open: OpenProjects::default(),
        };
        let out = job.execute(async_channel::bounded(1).0).unwrap();
        assert!(!out.connected);
        assert!(out.status.contains("Connect"));
        assert!(out.report.is_none());
    }
}
