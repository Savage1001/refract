use super::*;
use crate::initialize_app;
use gpui::{TestAppContext, size, test::TestWindowExt as _};
use gpui_component::Root;
use refract_native::create_project;

#[gpui::test]
fn grid_thumbnail_stays_at_the_top_when_a_project_title_wraps(cx: &mut TestAppContext) {
    // (The shared worker lock is taken in assert_grid_icon_alignment.)
    assert_grid_icon_alignment(cx, true);
}

#[gpui::test]
fn grid_placeholder_stays_at_the_top_when_a_project_title_wraps(cx: &mut TestAppContext) {
    assert_grid_icon_alignment(cx, false);
}

fn assert_grid_icon_alignment(cx: &mut TestAppContext, with_preview: bool) {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let short = create_project(&projects, "Short title").unwrap();
    let long = create_project(
        &projects,
        "A long project title that wraps across several lines in the project grid",
    )
    .unwrap();
    if with_preview {
        let pdf = STANDARD
            .decode(
                include_str!("../../../test/fixtures/parity-document.pdf.b64")
                    .lines()
                    .collect::<String>(),
            )
            .unwrap();
        for project in [&short, &long] {
            let build = projects.join(&project.id).join(".refract-build");
            fs::create_dir(&build).unwrap();
            fs::write(build.join("main.pdf"), &pdf).unwrap();
        }
    }
    let entries: HashMap<_, _> = [&short, &long]
        .into_iter()
        .filter_map(|project| {
            let thumbnail =
                load_thumbnail(&projects, project, None, &AtomicBool::new(false)).unwrap()?;
            Some((project.id.clone(), thumbnail))
        })
        .collect();
    assert_eq!(entries.len(), if with_preview { 2 } else { 0 });

    cx.update(initialize_app);
    let (_, cx) = cx.add_window_view(|window, cx| {
        let library = cx.new(|cx| {
            let mut library = Library::new(projects, window, cx);
            library.set_library_grid(true, cx);
            library.thumbnails.cancel();
            library.thumbnails.set_entries(entries);
            library
        });
        Root::new(library, window, cx)
    });
    cx.simulate_resize(size(px(1100.), px(800.)));
    cx.refresh().unwrap();
    cx.update(|window, _| {
        let [short_icon, long_icon] = [&short, &long]
            .map(|project| window.find(format!("project-icon/{}", project.id)).bounds());
        let short_title = window.find(format!("project-title/{}", short.id)).bounds();
        let long_title = window.find(format!("project-title/{}", long.id)).bounds();
        assert!(long_title.size.height > short_title.size.height);
        let expected_size = if with_preview {
            size(px(44.), px(60.))
        } else {
            size(px(40.), px(50.))
        };
        assert_eq!(short_icon.size, expected_size);
        assert_eq!(short_icon.size, long_icon.size);
        assert_eq!(short_icon.top(), long_icon.top());
    });
}

fn fixture_pdf() -> Vec<u8> {
    STANDARD
        .decode(
            include_str!("../../../test/fixtures/parity-document.pdf.b64")
                .lines()
                .collect::<String>(),
        )
        .unwrap()
}

fn project_pdf_path(projects: &Path, project: &Project) -> PathBuf {
    projects
        .join(&project.id)
        .join(".refract-build")
        .join("main.pdf")
}

