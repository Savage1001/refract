use super::{
    Project, Version, VersionTree, comments, copy_and_hash, lock_version_writes, open_local_file,
    open_restore_target, open_version, project_directory, read_anchor_text, read_local_file,
    restore_stage::{RestoreJournal, checked_info},
    snapshot_restore_backup, source_path, stage_file, valid_project_component, valid_version_path,
    version_file,
};
use crate::{MAX_PROJECT_FILE_DEPTH, METADATA_LIMIT};
use serde_json::Value;
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fs::{self, File, Metadata},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;
use zip::ZipArchive;

pub struct ProjectRestore {
    pub project: Project,
    pub cleanup_pending: usize,
    pub comment_warning: Option<String>,
    /// True when startup recovery undid an interrupted whole-project
    /// restore by rolling the live tree back to the recovery version.
    pub rolled_back: bool,
}

pub fn restore_project_version(
    projects_dir: &Path,
    project: &Project,
    version_id: &str,
) -> io::Result<ProjectRestore> {
    let _write = lock_version_writes()?;
    let folder = project_directory(projects_dir, project)?;
    let mut target = ArchivedProject::open(&folder, version_id)?;
    let current = read_metadata(&folder)?.1;
    let before = snapshot_restore_backup(projects_dir, &current)?;
    let comments = prepare_comments(&folder, &mut target)?;
    // Finish all fallible preparation before publishing the journal, so a
    // failure here cannot leave a rollback armed for a restore that never
    // started. Paths whose live (pre-restore) content differs from the
    // target are the only ones whose anchors can be stale after the
    // restore, so only they are orphan-marked if the comment persist fails.
    let mut changed_paths = BTreeSet::new();
    let mut journaled_comments = None;
    if let Some((original, staged)) = &comments {
        let mut bytes = Vec::new();
        staged.reopen()?.read_to_end(&mut bytes)?;
        changed_paths = paths_changed_from_version(&folder, &target.version.id)?;
        journaled_comments = Some(RestoreJournal::write_comment_copies(
            &folder, original, &bytes,
        )?);
    }
    let mut journal =
        RestoreJournal::create_with(&folder, before.id.clone(), None, journaled_comments)?;
    let mut restored =
        complete_restore(projects_dir, &folder, &before, target, &mut journal, false)?;
    if let Some((original, staged)) = comments {
        let update = comments::read_comments_file(&folder).and_then(|current| {
            if current.as_deref() != Some(original.as_slice()) {
                return Err(io::Error::other("Comments changed during restore."));
            }
            staged
                .persist(folder.join(".refract-comments.json"))
                .map(|_| ())
                .map_err(|error| error.error)
        });
        match update {
            Ok(()) => {
                restored.cleanup_pending = journal.finish(&folder)?;
            }
            Err(error) => match orphan_live_comment_files(&folder, &changed_paths) {
                Ok(()) => {
                    restored.comment_warning = Some(format!(
                        "{error}. Anchors for the restored files were marked unavailable."
                    ));
                    restored.cleanup_pending = journal.finish(&folder)?;
                }
                Err(_) => {
                    restored.comment_warning = Some(format!(
                        "{error}. Recovery version {} will be settled on next open.",
                        journal.recovery_id()
                    ));
                }
            },
        }
    }
    Ok(restored)
}

pub fn recover_project_restore(
    projects_dir: &Path,
    project: &Project,
) -> io::Result<Option<ProjectRestore>> {
    let _write = lock_version_writes()?;
    let folder = project_directory(projects_dir, project)?;
    let Some(mut journal) = RestoreJournal::read(&folder)? else {
        return Ok(None);
    };
    if journal.single_file().is_some() {
        return recover_single_file_restore(projects_dir, &folder, &mut journal).map(Some);
    }
    let target = ArchivedProject::open(&folder, journal.recovery_id())?;
    let comment_recovery = if let Some((original, staged)) = journal.read_comments(&folder)? {
        // Validate the copies and remember affected paths before changing
        // any files. A retry may find that some paths already rolled back.
        comments::commented_files(&original)?;
        comments::commented_files(&staged)?;
        let affected = paths_changed_from_version(&folder, journal.recovery_id())?;
        let affected = journal
            .record_rollback_comment_paths(&folder, affected)?
            .clone();
        Some((original, staged, affected))
    } else {
        None
    };
    let current = read_metadata(&folder)?.1;
    let before = snapshot_restore_backup(projects_dir, &current)?;
    let mut restored =
        complete_restore(projects_dir, &folder, &before, target, &mut journal, true)?;
    if let Some((original, staged, affected)) = comment_recovery {
        restored.comment_warning =
            settle_journaled_comments(&folder, &original, &staged, false, &affected)?;
        restored.cleanup_pending = journal.finish(&folder)?;
    }
    Ok(Some(restored))
}

pub struct StartupRecovery {
    pub projects: Vec<Project>,
    pub warnings: Vec<String>,
}

/// Settle every project's interrupted restore without letting one bad
/// journal block the library. Failures and rollbacks are reported as
/// warnings for the caller to surface.
pub fn recover_startup_projects(
    projects_dir: &Path,
    mut projects: Vec<Project>,
) -> StartupRecovery {
    let mut warnings = Vec::new();
    for project in &mut projects {
        match recover_project_restore(projects_dir, project) {
            Ok(Some(recovered)) => {
                let name = project.name.clone();
                *project = recovered.project;
                let mut warning = if recovered.rolled_back {
                    format!(
                        "\"{name}\" was rolled back to the recovery version taken before an interrupted restore."
                    )
                } else {
                    format!("An interrupted restore in \"{name}\" was finished during startup.")
                };
                if let Some(comment_warning) = recovered.comment_warning {
                    warning.push(' ');
                    warning.push_str(&comment_warning);
                }
                if recovered.cleanup_pending != 0 {
                    warning.push_str(" Temporary restore data remains in the project.");
                }
                warnings.push(warning);
            }
            Ok(None) => {}
            Err(error) => warnings.push(format!(
                "Couldn't finish recovering the interrupted restore in \"{}\": {error}",
                project.name
            )),
        }
    }
    StartupRecovery { projects, warnings }
}

