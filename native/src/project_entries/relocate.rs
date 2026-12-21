use super::{ProjectEntryKind, checked_project_directory, invalid_destination};
use crate::{
    MAX_PROJECT_FILE_DEPTH, METADATA_LIMIT, Project, ProjectFilePath, comments,
    project_management::{is_link, read_project_metadata},
    read_local_file, stage_file,
    versions::snapshot_project,
};
use serde_json::{Map, Value};
use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

#[derive(Clone)]
pub struct ProjectEntryMove {
    source: ProjectFilePath,
    destination: ProjectFilePath,
    kind: ProjectEntryKind,
}

impl ProjectEntryMove {
    pub fn new(source: &str, destination: &str, kind: ProjectEntryKind) -> io::Result<Self> {
        let source = ProjectFilePath::new(source).map_err(|_| invalid_destination())?;
        let destination = ProjectFilePath::new(destination).map_err(|_| invalid_destination())?;
        if source.is_root() || destination.is_root() {
            return Err(invalid_destination());
        }
        let entry = Self {
            source,
            destination,
            kind,
        };
        if entry.source == entry.destination
            || kind == ProjectEntryKind::Folder
                && entry
                    .destination
                    .strip_prefix(&entry.source)
                    .is_some_and(|remaining| !remaining.is_root())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Choose a destination outside the original path",
            ));
        }
        Ok(entry)
    }

    pub fn destination(&self) -> &ProjectFilePath {
        &self.destination
    }

    pub fn source(&self) -> &ProjectFilePath {
        &self.source
    }

    pub fn remap_path(&self, path: &str) -> Option<String> {
        let path = ProjectFilePath::new(path).ok()?;
        if path == self.source {
            return Some(self.destination.to_string());
        }
        if self.kind != ProjectEntryKind::Folder {
            return None;
        }
        let remaining = path.strip_prefix(&self.source)?;
        if remaining.is_root() {
            return None;
        }
        self.destination
            .join(&remaining)
            .ok()
            .map(|path| path.to_string())
    }

    pub fn remap_existing_path(&self, project_folder: &Path, path: &str) -> Option<String> {
        if let Some(path) = self.remap_path(path) {
            return Some(path);
        }
        // Older records can use a different spelling on case-insensitive volumes.
        let path = ProjectFilePath::new(path).ok()?;
        let mut components = path.components().into_iter();
        let mut prefix = ProjectFilePath::ROOT;
        for part in self.source.components() {
            let component = components.next()?;
            if component.to_lowercase() != part.to_lowercase() {
                return None;
            }
            prefix = prefix.join_component(component).ok()?;
        }
        let folder = project_folder.canonicalize().ok()?;
        let source = checked_target(&folder, &self.source).ok()?;
        let alias = checked_target(&folder, &prefix).ok()?;
        if !same_entry(&source, &alias).ok()? {
            return None;
        }
        let suffix = path.strip_prefix(&prefix)?;
        self.remap_path(self.source.join(&suffix).ok()?.as_str())
    }
}

pub fn move_project_entry(
    projects_dir: &Path,
    project: &Project,
    entry: &ProjectEntryMove,
) -> io::Result<Project> {
    move_project_entry_with_references(projects_dir, project, entry).map(|(project, _)| project)
}

