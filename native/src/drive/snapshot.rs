use crate::{Project, ProjectFilePath};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{Cursor, Read},
    path::Path,
};
use zip::{CompressionMethod, ZipArchive, ZipWriter, write::SimpleFileOptions};

const COMPRESSED: usize = 128 * 1024 * 1024;
const EXPANDED: u64 = 512 * 1024 * 1024;
const ENTRIES: usize = 20_000;

pub enum Install<'a> {
    New,
    Replace(&'a str),
    Copy(&'a str),
}

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}
fn allowed(name: &str, directory: bool) -> bool {
    if name == ".refract.json" || name == ".refract-comments.json" {
        return !directory;
    }
    if name == ".refract-versions" {
        return directory;
    }
    if let Some(child) = name.strip_prefix(".refract-versions/") {
        return !directory
            && child.rsplit_once('.').is_some_and(|(id, ext)| {
                crate::is_project_id(id) && matches!(ext, "json" | "zip")
            });
    }
    !name.is_empty() && !name.contains('\\') && ProjectFilePath::new(name).is_ok()
}

fn check_unique(seen: &mut HashSet<String>, name: &str) -> Result<(), String> {
    if !seen.insert(name.to_lowercase()) {
        return Err(format!(
            "Duplicate path or case-insensitive filename conflict: {name}"
        ));
    }
    Ok(())
}

fn collect(
    root: &Path,
    dir: &Path,
    entries: &mut Vec<(String, bool)>,
    size: &mut u64,
) -> Result<(), String> {
    for entry in fs::read_dir(dir).map_err(err)? {
        let entry = entry.map_err(err)?;
        let path = entry.path();
        let rel = path.strip_prefix(root).map_err(err)?;
        let Some(name) = rel
            .to_str()
            .map(|s| s.replace(std::path::MAIN_SEPARATOR, "/"))
        else {
            return Err("Invalid project filename".into());
        };
        let meta = fs::symlink_metadata(&path).map_err(err)?;
        let directory = meta.is_dir();
        if !allowed(&name, directory) {
            continue;
        }
        if crate::project_management::is_link(&meta) || (!directory && !meta.is_file()) {
            return Err("Project contains a link or unsupported file".into());
        }
        entries.push((name, directory));
        if entries.len() > ENTRIES {
            return Err("Project has too many entries".into());
        }
        if directory {
            collect(root, &path, entries, size)?;
        } else {
            *size = size.checked_add(meta.len()).ok_or("Project is too large")?;
            if *size > EXPANDED {
                return Err("Project is too large".into());
            }
        }
    }
    Ok(())
}

pub fn pack(projects: &Path, project: &Project) -> Result<Vec<u8>, String> {
    recover(projects, &project.id)?;
    let root = crate::project_directory(projects, project).map_err(err)?;
    let mut entries = Vec::new();
    let mut size = 0;
    collect(&root, &root, &mut entries, &mut size)?;
    let mut seen = HashSet::new();
    for (name, _) in &entries {
        check_unique(&mut seen, name)?;
    }
    entries.sort();
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let opts = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .unix_permissions(0o644);
    let mut actual_size = 0u64;
    for (name, directory) in entries {
        if directory {
            zip.add_directory(format!("{name}/"), opts).map_err(err)?;
        } else {
            zip.start_file(&name, opts).map_err(err)?;
            let mut file = crate::open_local_file(&root, &root.join(&name)).map_err(err)?;
            if !crate::project_management::has_one_link(&file).map_err(err)? {
                return Err("Project contains a hard link".into());
            }
            let copied = std::io::copy(
                &mut Read::by_ref(&mut file).take(EXPANDED - actual_size + 1),
                &mut zip,
            )
            .map_err(err)?;
            actual_size += copied;
            if actual_size > EXPANDED {
                return Err("Project is too large".into());
            }
        }
    }
    let bytes = zip.finish().map_err(err)?.into_inner();
    if bytes.len() > COMPRESSED {
        return Err("Snapshot is too large".into());
    }
    Ok(bytes)
}

fn recover(projects: &Path, id: &str) -> Result<(), String> {
    if !crate::is_project_id(id) {
        return Err("Invalid project id".into());
    }
    let target = projects.join(id);
    let backup = projects.join(format!(".refract-drive-backup-{id}"));
    if backup.try_exists().map_err(err)? {
        let meta = fs::symlink_metadata(&backup).map_err(err)?;
        if crate::project_management::is_link(&meta) || !meta.is_dir() {
            return Err("Invalid snapshot recovery directory".into());
        }
        let valid_identity = |dir: &Path| {
            let bytes =
                crate::read_local_file(dir, &dir.join(".refract.json"), crate::METADATA_LIMIT)
                    .map_err(err)?;
            let project: Project = serde_json::from_slice(&bytes).map_err(err)?;
            if project.id != id {
                return Err("Recovery folder identity mismatch".to_string());
            }
            Ok(())
        };
        valid_identity(&backup)?;
        if target.try_exists().map_err(err)? {
            valid_identity(&target)?;
            fs::remove_dir_all(&backup).map_err(err)?;
        } else {
            crate::project_entries::rename_without_replacement(&backup, &target).map_err(err)?;
        }
    }
    Ok(())
}

