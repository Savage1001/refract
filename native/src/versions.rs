use crate::project_entries::CreatedFolders;
use crate::{
    Project, ProjectEntry, comments, is_project_id, open_local_file, project_directory,
    read_local_file, read_project_entries, source_path, stage_file, valid_project_component,
};
use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;
use zip::{CompressionMethod, ZipArchive, ZipWriter, write::SimpleFileOptions};

mod project_restore;
mod restore_stage;
use project_restore::orphan_live_comment_files;
pub use project_restore::{
    ProjectRestore, StartupRecovery, recover_project_restore, recover_startup_projects,
    restore_project_version,
};
pub use restore_stage::retry_retained_restore_stages;
use restore_stage::{
    JOURNAL_FILE, RestoreJournal, checked_info, restore_referenced_version_ids, same_entry,
};

const MANIFEST_LIMIT: usize = 4 * 1024 * 1024;
const COMPARISON_LIMIT: u64 = 100_000;
const LINE_ALIGNMENT_LIMIT: usize = 1_000_000;

/// What one retention pass removed, so callers can surface it in the UI
/// instead of pruning silently (RF-043).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RetentionOutcome {
    pub pruned_versions: usize,
    pub removed_orphan_archives: usize,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Version {
    pub id: String,
    pub created: String,
    #[serde(default)]
    pub sequence: u64,
    #[serde(default)]
    pub digest: String,
    pub files: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub directories: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root_file: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeKind {
    Added,
    Deleted,
    Changed,
    FolderAdded,
    FolderDeleted,
    RootDocument,
}

impl ChangeKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Added => "added",
            Self::Deleted => "deleted",
            Self::Changed | Self::RootDocument => "changed",
            Self::FolderAdded => "folder added",
            Self::FolderDeleted => "folder deleted",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Difference {
    pub name: String,
    pub kind: ChangeKind,
}

pub struct DifferenceLines {
    pub previous: Option<ComparisonSide>,
    pub current: Option<ComparisonSide>,
    pub skipped_alignment: bool,
}

pub struct ComparisonSide {
    pub lines: Vec<ComparisonLine>,
    pub changed_indices: Vec<usize>,
}

pub struct ComparisonLine {
    pub text: String,
    pub changed: bool,
}

#[derive(Default, PartialEq, Eq)]
struct VersionTree {
    files: Vec<String>,
    directories: Vec<String>,
}

impl VersionTree {
    fn from_project(folder: &Path) -> io::Result<Self> {
        fn visit(nodes: Vec<ProjectEntry>, tree: &mut VersionTree) {
            for node in nodes {
                if let Some(children) = node.children {
                    tree.directories.push(node.path.to_string());
                    visit(children, tree);
                } else {
                    tree.files.push(node.path.to_string());
                }
            }
        }

        let mut tree = Self::default();
        visit(
            read_project_entries(folder, &crate::ProjectFilePath::ROOT)?,
            &mut tree,
        );
        // JavaScript's default sort compares string code units.
        tree.files
            .sort_by(|left, right| left.encode_utf16().cmp(right.encode_utf16()));
        tree.directories
            .sort_by(|left, right| left.encode_utf16().cmp(right.encode_utf16()));
        Ok(tree)
    }
}

fn version_folder(folder: &Path, create: bool) -> io::Result<PathBuf> {
    let target = folder.join(".refract-versions");
    if create
        && let Err(error) = fs::create_dir(&target)
        && error.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(error);
    }
    if !target.symlink_metadata()?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid version history folder",
        ));
    }
    Ok(target)
}

pub fn list_versions(projects_dir: &Path, project: &Project) -> io::Result<Vec<Version>> {
    list_project_versions(&project_directory(projects_dir, project)?)
}

pub fn restore_version_file(
    projects_dir: &Path,
    project: &Project,
    version_id: &str,
    file: &str,
) -> io::Result<()> {
    let _write = lock_version_writes()?;
    let folder = project_directory(projects_dir, project)?;
    let (version, mut archive) = open_version(&folder, version_id)?;
    if !version.files.iter().any(|name| name == file) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "File not found in version",
        ));
    }
    let name = match crate::ProjectFilePath::new(file) {
        Ok(path) if !path.is_root() => path.to_string(),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid version file path",
            ));
        }
    };
    let target = folder.join(&name);
    let current = open_restore_target(&folder, &name)?;
    let before = current
        .as_ref()
        .map(|file| copy_and_hash(file, &mut io::sink()))
        .transpose()?;
    let mut staged = tempfile::Builder::new()
        .prefix(".refract-restore-file-")
        .tempfile_in(&folder)?;
    let entry = version_file(&mut archive, file)?;
    let size = entry.size();
    let after = copy_and_hash(entry.take(size.saturating_add(1)), &mut staged)?;
    if after.0 != size {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Version archive entry has an invalid size",
        ));
    }
    if before.as_ref() == Some(&after) {
        return snapshot_restore_backup(projects_dir, project).map(|_| ());
    }
    if let Some(current) = &current {
        let permissions = current.metadata()?.permissions();
        if permissions.readonly() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "The file is read-only.",
            ));
        }
        staged.as_file().set_permissions(permissions)?;
    }
    staged.as_file().sync_all()?;
    drop(current);

    let comment_path = folder.join(".refract-comments.json");
    let original_comments = comments::read_comments_file(&folder)?;
    let mut staged_comments = None;
    let mut staged_comment_bytes = None;
    if let Some(metadata) = &original_comments
        && comments::has_attached_anchors(metadata, &name)?
    {
        let old_text = open_restore_target(&folder, &name)?
            .map(read_anchor_text)
            .transpose()?
            .flatten();
        let new_text = read_anchor_text(staged.reopen()?)?;
        if let Some(updated) =
            comments::plan_edit(metadata, &name, old_text.as_deref(), new_text.as_deref())?
        {
            staged_comment_bytes = Some(updated.clone());
            staged_comments = Some(stage_file(&comment_path, &updated)?);
        }
    }

    let recovery = snapshot_restore_backup(projects_dir, project)?;
    if let Some(expected) = &before {
        let (_, mut backup) = open_version(&folder, &recovery.id)?;
        let entry = version_file(&mut backup, &name)?;
        let fingerprint = copy_and_hash(entry.take(expected.0.saturating_add(1)), &mut io::sink())?;
        if &fingerprint != expected {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "The recovery version does not match the current file.",
            ));
        }
    }
    let mut created_folders = CreatedFolders::new(&folder)?;
    if let Some((parent, _)) = name.rsplit_once('/') {
        let parent = crate::ProjectFilePath::new(parent)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Invalid version file path"))?;
        created_folders.ensure(&parent)?;
    }
    let current = open_restore_target(&folder, &name)?
        .map(|file| copy_and_hash(file, &mut io::sink()))
        .transpose()?;
    if current != before || comments::read_comments_file(&folder)? != original_comments {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "The file or comments changed during restore.",
        ));
    }
    // Journal the comment step before the file persist so a crash between
    // the two persists is settled on the next open instead of silently
    // leaving the restored file with stale anchors.
    let mut journal = None;
    if let Some(bytes) = &staged_comment_bytes {
        // Copies first, then one atomic journal write already carrying the
        // single-file scope: a crash never exposes a whole-project journal
        // for this restore.
        let copies = RestoreJournal::write_comment_copies(
            &folder,
            original_comments
                .as_ref()
                .expect("staged comments imply original comments"),
            bytes,
        )?;
        journal = Some(RestoreJournal::create_with(
            &folder,
            recovery.id.clone(),
            Some((name.clone(), version_id.to_owned())),
            Some(copies),
        )?);
    }
    let result = match before {
        Some(_) => staged.persist(&target),
        None => staged.persist_noclobber(&target),
    };
    if let Err(error) = result.map_err(|error| error.error) {
        if let Some(mut journal) = journal {
            let _ = journal.finish(&folder);
        }
        return Err(error);
    }
    created_folders.keep();
    if let Some(staged_comments) = staged_comments {
        let update = comments::read_comments_file(&folder).and_then(|current| {
            if current != original_comments {
                return Err(io::Error::other("Comments changed during restore."));
            }
            staged_comments
                .persist(comment_path)
                .map(|_| ())
                .map_err(|error| error.error)
        });
        if let Err(error) = update {
            let orphaned = orphan_live_comment_file(&folder, &name);
            let detail = match &orphaned {
                Ok(()) => ". Anchors for this file were marked unavailable.",
                Err(_) => ". The journaled recovery will be settled on next open.",
            };
            if orphaned.is_ok()
                && let Some(mut journal) = journal
            {
                journal.finish(&folder)?;
            }
            return Err(io::Error::other(format!(
                "The file was restored, but comment anchors could not be updated{detail} Recovery version: {}. {error}",
                recovery.id
            )));
        }
    }
    if let Err(error) = snapshot_restore_backup(projects_dir, project) {
        // Leave the journal in place: the next open finishes the comment
        // settlement and retakes the snapshot.
        return Err(io::Error::other(format!(
            "The file was restored, but the new version could not be saved. Recovery version: {}. {error}",
            recovery.id
        )));
    }
    if let Some(mut journal) = journal {
        journal.finish(&folder)?;
    }
    Ok(())
}

fn orphan_live_comment_file(folder: &Path, file: &str) -> io::Result<()> {
    orphan_live_comment_files(folder, &BTreeSet::from([file.to_owned()]))
}

fn open_restore_target(folder: &Path, name: &str) -> io::Result<Option<File>> {
    match source_path(folder, name) {
        Ok(target) => open_local_file(folder, &target).map(Some),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn read_anchor_text(mut file: File) -> io::Result<Option<String>> {
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    if bytes.contains(&0) {
        return Ok(None);
    }
    Ok(String::from_utf8(bytes).ok())
}

pub fn compare_project(
    projects_dir: &Path,
    project: &Project,
    version_id: &str,
) -> io::Result<Vec<Difference>> {
    let folder = project_directory(projects_dir, project)?;
    let (version, mut archive) = open_version(&folder, version_id)?;
    let current = VersionTree::from_project(&folder)?;
    let previous_files: HashSet<&str> = version.files.iter().map(String::as_str).collect();
    let current_files: HashSet<&str> = current.files.iter().map(String::as_str).collect();
    let mut names: Vec<&str> = previous_files.union(&current_files).copied().collect();
    names.sort_by(|left, right| left.encode_utf16().cmp(right.encode_utf16()));
    let mut changes = Vec::new();
    for name in names {
        let previous = previous_files
            .contains(name)
            .then(|| version_file(&mut archive, name))
            .transpose()?;
        let now = current_files
            .contains(name)
            .then(|| open_local_file(&folder, &source_path(&folder, name)?))
            .transpose()?;
        let kind = match (previous, now) {
            (Some(previous), Some(now)) => {
                let size = previous.size();
                if size == now.metadata()?.len() {
                    let before =
                        copy_and_hash(previous.take(size.saturating_add(1)), &mut io::sink())?;
                    if before.0 != size {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "Version archive entry has an invalid size",
                        ));
                    }
                    if before == copy_and_hash(now, &mut io::sink())? {
                        continue;
                    }
                }
                ChangeKind::Changed
            }
            (Some(_), None) => ChangeKind::Deleted,
            (None, Some(_)) => ChangeKind::Added,
            (None, None) => continue,
        };
        changes.push(Difference {
            name: name.into(),
            kind,
        });
    }
    if let Some(previous_dirs) = &version.directories {
        let previous: HashSet<&str> = previous_dirs.iter().map(String::as_str).collect();
        let now: HashSet<&str> = current.directories.iter().map(String::as_str).collect();
        let mut folders: Vec<&str> = previous.symmetric_difference(&now).copied().collect();
        folders.sort_by(|left, right| left.encode_utf16().cmp(right.encode_utf16()));
        changes.extend(folders.into_iter().map(|name| Difference {
            name: format!("{name}/"),
            kind: if now.contains(name) {
                ChangeKind::FolderAdded
            } else {
                ChangeKind::FolderDeleted
            },
        }));
    }
    if version
        .root_file
        .as_deref()
        .is_some_and(|name| !name.is_empty() && name != project.root_file())
    {
        changes.push(Difference {
            name: "Root document".into(),
            kind: ChangeKind::RootDocument,
        });
    }
    Ok(changes)
}

pub fn compare_lines(
    projects_dir: &Path,
    project: &Project,
    version_id: &str,
    difference: &Difference,
) -> io::Result<DifferenceLines> {
    let folder = project_directory(projects_dir, project)?;
    let (version, mut archive) = open_version(&folder, version_id)?;
    let (previous, now) = match difference.kind {
        ChangeKind::FolderAdded => (None, Some("Folder exists".into())),
        ChangeKind::FolderDeleted => (Some("Folder exists".into()), None),
        ChangeKind::RootDocument => (version.root_file, Some(project.root_file().into())),
        kind => {
            let previous = if kind != ChangeKind::Added && version.files.contains(&difference.name)
            {
                let entry = version_file(&mut archive, &difference.name)?;
                let size = entry.size();
                read_comparison_text(entry, size)?
            } else {
                None
            };
            let now = if kind == ChangeKind::Deleted {
                None
            } else {
                let source = open_local_file(&folder, &source_path(&folder, &difference.name)?)?;
                let size = source.metadata()?.len();
                read_comparison_text(source, size)?
            };
            (previous, now)
        }
    };
    Ok(align_lines(previous.as_deref(), now.as_deref()))
}

