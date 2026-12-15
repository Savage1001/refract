use chrono::{DateTime, Utc};
use serde::Deserialize;
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, Weak},
};

use crate::{MAX_PROJECT_FILE_DEPTH, ProjectFilePath};

pub(crate) const METADATA_LIMIT: usize = 64 * 1024;
pub(crate) const SOURCE_LIMIT: usize = 32 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Project {
    pub id: String,
    pub name: String,
    pub created: Option<String>,
    pub(crate) root_file: Option<String>,
    #[serde(default)]
    pub(crate) engine: serde_json::Value,
    #[serde(default)]
    pub(crate) draft_mode: serde_json::Value,
    #[serde(default)]
    tab_draft: bool,
    /// `created` parsed once when the project is loaded or created, so the
    /// home screen never re-parses RFC 3339 strings per frame. Kept in sync
    /// by [`Project::refresh_derived`]; never serialized.
    #[serde(skip)]
    pub created_utc: Option<DateTime<Utc>>,
    /// `name` lowercased once when the project is loaded or created, for
    /// search filtering and sorting without per-frame allocations. Kept in
    /// sync by [`Project::refresh_derived`]; never serialized.
    #[serde(skip)]
    pub name_lower: String,
}

impl Project {
    pub(crate) fn is_tab_draft(&self) -> bool {
        self.tab_draft
    }

    /// Recompute the derived cache fields from `name` and `created`. Call
    /// after deserializing a project or mutating either source field.
    pub fn refresh_derived(&mut self) {
        self.name_lower = self.name.to_lowercase();
        self.created_utc = self
            .created
            .as_deref()
            .and_then(|date| DateTime::parse_from_rfc3339(date).ok())
            .map(|date| date.with_timezone(&Utc));
    }

    pub fn root_file(&self) -> &str {
        self.root_file
            .as_deref()
            .filter(|path| !path.is_empty())
            .unwrap_or("main.tex")
    }

    /// The root document as a validated project path, when it is one.
    pub fn root_path(&self) -> Option<ProjectFilePath> {
        ProjectFilePath::new(self.root_file()).ok()
    }
}

pub struct ProjectEntry {
    pub name: String,
    pub path: ProjectFilePath,
    pub children: Option<Vec<ProjectEntry>>,
    pub thumbnail_stamp: Option<crate::file_preview::ThumbnailStamp>,
}

pub fn list_projects(projects_dir: &Path) -> io::Result<Vec<Project>> {
    let entries = match fs::read_dir(projects_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };

    let mut projects = Vec::new();
    for entry in entries {
        let entry = entry?;
        let id = entry.file_name();
        let Some(id) = id.to_str().filter(|id| is_project_id(id)) else {
            continue;
        };
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let metadata_path = entry.path().join(".refract.json");
        let Ok(metadata) = read_local_file(&entry.path(), &metadata_path, METADATA_LIMIT) else {
            continue;
        };
        if let Ok(mut project) = serde_json::from_slice::<Project>(&metadata)
            && project.id == id
            && !project.is_tab_draft()
        {
            project.refresh_derived();
            projects.push(project);
        }
    }
    projects.sort_by(|left, right| {
        right
            .created_utc
            .cmp(&left.created_utc)
            .then_with(|| right.created.cmp(&left.created))
            .then_with(|| left.name_lower.cmp(&right.name_lower))
            .then(left.id.cmp(&right.id))
    });
    Ok(projects)
}

pub fn project_tree(projects_dir: &Path, project: &Project) -> io::Result<Vec<ProjectEntry>> {
    read_project_entries(
        &project_directory(projects_dir, project)?,
        &ProjectFilePath::ROOT,
    )
}

