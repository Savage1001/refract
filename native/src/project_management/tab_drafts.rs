use super::{
    DEFAULT_NAME, DEFAULT_SOURCE, METADATA_LIMIT, PROJECT_METADATA_WRITE, Project,
    checked_project_directory, invalid_metadata, is_link, is_project_id, move_project,
    new_metadata, persist_project_metadata, publish_blank_project, read_local_file,
    read_project_metadata,
};
use crate::project_entries::rename_without_replacement;
use serde_json::{Map, Value};
use std::{fs, io, path::Path};

const DRAFT: &str = "tabDraft";
const DISCARD_PREFIX: &str = ".refract-tab-discard-";
const CLEANUP_PREFIX: &str = ".refract-tab-cleanup-";
const PRESERVED_PREFIX: &str = ".refract-tab-preserved-";

/// Create a working project that stays out of the library until it has edits.
pub fn create_tab_project(projects_dir: &Path) -> io::Result<Project> {
    let mut fields = new_metadata(DEFAULT_NAME);
    fields.insert(DRAFT.into(), Value::Bool(true));
    publish_blank_project(projects_dir, &fields)
}

/// Keep edited projects and permanently remove untouched tab drafts.
/// Ordinary projects and already promoted drafts are returned unchanged.
pub fn finalize_tab_project(projects_dir: &Path, project: &Project) -> io::Result<Option<Project>> {
    let _write = PROJECT_METADATA_WRITE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let folder = checked_project_directory(projects_dir, project)?;
    let (current, original) = read_project(&folder, &project.id)?;
    if !current.is_tab_draft() {
        return Ok(Some(current));
    }
    if !is_untouched(&folder, &current, &original) {
        return promote(&folder, &original).map(Some);
    }

    // Detach the directory before checking again. Workspace writers using the
    // project ID can no longer reach it, and changes made during the move can
    // still be carried back into the library.
    let staged = folder.with_file_name(format!("{DISCARD_PREFIX}{}", current.id));
    move_project(&folder, &staged, &current.id)?;
    if is_untouched(&staged, &current, &original) {
        // Record the decision before deleting any contents. A partial delete
        // must be resumed at startup without reclassifying the draft as edited.
        let cleanup = folder.with_file_name(format!("{CLEANUP_PREFIX}{}", current.id));
        if let Err(error) = move_project(&staged, &cleanup, &current.id) {
            move_project(&staged, &folder, &current.id)?;
            return Err(error);
        }
        if let Err(error) = fs::remove_dir_all(cleanup) {
            eprintln!("Couldn’t finish cleaning up an unused project tab: {error}");
        }
        return Ok(None);
    }

    move_project(&staged, &folder, &current.id)?;
    let (current, original) = read_project(&folder, &current.id)?;
    if current.is_tab_draft() {
        promote(&folder, &original).map(Some)
    } else {
        Ok(Some(current))
    }
}

/// Settle abandoned tab drafts at startup and report recoveries and failures.
pub fn recover_tab_projects(projects_dir: &Path) -> io::Result<Vec<String>> {
    let root = match projects_dir.canonicalize() {
        Ok(root) => root,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut warnings = Vec::new();
    let entries: Vec<_> = fs::read_dir(&root)?.collect();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                warnings.push(format!(
                    "Couldn't inspect a project for tab recovery: {error}"
                ));
                continue;
            }
        };
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if let Some(id) = name
            .strip_prefix(CLEANUP_PREFIX)
            .filter(|id| is_project_id(id))
        {
            let path = entry.path();
            let cleanup = path.symlink_metadata().and_then(|info| {
                if info.is_dir() && !is_link(&info) {
                    fs::remove_dir_all(path)
                } else {
                    Err(invalid_metadata())
                }
            });
            if let Err(error) = cleanup {
                warnings.push(format!(
                    "Couldn't clean up unused tab project {id}: {error}"
                ));
            }
            continue;
        }
        let id = name.strip_prefix(DISCARD_PREFIX).unwrap_or(name);
        if !is_project_id(id) {
            continue;
        }
        match recover_project(&root, &entry.path(), id, name != id) {
            Ok(Some(project)) => {
                warnings.push(format!("Recovered tab project \"{}\".", project.name))
            }
            Ok(None) => {}
            Err(error) => warnings.push(format!("Couldn't recover tab project {id}: {error}")),
        }
    }
    warnings.sort();
    warnings.dedup();
    Ok(warnings)
}