fn write_project_pdf(projects: &Path, project: &Project, bytes: &[u8]) {
    let path = project_pdf_path(projects, project);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

fn set_modified_time(path: &Path, modified: SystemTime) {
    let file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_times(fs::FileTimes::new().set_modified(modified))
        .unwrap();
}

/// Same-length mutation of the fixture header: still a PDF, but a
/// different digest and (once written) a different mtime.
fn mutated_fixture_pdf(pdf: &[u8]) -> Vec<u8> {
    assert!(pdf.starts_with(b"%PDF-"));
    let mut mutated = pdf.to_vec();
    mutated[7] = if mutated[7] == b'4' { b'7' } else { b'4' };
    mutated
}

fn generate_thumbnail(projects: &Path, project: &Project) -> Thumbnail {
    load_thumbnail(projects, project, None, &AtomicBool::new(false))
        .unwrap()
        .unwrap()
}

#[test]
fn thumbnail_png_encoding_swaps_red_and_blue_when_asked() {
    // BGRA input for a red and a blue pixel encodes to RGBA PNG bytes.
    let bgra = [0, 0, 255, 255, 255, 0, 0, 255];
    let png = encode_thumbnail_png(&bgra, 2, 1, true).unwrap();
    let decoded = ImageReader::with_format(Cursor::new(png), ImageFormat::Png)
        .decode()
        .unwrap()
        .into_rgba8();
    assert_eq!(decoded.get_pixel(0, 0).0, [255, 0, 0, 255]);
    assert_eq!(decoded.get_pixel(1, 0).0, [0, 0, 255, 255]);

    // RGBA input is written unchanged.
    let rgba = [255, 0, 0, 255, 0, 0, 255, 255];
    let png = encode_thumbnail_png(&rgba, 2, 1, false).unwrap();
    let decoded = ImageReader::with_format(Cursor::new(png), ImageFormat::Png)
        .decode()
        .unwrap()
        .into_rgba8();
    assert_eq!(decoded.get_pixel(0, 0).0, [255, 0, 0, 255]);
    assert_eq!(decoded.get_pixel(1, 0).0, [0, 0, 255, 255]);
}

#[test]
fn matching_pdf_metadata_short_circuits_before_reading_the_pdf() {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let project = create_project(&projects, "Fast path").unwrap();
    let pdf = fixture_pdf();
    write_project_pdf(&projects, &project, &pdf);
    let thumbnail = generate_thumbnail(&projects, &project);
    let path = project_pdf_path(&projects, &project);
    let stamp = pdf_stamp(&projects, &project).unwrap();
    assert_eq!(thumbnail.record.stamp(), stamp);
    assert_eq!(stamp.byte_len, pdf.len() as u64);
    assert_eq!(thumbnail.record.digest, *blake3::hash(&pdf).as_bytes());

    // Replace the PDF content while preserving its stamp exactly: same
    // length, restored mtime. Reading or hashing it now would produce a
    // different thumbnail (or fail), so only the metadata fast path can
    // return the cached entry untouched.
    let modified = fs::metadata(&path).unwrap().modified().unwrap();
    fs::write(&path, mutated_fixture_pdf(&pdf)).unwrap();
    set_modified_time(&path, modified);
    assert_eq!(pdf_stamp(&projects, &project), Some(stamp));

    let loaded = load_thumbnail(
        &projects,
        &project,
        Some(&thumbnail),
        &AtomicBool::new(false),
    )
    .unwrap()
    .unwrap();
    assert!(Arc::ptr_eq(&loaded.image, &thumbnail.image));
    assert!(Arc::ptr_eq(&loaded.record, &thumbnail.record));
}

#[cfg(unix)]
#[test]
fn pdf_stamp_rejects_a_symlinked_compiled_pdf() {
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let project = create_project(&projects, "Symlink").unwrap();
    let real = profile.path().join("real.pdf");
    fs::write(&real, b"%PDF-1.4\n").unwrap();
    let path = project_pdf_path(&projects, &project);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&real, &path).unwrap();
    assert_eq!(pdf_stamp(&projects, &project), None);
}

#[test]
fn changed_pdf_invalidates_the_cached_thumbnail() {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    use std::time::Duration;

    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let project = create_project(&projects, "Invalidation").unwrap();
    let pdf = fixture_pdf();
    write_project_pdf(&projects, &project, &pdf);
    let thumbnail = generate_thumbnail(&projects, &project);
    let path = project_pdf_path(&projects, &project);
    let original_modified = fs::metadata(&path).unwrap().modified().unwrap();

    let changed = mutated_fixture_pdf(&pdf);
    write_project_pdf(&projects, &project, &changed);
    // Distinct mtime explicitly, not whatever the filesystem tick gives.
    set_modified_time(&path, original_modified + Duration::from_secs(61));
    let loaded = load_thumbnail(
        &projects,
        &project,
        Some(&thumbnail),
        &AtomicBool::new(false),
    )
    .unwrap()
    .unwrap();
    assert!(!Arc::ptr_eq(&loaded.image, &thumbnail.image));
    assert_eq!(loaded.record.digest, *blake3::hash(&changed).as_bytes());
    assert_ne!(loaded.record.digest, thumbnail.record.digest);
    assert_eq!(
        loaded.record.stamp(),
        pdf_stamp(&projects, &project).unwrap()
    );
    assert_eq!(loaded.record.byte_len, changed.len() as u64);
}

