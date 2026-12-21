use super::{
    MANIFEST_LIMIT, Project, copy_and_hash, is_project_id, open_local_file, open_version,
    project_directory, read_local_file, valid_project_component, valid_version_path, version_file,
};
use crate::MAX_PROJECT_FILE_DEPTH;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs::{self, File, Metadata},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    thread,
    time::Duration,
};
use uuid::Uuid;
use zip::ZipArchive;

const STAGE_PREFIX: &str = ".refract-restore-";
const CLEANUP_PREFIX: &str = ".refract-cleanup-";
const OWNER_FILE: &str = ".refract-stage-owner";
pub(super) const JOURNAL_FILE: &str = ".refract-restore-journal.json";
const COMMENTS_ORIGINAL_PREFIX: &str = ".refract-restore-comments-original-";
const COMMENTS_STAGED_PREFIX: &str = ".refract-restore-comments-staged-";
const COMMENTS_SUFFIX: &str = ".json";

#[derive(Deserialize)]
struct CleanupRecord {
    stages: Vec<serde_json::Value>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct RestoreStage {
    id: String,
    owner: String,
    target_id: String,
    before_id: String,
    files: Vec<String>,
    blockers: Vec<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct RestoreRecord {
    recovery_id: String,
    stages: Option<Vec<serde_json::Value>>,
    /// Journaled comment copies beside the journal, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    comments: Option<JournaledComments>,
    /// Set only for a single-file restore, whose recovery settles that file
    /// rather than rolling the whole project back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    single_file: Option<SingleFileRestore>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    rollback_comment_paths: BTreeSet<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct JournaledComments {
    original: String,
    staged: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct SingleFileRestore {
    file: String,
    target_id: String,
}

pub(super) struct RestoreJournal {
    path: PathBuf,
    record: RestoreRecord,
    finished: bool,
}

impl RestoreJournal {
    /// Publish the journal in a single atomic write, already carrying the
    /// single-file scope and journaled comment copies when present. Callers
    /// finish all fallible preparation (including writing the copies via
    /// `write_comment_copies`) first, so no crash window ever exposes a
    /// whole-project journal for a single-file restore or an armed rollback
    /// for a restore that never started.
    pub(super) fn create_with(
        folder: &Path,
        recovery_id: String,
        single_file: Option<(String, String)>,
        comments: Option<JournaledComments>,
    ) -> io::Result<Self> {
        let journal = Self {
            path: folder.join(JOURNAL_FILE),
            record: RestoreRecord {
                recovery_id,
                stages: Some(Vec::new()),
                comments,
                single_file: single_file
                    .map(|(file, target_id)| SingleFileRestore { file, target_id }),
                rollback_comment_paths: BTreeSet::new(),
            },
            finished: false,
        };
        journal.write(folder, true)?;
        Ok(journal)
    }

    /// Write the pre-restore and remapped comment copies beside where the
    /// journal will live, under unique names this journal will own. Copies
    /// are written before the journal references them; an interruption in
    /// between leaves ignored dotfiles that no journal points at.
    pub(super) fn write_comment_copies(
        folder: &Path,
        original: &[u8],
        staged: &[u8],
    ) -> io::Result<JournaledComments> {
        let original_name = format!(
            "{COMMENTS_ORIGINAL_PREFIX}{}{COMMENTS_SUFFIX}",
            Uuid::new_v4()
        );
        let staged_name = format!(
            "{COMMENTS_STAGED_PREFIX}{}{COMMENTS_SUFFIX}",
            Uuid::new_v4()
        );
        write_sidecar(folder, &original_name, original)?;
        write_sidecar(folder, &staged_name, staged)?;
        Ok(JournaledComments {
            original: original_name,
            staged: staged_name,
        })
    }

    pub(super) fn read(folder: &Path) -> io::Result<Option<Self>> {
        let path = folder.join(JOURNAL_FILE);
        match checked_info(&path) {
            Ok(info) if info.is_file() => {}
            Ok(_) => return Err(invalid_stage()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        }
        let record: RestoreRecord =
            serde_json::from_slice(&read_local_file(folder, &path, MANIFEST_LIMIT)?)?;
        if !is_project_id(&record.recovery_id)
            || record.single_file.as_ref().is_some_and(|single| {
                !valid_version_path(&single.file) || !is_project_id(&single.target_id)
            })
            || record
                .rollback_comment_paths
                .iter()
                .any(|file| !valid_version_path(file))
            || record.comments.as_ref().is_some_and(|comments| {
                !valid_sidecar_name(&comments.original, COMMENTS_ORIGINAL_PREFIX)
                    || !valid_sidecar_name(&comments.staged, COMMENTS_STAGED_PREFIX)
            })
        {
            return Err(invalid_stage());
        }
        Ok(Some(Self {
            path,
            record,
            finished: false,
        }))
    }

    pub(super) fn recovery_id(&self) -> &str {
        &self.record.recovery_id
    }

    /// Every version this journal still needs: the recovery version, a
    /// single-file restore's target, and each recorded stage's target and
    /// pre-restore versions. Retention pruning must never remove these.
    pub(super) fn referenced_version_ids(&self) -> io::Result<BTreeSet<String>> {
        let mut ids = BTreeSet::from([self.record.recovery_id.clone()]);
        if let Some(single) = &self.record.single_file {
            ids.insert(single.target_id.clone());
        }
        for stage in self.record.stages.iter().flatten() {
            let stage: RestoreStage =
                serde_json::from_value(stage.clone()).map_err(|_| invalid_stage())?;
            if !is_project_id(&stage.target_id) || !is_project_id(&stage.before_id) {
                return Err(invalid_stage());
            }
            ids.insert(stage.target_id);
            ids.insert(stage.before_id);
        }
        Ok(ids)
    }

    pub(super) fn comments_pending(&self) -> bool {
        self.record.comments.is_some()
    }

    pub(super) fn single_file(&self) -> Option<(String, String)> {
        self.record
            .single_file
            .as_ref()
            .map(|single| (single.file.clone(), single.target_id.clone()))
    }

    pub(super) fn read_comments(&self, folder: &Path) -> io::Result<Option<(Vec<u8>, Vec<u8>)>> {
        let Some(comments) = &self.record.comments else {
            return Ok(None);
        };
        Ok(Some((
            read_local_file(folder, &folder.join(&comments.original), MANIFEST_LIMIT)?,
            read_local_file(folder, &folder.join(&comments.staged), MANIFEST_LIMIT)?,
        )))
    }

    pub(super) fn record_rollback_comment_paths(
        &mut self,
        folder: &Path,
        affected: BTreeSet<String>,
    ) -> io::Result<&BTreeSet<String>> {
        let old_len = self.record.rollback_comment_paths.len();
        self.record.rollback_comment_paths.extend(affected);
        if self.record.rollback_comment_paths.len() != old_len {
            self.write(folder, false)?;
        }
        Ok(&self.record.rollback_comment_paths)
    }

    pub(super) fn stage(
        &mut self,
        folder: &Path,
        target_id: String,
        before_id: String,
        files: Vec<String>,
        blockers: Vec<String>,
    ) -> io::Result<PathBuf> {
        let stage = RestoreStage {
            id: Uuid::new_v4().to_string(),
            owner: Uuid::new_v4().to_string(),
            target_id,
            before_id,
            files,
            blockers,
        };
        self.record
            .stages
            .get_or_insert_with(Vec::new)
            .push(serde_json::to_value(&stage)?);
        self.write(folder, false)?;
        let path = folder.join(format!("{STAGE_PREFIX}{}", stage.id));
        fs::create_dir(&path)?;
        let mut marker = File::create_new(path.join(OWNER_FILE))?;
        marker.write_all(stage.owner.as_bytes())?;
        marker.sync_all()?;
        Ok(path)
    }

    pub(super) fn finish(&mut self, folder: &Path) -> io::Result<usize> {
        if self.finished {
            return Ok(0);
        }
        let pending = clean_stages(folder, self.record.stages.take().unwrap_or_default());
        // Retire the journal before deleting its comment copies: the copies
        // are only needed while the journal references them, and finish is
        // only called once the comment step has settled. A crash in between
        // leaves uniquely named copies this journal owned, which the project
        // tree ignores as dotfiles.
        if pending == 0 {
            fs::remove_file(&self.path)?;
        } else {
            fs::rename(
                &self.path,
                folder.join(format!("{CLEANUP_PREFIX}{}.json", Uuid::new_v4())),
            )?;
        }
        self.finished = true;
        if let Some(comments) = &self.record.comments {
            let _ = fs::remove_file(folder.join(&comments.original));
            let _ = fs::remove_file(folder.join(&comments.staged));
        }
        Ok(pending)
    }

    fn write(&self, folder: &Path, create: bool) -> io::Result<()> {
        let bytes = serde_json::to_vec(&self.record)?;
        if bytes.len() > MANIFEST_LIMIT {
            return Err(invalid_stage());
        }
        let mut stage = tempfile::Builder::new()
            .prefix(".refract-journal-")
            .tempfile_in(folder)?;
        stage.write_all(&bytes)?;
        stage.as_file().sync_all()?;
        let saved = if create {
            stage.persist_noclobber(&self.path)
        } else {
            stage.persist(&self.path)
        };
        saved.map(|_| ()).map_err(|error| error.error)
    }
}

pub fn retry_retained_restore_stages(projects_dir: &Path, project: &Project) -> io::Result<usize> {
    let _write = super::lock_version_writes()?;
    let folder = project_directory(projects_dir, project)?;
    for entry in fs::read_dir(&folder)? {
        let entry = entry?;
        if record_id(
            &entry.file_name().to_string_lossy(),
            CLEANUP_PREFIX,
            ".json",
        )
        .is_some()
        {
            // A damaged cleanup record must not prevent access to the project.
            let _ = retry_cleanup_record(&folder, &entry.path());
        }
    }
    let mut retained = 0;
    for entry in fs::read_dir(&folder)? {
        if record_id(&entry?.file_name().to_string_lossy(), STAGE_PREFIX, "").is_some() {
            retained += 1;
        }
    }
    Ok(retained)
}

/// Version IDs referenced by the active restore journal (when readable)
/// and by every retained cleanup record, for retention pruning (RF-043).
/// Any unreadable or unverifiable journal/cleanup record is an error so
/// the caller preserves everything instead of guessing.
pub(super) fn restore_referenced_version_ids(folder: &Path) -> io::Result<BTreeSet<String>> {
    let mut ids = RestoreJournal::read(folder)?
        .map(|journal| journal.referenced_version_ids())
        .transpose()?
        .unwrap_or_default();
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let path = entry.path();
        if record_id(
            &entry.file_name().to_string_lossy(),
            CLEANUP_PREFIX,
            ".json",
        )
        .is_none()
        {
            continue;
        }
        let info = checked_info(&path)?;
        if !info.is_file() {
            return Err(invalid_stage());
        }
        let record: CleanupRecord =
            serde_json::from_slice(&read_local_file(folder, &path, MANIFEST_LIMIT)?)?;
        for stage in record.stages {
            let stage: RestoreStage = serde_json::from_value(stage).map_err(|_| invalid_stage())?;
            if !is_project_id(&stage.target_id) || !is_project_id(&stage.before_id) {
                return Err(invalid_stage());
            }
            ids.insert(stage.target_id);
            ids.insert(stage.before_id);
        }
    }
    Ok(ids)
}

fn valid_sidecar_name(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix)
        .and_then(|rest| rest.strip_suffix(COMMENTS_SUFFIX))
        .is_some_and(is_project_id)
}

fn write_sidecar(folder: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    let mut stage = tempfile::Builder::new()
        .prefix(".refract-restore-comments-")
        .tempfile_in(folder)?;
    stage.write_all(bytes)?;
    stage.as_file().sync_all()?;
    stage
        .persist(folder.join(name))
        .map(|_| ())
        .map_err(|error| error.error)
}

fn record_id<'a>(name: &'a str, prefix: &str, suffix: &str) -> Option<&'a str> {
    name.strip_prefix(prefix)?
        .strip_suffix(suffix)
        .filter(|id| is_project_id(id))
}