/// Move an entry and return the old and new paths of updated root and comment references.
pub fn move_project_entry_with_references(
    projects_dir: &Path,
    project: &Project,
    entry: &ProjectEntryMove,
) -> io::Result<(Project, HashMap<String, String>)> {
    let folder = checked_project_directory(projects_dir, project)?;
    let source = checked_target(&folder, &entry.source)?;
    let destination = checked_target(&folder, &entry.destination)?;
    check_entry(&source, entry.kind)?;
    let canonical_source = source.canonicalize()?;
    match destination.symlink_metadata() {
        Ok(_) if is_case_rename(&source, &destination) => {}
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "A file or folder already exists at that path",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    if entry.kind == ProjectEntryKind::Folder {
        if destination
            .parent()
            .ok_or_else(invalid_destination)?
            .canonicalize()?
            .starts_with(&canonical_source)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Choose a destination outside the original path",
            ));
        }
        check_children(&source, entry.destination.depth())?;
    }

    let metadata_path = folder.join(".refract.json");
    let metadata = read_project_metadata(&folder, &metadata_path)?;
    let mut current: Project = serde_json::from_slice(&metadata)?;
    current.refresh_derived();
    if current.id != project.id {
        return Err(invalid_destination());
    }
    let mut references = HashMap::new();
    let mut remap = |path: &str| {
        let destination = entry.remap_existing_path(&folder, path)?;
        let normalized = ProjectFilePath::new(path)
            .map(|path| path.to_string())
            .unwrap_or_else(|_| path.to_owned());
        references.insert(normalized, destination.clone());
        Some(destination)
    };
    let (updated, root_edit) = if let Some(path) = remap(current.root_file()) {
        let mut fields: Map<String, Value> = serde_json::from_slice(&metadata)?;
        fields.insert("rootFile".into(), Value::String(path));
        let next = serde_json::to_vec_pretty(&fields)?;
        if next.len() > METADATA_LIMIT {
            return Err(invalid_destination());
        }
        let mut updated: Project = serde_json::from_slice(&next)?;
        updated.refresh_derived();
        (
            updated,
            Some(RecordEdit::prepare(metadata_path, metadata, next)?),
        )
    } else {
        (current.clone(), None)
    };
    let comment_edit = if let Some(comments) = comments::read_comments_file(&folder)? {
        let path = folder.join(".refract-comments.json");
        comments::remap_files(&comments, remap)?
            .map(|next| RecordEdit::prepare(path, comments, next))
            .transpose()?
    } else {
        None
    };
    let mut edits: Vec<RecordEdit> = [root_edit, comment_edit].into_iter().flatten().collect();
    let recovery = snapshot_project(projects_dir, &current)?;
    for edit in &edits {
        edit.check(&folder, &edit.original)?;
    }

    move_checked(&folder, &entry.source, &entry.destination, entry.kind)?;
    for index in 0..edits.len() {
        if let Err(error) = edits[index].apply(&folder) {
            let rollback = move_checked(&folder, &entry.destination, &entry.source, entry.kind)
                .and_then(|()| {
                    for edit in edits[..index].iter_mut().rev() {
                        edit.rollback(&folder)?;
                    }
                    Ok(())
                });
            return match rollback {
                Ok(()) => Err(error),
                Err(rollback) => Err(io::Error::other(format!(
                    "Move failed. {error}. Recovery needs attention. {rollback}. Recovery version {}.",
                    recovery.id
                ))),
            };
        }
    }
    Ok((updated, references))
}

struct RecordEdit {
    path: PathBuf,
    original: Vec<u8>,
    updated: Vec<u8>,
    write: Option<NamedTempFile>,
    undo: Option<NamedTempFile>,
}

impl RecordEdit {
    fn prepare(path: PathBuf, original: Vec<u8>, updated: Vec<u8>) -> io::Result<Self> {
        let write = stage_file(&path, &updated)?;
        let undo = stage_file(&path, &original)?;
        Ok(Self {
            path,
            original,
            updated,
            write: Some(write),
            undo: Some(undo),
        })
    }

    fn check(&self, folder: &Path, expected: &[u8]) -> io::Result<()> {
        let info = self.path.symlink_metadata()?;
        if !info.is_file()
            || is_link(&info)
            || read_local_file(folder, &self.path, expected.len())? != expected
        {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "Project records changed during the move",
            ));
        }
        Ok(())
    }

    fn apply(&mut self, folder: &Path) -> io::Result<()> {
        self.check(folder, &self.original)?;
        self.write
            .take()
            .expect("write is used once")
            .persist(&self.path)
            .map(|_| ())
            .map_err(|error| error.error)
    }

    fn rollback(&mut self, folder: &Path) -> io::Result<()> {
        self.check(folder, &self.updated)?;
        self.undo
            .take()
            .expect("undo is used once")
            .persist(&self.path)
            .map(|_| ())
            .map_err(|error| error.error)
    }
}

pub(super) fn checked_target(folder: &Path, relative: &ProjectFilePath) -> io::Result<PathBuf> {
    let mut target = folder.to_owned();
    let parts = relative.components();
    for (index, part) in parts.iter().enumerate() {
        target.push(part);
        if index + 1 < parts.len() {
            let info = target.symlink_metadata()?;
            if !info.is_dir() || is_link(&info) || !target.canonicalize()?.starts_with(folder) {
                return Err(invalid_destination());
            }
        }
    }
    Ok(target)
}

pub(super) fn check_entry(path: &Path, kind: ProjectEntryKind) -> io::Result<()> {
    let info = path.symlink_metadata()?;
    let wanted = match kind {
        ProjectEntryKind::File => info.is_file(),
        ProjectEntryKind::Folder => info.is_dir(),
    };
    if is_link(&info) || !wanted {
        return Err(invalid_destination());
    }
    Ok(())
}