pub(crate) fn read_project_entries(
    root: &Path,
    parent: &ProjectFilePath,
) -> io::Result<Vec<ProjectEntry>> {
    let mut entries = Vec::new();
    visit_project_directory(root, parent, |entry, path, directory| {
        let name = path.name().to_owned();
        let children = directory
            .then(|| read_project_entries(root, &path))
            .transpose()?;
        let thumbnail_stamp = if directory {
            None
        } else {
            crate::file_preview::thumbnail_stamp(&entry, &name)
        };
        entries.push(ProjectEntry {
            name,
            path,
            thumbnail_stamp,
            children,
        });
        Ok(())
    })?;
    entries.sort_by(|left, right| {
        right
            .children
            .is_some()
            .cmp(&left.children.is_some())
            .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
            .then_with(|| left.name.cmp(&right.name))
    });
    Ok(entries)
}

// Compilation needs the same visible paths as the editor, without building
// a sorted tree or fetching thumbnail stamps for every figure.
pub(crate) fn visit_project_directory(
    root: &Path,
    parent: &ProjectFilePath,
    mut visit: impl FnMut(fs::DirEntry, ProjectFilePath, bool) -> io::Result<()>,
) -> io::Result<()> {
    if parent.depth() > MAX_PROJECT_FILE_DEPTH {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Project folder is nested too deeply",
        ));
    }
    for entry in fs::read_dir(root.join(parent))? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str().filter(|name| valid_project_component(name)) else {
            continue;
        };
        let path = parent.join_component(name)?;
        // DirEntry metadata never follows a link. Windows already has it
        // from enumeration. Recheck directories by path immediately before
        // descending, so a replacement junction cannot use stale attributes.
        let metadata = entry.metadata().and_then(|info| {
            if info.is_dir() {
                fs::symlink_metadata(entry.path())
            } else {
                Ok(info)
            }
        });
        let info = match metadata {
            Ok(info) => info,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if info.file_type().is_symlink() || crate::project_management::is_link(&info) {
            continue;
        }
        if info.is_dir() || info.is_file() {
            visit(entry, path, info.is_dir())?;
        }
    }
    Ok(())
}

pub fn read_source(projects_dir: &Path, project: &Project, file: &str) -> io::Result<String> {
    match crate::file_preview::inspect_file(projects_dir, project, file)? {
        crate::file_preview::Preview::Text(source) => Ok(source),
        crate::file_preview::Preview::Unsupported(reason) => {
            Err(io::Error::new(io::ErrorKind::InvalidData, reason))
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            crate::file_preview::NOT_TEXT,
        )),
    }
}

pub(crate) fn source_path(project_dir: &Path, file: &str) -> io::Result<PathBuf> {
    let path = ProjectFilePath::new(file)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "Invalid project file path"))?;
    if path.is_root() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid project file path",
        ));
    }
    let parts = path.components();
    let mut target = project_dir.to_owned();
    if crate::project_management::is_link(&fs::symlink_metadata(&target)?) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Linked projects cannot be previewed",
        ));
    }
    for part in parts {
        target.push(part);
        if crate::project_management::is_link(&fs::symlink_metadata(&target)?) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Linked files cannot be opened",
            ));
        }
    }
    Ok(target)
}

/// In-process locks serializing concurrent saves of the same project file
/// (editor autosave vs. assistant tools), keyed by canonical target path.
/// Weak entries are pruned on each lookup so paths of files that are no
/// longer being saved do not accumulate for the life of the process.
static SAVE_LOCKS: OnceLock<Mutex<HashMap<PathBuf, Weak<Mutex<()>>>>> = OnceLock::new();

fn save_lock_for(target: &Path) -> Arc<Mutex<()>> {
    let locks = SAVE_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let key = fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
    let mut locks = locks
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    locks.retain(|_, weak| weak.upgrade().is_some());
    if let Some(lock) = locks.get(&key).and_then(|weak| weak.upgrade()) {
        return lock;
    }
    let lock = Arc::new(Mutex::new(()));
    locks.insert(key, Arc::downgrade(&lock));
    lock
}