#[test]
fn legacy_cache_migrates_to_index_and_per_project_pngs() {
    #[cfg(windows)]
    let _guard = crate::pdf_view::pdf_worker_test_lock();
    use std::time::Duration;

    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let keep = create_project(&projects, "Keep").unwrap();
    let change = create_project(&projects, "Change").unwrap();
    let pdf = fixture_pdf();
    for project in [&keep, &change] {
        write_project_pdf(&projects, project, &pdf);
    }
    let generated: HashMap<_, _> = [&keep, &change]
        .into_iter()
        .map(|p| (p.id.clone(), generate_thumbnail(&projects, p)))
        .collect();
    assert_eq!(generated.len(), 2);
    let keep_thumbnail = generated.get(&keep.id).unwrap().clone();

    // A legacy monolithic cache holding only `keep`, with a placeholder
    // digest and no PDF metadata.
    let legacy_path = profile.path().join(".refract-native-thumbnails.json");
    let cache_dir = cache_dir_for(&legacy_path);
    let legacy = vec![LegacyThumbnailRecord {
        id: keep.id.clone(),
        digest: [7u8; 32],
        png: STANDARD.encode(&keep_thumbnail.png),
    }];
    fs::write(&legacy_path, serde_json::to_vec(&legacy).unwrap()).unwrap();

    let (migrated, from_legacy) = load_cache(&cache_dir, &legacy_path);
    assert!(from_legacy);
    // The legacy flag alone forces a save, even if the scan retained
    // every migrated entry unchanged.
    assert!(should_save_cache(
        from_legacy,
        &persisted_records(&migrated),
        &migrated
    ));
    assert!(!should_save_cache(
        false,
        &persisted_records(&migrated),
        &migrated
    ));
    let migrated_keep = migrated.get(&keep.id).expect("legacy entry migrated");
    assert_eq!(migrated_keep.record.digest, [7u8; 32]);
    assert_eq!(migrated_keep.record.mtime_secs, 0);
    assert_eq!(migrated_keep.record.byte_len, 0);
    assert_eq!(
        migrated_keep.record.png_digest,
        *blake3::hash(&keep_thumbnail.png).as_bytes()
    );
    assert!(!cache_dir.exists());

    // Saving writes the split cache and removes the legacy file. While
    // migration is pending every PNG is rewritten.
    save_cache(
        &cache_dir,
        &legacy_path,
        &[keep.clone(), change.clone()],
        from_legacy,
        &persisted_records(&migrated),
        &generated,
    )
    .unwrap();
    assert!(!legacy_path.exists());
    let keep_png = cache_dir.join(format!("{}.png", keep.id));
    assert_eq!(
        fs::read(&keep_png).unwrap().as_slice(),
        &keep_thumbnail.png[..]
    );
    let index_text = fs::read_to_string(index_path(&cache_dir)).unwrap();
    assert!(!index_text.contains("\"png\""));
    let records: Vec<ThumbnailRecord> = serde_json::from_str(&index_text).unwrap();
    assert_eq!(records.len(), 2);
    let keep_record = records.iter().find(|record| record.id == keep.id).unwrap();
    assert_eq!(keep_record.digest, keep_thumbnail.record.digest);
    assert_eq!(keep_record.stamp(), pdf_stamp(&projects, &keep).unwrap());

    let (reloaded, from_legacy) = load_cache(&cache_dir, &legacy_path);
    assert!(!from_legacy);
    assert_eq!(reloaded.len(), 2);
    assert_eq!(
        reloaded.get(&keep.id).unwrap().record.as_ref(),
        keep_thumbnail.record.as_ref()
    );

    // Updating one thumbnail must not rewrite the other's PNG file.
    let sentinel = UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    for id in [&keep.id, &change.id] {
        set_modified_time(&cache_dir.join(format!("{id}.png")), sentinel);
    }
    // A metadata-only record change (same PNG bytes, e.g. the PDF was
    // touched) rewrites the index but must not rewrite the PNG file.
    let mut metadata_only = reloaded.clone();
    let keep_thumb = metadata_only.get(&keep.id).unwrap().clone();
    let mut keep_record = (*keep_thumb.record).clone();
    keep_record.mtime_secs += 1;
    metadata_only.insert(
        keep.id.clone(),
        Thumbnail {
            record: Arc::new(keep_record),
            image: keep_thumb.image.clone(),
            png: keep_thumb.png.clone(),
        },
    );
    save_cache(
        &cache_dir,
        &legacy_path,
        &[keep.clone(), change.clone()],
        false,
        &persisted_records(&reloaded),
        &metadata_only,
    )
    .unwrap();
    assert_eq!(
        fs::metadata(&keep_png).unwrap().modified().unwrap(),
        sentinel
    );
    let (reloaded, _) = load_cache(&cache_dir, &legacy_path);
    assert_eq!(
        reloaded.get(&keep.id).unwrap().record.mtime_secs,
        keep_thumbnail.record.mtime_secs + 1
    );
    let replacement_png = encode_thumbnail_png(&[0, 0, 255, 255], 1, 1, false).unwrap();
    let mut updated = reloaded.clone();
    let changed_thumbnail = updated.get(&change.id).unwrap().clone();
    let mut changed_record = (*changed_thumbnail.record).clone();
    changed_record.digest = [9u8; 32];
    changed_record.png_digest = *blake3::hash(&replacement_png).as_bytes();
    updated.insert(
        change.id.clone(),
        Thumbnail {
            record: Arc::new(changed_record),
            image: changed_thumbnail.image.clone(),
            png: Arc::from(replacement_png.clone()),
        },
    );
    save_cache(
        &cache_dir,
        &legacy_path,
        &[keep.clone(), change.clone()],
        false,
        &persisted_records(&reloaded),
        &updated,
    )
    .unwrap();
    assert_eq!(
        fs::metadata(&keep_png).unwrap().modified().unwrap(),
        sentinel
    );
    let change_png = cache_dir.join(format!("{}.png", change.id));
    assert_ne!(
        fs::metadata(&change_png).unwrap().modified().unwrap(),
        sentinel
    );
    assert_eq!(
        fs::read(&change_png).unwrap().as_slice(),
        &replacement_png[..]
    );
    let (reloaded, from_legacy) = load_cache(&cache_dir, &legacy_path);
    assert!(!from_legacy);
    assert_eq!(reloaded.get(&change.id).unwrap().record.digest, [9u8; 32]);
}