fn open_version(folder: &Path, version_id: &str) -> io::Result<(Version, ZipArchive<File>)> {
    if !is_project_id(version_id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid version ID",
        ));
    }
    let versions_dir = version_folder(folder, false)?;
    let version = read_manifest(&versions_dir, version_id)?;
    let mut seen = HashSet::new();
    for name in &version.files {
        if !valid_version_path(name) || !seen.insert(name.to_lowercase()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid or duplicate file in version",
            ));
        }
    }
    if !version
        .directories
        .iter()
        .flatten()
        .chain(version.root_file.iter().filter(|name| !name.is_empty()))
        .all(|name| valid_version_path(name))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid folder or root document in version",
        ));
    }
    let mut archive = open_version_archive(&versions_dir, version_id)?;
    verify_version_archive(&version, &mut archive)?;
    Ok((version, archive))
}

fn open_version_archive(versions_dir: &Path, version_id: &str) -> io::Result<ZipArchive<File>> {
    let path = versions_dir.join(format!("{version_id}.zip"));
    if !path.symlink_metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid version archive",
        ));
    }
    ZipArchive::new(open_local_file(versions_dir, &path)?)
        .map_err(|error| integrity_error(version_id, format!("invalid archive: {error}")))
}

fn integrity_error(version_id: &str, detail: String) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("Version {version_id} failed integrity verification: {detail}"),
    )
}

/// Verify a version archive against its manifest before any caller can read
/// or restore from it.
///
/// The ZIP file-entry set must equal the manifest file set exactly: no
/// extra, missing, or duplicate entries. Central-directory duplicate names
/// are rejected up front, since `ZipArchive` collapses them before
/// iteration and name lookup would silently retain only one copy. The v2
/// digest is then recomputed from the archive contents in manifest order,
/// reusing the construction in `snapshot_project`, and compared with the
/// manifest digest. Manifests written by the Electron 0.1.x/0.2.x releases
/// carry the predecessor v1 digest (same layout JSON without the
/// `refract-snapshot-v2:` prefix, per-file `len:name:size:` framing over
/// the raw contents) instead, so that digest is accepted as a fallback;
/// a tampered archive matches neither.
///
/// The earliest Electron writer omitted layout metadata and hashed the same
/// file frames without a layout prefix. A manifest with no digest can only
/// be checked against the ZIP entry set.
fn verify_version_archive(version: &Version, archive: &mut ZipArchive<File>) -> io::Result<()> {
    if archive.has_duplicate_names() {
        return Err(integrity_error(
            &version.id,
            "duplicate entry in central directory".into(),
        ));
    }
    let manifest: HashSet<&str> = version.files.iter().map(String::as_str).collect();
    let mut seen: HashSet<String> = HashSet::new();
    for index in 0..archive.len() {
        // `by_index_data` reads central-directory metadata only, so an
        // entry that cannot be opened (e.g. an encrypted directory entry,
        // which is exempt below) does not fail this pass.
        let entry = archive
            .by_index_data(index)
            .map_err(|error| integrity_error(&version.id, format!("invalid entry: {error}")))?;
        if !entry.is_file() {
            continue;
        }
        let name = entry
            .name()
            .map_err(|error| integrity_error(&version.id, format!("invalid entry name: {error}")))?
            .into_owned();
        drop(entry);
        if !seen.insert(name.clone()) {
            return Err(integrity_error(
                &version.id,
                format!("duplicate entry {name}"),
            ));
        }
        if !manifest.contains(name.as_str()) {
            return Err(integrity_error(
                &version.id,
                format!("unexpected entry {name}"),
            ));
        }
    }
    for name in &version.files {
        if !seen.contains(name) {
            return Err(integrity_error(
                &version.id,
                format!("missing entry {name}"),
            ));
        }
    }

    if version.digest.is_empty() {
        return Ok(());
    }
    let mut legacy = Sha256::new();
    match (&version.directories, &version.root_file) {
        (Some(directories), Some(root_file)) => {
            let layout = serde_json::to_vec(
                &serde_json::json!({ "directories": directories, "rootFile": root_file }),
            )
            .map_err(|error| integrity_error(&version.id, format!("invalid layout: {error}")))?;
            if matches_v2_digest(version, archive, &layout)? {
                return Ok(());
            }
            legacy.update(layout);
        }
        (None, None) => {}
        _ => {
            return Err(integrity_error(
                &version.id,
                "incomplete snapshot layout".into(),
            ));
        }
    }
    for name in &version.files {
        let mut entry = version_file(archive, name).map_err(|error| {
            integrity_error(&version.id, format!("cannot read entry {name}: {error}"))
        })?;
        let size = entry.size();
        legacy.update(format!(
            "{}:{}:{}:",
            name.encode_utf16().count(),
            name,
            size
        ));
        let mut remaining = size;
        let mut chunk = [0u8; 64 * 1024];
        loop {
            let read = entry.read(&mut chunk).map_err(|error| {
                integrity_error(&version.id, format!("cannot read entry {name}: {error}"))
            })?;
            if read == 0 {
                break;
            }
            remaining = remaining.checked_sub(read as u64).ok_or_else(|| {
                integrity_error(&version.id, format!("entry {name} has an invalid size"))
            })?;
            legacy.update(&chunk[..read]);
        }
        if remaining != 0 {
            return Err(integrity_error(
                &version.id,
                format!("entry {name} has an invalid size"),
            ));
        }
    }
    if legacy
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>()
        != version.digest
    {
        return Err(integrity_error(&version.id, "digest mismatch".into()));
    }
    Ok(())
}

fn matches_v2_digest(
    version: &Version,
    archive: &mut ZipArchive<File>,
    layout: &[u8],
) -> io::Result<bool> {
    let mut digest = Sha256::new();
    digest.update(b"refract-snapshot-v2:");
    digest.update(layout);
    for name in &version.files {
        let entry = version_file(archive, name).map_err(|error| {
            integrity_error(&version.id, format!("cannot read entry {name}: {error}"))
        })?;
        let size = entry.size();
        let (actual_size, fingerprint) =
            copy_and_hash(entry.take(size.saturating_add(1)), &mut io::sink()).map_err(
                |error| integrity_error(&version.id, format!("cannot read entry {name}: {error}")),
            )?;
        if actual_size != size {
            return Err(integrity_error(
                &version.id,
                format!("entry {name} has an invalid size"),
            ));
        }
        digest.update(
            serde_json::to_vec(&(name, size, fingerprint))
                .map_err(|error| integrity_error(&version.id, format!("invalid entry: {error}")))?,
        );
    }
    Ok(digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>()
        == version.digest)
}

fn valid_version_path(name: &str) -> bool {
    name.split(['/', '\\']).all(valid_project_component)
}

fn version_file<'a>(
    archive: &'a mut ZipArchive<File>,
    name: &str,
) -> io::Result<zip::read::ZipFile<'a, File>> {
    let entry = archive.by_name(name).map_err(io::Error::other)?;
    if !entry.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Expected a file in the version archive",
        ));
    }
    Ok(entry)
}

fn read_comparison_text(reader: impl Read, size: u64) -> io::Result<Option<String>> {
    if size > COMPARISON_LIMIT {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    reader.take(COMPARISON_LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > COMPARISON_LIMIT || bytes.contains(&0) {
        return Ok(None);
    }
    Ok(String::from_utf8(bytes).ok().map(|mut text| {
        if text.starts_with('\u{feff}') {
            text.drain(..'\u{feff}'.len_utf8());
        }
        text
    }))
}

fn align_lines(previous: Option<&str>, now: Option<&str>) -> DifferenceLines {
    let left: Vec<&str> = previous.unwrap_or("").split('\n').collect();
    let right: Vec<&str> = now.unwrap_or("").split('\n').collect();
    let mut old_changed = vec![true; left.len()];
    let mut new_changed = vec![true; right.len()];
    let skipped_alignment = left.len().saturating_mul(right.len()) > LINE_ALIGNMENT_LIMIT;
    if !skipped_alignment {
        let width = right.len() + 1;
        let mut lengths = vec![0u32; (left.len() + 1) * width];
        for i in (0..left.len()).rev() {
            for j in (0..right.len()).rev() {
                lengths[i * width + j] = if left[i] == right[j] {
                    1 + lengths[(i + 1) * width + j + 1]
                } else {
                    lengths[(i + 1) * width + j].max(lengths[i * width + j + 1])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < left.len() && j < right.len() {
            if left[i] == right[j] {
                old_changed[i] = false;
                new_changed[j] = false;
                i += 1;
                j += 1;
            } else if lengths[(i + 1) * width + j] >= lengths[i * width + j + 1] {
                i += 1;
            } else {
                j += 1;
            }
        }
    }
    let side = |lines: Vec<&str>, changed: Vec<bool>| ComparisonSide {
        changed_indices: changed
            .iter()
            .enumerate()
            .filter_map(|(index, &changed)| changed.then_some(index))
            .collect(),
        lines: lines
            .into_iter()
            .zip(changed)
            .map(|(text, changed)| ComparisonLine {
                text: text.into(),
                changed,
            })
            .collect(),
    };
    DifferenceLines {
        previous: previous.map(|_| side(left, old_changed)),
        current: now.map(|_| side(right, new_changed)),
        skipped_alignment,
    }
}

fn list_project_versions(folder: &Path) -> io::Result<Vec<Version>> {
    let versions_dir = match version_folder(folder, false) {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut versions = Vec::new();
    for file in fs::read_dir(&versions_dir)? {
        let file = file?;
        let name = file.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|name| name.strip_suffix(".json"))
            .filter(|id| is_project_id(id))
        else {
            continue;
        };
        versions.push(read_manifest(&versions_dir, id)?);
    }
    versions.sort_by(|left, right| {
        right
            .sequence
            .cmp(&left.sequence)
            .then_with(|| right.created.cmp(&left.created))
            .then_with(|| left.id.cmp(&right.id))
    });
    Ok(versions)
}

/// Only the automatic starter snapshot is disposable along with an unused tab.
pub(crate) fn has_only_starter_history(folder: &Path, starter: &str) -> io::Result<bool> {
    let directory = version_folder(folder, false)?;
    let mut entries = fs::read_dir(&directory)?;
    if entries.next().transpose()?.is_none() {
        return Ok(true);
    }
    if entries.next().transpose()?.is_none() || entries.next().transpose()?.is_some() {
        return Ok(false);
    }

    let versions = list_project_versions(folder)?;
    let [version] = versions.as_slice() else {
        return Ok(false);
    };
    if version.sequence != 1
        || version.files != ["main.tex"]
        || version.directories.as_deref() != Some(&[])
        || version.root_file.as_deref() != Some("main.tex")
    {
        return Ok(false);
    }
    let mut archive = open_version_archive(&directory, &version.id)?;
    if archive.len() != 1 || archive.has_duplicate_names() {
        return Ok(false);
    }
    let entry = version_file(&mut archive, "main.tex")?;
    let size = starter.len() as u64;
    if entry.size() != size {
        return Ok(false);
    }
    let mut source = Vec::new();
    entry.take(size + 1).read_to_end(&mut source)?;
    Ok(source == starter.as_bytes())
}

fn read_manifest(folder: &Path, id: &str) -> io::Result<Version> {
    let path = folder.join(format!("{id}.json"));
    if !path.symlink_metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid version manifest",
        ));
    }
    let version: Version =
        serde_json::from_slice(&read_local_file(folder, &path, MANIFEST_LIMIT)?)?;
    if version.id != id {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Version ID does not match its manifest",
        ));
    }
    Ok(version)
}

// The desktop permits one instance per profile. Its background assistant
// snapshots can still overlap foreground restore operations.
static VERSION_WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn lock_version_writes() -> io::Result<std::sync::MutexGuard<'static, ()>> {
    VERSION_WRITE
        .lock()
        .map_err(|_| io::Error::other("Version history is unavailable"))
}