fn recover_project(
    root: &Path,
    folder: &Path,
    id: &str,
    staged: bool,
) -> io::Result<Option<Project>> {
    let info = match folder.symlink_metadata() {
        Ok(info) => info,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !info.is_dir() || is_link(&info) {
        return Ok(None);
    }
    let (project, _) = match read_project(folder, id) {
        Err(error) if error.kind() == io::ErrorKind::NotFound && !staged => return Ok(None),
        result => result?,
    };
    if staged {
        move_staged_into_place(folder, &root.join(id), id)?;
    }
    if project.is_tab_draft() {
        finalize_tab_project(root, &project)
    } else {
        Ok(staged.then_some(project))
    }
}

/// Move a staged project into place at startup. If a writer recreated an
/// empty or build-only placeholder at the destination while the project
/// was detached, preserve that placeholder under a reserved sibling name
/// (without replacing anything) so the staged project can move in; any
/// other existing destination is left untouched and reported. If moving
/// the staged project then fails, the placeholder is named back only
/// when the destination is still absent, so nothing is overwritten.
fn move_staged_into_place(source: &Path, target: &Path, id: &str) -> io::Result<()> {
    match move_project(source, target, id) {
        Err(error)
            if error.kind() == io::ErrorKind::AlreadyExists
                && is_empty_or_build_only_placeholder(target) =>
        {
            let preserved = target.with_file_name(format!("{PRESERVED_PREFIX}{}", id));
            rename_without_replacement(target, &preserved)?;
            match move_project(source, target, id) {
                Ok(()) => Ok(()),
                Err(error) => {
                    let _ = rename_without_replacement(&preserved, target);
                    Err(error)
                }
            }
        }
        result => result,
    }
}

fn is_empty_or_build_only_placeholder(path: &Path) -> bool {
    let Ok(info) = path.symlink_metadata() else {
        return false;
    };
    if !info.is_dir() || is_link(&info) {
        return false;
    }
    let Ok(entries) = fs::read_dir(path) else {
        return false;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return false;
        };
        if entry.file_name().to_str() != Some(".refract-build") {
            return false;
        }
        let Ok(info) = entry.path().symlink_metadata() else {
            return false;
        };
        if !info.is_dir() || is_link(&info) {
            return false;
        }
    }
    true
}

fn read_project(folder: &Path, id: &str) -> io::Result<(Project, Vec<u8>)> {
    let bytes = read_project_metadata(folder, &folder.join(".refract.json"))?;
    let mut project: Project = serde_json::from_slice(&bytes)?;
    if project.id != id {
        return Err(invalid_metadata());
    }
    project.refresh_derived();
    Ok((project, bytes))
}

fn promote(folder: &Path, original: &[u8]) -> io::Result<Project> {
    let mut fields: Map<String, Value> = serde_json::from_slice(original)?;
    if fields.remove(DRAFT) != Some(Value::Bool(true)) {
        return Err(invalid_metadata());
    }
    persist_project_metadata(folder, original, &fields)
}

fn is_untouched(folder: &Path, project: &Project, original: &[u8]) -> bool {
    let check = || -> io::Result<bool> {
        let fields: Map<String, Value> = serde_json::from_slice(original)?;
        if project.name != DEFAULT_NAME
            || !fields
                .keys()
                .all(|key| matches!(key.as_str(), "id" | "name" | "created" | DRAFT))
            || read_project_metadata(folder, &folder.join(".refract.json"))? != original
        {
            return Ok(false);
        }
        let mut found_source = false;
        for entry in fs::read_dir(folder)? {
            let path = entry?.path();
            let info = path.symlink_metadata()?;
            if is_link(&info) {
                return Ok(false);
            }
            let untouched = match path.file_name().and_then(|name| name.to_str()) {
                Some("main.tex") if info.is_file() => {
                    found_source = read_local_file(folder, &path, DEFAULT_SOURCE.len())?
                        == DEFAULT_SOURCE.as_bytes();
                    found_source
                }
                Some(".refract.json" | ".refract-lock") => info.is_file(),
                Some(".refract-build") => info.is_dir(),
                Some(".refract-versions") if info.is_dir() => {
                    crate::versions::has_only_starter_history(folder, DEFAULT_SOURCE)?
                }
                Some(".refract-chat.json") => empty_json(folder, &path, empty_chat)?,
                Some(".refract-comments.json") => empty_json(folder, &path, empty_array)?,
                Some(".refract-chats") if info.is_dir() => {
                    empty_chat_directory(folder, &path, false)?
                }
                Some(".refract-native-drafts") if info.is_dir() => {
                    empty_chat_directory(folder, &path, true)?
                }
                Some(".refract-attachments") if info.is_dir() => {
                    fs::read_dir(path)?.next().is_none()
                }
                _ => false,
            };
            if !untouched {
                return Ok(false);
            }
        }
        Ok(found_source)
    };
    // Unknown or unreadable data is enough to keep the project.
    check().unwrap_or(false)
}

