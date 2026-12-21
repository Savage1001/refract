use super::{
    ProjectEntryKind, checked_project_directory, invalid_destination,
    relocate::{check_entry, checked_target},
    rename_without_replacement,
};
use crate::{MAX_PROJECT_FILE_DEPTH, Project, ProjectFilePath, project_management::is_link};
use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
};

/// Extensions a dropped file may carry into a project: LaTeX sources
/// and styles, figures, and plain data/text formats the workspace can
/// open or compile with.
const SUPPORTED_PROJECT_DROP_EXTENSIONS: &[&str] = &[
    "tex", "bib", "bst", "cls", "sty", "def", "fd", "ltx", "dtx", "ins", "pdf", "png", "jpg",
    "jpeg", "webp", "svg", "eps", "csv", "tsv", "md", "txt", "json", "yaml", "yml",
];

/// The lowercased extension of `path` when it is a supported
/// project-drop type (case-insensitive), without touching the
/// filesystem or validating the file name.
pub fn supported_project_drop_extension(path: &Path) -> Option<String> {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)?;
    SUPPORTED_PROJECT_DROP_EXTENSIONS
        .contains(&extension.as_str())
        .then_some(extension)
}

/// Whether `path` may be dropped into Project Files: a supported
/// extension (case-insensitive) on a regular, non-linked file whose
/// name passes [`ProjectFilePath::validate_component`] (so reserved
/// Refract names, dotfiles, and separators are rejected). Directories
/// (including macOS `.app` bundles), installers/executables, archives,
/// and unsupported media are rejected. This is the single rule shared
/// by drag-over preview and drop-time enforcement.
pub fn is_supported_project_drop_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    if ProjectFilePath::validate_component(name).is_err() {
        return false;
    }
    let supported = supported_project_drop_extension(path).is_some();
    supported
        && fs::symlink_metadata(path)
            .is_ok_and(|metadata| metadata.is_file() && !is_link(&metadata))
}

/// Split `paths` into those `is_supported_project_drop_file` accepts
/// and those it rejects, preserving order in each half.
pub fn partition_supported_project_drop_files(paths: &[PathBuf]) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let (valid, rejected): (Vec<_>, Vec<_>) = paths
        .iter()
        .cloned()
        .partition(|path| is_supported_project_drop_file(path));
    (valid, rejected)
}

pub fn upload_project_files(
    projects_dir: &Path,
    project: &Project,
    parent: &str,
    sources: &[PathBuf],
) -> io::Result<Vec<ProjectFilePath>> {
    let root = checked_project_directory(projects_dir, project)?;
    let (parent, destination) = upload_destination(&root, parent)?;
    let mut copied = Vec::new();
    for source in sources {
        match upload_file(source, &parent, &destination) {
            Ok(path) => copied.push(path),
            Err(error) if copied.is_empty() => return Err(error),
            Err(error) => {
                return Err(io::Error::new(
                    error.kind(),
                    format!(
                        "Upload stopped after copying {}: {error}",
                        copied.join(", ")
                    ),
                ));
            }
        }
    }
    Ok(copied)
}

pub fn upload_project_folder(
    projects_dir: &Path,
    project: &Project,
    parent: &str,
    source: &Path,
) -> io::Result<ProjectFilePath> {
    let name = upload_name(source)?;
    let root = checked_project_directory(projects_dir, project)?;
    let (parent, destination) = upload_destination(&root, parent)?;
    check_entry(source, ProjectEntryKind::Folder)?;
    let source = source.canonicalize()?;
    if source.starts_with(&root) || root.starts_with(&source) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Choose a folder outside this project",
        ));
    }
    let target = destination.join(name);
    ensure_upload_available(&target, name)?;
    let joined = parent
        .join_component(name)
        .map_err(|_| invalid_destination())?;
    let stage = tempfile::Builder::new()
        .prefix(".refract-upload-")
        .tempdir_in(&destination)?;
    copy_folder(&source, stage.path(), joined.depth())?;
    rename_without_replacement(stage.path(), &target)?;
    let _ = stage.keep();
    Ok(joined)
}

fn upload_destination(root: &Path, parent: &str) -> io::Result<(ProjectFilePath, PathBuf)> {
    let parent = ProjectFilePath::new(parent).map_err(|_| invalid_destination())?;
    let destination = if parent.is_root() {
        root.to_owned()
    } else {
        let path = checked_target(root, &parent)?;
        check_entry(&path, ProjectEntryKind::Folder)?;
        path
    };
    Ok((parent, destination))
}