pub fn save_source(
    projects_dir: &Path,
    project: &Project,
    file: &str,
    expected: &str,
    edited: &str,
) -> io::Result<()> {
    let folder = project_directory(projects_dir, project)?;
    let target = source_path(&folder, file)?;
    // Serialize writers of this file for the whole check-stage-persist flow.
    let target_lock = save_lock_for(&target);
    let _save_guard = target_lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let conflict = || {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "The file changed on disk after it was opened.",
        )
    };
    if read_local_file(&folder, &target, SOURCE_LIMIT)? != expected.as_bytes() {
        return Err(conflict());
    }
    if expected == edited {
        return Ok(());
    }
    // `expected` already matched the on-disk text validated on load or by
    // the previous save, so only the new content needs the text scan.
    if edited.len() > SOURCE_LIMIT || !crate::file_preview::is_text_asset(file, edited.as_bytes()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "The draft must be text within the preview size limit.",
        ));
    }

    let comment_path = folder.join(".refract-comments.json");
    let original_comments = crate::comments::read_comments_file(&folder)?;
    let next_comments = match &original_comments {
        Some(bytes) => crate::comments::plan_edit(
            bytes,
            ProjectFilePath::new(file)
                .map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "Invalid project file path")
                })?
                .as_str(),
            Some(expected),
            Some(edited),
        )?,
        None => None,
    };
    let staged = stage_file(&target, edited.as_bytes())?;
    let staged_comments = next_comments
        .as_deref()
        .map(|bytes| stage_file(&comment_path, bytes))
        .transpose()?;
    let rollback = if staged_comments.is_some() {
        Some(stage_file(&target, expected.as_bytes())?)
    } else {
        None
    };
    let comments_conflict = || {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "Comments changed on disk during the save.",
        )
    };
    if crate::comments::read_comments_file(&folder)? != original_comments {
        return Err(comments_conflict());
    }
    let target = source_path(&folder, file)?;
    // Re-verify against disk right before persisting: the in-process lock
    // cannot exclude external writers (another editor or sync client may
    // have replaced the file during staging, possibly preserving length
    // and mtime), so only a content comparison is safe here.
    if read_local_file(&folder, &target, SOURCE_LIMIT)? != expected.as_bytes() {
        return Err(conflict());
    }

    staged.persist(&target).map_err(|error| error.error)?;
    if let (Some(staged_comments), Some(rollback)) = (staged_comments, rollback) {
        let commit_comments = (|| {
            if crate::comments::read_comments_file(&folder)? != original_comments {
                return Err(comments_conflict());
            }
            staged_comments
                .persist(comment_path)
                .map(|_| ())
                .map_err(|error| error.error)
        })();
        if let Err(error) = commit_comments {
            if source_path(&folder, file)
                .and_then(|target| read_local_file(&folder, &target, SOURCE_LIMIT))
                .is_ok_and(|bytes| bytes == edited.as_bytes())
                && rollback.persist(target).is_ok()
            {
                return Err(error);
            }
            return Err(io::Error::other(format!(
                "Source was saved, but the comment update and source rollback failed: {error}"
            )));
        }
    }
    Ok(())
}

pub(crate) fn stage_file(target: &Path, content: &[u8]) -> io::Result<tempfile::NamedTempFile> {
    let parent = target
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Missing project folder"))?;
    let permissions = fs::metadata(target)?.permissions();
    if permissions.readonly() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "The file is read-only.",
        ));
    }
    let mut file = tempfile::Builder::new()
        .prefix(".refract-save-")
        .tempfile_in(parent)?;
    file.write_all(content)?;
    file.as_file().set_permissions(permissions)?;
    file.as_file().sync_all()?;
    Ok(file)
}

pub(crate) fn project_directory(projects_dir: &Path, project: &Project) -> io::Result<PathBuf> {
    if !is_project_id(&project.id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid project ID",
        ));
    }
    let projects_dir = projects_dir.canonicalize()?;
    let project_dir = projects_dir.join(&project.id);
    if !fs::symlink_metadata(&project_dir)?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid project folder",
        ));
    }
    Ok(project_dir)
}

/// Accept legacy project IDs, including uppercase hexadecimal digits.
pub fn is_project_id(id: &str) -> bool {
    id.len() == 36
        && id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
}

pub(crate) fn valid_project_component(name: &str) -> bool {
    ProjectFilePath::validate_component(name).is_ok()
}