fn empty_chat_directory(root: &Path, directory: &Path, drafts: bool) -> io::Result<bool> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_str().unwrap_or_default();
        let empty = if !drafts && name == "sidebar.json" {
            empty_json(root, &entry.path(), empty_sidebar)?
        } else if let Some(id) = name.strip_suffix(".json")
            && (id == "default" || is_project_id(id))
        {
            empty_json(
                root,
                &entry.path(),
                if drafts { empty_draft } else { empty_chat },
            )?
        } else {
            false
        };
        if !empty {
            return Ok(false);
        }
    }
    Ok(true)
}

fn empty_json(root: &Path, path: &Path, is_empty: fn(&Value) -> bool) -> io::Result<bool> {
    let info = path.symlink_metadata()?;
    if !info.is_file() || is_link(&info) {
        return Ok(false);
    }
    let bytes = read_local_file(root, path, METADATA_LIMIT)?;
    Ok(is_empty(&serde_json::from_slice(&bytes)?))
}

fn empty_array(value: &Value) -> bool {
    value.as_array().is_some_and(Vec::is_empty)
}

fn empty_chat(value: &Value) -> bool {
    value.as_object().is_some_and(|fields| {
        fields.iter().all(|(key, value)| match key.as_str() {
            "messages" => empty_array(value),
            "sessionId" | "title" | "provider" => value.is_null(),
            _ => false,
        })
    })
}

fn empty_draft(value: &Value) -> bool {
    value.as_object().is_some_and(|fields| {
        fields.iter().all(|(key, value)| match key.as_str() {
            "text" => value.as_str().is_some_and(|text| text.trim().is_empty()),
            "attachments" => empty_array(value),
            "provider" => value.is_null() || value.is_string(),
            _ => false,
        })
    })
}