/// Options for one snapshot entry. Already-compressed files gain nothing
/// from DEFLATE, so store them; everything else deflates at the fastest
/// level local history needs. The defaults otherwise stay as before, so
/// archive metadata remains deterministic and older archives restore
/// unchanged.
fn snapshot_file_options(path: &str) -> SimpleFileOptions {
    const ALREADY_COMPRESSED: [&str; 12] = [
        "png", "jpg", "jpeg", "webp", "gif", "pdf", "zip", "gz", "bz2", "xz", "zst", "woff2",
    ];
    let extension = Path::new(path).extension().and_then(|ext| ext.to_str());
    if extension.is_some_and(|extension| {
        ALREADY_COMPRESSED
            .iter()
            .any(|compressed| extension.eq_ignore_ascii_case(compressed))
    }) {
        SimpleFileOptions::default().compression_method(CompressionMethod::Stored)
    } else {
        SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .compression_level(Some(1))
    }
}

pub fn snapshot_project(projects_dir: &Path, project: &Project) -> io::Result<Version> {
    snapshot_project_with_retention(projects_dir, project).map(|(version, _)| version)
}

/// Like [`snapshot_project`], but also reports what the RF-043 retention
/// pass removed so the caller can surface the counts.
pub fn snapshot_project_with_retention(
    projects_dir: &Path,
    project: &Project,
) -> io::Result<(Version, RetentionOutcome)> {
    let _write = lock_version_writes()?;
    snapshot_project_inner(projects_dir, project, false)
}

fn snapshot_restore_backup(projects_dir: &Path, project: &Project) -> io::Result<Version> {
    // Restore backups never prune: the version about to be restored may
    // itself be old, and retention runs on the next ordinary publish.
    snapshot_project_inner(projects_dir, project, true).map(|(version, _)| version)
}

const MAX_SNAPSHOT_HASH_MEMO_ENTRIES: usize = 1024;

/// How long after a stamp's latest time a hash must have been recorded
/// before a memo hit is trusted. Some filesystems report coarse
/// timestamps (Linux multigrain ticks, FAT's two-second resolution), so
/// a same-size edit made inside the same tick can reproduce the whole
/// stamp. An edit after a hash recorded at least this long after the
/// stamp cannot land in the stamp's tick, so only then does a stamp
/// match prove the bytes are unchanged. Fresher files simply rehash and
/// re-record on each snapshot until a recording is settled. This mirrors
/// the settled-stamp memo in `tex::build_cache`.
const STABLE_STAMP_AGE: Duration = Duration::from_secs(2);

/// Identity and timestamps of one regular file, captured from an open
/// handle. A stamp match against a settled recording proves the bytes
/// are unchanged (see [`STABLE_STAMP_AGE`]). On Windows the stamp carries
/// the file identity plus creation, last-write, and *change* times: the
/// change time is updated by the OS on any ordinary (write-API) content
/// or metadata change and cannot be restored with the write time, so a
/// same-size edit that preserves the last-write time still changes the
/// stamp. Known limitation, shared with `tex::build_cache`: a same-size
/// edit made through a memory mapping can leave every field unchanged
/// even after flush and close, and no unprivileged Windows API exposes
/// past mapped writes (only the USN journal, which needs elevation).
/// Snapshots are integrity checks against corruption and accidental
/// concurrent edits, not tamper evidence: a local writer able to forge
/// stamps could equally recompute a manifest digest.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SnapshotFileStamp {
    size: u64,
    #[cfg(unix)]
    identity: (u64, u64, u32),
    #[cfg(unix)]
    times: [(i64, i64); 2],
    #[cfg(windows)]
    identity: (u64, [u8; 16], u32),
    #[cfg(windows)]
    times: [i64; 3],
    #[cfg(not(any(unix, windows)))]
    modified: Option<SystemTime>,
    #[cfg(not(any(unix, windows)))]
    created: Option<SystemTime>,
}

impl SnapshotFileStamp {
    #[cfg(not(windows))]
    fn from_metadata(info: &fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                size: info.len(),
                identity: (info.dev(), info.ino(), info.mode()),
                times: [
                    (info.mtime(), info.mtime_nsec()),
                    (info.ctime(), info.ctime_nsec()),
                ],
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            Self {
                size: info.len(),
                modified: info.modified().ok(),
                created: info.created().ok(),
            }
        }
    }

    /// The newest timestamp in the stamp, for settling-age checks.
    fn latest(&self) -> SystemTime {
        #[cfg(unix)]
        {
            let (seconds, nanos) = self.times.iter().max().copied().unwrap_or((0, 0));
            if seconds <= 0 {
                UNIX_EPOCH
            } else {
                UNIX_EPOCH + Duration::new(seconds as u64, nanos.clamp(0, 999_999_999) as u32)
            }
        }
        #[cfg(windows)]
        {
            // FILETIME counts 100ns intervals since 1601-01-01.
            const FILETIME_EPOCH_OFFSET_SECONDS: i64 = 11_644_473_600;
            let filetime = self.times.iter().max().copied().unwrap_or(0);
            let seconds = filetime / 10_000_000 - FILETIME_EPOCH_OFFSET_SECONDS;
            if seconds <= 0 {
                UNIX_EPOCH
            } else {
                UNIX_EPOCH + Duration::new(seconds as u64, ((filetime % 10_000_000) * 100) as u32)
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            [self.modified, self.created]
                .into_iter()
                .flatten()
                .max()
                .unwrap_or(UNIX_EPOCH)
        }
    }
}

/// Stamp an already-open file, or `None` when the platform identity and
/// times are unavailable; callers then fall back to hashing. Mirrors
/// `tex::build_cache::file_stamp`: on Unix the metadata carries device,
/// inode, mode, and modification/change times; on Windows the handle
/// queries carry the volume/file identity and creation, last-write, and
/// change times that `MetadataExt` does not expose.
fn snapshot_file_stamp(file: &File) -> Option<SnapshotFileStamp> {
    #[cfg(not(windows))]
    {
        let info = file.metadata().ok()?;
        Some(SnapshotFileStamp::from_metadata(&info))
    }
    #[cfg(windows)]
    {
        use std::{mem::MaybeUninit, os::windows::io::AsRawHandle};
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_BASIC_INFO, FILE_ID_INFO, FileBasicInfo, FileIdInfo, GetFileInformationByHandleEx,
        };
        let mut basic = MaybeUninit::<FILE_BASIC_INFO>::uninit();
        let mut id = MaybeUninit::<FILE_ID_INFO>::uninit();
        let handle = file.as_raw_handle();
        // Windows initializes each buffer only when the corresponding call succeeds.
        let (basic, id) = unsafe {
            if GetFileInformationByHandleEx(
                handle,
                FileBasicInfo,
                basic.as_mut_ptr().cast(),
                size_of::<FILE_BASIC_INFO>() as u32,
            ) == 0
                || GetFileInformationByHandleEx(
                    handle,
                    FileIdInfo,
                    id.as_mut_ptr().cast(),
                    size_of::<FILE_ID_INFO>() as u32,
                ) == 0
            {
                return None;
            }
            (basic.assume_init(), id.assume_init())
        };
        Some(SnapshotFileStamp {
            size: file.metadata().ok()?.len(),
            identity: (
                id.VolumeSerialNumber,
                id.FileId.Identifier,
                basic.FileAttributes,
            ),
            times: [basic.CreationTime, basic.LastWriteTime, basic.ChangeTime],
        })
    }
}

struct SnapshotMemoEntry {
    fingerprint: (u64, [u8; 32]),
    recorded_at: SystemTime,
}

/// Bounded memo of snapshot SHA-256 fingerprints, one stamp and entry per
/// path. Recording a path again overwrites its previous stamp, so stale
/// stamps for edited files never accumulate against the bound.
///
/// Recomputing a snapshot digest used to re-read and re-hash every project
/// file on every snapshot, which is dominated by large binary figures. A
/// settled stamp match (see [`STABLE_STAMP_AGE`]) means the bytes are
/// unchanged, so the remembered fingerprint can be reused without
/// reading or hashing the file.
struct SnapshotHashMemo {
    entries: HashMap<PathBuf, (SnapshotFileStamp, SnapshotMemoEntry)>,
    /// Insertion order of the paths in `entries`, oldest first, so
    /// eviction drops the least recently inserted path. Hits and
    /// overwrites do not reorder, mirroring `tex::build_cache`: snapshots
    /// scan the same project files cyclically, so promotion would only
    /// tax the fast path it exists to serve.
    order: VecDeque<PathBuf>,
    capacity: usize,
}

impl SnapshotHashMemo {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            capacity,
        }
    }

    fn get(&self, path: &Path, stamp: &SnapshotFileStamp) -> Option<(u64, [u8; 32])> {
        let (recorded_stamp, entry) = self.entries.get(path)?;
        if recorded_stamp != stamp {
            return None;
        }
        let fingerprint_size = entry.fingerprint.0;
        if fingerprint_size != stamp.size {
            return None;
        }
        let settled = entry
            .recorded_at
            .duration_since(stamp.latest())
            .is_ok_and(|age| age >= STABLE_STAMP_AGE);
        settled.then_some(entry.fingerprint)
    }

    fn insert(
        &mut self,
        path: PathBuf,
        stamp: SnapshotFileStamp,
        fingerprint: (u64, [u8; 32]),
        recorded_at: SystemTime,
    ) {
        if !self.entries.contains_key(&path) {
            self.order.push_back(path.clone());
        }
        self.entries.insert(
            path,
            (
                stamp,
                SnapshotMemoEntry {
                    fingerprint,
                    recorded_at,
                },
            ),
        );
        while self.entries.len() > self.capacity {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }
}

static SNAPSHOT_HASH_MEMO: LazyLock<Mutex<SnapshotHashMemo>> = LazyLock::new(|| {
    Mutex::new(SnapshotHashMemo::with_capacity(
        MAX_SNAPSHOT_HASH_MEMO_ENTRIES,
    ))
});

fn snapshot_hash_memo_get(path: &Path, stamp: &SnapshotFileStamp) -> Option<(u64, [u8; 32])> {
    SNAPSHOT_HASH_MEMO.lock().ok()?.get(path, stamp)
}

fn snapshot_hash_memo_insert(
    path: PathBuf,
    stamp: SnapshotFileStamp,
    fingerprint: (u64, [u8; 32]),
    recorded_at: SystemTime,
) {
    if let Ok(mut memo) = SNAPSHOT_HASH_MEMO.lock() {
        memo.insert(path, stamp, fingerprint, recorded_at);
    }
}

/// Whether `path` may use the hash memo: a regular, non-linked file
/// whose canonical path is itself. Anything else falls back to opening
/// and hashing exactly as before.
fn snapshot_memo_eligible(path: &Path) -> bool {
    let Ok(info) = path.symlink_metadata() else {
        return false;
    };
    if !info.is_file() || info.file_type().is_symlink() {
        return false;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return false;
        }
    }
    path.canonicalize().is_ok_and(|canonical| canonical == path)
}

/// SHA-256 fingerprint of one project file for snapshot Pass 1. When
/// memoization is enabled and the file is eligible, it is opened and
/// stamped from the handle (mirroring `tex::build_cache`): on a settled
/// memo hit the cached fingerprint is reused without reading it. On a
/// miss (or an unsettled or unavailable stamp) the file is hashed as
/// before, and the result is recorded under the pre-read stamp only
/// when the stamp still matches on the same handle and on a reopened
/// path after the read, so a file changed during hashing is never
/// memoized under a stamp its bytes may not reproduce. Restore backups
/// pass `use_memo = false` and always take the plain hashing path.
fn snapshot_fingerprint(folder: &Path, name: &str, use_memo: bool) -> io::Result<(u64, String)> {
    let path = source_path(folder, name)?;
    if !use_memo || !snapshot_memo_eligible(&path) {
        let file = open_local_file(folder, &path)?;
        let (size, fingerprint) = copy_and_hash_bytes(file, &mut io::sink())?;
        return Ok((size, sha256_hex(&fingerprint)));
    }
    let file = open_local_file(folder, &path)?;
    let stamp = snapshot_file_stamp(&file);
    if let Some(stamp) = &stamp
        && let Some((size, fingerprint)) = snapshot_hash_memo_get(&path, stamp)
    {
        return Ok((size, sha256_hex(&fingerprint)));
    }
    // Timestamp the recording before the first read: a hash recorded
    // after a long read could cross the settling threshold even though
    // the read began inside the stamp's tick, when a same-tick edit to
    // bytes already read could still reproduce the stamp.
    let read_started_at = SystemTime::now();
    let (size, fingerprint) = copy_and_hash_bytes(&file, &mut io::sink())?;
    if let Some(stamp) = &stamp
        && snapshot_file_stamp(&file).as_ref() == Some(stamp)
        && open_local_file(folder, &path)
            .ok()
            .and_then(|reopened| snapshot_file_stamp(&reopened))
            .as_ref()
            == Some(stamp)
    {
        snapshot_hash_memo_insert(path, stamp.clone(), (size, fingerprint), read_started_at);
    }
    Ok((size, sha256_hex(&fingerprint)))
}

