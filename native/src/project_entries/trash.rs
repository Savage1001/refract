use super::{
    CreatedFolders, ProjectEntryKind, checked_project_directory, invalid_destination,
    relocate::{check_children, check_entry, checked_target, rename_without_replacement},
};
use crate::{
    METADATA_LIMIT, Project, ProjectFilePath, is_project_id, project_management::is_link,
    read_local_file, trash_cleanup::remove_file_or_tree,
};
use chrono::{DateTime, FixedOffset, SecondsFormat, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{self, Write},
    path::Path,
};
use uuid::Uuid;

const TRASH_DIR: &str = ".refract-trash";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DeletedEntry {
    pub id: String,
    #[serde(rename = "name")]
    pub path: ProjectFilePath,
    #[serde(skip_serializing_if = "Option::is_none")]
    kind: Option<ProjectEntryKind>,
    deleted: Option<String>,
}

impl DeletedEntry {
    pub fn kind(&self) -> ProjectEntryKind {
        self.kind.unwrap_or(ProjectEntryKind::File)
    }

    pub fn deleted_at(&self) -> Option<DateTime<FixedOffset>> {
        DateTime::parse_from_rfc3339(self.deleted.as_deref()?).ok()
    }

    /// Mirrors `DeletedProject::days_remaining` so both trash views show
    /// the same countdown. Legacy records without a deletion timestamp
    /// report `None` and never expire.
    pub fn days_remaining(&self, now: DateTime<Utc>) -> Option<i64> {
        let elapsed = now.signed_duration_since(self.deleted_at()?);
        let remaining = (crate::retention::DELETED_RETENTION - elapsed)
            .num_milliseconds()
            .max(0);
        let day = TimeDelta::days(1).num_milliseconds();
        Some(remaining.saturating_add(day - 1) / day)
    }

    fn expired(&self, now: DateTime<Utc>) -> bool {
        self.deleted_at().is_some_and(|date| {
            now.signed_duration_since(date) >= crate::retention::DELETED_RETENTION
        })
    }
}

pub fn trash_project_entry(
    projects_dir: &Path,
    project: &Project,
    path: &str,
    kind: ProjectEntryKind,
) -> io::Result<DeletedEntry> {
    let path = ProjectFilePath::new(path).map_err(|_| invalid_destination())?;
    if path.is_root() {
        return Err(invalid_destination());
    }
    let folder = checked_project_directory(projects_dir, project)?;
    let source = checked_target(&folder, &path)?;
    check_entry(&source, kind)?;
    if kind == ProjectEntryKind::Folder {
        check_children(&source, 0)?;
    }

    let trash = folder.join(TRASH_DIR);
    match fs::create_dir(&trash) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    check_trash_directory(&trash)?;
    let record = DeletedEntry {
        id: Uuid::new_v4().to_string(),
        path,
        kind: (kind == ProjectEntryKind::Folder).then_some(kind),
        deleted: Some(Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)),
    };
    let record_path = trash.join(format!("{}.json", record.id));
    let bytes = serde_json::to_vec(&record)?;
    if bytes.len() > METADATA_LIMIT {
        return Err(invalid_destination());
    }
    let mut temporary = tempfile::Builder::new()
        .prefix(".refract-trash-")
        .tempfile_in(&trash)?;
    temporary.write_all(&bytes)?;
    temporary.as_file().sync_all()?;
    temporary
        .persist_noclobber(&record_path)
        .map_err(|error| error.error)?;
    // The record is only visible to readers once its payload has moved into place.
    if let Err(error) = rename_without_replacement(&source, &trash.join(&record.id)) {
        remove_matching_record(&trash, &record_path, &bytes);
        return Err(error);
    }
    Ok(record)
}

pub fn list_deleted_entries(
    projects_dir: &Path,
    project: &Project,
) -> io::Result<Vec<DeletedEntry>> {
    list_deleted_entries_with_expiry(projects_dir, project).map(|(entries, _)| entries)
}