fn retry_cleanup_record(folder: &Path, path: &Path) -> io::Result<()> {
    let original = checked_info(path)?;
    if !original.is_file() {
        return Err(invalid_stage());
    }
    let bytes = read_local_file(folder, path, MANIFEST_LIMIT)?;
    let record: CleanupRecord = serde_json::from_slice(&bytes)?;
    if clean_stages(folder, record.stages) != 0
        || !same_entry(&checked_info(path)?, &original)
        || read_local_file(folder, path, MANIFEST_LIMIT)? != bytes
    {
        return Err(invalid_stage());
    }
    fs::remove_file(path)
}

fn clean_stages(folder: &Path, stages: Vec<serde_json::Value>) -> usize {
    stages
        .into_iter()
        .map(|stage| {
            serde_json::from_value::<RestoreStage>(stage)
                .map_or(true, |stage| retry_stage(folder, &stage).is_err())
        })
        .filter(|pending| *pending)
        .count()
}

fn retry_stage(folder: &Path, record: &RestoreStage) -> io::Result<()> {
    for delay in [50, 100] {
        match clean_stage(folder, record) {
            Ok(()) => return Ok(()),
            Err(error)
                if error.kind() == io::ErrorKind::PermissionDenied
                    || cfg!(windows) && matches!(error.raw_os_error(), Some(32 | 33)) =>
            {
                thread::sleep(Duration::from_millis(delay));
            }
            Err(error) => return Err(error),
        }
    }
    clean_stage(folder, record)
}