pub(super) fn check_children(folder: &Path, base_depth: usize) -> io::Result<()> {
    // Iterative walk with an explicit depth cap: deeply nested folders are a
    // visible error, never a stack overflow.
    let mut pending = vec![(folder.to_path_buf(), base_depth)];
    while let Some((folder, depth)) = pending.pop() {
        if depth > MAX_PROJECT_FILE_DEPTH {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Folder is nested too deeply",
            ));
        }
        for entry in fs::read_dir(&folder)? {
            if depth == MAX_PROJECT_FILE_DEPTH {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Folder is nested too deeply",
                ));
            }
            let entry = entry?.path();
            let info = entry.symlink_metadata()?;
            if is_link(&info) || !(info.is_dir() || info.is_file()) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Folder contains a link or unsupported entry",
                ));
            }
            if info.is_dir() {
                pending.push((entry, depth + 1));
            }
        }
    }
    Ok(())
}

fn move_checked(
    folder: &Path,
    source: &ProjectFilePath,
    destination: &ProjectFilePath,
    kind: ProjectEntryKind,
) -> io::Result<()> {
    let source = checked_target(folder, source)?;
    let destination = checked_target(folder, destination)?;
    check_entry(&source, kind)?;
    let result = rename_without_replacement(&source, &destination);
    if !result
        .as_ref()
        .is_err_and(|error| error.kind() == io::ErrorKind::AlreadyExists)
        || !is_case_rename(&source, &destination)
    {
        return result;
    }
    // Some filesystems reject even a case-only change with no-replace enabled.
    let temporary = tempfile::Builder::new()
        .prefix(".refract-rename-")
        .tempdir_in(source.parent().ok_or_else(invalid_destination)?)?;
    let staged = temporary.path().join("entry");
    rename_without_replacement(&source, &staged)?;
    if let Err(error) = rename_without_replacement(&staged, &destination) {
        if let Err(restore) = rename_without_replacement(&staged, &source) {
            let recovery = temporary.keep();
            return Err(io::Error::other(format!(
                "Could not finish the rename. {error}. Could not restore it. {restore}. Entry saved in {}.",
                recovery.display()
            )));
        }
        return Err(error);
    }
    Ok(())
}

fn is_case_rename(source: &Path, destination: &Path) -> bool {
    source
        .file_name()
        .zip(destination.file_name())
        .is_some_and(|(from, to)| {
            from != to
                && from.to_string_lossy().to_lowercase() == to.to_string_lossy().to_lowercase()
        })
        && same_entry(source, destination).unwrap_or(false)
}