/// List restorable deleted entries, permanently removing every entry
/// whose deletion is at least `retention::DELETED_RETENTION` old (the
/// same rule deleted projects use). Returns the surviving entries and
/// how many expired during this pass so callers can surface the removal
/// instead of expiring silently. Records that cannot be verified
/// (missing payload, invalid path) are skipped and preserved, matching
/// the previous listing behavior. An expired entry that cannot be removed
/// is also skipped and left for a later pass, so one stuck item never
/// hides the rest of the trash.
pub fn list_deleted_entries_with_expiry(
    projects_dir: &Path,
    project: &Project,
) -> io::Result<(Vec<DeletedEntry>, usize)> {
    let trash = checked_project_directory(projects_dir, project)?.join(TRASH_DIR);
    match check_trash_directory(&trash) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), 0)),
        Err(error) => return Err(error),
    }
    let now = Utc::now();
    let mut records = Vec::new();
    let mut expired = 0;
    for entry in fs::read_dir(&trash)? {
        let name = entry?.file_name();
        if let Some(id) = name
            .to_str()
            .and_then(|name| name.strip_suffix(".json"))
            .filter(|id| is_project_id(id))
            && let Some((record, bytes)) = read_record(&trash, id)?
        {
            if record.expired(now) {
                if expire_entry(&trash, &record, &bytes).is_ok() {
                    expired += 1;
                }
            } else {
                records.push(record);
            }
        }
    }
    records.sort_by(|left, right| {
        right
            .deleted_at()
            .map(|date| date.with_timezone(&Utc))
            .cmp(&left.deleted_at().map(|date| date.with_timezone(&Utc)))
            .then_with(|| right.deleted.cmp(&left.deleted))
            .then_with(|| left.id.cmp(&right.id))
    });
    Ok((records, expired))
}

/// Remove one expired entry and its record. The record and payload are
/// re-verified immediately before removal, mirroring deleted-project
/// expiry: a record or payload that changed since the listing scan is
/// left alone and reported as interrupted.
fn expire_entry(trash: &Path, record: &DeletedEntry, expected_bytes: &[u8]) -> io::Result<()> {
    check_trash_directory(trash)?;
    let (current, current_bytes) = read_record(trash, &record.id)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::Interrupted,
            "Deleted file changed during cleanup",
        )
    })?;
    if current != *record || current_bytes != expected_bytes || !current.expired(Utc::now()) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "Deleted file changed during cleanup",
        ));
    }
    let source = trash.join(&record.id);
    check_entry(&source, current.kind())?;
    remove_file_or_tree(&source)?;
    // Remove the verified record, propagating failure (mirroring
    // deleted-project expiry): silently keeping it would leave an
    // invisible orphan that is skipped forever while the expiry already
    // counted. A record that no longer matches the verified bytes is an
    // interruption, not a successful expiry.
    let record_path = trash.join(format!("{}.json", record.id));
    let matches = check_entry(&record_path, ProjectEntryKind::File)
        .and_then(|()| read_local_file(trash, &record_path, METADATA_LIMIT))
        .is_ok_and(|current| current == expected_bytes);
    if !matches {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "Deleted file changed during cleanup",
        ));
    }
    remove_record_file(&record_path)?;
    Ok(())
}

pub fn restore_deleted_entry(
    projects_dir: &Path,
    project: &Project,
    id: &str,
) -> io::Result<DeletedEntry> {
    if !is_project_id(id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid deleted file",
        ));
    }
    let folder = checked_project_directory(projects_dir, project)?;
    let trash = folder.join(TRASH_DIR);
    check_trash_directory(&trash)?;
    let (record, bytes) = read_record(&trash, id)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Deleted file not found"))?;
    if record.expired(Utc::now()) {
        expire_entry(&trash, &record, &bytes)?;
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "Deleted file not found",
        ));
    }
    let source = trash.join(id);
    if record.kind() == ProjectEntryKind::Folder {
        check_children(&source, record.path.depth())?;
    }
    let mut parents = CreatedFolders::new(&folder)?;
    let parent = record.path.parent().ok_or_else(invalid_destination)?;
    let target = parents.ensure(&parent)?.join(record.path.name());
    if let Err(error) = rename_without_replacement(&source, &target) {
        if target.symlink_metadata().is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "A file or folder already exists at the original path",
            ));
        }
        return Err(error);
    }
    parents.keep();
    remove_matching_record(&trash, &trash.join(format!("{id}.json")), &bytes);
    Ok(record)
}

fn check_trash_directory(path: &Path) -> io::Result<()> {
    let info = path.symlink_metadata()?;
    if !info.is_dir() || is_link(&info) || path.canonicalize()? != path {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid deleted files directory",
        ));
    }
    Ok(())
}

