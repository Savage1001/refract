use super::{
    Backup, Item, OpenProjects, Remote, Report, Request, State,
    snapshot::{self, Install},
};
use crate::{
    Project, profile_path::Profile, project_catalog::LibraryPreferences,
    theme_preference::ThemePreference,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::Path};

const PREFS: &str = "preferences";
fn digest(data: &[u8]) -> String {
    blake3::hash(data).to_hex().to_string()
}

struct Record<'a> {
    item: &'a Item,
    key: &'a str,
    hash: &'a str,
    backup: Option<String>,
}
impl<'a> Record<'a> {
    fn parse(item: &'a Item) -> Option<Self> {
        let mut parts = item.name.split('.');
        let kind = parts.next()?;
        let key = parts.next()?;
        if key != PREFS && !crate::is_project_id(key) {
            return None;
        }
        let hash = parts.next()?;
        if hash.len() != 64 || !hash.bytes().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        let backup = match kind {
            "backup1" => Some(String::from_utf8(B64.decode(parts.next()?).ok()?).ok()?),
            "sync1" => None,
            _ => return None,
        };
        parts.next().is_none().then_some(Self {
            item,
            key,
            hash,
            backup,
        })
    }
    fn read(&self, remote: &dyn Remote) -> Result<Vec<u8>, String> {
        let bytes = remote.download(&self.item.id)?;
        if digest(&bytes) != self.hash {
            return Err("Drive snapshot checksum mismatch.".into());
        }
        Ok(bytes)
    }
}

#[derive(Serialize, Deserialize)]
struct Preferences {
    theme: ThemePreference,
    library: LibraryPreferences,
}
impl Preferences {
    fn read(profile: &Profile) -> Result<Vec<u8>, String> {
        serde_json::to_vec(&Self {
            theme: ThemePreference::load(&profile.theme_preference_file()),
            library: LibraryPreferences::read(&profile.library_preferences_file()),
        })
        .map_err(|e| e.to_string())
    }
    fn apply(profile: &Profile, data: &[u8]) -> Result<(), String> {
        let prefs: Self =
            serde_json::from_slice(data).map_err(|_| "Invalid preferences on Drive.")?;
        prefs
            .theme
            .save(&profile.theme_preference_file())
            .and_then(|()| prefs.library.save(&profile.library_preferences_file()))
            .map_err(|e| e.to_string())
    }
}

fn stamp(root: &Path) -> std::io::Result<blake3::Hash> {
    use std::{fs, io, time::UNIX_EPOCH};
    let mut hash = blake3::Hasher::new();
    let mut stack = vec![root.to_path_buf()];
    let mut count = 0;
    while let Some(path) = stack.pop() {
        count += 1;
        let meta = path.symlink_metadata()?;
        if count > 20001 || crate::project_management::is_link(&meta) {
            return Err(io::Error::other("Uncacheable project"));
        }
        let name = path.as_os_str().as_encoded_bytes();
        hash.update(&name.len().to_le_bytes())
            .update(name)
            .update(&meta.len().to_le_bytes());
        hash.update(
            &meta
                .modified()?
                .duration_since(UNIX_EPOCH)
                .map_err(io::Error::other)?
                .as_nanos()
                .to_le_bytes(),
        );
        if meta.is_dir() {
            for child in fs::read_dir(&path)? {
                let child = child?;
                if path == root
                    && child.file_name().to_string_lossy().starts_with('.')
                    && !matches!(
                        child.file_name().to_str(),
                        Some(".refract.json" | ".refract-comments.json" | ".refract-versions")
                    )
                {
                    continue;
                }
                stack.push(child.path());
            }
        }
    }
    Ok(hash.finalize())
}

struct Pass<'a> {
    remote: &'a dyn Remote,
    profile: &'a Profile,
    dir: &'a Path,
    open: &'a OpenProjects,
    state: &'a mut State,
    report: Report,
}