fn sha256_hex(fingerprint: &[u8; 32]) -> String {
    let mut hex = String::with_capacity(64);
    for byte in fingerprint {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex
}

fn snapshot_project_inner(
    projects_dir: &Path,
    project: &Project,
    verify_existing: bool,
) -> io::Result<(Version, RetentionOutcome)> {
    let folder = project_directory(projects_dir, project)?;
    let versions = list_project_versions(&folder)?;
    let tree = VersionTree::from_project(&folder)?;
    let layout =
        serde_json::json!({ "directories": tree.directories, "rootFile": project.root_file() });
    let mut digest = Sha256::new();
    digest.update(b"refract-snapshot-v2:");
    digest.update(serde_json::to_vec(&layout)?);

    let mut fingerprints = Vec::with_capacity(tree.files.len());
    for name in &tree.files {
        // Restore backups (verify_existing) keep the plain hashing path;
        // only ordinary pre-turn/autosave snapshots use the hash memo.
        let fingerprint = snapshot_fingerprint(&folder, name, !verify_existing)?;
        digest.update(serde_json::to_vec(&(name, fingerprint.0, &fingerprint.1))?);
        fingerprints.push(fingerprint);
    }
    let digest = digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    if let Some(latest) = versions.first().filter(|latest| latest.digest == digest)
        && version_folder(&folder, false)?
            .join(format!("{}.zip", latest.id))
            .symlink_metadata()
            .is_ok_and(|info| info.is_file())
        && (!verify_existing || open_version(&folder, &latest.id).is_ok())
    {
        // Even a deduplicated snapshot runs retention (unless this is a
        // restore backup): history already over the limit — legacy
        // projects, or excess accumulated while pruning paused under a
        // restore journal — would otherwise never prune until the next
        // distinct edit. `retention_pass` pauses under an active journal
        // and is best-effort, so this cannot fail the snapshot.
        let outcome = if verify_existing {
            RetentionOutcome::default()
        } else {
            retention_pass(&folder, crate::retention::VERSION_HISTORY_LIMIT)
        };
        return Ok((latest.clone(), outcome));
    }
    let sequence = versions
        .first()
        .map_or(0, |latest| latest.sequence)
        .checked_add(1)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Invalid version sequence"))?;
    let versions_dir = version_folder(&folder, true)?;
    let archive = write_snapshot_archive(&folder, &versions_dir, &tree, &fingerprints)?;
    if VersionTree::from_project(&folder)? != tree {
        return Err(project_changed());
    }
    archive.as_file().sync_all()?;
    let version = Version {
        id: Uuid::new_v4().to_string(),
        created: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        sequence,
        digest,
        files: tree.files,
        directories: Some(tree.directories),
        root_file: Some(project.root_file().to_owned()),
    };
    let records = serde_json::to_vec(&version)?;
    if records.len() > MANIFEST_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Version manifest exceeds the size limit",
        ));
    }
    let mut manifest = tempfile::Builder::new()
        .prefix(".refract-version-")
        .tempfile_in(&versions_dir)?;
    manifest.write_all(&records)?;
    manifest.as_file().sync_all()?;
    let target = versions_dir.join(format!("{}.zip", version.id));
    archive
        .persist_noclobber(&target)
        .map_err(|error| error.error)?;
    if let Err(error) =
        manifest.persist_noclobber(versions_dir.join(format!("{}.json", version.id)))
    {
        let _ = fs::remove_file(&target);
        return Err(error.error);
    }
    // Retention (RF-043) runs here after a brand-new version was
    // published, and on the deduplicated return above: ordinary snapshot
    // paths only, never restore backups, never on read/list paths.
    // `retention_pass` itself refuses to run while a restore journal is
    // active and never fails the snapshot.
    let outcome = if verify_existing {
        RetentionOutcome::default()
    } else {
        retention_pass(&folder, crate::retention::VERSION_HISTORY_LIMIT)
    };
    Ok((version, outcome))
}

/// Snapshot Pass 2: copy every file into a new ZIP archive, verifying
/// each file's fingerprint against the Pass 1 result so any concurrent
/// edit during snapshot creation still fails safely.
fn write_snapshot_archive(
    folder: &Path,
    versions_dir: &Path,
    tree: &VersionTree,
    fingerprints: &[(u64, String)],
) -> io::Result<tempfile::NamedTempFile> {
    let mut archive = tempfile::Builder::new()
        .prefix(".refract-version-")
        .tempfile_in(versions_dir)?;
    let mut zip = ZipWriter::new(archive.as_file_mut());
    for (name, expected) in tree.files.iter().zip(fingerprints) {
        let options =
            snapshot_file_options(name.as_str()).large_file(expected.0 >= u64::from(u32::MAX));
        zip.start_file(name.as_str(), options)
            .map_err(io::Error::other)?;
        let file = open_local_file(folder, &source_path(folder, name)?)?;
        if copy_and_hash(file, &mut zip)? != *expected {
            return Err(project_changed());
        }
    }
    zip.finish().map_err(io::Error::other)?;
    Ok(archive)
}

fn project_changed() -> io::Error {
    io::Error::new(
        io::ErrorKind::Interrupted,
        "Project files changed while a version was being captured",
    )
}

/// One RF-043 retention pass for a project folder: prune versions beyond
/// the newest `limit` and garbage-collect orphan archives. Best-effort by
/// contract — every failure leaves data in place and reports zero for
/// that part, so retention can never fail (or roll back) the snapshot or
/// restore that triggered it.
///
/// Safety discipline, mirroring restore cleanup:
/// - While a restore journal exists a restore is in flight (or crashed
///   mid-restore), so nothing is pruned or collected at all.
/// - Versions referenced by a retained cleanup stage are exempt; if any
///   journal/cleanup record cannot be read or verified, nothing runs.
/// - The newest `limit` versions (list order, newest first — always
///   including the latest) are kept; referenced versions are kept in
///   addition to the limit.
/// - Every file removed is re-verified as a regular, non-linked file
///   inside `.refract-versions` immediately before removal.
fn retention_pass(folder: &Path, limit: usize) -> RetentionOutcome {
    let mut outcome = RetentionOutcome::default();
    if folder.join(JOURNAL_FILE).symlink_metadata().is_ok() {
        return outcome;
    }
    let referenced = match restore_referenced_version_ids(folder) {
        Ok(ids) => ids,
        Err(_) => return outcome,
    };
    let versions = match list_project_versions(folder) {
        Ok(versions) => versions,
        Err(_) => return outcome,
    };
    outcome.pruned_versions = prune_excess_versions(folder, &versions, &referenced, limit);
    outcome.removed_orphan_archives = collect_orphan_archives(folder, &referenced);
    outcome
}

fn prune_excess_versions(
    folder: &Path,
    versions: &[Version],
    referenced: &BTreeSet<String>,
    limit: usize,
) -> usize {
    let Ok(versions_dir) = version_folder(folder, false) else {
        return 0;
    };
    let keep = limit.max(1);
    let mut pruned = 0;
    for (index, version) in versions.iter().enumerate() {
        if index < keep || referenced.contains(&version.id) {
            continue;
        }
        if remove_version_pair(&versions_dir, &version.id) {
            pruned += 1;
        }
    }
    pruned
}

/// Remove one version's manifest and archive together. The manifest goes
/// first: a crash in between leaves a manifestless archive, which the
/// orphan collector owns, instead of a listed version with no archive.
/// An already-missing archive (or a locked one) is tolerated — the
/// manifest removal still counts as pruned.
fn remove_version_pair(versions_dir: &Path, id: &str) -> bool {
    // Re-verify the manifest still names this version before deleting.
    if read_manifest(versions_dir, id).is_err() {
        return false;
    }
    if !remove_verified_file(&versions_dir.join(format!("{id}.json"))) {
        return false;
    }
    let archive = versions_dir.join(format!("{id}.zip"));
    if archive.symlink_metadata().is_ok() {
        let _ = remove_verified_file(&archive);
    }
    true
}

fn remove_verified_file(path: &Path) -> bool {
    let Ok(first) = checked_info(path) else {
        return false;
    };
    if !first.is_file() {
        return false;
    }
    let Ok(second) = checked_info(path) else {
        return false;
    };
    if !same_entry(&first, &second) {
        return false;
    }
    fs::remove_file(path).is_ok()
}