#[test]
fn empty_legacy_cache_migrates_even_without_thumbnail_changes() {
    let profile = tempfile::tempdir().unwrap();
    let legacy_path = profile.path().join(".refract-native-thumbnails.json");
    let cache_dir = cache_dir_for(&legacy_path);
    fs::write(&legacy_path, b"[]").unwrap();

    let (entries, migrated) = load_cache(&cache_dir, &legacy_path);
    assert!(entries.is_empty());
    assert!(migrated);
    // A cancelled first scan skips the save; the pending-migration flag
    // carried into the next refresh still forces it, even though an
    // empty scan has no record changes.
    assert!(should_save_cache(
        migrated,
        &persisted_records(&entries),
        &entries
    ));
    save_cache(
        &cache_dir,
        &legacy_path,
        &[],
        migrated,
        &persisted_records(&entries),
        &entries,
    )
    .unwrap();
    assert!(!legacy_path.exists());
    assert!(index_path(&cache_dir).exists());

    let (entries, migrated) = load_cache(&cache_dir, &legacy_path);
    assert!(entries.is_empty());
    assert!(!migrated);
}

#[test]
fn failed_png_write_is_retried_while_migration_is_pending() {
    let profile = tempfile::tempdir().unwrap();
    let projects = profile.path().join("projects");
    let project = create_project(&projects, "Retry").unwrap();
    let legacy_path = profile.path().join(".refract-native-thumbnails.json");
    let cache_dir = cache_dir_for(&legacy_path);
    let png_bytes = encode_thumbnail_png(&[255, 0, 0, 255], 1, 1, false).unwrap();
    let thumbnail = Thumbnail {
        record: Arc::new(ThumbnailRecord {
            id: project.id.clone(),
            digest: [3u8; 32],
            mtime_secs: 1,
            mtime_nanos: 0,
            byte_len: 123,
            png_digest: *blake3::hash(&png_bytes).as_bytes(),
        }),
        image: asset_image::frame_image(image::RgbaImage::new(1, 1)),
        png: Arc::from(png_bytes.clone()),
    };
    let entries: HashMap<String, Thumbnail> =
        [(project.id.clone(), thumbnail)].into_iter().collect();

    // Block the PNG path with a directory so the first save fails after
    // the scanned entries were already published in memory.
    let png_file = cache_dir.join(format!("{}.png", project.id));
    fs::create_dir_all(&png_file).unwrap();
    assert!(
        save_cache(
            &cache_dir,
            &legacy_path,
            std::slice::from_ref(&project),
            true,
            &HashMap::new(),
            &entries,
        )
        .is_err()
    );

    // Retry with the published entries as the baseline, as the next
    // refresh would: digest equality alone would skip the PNG, but the
    // pending-migration rewrite must overwrite the stale file left at
    // the path and write a matching index.
    fs::remove_dir(&png_file).unwrap();
    let stale_png = encode_thumbnail_png(&[0, 255, 0, 255], 1, 1, false).unwrap();
    fs::write(&png_file, &stale_png).unwrap();
    save_cache(
        &cache_dir,
        &legacy_path,
        std::slice::from_ref(&project),
        true,
        &persisted_records(&entries),
        &entries,
    )
    .unwrap();
    assert_eq!(fs::read(&png_file).unwrap(), png_bytes);
    let (reloaded, migrated) = load_cache(&cache_dir, &legacy_path);
    assert!(!migrated);
    assert_eq!(reloaded.len(), 1);
    assert_eq!(
        reloaded.get(&project.id).unwrap().record.as_ref(),
        entries.get(&project.id).unwrap().record.as_ref()
    );
}