fn clean_stage(folder: &Path, record: &RestoreStage) -> io::Result<()> {
    if ![
        &record.id,
        &record.owner,
        &record.target_id,
        &record.before_id,
    ]
    .into_iter()
    .all(|id| is_project_id(id))
    {
        return Err(invalid_stage());
    }
    let stage = folder.join(format!("{STAGE_PREFIX}{}", record.id));
    let info = match checked_info(&stage) {
        Ok(info) if info.is_dir() => info,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Ok(_) => return Err(invalid_stage()),
        Err(error) => return Err(error),
    };
    let marker = stage.join(OWNER_FILE);
    let marker_info = checked_info(&marker)?;
    if !marker_info.is_file() || read_local_file(folder, &marker, 36)? != record.owner.as_bytes() {
        return Err(invalid_stage());
    }
    let (target, mut target_archive) = open_version(folder, &record.target_id)?;
    let (before, mut before_archive) = open_version(folder, &record.before_id)?;
    let Some(before_dirs) = before.directories.as_deref() else {
        return Err(invalid_stage());
    };
    if !record.files.iter().all(|file| target.files.contains(file))
        || !record.blockers.iter().all(|name| valid_version_path(name))
    {
        return Err(invalid_stage());
    }

    let mut removals = Vec::new();
    for entry in fs::read_dir(&stage)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_str().ok_or_else(invalid_stage)?;
        if name == OWNER_FILE {
            continue;
        }
        if let Some(index) = name.strip_prefix("blocked-").and_then(stage_index) {
            let original = index
                .checked_sub(record.files.len())
                .and_then(|index| record.blockers.get(index))
                .ok_or_else(invalid_stage)?;
            inspect_entry(
                folder,
                entry.path(),
                original,
                &before.files,
                before_dirs,
                &mut before_archive,
                &mut removals,
            )?;
        } else {
            let original = stage_index(name)
                .and_then(|index| record.files.get(index))
                .ok_or_else(invalid_stage)?;
            inspect_entry(
                folder,
                entry.path(),
                original,
                &target.files,
                &[],
                &mut target_archive,
                &mut removals,
            )?;
        }
    }
    removals.push((marker, marker_info));
    removals.push((stage, info));
    // Verify the entire stage before removing any entry, then remove directories bottom up.
    for (path, original) in &removals {
        if !same_entry(&checked_info(path)?, original) {
            return Err(invalid_stage());
        }
    }
    for (path, original) in removals {
        if original.is_dir() {
            fs::remove_dir(path)?;
        } else {
            fs::remove_file(path)?;
        }
    }
    Ok(())
}