fn upload_file(
    source: &Path,
    parent: &ProjectFilePath,
    destination: &Path,
) -> io::Result<ProjectFilePath> {
    let name = upload_name(source)?;
    let target = destination.join(name);
    ensure_upload_available(&target, name)?;
    let joined = parent
        .join_component(name)
        .map_err(|_| invalid_destination())?;
    let mut output = tempfile::Builder::new()
        .prefix(".refract-upload-")
        .tempfile_in(destination)?;
    copy_file_to(source, output.as_file_mut())?;
    output
        .persist_noclobber(target)
        .map_err(|error| error.error)?;
    Ok(joined)
}

fn upload_name(source: &Path) -> io::Result<&str> {
    let name = source
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(invalid_destination)?;
    if ProjectFilePath::validate_component(name).is_err() {
        return Err(invalid_destination());
    }
    Ok(name)
}

fn ensure_upload_available(target: &Path, name: &str) -> io::Result<()> {
    match target.symlink_metadata() {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{name} already exists in the destination folder"),
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn copy_folder(source: &Path, destination: &Path, base_depth: usize) -> io::Result<()> {
    // Iterative walk with an explicit depth cap: deeply nested folders are a
    // visible error, never a stack overflow.
    let mut pending = vec![(source.to_path_buf(), destination.to_path_buf(), base_depth)];
    while let Some((source, destination, depth)) = pending.pop() {
        if depth > MAX_PROJECT_FILE_DEPTH {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Folder is nested too deeply",
            ));
        }
        for entry in fs::read_dir(&source)? {
            let entry = entry?;
            if depth == MAX_PROJECT_FILE_DEPTH {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Folder is nested too deeply",
                ));
            }
            let name = entry.file_name();
            if ProjectFilePath::is_refract_reserved(&name.to_string_lossy()) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Reserved file name in folder",
                ));
            }
            let source = entry.path();
            let output = destination.join(&name);
            let info = source.symlink_metadata()?;
            if is_link(&info) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Folders containing links cannot be imported",
                ));
            }
            if info.is_dir() {
                fs::create_dir(&output)?;
                pending.push((source, output, depth + 1));
            } else if info.is_file() {
                copy_file_to(&source, &mut File::create_new(output)?)?;
            } else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Unsupported file in folder",
                ));
            }
        }
    }
    Ok(())
}

