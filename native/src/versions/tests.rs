use super::*;
use crate::file_hash::STABLE_STAMP_AGE;
use crate::list_projects;
use std::fs::File;
use std::time::Duration;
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
    let stamp = file_stamp(&File::open(&path).unwrap()).unwrap();
    let (_, before_hash) = copy_and_hash_bytes(io::Cursor::new(b"aaaa"), &mut io::sink()).unwrap();
    snapshot_hash_memo_insert(
        path,
        stamp.clone(),
        before_hash,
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
    let stamp = file_stamp(&File::open(&path).unwrap()).unwrap();
    let (_, before_hash) = copy_and_hash_bytes(io::Cursor::new(b"aaaa"), &mut io::sink()).unwrap();
    snapshot_hash_memo_insert(
        path.clone(),
        stamp.clone(),
        before_hash,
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
        let stamp = file_stamp(&file).expect("project file should be stampable");
        let (_, hash) = copy_and_hash_bytes(&file, &mut io::sink()).unwrap();
        snapshot_hash_memo_insert(path, stamp.clone(), hash, stamp.latest() + STABLE_STAMP_AGE);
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
        let stamp = file_stamp(&file).unwrap();
        let (_, hash) = copy_and_hash_bytes(&file, &mut io::sink()).unwrap();
        snapshot_hash_memo_insert(path, stamp.clone(), hash, stamp.latest() + STABLE_STAMP_AGE);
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
        error.to_string().contains(&version.id) && error.to_string().contains("digest mismatch"),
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
        error.to_string().contains(&version.id) && error.to_string().contains("digest mismatch"),
        "{error}"
    );
    assert_eq!(
        fs::read_to_string(folder.join("main.tex")).unwrap(),
        "Keep this edit\n"
    );
    assert_eq!(list_versions(root.path(), &project).unwrap().len(), before);
}

#[test]
fn restore_rejects_archive_members_that_disagree_with_the_manifest() {
    for unexpected in ["extra.tex", "asset.bin"] {
        let (root, folder, project, version) = integrity_fixture();
        let zip_path = version_zip(&folder, &version.id);
        let mut entries = archive_entries(&zip_path);
        if unexpected == "extra.tex" {
            entries.push((unexpected.into(), b"extra".to_vec()));
        } else {
            entries.retain(|(name, _)| name != unexpected);
        }
        write_archive(&zip_path, &entries);
        let source = folder.join("main.tex");
        fs::write(&source, "Keep this edit\n").unwrap();
        let before = list_versions(root.path(), &project).unwrap().len();
        let error = restore_version_file(root.path(), &project, &version.id, "main.tex")
            .err()
            .unwrap()
            .to_string();
        assert!(
            error.contains(&version.id) && error.contains(unexpected),
            "{error}"
        );
        assert_eq!(fs::read_to_string(source).unwrap(), "Keep this edit\n");
        assert_eq!(list_versions(root.path(), &project).unwrap().len(), before);
    }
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
        error.to_string().contains(&version.id) && error.to_string().contains("digest mismatch"),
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