/// Recover interrupted replacements before enumerating projects.
pub(super) fn recover_all(projects: &Path) -> Result<(), String> {
    let entries = match fs::read_dir(projects) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(err(e)),
    };
    for entry in entries {
        let entry = entry.map_err(err)?;
        let name = entry.file_name();
        if let Some(id) = name
            .to_str()
            .and_then(|n| n.strip_prefix(".refract-drive-backup-"))
            && crate::is_project_id(id)
        {
            recover(projects, id)?;
        }
    }
    Ok(())
}

// A replacement must retain local-only data (file trash, chat state,
// dotfiles) even when the incoming snapshot removes its parent folder.
fn keep_local_files(source: &Path, stage: &Path) -> Result<(), String> {
    let mut pending = vec![(source.to_path_buf(), false)];
    while let Some((dir, private)) = pending.pop() {
        for entry in fs::read_dir(&dir).map_err(err)? {
            let entry = entry.map_err(err)?;
            let path = entry.path();
            let relative = path.strip_prefix(source).map_err(err)?;
            let metadata = path.symlink_metadata().map_err(err)?;
            if crate::project_management::is_link(&metadata) {
                return Err("Cannot replace a project containing links".into());
            }
            let private = private
                || !relative.to_str().is_some_and(|name| {
                    allowed(
                        &name.replace(std::path::MAIN_SEPARATOR, "/"),
                        metadata.is_dir(),
                    )
                });
            let destination = stage.join(relative);
            if metadata.is_dir() {
                if private {
                    fs::create_dir_all(destination).map_err(err)?;
                }
                pending.push((path, private));
            } else if private {
                if !metadata.is_file() {
                    return Err("Unsupported local file".into());
                }
                fs::create_dir_all(destination.parent().unwrap()).map_err(err)?;
                let mut local = crate::open_local_file(source, &path).map_err(err)?;
                let mut copy = File::create_new(destination).map_err(err)?;
                std::io::copy(&mut local, &mut copy).map_err(err)?;
            }
        }
    }
    Ok(())
}