fn fake_thumbnail(project: &Project) -> Thumbnail {
    let png = encode_thumbnail_png(&[255, 0, 0, 255], 1, 1, false).unwrap();
    Thumbnail {
        record: Arc::new(ThumbnailRecord {
            id: project.id.clone(),
            digest: [7u8; 32],
            mtime_secs: 1,
            mtime_nanos: 0,
            byte_len: 1,
            png_digest: *blake3::hash(&png).as_bytes(),
        }),
        image: asset_image::frame_image(image::RgbaImage::new(1, 1)),
        png: Arc::from(png),
    }
}

#[test]
fn scan_queue_puts_rendered_projects_first_without_truncating_the_queue() {
    let profile = tempfile::tempdir().unwrap();
    let projects_dir = profile.path().join("projects");
    let projects: Vec<Project> = (0..MAX_ENTRIES + 5)
        .map(|index| create_project(&projects_dir, &format!("Project {index}")).unwrap())
        .collect();
    // Display order interleaves projects hidden in collapsed folders
    // (here projects[0] and projects[1]); only projects[2] and the
    // last project are rendered as cards.
    let visible: Vec<&Project> = vec![
        projects.last().unwrap(),
        &projects[0],
        &projects[1],
        &projects[2],
    ];
    let rendered = vec![projects[2].id.clone(), projects.last().unwrap().id.clone()];
    let queue = scan_queue(&projects, &visible, &rendered);
    // The queue is not truncated: MAX_ENTRIES caps the thumbnails
    // produced, so projects deep in the library stay scannable when
    // earlier ones yield no thumbnail.
    assert_eq!(queue.len(), projects.len());
    assert_eq!(queue[0].id, projects[2].id);
    assert_eq!(queue[1].id, projects.last().unwrap().id);
    // Visible-but-not-rendered projects follow in display order,
    // ahead of the rest of the library.
    assert_eq!(queue[2].id, projects[0].id);
    assert_eq!(queue[3].id, projects[1].id);
    assert_eq!(queue[4].id, projects[3].id);
    assert_eq!(queue.last().unwrap().id, projects[projects.len() - 2].id);
    let ids: HashSet<&str> = queue.iter().map(|project| project.id.as_str()).collect();
    assert_eq!(
        ids.len(),
        queue.len(),
        "projects must not repeat in the queue"
    );
}

#[gpui::test]
fn worker_reports_a_missing_pdf_and_stops_after_cancellation(cx: &mut TestAppContext) {
    let root = tempfile::tempdir().unwrap();
    let project = create_project(root.path(), "No PDF").unwrap();
    let cancelled = Arc::new(AtomicBool::new(false));
    let (jobs, receive) = async_channel::bounded(1);
    let (send, results) = async_channel::bounded(1);
    let worker = thumbnail_worker(
        receive,
        root.path().to_owned(),
        Arc::default(),
        send,
        cancelled.clone(),
    );
    let _task = cx.update(|app| app.background_executor().spawn(worker));
    jobs.try_send((0, project.clone())).unwrap();
    cx.run_until_parked();
    assert!(matches!(results.try_recv(), Ok((0, None))));
    cancelled.store(true, Ordering::Relaxed);
    jobs.try_send((1, project)).unwrap();
    cx.run_until_parked();
    assert!(matches!(
        results.try_recv(),
        Err(async_channel::TryRecvError::Closed)
    ));
}

