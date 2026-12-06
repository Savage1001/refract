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
use restore_stage::RestoreJournal;
pub use restore_stage::retry_retained_restore_stages;

const MANIFEST_LIMIT: usize = 4 * 1024 * 1024;
const COMPARISON_LIMIT: u64 = 100_000;
const LINE_ALIGNMENT_LIMIT: usize = 1_000_000;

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
        return snapshot_project(projects_dir, project).map(|_| ());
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
    if let Err(error) = snapshot_project(projects_dir, project) {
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
    let path = versions_dir.join(format!("{version_id}.zip"));
    if !path.symlink_metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid version archive",
        ));
    }
    let mut archive = ZipArchive::new(open_local_file(&versions_dir, &path)?)
        .map_err(|error| integrity_error(version_id, format!("invalid archive: {error}")))?;
    verify_version_archive(&version, &mut archive)?;
    Ok((version, archive))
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
    if format!("{:x}", legacy.finalize()) != version.digest {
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
    Ok(format!("{:x}", digest.finalize()) == version.digest)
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

pub fn snapshot_project(projects_dir: &Path, project: &Project) -> io::Result<Version> {
    snapshot_project_inner(projects_dir, project, false)
}

fn snapshot_restore_backup(projects_dir: &Path, project: &Project) -> io::Result<Version> {
    snapshot_project_inner(projects_dir, project, true)
}

fn snapshot_project_inner(
    projects_dir: &Path,
    project: &Project,
    verify_existing: bool,
) -> io::Result<Version> {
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
        let file = open_local_file(&folder, &source_path(&folder, name)?)?;
        let fingerprint = copy_and_hash(file, &mut io::sink())?;
        digest.update(serde_json::to_vec(&(name, fingerprint.0, &fingerprint.1))?);
        fingerprints.push(fingerprint);
    }
    let digest = format!("{:x}", digest.finalize());
    if let Some(latest) = versions.first().filter(|latest| latest.digest == digest)
        && version_folder(&folder, false)?
            .join(format!("{}.zip", latest.id))
            .symlink_metadata()
            .is_ok_and(|info| info.is_file())
        && (!verify_existing || open_version(&folder, &latest.id).is_ok())
    {
        return Ok(latest.clone());
    }
    let sequence = versions
        .first()
        .map_or(0, |latest| latest.sequence)
        .checked_add(1)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Invalid version sequence"))?;
    let versions_dir = version_folder(&folder, true)?;
    let mut archive = tempfile::Builder::new()
        .prefix(".refract-version-")
        .tempfile_in(&versions_dir)?;
    let mut zip = ZipWriter::new(archive.as_file_mut());
    for (name, expected) in tree.files.iter().zip(fingerprints) {
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .compression_level(Some(3))
            .large_file(expected.0 >= u64::from(u32::MAX));
        zip.start_file(name.as_str(), options)
            .map_err(io::Error::other)?;
        let file = open_local_file(&folder, &source_path(&folder, name)?)?;
        if copy_and_hash(file, &mut zip)? != expected {
            return Err(project_changed());
        }
    }
    zip.finish().map_err(io::Error::other)?;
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
    Ok(version)
}

fn project_changed() -> io::Error {
    io::Error::new(
        io::ErrorKind::Interrupted,
        "Project files changed while a version was being captured",
    )
}

fn copy_and_hash(mut input: impl Read, output: &mut impl Write) -> io::Result<(u64, String)> {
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
    Ok((size, format!("{:x}", digest.finalize())))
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
            zip.start_file(
                name.as_str(),
                SimpleFileOptions::default().compression_method(CompressionMethod::Deflated),
            )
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
                .start_file(
                    name.as_str(),
                    SimpleFileOptions::default().compression_method(CompressionMethod::Deflated),
                )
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
        v1.digest = format!("{:x}", legacy.finalize());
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
        version.digest = format!("{:x}", digest.finalize());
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