pub fn install(
    projects: &Path,
    expected_id: &str,
    bytes: &[u8],
    mode: Install<'_>,
) -> Result<Project, String> {
    if !crate::is_project_id(expected_id) || bytes.len() > COMPRESSED {
        return Err("Invalid snapshot".into());
    }
    fs::create_dir_all(projects).map_err(err)?;
    recover(projects, expected_id)?;
    let root = projects.canonicalize().map_err(err)?;
    let stage = tempfile::Builder::new()
        .prefix(".refract-drive-stage-")
        .tempdir_in(&root)
        .map_err(err)?;
    let mut zip = ZipArchive::new(Cursor::new(bytes)).map_err(err)?;
    if zip.len() > ENTRIES {
        return Err("Snapshot has too many entries".into());
    }
    let mut seen = HashSet::new();
    let mut total = 0u64;
    for index in 0..zip.len() {
        let mut entry = zip.by_index(index).map_err(err)?;
        let directory = entry.is_dir();
        let raw = entry.name().map_err(err)?.into_owned();
        let name = if directory {
            raw.strip_suffix('/').ok_or("Invalid directory")?
        } else {
            raw.as_str()
        };
        if !allowed(name, directory) {
            return Err("Invalid snapshot path".into());
        }
        check_unique(&mut seen, name)?;
        if let Some(mode) = entry.unix_mode() {
            let kind = mode & 0o170000;
            if kind != 0 && kind != if directory { 0o040000 } else { 0o100000 } {
                return Err("Snapshot contains a link".into());
            }
        }
        total = total
            .checked_add(entry.size())
            .ok_or("Snapshot is too large")?;
        if total > EXPANDED {
            return Err("Snapshot is too large".into());
        }
        let path = stage.path().join(name);
        if directory {
            fs::create_dir_all(&path).map_err(err)?;
        } else {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).map_err(err)?;
            }
            let mut file = File::create_new(&path).map_err(err)?;
            let declared = entry.size();
            let copied =
                std::io::copy(&mut entry.by_ref().take(declared + 1), &mut file).map_err(err)?;
            if copied != entry.size() {
                return Err("Invalid snapshot size".into());
            }
            file.sync_all().map_err(err)?;
        }
    }
    let metadata_path = stage.path().join(".refract.json");
    let metadata = fs::read(&metadata_path).map_err(err)?;
    if metadata.len() > crate::METADATA_LIMIT {
        return Err("Invalid project metadata".into());
    }
    let mut value: serde_json::Value = serde_json::from_slice(&metadata).map_err(err)?;
    let mut project: Project = serde_json::from_value(value.clone()).map_err(err)?;
    if project.id != expected_id
        || project.name.trim().is_empty()
        || project.is_tab_draft()
        || project.root_path().is_none()
    {
        return Err("Invalid project metadata".into());
    }
    if let Install::Copy(suffix) = mode {
        let obj = value.as_object_mut().ok_or("Invalid project metadata")?;
        project.id = uuid::Uuid::new_v4().to_string();
        project.name.push_str(suffix);
        obj.insert("id".into(), project.id.clone().into());
        obj.insert("name".into(), project.name.clone().into());
        fs::write(&metadata_path, serde_json::to_vec(&value).map_err(err)?).map_err(err)?;
    }
    project.refresh_derived();
    let target = root.join(&project.id);
    match mode {
        Install::New | Install::Copy(_) => {
            if target.try_exists().map_err(err)? {
                return Err("Project already exists".into());
            }
            crate::project_entries::rename_without_replacement(stage.path(), &target)
                .map_err(err)?;
        }
        Install::Replace(hash) => {
            let current = crate::list_projects(&root)
                .map_err(err)?
                .into_iter()
                .find(|p| p.id == expected_id)
                .ok_or("Project no longer exists")?;
            if blake3::hash(&pack(&root, &current)?).to_hex().as_str() != hash {
                return Err("Project changed during sync".into());
            }
            keep_local_files(&target, stage.path())?;
            let backup = root.join(format!(".refract-drive-backup-{expected_id}"));
            crate::project_entries::rename_without_replacement(&target, &backup).map_err(err)?;
            if let Err(e) =
                crate::project_entries::rename_without_replacement(stage.path(), &target)
            {
                let _ = crate::project_entries::rename_without_replacement(&backup, &target);
                return Err(err(e));
            }
            fs::remove_dir_all(backup).map_err(err)?;
        }
    }
    Ok(project)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn rejects_case_collisions_for_upload_and_restore() {
        let mut seen = HashSet::new();
        check_unique(&mut seen, "Chapter.tex").unwrap();
        assert!(check_unique(&mut seen, "chapter.tex").is_err());
        check_unique(&mut seen, "other/chapter.tex").unwrap();
    }

    #[test]
    fn round_trip_copy_and_guarded_replace() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let p = crate::create_project(a.path(), "Study").unwrap();
        let root = a.path().join(&p.id);
        fs::create_dir(root.join("empty")).unwrap();
        fs::write(root.join(".cache"), "excluded").unwrap();
        fs::write(root.join(".refract-comments.json"), "[]").unwrap();
        let data = pack(a.path(), &p).unwrap();
        assert_eq!(data, pack(a.path(), &p).unwrap());
        let installed = install(b.path(), &p.id, &data, Install::New).unwrap();
        assert_eq!(data, pack(b.path(), &installed).unwrap());
        assert!(b.path().join(&p.id).join("empty").is_dir());
        assert!(!b.path().join(&p.id).join(".cache").exists());
        let private = b.path().join(&p.id).join(".private");
        fs::write(&private, "local only").unwrap();
        install(
            b.path(),
            &p.id,
            &data,
            Install::Replace(blake3::hash(&data).to_hex().as_str()),
        )
        .unwrap();
        assert_eq!(fs::read(private).unwrap(), b"local only");
        let copy = install(b.path(), &p.id, &data, Install::Copy(" (copy)")).unwrap();
        assert_ne!(copy.id, p.id);
        assert_eq!(copy.name, "Study (copy)");
        fs::write(b.path().join(&p.id).join("main.tex"), "local").unwrap();
        let hash = blake3::hash(&data).to_hex().to_string();
        assert!(install(b.path(), &p.id, &data, Install::Replace(&hash)).is_err());
        assert_eq!(
            fs::read(b.path().join(&p.id).join("main.tex")).unwrap(),
            b"local"
        );
    }

    #[test]
    fn rejects_traversal_and_recovers_interrupted_swap() {
        let root = tempfile::tempdir().unwrap();
        let p = crate::create_project(root.path(), "Study").unwrap();
        let data = pack(root.path(), &p).unwrap();
        let backup = root.path().join(format!(".refract-drive-backup-{}", p.id));
        fs::rename(root.path().join(&p.id), &backup).unwrap();
        recover(root.path(), &p.id).unwrap();
        assert_eq!(pack(root.path(), &p).unwrap(), data);
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        zip.start_file("../escape", SimpleFileOptions::default())
            .unwrap();
        zip.write_all(b"bad").unwrap();
        let bad = zip.finish().unwrap().into_inner();
        assert!(install(root.path(), &p.id, &bad, Install::Copy(" copy")).is_err());
        assert!(!root.path().parent().unwrap().join("escape").exists());
    }
}