fn complete_restore(
    projects_dir: &Path,
    folder: &Path,
    before: &Version,
    mut target: ArchivedProject,
    journal: &mut RestoreJournal,
    recovering: bool,
) -> io::Result<ProjectRestore> {
    let mut modified = false;
    let apply = target
        .apply(folder, before, journal, &mut modified)
        .and_then(|project| {
            snapshot_restore_backup(projects_dir, &project)?;
            Ok(project)
        });
    match apply {
        Ok(project) => {
            // Keep the journal until the caller has settled the comments.
            let cleanup_pending = if journal.comments_pending() {
                0
            } else {
                journal.finish(folder)?
            };
            Ok(ProjectRestore {
                project,
                cleanup_pending,
                comment_warning: None,
                rolled_back: recovering,
            })
        }
        Err(error) if recovering => Err(error),
        Err(error) => {
            let recovery_id = journal.recovery_id().to_owned();
            if modified {
                let rollback = (|| {
                    let current = read_metadata(folder)?.1;
                    let partial = snapshot_restore_backup(projects_dir, &current)?;
                    let mut recovery = ArchivedProject::open(folder, &recovery_id)?;
                    let mut rolled_back = false;
                    let recovered = recovery.apply(folder, &partial, journal, &mut rolled_back)?;
                    snapshot_restore_backup(projects_dir, &recovered)?;
                    Ok::<_, io::Error>(())
                })();
                if let Err(rollback) = rollback {
                    return Err(io::Error::other(format!(
                        "Restore failed: {error}. Recovery also failed: {rollback}. Recovery version: {recovery_id}"
                    )));
                }
            }
            journal.finish(folder)?;
            if modified {
                Err(io::Error::other(format!(
                    "Restore failed and the previous project was recovered: {error}"
                )))
            } else {
                Err(error)
            }
        }
    }
}

/// Project paths whose live content differs from the given version: paths
/// added, removed, renamed (including case-only), or with changed content.
/// Both spellings of a renamed path are included.
fn paths_changed_from_version(folder: &Path, version_id: &str) -> io::Result<BTreeSet<String>> {
    let (version, mut archive) = open_version(folder, version_id)?;
    let tree = VersionTree::from_project(folder)?;
    let mut versioned: HashMap<String, (String, String)> = HashMap::new();
    for name in &version.files {
        let normalized = name.replace('\\', "/");
        if versioned
            .insert(normalized.to_lowercase(), (normalized, name.clone()))
            .is_some()
        {
            return Err(invalid_layout());
        }
    }
    let mut live: HashMap<String, String> = HashMap::new();
    for name in &tree.files {
        live.insert(name.to_lowercase(), name.clone());
    }
    let mut affected = BTreeSet::new();
    for (lower, (name, archive_name)) in &versioned {
        match live.get(lower) {
            None => {
                affected.insert(name.clone());
            }
            Some(live_name) if live_name != name => {
                affected.insert(name.clone());
                affected.insert(live_name.clone());
            }
            Some(live_name) => {
                let expected = copy_archive_file(&mut archive, archive_name, &mut io::sink())?;
                let actual = open_restore_target(folder, live_name)?
                    .map(|target| copy_and_hash(target, &mut io::sink()))
                    .transpose()?;
                if actual.as_ref() != Some(&expected) {
                    affected.insert(name.clone());
                }
            }
        }
    }
    for (lower, live_name) in &live {
        if !versioned.contains_key(lower) {
            affected.insert(live_name.clone());
        }
    }
    Ok(affected)
}

/// Bring the live comments file to the side of the journaled pair that
/// matches the files now on disk: forward to the staged remap when the
/// restore is being finished, back to the original when it is rolled back.
/// Live comments matching neither are externally changed, so their anchors
/// for the affected files are marked unavailable instead of left attached.
fn settle_journaled_comments(
    folder: &Path,
    original: &[u8],
    staged: &[u8],
    forward: bool,
    orphan_files: &BTreeSet<String>,
) -> io::Result<Option<String>> {
    let (previous, desired) = if forward {
        (original, staged)
    } else {
        (staged, original)
    };
    let Some(live) = comments::read_comments_file(folder)? else {
        return Ok(None);
    };
    if live.as_slice() == desired {
        return Ok(None);
    }
    if live.as_slice() == previous {
        persist_comment_bytes(folder, Some(&live), desired)?;
        return Ok(None);
    }
    orphan_live_comment_files(folder, orphan_files)?;
    Ok(Some(
        "Comment anchors that did not match the recovered files were marked unavailable."
            .to_owned(),
    ))
}

fn persist_comment_bytes(
    folder: &Path,
    expected_live: Option<&[u8]>,
    bytes: &[u8],
) -> io::Result<()> {
    let comment_path = folder.join(".refract-comments.json");
    if comments::read_comments_file(folder)?.as_deref() != expected_live {
        return Err(io::Error::other("Comments changed during restore."));
    }
    stage_file(&comment_path, bytes)?
        .persist(comment_path)
        .map(|_| ())
        .map_err(|error| error.error)
}

pub(super) fn orphan_live_comment_files(folder: &Path, files: &BTreeSet<String>) -> io::Result<()> {
    let Some(mut current) = comments::read_comments_file(folder)? else {
        return Ok(());
    };
    let original = current.clone();
    for file in files {
        if let Some(updated) = comments::orphan_file_anchors(&current, file)? {
            current = updated;
        }
    }
    if current != original {
        persist_comment_bytes(folder, Some(&original), &current)?;
    }
    Ok(())
}