fn same_entry(source: &Path, candidate: &Path) -> io::Result<bool> {
    let from = source.symlink_metadata()?;
    let to = candidate.symlink_metadata()?;
    if is_link(&from) || is_link(&to) {
        return Ok(false);
    }
    if source.canonicalize()? == candidate.canonicalize()? {
        return Ok(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if from.dev() == to.dev()
            && from.ino() == to.ino()
            && let Some((source_parent, candidate_parent)) = source.parent().zip(candidate.parent())
        {
            let from = source_parent.metadata()?;
            let to = candidate_parent.metadata()?;
            if from.dev() == to.dev() && from.ino() == to.ino() {
                if source.file_name() == candidate.file_name() {
                    return Ok(true);
                }
                // realpath can retain the spelling supplied by the caller. Rule out
                // two distinct directory entries that are hard links to the same file.
                for entry in fs::read_dir(candidate_parent)? {
                    if Some(entry?.file_name().as_os_str()) == candidate.file_name() {
                        return Ok(false);
                    }
                }
                return Ok(true);
            }
        }
    }
    Ok(false)
}

#[cfg(windows)]
pub(crate) fn rename_without_replacement(source: &Path, destination: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
    let source: Vec<u16> = source.as_os_str().encode_wide().chain([0]).collect();
    let destination: Vec<u16> = destination.as_os_str().encode_wide().chain([0]).collect();
    // Both path buffers are null-terminated and remain alive for this call.
    if unsafe { MoveFileExW(source.as_ptr(), destination.as_ptr(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub(crate) fn rename_without_replacement(_source: &Path, _destination: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Safe project entry moves are unavailable on this platform",
    ))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn rename_without_replacement(source: &Path, destination: &Path) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, source, CWD, destination, RenameFlags::NOREPLACE).map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        comments::{CommentUpdate, read_comments, update_comments},
        create_project,
        versions::list_versions,
    };

    #[test]
    fn renames_the_default_root_and_remaps_only_its_comments() {
        let root = tempfile::tempdir().unwrap();
        let project = create_project(root.path(), "Paper").unwrap();
        let folder = root.path().join(&project.id);
        update_comments(
            root.path(),
            &project,
            CommentUpdate::Create {
                file: "main.tex".into(),
                text: "Review root".into(),
                selection: None,
            },
        )
        .unwrap();
        update_comments(
            root.path(),
            &project,
            CommentUpdate::Create {
                file: "notes.tex".into(),
                text: "Review notes".into(),
                selection: None,
            },
        )
        .unwrap();
        let entry = ProjectEntryMove::new("main.tex", "paper.tex", ProjectEntryKind::File).unwrap();
        let result = move_project_entry(root.path(), &project, &entry).unwrap();
        assert_eq!(result.root_file(), "paper.tex");
        assert!(folder.join("paper.tex").is_file());
        assert!(!folder.join("main.tex").exists());
        let comments = read_comments(root.path(), &result).unwrap();
        assert_eq!(comments[0].file, "paper.tex");
        assert_eq!(comments[1].file, "notes.tex");
        assert_eq!(
            list_versions(root.path(), &result).unwrap()[0]
                .root_file
                .as_deref(),
            Some("main.tex")
        );
    }

    #[test]
    fn moves_a_folder_with_empty_and_hidden_members_and_updates_nested_paths() {
        let root = tempfile::tempdir().unwrap();
        let project = create_project(root.path(), "Paper").unwrap();
        let folder = root.path().join(&project.id);
        fs::create_dir_all(folder.join("chapters/empty")).unwrap();
        fs::create_dir(folder.join("draft")).unwrap();
        fs::write(folder.join("chapters/paper.tex"), "Article").unwrap();
        fs::write(folder.join("chapters/.keep"), "Hidden").unwrap();
        let metadata_path = folder.join(".refract.json");
        let mut metadata: Value =
            serde_json::from_slice(&fs::read(&metadata_path).unwrap()).unwrap();
        metadata["rootFile"] = "chapters/paper.tex".into();
        metadata["engine"] = "xelatex".into();
        fs::write(&metadata_path, serde_json::to_vec(&metadata).unwrap()).unwrap();
        update_comments(
            root.path(),
            &project,
            CommentUpdate::Create {
                file: "chapters/paper.tex".into(),
                text: "Review".into(),
                selection: None,
            },
        )
        .unwrap();
        let entry =
            ProjectEntryMove::new("chapters", "draft\\sections", ProjectEntryKind::Folder).unwrap();
        let result = move_project_entry(root.path(), &project, &entry).unwrap();
        assert_eq!(result.root_file(), "draft/sections/paper.tex");
        assert!(!folder.join("chapters").exists());
        assert!(folder.join("draft/sections/empty").is_dir());
        assert_eq!(
            fs::read_to_string(folder.join("draft/sections/.keep")).unwrap(),
            "Hidden"
        );
        assert_eq!(
            read_comments(root.path(), &result).unwrap()[0].file,
            "draft/sections/paper.tex"
        );
        assert_eq!(entry.remap_path("chapters-old/file.tex"), None);
    }

    #[test]
    fn preserves_existing_files_when_the_destination_or_metadata_is_invalid() {
        let root = tempfile::tempdir().unwrap();
        let project = create_project(root.path(), "Paper").unwrap();
        let folder = root.path().join(&project.id);
        let original = fs::read(folder.join("main.tex")).unwrap();
        fs::write(folder.join("existing.tex"), "Existing").unwrap();
        let collision =
            ProjectEntryMove::new("main.tex", "existing.tex", ProjectEntryKind::File).unwrap();
        assert_eq!(
            move_project_entry(root.path(), &project, &collision)
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(folder.join("existing.tex")).unwrap(), b"Existing");
        fs::write(folder.join(".refract-comments.json"), "invalid JSON").unwrap();
        let entry = ProjectEntryMove::new("main.tex", "paper.tex", ProjectEntryKind::File).unwrap();
        assert!(move_project_entry(root.path(), &project, &entry).is_err());
        assert_eq!(fs::read(folder.join("main.tex")).unwrap(), original);
        assert!(!folder.join("paper.tex").exists());
        assert!(
            ProjectEntryMove::new("chapters", "chapters/sections", ProjectEntryKind::Folder)
                .is_err()
        );
    }
    #[test]
    fn renames_file_and_folder_capitalization() {
        let root = tempfile::tempdir().unwrap();
        let project = create_project(root.path(), "Paper").unwrap();
        let folder = root.path().join(&project.id);
        let entry = ProjectEntryMove::new("main.tex", "Main.tex", ProjectEntryKind::File).unwrap();
        let project = move_project_entry(root.path(), &project, &entry).unwrap();
        assert_eq!(project.root_file(), "Main.tex");
        fs::create_dir(folder.join("sections")).unwrap();
        fs::write(folder.join("sections/intro.tex"), "Introduction").unwrap();
        let entry =
            ProjectEntryMove::new("sections", "Sections", ProjectEntryKind::Folder).unwrap();
        move_project_entry(root.path(), &project, &entry).unwrap();
        let names: Vec<_> = fs::read_dir(&folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert!(names.contains(&"Main.tex".into()));
        assert!(names.contains(&"Sections".into()));
        assert!(!names.contains(&"main.tex".into()));
        assert!(!names.contains(&"sections".into()));
        assert_eq!(
            fs::read_to_string(folder.join("Sections/intro.tex")).unwrap(),
            "Introduction"
        );
    }

    #[test]
    fn distinguishes_case_sensitive_sibling_paths() {
        let root = tempfile::tempdir().unwrap();
        let project = create_project(root.path(), "Paper").unwrap();
        let folder = root.path().join(&project.id);
        fs::create_dir(folder.join("Notes")).unwrap();
        let entry =
            ProjectEntryMove::new("Notes", "notes/moved", ProjectEntryKind::Folder).unwrap();
        assert_eq!(entry.remap_path("notes/other.tex"), None);
        if folder.join("notes").exists() {
            assert!(move_project_entry(root.path(), &project, &entry).is_err());
            return;
        }
        fs::create_dir(folder.join("notes")).unwrap();
        fs::write(folder.join("Notes/paper.tex"), "Moved draft").unwrap();
        fs::write(folder.join("notes/paper.tex"), "Other draft").unwrap();
        for file in ["Notes/paper.tex", "notes/paper.tex"] {
            update_comments(
                root.path(),
                &project,
                CommentUpdate::Create {
                    file: file.into(),
                    text: "Review".into(),
                    selection: None,
                },
            )
            .unwrap();
        }
        move_project_entry(root.path(), &project, &entry).unwrap();
        let comments = read_comments(root.path(), &project).unwrap();
        assert_eq!(comments[0].file, "notes/moved/paper.tex");
        assert_eq!(comments[1].file, "notes/paper.tex");
        assert_eq!(
            fs::read_to_string(folder.join("notes/paper.tex")).unwrap(),
            "Other draft"
        );
    }

    #[test]
    fn check_children_rejects_folders_beyond_the_depth_cap() {
        let root = tempfile::tempdir().unwrap();
        #[cfg(windows)]
        let base = Path::new(&format!(r"\\?\{}", root.path().display())).to_path_buf();
        #[cfg(not(windows))]
        let base = root.path().to_path_buf();
        let deep = base.join("a").join("a/".repeat(150));
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("leaf.tex"), "Leaf").unwrap();
        let error = check_children(&base.join("a"), 0).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        fs::remove_dir_all(base.join("a")).unwrap();
    }

    #[test]
    fn move_folder_rejects_combined_depth_beyond_cap() {
        let root = tempfile::tempdir().unwrap();
        let project = create_project(root.path(), "Paper").unwrap();
        #[cfg(windows)]
        let folder =
            Path::new(&format!(r"\\?\{}", root.path().join(&project.id).display())).to_path_buf();
        #[cfg(not(windows))]
        let folder = root.path().join(&project.id);
        let src_deep = folder.join("src").join("d/".repeat(49) + "d");
        fs::create_dir_all(&src_deep).unwrap();
        fs::write(src_deep.join("leaf.tex"), "Leaf").unwrap();
        let dest = "p/".repeat(99) + "p";
        fs::create_dir_all(folder.join(&dest)).unwrap();
        let destination = format!("{dest}/src");
        let entry = ProjectEntryMove::new("src", &destination, ProjectEntryKind::Folder).unwrap();
        let error = move_project_entry(root.path(), &project, &entry).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(folder.join("src").is_dir());
        assert!(!folder.join(&destination).exists());
        fs::remove_dir_all(folder.join("src")).unwrap();
        fs::remove_dir_all(folder.join("p")).unwrap();
    }
}