impl Pass<'_> {
    fn backup(
        &mut self,
        key: &str,
        name: &str,
        data: &[u8],
        old: &[&Record<'_>],
        force: bool,
    ) -> Result<(), String> {
        let now = chrono::Utc::now().timestamp();
        let interval = i64::from(self.state.settings.interval_hours.max(1)) * 3600;
        if !force
            && old
                .first()
                .is_some_and(|b| now.saturating_sub(b.item.created) < interval)
        {
            return Ok(());
        }
        let hash = digest(data);
        if !force && old.first().is_some_and(|b| b.hash == hash) {
            return Ok(());
        }
        let label = if key == PREFS {
            "Preferences (replaces settings)".into()
        } else {
            name.chars().take(100).collect::<String>()
        };
        let id = self.remote.create(
            &format!("backup1.{key}.{hash}.{}", B64.encode(&label)),
            data,
        )?;
        self.report.saved += 1;
        self.report.backups.push(Backup {
            id,
            name: label,
            created: now,
        });
        for record in old.iter().skip(self.state.settings.keep.max(1) - 1) {
            self.remote.delete(&record.item.id)?;
            self.report.backups.retain(|b| b.id != record.item.id);
        }
        Ok(())
    }

    fn copy(&mut self, key: &str, data: &[u8], suffix: &str) -> Result<(), String> {
        snapshot::install(self.dir, key, data, Install::Copy(suffix))?;
        self.report.changed = true;
        Ok(())
    }

    fn sync(
        &mut self,
        key: &str,
        local: Option<&[u8]>,
        heads: &[&Record<'_>],
    ) -> Result<(), String> {
        let hash = local.map(digest);
        let base = self.state.bases.get(key).cloned();
        let current = heads.first().copied();
        let incoming = current
            .is_some_and(|r| Some(r.hash) != hash.as_deref() && Some(r.hash) != base.as_deref());
        let divergent = incoming && local.is_some() && hash != base;
        let _reservation = if incoming && key != PREFS {
            if !self.open.try_open(key) {
                self.report.pending += 1;
                return Ok(());
            }
            Some(super::Reservation(self.open, key))
        } else {
            None
        };
        // A concurrent upload can leave multiple heads. Preserve each distinct
        // losing revision before retiring its Drive ID.
        for (index, other) in heads.iter().enumerate().skip(1) {
            if key != PREFS
                && !heads[..index].iter().any(|h| h.hash == other.hash)
                && (Some(other.hash) != hash.as_deref() || (incoming && !divergent))
            {
                let data = other.read(self.remote)?;
                self.copy(key, &data, " (Drive conflict)")?;
                self.report.conflicts += 1;
            }
        }
        if incoming {
            let head = current.unwrap();
            let data = head.read(self.remote)?;
            if key == PREFS {
                if Preferences::read(self.profile)? != local.unwrap() {
                    return Err("Preferences changed during sync. Retry.".into());
                }
                Preferences::apply(self.profile, &data)?;
                self.report.preferences_changed = true;
            } else {
                if divergent {
                    snapshot::install(
                        self.dir,
                        key,
                        local.unwrap(),
                        Install::Copy(" (local conflict)"),
                    )?;
                    self.report.changed = true;
                    self.report.conflicts += 1;
                }
                snapshot::install(
                    self.dir,
                    key,
                    &data,
                    hash.as_deref().map_or(Install::New, Install::Replace),
                )?;
                self.report.changed = true;
            }
            self.state
                .bases
                .insert(key.to_owned(), head.hash.to_owned());
        } else if let (Some(data), Some(hash)) = (local, hash) {
            if current.is_none_or(|r| r.hash != hash) {
                self.remote.create(&format!("sync1.{key}.{hash}"), data)?;
                self.report.uploaded += 1;
            }
            self.state.bases.insert(key.to_owned(), hash);
        }
        if self.state.bases.get(key) != base.as_ref() {
            self.state.save(self.profile.dir())?;
        }
        let keep = usize::from(
            current.is_some_and(|h| self.state.bases.get(key).is_some_and(|hash| hash == h.hash)),
        );
        for stale in heads.iter().skip(keep) {
            self.remote.delete(&stale.item.id)?;
        }
        Ok(())
    }
}

pub fn run(
    remote: &dyn Remote,
    profile: &Profile,
    dir: &Path,
    open: &OpenProjects,
    state: &mut State,
    request: Request,
) -> Result<Report, String> {
    super::recover(dir)?;
    let mut items = remote.list()?;
    items.sort_by(|a, b| (b.created, &b.id).cmp(&(a.created, &a.id)));
    let records: Vec<_> = items.iter().filter_map(Record::parse).collect();
    let mut pass = Pass {
        remote,
        profile,
        dir,
        open,
        state,
        report: Report::default(),
    };
    for r in &records {
        if let Some(name) = &r.backup {
            pass.report.backups.push(Backup {
                id: r.item.id.clone(),
                name: name.clone(),
                created: r.item.created,
            });
        }
    }
    match request {
        Request::List => return Ok(pass.report),
        Request::Restore(ref id) => {
            let r = records
                .iter()
                .find(|r| r.backup.is_some() && r.item.id == *id)
                .ok_or("This backup is no longer available.")?;
            let data = r.read(remote)?;
            if r.key == PREFS {
                Preferences::apply(profile, &data)?;
                pass.report.preferences_changed = true
            } else {
                pass.copy(r.key, &data, " (restored)")?
            }
            return Ok(pass.report);
        }
        _ => {}
    }
    let automatic = matches!(request, Request::Automatic);
    let sync = matches!(request, Request::Sync) || automatic && pass.state.settings.sync;
    let backup = matches!(request, Request::Backup) || automatic && pass.state.settings.backup;
    let mut projects: BTreeMap<String, Option<Project>> = crate::list_projects(dir)
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|p| (p.id.clone(), Some(p)))
        .collect();
    if sync {
        // A project removed locally stays removed here. Never infer a remote
        // delete from a missing directory (including an unmounted drive).
        for key in pass.state.bases.keys() {
            if key != PREFS && !projects.contains_key(key) {
                pass.state.suppressed.insert(key.clone());
            }
        }
        for r in &records {
            if r.backup.is_none() && r.key != PREFS && !pass.state.suppressed.contains(r.key) {
                projects.entry(r.key.to_owned()).or_default();
            }
        }
    }
    if pass.state.settings.preferences {
        projects.insert(PREFS.to_owned(), None);
    }
    for (key, project) in projects {
        let name = project.as_ref().map_or(
            if key == PREFS {
                "Preferences"
            } else {
                "Incoming project"
            },
            |p| p.name.as_str(),
        );
        let (old, heads): (Vec<_>, Vec<_>) = records
            .iter()
            .filter(|r| r.key == key)
            .partition(|r| r.backup.is_some());
        // Do not recompress unchanged projects on every background tick.
        // Explicit operations always read the full content.
        let stamp = if automatic && project.is_some() {
            stamp(&dir.join(&key)).ok()
        } else {
            None
        };
        if let Some(stamp) = stamp
            && let Ok(cache) = open.cache.lock()
            && let Some((previous, hash)) = cache.get(&key)
            && *previous == stamp
            && (!sync
                || (heads.len() == 1
                    && heads[0].hash == hash
                    && pass.state.bases.get(&key) == Some(hash)))
            && (!backup
                || old.first().is_some_and(|b| {
                    b.hash == hash
                        || chrono::Utc::now()
                            .timestamp()
                            .saturating_sub(b.item.created)
                            < 3600 * i64::from(pass.state.settings.interval_hours.max(1))
                }))
        {
            continue;
        }
        let data = if key == PREFS {
            Preferences::read(profile).map(Some)
        } else {
            project.as_ref().map(|p| snapshot::pack(dir, p)).transpose()
        };
        let data = match data {
            Ok(d) => d,
            Err(e) => {
                pass.report.errors.push(format!("{name}: {e}"));
                continue;
            }
        };
        if let Some(bytes) = &data {
            pass.state.suppressed.remove(&key);
            if let Some(stamp) = stamp
                && let Ok(mut cache) = open.cache.lock()
            {
                cache.insert(key.clone(), (stamp, digest(bytes)));
            }
        }
        if backup
            && let Some(bytes) = &data
            && let Err(e) = pass.backup(&key, name, bytes, &old, !automatic)
        {
            pass.report.errors.push(format!("{name} backup: {e}"));
        }
        if sync && let Err(e) = pass.sync(&key, data.as_deref(), &heads) {
            pass.report.errors.push(format!("{name} sync: {e}"));
        }
    }
    pass.report
        .backups
        .sort_by_key(|b| std::cmp::Reverse(b.created));
    if sync && pass.report.errors.is_empty() && pass.report.pending == 0 {
        pass.state.last_success = Some(chrono::Utc::now().timestamp());
    }
    pass.state.save(profile.dir())?;
    Ok(pass.report)
}