fn recover_single_file_restore(
    projects_dir: &Path,
    folder: &Path,
    journal: &mut RestoreJournal,
) -> io::Result<ProjectRestore> {
    let (file, target_id) = journal.single_file().expect("single-file journal");
    let after = version_fingerprint(folder, &target_id, &file)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "File not found in version"))?;
    let before = version_fingerprint(folder, journal.recovery_id(), &file)?;
    let live = open_restore_target(folder, &file)?
        .map(|target| copy_and_hash(target, &mut io::sink()))
        .transpose()?;
    let orphan_files = BTreeSet::from([file.clone()]);
    let (comment_warning, rolled_back) = if live.as_ref() == Some(&after) {
        let warning = match journal.read_comments(folder)? {
            Some((original, staged)) => {
                settle_journaled_comments(folder, &original, &staged, true, &orphan_files)?
            }
            None => None,
        };
        snapshot_restore_backup(projects_dir, &read_metadata(folder)?.1)?;
        (warning, false)
    } else if live == before {
        let warning = match journal.read_comments(folder)? {
            Some((original, staged)) => {
                settle_journaled_comments(folder, &original, &staged, false, &orphan_files)?
            }
            None => None,
        };
        // The file being already in place is a settled interruption, not a
        // whole-project rollback; `rolled_back` is reserved for the latter.
        (warning, false)
    } else {
        // The file is neither the restored nor the recovered content (for
        // example it was edited after the interruption). Leave it alone,
        // but do not leave anchors attached to coordinates from another
        // version of the file.
        let warning = match comments::read_comments_file(folder)? {
            Some(bytes) if comments::has_attached_anchors(&bytes, &file)? => {
                orphan_live_comment_files(folder, &orphan_files)?;
                Some("Comment anchors for the interrupted file were marked unavailable.".to_owned())
            }
            _ => None,
        };
        (warning, false)
    };
    Ok(ProjectRestore {
        project: read_metadata(folder)?.1,
        cleanup_pending: journal.finish(folder)?,
        comment_warning,
        rolled_back,
    })
}

fn version_fingerprint(
    folder: &Path,
    version_id: &str,
    file: &str,
) -> io::Result<Option<(u64, String)>> {
    let (version, mut archive) = open_version(folder, version_id)?;
    if !version.files.iter().any(|name| name == file) {
        return Ok(None);
    }
    let entry = version_file(&mut archive, file)?;
    let size = entry.size();
    let fingerprint = copy_and_hash(entry.take(size.saturating_add(1)), &mut io::sink())?;
    if fingerprint.0 != size {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Version archive entry has an invalid size",
        ));
    }
    Ok(Some(fingerprint))
}

struct ArchivedProject {
    version: Version,
    archive: ZipArchive<File>,
    files: HashMap<String, String>,
    directories: BTreeSet<String>,
}

impl ArchivedProject {
    fn open(folder: &Path, id: &str) -> io::Result<Self> {
        let (version, archive) = open_version(folder, id)?;
        let mut files = HashMap::new();
        let mut directories = BTreeSet::new();
        let mut seen = HashSet::new();
        for name in &version.files {
            let path = normalized_path(name)?;
            if !seen.insert(path.to_lowercase()) {
                return Err(invalid_layout());
            }
            files.insert(path.to_lowercase(), name.clone());
            add_parents(&mut directories, &path);
        }
        for name in version.directories.iter().flatten() {
            let path = normalized_path(name)?;
            add_parents(&mut directories, &path);
            directories.insert(path);
        }
        for path in &directories {
            if !seen.insert(path.to_lowercase()) {
                return Err(invalid_layout());
            }
        }
        Ok(Self {
            version,
            archive,
            files,
            directories,
        })
    }

    fn apply(
        &mut self,
        folder: &Path,
        before: &Version,
        journal: &mut RestoreJournal,
        modified: &mut bool,
    ) -> io::Result<Project> {
        let (metadata, current) = read_metadata(folder)?;
        if before.root_file.as_deref() != Some(current.root_file()) {
            return Err(restore_conflict());
        }
        let next_metadata = restored_metadata(&metadata, &current, &self.version)?;
        let metadata_path = folder.join(".refract.json");
        let mut next = serde_json::from_slice::<Project>(&next_metadata)?;
        next.refresh_derived();
        let staged_metadata = stage_file(&metadata_path, &next_metadata)?;
        let tree = VersionTree::from_project(folder)?;
        let blockers = self.blockers(folder)?;
        let stage = journal.stage(
            folder,
            self.version.id.clone(),
            before.id.clone(),
            self.version.files.clone(),
            blockers.iter().cloned().collect(),
        )?;
        let mut staged = Vec::with_capacity(self.version.files.len());
        for (index, name) in self.version.files.iter().enumerate() {
            let mut output = File::create_new(stage.join(index.to_string()))?;
            staged.push(copy_archive_file(&mut self.archive, name, &mut output)?);
            output.sync_all()?;
        }

        let originals = verify_backup(folder, before, &tree)?;
        if VersionTree::from_project(folder)? != tree || read_metadata(folder)?.0 != metadata {
            return Err(restore_conflict());
        }
        let desired_files: HashSet<_> = self
            .version
            .files
            .iter()
            .map(|name| name.replace('\\', "/"))
            .collect();
        for (index, blocker) in blockers.iter().enumerate() {
            let path = folder.join(blocker);
            let info = checked_info(&path)?;
            if info.is_dir() {
                ensure_visible_directory(&path, info, path_depth(blocker))?;
            }
            fs::rename(
                path,
                stage.join(format!("blocked-{}", self.version.files.len() + index)),
            )?;
            *modified = true;
        }
        // Remove obsolete spellings before writing the restored names. On a
        // case-insensitive volume they may identify the same files or folders.
        for name in &tree.files {
            if desired_files.contains(name) || covered_by(&blockers, name) {
                continue;
            }
            let path = folder.join(name);
            if !checked_info(&path)?.is_file() {
                return Err(restore_conflict());
            }
            fs::remove_file(path)?;
            *modified = true;
        }
        if self.version.directories.is_some() {
            for name in tree.directories.iter().rev() {
                if self.directories.contains(name) || covered_by(&blockers, name) {
                    continue;
                }
                let path = folder.join(name);
                if !checked_info(&path)?.is_dir() {
                    return Err(restore_conflict());
                }
                match fs::remove_dir(path) {
                    Ok(()) => *modified = true,
                    Err(error) if error.kind() == io::ErrorKind::DirectoryNotEmpty => {}
                    Err(error) => return Err(error),
                }
            }
        }
        for name in &self.directories {
            let path = folder.join(name);
            match existing_target(folder, name)? {
                Some((_, info)) if info.is_dir() => {}
                None => {
                    fs::create_dir(path)?;
                    *modified = true;
                }
                _ => return Err(restore_conflict()),
            }
        }
        for (index, (name, fingerprint)) in self.version.files.iter().zip(staged).enumerate() {
            let name = normalized_path(name)?;
            let path = folder.join(&name);
            let existing = existing_target(folder, &name)?;
            if existing.as_ref().is_some_and(|(_, info)| !info.is_file()) {
                return Err(restore_conflict());
            }
            if existing.is_some() && originals.get(name.as_str()) == Some(&fingerprint) {
                continue;
            }
            fs::rename(stage.join(index.to_string()), path)?;
            *modified = true;
        }
        if metadata != next_metadata {
            staged_metadata
                .persist(metadata_path)
                .map_err(|error| error.error)?;
            *modified = true;
        }
        Ok(next)
    }