fn stage_index(name: &str) -> Option<usize> {
    let index: usize = name.parse().ok()?;
    (index.to_string() == name).then_some(index)
}

fn inspect_entry(
    folder: &Path,
    path: PathBuf,
    name: &str,
    files: &[String],
    directories: &[String],
    archive: &mut ZipArchive<File>,
    removals: &mut Vec<(PathBuf, Metadata)>,
) -> io::Result<()> {
    let mut pending = vec![(path, name.to_owned(), name.split('/').count(), None)];
    while let Some((path, name, depth, visited_info)) = pending.pop() {
        if let Some(info) = visited_info {
            removals.push((path, info));
            continue;
        }
        if depth > MAX_PROJECT_FILE_DEPTH {
            return Err(invalid_stage());
        }
        let info = checked_info(&path)?;
        if info.is_file() && files.iter().any(|file| file == &name) {
            let entry = version_file(archive, &name)?;
            let size = entry.size();
            if size != info.len() {
                return Err(invalid_stage());
            }
            let expected = copy_and_hash(entry.take(size.saturating_add(1)), &mut io::sink())?;
            let actual = copy_and_hash(
                open_local_file(folder, &path)?.take(size.saturating_add(1)),
                &mut io::sink(),
            )?;
            if expected != actual || actual.0 != size {
                return Err(invalid_stage());
            }
            removals.push((path, info));
        } else if info.is_dir() && directories.iter().any(|directory| directory == &name) {
            let mut children = Vec::new();
            for entry in fs::read_dir(&path)? {
                let entry = entry?;
                let child = entry.file_name();
                let child = child
                    .to_str()
                    .filter(|name| valid_project_component(name))
                    .ok_or_else(invalid_stage)?;
                if depth == MAX_PROJECT_FILE_DEPTH {
                    return Err(invalid_stage());
                }
                children.push((entry.path(), format!("{name}/{child}"), depth + 1, None));
            }
            pending.push((path, name, depth, Some(info)));
            pending.extend(children);
        } else {
            return Err(invalid_stage());
        }
    }
    Ok(())
}