#[test]
fn scan_ignores_stale_results_and_discards_pending_work_at_capacity() {
    let profile = tempfile::tempdir().unwrap();
    let project = create_project(profile.path(), "Project").unwrap();
    let (mut scan, jobs) = ThumbnailScan::new(vec![project.clone(); QUEUE_LOOKAHEAD + 3]);
    let mut batch = Vec::new();
    let (first, _) = jobs.try_recv().unwrap();
    scan.accept((first, None), &mut batch);
    scan.accept((first, None), &mut batch);
    assert!(scan.pending.is_empty());

    let thumbnail = fake_thumbnail(&project);
    for i in 1..MAX_ENTRIES {
        scan.entries.insert(i.to_string(), thumbnail.clone());
    }
    let (last, _) = jobs.try_recv().unwrap();
    let (later, _) = jobs.try_recv().unwrap();
    scan.accept((later, None), &mut batch);
    assert!(scan.pending.contains_key(&later));
    assert!(!jobs.is_closed());
    scan.accept((last, Some((project.id, thumbnail))), &mut batch);
    assert_eq!(scan.entries.len(), MAX_ENTRIES);
    assert!(jobs.is_closed());
    assert!(scan.pending.is_empty());
    scan.accept((later, None), &mut batch);
    assert!(scan.pending.is_empty());
}

#[test]
fn scan_limits_outstanding_jobs_and_counts_successes_in_display_order() {
    let profile = tempfile::tempdir().unwrap();
    let projects: Vec<_> = (0..MAX_ENTRIES + QUEUE_LOOKAHEAD + 2)
        .map(|i| create_project(profile.path(), &format!("Project {i}")).unwrap())
        .collect();
    let (mut scan, jobs) = ThumbnailScan::new(projects.clone());
    let mut batch = Vec::new();
    let complete = |(seq, project): ThumbnailJob| {
        let thumbnail = fake_thumbnail(&project);
        (seq, Some((project.id, thumbnail)))
    };

    // Hold the first job. Later results must neither publish nor refill the queue.
    let first = jobs.try_recv().unwrap();
    for _ in 1..QUEUE_LOOKAHEAD {
        scan.accept(complete(jobs.try_recv().unwrap()), &mut batch);
    }
    assert!(jobs.is_empty());
    assert!(batch.is_empty());

    scan.accept(complete(first), &mut batch);
    assert_eq!(batch.len(), QUEUE_LOOKAHEAD);
    assert_eq!(jobs.len(), QUEUE_LOOKAHEAD);
    // A missing PDF releases a slot without consuming the result budget.
    let (missing, _) = jobs.try_recv().unwrap();
    scan.accept((missing, None), &mut batch);
    for _ in QUEUE_LOOKAHEAD..MAX_ENTRIES {
        scan.accept(complete(jobs.try_recv().unwrap()), &mut batch);
    }
    assert_eq!(jobs.len(), QUEUE_LOOKAHEAD - 1);
    scan.accept(complete(jobs.try_recv().unwrap()), &mut batch);
    assert_eq!(scan.entries.len(), MAX_ENTRIES);
    let expected = projects
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != missing)
        .take(MAX_ENTRIES)
        .map(|(_, project)| &project.id)
        .collect::<Vec<_>>();
    assert_eq!(batch.iter().map(|(id, _)| id).collect::<Vec<_>>(), expected);
}