pub(crate) fn read_local_file(folder: &Path, path: &Path, limit: usize) -> io::Result<Vec<u8>> {
    let too_large = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("File exceeds the {} KiB preview limit", limit / 1024),
        )
    };
    let file = open_local_file(folder, path)?;
    if file.metadata()?.len() > limit as u64 {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(too_large());
    }
    Ok(bytes)
}

pub fn open_local_file(folder: &Path, path: &Path) -> io::Result<File> {
    let folder = folder.canonicalize()?;
    let path = path.canonicalize()?;
    if !path.starts_with(&folder) || !fs::metadata(&path)?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "File is outside the project or is not a regular file",
        ));
    }
    File::open(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const LEGACY_ID: &str = "b3b9ffb5-13c0-4d22-b427-54520347684a";
    const IMPORTED_ID: &str = "cd220285-8dd2-57d7-b847-aec2740c249a";

    fn write_metadata(root: &Path, folder_id: &str, metadata: serde_json::Value) -> PathBuf {
        let folder = root.join(folder_id);
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join(".refract.json"), metadata.to_string()).unwrap();
        folder
    }

    /// Make a directory link that does not need Developer Mode on Windows: a
    /// junction is a reparse point, so it is skipped like a symlink.
    fn link_directory(target: &Path, link: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .status()
                .expect("Could not run mklink for the test link");
            assert!(status.success(), "Could not create the test junction");
        }
    }

    #[test]
    fn opens_legacy_and_imported_projects_without_creating_files() {
        let root = tempfile::tempdir().unwrap();
        let absent = root.path().join("absent");
        assert!(list_projects(&absent).unwrap().is_empty());
        assert!(!absent.exists());

        let legacy = write_metadata(
            root.path(),
            LEGACY_ID,
            json!({"id": LEGACY_ID, "name": "A paper"}),
        );
        fs::write(legacy.join("main.tex"), "Legacy source").unwrap();
        let imported = write_metadata(
            root.path(),
            IMPORTED_ID,
            json!({"id": IMPORTED_ID, "name": "B paper", "rootFile": r"paper\draft.TeX", "engine": "xelatex"}),
        );
        fs::create_dir(imported.join("paper")).unwrap();
        fs::write(imported.join("paper/draft.TeX"), "Imported source").unwrap();
        let projects = list_projects(root.path()).unwrap();
        assert_eq!(projects.len(), 2);
        assert_eq!(
            read_source(root.path(), &projects[0], projects[0].root_file()).unwrap(),
            "Legacy source"
        );
        assert_eq!(
            read_source(root.path(), &projects[1], projects[1].root_file()).unwrap(),
            "Imported source"
        );
    }

    #[test]
    fn opens_a_legacy_project_with_an_uppercase_id() {
        let root = tempfile::tempdir().unwrap();
        let id = LEGACY_ID.to_ascii_uppercase();
        let folder = write_metadata(root.path(), &id, json!({"id": id, "name": "Paper"}));
        fs::write(folder.join("main.tex"), "Legacy source").unwrap();
        let project = list_projects(root.path()).unwrap().pop().unwrap();
        assert_eq!(project.id, id);
        assert_eq!(
            read_source(root.path(), &project, "main.tex").unwrap(),
            "Legacy source"
        );
    }

    #[test]
    fn opens_nested_text_from_the_visible_project_tree() {
        let root = tempfile::tempdir().unwrap();
        let folder = write_metadata(
            root.path(),
            LEGACY_ID,
            json!({"id": LEGACY_ID, "name": "Paper"}),
        );
        fs::create_dir(folder.join("sections")).unwrap();
        fs::create_dir(folder.join(".refract-build")).unwrap();
        fs::write(folder.join("main.tex"), "Main document").unwrap();
        fs::write(folder.join("sections/abstract.tex"), "Nested document").unwrap();
        fs::write(folder.join("references.bib"), "@book{example}").unwrap();
        fs::write(folder.join(".refract-build/output.pdf"), b"%PDF-1.7").unwrap();
        let project = list_projects(root.path()).unwrap().pop().unwrap();
        let tree = project_tree(root.path(), &project).unwrap();
        assert_eq!(
            tree.iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            ["sections", "main.tex", "references.bib"]
        );
        let child = &tree[0].children.as_ref().unwrap()[0];
        assert_eq!(child.path, "sections/abstract.tex");
        assert_eq!(
            read_source(root.path(), &project, &child.path).unwrap(),
            "Nested document"
        );
        assert_eq!(
            read_source(root.path(), &project, "references.bib").unwrap(),
            "@book{example}"
        );
    }

    #[test]
    fn lists_the_newest_projects_first() {
        let root = tempfile::tempdir().unwrap();
        write_metadata(
            root.path(),
            LEGACY_ID,
            json!({"id": LEGACY_ID, "name": "A paper", "created": "2026-01-01T19:25:30.000Z"}),
        );
        write_metadata(
            root.path(),
            IMPORTED_ID,
            json!({"id": IMPORTED_ID, "name": "B paper", "created": "2026-04-08T08:25:30.000Z"}),
        );
        let projects = list_projects(root.path()).unwrap();
        assert_eq!(projects[0].id, IMPORTED_ID);
        assert_eq!(projects[1].id, LEGACY_ID);
    }

    #[test]
    fn skips_linked_folders_in_the_project_tree() {
        let root = tempfile::tempdir().unwrap();
        let folder = write_metadata(
            root.path(),
            LEGACY_ID,
            json!({"id": LEGACY_ID, "name": "Paper"}),
        );
        fs::write(folder.join("main.tex"), "Main document").unwrap();
        let outside = root.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("secret.tex"), "Outside document").unwrap();
        link_directory(&outside, &folder.join("linked"));
        let project = list_projects(root.path()).unwrap().pop().unwrap();

        let tree = project_tree(root.path(), &project).unwrap();
        let names = tree
            .iter()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, ["main.tex"], "linked folder was traversed");
    }

    #[test]
    fn sorts_projects_by_utc_instant_across_timezone_offsets() {
        let root = tempfile::tempdir().unwrap();
        // 02:00+02:00 is 00:00Z, one hour before 01:00Z, but the raw RFC 3339
        // strings compare the other way around.
        write_metadata(
            root.path(),
            LEGACY_ID,
            json!({
                "id": LEGACY_ID,
                "name": "Earlier",
                "created": "2026-01-01T02:00:00+02:00",
            }),
        );
        write_metadata(
            root.path(),
            IMPORTED_ID,
            json!({
                "id": IMPORTED_ID,
                "name": "Later",
                "created": "2026-01-01T01:00:00Z",
            }),
        );

        let projects = list_projects(root.path()).unwrap();
        assert_eq!(
            projects
                .iter()
                .map(|project| project.id.as_str())
                .collect::<Vec<_>>(),
            [IMPORTED_ID, LEGACY_ID]
        );
    }

    #[test]
    fn skips_trash_malformed_records_and_mismatched_ids() {
        let root = tempfile::tempdir().unwrap();
        write_metadata(
            root.path(),
            ".refract-project-trash",
            json!({"id": LEGACY_ID, "name": "Deleted"}),
        );
        write_metadata(
            root.path(),
            IMPORTED_ID,
            json!({"id": LEGACY_ID, "name": "Mismatched"}),
        );
        let broken = root.path().join(LEGACY_ID);
        fs::create_dir(&broken).unwrap();
        fs::write(broken.join(".refract.json"), "{broken").unwrap();
        assert!(list_projects(root.path()).unwrap().is_empty());
    }

    #[test]
    fn rejects_paths_outside_the_project_and_bounds_large_files() {
        let root = tempfile::tempdir().unwrap();
        let folder = write_metadata(
            root.path(),
            LEGACY_ID,
            json!({"id": LEGACY_ID, "name": "Paper"}),
        );
        let project = list_projects(root.path()).unwrap().pop().unwrap();
        for path in [
            "../outside.tex",
            r"..\outside.tex",
            "/absolute.tex",
            r"C:\outside.tex",
            "main.tex:stream",
            ".refract.json",
            ".refract-build/output.pdf",
        ] {
            assert_eq!(
                read_source(root.path(), &project, path).unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
                "{path}"
            );
        }
        File::create(folder.join("main.tex"))
            .unwrap()
            .set_len(SOURCE_LIMIT as u64 + 1)
            .unwrap();
        assert_eq!(
            read_source(root.path(), &project, "main.tex")
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        fs::write(folder.join("main.tex"), [0xff]).unwrap();
        assert_eq!(
            read_source(root.path(), &project, "main.tex")
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        fs::write(folder.join("document.pdf"), b"%PDF-1.7").unwrap();
        assert_eq!(
            read_source(root.path(), &project, "document.pdf")
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn saves_source_and_updates_existing_comment_anchors() {
        let root = tempfile::tempdir().unwrap();
        let folder = write_metadata(
            root.path(),
            LEGACY_ID,
            json!({"id": LEGACY_ID, "name": "Paper"}),
        );
        let source = folder.join("main.tex");
        let comments_path = folder.join(".refract-comments.json");
        let before = "😀 An abstract\r\n";
        let after = "Added\r\n😀 An abstract\r\n";
        fs::write(&source, before).unwrap();
        fs::write(
            &comments_path,
            json!([{
                "id": "one", "file": "main.tex", "quote": "abstract", "text": "Review",
                "extraMetadata": {"keep": true},
                "anchor": {
                    "start": 6, "end": 14, "prefix": "😀 An ", "suffix": "\n",
                    "sourceHash": "", "status": "attached",
                }
            }])
            .to_string(),
        )
        .unwrap();
        let project = list_projects(root.path()).unwrap().pop().unwrap();

        save_source(root.path(), &project, "main.tex", before, after).unwrap();
        assert_eq!(fs::read_to_string(&source).unwrap(), after);
        let raw_comments = fs::read(&comments_path).unwrap();
        let metadata: serde_json::Value = serde_json::from_slice(&raw_comments).unwrap();
        assert_eq!(metadata[0]["anchor"]["start"], 12);
        assert_eq!(metadata[0]["extraMetadata"]["keep"], true);
        let comments = crate::comments::read_comments(root.path(), &project).unwrap();
        assert_eq!(comments[0].source_position(after), Some((1, 5)));

        fs::write(&source, "An external edit").unwrap();
        assert_eq!(
            save_source(root.path(), &project, "main.tex", after, "A stale draft")
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read_to_string(source).unwrap(), "An external edit");
        assert_eq!(fs::read(comments_path).unwrap(), raw_comments);
    }

    #[test]
    fn leaves_source_untouched_when_comments_cannot_be_loaded() {
        let root = tempfile::tempdir().unwrap();
        let folder = write_metadata(
            root.path(),
            LEGACY_ID,
            json!({"id": LEGACY_ID, "name": "Paper"}),
        );
        let source = folder.join("main.tex");
        fs::write(&source, "Original").unwrap();
        fs::write(folder.join(".refract-comments.json"), "invalid JSON").unwrap();
        let project = list_projects(root.path()).unwrap().pop().unwrap();
        assert!(save_source(root.path(), &project, "main.tex", "Original", "Edited").is_err());
        assert_eq!(fs::read_to_string(source).unwrap(), "Original");
    }

    #[test]
    fn rejects_project_trees_beyond_the_depth_cap() {
        let root = tempfile::tempdir().unwrap();
        let folder = write_metadata(
            root.path(),
            LEGACY_ID,
            json!({"id": LEGACY_ID, "name": "Paper"}),
        );
        #[cfg(windows)]
        let base = Path::new(&format!(r"\\?\{}", folder.display())).to_path_buf();
        #[cfg(not(windows))]
        let base = folder.clone();
        let deep = base.join("a").join("a/".repeat(150));
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("leaf.tex"), "Leaf").unwrap();
        let project = list_projects(root.path()).unwrap().pop().unwrap();
        assert!(project_tree(root.path(), &project).is_err());
        fs::remove_dir_all(base.join("a")).unwrap();
    }
}