pub(super) fn checked_info(path: &Path) -> io::Result<Metadata> {
    let info = path.symlink_metadata()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(invalid_stage());
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if info.is_file() && info.nlink() > 1 {
            return Err(invalid_stage());
        }
    }
    if info.is_symlink() || path.canonicalize()? != path {
        return Err(invalid_stage());
    }
    Ok(info)
}

pub(super) fn same_entry(left: &Metadata, right: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if left.dev() != right.dev() || left.ino() != right.ino() || left.nlink() != right.nlink() {
            return false;
        }
    }
    left.file_type() == right.file_type()
        && left.len() == right.len()
        && left.created().ok() == right.created().ok()
        && left.modified().ok() == right.modified().ok()
}

fn invalid_stage() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Restore stage could not be verified",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{list_projects, versions::snapshot_project};
    use serde_json::json;

    const PROJECT_ID: &str = "b3b9ffb5-13c0-4d22-b427-54520347684a";
    const STAGE_ID: &str = "11111111-1111-1111-1111-111111111111";
    const OWNER: &str = "22222222-2222-2222-2222-222222222222";
    const CLEANUP_ID: &str = "33333333-3333-3333-3333-333333333333";
    const UNOWNED_ID: &str = "44444444-4444-4444-4444-444444444444";

    struct Fixture {
        root: tempfile::TempDir,
        project: Project,
        folder: PathBuf,
        stage: PathBuf,
        record: PathBuf,
    }

    fn retained_stage() -> Fixture {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join(PROJECT_ID);
        fs::create_dir_all(folder.join("chapter")).unwrap();
        fs::write(
            folder.join(".refract.json"),
            json!({"id": PROJECT_ID, "name": "Paper"}).to_string(),
        )
        .unwrap();
        fs::write(folder.join("chapter/text.tex"), "Chapter").unwrap();
        let project = list_projects(root.path()).unwrap().pop().unwrap();
        let before = snapshot_project(root.path(), &project).unwrap();
        let stage = folder.join(format!("{STAGE_PREFIX}{STAGE_ID}"));
        fs::create_dir(&stage).unwrap();
        fs::write(stage.join(OWNER_FILE), OWNER).unwrap();
        fs::rename(folder.join("chapter"), stage.join("blocked-1")).unwrap();
        fs::write(folder.join("chapter"), "Replacement").unwrap();
        let target = snapshot_project(root.path(), &project).unwrap();
        fs::write(stage.join("0"), "Replacement").unwrap();
        let record = folder.join(format!("{CLEANUP_PREFIX}{CLEANUP_ID}.json"));
        fs::write(
            &record,
            json!({"recoveryId": before.id, "stages": [{
                "id": STAGE_ID, "owner": OWNER, "targetId": target.id, "beforeId": before.id,
                "files": ["chapter"], "blockers": ["chapter"]
            }]})
            .to_string(),
        )
        .unwrap();
        Fixture {
            root,
            project,
            folder,
            stage,
            record,
        }
    }

    #[test]
    fn removes_a_verified_legacy_cleanup_stage_and_its_record() {
        let fixture = retained_stage();
        assert_eq!(
            retry_retained_restore_stages(fixture.root.path(), &fixture.project).unwrap(),
            0
        );
        assert!(!fixture.stage.exists());
        assert!(!fixture.record.exists());
        assert_eq!(
            fs::read_to_string(fixture.folder.join("chapter")).unwrap(),
            "Replacement"
        );
    }

    #[test]
    fn preserves_an_entire_stage_if_any_entry_cannot_be_verified() {
        for changed_path in [
            "blocked-1/text.tex",
            "blocked-1/.hidden",
            "unexpected",
            OWNER_FILE,
        ] {
            let fixture = retained_stage();
            let changed = fixture.stage.join(changed_path);
            fs::write(&changed, "Do not discard").unwrap();
            assert_eq!(
                retry_retained_restore_stages(fixture.root.path(), &fixture.project).unwrap(),
                1
            );
            assert_eq!(fs::read_to_string(changed).unwrap(), "Do not discard");
            assert_eq!(
                fs::read_to_string(fixture.stage.join("0")).unwrap(),
                "Replacement"
            );
            assert!(fixture.record.exists());
        }
    }

    #[test]
    fn leaves_unrecorded_stages_and_an_active_restore_alone() {
        let fixture = retained_stage();
        let unowned = fixture.folder.join(format!("{STAGE_PREFIX}{UNOWNED_ID}"));
        fs::create_dir(&unowned).unwrap();
        fs::write(unowned.join("content"), "Unrecorded").unwrap();
        let active = fixture.folder.join(".refract-restore-journal.json");
        fs::rename(&fixture.record, &active).unwrap();
        assert_eq!(
            retry_retained_restore_stages(fixture.root.path(), &fixture.project).unwrap(),
            2
        );
        assert!(active.exists());
        assert!(fixture.stage.join("0").exists());
        assert_eq!(
            fs::read_to_string(unowned.join("content")).unwrap(),
            "Unrecorded"
        );
    }
}