fn copy_file_to(path: &Path, output: &mut File) -> io::Result<()> {
    let info = fs::symlink_metadata(path)?;
    if is_link(&info) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Linked files cannot be uploaded",
        ));
    }
    if !info.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Only regular files can be uploaded",
        ));
    }
    let mut source = File::open(path)?;
    io::copy(&mut source, output)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = source.metadata()?.permissions();
        // Keep the source mode and give only the owner additional write access.
        permissions.set_mode(permissions.mode() | 0o200);
        output.set_permissions(permissions)?;
    }
    output.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::create_project;

    #[test]
    fn uploads_multiple_files_until_conflict_and_preserves_the_existing_file() {
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        let folder = projects.join(&project.id).join("chapters/figures");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("diagram.png"), "Original").unwrap();
        let notes = profile.path().join("notes.tex");
        let image = profile.path().join("diagram.png");
        fs::write(&notes, "Notes").unwrap();
        fs::write(&image, [0, 255]).unwrap();
        let error = upload_project_files(
            &projects,
            &project,
            r"chapters\figures",
            &[notes, image.clone()],
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert!(
            error
                .to_string()
                .contains("Upload stopped after copying chapters/figures/notes.tex")
        );
        assert_eq!(
            fs::read_to_string(folder.join("notes.tex")).unwrap(),
            "Notes"
        );
        assert_eq!(
            fs::read_to_string(folder.join("diagram.png")).unwrap(),
            "Original"
        );
        assert!(
            upload_project_files(
                &projects,
                &project,
                "../outside",
                std::slice::from_ref(&image)
            )
            .is_err()
        );
        assert!(upload_project_files(&projects, &project, "missing", &[image]).is_err());
        assert!(!projects.join(&project.id).join("missing").exists());
    }

    #[test]
    fn uploads_folders_with_empty_directories_and_keeps_failed_uploads_out_of_the_tree() {
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        let dir = projects.join(&project.id);
        fs::create_dir(dir.join("chapters")).unwrap();
        let assets = profile.path().join("assets");
        fs::create_dir_all(assets.join("empty/subfolder")).unwrap();
        fs::write(assets.join(".refract-settings"), "Private").unwrap();
        fs::write(assets.join("image.png"), [1, 255]).unwrap();
        fs::write(assets.join(".gitignore"), "ignored\n").unwrap();
        assert!(upload_project_folder(&projects, &project, "chapters", &assets).is_err());
        assert!(fs::read_dir(dir.join("chapters")).unwrap().next().is_none());
        fs::remove_file(assets.join(".refract-settings")).unwrap();
        let imported = upload_project_folder(&projects, &project, "chapters", &assets).unwrap();
        assert_eq!(imported, "chapters/assets");
        let folder = dir.join(imported);
        assert!(folder.join("empty/subfolder").is_dir());
        assert_eq!(fs::read(folder.join("image.png")).unwrap(), [1, 255]);
        assert!(folder.join(".gitignore").exists());
        assert!(upload_project_folder(&projects, &project, "", &dir).is_err());
        assert!(upload_project_folder(&projects, &project, "", profile.path()).is_err());
        assert_eq!(
            upload_project_folder(&projects, &project, "chapters", &assets)
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
    }

    #[test]
    fn rejects_case_insensitive_refract_names_inside_uploaded_folders() {
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        let assets = profile.path().join("assets");
        fs::create_dir_all(assets.join("nested")).unwrap();
        fs::write(assets.join("nested/.REFRACT-settings"), "Private").unwrap();
        fs::write(assets.join("image.png"), [1, 255]).unwrap();
        assert!(upload_project_folder(&projects, &project, "", &assets).is_err());
        assert!(!projects.join(&project.id).join("assets").exists());
    }

    #[test]
    fn single_file_upload_rejects_links() {
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        let real = profile.path().join("real.tex");
        fs::write(&real, "Real").unwrap();
        let link = profile.path().join("link.tex");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, &link).unwrap();
        #[cfg(windows)]
        match std::os::windows::fs::symlink_file(&real, &link) {
            Ok(()) => {}
            Err(error)
                if error.kind() == io::ErrorKind::PermissionDenied
                    || error.raw_os_error() == Some(1314) =>
            {
                return;
            }
            Err(error) => panic!("Could not create test link. {error}"),
        }
        assert!(upload_project_files(&projects, &project, "", &[link]).is_err());
        assert!(!projects.join(&project.id).join("link.tex").exists());
    }

    #[test]
    fn uploads_an_editable_copy_of_a_readonly_source() {
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        let readonly = profile.path().join("locked.tex");
        fs::write(&readonly, "Locked").unwrap();
        let original_permissions = fs::metadata(&readonly).unwrap().permissions();
        let mut permissions = original_permissions.clone();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            permissions.set_mode(0o400);
        }
        #[cfg(windows)]
        permissions.set_readonly(true);
        fs::set_permissions(&readonly, permissions).unwrap();
        let copied = upload_project_files(&projects, &project, "", std::slice::from_ref(&readonly));
        let source_still_readonly = fs::metadata(&readonly).unwrap().permissions().readonly();
        fs::set_permissions(&readonly, original_permissions).unwrap();
        let copied = copied.unwrap();
        assert!(source_still_readonly);
        assert_eq!(copied, [crate::ProjectFilePath::new("locked.tex").unwrap()]);
        let uploaded = projects.join(&project.id).join("locked.tex");
        assert_eq!(fs::read_to_string(&uploaded).unwrap(), "Locked");
        let permissions = fs::metadata(&uploaded).unwrap().permissions();
        assert!(!permissions.readonly());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(permissions.mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn upload_into_a_depth_capped_parent_fails_before_copying() {
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        let deep_parent = "a/".repeat(127) + "a";
        #[cfg(windows)]
        let base =
            Path::new(&format!(r"\\?\{}", projects.join(&project.id).display())).to_path_buf();
        #[cfg(not(windows))]
        let base = projects.join(&project.id);
        fs::create_dir_all(base.join(&deep_parent)).unwrap();
        let source = profile.path().join("notes.tex");
        fs::write(&source, "Notes").unwrap();
        let error = upload_project_files(&projects, &project, &deep_parent, &[source]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(!base.join(&deep_parent).join("notes.tex").exists());
        fs::remove_dir_all(base.join("a")).unwrap();
    }

    #[test]
    fn project_drop_validator_accepts_latex_figure_and_data_files() {
        let profile = tempfile::tempdir().unwrap();
        let root = profile.path();
        for name in [
            "main.tex",
            "refs.BIB",
            "style.bst",
            "class.cls",
            "package.sty",
            "common.def",
            "font.fd",
            "letter.ltx",
            "driver.dtx",
            "install.ins",
            "paper.PDF",
            "figure.png",
            "photo.JPG",
            "image.jpeg",
            "art.webp",
            "plot.svg",
            "curve.eps",
            "data.csv",
            "more.tsv",
            "notes.md",
            "readme.txt",
            "meta.json",
            "config.yaml",
            "settings.yml",
        ] {
            let path = root.join(name);
            fs::write(&path, b"x").unwrap();
            assert!(
                is_supported_project_drop_file(&path),
                "{name} should be supported"
            );
        }
    }

    #[test]
    fn project_drop_validator_rejects_binaries_media_bundles_and_reserved_names() {
        let profile = tempfile::tempdir().unwrap();
        let root = profile.path();
        for name in [
            "installer.dmg",
            "setup.exe",
            "package.pkg",
            "archive.zip",
            "recording.mp4",
            "clip.mov",
            "song.mp3",
            "deck.pptx",
            "no-extension",
            ".refract-settings",
            ".hidden.tex",
        ] {
            let path = root.join(name);
            fs::write(&path, b"x").unwrap();
            assert!(
                !is_supported_project_drop_file(&path),
                "{name} should be rejected"
            );
        }
        let folder = root.join("chapters.tex");
        fs::create_dir(&folder).unwrap();
        assert!(!is_supported_project_drop_file(&folder));
        let bundle = root.join("Zotero.app");
        fs::create_dir_all(bundle.join("Contents")).unwrap();
        assert!(!is_supported_project_drop_file(&bundle));
        assert!(!is_supported_project_drop_file(&root.join("missing.tex")));
    }

    #[test]
    fn project_drop_partition_splits_mixed_batches_in_order() {
        let profile = tempfile::tempdir().unwrap();
        let root = profile.path();
        let good = root.join("main.tex");
        let bad = root.join("installer.dmg");
        let also_good = root.join("figure.png");
        for path in [&good, &bad, &also_good] {
            fs::write(path, b"x").unwrap();
        }
        let (valid, rejected) =
            partition_supported_project_drop_files(&[good.clone(), bad.clone(), also_good.clone()]);
        assert_eq!(valid, [good, also_good]);
        assert_eq!(rejected, [bad]);
    }

    #[test]
    fn copy_folder_rejects_excessive_depth() {
        let profile = tempfile::tempdir().unwrap();
        #[cfg(windows)]
        let base = Path::new(&format!(r"\\?\{}", profile.path().display())).to_path_buf();
        #[cfg(not(windows))]
        let base = profile.path().to_path_buf();
        let source = base.join("src");
        let deep = source.join("a").join("a/".repeat(150));
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("leaf.tex"), "Leaf").unwrap();
        let destination = base.join("dest");
        fs::create_dir(&destination).unwrap();
        let error = copy_folder(&source, &destination, 0).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        fs::remove_dir_all(source.join("a")).unwrap();
    }

    #[test]
    fn upload_folder_rejects_combined_depth_beyond_cap() {
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        let parent = "p/".repeat(99) + "p";
        #[cfg(windows)]
        let base =
            Path::new(&format!(r"\\?\{}", projects.join(&project.id).display())).to_path_buf();
        #[cfg(not(windows))]
        let base = projects.join(&project.id);
        fs::create_dir_all(base.join(&parent)).unwrap();

        #[cfg(windows)]
        let stage_base = Path::new(&format!(r"\\?\{}", profile.path().display())).to_path_buf();
        #[cfg(not(windows))]
        let stage_base = profile.path().to_path_buf();
        let source = stage_base.join("src");
        let deep = source.join("d/".repeat(49) + "d");
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("leaf.tex"), "Leaf").unwrap();

        let error = upload_project_folder(&projects, &project, &parent, &source).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(fs::read_dir(base.join(&parent)).unwrap().next().is_none());
        fs::remove_dir_all(base.join("p")).unwrap();
        fs::remove_dir_all(source).unwrap();
    }
}