/// The save-or-skip decision happens inside the save lock against
/// the then-current baseline: while an older scan's commit holds
/// the lock and lands newer thumbnails (B) on disk, a queued commit
/// whose scan reproduced the old baseline (A) must not skip — its
/// re-read sees baseline B, so it saves A last, leaving disk and
/// baseline describing A.
#[test]
fn commit_redecides_against_baseline_after_save_lock() {
    let profile = tempfile::tempdir().unwrap();
    let projects_dir = profile.path().join("projects");
    let project = create_project(&projects_dir, "Interleave").unwrap();
    let legacy_path = profile.path().join(".refract-native-thumbnails.json");
    let cache_dir = cache_dir_for(&legacy_path);
    let make_entries = |pixel: [u8; 4], digest: u8| {
        let png = encode_thumbnail_png(&pixel, 1, 1, false).unwrap();
        let thumbnail = Thumbnail {
            record: Arc::new(ThumbnailRecord {
                id: project.id.clone(),
                digest: [digest; 32],
                mtime_secs: 1,
                mtime_nanos: 0,
                byte_len: 1,
                png_digest: *blake3::hash(&png).as_bytes(),
            }),
            image: asset_image::frame_image(image::RgbaImage::new(1, 1)),
            png: Arc::from(png),
        };
        HashMap::from([(project.id.clone(), thumbnail)])
    };
    let entries_a = make_entries([255, 0, 0, 255], 3);
    let entries_b = make_entries([0, 0, 255, 255], 9);

    let thumbnails = ProjectThumbnails::default();
    assert!(commit_thumbnails_cache(
        &thumbnails.persisted,
        &thumbnails.save_lock,
        &cache_dir,
        &legacy_path,
        std::slice::from_ref(&project),
        false,
        &entries_a,
        &AtomicBool::new(false),
    ));

    // Hold the save lock as the older scan's in-progress commit
    // would, then queue this scan's commit of A behind it.
    let save_guard = thumbnails
        .save_lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let started = Arc::new(AtomicBool::new(false));
    let started_flag = Arc::clone(&started);
    let queued = std::thread::spawn({
        let persisted = Arc::clone(&thumbnails.persisted);
        let save_lock = Arc::clone(&thumbnails.save_lock);
        let cache_dir = cache_dir.clone();
        let legacy_path = legacy_path.clone();
        let project = project.clone();
        let entries_a = entries_a.clone();
        move || {
            started_flag.store(true, Ordering::Relaxed);
            commit_thumbnails_cache(
                &persisted,
                &save_lock,
                &cache_dir,
                &legacy_path,
                std::slice::from_ref(&project),
                false,
                &entries_a,
                &AtomicBool::new(false),
            )
        }
    });
    for _ in 0..100_000_000 {
        if started.load(Ordering::Relaxed) {
            break;
        }
        std::thread::yield_now();
    }
    // The older commit lands B while the queued commit waits.
    save_cache(
        &cache_dir,
        &legacy_path,
        std::slice::from_ref(&project),
        false,
        &persisted_records(&entries_a),
        &entries_b,
    )
    .unwrap();
    *thumbnails
        .persisted
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = persisted_records(&entries_b);
    drop(save_guard);

    assert!(
        queued.join().unwrap(),
        "queued commit skipped its needed save"
    );
    let (reloaded, _) = load_cache(&cache_dir, &legacy_path);
    assert_eq!(
        reloaded[&project.id].record.as_ref(),
        entries_a[&project.id].record.as_ref(),
        "the queued scan's commit must be the last write"
    );
    let baseline = thumbnails.persisted.lock().unwrap().clone();
    assert_eq!(
        baseline[&project.id].as_ref(),
        entries_a[&project.id].record.as_ref()
    );
}