    fn blockers(&self, folder: &Path) -> io::Result<BTreeSet<String>> {
        let mut blockers = BTreeSet::new();
        let mut blocked_targets = BTreeSet::new();
        for directory in &self.directories {
            if covered_by(&blocked_targets, directory) {
                continue;
            }
            let Some((path, info)) = existing_target(folder, directory)? else {
                continue;
            };
            let spelling = relative_spelling(folder, &path)?;
            if info.is_dir() && spelling == *directory {
                continue;
            }
            if info.is_dir() {
                ensure_visible_directory(&path, info, path_depth(&spelling))?;
            } else if !info.is_file() {
                return Err(invalid_layout());
            }
            blockers.insert(spelling);
            blocked_targets.insert(directory.clone());
        }
        for name in &self.version.files {
            let name = normalized_path(name)?;
            if covered_by(&blocked_targets, &name) {
                continue;
            }
            if let Some((path, info)) = existing_target(folder, &name)?
                && !info.is_file()
            {
                ensure_visible_directory(&path, info, path_depth(&name))?;
                blockers.insert(relative_spelling(folder, &path)?);
            }
        }
        Ok(blockers)
    }
}

fn add_parents(paths: &mut BTreeSet<String>, name: &str) {
    paths.extend(
        name.match_indices('/')
            .map(|(index, _)| name[..index].to_owned()),
    );
}

fn covered_by(paths: &BTreeSet<String>, name: &str) -> bool {
    paths.contains(name)
        || name
            .match_indices('/')
            .any(|(index, _)| paths.contains(&name[..index]))
}

fn path_depth(name: &str) -> usize {
    if name.is_empty() {
        0
    } else {
        name.split('/').count()
    }
}

fn normalized_path(name: &str) -> io::Result<String> {
    if !valid_version_path(name) {
        return Err(invalid_layout());
    }
    Ok(name.replace('\\', "/"))
}

fn existing_target(folder: &Path, name: &str) -> io::Result<Option<(PathBuf, Metadata)>> {
    let path = match source_path(folder, name) {
        Ok(path) => path.canonicalize()?,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    if !path.starts_with(folder) {
        return Err(invalid_layout());
    }
    let metadata = checked_info(&path)?;
    Ok(Some((path, metadata)))
}

fn relative_spelling(folder: &Path, path: &Path) -> io::Result<String> {
    let name = path
        .strip_prefix(folder)
        .ok()
        .and_then(Path::to_str)
        .ok_or_else(invalid_layout)?;
    normalized_path(name)
}

fn ensure_visible_directory(dir: &Path, info: Metadata, base_depth: usize) -> io::Result<()> {
    let mut pending = vec![(dir.to_path_buf(), info, base_depth)];
    while let Some((dir, info, depth)) = pending.pop() {
        if !info.is_dir() {
            return Err(invalid_layout());
        }
        if depth > MAX_PROJECT_FILE_DEPTH {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Folder is nested too deeply",
            ));
        }
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if !entry
                .file_name()
                .to_str()
                .is_some_and(valid_project_component)
            {
                return Err(io::Error::other(
                    "Hidden data prevents replacing a project folder.",
                ));
            }
            if depth == MAX_PROJECT_FILE_DEPTH {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Folder is nested too deeply",
                ));
            }
            let path = entry.path();
            let info = checked_info(&path)?;
            if !info.is_file() {
                pending.push((path, info, depth + 1));
            }
        }
    }
    Ok(())
}

type Fingerprint = (u64, String);

fn copy_archive_file(
    archive: &mut ZipArchive<File>,
    name: &str,
    output: &mut impl Write,
) -> io::Result<Fingerprint> {
    let entry = version_file(archive, name)?;
    let size = entry.size();
    let actual = copy_and_hash(entry.take(size.saturating_add(1)), output)?;
    if actual.0 != size {
        return Err(invalid_layout());
    }
    Ok(actual)
}

fn verify_backup<'a>(
    folder: &Path,
    before: &Version,
    current: &'a VersionTree,
) -> io::Result<HashMap<&'a str, Fingerprint>> {
    if before.files != current.files || before.directories.as_ref() != Some(&current.directories) {
        return Err(restore_conflict());
    }
    let (_, mut archive) = open_version(folder, &before.id)?;
    let mut originals = HashMap::new();
    for name in &current.files {
        let path = source_path(folder, name)?;
        checked_info(&path)?;
        let bytes = copy_and_hash(open_local_file(folder, &path)?, &mut io::sink())?;
        if bytes != copy_archive_file(&mut archive, name, &mut io::sink())? {
            return Err(restore_conflict());
        }
        originals.insert(name.as_str(), bytes);
    }
    Ok(originals)
}