fn read_record(trash: &Path, id: &str) -> io::Result<Option<(DeletedEntry, Vec<u8>)>> {
    let record_path = trash.join(format!("{id}.json"));
    let bytes = match check_entry(&record_path, ProjectEntryKind::File)
        .and_then(|()| read_local_file(trash, &record_path, METADATA_LIMIT))
    {
        Ok(bytes) => bytes,
        Err(error) if is_missing_or_invalid(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    let Ok(record) = serde_json::from_slice::<DeletedEntry>(&bytes) else {
        return Ok(None);
    };
    if record.id != id || record.path.is_root() {
        return Ok(None);
    }
    match check_entry(&trash.join(id), record.kind()) {
        Ok(()) => Ok(Some((record, bytes))),
        Err(error) if is_missing_or_invalid(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

fn is_missing_or_invalid(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData
    )
}

fn remove_matching_record(trash: &Path, path: &Path, bytes: &[u8]) {
    if check_entry(path, ProjectEntryKind::File)
        .and_then(|()| read_local_file(trash, path, METADATA_LIMIT))
        .is_ok_and(|current| current == bytes)
    {
        let _ = remove_record_file(path);
    }
}

fn remove_record_file(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        #[cfg(windows)]
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            let Ok(info) = path.symlink_metadata() else {
                return Err(error);
            };
            let mut permissions = info.permissions();
            if !info.is_file() || is_link(&info) || !permissions.readonly() {
                return Err(error);
            }
            permissions.set_readonly(false);
            if fs::set_permissions(path, permissions).is_err() {
                return Err(error);
            }
            fs::remove_file(path)
        }
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{create_project, project_tree};
    use serde_json::{Value, json};

    const LEGACY_ID: &str = "cc208c11-54a0-466b-9e6c-9f71513e001b";

    #[test]
    fn round_trips_root_files_and_folders_with_the_existing_record_format() {
        let root = tempfile::tempdir().unwrap();
        let project = create_project(root.path(), "Paper").unwrap();
        let folder = root.path().join(&project.id);
        let metadata = fs::read(folder.join(".refract.json")).unwrap();
        fs::create_dir_all(folder.join("chapters/empty")).unwrap();
        fs::write(folder.join("chapters/.source"), [0, 255]).unwrap();
        let source = fs::read(folder.join("main.tex")).unwrap();
        let main =
            trash_project_entry(root.path(), &project, "main.tex", ProjectEntryKind::File).unwrap();
        let chapters =
            trash_project_entry(root.path(), &project, "chapters", ProjectEntryKind::Folder)
                .unwrap();
        let trash = folder.join(TRASH_DIR);
        let read_json = |id: &str| -> Value {
            serde_json::from_slice(&fs::read(trash.join(format!("{id}.json"))).unwrap()).unwrap()
        };
        let main_json = read_json(&main.id);
        assert!(main_json.get("kind").is_none());
        assert_eq!(main_json["name"], "main.tex");
        assert!(main.deleted_at().is_some());
        assert_eq!(read_json(&chapters.id)["kind"], "folder");
        assert!(project_tree(root.path(), &project).unwrap().is_empty());
        assert_eq!(
            list_deleted_entries(root.path(), &project).unwrap().len(),
            2
        );
        assert_eq!(
            restore_deleted_entry(root.path(), &project, &main.id).unwrap(),
            main
        );
        assert_eq!(
            restore_deleted_entry(root.path(), &project, &chapters.id).unwrap(),
            chapters
        );
        assert_eq!(fs::read(folder.join("main.tex")).unwrap(), source);
        assert_eq!(fs::read(folder.join("chapters/.source")).unwrap(), [0, 255]);
        assert!(folder.join("chapters/empty").is_dir());
        assert_eq!(fs::read(folder.join(".refract.json")).unwrap(), metadata);
        assert!(
            list_deleted_entries(root.path(), &project)
                .unwrap()
                .is_empty()
        );
        assert!(fs::read_dir(trash).unwrap().next().is_none());
    }

    #[test]
    fn restores_legacy_paths_and_preserves_deleted_items_on_conflict() {
        let root = tempfile::tempdir().unwrap();
        let project = create_project(root.path(), "Paper").unwrap();
        let folder = root.path().join(&project.id);
        let trash = folder.join(TRASH_DIR);
        let record = trash.join(format!("{LEGACY_ID}.json"));
        fs::create_dir(&trash).unwrap();
        fs::write(trash.join(LEGACY_ID), "Deleted notes").unwrap();
        fs::write(
            &record,
            json!({"id": LEGACY_ID, "name": "chapters\\notes.tex"}).to_string(),
        )
        .unwrap();
        let entry = list_deleted_entries(root.path(), &project)
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(entry.path, "chapters/notes.tex");
        assert_eq!(entry.kind(), ProjectEntryKind::File);
        fs::create_dir(folder.join("chapters")).unwrap();
        let destination = folder.join(&entry.path);
        fs::write(&destination, "Existing notes").unwrap();
        let conflict = restore_deleted_entry(root.path(), &project, LEGACY_ID).unwrap_err();
        assert_eq!(conflict.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&destination).unwrap(), "Existing notes");
        assert!(record.exists());
        assert_eq!(
            fs::read_to_string(trash.join(LEGACY_ID)).unwrap(),
            "Deleted notes"
        );
        fs::remove_file(destination).unwrap();
        fs::remove_dir(folder.join("chapters")).unwrap();
        restore_deleted_entry(root.path(), &project, LEGACY_ID).unwrap();
        assert_eq!(
            fs::read_to_string(folder.join(entry.path)).unwrap(),
            "Deleted notes"
        );
    }

    #[test]
    fn expires_deleted_files_after_thirty_days_but_preserves_the_rest() {
        let root = tempfile::tempdir().unwrap();
        let project = create_project(root.path(), "Paper").unwrap();
        let folder = root.path().join(&project.id);
        for name in ["keep.tex", "expire.tex"] {
            fs::write(folder.join(name), name).unwrap();
        }
        fs::create_dir_all(folder.join("gone")).unwrap();
        fs::write(folder.join("gone/inside.tex"), "inside").unwrap();
        let keep =
            trash_project_entry(root.path(), &project, "keep.tex", ProjectEntryKind::File).unwrap();
        let expire =
            trash_project_entry(root.path(), &project, "expire.tex", ProjectEntryKind::File)
                .unwrap();
        let gone =
            trash_project_entry(root.path(), &project, "gone", ProjectEntryKind::Folder).unwrap();

        let trash = folder.join(TRASH_DIR);
        let backdate = |id: &str, days: i64| {
            let record = trash.join(format!("{id}.json"));
            let mut value: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
            value["deleted"] = json!(
                (Utc::now() - TimeDelta::days(days)).to_rfc3339_opts(SecondsFormat::Millis, true)
            );
            fs::write(&record, value.to_string()).unwrap();
        };
        backdate(&keep.id, 29);
        backdate(&expire.id, 31);
        backdate(&gone.id, 31);

        // A legacy record with no deletion timestamp never expires.
        fs::write(trash.join(LEGACY_ID), "Legacy notes").unwrap();
        let legacy_record = trash.join(format!("{LEGACY_ID}.json"));
        fs::write(
            &legacy_record,
            json!({"id": LEGACY_ID, "name": "legacy.tex"}).to_string(),
        )
        .unwrap();
        // An expired record whose payload is missing cannot be verified:
        // it stays invisible and its record file is preserved untouched.
        let unverified_record =
            trash.join(format!("{}.json", "55555555-5555-5555-5555-555555555555"));
        fs::write(
            &unverified_record,
            json!({
                "id": "55555555-5555-5555-5555-555555555555",
                "name": "ghost.tex",
                "deleted": (Utc::now() - TimeDelta::days(31)).to_rfc3339_opts(SecondsFormat::Millis, true)
            })
            .to_string(),
        )
        .unwrap();

        let (entries, expired) = list_deleted_entries_with_expiry(root.path(), &project).unwrap();
        assert_eq!(expired, 2);
        let ids: Vec<&str> = entries.iter().map(|entry| entry.id.as_str()).collect();
        assert_eq!(ids, [keep.id.as_str(), LEGACY_ID]);
        assert!(trash.join(&keep.id).exists());
        assert!(trash.join(format!("{}.json", keep.id)).exists());
        assert!(!trash.join(&expire.id).exists());
        assert!(!trash.join(format!("{}.json", expire.id)).exists());
        assert!(!trash.join(&gone.id).exists());
        assert!(legacy_record.exists());
        assert!(unverified_record.exists());
        assert_eq!(
            restore_deleted_entry(root.path(), &project, &expire.id)
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
        // The 29-day entry is still judged by the same boundary: at
        // exactly 30 days it expires too.
        backdate(&keep.id, 30);
        let (entries, expired) = list_deleted_entries_with_expiry(root.path(), &project).unwrap();
        assert_eq!(expired, 1);
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            [LEGACY_ID]
        );
        assert!(!trash.join(&keep.id).exists());
    }

    #[test]
    fn skips_unpublished_records_and_rejects_paths_outside_the_project() {
        let root = tempfile::tempdir().unwrap();
        let project = create_project(root.path(), "Paper").unwrap();
        let trash = root.path().join(&project.id).join(TRASH_DIR);
        fs::create_dir(&trash).unwrap();
        let record = trash.join(format!("{LEGACY_ID}.json"));
        fs::write(
            &record,
            json!({"id": LEGACY_ID, "name": "main.tex"}).to_string(),
        )
        .unwrap();
        assert!(
            list_deleted_entries(root.path(), &project)
                .unwrap()
                .is_empty()
        );
        fs::write(trash.join(LEGACY_ID), "Keep me").unwrap();
        fs::write(
            record,
            json!({"id": LEGACY_ID, "name": "../paper.tex"}).to_string(),
        )
        .unwrap();
        assert!(
            list_deleted_entries(root.path(), &project)
                .unwrap()
                .is_empty()
        );
        assert!(restore_deleted_entry(root.path(), &project, LEGACY_ID).is_err());
        assert!(!root.path().join("paper.tex").exists());
        assert_eq!(
            fs::read_to_string(trash.join(LEGACY_ID)).unwrap(),
            "Keep me"
        );
    }

    #[test]
    fn skips_records_with_an_empty_path_and_does_not_panic_on_restore() {
        let root = tempfile::tempdir().unwrap();
        let project = create_project(root.path(), "Paper").unwrap();
        let trash = root.path().join(&project.id).join(TRASH_DIR);
        fs::create_dir(&trash).unwrap();
        fs::write(trash.join(LEGACY_ID), "Keep me").unwrap();
        fs::write(
            trash.join(format!("{LEGACY_ID}.json")),
            json!({"id": LEGACY_ID, "name": ""}).to_string(),
        )
        .unwrap();
        assert!(
            list_deleted_entries(root.path(), &project)
                .unwrap()
                .is_empty()
        );
        assert!(restore_deleted_entry(root.path(), &project, LEGACY_ID).is_err());
        assert_eq!(
            fs::read_to_string(trash.join(LEGACY_ID)).unwrap(),
            "Keep me"
        );
    }

    fn set_readonly(path: &Path) {
        let mut permissions = fs::metadata(path).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(path, permissions).unwrap();
    }

    fn backdate_record(trash: &Path, id: &str) {
        let record = trash.join(format!("{id}.json"));
        let mut value: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
        value["deleted"] =
            json!((Utc::now() - TimeDelta::days(31)).to_rfc3339_opts(SecondsFormat::Millis, true));
        fs::write(&record, value.to_string()).unwrap();
    }

    #[test]
    fn expires_read_only_deleted_files_and_folders() {
        let root = tempfile::tempdir().unwrap();
        let project = create_project(root.path(), "Paper").unwrap();
        let folder = root.path().join(&project.id);
        fs::write(folder.join("locked.tex"), "locked").unwrap();
        fs::create_dir_all(folder.join("locked/inside")).unwrap();
        fs::write(folder.join("locked/inside/notes.tex"), "notes").unwrap();
        let file = trash_project_entry(root.path(), &project, "locked.tex", ProjectEntryKind::File)
            .unwrap();
        let tree =
            trash_project_entry(root.path(), &project, "locked", ProjectEntryKind::Folder).unwrap();
        let trash = folder.join(TRASH_DIR);
        set_readonly(&trash.join(&file.id));
        set_readonly(&trash.join(&tree.id).join("inside/notes.tex"));
        set_readonly(&trash.join(&tree.id).join("inside"));
        set_readonly(&trash.join(&tree.id));
        for id in [&file.id, &tree.id] {
            backdate_record(&trash, id);
            set_readonly(&trash.join(format!("{id}.json")));
        }
        let (entries, expired) = list_deleted_entries_with_expiry(root.path(), &project).unwrap();
        assert_eq!(expired, 2);
        assert!(entries.is_empty());
        for id in [&file.id, &tree.id] {
            assert!(!trash.join(id).exists());
            assert!(!trash.join(format!("{id}.json")).exists());
        }
    }

    #[test]
    fn restore_rejects_folder_whose_combined_depth_exceeds_cap() {
        let root = tempfile::tempdir().unwrap();
        let project = create_project(root.path(), "Paper").unwrap();
        #[cfg(windows)]
        let folder =
            Path::new(&format!(r"\\?\{}", root.path().join(&project.id).display())).to_path_buf();
        #[cfg(not(windows))]
        let folder = root.path().join(&project.id);
        let trash = folder.join(TRASH_DIR);
        let id = "66666666-6666-4666-8666-666666666666";
        let payload = trash.join(id);
        let deep = payload.join("d/".repeat(49) + "d");
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("leaf.tex"), "Leaf").unwrap();
        let record_path = "p/".repeat(99) + "p/src";
        fs::write(
            trash.join(format!("{id}.json")),
            json!({
                "id": id,
                "name": record_path,
                "kind": "folder",
                "deleted": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            })
            .to_string(),
        )
        .unwrap();
        let error = restore_deleted_entry(root.path(), &project, id).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(payload.is_dir());
        assert!(!folder.join("p").exists());
        fs::remove_dir_all(payload).unwrap();
    }

    #[test]
    fn lists_deleted_entries_sorted_by_utc_instant_across_offsets() {
        let root = tempfile::tempdir().unwrap();
        let project = create_project(root.path(), "Paper").unwrap();
        let folder = root.path().join(&project.id);
        fs::write(folder.join("older.tex"), "older").unwrap();
        fs::write(folder.join("newer.tex"), "newer").unwrap();
        let older = trash_project_entry(root.path(), &project, "older.tex", ProjectEntryKind::File)
            .unwrap();
        let newer = trash_project_entry(root.path(), &project, "newer.tex", ProjectEntryKind::File)
            .unwrap();
        let trash = folder.join(TRASH_DIR);
        let base = Utc::now() - TimeDelta::hours(4);
        let offset = FixedOffset::east_opt(2 * 3600).unwrap();
        let older_ts = base
            .with_timezone(&offset)
            .to_rfc3339_opts(SecondsFormat::Secs, false);
        let newer_ts = (base + TimeDelta::hours(1)).to_rfc3339_opts(SecondsFormat::Secs, true);
        assert!(older_ts > newer_ts);
        for (id, ts) in [(&older.id, &older_ts), (&newer.id, &newer_ts)] {
            let record = trash.join(format!("{id}.json"));
            let mut value: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
            value["deleted"] = json!(ts);
            fs::write(&record, value.to_string()).unwrap();
        }
        let entries = list_deleted_entries(root.path(), &project).unwrap();
        let ids: Vec<&str> = entries.iter().map(|entry| entry.id.as_str()).collect();
        assert_eq!(ids, [newer.id.as_str(), older.id.as_str()]);
    }

    #[test]
    fn listing_keeps_other_entries_when_an_expired_entry_cannot_be_removed() {
        let root = tempfile::tempdir().unwrap();
        let project = create_project(root.path(), "Paper").unwrap();
        let folder = root.path().join(&project.id);
        fs::write(folder.join("keep.tex"), "keep").unwrap();
        fs::write(folder.join("stuck.tex"), "stuck").unwrap();
        let keep =
            trash_project_entry(root.path(), &project, "keep.tex", ProjectEntryKind::File).unwrap();
        let stuck = trash_project_entry(root.path(), &project, "stuck.tex", ProjectEntryKind::File)
            .unwrap();
        let trash = folder.join(TRASH_DIR);
        backdate_record(&trash, &stuck.id);
        let blocked = crate::trash_cleanup::block_removal(&trash.join(&stuck.id));
        let (entries, expired) = list_deleted_entries_with_expiry(root.path(), &project).unwrap();
        assert_eq!(expired, 0);
        assert_eq!(entries, vec![keep.clone()]);
        assert!(trash.join(&stuck.id).exists());
        assert!(trash.join(format!("{}.json", stuck.id)).exists());
        drop(blocked);
        let (entries, expired) = list_deleted_entries_with_expiry(root.path(), &project).unwrap();
        assert_eq!(expired, 1);
        assert_eq!(entries, vec![keep]);
        assert!(!trash.join(&stuck.id).exists());
        assert!(!trash.join(format!("{}.json", stuck.id)).exists());
    }
}