/// Delete `{id}.zip` archives that have no manifest. Such archives are
/// leaked when a publish crashes between the archive and manifest writes
/// (or between prune's manifest and archive removals). Because there is
/// no manifest to verify an orphan against, deletion requires all of:
/// the `{uuid}.zip` naming pattern inside `.refract-versions`, no
/// manifest file for that ID, no journal/cleanup reference, a verified
/// regular non-linked file, a modification time strictly older than the
/// newest manifest in the same folder, and an age of at least
/// `retention::ORPHAN_ARCHIVE_MIN_AGE`. The age grace covers a concurrent
/// publisher whose archive predates another publisher's manifest but
/// whose own manifest has not landed yet. A folder with no manifests at
/// all collects nothing.
fn collect_orphan_archives(folder: &Path, referenced: &BTreeSet<String>) -> usize {
    let Ok(versions_dir) = version_folder(folder, false) else {
        return 0;
    };
    let Ok(entries) = fs::read_dir(&versions_dir) else {
        return 0;
    };
    let names: Vec<std::ffi::OsString> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.file_name())
        .collect();
    let mut newest_manifest: Option<SystemTime> = None;
    for name in &names {
        let Some(id) = name
            .to_str()
            .and_then(|name| name.strip_suffix(".json"))
            .filter(|id| is_project_id(id))
        else {
            continue;
        };
        if let Ok(info) = versions_dir.join(format!("{id}.json")).symlink_metadata()
            && let Ok(modified) = info.modified()
        {
            newest_manifest = Some(match newest_manifest {
                Some(current) => current.max(modified),
                None => modified,
            });
        }
    }
    let Some(newest_manifest) = newest_manifest else {
        return 0;
    };
    let Some(grace_cutoff) =
        SystemTime::now().checked_sub(crate::retention::ORPHAN_ARCHIVE_MIN_AGE)
    else {
        return 0;
    };
    let mut removed = 0;
    for name in &names {
        let Some(id) = name
            .to_str()
            .and_then(|name| name.strip_suffix(".zip"))
            .filter(|id| is_project_id(id))
        else {
            continue;
        };
        if referenced.contains(id) {
            continue;
        }
        let manifest = versions_dir.join(format!("{id}.json"));
        if manifest.symlink_metadata().is_ok() {
            continue;
        }
        let path = versions_dir.join(name);
        let Ok(first) = checked_info(&path) else {
            continue;
        };
        if !first.is_file() {
            continue;
        }
        let Ok(modified) = first.modified() else {
            continue;
        };
        if modified >= newest_manifest || modified > grace_cutoff {
            continue;
        }
        let Ok(second) = checked_info(&path) else {
            continue;
        };
        if !same_entry(&first, &second) {
            continue;
        }
        if manifest.symlink_metadata().is_ok() {
            continue;
        }
        if fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

fn copy_and_hash(input: impl Read, output: &mut impl Write) -> io::Result<(u64, String)> {
    let (size, fingerprint) = copy_and_hash_bytes(input, output)?;
    Ok((size, sha256_hex(&fingerprint)))
}

fn copy_and_hash_bytes(
    mut input: impl Read,
    output: &mut impl Write,
) -> io::Result<(u64, [u8; 32])> {
    let mut digest = Sha256::new();
    let mut size = 0;
    let mut chunk = [0u8; 64 * 1024];
    loop {
        let read = input.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        let bytes = &chunk[..read];
        output.write_all(bytes)?;
        digest.update(bytes);
        size += read as u64;
    }
    let mut fingerprint = [0u8; 32];
    fingerprint.copy_from_slice(&digest.finalize());
    Ok((size, fingerprint))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::list_projects;
    use std::fs::File;
    use zip::ZipArchive;

    #[test]
    fn restores_binary_files_and_uses_the_pre_restore_version_as_recovery() {
        let root = tempfile::tempdir().unwrap();
        let id = "b3b9ffb5-13c0-4d22-b427-54520347684a";
        let folder = root.path().join(id);
        fs::create_dir_all(folder.join("sections/figures")).unwrap();
        fs::write(
            folder.join(".refract.json"),
            serde_json::json!({"id":id,"name":"Paper"}).to_string(),
        )
        .unwrap();
        let image = "sections/figures/figure.bin";
        fs::write(folder.join(image), [0, 255, 10]).unwrap();
        fs::write(folder.join("main.tex"), "Draft\n").unwrap();
        let project = list_projects(root.path()).unwrap().pop().unwrap();
        let original = snapshot_project(root.path(), &project).unwrap();
        fs::write(folder.join(image), [0, 15, 20]).unwrap();
        fs::write(folder.join("main.tex"), "Keep this edit\n").unwrap();
        restore_version_file(root.path(), &project, &original.id, image).unwrap();
        assert_eq!(fs::read(folder.join(image)).unwrap(), [0, 255, 10]);
        assert_eq!(
            fs::read_to_string(folder.join("main.tex")).unwrap(),
            "Keep this edit\n"
        );
        let history = list_versions(root.path(), &project).unwrap();
        assert_eq!(history.len(), 3);
        restore_version_file(root.path(), &project, &history[1].id, image).unwrap();
        assert_eq!(fs::read(folder.join(image)).unwrap(), [0, 15, 20]);

        fs::remove_file(folder.join(image)).unwrap();
        fs::remove_dir(folder.join("sections/figures")).unwrap();
        fs::remove_dir(folder.join("sections")).unwrap();
        restore_version_file(root.path(), &project, &original.id, image).unwrap();
        assert_eq!(fs::read(folder.join(image)).unwrap(), [0, 255, 10]);
        fs::write(
            folder
                .join(".refract-versions")
                .join(format!("{}.zip", original.id)),
            "damaged archive",
        )
        .unwrap();
        let before = list_versions(root.path(), &project).unwrap().len();
        fs::write(folder.join(image), [0, 1]).unwrap();
        assert!(restore_version_file(root.path(), &project, &original.id, image).is_err());
        assert_eq!(fs::read(folder.join(image)).unwrap(), [0, 1]);
        assert_eq!(list_versions(root.path(), &project).unwrap().len(), before);
    }

    #[test]
    fn snapshot_stores_png_and_deflates_tex_and_restores_both() {
        let root = tempfile::tempdir().unwrap();
        let id = "b3b9ffb5-13c0-4d22-b427-54520347684a";
        let folder = root.path().join(id);
        fs::create_dir(&folder).unwrap();
        fs::write(
            folder.join(".refract.json"),
            serde_json::json!({"id":id,"name":"Paper"}).to_string(),
        )
        .unwrap();
        let tex = "Draft\n";
        let png: Vec<u8> = b"\x89PNG\r\n\x1a\n"
            .to_vec()
            .into_iter()
            .chain(0..=255u8)
            .collect();
        fs::write(folder.join("main.tex"), tex).unwrap();
        fs::write(folder.join("figure.png"), &png).unwrap();
        let project = list_projects(root.path()).unwrap().pop().unwrap();
        let version = snapshot_project(root.path(), &project).unwrap();

        let zip_path = version_zip(&folder, &version.id);
        let mut archive = ZipArchive::new(File::open(&zip_path).unwrap()).unwrap();
        let mut methods = Vec::new();
        for index in 0..archive.len() {
            let method = {
                let entry = archive.by_index(index).unwrap();
                entry
                    .is_file()
                    .then(|| (entry.name().unwrap().into_owned(), entry.compression()))
            };
            if let Some(pair) = method {
                methods.push(pair);
            }
        }
        let method = |name: &str| {
            methods
                .iter()
                .find(|(entry_name, _)| entry_name == name)
                .map(|(_, method)| *method)
        };
        assert_eq!(method("figure.png"), Some(CompressionMethod::Stored));
        assert_eq!(method("main.tex"), Some(CompressionMethod::Deflated));

        fs::write(folder.join("main.tex"), "Keep this edit\n").unwrap();
        fs::write(folder.join("figure.png"), b"changed").unwrap();
        restore_version_file(root.path(), &project, &version.id, "main.tex").unwrap();
        restore_version_file(root.path(), &project, &version.id, "figure.png").unwrap();
        assert_eq!(fs::read(folder.join("main.tex")).unwrap(), tex.as_bytes());
        assert_eq!(fs::read(folder.join("figure.png")).unwrap(), png);
    }

    #[test]
    fn restores_source_and_updates_anchored_comments() {
        let root = tempfile::tempdir().unwrap();
        let id = "b3b9ffb5-13c0-4d22-b427-54520347684a";
        let folder = root.path().join(id);
        fs::create_dir(&folder).unwrap();
        fs::write(
            folder.join(".refract.json"),
            serde_json::json!({"id":id,"name":"Paper"}).to_string(),
        )
        .unwrap();
        fs::write(folder.join("main.tex"), "Check this.\n").unwrap();
        let project = list_projects(root.path()).unwrap().pop().unwrap();
        let original = snapshot_project(root.path(), &project).unwrap();
        fs::write(folder.join("main.tex"), "Draft\nCheck this.\n").unwrap();
        fs::write(folder.join(".refract-comments.json"), serde_json::json!([{
            "id":"read", "file":"main.tex", "quote":"Check", "text":"Clarify", "anchor":{
                "start":6,"end":11,"prefix":"Draft\n","suffix":" this.\n","sourceHash":"","status":"attached"
            }
        }]).to_string()).unwrap();
        restore_version_file(root.path(), &project, &original.id, "main.tex").unwrap();
        let comments = comments::read_comments(root.path(), &project).unwrap();
        assert_eq!(comments[0].source_position("Check this.\n"), Some((0, 0)));
        let bytes = comments::read_comments_file(&folder).unwrap().unwrap();
        let records: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(records[0]["anchor"]["start"], 0);
        assert_eq!(records[0]["anchor"]["status"], "attached");
    }

    #[test]
    fn interrupted_single_file_restore_is_settled_on_next_open() {
        for (persisted, restored_file) in [(false, true), (true, true), (true, false)] {
            let root = tempfile::tempdir().unwrap();
            let id = "b3b9ffb5-13c0-4d22-b427-54520347684a";
            let folder = root.path().join(id);
            fs::create_dir(&folder).unwrap();
            fs::write(
                folder.join(".refract.json"),
                serde_json::json!({"id":id,"name":"Paper"}).to_string(),
            )
            .unwrap();
            fs::write(folder.join("main.tex"), "Check this.\n").unwrap();
            let project = list_projects(root.path()).unwrap().pop().unwrap();
            let original = snapshot_project(root.path(), &project).unwrap();
            fs::write(folder.join("main.tex"), "Draft\nCheck this.\n").unwrap();
            let original_comments = serde_json::json!([{
                "id":"read", "file":"main.tex", "quote":"Check", "text":"Clarify", "anchor":{
                    "start":6,"end":11,"prefix":"Draft\n","suffix":" this.\n","sourceHash":"","status":"attached"
                }
            }])
            .to_string()
            .into_bytes();
            let comments_path = folder.join(".refract-comments.json");
            fs::write(&comments_path, &original_comments).unwrap();
            let recovery = snapshot_project(root.path(), &project).unwrap();
            let staged = comments::plan_edit(
                &original_comments,
                "main.tex",
                Some("Draft\nCheck this.\n"),
                Some("Check this.\n"),
            )
            .unwrap()
            .unwrap();
            // Crash state: in the restored-file variants the restored file
            // was already persisted (and in one the remapped comments were
            // too); in the last variant the interruption came first and the
            // live file is still the pre-restore content.
            fs::write(
                folder.join("main.tex"),
                if restored_file {
                    "Check this.\n"
                } else {
                    "Draft\nCheck this.\n"
                },
            )
            .unwrap();
            if persisted {
                fs::write(&comments_path, &staged).unwrap();
            }
            let copies =
                RestoreJournal::write_comment_copies(&folder, &original_comments, &staged).unwrap();
            let journal = RestoreJournal::create_with(
                &folder,
                recovery.id.clone(),
                Some(("main.tex".to_owned(), original.id.clone())),
                Some(copies),
            )
            .unwrap();
            drop(journal);

            let recovered = recover_project_restore(root.path(), &project)
                .unwrap()
                .unwrap();
            assert!(
                !recovered.rolled_back,
                "persisted={persisted} restored={restored_file}"
            );
            assert_eq!(
                fs::read_to_string(folder.join("main.tex")).unwrap(),
                if restored_file {
                    "Check this.\n"
                } else {
                    "Draft\nCheck this.\n"
                }
            );
            let records: serde_json::Value =
                serde_json::from_slice(&fs::read(&comments_path).unwrap()).unwrap();
            if restored_file {
                assert_eq!(records[0]["anchor"]["start"], 0, "persisted={persisted}");
                let comments = comments::read_comments(root.path(), &project).unwrap();
                assert_eq!(comments[0].source_position("Check this.\n"), Some((0, 0)));
                assert_eq!(list_versions(root.path(), &project).unwrap().len(), 3);
            } else {
                // Settled back to the original anchors, with no new version
                // and no whole-project rollback to report.
                assert_eq!(
                    fs::read(&comments_path).unwrap(),
                    original_comments,
                    "persisted={persisted}"
                );
                assert_eq!(list_versions(root.path(), &project).unwrap().len(), 2);
            }
            assert_eq!(records[0]["anchor"]["status"], "attached");
            assert!(
                !folder.join(".refract-restore-journal.json").exists(),
                "persisted={persisted}"
            );
            assert!(
                !fs::read_dir(&folder)
                    .unwrap()
                    .filter_map(Result::ok)
                    .any(|entry| entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".refract-restore-comments-")),
                "persisted={persisted}"
            );
            assert!(
                recover_project_restore(root.path(), &project)
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[test]
    fn captures_compatible_versions_and_deduplicates_unchanged_projects() {
        let root = tempfile::tempdir().unwrap();
        let id = "b3b9ffb5-13c0-4d22-b427-54520347684a";
        let folder = root.path().join(id);
        fs::create_dir_all(folder.join("sections/empty")).unwrap();
        fs::write(
            folder.join(".refract.json"),
            serde_json::json!({"id": id, "name": "Paper"}).to_string(),
        )
        .unwrap();
        fs::write(folder.join("main.tex"), "Main LaTeX\r\n").unwrap();
        fs::write(folder.join("sections/abstract.tex"), "Nested 😀 text\n").unwrap();
        fs::write(folder.join("sections/picture.bin"), [0, 255, 13, 10]).unwrap();
        let project = list_projects(root.path()).unwrap().pop().unwrap();

        let first = snapshot_project(root.path(), &project).unwrap();
        assert_eq!(first.sequence, 1);
        // Reference digest for the existing snapshot format.
        assert_eq!(
            first.digest,
            "8d3519008ef42836fdac6b1ed720a87ace69a2423370292f38a556962db6846e"
        );
        assert_eq!(
            first.directories.as_deref().unwrap(),
            ["sections", "sections/empty"]
        );
        assert_eq!(first.root_file.as_deref(), Some("main.tex"));
        let path = folder
            .join(".refract-versions")
            .join(format!("{}.zip", first.id));
        let mut archive = ZipArchive::new(File::open(path).unwrap()).unwrap();
        let mut bytes = Vec::new();
        archive
            .by_name("sections/picture.bin")
            .unwrap()
            .read_to_end(&mut bytes)
            .unwrap();
        assert_eq!(bytes, [0, 255, 13, 10]);
        let mut source = String::new();
        archive
            .by_name("main.tex")
            .unwrap()
            .read_to_string(&mut source)
            .unwrap();
        assert_eq!(source, "Main LaTeX\r\n");

        assert_eq!(
            snapshot_project(root.path(), &project).unwrap().id,
            first.id
        );
        fs::write(folder.join("main.tex"), "Changed").unwrap();
        let second = snapshot_project(root.path(), &project).unwrap();
        assert_eq!(second.sequence, 2);
        assert_ne!(second.digest, first.digest);
        let versions = list_versions(root.path(), &project).unwrap();
        assert_eq!(
            versions
                .iter()
                .map(|version| &version.id)
                .collect::<Vec<_>>(),
            [&second.id, &first.id]
        );
    }

    #[test]
    fn snapshot_hash_memo_requires_a_settled_recording_and_is_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        let path = dir.join("figure.bin");
        fs::write(&path, b"x").unwrap();
        let stamp = snapshot_file_stamp(&File::open(&path).unwrap()).unwrap();
        let mut memo = SnapshotHashMemo::with_capacity(4);
        // Recorded at (and just before) the settling threshold, a
        // same-tick edit could still reproduce this stamp, so the entry
        // must not be trusted yet: recently written files always rehash.
        memo.insert(
            PathBuf::from("a.bin"),
            stamp.clone(),
            (stamp.size, [1; 32]),
            stamp.latest(),
        );
        assert_eq!(memo.get(Path::new("a.bin"), &stamp), None);
        memo.insert(
            PathBuf::from("a.bin"),
            stamp.clone(),
            (stamp.size, [1; 32]),
            stamp.latest() + STABLE_STAMP_AGE - Duration::from_millis(1),
        );
        assert_eq!(memo.get(Path::new("a.bin"), &stamp), None);
        // Recorded once settled, the same stamp is a dependable hit.
        memo.insert(
            PathBuf::from("a.bin"),
            stamp.clone(),
            (stamp.size, [1; 32]),
            stamp.latest() + STABLE_STAMP_AGE,
        );
        assert_eq!(
            memo.get(Path::new("a.bin"), &stamp),
            Some((stamp.size, [1; 32]))
        );

        let stamp_for_size = |size: u64| SnapshotFileStamp {
            size,
            ..stamp.clone()
        };
        let settled = stamp.latest() + STABLE_STAMP_AGE;
        let mut bounded = SnapshotHashMemo::with_capacity(2);
        bounded.insert(
            PathBuf::from("a.bin"),
            stamp_for_size(1),
            (1, [1; 32]),
            settled,
        );
        bounded.insert(
            PathBuf::from("b.bin"),
            stamp_for_size(2),
            (2, [2; 32]),
            settled,
        );
        // A hit does not protect an entry from eviction.
        assert_eq!(
            bounded.get(Path::new("a.bin"), &stamp_for_size(1)),
            Some((1, [1; 32]))
        );
        bounded.insert(
            PathBuf::from("c.bin"),
            stamp_for_size(3),
            (3, [3; 32]),
            settled,
        );
        assert_eq!(bounded.get(Path::new("a.bin"), &stamp_for_size(1)), None);
        assert_eq!(
            bounded.get(Path::new("b.bin"), &stamp_for_size(2)),
            Some((2, [2; 32]))
        );
        assert_eq!(bounded.entries.len(), 2);
    }

    #[test]
    fn settled_snapshot_hash_memo_hit_returns_cached_fingerprint_without_reading() {
        let root = tempfile::tempdir().unwrap();
        let id = "b3b9ffb5-13c0-4d22-b427-54520347684a";
        let folder = root.path().canonicalize().unwrap().join(id);
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("main.tex"), "aaaa").unwrap();
        let before = snapshot_fingerprint(&folder, "main.tex", true).unwrap();

        // Replace the contents with a same-size edit, then record the
        // old fingerprint as settled under the new stamp (as a settled
        // recording of the old bytes would have produced for them). A
        // hit must return the cached fingerprint even though the bytes
        // on disk now hash differently, proving the file was not read.
        fs::write(folder.join("main.tex"), "bbbb").unwrap();
        let path = source_path(&folder, "main.tex").unwrap();
        let stamp = snapshot_file_stamp(&File::open(&path).unwrap()).unwrap();
        let (_, before_hash) =
            copy_and_hash_bytes(io::Cursor::new(b"aaaa"), &mut io::sink()).unwrap();
        snapshot_hash_memo_insert(
            path,
            stamp.clone(),
            (stamp.size, before_hash),
            stamp.latest() + STABLE_STAMP_AGE,
        );
        assert_eq!(
            snapshot_fingerprint(&folder, "main.tex", true).unwrap(),
            before
        );

        // A modified file misses the settled entry (its stamp differs)
        // and is rehashed from its current bytes.
        fs::write(folder.join("main.tex"), "cccccc").unwrap();
        let (expected_size, expected_hash) =
            copy_and_hash_bytes(io::Cursor::new(b"cccccc"), &mut io::sink()).unwrap();
        assert_eq!(
            snapshot_fingerprint(&folder, "main.tex", true).unwrap(),
            (expected_size, sha256_hex(&expected_hash))
        );
    }

    #[test]
    fn recently_written_snapshot_files_rehash_instead_of_using_unsettled_memo() {
        let root = tempfile::tempdir().unwrap();
        let id = "b3b9ffb5-13c0-4d22-b427-54520347684a";
        let folder = root.path().canonicalize().unwrap().join(id);
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("main.tex"), "version-one").unwrap();
        let first = snapshot_fingerprint(&folder, "main.tex", true).unwrap();

        // Edited immediately, within STABLE_STAMP_AGE of its stamp: the
        // recording above is unsettled, so this must rehash the new
        // bytes (even on a filesystem whose coarse tick leaves the
        // stamp unchanged).
        fs::write(folder.join("main.tex"), "version-two").unwrap();
        let second = snapshot_fingerprint(&folder, "main.tex", true).unwrap();
        assert_ne!(second, first);
        let (expected_size, expected_hash) =
            copy_and_hash_bytes(io::Cursor::new(b"version-two"), &mut io::sink()).unwrap();
        assert_eq!(second, (expected_size, sha256_hex(&expected_hash)));
    }

    #[test]
    fn timestamp_preserving_edit_misses_settled_snapshot_memo() {
        let root = tempfile::tempdir().unwrap();
        let id = "b3b9ffb5-13c0-4d22-b427-54520347684a";
        let folder = root.path().canonicalize().unwrap().join(id);
        fs::create_dir(&folder).unwrap();
        let path = folder.join("main.tex");
        fs::write(&path, "aaaa").unwrap();
        let before = snapshot_fingerprint(&folder, "main.tex", true).unwrap();
        // Record the "aaaa" fingerprint as settled under its stamp.
        let stamp = snapshot_file_stamp(&File::open(&path).unwrap()).unwrap();
        let (_, before_hash) =
            copy_and_hash_bytes(io::Cursor::new(b"aaaa"), &mut io::sink()).unwrap();
        snapshot_hash_memo_insert(
            path.clone(),
            stamp.clone(),
            (stamp.size, before_hash),
            stamp.latest() + STABLE_STAMP_AGE,
        );
        let modified = fs::metadata(&path).unwrap().modified().unwrap();

        // A genuinely settled recording can only exist STABLE_STAMP_AGE
        // after the stamp's latest time, and any later edit's change
        // time is at least that much newer. Recreate that separation
        // before editing: a rapid edit can land in the same filesystem
        // timestamp tick as the creation above (Windows FILE_BASIC_INFO
        // times were measured quantized to ~0.5ms), leaving every stamp
        // field unchanged despite the different bytes.
        std::thread::sleep(STABLE_STAMP_AGE + Duration::from_millis(100));

        // Same-size in-place edit (same file identity) with the
        // last-write/modification time restored: only the change time
        // (Windows FILE_BASIC_INFO ChangeTime, Unix ctime) differs, so
        // the settled entry must not be trusted for the new bytes.
        fs::write(&path, "bbbb").unwrap();
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let (expected_size, expected_hash) =
            copy_and_hash_bytes(io::Cursor::new(b"bbbb"), &mut io::sink()).unwrap();
        let after = snapshot_fingerprint(&folder, "main.tex", true).unwrap();
        assert_ne!(after, before);
        assert_eq!(after, (expected_size, sha256_hex(&expected_hash)));
    }

    #[test]
    fn settled_snapshot_memo_produces_identical_v2_digest_after_first_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let id = "b3b9ffb5-13c0-4d22-b427-54520347684a";
        let folder = root.path().join(id);
        fs::create_dir_all(folder.join("sections/empty")).unwrap();
        fs::write(
            folder.join(".refract.json"),
            serde_json::json!({"id": id, "name": "Paper"}).to_string(),
        )
        .unwrap();
        fs::write(folder.join("main.tex"), "Main LaTeX\r\n").unwrap();
        fs::write(folder.join("sections/abstract.tex"), "Nested 😀 text\n").unwrap();
        fs::write(folder.join("sections/picture.bin"), [0, 255, 13, 10]).unwrap();
        let project = list_projects(root.path()).unwrap().pop().unwrap();
        let first = snapshot_project(root.path(), &project).unwrap();
        assert_eq!(
            first.digest,
            "8d3519008ef42836fdac6b1ed720a87ace69a2423370292f38a556962db6846e"
        );

        // Record every file's fingerprint as settled, as a later
        // snapshot of these unchanged files would. The next snapshot
        // must reuse the memo in Pass 1 and still produce the identical
        // v2 digest (hence deduplicate to the same version).
        let canonical_folder = project_directory(root.path(), &project).unwrap();
        for name in &first.files {
            let path = source_path(&canonical_folder, name).unwrap();
            let file = open_local_file(&canonical_folder, &path).unwrap();
            let stamp = snapshot_file_stamp(&file).expect("project file should be stampable");
            let (_, hash) = copy_and_hash_bytes(&file, &mut io::sink()).unwrap();
            snapshot_hash_memo_insert(
                path,
                stamp.clone(),
                (stamp.size, hash),
                stamp.latest() + STABLE_STAMP_AGE,
            );
        }
        let second = snapshot_project(root.path(), &project).unwrap();
        assert_eq!(second.id, first.id);
        assert_eq!(
            second.digest,
            "8d3519008ef42836fdac6b1ed720a87ace69a2423370292f38a556962db6846e"
        );
    }

    #[test]
    fn snapshot_archive_creation_rejects_files_changed_after_fingerprints() {
        let root = tempfile::tempdir().unwrap();
        let id = "b3b9ffb5-13c0-4d22-b427-54520347684a";
        let folder = root.path().canonicalize().unwrap().join(id);
        fs::create_dir(&folder).unwrap();
        fs::write(
            folder.join(".refract.json"),
            serde_json::json!({"id": id, "name": "Paper"}).to_string(),
        )
        .unwrap();
        fs::write(folder.join("main.tex"), "Draft\n").unwrap();
        let tree = VersionTree::from_project(&folder).unwrap();
        // Seed settled memo entries first, so Pass 1 below takes memo
        // hits rather than hashing: Pass 2 must still catch the edit
        // that follows.
        for name in &tree.files {
            let path = source_path(&folder, name).unwrap();
            let file = open_local_file(&folder, &path).unwrap();
            let stamp = snapshot_file_stamp(&file).unwrap();
            let (_, hash) = copy_and_hash_bytes(&file, &mut io::sink()).unwrap();
            snapshot_hash_memo_insert(
                path,
                stamp.clone(),
                (stamp.size, hash),
                stamp.latest() + STABLE_STAMP_AGE,
            );
        }
        // Pass 1 fingerprints, taken before the concurrent edit below.
        let mut fingerprints = Vec::new();
        for name in &tree.files {
            fingerprints.push(snapshot_fingerprint(&folder, name, true).unwrap());
        }
        let versions_dir = folder.join(".refract-versions");
        fs::create_dir(&versions_dir).unwrap();

        fs::write(folder.join("main.tex"), "Changed\n").unwrap();
        let error = write_snapshot_archive(&folder, &versions_dir, &tree, &fingerprints)
            .err()
            .unwrap();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert!(
            error
                .to_string()
                .contains("changed while a version was being captured"),
            "{error}"
        );
    }

    #[test]
    fn opens_legacy_manifests_with_no_sequence_or_directory_list() {
        let root = tempfile::tempdir().unwrap();
        let id = "b3b9ffb5-13c0-4d22-b427-54520347684a";
        let version_id = "cd220285-8dd2-57d7-b847-aec2740c249a";
        let folder = root.path().join(id);
        let versions = folder.join(".refract-versions");
        fs::create_dir_all(&versions).unwrap();
        fs::write(
            folder.join(".refract.json"),
            serde_json::json!({"id": id, "name": "Paper"}).to_string(),
        )
        .unwrap();
        fs::write(
            versions.join(format!("{version_id}.json")),
            serde_json::json!({
                "id": version_id,
                "created": "2025-08-29T00:00:00.000Z",
                "files": ["main.tex"]
            })
            .to_string(),
        )
        .unwrap();
        let project = list_projects(root.path()).unwrap().pop().unwrap();
        let versions = list_versions(root.path(), &project).unwrap();
        assert_eq!(versions[0].sequence, 0);
        assert_eq!(versions[0].files, ["main.tex"]);
        assert!(versions[0].directories.is_none());
    }

    #[test]
    fn compares_files_binary_content_folders_and_the_root_document() {
        let root = tempfile::tempdir().unwrap();
        let id = "b3b9ffb5-13c0-4d22-b427-54520347684a";
        let folder = root.path().join(id);
        fs::create_dir_all(folder.join("empty")).unwrap();
        fs::write(
            folder.join(".refract.json"),
            serde_json::json!({"id": id, "name": "Paper"}).to_string(),
        )
        .unwrap();
        fs::write(folder.join("main.tex"), "Intro\nRepeated\n").unwrap();
        fs::write(folder.join("asset.bin"), [0, 1, 2, 3]).unwrap();
        fs::write(folder.join("old.tex"), "Deleted source").unwrap();
        let project = list_projects(root.path()).unwrap().pop().unwrap();
        let version = snapshot_project(root.path(), &project).unwrap();

        fs::write(folder.join("main.tex"), "Intro\nUpdated\n").unwrap();
        fs::write(folder.join("asset.bin"), [0, 1, 3, 3]).unwrap();
        fs::remove_file(folder.join("old.tex")).unwrap();
        fs::remove_dir(folder.join("empty")).unwrap();
        fs::create_dir(folder.join("new")).unwrap();
        fs::write(folder.join("new/root.tex"), "New root").unwrap();
        fs::write(
            folder.join(".refract.json"),
            serde_json::json!({"id": id, "name": "Paper", "rootFile": "new/root.tex"}).to_string(),
        )
        .unwrap();
        let project = list_projects(root.path()).unwrap().pop().unwrap();

        let changes = compare_project(root.path(), &project, &version.id).unwrap();
        assert_eq!(
            changes
                .iter()
                .map(|change| (change.name.as_str(), change.kind))
                .collect::<Vec<_>>(),
            [
                ("asset.bin", ChangeKind::Changed),
                ("main.tex", ChangeKind::Changed),
                ("new/root.tex", ChangeKind::Added),
                ("old.tex", ChangeKind::Deleted),
                ("empty/", ChangeKind::FolderDeleted),
                ("new/", ChangeKind::FolderAdded),
                ("Root document", ChangeKind::RootDocument),
            ]
        );
        let binary = compare_lines(root.path(), &project, &version.id, &changes[0]).unwrap();
        assert!(binary.previous.is_none() && binary.current.is_none());
        let text = compare_lines(root.path(), &project, &version.id, &changes[1]).unwrap();
        assert_eq!(text.previous.unwrap().lines[1].text, "Repeated");
        let current = text.current.unwrap();
        assert_eq!(current.lines[1].text, "Updated");
        assert_eq!(current.changed_indices, [1]);
    }

    fn integrity_fixture() -> (tempfile::TempDir, PathBuf, Project, Version) {
        let root = tempfile::tempdir().unwrap();
        let id = "b3b9ffb5-13c0-4d22-b427-54520347684a";
        let folder = root.path().join(id);
        fs::create_dir(&folder).unwrap();
        fs::write(
            folder.join(".refract.json"),
            serde_json::json!({"id": id, "name": "Paper"}).to_string(),
        )
        .unwrap();
        fs::write(folder.join("main.tex"), "Draft\n").unwrap();
        fs::write(folder.join("asset.bin"), [0, 255, 10]).unwrap();
        let project = list_projects(root.path()).unwrap().pop().unwrap();
        let version = snapshot_project(root.path(), &project).unwrap();
        (root, folder, project, version)
    }

    fn version_zip(folder: &Path, version_id: &str) -> PathBuf {
        folder
            .join(".refract-versions")
            .join(format!("{version_id}.zip"))
    }

    fn archive_entries(zip_path: &Path) -> Vec<(String, Vec<u8>)> {
        let mut archive = ZipArchive::new(File::open(zip_path).unwrap()).unwrap();
        let mut entries = Vec::new();
        for index in 0..archive.len() {
            let mut entry = archive.by_index(index).unwrap();
            if !entry.is_file() {
                continue;
            }
            let name = entry.name().unwrap().into_owned();
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).unwrap();
            entries.push((name, bytes));
        }
        entries
    }

    fn write_archive(zip_path: &Path, entries: &[(String, Vec<u8>)]) {
        let mut zip = ZipWriter::new(File::create(zip_path).unwrap());
        for (name, bytes) in entries {
            zip.start_file(name.as_str(), snapshot_file_options(name.as_str()))
                .unwrap();
            zip.write_all(bytes).unwrap();
        }
        zip.finish().unwrap();
    }

    #[test]
    fn rejects_a_same_size_tampered_entry_before_any_restore() {
        let (root, folder, project, version) = integrity_fixture();
        let zip_path = version_zip(&folder, &version.id);
        let mut entries = archive_entries(&zip_path);
        for (name, bytes) in &mut entries {
            if name == "main.tex" {
                assert_eq!(bytes, b"Draft\n");
                // Same size, with the ZIP CRC regenerated by ZipWriter.
                *bytes = b"Evil!\n".to_vec();
            }
        }
        write_archive(&zip_path, &entries);
        fs::write(folder.join("main.tex"), "Keep this edit\n").unwrap();
        let before = list_versions(root.path(), &project).unwrap().len();

        let result = restore_version_file(root.path(), &project, &version.id, "main.tex");
        assert!(
            result.is_err(),
            "tampered entry restored silently; main.tex is now {:?}",
            fs::read_to_string(folder.join("main.tex")).unwrap()
        );
        let error = result.err().unwrap();
        assert!(
            error.to_string().contains(&version.id)
                && error.to_string().contains("digest mismatch"),
            "{error}"
        );
        assert_eq!(
            fs::read_to_string(folder.join("main.tex")).unwrap(),
            "Keep this edit\n"
        );
        assert_eq!(list_versions(root.path(), &project).unwrap().len(), before);

        let error = restore_project_version(root.path(), &project, &version.id)
            .err()
            .unwrap();
        assert!(
            error.to_string().contains(&version.id)
                && error.to_string().contains("digest mismatch"),
            "{error}"
        );
        assert_eq!(
            fs::read_to_string(folder.join("main.tex")).unwrap(),
            "Keep this edit\n"
        );
        assert_eq!(list_versions(root.path(), &project).unwrap().len(), before);
    }

    #[test]
    fn rejects_an_extra_archive_entry() {
        let (root, folder, project, version) = integrity_fixture();
        let zip_path = version_zip(&folder, &version.id);
        let mut entries = archive_entries(&zip_path);
        entries.push(("extra.tex".into(), b"extra".to_vec()));
        write_archive(&zip_path, &entries);
        fs::write(folder.join("main.tex"), "Keep this edit\n").unwrap();
        let before = list_versions(root.path(), &project).unwrap().len();

        let error = restore_version_file(root.path(), &project, &version.id, "main.tex")
            .err()
            .unwrap();
        assert!(
            error.to_string().contains(&version.id) && error.to_string().contains("extra.tex"),
            "{error}"
        );
        assert_eq!(
            fs::read_to_string(folder.join("main.tex")).unwrap(),
            "Keep this edit\n"
        );
        assert_eq!(list_versions(root.path(), &project).unwrap().len(), before);
    }

    #[test]
    fn rejects_a_missing_archive_entry() {
        let (root, folder, project, version) = integrity_fixture();
        let zip_path = version_zip(&folder, &version.id);
        let entries: Vec<_> = archive_entries(&zip_path)
            .into_iter()
            .filter(|(name, _)| name != "asset.bin")
            .collect();
        write_archive(&zip_path, &entries);
        fs::write(folder.join("main.tex"), "Keep this edit\n").unwrap();
        let before = list_versions(root.path(), &project).unwrap().len();

        let error = restore_version_file(root.path(), &project, &version.id, "main.tex")
            .err()
            .unwrap();
        assert!(
            error.to_string().contains(&version.id) && error.to_string().contains("asset.bin"),
            "{error}"
        );
        assert_eq!(
            fs::read_to_string(folder.join("main.tex")).unwrap(),
            "Keep this edit\n"
        );
        assert_eq!(list_versions(root.path(), &project).unwrap().len(), before);
    }

    #[test]
    fn rejects_duplicate_central_directory_entries() {
        let (root, folder, project, version) = integrity_fixture();
        let zip_path = version_zip(&folder, &version.id);
        let mut entries = archive_entries(&zip_path);
        // `ZipWriter` refuses duplicate names, so build the duplicate by
        // renaming a same-length entry in the finished archive bytes. The
        // duplicate copy has the same contents as `main.tex`, so it would
        // pass digest verification if `ZipArchive` did not collapse it.
        entries.push(("moin.tex".into(), b"Draft\n".to_vec()));
        let mut writer = ZipWriter::new(io::Cursor::new(Vec::new()));
        for (name, bytes) in &entries {
            writer
                .start_file(name.as_str(), snapshot_file_options(name.as_str()))
                .unwrap();
            writer.write_all(bytes).unwrap();
        }
        let mut bytes = writer.finish().unwrap().into_inner();
        let needle = b"moin.tex";
        let mut index = 0;
        while index + needle.len() <= bytes.len() {
            if &bytes[index..index + needle.len()] == needle {
                bytes[index..index + needle.len()].copy_from_slice(b"main.tex");
                index += needle.len();
            } else {
                index += 1;
            }
        }
        fs::write(&zip_path, &bytes).unwrap();
        assert!(
            ZipArchive::new(File::open(&zip_path).unwrap())
                .unwrap()
                .has_duplicate_names()
        );
        fs::write(folder.join("main.tex"), "Keep this edit\n").unwrap();

        let error = restore_version_file(root.path(), &project, &version.id, "main.tex")
            .err()
            .unwrap();
        assert!(
            error.to_string().contains(&version.id) && error.to_string().contains("duplicate"),
            "{error}"
        );
        assert_eq!(
            fs::read_to_string(folder.join("main.tex")).unwrap(),
            "Keep this edit\n"
        );
    }

    #[test]
    fn ignores_directory_entries_in_the_archive() {
        let (root, folder, project, version) = integrity_fixture();
        let zip_path = version_zip(&folder, &version.id);
        let mut entries = archive_entries(&zip_path);
        entries.push(("sections/".into(), Vec::new()));
        write_archive(&zip_path, &entries);
        fs::write(folder.join("main.tex"), "Changed\n").unwrap();

        restore_version_file(root.path(), &project, &version.id, "main.tex").unwrap();
        assert_eq!(
            fs::read_to_string(folder.join("main.tex")).unwrap(),
            "Draft\n"
        );
    }

    #[test]
    fn legacy_v1_digest_manifest_restores_and_rejects_tampering() {
        let (root, folder, project, _) = integrity_fixture();
        // A supplementary-plane character in a filename distinguishes the
        // JavaScript (UTF-16 code units) name length from byte/char counts.
        fs::write(folder.join("😀.tex"), "Emoji\n").unwrap();
        let version = snapshot_project(root.path(), &project).unwrap();
        assert!(version.files.contains(&"😀.tex".to_string()));
        // Electron 0.1.x/0.2.x digest: layout JSON without the v2 prefix,
        // then `len:name:size:` framing over each file's raw contents.
        let contents: std::collections::HashMap<String, Vec<u8>> =
            archive_entries(&version_zip(&folder, &version.id))
                .into_iter()
                .collect();
        let mut legacy = Sha256::new();
        legacy.update(
            serde_json::to_vec(&serde_json::json!({"directories": [], "rootFile": "main.tex"}))
                .unwrap(),
        );
        for name in &version.files {
            let bytes = &contents[name];
            legacy.update(format!(
                "{}:{}:{}:",
                name.encode_utf16().count(),
                name,
                bytes.len()
            ));
            legacy.update(bytes);
        }
        let mut v1 = version.clone();
        v1.digest = legacy
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        fs::write(
            folder
                .join(".refract-versions")
                .join(format!("{}.json", version.id)),
            serde_json::to_vec(&v1).unwrap(),
        )
        .unwrap();
        fs::write(folder.join("main.tex"), "Changed\n").unwrap();
        restore_version_file(root.path(), &project, &version.id, "main.tex").unwrap();
        assert_eq!(
            fs::read_to_string(folder.join("main.tex")).unwrap(),
            "Draft\n"
        );

        let zip_path = version_zip(&folder, &version.id);
        let mut entries = archive_entries(&zip_path);
        for (name, bytes) in &mut entries {
            if name == "😀.tex" {
                assert_eq!(bytes, b"Emoji\n");
                *bytes = b"Evil!\n".to_vec();
            }
        }
        write_archive(&zip_path, &entries);
        fs::write(folder.join("main.tex"), "Keep this edit\n").unwrap();
        let error = restore_version_file(root.path(), &project, &version.id, "main.tex")
            .err()
            .unwrap();
        assert!(
            error.to_string().contains(&version.id)
                && error.to_string().contains("digest mismatch"),
            "{error}"
        );
        assert_eq!(
            fs::read_to_string(folder.join("main.tex")).unwrap(),
            "Keep this edit\n"
        );
    }

    #[test]
    fn verifies_the_oldest_digest_without_layout_fields() {
        let (_root, folder, _, mut version) = integrity_fixture();
        let path = version_zip(&folder, &version.id);
        let mut entries = archive_entries(&path);
        let mut digest = Sha256::new();
        for (name, bytes) in &entries {
            digest.update(format!(
                "{}:{}:{}:",
                name.encode_utf16().count(),
                name,
                bytes.len()
            ));
            digest.update(bytes);
        }
        version.digest = digest
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        version.directories = None;
        version.root_file = None;
        fs::write(
            path.with_extension("json"),
            serde_json::to_vec(&version).unwrap(),
        )
        .unwrap();
        open_version(&folder, &version.id).unwrap();

        entries[0].1[0] ^= 1;
        write_archive(&path, &entries);
        assert!(open_version(&folder, &version.id).is_err());
    }

    #[test]
    fn restore_backup_replaces_a_corrupt_deduplicated_archive() {
        let (root, folder, project, version) = integrity_fixture();
        fs::write(version_zip(&folder, &version.id), b"corrupt").unwrap();

        let backup = snapshot_restore_backup(root.path(), &project).unwrap();
        assert_ne!(backup.id, version.id);
        assert_eq!(backup.digest, version.digest);
        assert!(open_version(&folder, &backup.id).is_ok());
        assert_eq!(
            fs::read(version_zip(&folder, &version.id)).unwrap(),
            b"corrupt"
        );
    }

    #[test]
    fn legacy_empty_digest_manifest_still_restores() {
        let (root, folder, project, version) = integrity_fixture();
        let mut legacy = version.clone();
        legacy.digest.clear();
        fs::write(
            folder
                .join(".refract-versions")
                .join(format!("{}.json", version.id)),
            serde_json::to_vec(&legacy).unwrap(),
        )
        .unwrap();
        fs::write(folder.join("main.tex"), "Changed\n").unwrap();

        restore_version_file(root.path(), &project, &version.id, "main.tex").unwrap();
        assert_eq!(
            fs::read_to_string(folder.join("main.tex")).unwrap(),
            "Draft\n"
        );
    }

    fn retention_project(count: usize) -> (tempfile::TempDir, PathBuf, Project, Vec<Version>) {
        let root = tempfile::tempdir().unwrap();
        let id = "b3b9ffb5-13c0-4d22-b427-54520347684a";
        // Retention deletions re-verify canonical paths (like restore
        // cleanup), so fixtures use the canonical folder production
        // paths use.
        let folder = root.path().canonicalize().unwrap().join(id);
        fs::create_dir(&folder).unwrap();
        fs::write(
            folder.join(".refract.json"),
            serde_json::json!({"id": id, "name": "Paper"}).to_string(),
        )
        .unwrap();
        let project = list_projects(root.path()).unwrap().pop().unwrap();
        let mut versions = Vec::new();
        for index in 0..count {
            fs::write(folder.join("main.tex"), format!("content {index}\n")).unwrap();
            versions.push(snapshot_project(root.path(), &project).unwrap());
        }
        (root, folder, project, versions)
    }

    fn version_manifest(folder: &Path, version_id: &str) -> PathBuf {
        folder
            .join(".refract-versions")
            .join(format!("{version_id}.json"))
    }

    #[test]
    fn pruning_keeps_the_newest_versions_and_tolerates_a_missing_archive() {
        let (_root, folder, project, versions) = retention_project(6);
        // The oldest version's archive is already gone: pruning its
        // manifest must still succeed and count it as pruned.
        fs::remove_file(version_zip(&folder, &versions[0].id)).unwrap();

        let outcome = retention_pass(&folder, 3);

        assert_eq!(outcome.pruned_versions, 3);
        assert_eq!(outcome.removed_orphan_archives, 0);
        let listed = list_versions(_root.path(), &project).unwrap();
        assert_eq!(
            listed
                .iter()
                .map(|version| version.id.as_str())
                .collect::<Vec<_>>(),
            [&versions[5].id, &versions[4].id, &versions[3].id]
        );
        for pruned in &versions[..3] {
            assert!(!version_manifest(&folder, &pruned.id).exists());
            assert!(!version_zip(&folder, &pruned.id).exists());
        }
        for kept in &versions[3..] {
            assert!(open_version(&folder, &kept.id).is_ok());
        }
    }

    #[test]
    fn snapshot_publishing_prunes_to_the_newest_fifty_versions() {
        let limit = crate::retention::VERSION_HISTORY_LIMIT;
        let (root, folder, project, versions) = retention_project(limit + 3);

        let listed = list_versions(root.path(), &project).unwrap();
        assert_eq!(listed.len(), limit);
        assert_eq!(listed[0].id, versions.last().unwrap().id);
        for pruned in &versions[..3] {
            assert!(!version_manifest(&folder, &pruned.id).exists());
            assert!(!version_zip(&folder, &pruned.id).exists());
        }
    }

    #[test]
    fn deduplicated_snapshot_prunes_excess_accumulated_while_journal_blocked() {
        let limit = crate::retention::VERSION_HISTORY_LIMIT;
        let root = tempfile::tempdir().unwrap();
        let id = "b3b9ffb5-13c0-4d22-b427-54520347684a";
        let folder = root.path().canonicalize().unwrap().join(id);
        fs::create_dir(&folder).unwrap();
        fs::write(
            folder.join(".refract.json"),
            serde_json::json!({"id": id, "name": "Paper"}).to_string(),
        )
        .unwrap();
        let project = list_projects(root.path()).unwrap().pop().unwrap();
        // An active restore journal pauses retention while history grows
        // past the limit.
        let journal = folder.join(".refract-restore-journal.json");
        fs::write(&journal, "{}").unwrap();
        let mut latest = None;
        for index in 0..limit + 3 {
            fs::write(folder.join("main.tex"), format!("content {index}\n")).unwrap();
            latest = Some(snapshot_project(root.path(), &project).unwrap());
        }
        let latest = latest.unwrap();
        assert_eq!(
            list_versions(root.path(), &project).unwrap().len(),
            limit + 3
        );
        fs::remove_file(&journal).unwrap();
        let orphan_id = "66666666-6666-6666-6666-666666666666";
        let orphan = folder
            .join(".refract-versions")
            .join(format!("{orphan_id}.zip"));
        fs::write(&orphan, b"stale").unwrap();
        File::options()
            .write(true)
            .open(&orphan)
            .unwrap()
            .set_modified(SystemTime::now() - std::time::Duration::from_secs(3600))
            .unwrap();

        // Content is unchanged, so this snapshot deduplicates — yet it
        // must still prune the accumulated excess and collect the orphan.
        let (version, outcome) = snapshot_project_with_retention(root.path(), &project).unwrap();

        assert_eq!(version.id, latest.id);
        assert_eq!(outcome.pruned_versions, 3);
        assert_eq!(outcome.removed_orphan_archives, 1);
        assert_eq!(list_versions(root.path(), &project).unwrap().len(), limit);
        assert!(!orphan.exists());
    }

    #[test]
    fn cleanup_references_exempt_old_versions_and_an_active_journal_blocks_pruning() {
        let (_root, folder, _project, versions) = retention_project(6);
        // A retained cleanup stage still needs its target and
        // pre-restore versions; both are exempt from pruning.
        fs::write(
            folder.join(".refract-cleanup-33333333-3333-3333-3333-333333333333.json"),
            serde_json::json!({
                "recoveryId": versions[1].id,
                "stages": [{
                    "id": "11111111-1111-1111-1111-111111111111",
                    "owner": "22222222-2222-2222-2222-222222222222",
                    "targetId": versions[2].id,
                    "beforeId": versions[0].id,
                    "files": ["main.tex"],
                    "blockers": []
                }]
            })
            .to_string(),
        )
        .unwrap();

        let outcome = retention_pass(&folder, 3);

        // Only versions[1] is beyond the limit and unreferenced.
        assert_eq!(outcome.pruned_versions, 1);
        assert!(!version_manifest(&folder, &versions[1].id).exists());
        assert!(version_manifest(&folder, &versions[0].id).exists());
        assert!(version_manifest(&folder, &versions[2].id).exists());

        // With an active restore journal nothing is pruned at all, even
        // versions far beyond the limit.
        fs::write(
            folder.join(".refract-restore-journal.json"),
            serde_json::json!({
                "recoveryId": versions[3].id,
                "stages": [],
                "singleFile": {"file": "main.tex", "targetId": versions[2].id}
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(retention_pass(&folder, 1), RetentionOutcome::default());
        assert!(version_manifest(&folder, &versions[0].id).exists());
        assert!(version_manifest(&folder, &versions[2].id).exists());
    }

    #[test]
    fn journal_references_cover_the_rf036_journal_format() {
        let (_root, folder, _project, versions) = retention_project(4);
        fs::write(
            folder.join(".refract-restore-journal.json"),
            serde_json::json!({
                "recoveryId": versions[0].id,
                "stages": [{
                    "id": "11111111-1111-1111-1111-111111111111",
                    "owner": "22222222-2222-2222-2222-222222222222",
                    "targetId": versions[1].id,
                    "beforeId": versions[2].id,
                    "files": ["main.tex"],
                    "blockers": []
                }],
                "comments": {
                    "original": ".refract-restore-comments-original-44444444-4444-4444-4444-444444444444.json",
                    "staged": ".refract-restore-comments-staged-55555555-5555-5555-5555-555555555555.json"
                },
                "singleFile": {"file": "main.tex", "targetId": versions[3].id},
                "rollbackCommentPaths": ["main.tex"]
            })
            .to_string(),
        )
        .unwrap();

        let ids = restore_referenced_version_ids(&folder).unwrap();

        assert_eq!(
            ids,
            versions
                .iter()
                .map(|version| version.id.clone())
                .collect::<BTreeSet<_>>()
        );
    }

    #[test]
    fn orphan_gc_removes_only_stale_manifestless_archives() {
        let (root, folder, project, versions) = retention_project(2);
        let versions_dir = folder.join(".refract-versions");
        let backdate = |path: &Path, seconds: i64| {
            let file = File::options().write(true).open(path).unwrap();
            let stamp = if seconds >= 0 {
                SystemTime::now() + std::time::Duration::from_secs(seconds as u64)
            } else {
                SystemTime::now() - std::time::Duration::from_secs(seconds.unsigned_abs())
            };
            file.set_modified(stamp).unwrap();
        };

        let stale_id = "66666666-6666-6666-6666-666666666666";
        let stale = versions_dir.join(format!("{stale_id}.zip"));
        fs::write(&stale, b"stale orphan").unwrap();
        backdate(&stale, -3600);
        // Newer than the newest manifest: possibly a publish in flight.
        let fresh_id = "77777777-7777-7777-7777-777777777777";
        let fresh = versions_dir.join(format!("{fresh_id}.zip"));
        fs::write(&fresh, b"fresh orphan").unwrap();
        backdate(&fresh, 3600);
        // Older than the newest manifest but younger than the 60-second
        // grace: preserved for a concurrent publisher still in flight.
        let young_id = "12345678-1234-1234-1234-123456789abc";
        let young = versions_dir.join(format!("{young_id}.zip"));
        fs::write(&young, b"young orphan").unwrap();
        backdate(&young, -30);
        // Not snapshot archives at all: preserved whatever their age.
        let odd = versions_dir.join("notes.zip");
        fs::write(&odd, b"keep me").unwrap();
        backdate(&odd, -3600);
        let odd_dir = versions_dir.join("88888888-8888-8888-8888-888888888888.zip");
        fs::create_dir(&odd_dir).unwrap();

        let outcome = retention_pass(&folder, 50);

        assert_eq!(outcome.removed_orphan_archives, 1);
        assert!(!stale.exists());
        assert!(fresh.exists());
        assert!(young.exists());
        assert!(odd.exists());
        assert!(odd_dir.is_dir());
        let listed = list_versions(root.path(), &project).unwrap();
        assert_eq!(listed.len(), 2);
        assert!(open_version(&folder, &versions[0].id).is_ok());
    }

    #[test]
    fn orphan_gc_preserves_referenced_orphans_and_folders_without_manifests() {
        let (_root, folder, _project, _versions) = retention_project(1);
        let versions_dir = folder.join(".refract-versions");
        let referenced_id = "99999999-9999-9999-9999-999999999999";
        let referenced = versions_dir.join(format!("{referenced_id}.zip"));
        fs::write(&referenced, b"still needed").unwrap();
        File::options()
            .write(true)
            .open(&referenced)
            .unwrap()
            .set_modified(SystemTime::now() - std::time::Duration::from_secs(3600))
            .unwrap();
        fs::write(
            folder.join(".refract-cleanup-33333333-3333-3333-3333-333333333333.json"),
            serde_json::json!({
                "recoveryId": referenced_id,
                "stages": [{
                    "id": "11111111-1111-1111-1111-111111111111",
                    "owner": "22222222-2222-2222-2222-222222222222",
                    "targetId": referenced_id,
                    "beforeId": referenced_id,
                    "files": ["main.tex"],
                    "blockers": []
                }]
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(retention_pass(&folder, 50).removed_orphan_archives, 0);
        assert!(referenced.exists());

        // No manifests anywhere: the newest-manifest guard cannot pass,
        // so even a stale manifestless archive is preserved.
        let lonely_root = tempfile::tempdir().unwrap();
        let lonely = lonely_root.path().canonicalize().unwrap().join("lonely");
        let lonely_versions = lonely.join(".refract-versions");
        fs::create_dir_all(&lonely_versions).unwrap();
        let lonely_id = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
        let lonely_orphan = lonely_versions.join(format!("{lonely_id}.zip"));
        fs::write(&lonely_orphan, b"orphan").unwrap();
        assert_eq!(retention_pass(&lonely, 50), RetentionOutcome::default());
        assert!(lonely_orphan.exists());
    }

    #[test]
    fn aligns_repeated_lines_in_order_and_skips_large_alignment_matrices() {
        let diff = align_lines(Some("A\nB\nA"), Some("A\nA\nB"));
        assert_eq!(diff.previous.unwrap().changed_indices, [1]);
        assert_eq!(diff.current.unwrap().changed_indices, [2]);
        let long = "A\n".repeat(1001);
        let diff = align_lines(Some(&long), Some(&long));
        assert!(diff.skipped_alignment);
        assert_eq!(diff.current.unwrap().changed_indices.len(), 1002);
    }
}