fn read_metadata(folder: &Path) -> io::Result<(Vec<u8>, Project)> {
    let path = folder.join(".refract.json");
    if !checked_info(&path)?.is_file() {
        return Err(invalid_layout());
    }
    let bytes = read_local_file(folder, &path, METADATA_LIMIT)?;
    let mut project: Project = serde_json::from_slice(&bytes)?;
    project.refresh_derived();
    if folder.file_name().and_then(|name| name.to_str()) != Some(project.id.as_str()) {
        return Err(invalid_layout());
    }
    Ok((bytes, project))
}

fn restored_metadata(bytes: &[u8], project: &Project, version: &Version) -> io::Result<Vec<u8>> {
    let root = version
        .root_file
        .as_deref()
        .filter(|name| !name.is_empty())
        .or_else(|| {
            if version.files.iter().any(|file| file == project.root_file()) {
                return None;
            }
            version
                .files
                .iter()
                .find(|file| file.as_str() == "main.tex")
                .or_else(|| {
                    version
                        .files
                        .iter()
                        .find(|file| file.to_ascii_lowercase().ends_with(".tex"))
                })
                .map(String::as_str)
        });
    let Some(root) = root else {
        return Ok(bytes.to_vec());
    };
    let mut fields: serde_json::Map<String, Value> = serde_json::from_slice(bytes)?;
    if fields.get("rootFile").and_then(Value::as_str) == Some(root) {
        return Ok(bytes.to_vec());
    }
    fields.insert("rootFile".into(), Value::String(root.into()));
    let encoded = serde_json::to_vec_pretty(&fields)?;
    if encoded.len() > METADATA_LIMIT {
        return Err(invalid_layout());
    }
    Ok(encoded)
}

fn prepare_comments(
    folder: &Path,
    target: &mut ArchivedProject,
) -> io::Result<Option<(Vec<u8>, NamedTempFile)>> {
    let Some(original) = comments::read_comments_file(folder)? else {
        return Ok(None);
    };
    let mut updates = None;
    let mut remapped = HashMap::new();
    for (name, has_anchor) in comments::commented_files(&original)? {
        if !valid_version_path(&name) {
            continue;
        }
        let normalized = normalized_path(&name)?;
        let mut archive_path = target.files.get(&normalized.to_lowercase());
        if !has_anchor && archive_path.is_none_or(|path| path == &name) {
            continue;
        }
        let current = existing_target(folder, &name)?.filter(|(_, info)| info.is_file());
        if let Some(path) = archive_path {
            let restored = normalized_path(path)?;
            if normalized != restored {
                let aliases_current = if let Some((current, _)) = &current {
                    existing_target(folder, &restored)?
                        .is_some_and(|(candidate, _)| &candidate == current)
                } else {
                    false
                };
                if !aliases_current {
                    archive_path = None;
                }
            }
            if archive_path.is_some() && restored != name {
                remapped.insert(name.clone(), restored);
            }
        }
        if !has_anchor {
            continue;
        }
        let current = if let Some((path, _)) = current {
            read_anchor_text(open_local_file(folder, &path)?)?
        } else {
            None
        };
        let next = if let Some(path) = archive_path {
            let mut data = Vec::new();
            copy_archive_file(&mut target.archive, path, &mut data)?;
            if data.contains(&0) {
                None
            } else {
                String::from_utf8(data).ok()
            }
        } else {
            None
        };
        if let Some(updated) = comments::plan_edit(
            updates.as_deref().unwrap_or(&original),
            &name,
            current.as_deref(),
            next.as_deref(),
        )? {
            updates = Some(updated);
        }
    }
    if !remapped.is_empty()
        && let Some(updated) =
            comments::remap_files(updates.as_deref().unwrap_or(&original), |file| {
                remapped.get(file).cloned()
            })?
    {
        updates = Some(updated);
    }
    updates
        .map(|bytes| {
            stage_file(&folder.join(".refract-comments.json"), &bytes).map(|file| (original, file))
        })
        .transpose()
}

fn invalid_layout() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Invalid project layout for restore",
    )
}