fn empty_sidebar(value: &Value) -> bool {
    value.as_object().is_some_and(|fields| {
        fields.iter().all(|(key, value)| match key.as_str() {
            "pinned" | "recent" => empty_array(value),
            "opened" => value.is_object(),
            _ => false,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{list_deleted_projects, list_projects, read_source, rename_project};

    #[test]
    fn default_tab_projects_work_without_appearing_in_the_library_or_trash() {
        let root = tempfile::tempdir().unwrap();
        let project = create_tab_project(root.path()).unwrap();
        let folder = root.path().join(&project.id);
        assert_eq!(
            read_source(root.path(), &project, "main.tex").unwrap(),
            DEFAULT_SOURCE
        );
        assert!(list_projects(root.path()).unwrap().is_empty());
        for directory in [".refract-build", ".refract-chats", ".refract-native-drafts"] {
            fs::create_dir(folder.join(directory)).unwrap();
        }
        for (file, contents) in [
            (".refract-build/main.pdf", "output"),
            (".refract-lock", ""),
            (".refract-comments.json", "[]"),
            (".refract-chat.json", r#"{"sessionId":null,"messages":[]}"#),
            (
                ".refract-chats/sidebar.json",
                r#"{"opened":{},"pinned":[],"recent":[]}"#,
            ),
            (
                ".refract-native-drafts/default.json",
                r#"{"text":" ","attachments":[]}"#,
            ),
        ] {
            fs::write(folder.join(file), contents).unwrap();
        }
        crate::versions::snapshot_project(root.path(), &project).unwrap();
        assert!(
            finalize_tab_project(root.path(), &project)
                .unwrap()
                .is_none()
        );
        assert!(!folder.exists());
        assert!(list_deleted_projects(root.path()).unwrap().is_empty());
    }

    #[test]
    fn closing_a_reverted_draft_keeps_its_edited_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let project = create_tab_project(root.path()).unwrap();
        let source = root.path().join(&project.id).join("main.tex");
        crate::versions::snapshot_project(root.path(), &project).unwrap();
        fs::write(&source, "previous edit").unwrap();
        let edited = crate::versions::snapshot_project(root.path(), &project).unwrap();
        fs::write(&source, DEFAULT_SOURCE).unwrap();
        crate::versions::snapshot_project(root.path(), &project).unwrap();

        let saved = finalize_tab_project(root.path(), &project)
            .unwrap()
            .unwrap();
        assert_eq!(list_projects(root.path()).unwrap()[0].id, saved.id);
        crate::versions::restore_version_file(root.path(), &saved, &edited.id, "main.tex").unwrap();
        assert_eq!(
            read_source(root.path(), &saved, "main.tex").unwrap(),
            "previous edit"
        );
    }

    #[test]
    fn source_layout_metadata_and_sidecar_changes_promote() {
        let root = tempfile::tempdir().unwrap();
        for (file, contents) in [
            ("main.tex", "edited"),
            ("figure.png", ""),
            (".refract-comments.json", r#"[{"text":"feedback"}]"#),
            (
                ".refract-chat.json",
                r#"{"messages":[{"role":"user","text":"hello"}]}"#,
            ),
            (
                ".refract-native-drafts/default.json",
                r#"{"text":"hello","attachments":[]}"#,
            ),
        ] {
            let project = create_tab_project(root.path()).unwrap();
            let folder = root.path().join(&project.id);
            let changed = folder.join(file);
            fs::create_dir_all(changed.parent().unwrap()).unwrap();
            fs::write(&changed, contents).unwrap();
            let promoted = finalize_tab_project(root.path(), &project)
                .unwrap()
                .unwrap();
            assert_eq!(promoted.id, project.id);
            assert_eq!(fs::read_to_string(changed).unwrap(), contents);
            let metadata: Value =
                serde_json::from_slice(&fs::read(folder.join(".refract.json")).unwrap()).unwrap();
            assert!(metadata.get(DRAFT).is_none());
        }
        let project = create_tab_project(root.path()).unwrap();
        rename_project(root.path(), &project, "Paper").unwrap();
        let promoted = finalize_tab_project(root.path(), &project)
            .unwrap()
            .unwrap();
        assert_eq!(promoted.name, "Paper");
        assert_eq!(list_projects(root.path()).unwrap().len(), 6);
    }

    #[test]
    fn startup_recovers_edits_after_an_interrupted_discard_and_isolates_bad_metadata() {
        let root = tempfile::tempdir().unwrap();
        let untouched = create_tab_project(root.path()).unwrap();
        let corrupt = create_tab_project(root.path()).unwrap();
        let changed = create_tab_project(root.path()).unwrap();
        fs::write(root.path().join(&corrupt.id).join(".refract.json"), "{").unwrap();
        let folder = checked_project_directory(root.path(), &changed).unwrap();
        let staged = folder.with_file_name(format!("{DISCARD_PREFIX}{}", changed.id));
        move_project(&folder, &staged, &changed.id).unwrap();
        fs::create_dir(staged.join("figures")).unwrap();

        let warnings = recover_tab_projects(root.path()).unwrap();
        assert_eq!(warnings.len(), 2);
        assert!(warnings.iter().any(|warning| warning.contains(&corrupt.id)));
        assert!(!root.path().join(untouched.id).exists());
        assert!(folder.join("figures").is_dir());
        let projects = list_projects(root.path()).unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].id, changed.id);
    }

    #[test]
    fn startup_finishes_a_confirmed_discard_after_its_source_is_deleted() {
        let root = tempfile::tempdir().unwrap();
        let draft = create_tab_project(root.path()).unwrap();
        let folder = checked_project_directory(root.path(), &draft).unwrap();
        let cleanup = folder.with_file_name(format!("{CLEANUP_PREFIX}{}", draft.id));
        move_project(&folder, &cleanup, &draft.id).unwrap();
        fs::remove_file(cleanup.join("main.tex")).unwrap();

        assert!(recover_tab_projects(root.path()).unwrap().is_empty());
        assert!(!cleanup.exists());
        assert!(list_projects(root.path()).unwrap().is_empty());
        assert!(list_deleted_projects(root.path()).unwrap().is_empty());
    }

    #[test]
    fn startup_restores_a_staged_draft_when_a_build_only_placeholder_took_its_folder() {
        let root = tempfile::tempdir().unwrap();
        let edited = create_tab_project(root.path()).unwrap();
        let folder = checked_project_directory(root.path(), &edited).unwrap();
        fs::write(folder.join("main.tex"), "edited source").unwrap();
        let staged = folder.with_file_name(format!("{DISCARD_PREFIX}{}", edited.id));
        move_project(&folder, &staged, &edited.id).unwrap();
        fs::create_dir_all(folder.join(".refract-build")).unwrap();
        fs::write(folder.join(".refract-build/main.pdf"), "output").unwrap();

        let warnings = recover_tab_projects(root.path()).unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("Recovered tab project"),
            "{warnings:?}"
        );
        assert_eq!(
            fs::read_to_string(folder.join("main.tex")).unwrap(),
            "edited source"
        );
        let preserved = folder.with_file_name(format!("{PRESERVED_PREFIX}{}", edited.id));
        assert_eq!(
            fs::read_to_string(preserved.join(".refract-build/main.pdf")).unwrap(),
            "output"
        );
        assert_eq!(list_projects(root.path()).unwrap().len(), 1);
        assert_eq!(list_projects(root.path()).unwrap()[0].id, edited.id);
    }

    #[test]
    fn startup_discards_a_staged_untouched_draft_behind_a_build_only_placeholder() {
        let root = tempfile::tempdir().unwrap();
        let draft = create_tab_project(root.path()).unwrap();
        let folder = checked_project_directory(root.path(), &draft).unwrap();
        let staged = folder.with_file_name(format!("{DISCARD_PREFIX}{}", draft.id));
        move_project(&folder, &staged, &draft.id).unwrap();
        fs::create_dir_all(folder.join(".refract-build")).unwrap();
        fs::write(folder.join(".refract-build/main.pdf"), "output").unwrap();

        assert!(recover_tab_projects(root.path()).unwrap().is_empty());
        assert!(!folder.exists());
        assert!(!staged.exists());
        let preserved = folder.with_file_name(format!("{PRESERVED_PREFIX}{}", draft.id));
        assert_eq!(
            fs::read_to_string(preserved.join(".refract-build/main.pdf")).unwrap(),
            "output"
        );
        assert!(list_projects(root.path()).unwrap().is_empty());
        assert!(list_deleted_projects(root.path()).unwrap().is_empty());
    }

    #[test]
    fn startup_keeps_a_staged_draft_and_a_non_placeholder_destination() {
        let root = tempfile::tempdir().unwrap();
        let edited = create_tab_project(root.path()).unwrap();
        let folder = checked_project_directory(root.path(), &edited).unwrap();
        fs::write(folder.join("main.tex"), "edited source").unwrap();
        let staged = folder.with_file_name(format!("{DISCARD_PREFIX}{}", edited.id));
        move_project(&folder, &staged, &edited.id).unwrap();
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("notes.txt"), "keep me").unwrap();

        let warnings = recover_tab_projects(root.path()).unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains(&edited.id), "{warnings:?}");
        assert_eq!(
            fs::read_to_string(staged.join("main.tex")).unwrap(),
            "edited source"
        );
        assert_eq!(
            fs::read_to_string(folder.join("notes.txt")).unwrap(),
            "keep me"
        );
        assert!(list_projects(root.path()).unwrap().is_empty());
    }

    #[test]
    fn startup_reports_duplicate_live_and_staged_drafts_once_and_keeps_both_copies() {
        let root = tempfile::tempdir().unwrap();
        let draft = create_tab_project(root.path()).unwrap();
        let folder = checked_project_directory(root.path(), &draft).unwrap();
        let staged = folder.with_file_name(format!("{DISCARD_PREFIX}{}", draft.id));
        fs::create_dir(&staged).unwrap();
        fs::copy(folder.join(".refract.json"), staged.join(".refract.json")).unwrap();
        fs::copy(folder.join("main.tex"), staged.join("main.tex")).unwrap();

        let warnings = recover_tab_projects(root.path()).unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains(&draft.id), "{warnings:?}");
        assert!(folder.join(".refract.json").exists());
        assert!(staged.join(".refract.json").exists());
        assert!(list_projects(root.path()).unwrap().is_empty());
    }
}
