use crate::file_hash::{FileStamp, HashMemo, file_stamp};
use crate::project_entries::CreatedFolders;
use crate::{
    Project, ProjectEntry, comments, is_project_id, open_local_file, project_directory,
    read_local_file, read_project_entries, source_path, stage_file, valid_project_component,
};
use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeSet, HashSet},
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::SystemTime,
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

static SNAPSHOT_HASH_MEMO: LazyLock<Mutex<HashMemo>> =
    LazyLock::new(|| Mutex::new(HashMemo::with_capacity(1024)));

fn snapshot_hash_memo_insert(
    path: PathBuf,
    stamp: FileStamp,
    hash: [u8; 32],
    recorded_at: SystemTime,
) {
    if let Ok(mut memo) = SNAPSHOT_HASH_MEMO.lock() {
        memo.insert(path, stamp, hash, recorded_at);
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
    let stamp = file_stamp(&file).ok();
    if let Some(stamp) = &stamp
        && let Some(fingerprint) = SNAPSHOT_HASH_MEMO
            .lock()
            .ok()
            .and_then(|memo| memo.get(&path, stamp))
    {
        return Ok((stamp.size, sha256_hex(&fingerprint)));
    }
    // Timestamp the recording before the first read: a hash recorded
    // after a long read could cross the settling threshold even though
    // the read began inside the stamp's tick, when a same-tick edit to
    // bytes already read could still reproduce the stamp.
    let read_started_at = SystemTime::now();
    let (size, fingerprint) = copy_and_hash_bytes(&file, &mut io::sink())?;
    if let Some(stamp) = &stamp
        && stamp.size == size
        && file_stamp(&file).ok().as_ref() == Some(stamp)
        && open_local_file(folder, &path)
            .ok()
            .and_then(|reopened| file_stamp(&reopened).ok())
            .as_ref()
            == Some(stamp)
    {
        snapshot_hash_memo_insert(path, stamp.clone(), fingerprint, read_started_at);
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
mod tests;