#[test]
fn cancelled_scan_preserves_pending_migration_and_completed_scan_persists_consistent_index() {
    let profile = tempfile::tempdir().unwrap();
    let projects_dir = profile.path().join("projects");
    let all_projects: Vec<Project> = (0..12)
        .map(|index| create_project(&projects_dir, &format!("Project {index}")).unwrap())
        .collect();

    // Legacy monolithic cache holding only the first project.
    let legacy_path = profile.path().join(".refract-native-thumbnails.json");
    let cache_dir = cache_dir_for(&legacy_path);
    let legacy_thumbnail = fake_thumbnail(&all_projects[0]);
    let legacy = vec![LegacyThumbnailRecord {
        id: all_projects[0].id.clone(),
        digest: [7u8; 32],
        png: STANDARD.encode(&legacy_thumbnail.png),
    }];
    fs::write(&legacy_path, serde_json::to_vec(&legacy).unwrap()).unwrap();
    let (existing, migrated) = load_cache(&cache_dir, &legacy_path);
    assert!(migrated);
    assert_eq!(existing.len(), 1);

    let mut thumbnails = ProjectThumbnails::default();
    thumbnails.set_entries(existing.clone());
    *thumbnails.persisted.lock().unwrap() = persisted_records(&existing);
    thumbnails.migrated_from_legacy = migrated;
    let previous = &existing[&all_projects[0].id];

    // A cancelled scan may already have published a partial batch.
    let partial = all_projects
        .iter()
        .take(3)
        .map(|project| (project.id.clone(), fake_thumbnail(project)))
        .collect();
    thumbnails.merge_entries(partial);
    assert!(thumbnails.migrated_from_legacy);
    assert_eq!(thumbnails.entries.len(), 3);
    assert!(
        thumbnails
            .released
            .iter()
            .any(|image| Arc::ptr_eq(image, &previous.image))
    );
    // Nothing was persisted for the cancelled scan: the legacy cache
    // is intact, no split index exists yet, the persisted baseline
    // still holds only the legacy entry, and the next refresh still
    // owes a save — against the baseline under both the migration
    // flag and plain record changes. (Against the live entries a
    // rescan that reproduces them would see no change and skip the
    // save forever, leaving the merged thumbnails unpersisted.)
    assert!(legacy_path.exists());
    assert!(!index_path(&cache_dir).exists());
    let baseline = thumbnails.persisted.lock().unwrap().clone();
    assert_eq!(baseline.len(), existing.len());
    assert_eq!(
        baseline[&all_projects[0].id].as_ref(),
        existing[&all_projects[0].id].record.as_ref()
    );
    assert!(!should_save_cache(
        false,
        &persisted_records(&thumbnails.entries),
        &thumbnails.entries
    ));
    assert!(should_save_cache(false, &baseline, &thumbnails.entries));
    assert!(should_save_cache(
        thumbnails.migrated_from_legacy,
        &baseline,
        &thumbnails.entries
    ));
    // A commit whose cancellation flag is already set writes nothing
    // and leaves the baseline untouched (the recheck inside the
    // serialized commit, where a queued save rechecks again).
    assert!(!commit_thumbnails_cache(
        &thumbnails.persisted,
        &thumbnails.save_lock,
        &cache_dir,
        &legacy_path,
        &all_projects,
        thumbnails.migrated_from_legacy,
        &thumbnails.entries,
        &AtomicBool::new(true),
    ));
    assert!(!index_path(&cache_dir).exists());
    assert_eq!(thumbnails.persisted.lock().unwrap().len(), 1);

    // The next complete scan can now commit the migration.
    let scanned = all_projects
        .iter()
        .map(|p| (p.id.clone(), fake_thumbnail(p)))
        .collect::<HashMap<_, _>>();
    let saved = commit_thumbnails_cache(
        &thumbnails.persisted,
        &thumbnails.save_lock,
        &cache_dir,
        &legacy_path,
        &all_projects,
        thumbnails.migrated_from_legacy,
        &scanned,
        &AtomicBool::new(false),
    );
    assert!(saved);
    // The commit advanced the baseline itself, before finish_scan
    // records success on the UI task: a save that finishes after
    // cancellation dropped its UI task still leaves the disk and
    // the baseline in agreement for the next scan.
    let committed = thumbnails.persisted.lock().unwrap().clone();
    assert_eq!(committed.len(), scanned.len());
    assert!(
        scanned
            .iter()
            .all(|(id, thumbnail)| { committed[id].as_ref() == thumbnail.record.as_ref() })
    );
    thumbnails.finish_scan(scanned.clone(), saved);
    assert!(!thumbnails.migrated_from_legacy);
    assert_eq!(thumbnails.entries.len(), scanned.len());
    assert!(scanned.keys().all(|id| thumbnails.entries.contains_key(id)));
    let persisted_after = thumbnails.persisted.lock().unwrap().clone();
    assert_eq!(persisted_after.len(), scanned.len());
    assert!(
        scanned
            .iter()
            .all(|(id, thumbnail)| { persisted_after[id].as_ref() == thumbnail.record.as_ref() })
    );

    // index.json, the per-project PNGs, and a cache reload all agree.
    assert!(!legacy_path.exists());
    let records: Vec<ThumbnailRecord> =
        serde_json::from_reader(File::open(index_path(&cache_dir)).unwrap()).unwrap();
    assert_eq!(records.len(), scanned.len());
    for record in &records {
        let expected = &scanned[&record.id];
        assert_eq!(record, &*expected.record);
        let png = fs::read(png_path(&cache_dir, &record.id).unwrap()).unwrap();
        assert_eq!(png.as_slice(), &expected.png[..]);
        assert_eq!(*blake3::hash(&png).as_bytes(), record.png_digest);
    }
    let (reloaded, migrated_after) = load_cache(&cache_dir, &legacy_path);
    assert!(!migrated_after);
    assert_eq!(reloaded.len(), scanned.len());
    for (id, thumbnail) in &scanned {
        assert_eq!(
            reloaded.get(id).unwrap().record.as_ref(),
            thumbnail.record.as_ref()
        );
    }
}