fn restore_conflict() -> io::Error {
    io::Error::new(
        io::ErrorKind::Interrupted,
        "The project changed during restore.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::versions::snapshot_project;
    use crate::{list_projects, versions::list_versions};
    use std::path::PathBuf;

    const ID: &str = "b3b9ffb5-13c0-4d22-b427-54520347684a";

    struct Fixture {
        root: tempfile::TempDir,
        folder: PathBuf,
        initial: Version,
        current: Project,
    }

    fn changed_project() -> Fixture {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join(ID)).unwrap();
        let folder = root.path().canonicalize().unwrap().join(ID);
        let metadata = serde_json::json!({"id": ID, "name": "Paper", "rootFile": "main.tex", "engine": "xelatex"});
        fs::write(folder.join(".refract.json"), metadata.to_string()).unwrap();
        fs::write(folder.join("main.tex"), "The result.\n").unwrap();
        fs::write(folder.join("item"), [0, 255, 1]).unwrap();
        fs::create_dir_all(folder.join("sections/empty")).unwrap();
        let current = list_projects(root.path()).unwrap().pop().unwrap();
        let initial = snapshot_project(root.path(), &current).unwrap();
        let mut metadata = metadata;
        metadata["rootFile"] = "paper.tex".into();
        fs::write(folder.join(".refract.json"), metadata.to_string()).unwrap();
        fs::write(folder.join("main.tex"), "Draft\nThe result.\n").unwrap();
        fs::write(folder.join("paper.tex"), "New root\n").unwrap();
        fs::remove_file(folder.join("item")).unwrap();
        fs::create_dir(folder.join("item")).unwrap();
        fs::write(folder.join("item/part.tex"), "New nested file").unwrap();
        fs::remove_dir(folder.join("sections/empty")).unwrap();
        fs::create_dir(folder.join("sections/new")).unwrap();
        fs::write(folder.join(".unrelated"), "Keep").unwrap();
        let current = read_metadata(&folder).unwrap().1;
        Fixture {
            root,
            folder,
            initial,
            current,
        }
    }

    #[test]
    fn restores_files_empty_folders_root_metadata_and_comment_anchors() {
        let fixture = changed_project();
        let comments_path = fixture.folder.join(".refract-comments.json");
        fs::write(&comments_path, serde_json::json!([{
            "id": "comment", "file": "main.tex", "quote": "result", "text": "Verify",
            "anchor": {"start": 10, "end": 16, "prefix": "Draft\nThe ", "suffix": ".\n", "sourceHash": "", "status": "attached"}
        }]).to_string()).unwrap();
        let restored =
            restore_project_version(fixture.root.path(), &fixture.current, &fixture.initial.id)
                .unwrap();
        assert_eq!(restored.project.root_file(), "main.tex");
        assert_eq!(restored.cleanup_pending, 0);
        assert!(restored.comment_warning.is_none());
        assert_eq!(fs::read(fixture.folder.join("item")).unwrap(), [0, 255, 1]);
        assert!(!fixture.folder.join("paper.tex").exists());
        assert!(!fixture.folder.join("sections/new").exists());
        assert!(fixture.folder.join("sections/empty").is_dir());
        assert_eq!(
            fs::read_to_string(fixture.folder.join(".unrelated")).unwrap(),
            "Keep"
        );
        let metadata: Value =
            serde_json::from_slice(&read_metadata(&fixture.folder).unwrap().0).unwrap();
        assert_eq!(metadata["engine"], "xelatex");
        let comments: Value = serde_json::from_slice(&fs::read(comments_path).unwrap()).unwrap();
        assert_eq!(comments[0]["anchor"]["start"], 4);
        let history = list_versions(fixture.root.path(), &restored.project).unwrap();
        assert_eq!(history.len(), 3);
        assert_eq!(history[1].root_file.as_deref(), Some("paper.tex"));
        assert!(history[1].files.contains(&"item/part.tex".into()));
    }

    #[test]
    fn restores_case_only_changes_to_file_and_empty_folder_names() {
        let root = tempfile::tempdir().unwrap();
        let project = crate::create_project(root.path(), "Paper").unwrap();
        let folder = root.path().join(&project.id);
        fs::create_dir(folder.join("Figures")).unwrap();
        fs::write(folder.join("Notes.tex"), "Original").unwrap();
        fs::write(folder.join("Document"), "Original file").unwrap();
        let original = snapshot_project(root.path(), &project).unwrap();
        fs::rename(folder.join("Figures"), folder.join("temporary")).unwrap();
        fs::rename(folder.join("temporary"), folder.join("figures")).unwrap();
        fs::remove_file(folder.join("Notes.tex")).unwrap();
        fs::write(folder.join("notes.tex"), "Draft\nOriginal").unwrap();
        fs::remove_file(folder.join("Document")).unwrap();
        fs::create_dir(folder.join("document")).unwrap();
        fs::write(folder.join("document/page.tex"), "New page").unwrap();
        let case_aliases = folder.join("Notes.tex").is_file();
        if case_aliases {
            use comments::{CommentSelection, CommentUpdate, update_comments};
            for selection in [
                Some(CommentSelection {
                    quote: "Original".into(),
                    range: 6..14,
                }),
                None,
            ] {
                update_comments(
                    root.path(),
                    &project,
                    CommentUpdate::Create {
                        file: "notes.tex".into(),
                        text: "Review".into(),
                        selection,
                    },
                )
                .unwrap();
            }
        }

        let restored = restore_project_version(root.path(), &project, &original.id).unwrap();
        assert_eq!(restored.cleanup_pending, 0);

        let tree = VersionTree::from_project(&folder).unwrap();
        assert_eq!(tree.files, original.files);
        assert_eq!(Some(tree.directories), original.directories);
        assert_eq!(
            fs::read_to_string(folder.join("Notes.tex")).unwrap(),
            "Original"
        );
        assert_eq!(
            fs::read_to_string(folder.join("Document")).unwrap(),
            "Original file"
        );
        if case_aliases {
            let comments = comments::read_comments(root.path(), &project).unwrap();
            assert_eq!(comments.len(), 2);
            assert!(comments.iter().all(|comment| comment.file == "Notes.tex"));
            assert_eq!(comments[0].source_position("Original"), Some((0, 0)));
        }
    }

    #[test]
    fn restores_inferred_parent_spelling_and_preserves_hidden_data() {
        let root = tempfile::tempdir().unwrap();
        let project = crate::create_project(root.path(), "Paper").unwrap();
        let folder = root.path().join(&project.id);
        fs::create_dir(folder.join("Figures")).unwrap();
        fs::write(folder.join("Figures/notes.tex"), "Original").unwrap();
        let mut version = snapshot_project(root.path(), &project).unwrap();
        version.directories = None;
        version.digest.clear();
        let manifest = folder
            .join(".refract-versions")
            .join(format!("{}.json", version.id));
        fs::write(manifest, serde_json::to_vec(&version).unwrap()).unwrap();
        fs::rename(folder.join("Figures"), folder.join("temporary")).unwrap();
        fs::rename(folder.join("temporary"), folder.join("figures")).unwrap();
        fs::write(folder.join("figures/notes.tex"), "Changed").unwrap();
        if folder.join("Figures").is_dir() {
            let hidden = folder.join("figures/.keep");
            fs::write(&hidden, "Private").unwrap();
            let error = restore_project_version(root.path(), &project, &version.id)
                .err()
                .unwrap();
            assert!(error.to_string().contains("Hidden data"));
            assert_eq!(fs::read_to_string(&hidden).unwrap(), "Private");
            assert_eq!(
                fs::read_to_string(folder.join("figures/notes.tex")).unwrap(),
                "Changed"
            );
            fs::remove_file(hidden).unwrap();
        }
        let restored = restore_project_version(root.path(), &project, &version.id).unwrap();
        assert_eq!(restored.cleanup_pending, 0);
        assert_eq!(
            VersionTree::from_project(&folder).unwrap().files,
            version.files
        );
        assert_eq!(
            fs::read_to_string(folder.join("Figures/notes.tex")).unwrap(),
            "Original"
        );
    }

    #[test]
    fn recovers_an_interruption_from_the_published_restore_journal() {
        let fixture = changed_project();
        let before = snapshot_project(fixture.root.path(), &fixture.current).unwrap();
        let mut target = ArchivedProject::open(&fixture.folder, &fixture.initial.id).unwrap();
        let mut journal =
            RestoreJournal::create_with(&fixture.folder, before.id.clone(), None, None).unwrap();
        assert!(
            RestoreJournal::create_with(&fixture.folder, fixture.initial.id.clone(), None, None)
                .is_err()
        );
        let mut modified = false;
        target
            .apply(&fixture.folder, &before, &mut journal, &mut modified)
            .unwrap();
        assert!(modified);
        drop(journal);
        assert_eq!(fs::read(fixture.folder.join("item")).unwrap(), [0, 255, 1]);
        let recovered = recover_project_restore(fixture.root.path(), &fixture.current)
            .unwrap()
            .unwrap();
        assert_eq!(recovered.project.root_file(), "paper.tex");
        assert!(recovered.rolled_back);
        assert_eq!(recovered.cleanup_pending, 0);
        assert_eq!(
            fs::read_to_string(fixture.folder.join("item/part.tex")).unwrap(),
            "New nested file"
        );
        assert!(fixture.folder.join("sections/new").is_dir());
        assert!(!fixture.folder.join("sections/empty").exists());
        assert!(
            recover_project_restore(fixture.root.path(), &recovered.project)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn protects_hidden_content_in_a_folder_that_blocks_restore() {
        let fixture = changed_project();
        let hidden = fixture.folder.join("item/.keep");
        fs::write(&hidden, "User data").unwrap();
        let error =
            restore_project_version(fixture.root.path(), &fixture.current, &fixture.initial.id)
                .err()
                .unwrap();
        assert!(error.to_string().contains("Hidden data"));
        assert_eq!(fs::read_to_string(hidden).unwrap(), "User data");
        assert_eq!(
            fs::read_to_string(fixture.folder.join("paper.tex")).unwrap(),
            "New root\n"
        );
        assert!(RestoreJournal::read(&fixture.folder).unwrap().is_none());
    }

    #[test]
    fn a_legacy_snapshot_keeps_existing_empty_folders_and_selects_the_root() {
        let fixture = changed_project();
        let manifest = fixture
            .folder
            .join(".refract-versions")
            .join(format!("{}.json", fixture.initial.id));
        let mut version = fixture.initial.clone();
        version.root_file = None;
        version.directories = None;
        version.digest.clear();
        fs::write(manifest, serde_json::to_vec(&version).unwrap()).unwrap();
        let restored =
            restore_project_version(fixture.root.path(), &fixture.current, &version.id).unwrap();
        assert_eq!(restored.project.root_file(), "main.tex");
        assert_eq!(restored.cleanup_pending, 0);
        assert!(fixture.folder.join("sections/new").is_dir());
    }

    #[test]
    fn interrupted_restore_recovers_files_and_comments_together() {
        for persisted in [true, false] {
            let fixture = changed_project();
            let comments_path = fixture.folder.join(".refract-comments.json");
            let original = serde_json::json!([{
                "id": "comment", "file": "main.tex", "quote": "result", "text": "Verify",
                "anchor": {"start": 10, "end": 16, "prefix": "Draft\nThe ", "suffix": ".\n", "sourceHash": "", "status": "attached"}
            }])
            .to_string()
            .into_bytes();
            fs::write(&comments_path, &original).unwrap();
            let before = snapshot_project(fixture.root.path(), &fixture.current).unwrap();
            let mut target = ArchivedProject::open(&fixture.folder, &fixture.initial.id).unwrap();
            let (prepared_original, staged) = prepare_comments(&fixture.folder, &mut target)
                .unwrap()
                .unwrap();
            let mut staged_bytes = Vec::new();
            staged
                .reopen()
                .unwrap()
                .read_to_end(&mut staged_bytes)
                .unwrap();
            let copies = RestoreJournal::write_comment_copies(
                &fixture.folder,
                &prepared_original,
                &staged_bytes,
            )
            .unwrap();
            let mut journal =
                RestoreJournal::create_with(&fixture.folder, before.id.clone(), None, Some(copies))
                    .unwrap();
            let mut modified = false;
            target
                .apply(&fixture.folder, &before, &mut journal, &mut modified)
                .unwrap();
            // Simulate a crash after the file persist: in one variant the
            // remapped comments were already persisted too, in the other
            // they were not. Either way the journal remains next open.
            if persisted {
                staged.persist(&comments_path).unwrap();
                // The rollback needs this path as a file. A directory with
                // hidden content blocks it and must leave live anchors alone.
                let blocker = fixture.folder.join("paper.tex");
                fs::create_dir(&blocker).unwrap();
                fs::write(blocker.join(".keep"), "Private").unwrap();
                let live_comments = fs::read(&comments_path).unwrap();
                assert!(recover_project_restore(fixture.root.path(), &fixture.current).is_err());
                assert_eq!(fs::read(&comments_path).unwrap(), live_comments);
                fs::remove_file(blocker.join(".keep")).unwrap();
                fs::remove_dir(blocker).unwrap();
            }
            drop(journal);
            let recovered = recover_project_restore(fixture.root.path(), &fixture.current)
                .unwrap()
                .unwrap();
            assert!(recovered.rolled_back, "persisted={persisted}");
            assert!(
                fixture.folder.join("item/part.tex").exists(),
                "persisted={persisted}: files should roll back"
            );
            assert_eq!(
                fs::read(&comments_path).unwrap(),
                original,
                "persisted={persisted}: comments must match rolled-back files"
            );
            assert!(
                !fs::read_dir(&fixture.folder)
                    .unwrap()
                    .filter_map(Result::ok)
                    .any(|entry| entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".refract-restore-comments-")),
                "persisted={persisted}: journaled comment copies should be gone"
            );
            assert!(
                recover_project_restore(fixture.root.path(), &recovered.project)
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[test]
    fn startup_recovery_keeps_other_projects_when_one_journal_is_corrupt() {
        let root = tempfile::tempdir().unwrap();
        let bad = crate::create_project(root.path(), "Alpha").unwrap();
        crate::create_project(root.path(), "Beta").unwrap();
        fs::write(
            root.path()
                .join(&bad.id)
                .join(".refract-restore-journal.json"),
            "not json",
        )
        .unwrap();
        let projects = list_projects(root.path()).unwrap();
        assert_eq!(projects.len(), 2);
        let outcome = recover_startup_projects(root.path(), projects);
        assert_eq!(outcome.projects.len(), 2);
        assert_eq!(outcome.warnings.len(), 1);
        assert!(
            outcome.warnings[0].contains("Alpha"),
            "{}",
            outcome.warnings[0]
        );
        assert!(
            outcome.warnings[0].contains("Couldn't finish recovering"),
            "{}",
            outcome.warnings[0]
        );
    }

    #[test]
    fn diverged_comments_orphan_only_anchors_on_changed_paths() {
        let root = tempfile::tempdir().unwrap();
        let project = crate::create_project(root.path(), "Paper").unwrap();
        let folder = root.path().canonicalize().unwrap().join(&project.id);
        fs::write(folder.join("main.tex"), "Alpha result.\n").unwrap();
        fs::write(folder.join("notes.tex"), "Notes stay.\n").unwrap();
        let initial = snapshot_project(root.path(), &project).unwrap();
        fs::write(folder.join("main.tex"), "Draft\nAlpha result.\n").unwrap();
        let comments_path = folder.join(".refract-comments.json");
        fs::write(
            &comments_path,
            serde_json::json!([
                {
                    "id": "changed", "file": "main.tex", "quote": "result", "text": "Verify",
                    "anchor": {"start": 12, "end": 18, "prefix": "Draft\nAlpha ", "suffix": ".\n", "sourceHash": "", "status": "attached"}
                },
                {
                    "id": "unchanged", "file": "notes.tex", "quote": "stay", "text": "Keep",
                    "anchor": {"start": 6, "end": 10, "prefix": "Notes ", "suffix": ".\n", "sourceHash": "", "status": "attached"}
                }
            ])
            .to_string(),
        )
        .unwrap();
        let before = snapshot_project(root.path(), &project).unwrap();
        let mut target = ArchivedProject::open(&folder, &initial.id).unwrap();
        let (original, staged) = prepare_comments(&folder, &mut target).unwrap().unwrap();
        let mut staged_bytes = Vec::new();
        staged
            .reopen()
            .unwrap()
            .read_to_end(&mut staged_bytes)
            .unwrap();
        let copies =
            RestoreJournal::write_comment_copies(&folder, &original, &staged_bytes).unwrap();
        let mut journal =
            RestoreJournal::create_with(&folder, before.id.clone(), None, Some(copies)).unwrap();
        let mut modified = false;
        target
            .apply(&folder, &before, &mut journal, &mut modified)
            .unwrap();
        staged.persist(&comments_path).unwrap();
        drop(journal);
        // Comments change again before the next open (for example in another
        // editor): a new anchor on the changed file, and a text edit on the
        // unchanged file whose anchor is still valid.
        fs::write(
            &comments_path,
            serde_json::json!([
                {
                    "id": "changed", "file": "main.tex", "quote": "result", "text": "Verify",
                    "anchor": {"start": 6, "end": 12, "prefix": "Alpha ", "suffix": ".\n", "sourceHash": "", "status": "attached"}
                },
                {
                    "id": "added", "file": "main.tex", "quote": "Alpha", "text": "New",
                    "anchor": {"start": 0, "end": 5, "prefix": "", "suffix": " result.\n", "sourceHash": "", "status": "attached"}
                },
                {
                    "id": "unchanged", "file": "notes.tex", "quote": "stay", "text": "Edited externally",
                    "anchor": {"start": 6, "end": 10, "prefix": "Notes ", "suffix": ".\n", "sourceHash": "", "status": "attached"}
                }
            ])
            .to_string(),
        )
        .unwrap();

        // Interrupt recovery after the files roll back and before comments
        // settle. On retry, the live tree no longer reveals the changed paths.
        let mut journal = RestoreJournal::read(&folder).unwrap().unwrap();
        let affected = paths_changed_from_version(&folder, journal.recovery_id()).unwrap();
        journal
            .record_rollback_comment_paths(&folder, affected)
            .unwrap();
        let current = read_metadata(&folder).unwrap().1;
        let partial = snapshot_project(root.path(), &current).unwrap();
        let rollback = ArchivedProject::open(&folder, journal.recovery_id()).unwrap();
        complete_restore(root.path(), &folder, &partial, rollback, &mut journal, true).unwrap();
        drop(journal);

        let recovered = recover_project_restore(root.path(), &project)
            .unwrap()
            .unwrap();
        assert!(recovered.rolled_back);
        assert_eq!(
            fs::read_to_string(folder.join("main.tex")).unwrap(),
            "Draft\nAlpha result.\n"
        );
        assert!(recovered.comment_warning.is_some());
        let records: Value = serde_json::from_slice(&fs::read(&comments_path).unwrap()).unwrap();
        assert_eq!(records[0]["anchor"]["status"], "orphaned");
        assert_eq!(records[1]["anchor"]["status"], "orphaned");
        assert_eq!(records[2]["anchor"]["status"], "attached");
        assert_eq!(records[2]["text"], "Edited externally");
    }
}
