use super::*;
use crate::create_project;
use tempfile::TempDir;

struct Fixture {
    _profile: TempDir,
    projects: PathBuf,
    project: Project,
    dir: PathBuf,
    output: PathBuf,
    toolchain: TexToolchain,
}

impl Fixture {
    fn new() -> Self {
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        let dir = projects.join(&project.id).canonicalize().unwrap();
        let output = dir.join(".refract-build");
        let toolchain = TexToolchain::from_bin(profile.path().join("tex/bin")).unwrap();
        Self {
            _profile: profile,
            projects,
            project,
            dir,
            output,
            toolchain,
        }
    }

    fn build(
        &self,
        cancel: &AtomicBool,
        runner: impl FnMut(Command, &AtomicBool) -> io::Result<ProcessOutput>,
    ) -> io::Result<BuildResult> {
        let settings = build_settings(&self.projects, &self.project)?;
        build(
            &self.dir,
            &settings,
            &self.toolchain,
            cancel,
            false,
            runner,
            |_, _, _| None,
        )
    }

    fn illustrated() -> Self {
        let fixture = Self::new();
        fs::write(
            fixture.dir.join("main.tex"),
            r"\tableofcontents\input{chapter}",
        )
        .unwrap();
        fs::write(fixture.dir.join("chapter.tex"), r"\section{First}").unwrap();
        File::create(fixture.dir.join("figure.PNG"))
            .unwrap()
            .set_len(8 * 1024 * 1024)
            .unwrap();
        fixture
    }
}

#[test]
fn bloodtex_rejects_an_unverified_editor_build() {
    let fixture = Fixture::new();
    let project = crate::update_project_setting(
        &fixture.projects,
        &fixture.project,
        crate::ProjectSetting::Engine(LatexEngine::BloodTex),
    )
    .unwrap();
    assert_eq!(project.latex_engine().unwrap(), LatexEngine::BloodTex);
    let bin = tempfile::tempdir().unwrap();
    fs::write(bin.path().join("bloodtex-refract.exe"), b"wrong version").unwrap();
    let tools = TexToolchain::from_bin(bin.path().to_owned()).unwrap();
    let error = compile_project(
        &fixture.projects,
        &project,
        &tools,
        &AtomicBool::new(false),
        false,
    )
    .err()
    .expect("unverified executable");
    assert!(
        error
            .to_string()
            .contains(&format!("BloodTex v{BLOODTEX_VERSION}"))
    );
}

#[test]
#[cfg(all(windows, target_arch = "x86_64", debug_assertions))]
fn bundled_bloodtex_compiles_without_an_installed_tex_distribution() {
    let fixture = Fixture::new();
    let project = crate::update_project_setting(
        &fixture.projects,
        &fixture.project,
        crate::ProjectSetting::Engine(LatexEngine::BloodTex),
    )
    .unwrap();
    let toolchain = TexToolchain::from_bin(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../resources/bloodtex"),
    )
    .unwrap();
    let cancel = AtomicBool::new(false);
    let (result, preview) =
        compile_project_with_preview(&fixture.projects, &project, &toolchain, &cancel, false)
            .unwrap();
    assert_eq!(result.exit_code, Some(0), "{}", result.log);
    assert_eq!(result.arguments[0], OsString::from("main.tex"));
    let pdf = result.pdf.expect("BloodTex output PDF");
    let banner = fs::read_to_string(pdf.with_extension("log")).unwrap();
    assert!(banner.starts_with(&format!("This is BloodTex {BLOODTEX_VERSION} ")));
    assert!(pdf.with_extension("synctex.gz").is_file());
    let mut bytes = Vec::new();
    build_file(&pdf).unwrap().read_to_end(&mut bytes).unwrap();
    assert!(bytes.starts_with(b"%PDF-"));
    let RetainedPdf::Bytes(streamed) = preview.unwrap().unwrap() else {
        panic!("expected streamed preview")
    };
    assert_eq!(streamed.as_slice(), bytes);
    assert!(!result.log.contains("%PDF-"));

    // A failing second edit must not publish the previous PDF or treat a
    // missing stdout header as a replacement for the source diagnostic.
    fs::write(fixture.dir.join("main.tex"), r"\section{invalid").unwrap();
    let (failed, preview) =
        compile_project_with_preview(&fixture.projects, &project, &toolchain, &cancel, false)
            .unwrap();
    assert_eq!(failed.exit_code, Some(1));
    assert!(
        failed.log.contains("unmatched opening brace"),
        "{}",
        failed.log
    );
    assert!(preview.is_none() && failed.pdf.is_none() && !pdf.exists());
}

#[test]
#[cfg(all(windows, target_arch = "x86_64", debug_assertions))]
fn draft_preview_compiles_unsaved_overlay_without_touching_saved_files() {
    let fixture = Fixture::new();
    let project = crate::update_project_setting(
        &fixture.projects,
        &fixture.project,
        crate::ProjectSetting::Engine(LatexEngine::BloodTex),
    )
    .unwrap();
    let saved_main = "\\documentclass{article}\n\\begin{document}\nSaved text\n\\end{document}\n";
    let child_text = "Included child";
    fs::write(fixture.dir.join("main.tex"), saved_main).unwrap();
    fs::write(fixture.dir.join("child.tex"), child_text).unwrap();
    let toolchain = TexToolchain::from_bin(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../resources/bloodtex"),
    )
    .unwrap();
    let cancel = AtomicBool::new(false);
    let overlay = vec![(
        "main.tex".to_owned(),
        Arc::from(
            "\\documentclass{article}\n\\begin{document}\nUnsaved live preview \\input{child.tex}\n\\end{document}\n",
        ),
    )];
    let preview =
        compile_project_draft_preview(&fixture.projects, &project, &toolchain, &overlay, &cancel)
            .unwrap()
            .expect("live preview PDF");
    let RetainedPdf::Bytes(bytes) = preview else {
        panic!("expected in-memory streamed preview")
    };
    assert!(bytes.starts_with(b"%PDF-"));
    let dir = fixture.dir.canonicalize().unwrap();
    let pid = live_preview::pid(&dir).expect("persistent worker");
    // Run a second live preview to exercise the cached executable verification
    // while the read-only handle is held open on Windows.
    let second =
        compile_project_draft_preview(&fixture.projects, &project, &toolchain, &overlay, &cancel)
            .unwrap()
            .expect("cached live preview PDF");
    let RetainedPdf::Bytes(second_bytes) = second else {
        panic!("expected in-memory streamed preview")
    };
    assert!(second_bytes.starts_with(b"%PDF-"));
    assert_eq!(live_preview::pid(&dir), Some(pid));
    assert!(has_one_link(&File::open(dir.join("child.tex")).unwrap()).unwrap());
    fs::write(dir.join("child.tex"), "Changed chapter").unwrap();
    let Some(RetainedPdf::Bytes(changed)) =
        compile_project_draft_preview(&fixture.projects, &project, &toolchain, &overlay, &cancel)
            .unwrap()
    else {
        panic!("expected refreshed preview")
    };
    assert_ne!(changed, second_bytes);
    fs::write(dir.join("child.tex"), child_text).unwrap();
    assert_eq!(
        fs::read_to_string(fixture.dir.join("main.tex")).unwrap(),
        saved_main
    );
    assert_eq!(
        fs::read_to_string(fixture.dir.join("child.tex")).unwrap(),
        child_text
    );
    assert!(!fixture.dir.join(".refract-build/main.pdf").exists());

    // The worker must follow saved metadata even if it was queued with an
    // older BloodTex project snapshot.
    crate::update_project_setting(
        &fixture.projects,
        &project,
        crate::ProjectSetting::Engine(LatexEngine::PdfLatex),
    )
    .unwrap();
    assert!(
        compile_project_draft_preview(&fixture.projects, &project, &toolchain, &overlay, &cancel)
            .unwrap()
            .is_none()
    );
    let previews_root = fixture.projects.join(".refract-previews");
    assert!(
        !previews_root.exists() || fs::read_dir(&previews_root).unwrap().next().is_none(),
        "staging temp dir must be cleaned up"
    );
}

#[test]
fn bloodtex_stream_rejects_non_pdf_and_spills_large_output() {
    let dir = tempfile::tempdir().unwrap();
    assert!(read_bloodtex_pdf(&b"diagnostic"[..], dir.path(), 8).is_err());
    let bytes = b"%PDF-1.7\nlarge document";
    let StreamedPdf::Large(file) = read_bloodtex_pdf(&bytes[..], dir.path(), 8).unwrap() else {
        panic!("expected file")
    };
    assert_eq!(fs::read(file.path()).unwrap(), bytes);
}

#[test]
fn keeps_disk_and_memory_previews_when_the_build_replaces_its_pdf() {
    let fixture = Fixture::new();
    fs::create_dir(&fixture.output).unwrap();
    let pdf = fixture.output.join("main.pdf");
    let original = b"%PDF-1.4\nPrevious document\n";
    let cancel = AtomicBool::new(false);

    for memory_limit in [0, original.len() as u64] {
        fs::write(&pdf, original).unwrap();
        let (snapshot, digest) =
            snapshot_pdf(build_file(&pdf).unwrap(), memory_limit, &cancel).unwrap();
        assert_eq!(&digest, blake3::hash(original).as_bytes());
        fs::remove_file(&pdf).unwrap();
        fs::write(&pdf, b"%PDF-1.4\nReplacement\n").unwrap();

        match snapshot {
            RetainedPdf::Bytes(bytes) => {
                assert_ne!(memory_limit, 0);
                assert_eq!(bytes.as_slice(), original);
            }
            RetainedPdf::File(file) => {
                assert_eq!(memory_limit, 0);
                #[cfg(windows)]
                {
                    let path = file.path().to_owned();
                    assert_eq!(fs::read(&path).unwrap(), original);
                    assert!(fs::write(&path, b"overwrite").is_err());
                    assert!(fs::remove_file(&path).is_err());
                    drop(file);
                    assert!(!path.exists());
                }
                #[cfg(all(
                    feature = "portable-pdf",
                    any(target_os = "linux", target_os = "macos")
                ))]
                assert_eq!(file.map().unwrap().as_ref(), original);
                #[cfg(not(any(
                    windows,
                    all(
                        feature = "portable-pdf",
                        any(target_os = "linux", target_os = "macos")
                    )
                )))]
                {
                    use std::io::{Seek, SeekFrom};
                    let mut file = &file.file;
                    file.seek(SeekFrom::Start(0)).unwrap();
                    let mut bytes = Vec::new();
                    file.read_to_end(&mut bytes).unwrap();
                    assert_eq!(bytes, original);
                }
            }
        }
    }
}

#[test]
fn captures_the_pdf_while_the_build_lock_is_held() {
    let fixture = Fixture::new();
    let cancel = AtomicBool::new(false);
    let settings = build_settings(&fixture.projects, &fixture.project).unwrap();
    let mut snapshot = None;
    build(
        &fixture.dir,
        &settings,
        &fixture.toolchain,
        &cancel,
        false,
        |_, _| {
            fs::write(fixture.output.join("main.pdf"), b"%PDF-fixture")?;
            Ok(success("rendered"))
        },
        |pdf, expected, _| {
            assert!(expected.is_none());
            let error = lock_build_directory(&fixture.output).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
            let (retained, digest) = snapshot_with_digest(pdf, &cancel).unwrap();
            snapshot = Some(retained);
            Some(digest)
        },
    )
    .unwrap();
    assert!(matches!(snapshot, Some(RetainedPdf::Bytes(_))));
}

#[test]
fn reuses_only_verified_outputs_and_honors_forced_builds() {
    let fixture = Fixture::new();
    let dependency = fixture._profile.path().join("external.sty");
    fs::write(&dependency, "before").unwrap();
    fs::create_dir_all(fixture.toolchain.bin()).unwrap();
    fs::write(fixture.toolchain.executable("pdflatex"), "engine").unwrap();
    let settings = build_settings(&fixture.projects, &fixture.project).unwrap();
    let cancel = AtomicBool::new(false);
    let compile = |force, may_run: bool| {
        build(
            &fixture.dir,
            &settings,
            &fixture.toolchain,
            &cancel,
            force,
            |_, _| {
                assert!(may_run, "the engine ran despite a current cached build");
                for (name, data) in [
                    ("main.pdf", "%PDF-fixture"),
                    ("main.log", "Build log"),
                    ("main.synctex.gz", "Sync data"),
                    ("main.aux", "\\relax\n"),
                ] {
                    fs::write(fixture.output.join(name), data)?;
                }
                File::options()
                    .write(true)
                    .open(fixture.output.join("main.pdf"))?
                    .set_len(16 * 1024 * 1024)?;
                fs::write(
                    fixture.output.join("main.fls"),
                    format!(
                        "INPUT ./main.tex\nINPUT {}\nOUTPUT {}\n",
                        dependency.display(),
                        tool_path(&fixture.output).join("main.aux").display(),
                    ),
                )?;
                Ok(success("rendered"))
            },
            |path, _, _| {
                assert!(lock_build_directory(path.parent().unwrap()).is_err());
                None
            },
        )
        .unwrap()
        .cached
    };
    assert!(!compile(false, true));
    // Drop process-local state to model reopening after an app restart.
    build_cache::take(&fixture.dir);
    assert!(compile(false, false));
    assert!(!compile(true, true));
    fs::write(&dependency, "change").unwrap();
    assert!(!compile(false, true));
    fs::write(fixture.dir.join("extra.tex"), "a newly visible file").unwrap();
    assert!(!compile(false, true));
    fs::write(fixture.output.join("main.pdf"), b"%PDF-replaced").unwrap();
    assert!(!compile(false, true));
    fs::remove_file(fixture.output.join("main.synctex.gz")).unwrap();
    assert!(!compile(false, true));
    assert!(compile(false, false));
    let cache = fixture.output.join("preview-v1.json");
    // Only the expected content hash changes. Even a perfect metadata
    // match must not bypass the independent check of the PDF bytes.
    let mut saved: Value = serde_json::from_slice(&fs::read(&cache).unwrap()).unwrap();
    saved["pdf_hash"] = serde_json::json!(vec![0u8; 32]);
    fs::write(&cache, saved.to_string()).unwrap();
    assert!(!compile(false, true));
    fs::write(&cache, "invalid cache").unwrap();
    assert!(!compile(false, true));
    fs::remove_file(&cache).unwrap();
    fs::create_dir(&cache).unwrap();
    assert!(!compile(false, true));
    assert!(!compile(true, true));
}

#[test]
fn source_changes_during_compilation_prevent_recording_even_for_unread_files() {
    for changed in ["main.tex", "unused.tex"] {
        let f = Fixture::new();
        fs::create_dir_all(f.toolchain.bin()).unwrap();
        fs::write(f.toolchain.executable("pdflatex"), "engine").unwrap();
        fs::write(f.dir.join("unused.tex"), "unused").unwrap();
        let result = f
            .build(&AtomicBool::new(false), |_, _| {
                fs::write(f.dir.join(changed), "Changed after the initial scan")?;
                for (name, contents) in [
                    ("main.pdf", "%PDF-content"),
                    ("main.log", "Build log"),
                    ("main.synctex.gz", "Sync data"),
                    ("main.aux", "\\relax\n\\gdef \\@abspage@last{1}\n"),
                    (
                        "main.fls",
                        "INPUT main.tex\nOUTPUT .refract-build/main.aux\n",
                    ),
                ] {
                    fs::write(f.output.join(name), contents)?;
                }
                Ok(success("rendered"))
            })
            .unwrap();
        assert!(result.pdf.is_some());
        assert!(!f.output.join("preview-v1.json").exists(), "{changed}");
    }
}

#[test]
fn shares_live_previews_only_after_checking_the_current_pdf() {
    let f = Fixture::new();
    fs::create_dir_all(f.toolchain.bin()).unwrap();
    fs::write(f.toolchain.executable("pdflatex"), "engine").unwrap();
    let cancel = AtomicBool::new(false);
    let output = f.output.join("main.pdf");
    let compile = |bytes: &[u8]| {
        let (build, preview) = compile_with_preview(
            &f.projects,
            &f.project,
            &f.toolchain,
            &cancel,
            false,
            |_, _| {
                fs::write(&output, bytes)?;
                fs::write(f.output.join("main.log"), "Build log")?;
                fs::write(f.output.join("main.synctex.gz"), "Sync data")?;
                fs::write(f.output.join("main.fls"), "INPUT ./main.tex\n")?;
                Ok(success("rendered"))
            },
        )
        .unwrap();
        (build.cached, preview.unwrap().unwrap())
    };
    let (false, RetainedPdf::Bytes(original)) = compile(b"%PDF-v1") else {
        panic!()
    };
    let (true, RetainedPdf::Bytes(hit)) = compile(b"unused") else {
        panic!()
    };
    assert!(Arc::ptr_eq(&hit, &original));

    // Force the disk representation without allocating a large fixture.
    let (disk, hash) = snapshot_pdf(build_file(&output).unwrap(), 0, &cancel).unwrap();
    build_cache::remember_preview(&output, hash, &disk);
    let RetainedPdf::File(first) = disk else {
        panic!()
    };
    let (true, RetainedPdf::File(hit)) = compile(b"unused") else {
        panic!()
    };
    assert!(Arc::ptr_eq(&hit, &first));
    let weak = Arc::downgrade(&hit);
    drop(hit);
    drop(first);
    assert!(weak.upgrade().is_none());

    let (true, RetainedPdf::Bytes(reopened)) = compile(b"unused") else {
        panic!()
    };
    assert_eq!(reopened.as_slice(), original.as_slice());
    // Even with the verified snapshot still open, new bytes of the same
    // length at the compiler's output path must force a real rebuild.
    fs::write(&output, b"%PDF-v2").unwrap();
    let (false, RetainedPdf::Bytes(fresh)) = compile(b"%PDF-v3") else {
        panic!()
    };
    assert_eq!(fresh.as_slice(), b"%PDF-v3");
    assert_eq!(reopened.as_slice(), b"%PDF-v1");
}

#[test]
fn failed_cache_checks_never_publish_a_stale_preview_on_rebuild() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.toolchain.bin()).unwrap();
    fs::write(fixture.toolchain.executable("pdflatex"), "engine").unwrap();
    let cache = fixture.output.join("preview-v1.json");
    let compile = |force, code: Option<i32>, pdf: Option<&[u8]>| {
        let mut ran = false;
        let (build, preview) = compile_with_preview(
            &fixture.projects,
            &fixture.project,
            &fixture.toolchain,
            &AtomicBool::new(false),
            force,
            |_, cancel| {
                ran = true;
                if let Some(pdf) = pdf {
                    fs::write(fixture.output.join("main.pdf"), pdf)?;
                }
                if code == Some(0) {
                    fs::write(fixture.output.join("main.log"), "Build log")?;
                    fs::write(fixture.output.join("main.synctex.gz"), "Sync data")?;
                    fs::write(fixture.output.join("main.fls"), "INPUT ./main.tex\n")?;
                } else if code.is_none() {
                    cancel.store(true, Ordering::Relaxed);
                }
                let log = String::new();
                Ok(ProcessOutput { code, log })
            },
        )
        .unwrap();
        (ran, build, preview)
    };
    for (code, pdf, cancelled, expected) in [
        (
            Some(0),
            Some(b"%PDF-v2".as_slice()),
            false,
            Some(b"%PDF-v2".as_slice()),
        ),
        (Some(1), Some(b"%PDF-partial".as_slice()), false, None),
        (None, None, true, None),
    ] {
        let (_, _, seed) = compile(true, Some(0), Some(b"%PDF-v1"));
        assert!(matches!(seed, Some(Ok(RetainedPdf::Bytes(b))) if b.as_slice() == b"%PDF-v1"));
        // Keep the fingerprint matching so try_reuse snapshots the stale PDF before rejecting it.
        let mut saved: Value = serde_json::from_slice(&fs::read(&cache).unwrap()).unwrap();
        saved["pdf_hash"] = serde_json::json!(vec![0u8; 32]);
        fs::write(&cache, saved.to_string()).unwrap();
        let (ran, build, preview) = compile(false, code, pdf);
        assert!(ran && !build.cached && build.exit_code == code && build.cancelled == cancelled);
        assert_eq!(build.pdf.is_some(), expected.is_some());
        assert_eq!(fixture.output.join("main.pdf").exists(), expected.is_some());
        match (&preview, expected) {
            (Some(Ok(RetainedPdf::Bytes(b))), Some(want)) => assert_eq!(b.as_slice(), want),
            (None, None) => {}
            _ => panic!("unexpected preview: {preview:?}"),
        }
    }
    // A large PDF and a live preview can both match while a dependency
    // fails its independent check. A failed rebuild must discard both.
    let mut large = b"%PDF-large".to_vec();
    large.resize(4 * 1024 * 1024 + 1, 0);
    let (_, _, held) = compile(true, Some(0), Some(&large));
    assert!(matches!(held, Some(Ok(_))));
    assert!(compile(false, None, None).1.cached);
    fs::write(fixture.output.join("main.synctex.gz"), "changed").unwrap();
    let (ran, failed, preview) = compile(false, Some(1), None);
    assert!(ran && !failed.cached && failed.pdf.is_none() && preview.is_none());
}

#[test]
fn chapter_references_require_a_complete_recorder_and_matching_bytes() {
    let f = Fixture::new();
    fs::create_dir(&f.output).unwrap();
    let chapter = f.output.join("chapter.aux");
    let aux = f.output.join("main.aux");
    let recorder = f.output.join("main.fls");
    fs::write(&aux, "\\relax\n\\@input{chapter.aux}\n").unwrap();
    fs::write(&chapter, r"\newlabel{a}{{1}{2}}").unwrap();
    let pass = |records: &str| {
        fs::write(
            &recorder,
            format!(
                "INPUT main.tex\nINPUT .refract-build/main.aux\n\
                     OUTPUT .refract-build/main.aux\n{records}"
            ),
        )
        .unwrap();
        recorded_pass(&f.dir, &f.output, LatexEngine::PdfLatex)
    };
    let input = "INPUT .refract-build/chapter.aux\n";
    let output = "OUTPUT .refract-build/chapter.aux\n";
    let both = format!("{input}{output}");
    let record = pass(&both).unwrap();
    let references = || ReferenceFiles::read(&f.output, record.lists);
    let saved = references().unwrap();
    assert!(pass(input).is_none());
    assert!(pass(&format!("{output}{input}")).is_none());
    assert!(pass(&format!("{both}OUTPUT .refract-build/other.aux\n")).is_none());
    fs::write(&chapter, r"\newlabel{a}{{1}{3}}").unwrap();
    assert!(references().is_some_and(|changed| changed != saved));
    fs::remove_file(&chapter).unwrap();
    assert!(references().is_none());
    fs::write(&aux, "\\@input{chapter.aux}\n\\@input{other.aux}\n").unwrap();
    assert!(pass(&both).is_none());
}

#[test]
fn fragile_frames_must_be_written_then_read_in_the_same_slide_pass() {
    let f = Fixture::new();
    fs::create_dir(&f.output).unwrap();
    let pass = |records: &str, slides: bool| {
        let navigation = if slides {
            "OUTPUT .refract-build/main.nav\n"
        } else {
            ""
        };
        fs::write(
            f.output.join("main.fls"),
            format!("INPUT main.tex\nOUTPUT .refract-build/main.aux\n{records}{navigation}"),
        )
        .unwrap();
        recorded_pass(&f.dir, &f.output, LatexEngine::PdfLatex)
    };
    let write = "OUTPUT .refract-build/main.vrb\n";
    let read = "INPUT .refract-build/main.vrb\n";
    let normal = format!("{write}{read}{read}");
    let labelled = normal.replace("main.vrb", "main.12.vrb");
    let frames = format!("{normal}{labelled}{normal}");
    let result = pass(&frames, true).unwrap();
    for file in ["main.vrb", "main.12.vrb"] {
        assert!(result.sources.contains(&tool_path(&f.output).join(file)));
    }
    assert!(pass(&frames, false).is_none());
    assert!(pass(&format!("{read}{normal}"), true).is_none());
    assert!(pass(&format!("{normal}{write}"), true).is_none());
    assert!(pass(&format!("{write}{normal}"), true).is_none());
    assert!(pass(&format!("{write}{labelled}"), true).is_none());
    for name in [
        "main..vrb",
        "main.a.vrb",
        "other.vrb",
        "part/main.vrb",
        "../main.vrb",
    ] {
        assert!(pass(&normal.replace("main.vrb", name), true).is_none());
    }
}

#[test]
fn slide_navigation_and_generated_indexes_participate_in_reference_checks() {
    let f = Fixture::new();
    fs::create_dir(&f.output).unwrap();
    fs::write(f.output.join("main.aux"), r"\relax").unwrap();
    let recorder = f.output.join("main.fls");
    for name in ["main.nav", "main.snm", "main.lol", "main.loa"] {
        let path = f.output.join(name);
        fs::write(&path, "first").unwrap();
        fs::write(
            &recorder,
            format!(
                "INPUT main.tex\nINPUT .refract-build/main.aux\nOUTPUT .refract-build/main.aux\n\
                 INPUT .refract-build/{name}\nOUTPUT .refract-build/{name}\n"
            ),
        )
        .unwrap();
        let pass = recorded_pass(&f.dir, &f.output, LatexEngine::PdfLatex).unwrap();
        let read = || ReferenceFiles::read(&f.output, pass.lists);
        let original = read().unwrap();
        fs::write(&path, "other").unwrap();
        assert!(read().is_some_and(|changed| changed != original));
        fs::remove_file(path).unwrap();
        assert!(read().is_none());
    }
}

#[test]
fn warm_bibtex_uses_the_chapters_in_the_verified_reference_digest() {
    let f = Fixture::new();
    fs::create_dir_all(f.output.join("parts")).unwrap();
    let main = f.output.join("main.aux");
    let part = f.output.join("parts/a.aux");
    fs::write(
        &main,
        "\\citation{one}\n\\@input{parts/a.aux}\n\\citation{three}\n\\bibdata{papers}\n\\bibstyle{plain}\n",
    )
    .unwrap();
    fs::write(&part, "\\citation{two}\n\\newlabel{x}{{1}{2}}\n").unwrap();
    let lists = [false; CONTENT_LISTS.len()];
    let read = || {
        let mut request = String::new();
        let refs = ReferenceFiles::read_with_backup(
            &f.output,
            lists,
            Some(&mut ReferenceBackup::default()),
            Some(&mut request),
        )?;
        Some((refs, request))
    };
    let (original, request) = read().unwrap();
    assert!(ReferenceFiles::read(&f.output, lists) == Some(original));
    assert_eq!(
        request,
        "\\citation{one}\n\\citation{two}\n\\citation{three}\n\\bibdata{papers}\n\\bibstyle{plain}\n"
    );
    fs::write(&part, "\\citation{two}\n\\newlabel{x}{{1}{3}}\n").unwrap();
    let (changed, same_request) = read().unwrap();
    assert!(changed != original);
    assert_eq!(request, same_request);
    fs::write(&part, "\\citation{four}\n").unwrap();
    assert_ne!(read().unwrap().1, request);
    fs::remove_file(&part).unwrap();
    assert!(read().is_none());
    fs::write(&main, b"\\relax\n\\newlabel{a}{{\xe9}{1}}\n").unwrap();
    assert!(ReferenceFiles::read(&f.output, lists).is_some());
    assert!(read().is_none());
}

#[test]
fn references_hash_legacy_text_as_bytes_and_reject_ambiguous_chapter_names() {
    let fixture = Fixture::new();
    fs::create_dir_all(&fixture.output).unwrap();
    let aux = fixture.output.join("main.aux");
    let read = || ReferenceFiles::read(&fixture.output, [false; CONTENT_LISTS.len()]);
    fs::write(&aux, b"\\relax\n\\newlabel{x}{{\xe9}{1}}\n").unwrap();
    let saved = read().unwrap();
    fs::write(&aux, b"\\relax\n\\newlabel{x}{{\xe8}{1}}\n").unwrap();
    assert!(read().is_some_and(|changed| changed != saved));
    fs::write(&aux, b"\\relax\n\\@input{ch\xe9.aux}\n").unwrap();
    assert!(read().is_none());
}

#[test]
fn only_skips_page_count_mentions_in_installed_package_documentation() {
    let package = Path::new("example.sty");
    let docs = b"%% Documentation\r\n%% See \\PreviousTotalPages or \\@abspage@last.\n";
    assert!(!reads_previous_page_count(package, false, docs));
    assert!(reads_previous_page_count(package, true, docs));
    assert!(reads_previous_page_count(
        Path::new("chapter.tex"),
        false,
        docs
    ));
    for code in [
        r"\ifnum\PreviousTotalPages>2",
        r"\typeout{\@abspage@last}",
        r"\catcode37=12",
        r"\relax %% \@abspage@last",
    ] {
        let source = [docs.as_slice(), code.as_bytes()].concat();
        assert!(reads_previous_page_count(package, false, &source));
    }
    assert!(reads_previous_page_count(
        package,
        false,
        b"%% Docs\r\\PreviousTotalPages"
    ));
}

#[test]
fn source_scans_share_the_project_budget_and_check_every_chapter() {
    let fixture = Fixture::new();
    let cancel = AtomicBool::new(false);
    let sources: BTreeSet<_> = (0..64)
        .map(|n| {
            let path = fixture.dir.join(format!("chapter-{n:02}.tex"));
            fs::write(&path, "A chapter").unwrap();
            tool_path(&path).to_owned()
        })
        .collect();
    let last = sources.last().unwrap();
    let page_count = || uses_previous_page_count(&fixture.dir, &sources, &cancel);
    assert!(!page_count().unwrap());
    fs::write(last, r"\ifnum\pdfdraftmode=1").unwrap();
    assert!(!page_count().unwrap());
    let needs_full =
        |engine| requires_full_passes(&fixture.dir, &sources, Some(engine), &cancel).unwrap();
    assert!(needs_full(LatexEngine::PdfLatex));
    fs::write(last, r"\ifnum\synctex=0").unwrap();
    assert!(needs_full(LatexEngine::PdfLatex));
    assert!(!needs_full(LatexEngine::LuaLatex));
    assert!(!needs_full(LatexEngine::XeLatex));
    fs::write(last, r"\PreviousTotalPages").unwrap();
    assert!(page_count().unwrap());
    cancel.store(true, Ordering::Relaxed);
    assert_eq!(page_count().unwrap_err().kind(), io::ErrorKind::Interrupted);
    cancel.store(false, Ordering::Relaxed);
    // Once the chapters exceed the aux scan limit we still have to
    // recognize a page count at the very end of a large book.
    File::create(last)
        .unwrap()
        .set_len(AUX_SCAN_LIMIT as u64 + 1)
        .unwrap();
    assert!(!page_count().unwrap());
    File::options()
        .append(true)
        .open(last)
        .unwrap()
        .write_all(br"\PreviousTotalPages")
        .unwrap();
    assert!(page_count().unwrap());
    for path in sources.iter().rev().take(2) {
        File::create(path)
            .unwrap()
            .set_len(PROJECT_SCAN_LIMIT / 2)
            .unwrap();
    }
    assert_eq!(page_count().unwrap_err().kind(), io::ErrorKind::InvalidData);
}

#[test]
fn external_font_data_leaves_room_for_the_document_but_still_gets_checked() {
    let f = Fixture::new();
    let cancel = AtomicBool::new(false);
    let source = f.dir.join("chapter.tex");
    let data = f._profile.path().join("UnicodeData.txt");
    let package = f._profile.path().join("extra.sty");
    File::create(&source)
        .unwrap()
        .set_len(2 * 1024 * 1024)
        .unwrap();
    File::create(&data)
        .unwrap()
        .set_len(7 * 1024 * 1024)
        .unwrap();
    fs::write(&package, "standard package").unwrap();
    let paths = [&source, &data, &package]
        .map(|path| tool_path(path).to_owned())
        .into_iter()
        .collect();
    let check = || uses_previous_page_count(&f.dir, &paths, &cancel);
    assert!(!check().unwrap());
    fs::write(&package, r"\PreviousTotalPages").unwrap();
    assert!(check().unwrap());
    File::create(&package)
        .unwrap()
        .set_len(1024 * 1024 + 1)
        .unwrap();
    assert_eq!(check().unwrap_err().kind(), io::ErrorKind::InvalidData);
}

#[test]
fn uses_one_pass_only_when_warm_references_stay_stable() {
    let fixture = Fixture::new();
    let root = fixture.dir.join("main.tex");
    let aux = fixture.output.join("main.aux");
    let toc = fixture.output.join("main.toc");
    fs::create_dir_all(fixture.toolchain.bin()).unwrap();
    fs::write(fixture.toolchain.executable("pdflatex"), "engine").unwrap();
    let compile = |edit, records: &str, contents: &str, first_reads_aux, rejected, expected| {
        fs::write(&root, format!("Edit {edit}")).unwrap();
        let mut passes = 0;
        let result = fixture
            .build(&AtomicBool::new(false), |_, _| {
                passes += 1;
                let reads_aux = aux.exists();
                if passes == 1 {
                    assert_eq!(reads_aux, first_reads_aux);
                    if rejected {
                        return Ok(ProcessOutput {
                            code: Some(1),
                            log: "Unknown command from old aux".into(),
                        });
                    }
                }
                if rejected && passes == 2 {
                    assert!(!reads_aux);
                }
                fs::write(
                    &aux,
                    format!("\\relax\n{records}\\gdef \\@abspage@last{{1}}\n"),
                )?;
                fs::write(&toc, contents)?;
                let input = if reads_aux {
                    "INPUT .refract-build/main.aux\n"
                } else {
                    ""
                };
                fs::write(
                    fixture.output.join("main.fls"),
                    format!(
                        "INPUT main.tex\n{input}OUTPUT .refract-build/main.aux\nOUTPUT .refract-build/main.toc\n"
                    ),
                )?;
                fs::write(fixture.output.join("main.synctex.gz"), "Sync data")?;
                fs::write(fixture.output.join("main.log"), "Build log")?;
                fs::write(fixture.output.join("main.pdf"), b"%PDF-fixture")?;
                Ok(success("rendered"))
            })
            .unwrap();
        assert_eq!(passes, expected);
        assert!(!result.cached);
        assert!(result.pdf.is_some());
        assert!(!result.log.contains("Unknown command"));
    };
    let label = "\\newlabel{section}{{1}{1}}\n";
    compile(0, label, "Introduction", false, false, 2);
    // An edit may supersede an unchanged preview request while we are
    // checking the PDF. No build output has been replaced at that point.
    let cancel = AtomicBool::new(false);
    let interrupted = build(
        &fixture.dir,
        &build_settings(&fixture.projects, &fixture.project).unwrap(),
        &fixture.toolchain,
        &cancel,
        false,
        |_, _| panic!("a cancelled lookup started the engine"),
        |_, expected, _| {
            assert!(expected.is_some());
            cancel.store(true, Ordering::Relaxed);
            None
        },
    )
    .unwrap();
    assert!(interrupted.cancelled);
    compile(1, label, "Introduction", true, false, 1);
    // Cancellation can also arrive after a forced compile has finished
    // typesetting, while the editor is retaining its PDF. Even then the
    // next request must detect an intervening change to the references.
    for changed in [false, true] {
        let cancel = AtomicBool::new(false);
        let interrupted = build(
            &fixture.dir,
            &build_settings(&fixture.projects, &fixture.project).unwrap(),
            &fixture.toolchain,
            &cancel,
            true,
            |_, _| {
                assert!(aux.exists() && toc.exists());
                fs::write(
                    fixture.output.join("main.fls"),
                    "INPUT main.tex\nINPUT .refract-build/main.aux\n\
                     OUTPUT .refract-build/main.aux\nOUTPUT .refract-build/main.toc\n",
                )?;
                fs::write(fixture.output.join("main.pdf"), b"%PDF-new")?;
                Ok(success("rendered"))
            },
            |_, expected, _| {
                assert!(expected.is_none());
                cancel.store(true, Ordering::Relaxed);
                None
            },
        )
        .unwrap();
        assert!(cancel.load(Ordering::Relaxed));
        assert!(interrupted.cancelled && interrupted.pdf.is_none());
        assert!(!fixture.output.join("preview-v1.json").exists());
        if changed {
            fs::write(&aux, "modified after capture").unwrap();
        }
        compile(
            10,
            label,
            "Introduction",
            !changed,
            false,
            1 + usize::from(changed),
        );
    }
    let before = reference_digest(&fixture.output).unwrap();
    fs::write(&root, "Interrupted while typesetting").unwrap();
    let cancelled = fixture
        .build(&AtomicBool::new(false), |_, flag| {
            fs::write(&aux, "half a label")?;
            fs::remove_file(&toc)?;
            fs::write(fixture.output.join("main.pdf"), "%PDF-incomplete")?;
            flag.store(true, Ordering::Relaxed);
            Ok(success("interrupted"))
        })
        .unwrap();
    assert!(cancelled.cancelled && cancelled.pdf.is_none());
    assert!(!fixture.output.join("main.pdf").exists());
    assert!(!fixture.output.join("preview-v1.json").exists());
    assert_eq!(reference_digest(&fixture.output), Some(before));
    compile(2, label, "Introduction", true, false, 1);
    compile(3, label, "Renamed", true, false, 2);
    compile(4, "", "Renamed", true, false, 2);
    compile(5, "", "Renamed", true, true, 3);
    fs::write(&aux, "Unverified auxiliary data").unwrap();
    compile(6, "", "Renamed", false, false, 2);
    // A long paper already needs a speculative pass on a cold build.
    // A short one should pay for the retry on the first typo only.
    for (padding, expected) in [(256 * 1024, 2), (0, 2), (1, 1)] {
        fs::write(&root, format!("\\ref{{s}}\\typo{}", " ".repeat(padding))).unwrap();
        let mut attempts = 0;
        let failed = fixture
            .build(&AtomicBool::new(false), |_, _| {
                attempts += 1;
                assert_eq!(aux.exists(), attempts == 1 && expected == 2);
                fs::write(&aux, "incomplete")?;
                Ok(ProcessOutput {
                    code: Some(1),
                    log: format!("failure {attempts}"),
                })
            })
            .unwrap();
        assert_eq!(attempts, expected);
        assert_eq!(failed.log.trim(), format!("failure {expected}"));
        assert!(failed.pdf.is_none());
    }
}

#[test]
fn restores_interrupted_chapters_only_in_the_locked_directory() {
    let f = Fixture::new();
    fs::create_dir_all(f.output.join("nested")).unwrap();
    let nested = f.output.join("nested/sub.aux");
    fs::write(&nested, "original").unwrap();
    let mut main = String::from("\\@input{nested/sub.aux}\n");
    for n in 0..12 {
        main.push_str(&format!("\\@input{{part{n}.aux}}\n"));
        fs::write(f.output.join(format!("part{n}.aux")), n.to_string()).unwrap();
    }
    fs::write(f.output.join("main.aux"), main).unwrap();
    let mut backup = ReferenceBackup::default();
    let lists = [false; CONTENT_LISTS.len()];
    let before =
        ReferenceFiles::read_with_backup(&f.output, lists, Some(&mut backup), None).unwrap();
    fs::write(f.output.join("part2.aux"), "partial").unwrap();
    fs::write(&nested, "changed").unwrap();
    backup.restore(&f.output).unwrap();
    assert_eq!(fs::read(f.output.join("part2.aux")).unwrap(), b"2");
    assert_eq!(fs::read(&nested).unwrap(), b"changed");
    assert!(ReferenceFiles::read(&f.output, lists).unwrap() != before);
    fs::write(&nested, "original").unwrap();
    assert!(ReferenceFiles::read(&f.output, lists).unwrap() == before);
}

#[test]
fn interrupted_build_does_not_restore_over_a_link() {
    let f = Fixture::new();
    fs::create_dir(&f.output).unwrap();
    let source = f.dir.join("other.tex");
    let aux = f.output.join("main.aux");
    fs::write(&source, "keep").unwrap();
    fs::hard_link(&source, &aux).unwrap();
    let mut backup = ReferenceBackup::default();
    backup.keep("main.aux", b"verified".to_vec());
    assert!(backup.restore(&f.output).is_err());
    assert_eq!(fs::read(&source).unwrap(), b"keep");
    assert_eq!(fs::read(&aux).unwrap(), b"keep");
}

#[test]
fn warm_outlines_require_a_verified_read_and_stable_bookmarks() {
    enum Setup {
        Keep,
        WriteOutline(&'static str),
        RemoveOutline,
    }
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.toolchain.bin()).unwrap();
    fs::write(fixture.toolchain.executable("pdflatex"), "engine").unwrap();
    let outline = fixture.output.join("main.out");
    let aux = fixture.output.join("main.aux");
    for (edit, setup, bookmarks, warm_aux, warm_outline, expected) in [
        ("first", Setup::Keep, Some("A"), false, false, 2),
        ("text edit", Setup::Keep, Some("A"), true, true, 1),
        ("rename", Setup::Keep, Some("B"), true, true, 2),
        (
            "after tampering",
            Setup::WriteOutline("X"),
            Some("B"),
            false,
            false,
            2,
        ),
        (
            "after deletion",
            Setup::RemoveOutline,
            Some("B"),
            false,
            false,
            2,
        ),
        ("drop hyperref", Setup::Keep, None, true, true, 2),
        (
            "still without hyperref",
            Setup::WriteOutline("stale"),
            None,
            true,
            false,
            1,
        ),
    ] {
        match setup {
            Setup::Keep => {}
            Setup::WriteOutline(text) => fs::write(&outline, text).unwrap(),
            Setup::RemoveOutline => fs::remove_file(&outline).unwrap(),
        }
        fs::write(fixture.dir.join("main.tex"), edit).unwrap();
        let mut passes = 0;
        let result = fixture
            .build(&AtomicBool::new(false), |_, _| {
                passes += 1;
                if passes == 1 {
                    assert_eq!(aux.exists(), warm_aux, "{edit}");
                    assert_eq!(outline.exists(), warm_outline, "{edit}");
                } else {
                    assert!(aux.exists(), "{edit}");
                    assert_eq!(outline.exists(), bookmarks.is_some(), "{edit}");
                }
                let mut recorder = String::from("INPUT main.tex\n");
                if aux.exists() {
                    recorder.push_str("INPUT .refract-build/main.aux\n");
                }
                if bookmarks.is_some() && outline.exists() {
                    recorder.push_str("INPUT .refract-build/main.out\n");
                }
                recorder.push_str("OUTPUT .refract-build/main.aux\n");
                if let Some(text) = bookmarks {
                    recorder.push_str("OUTPUT .refract-build/main.out\n");
                    fs::write(&outline, text)?;
                }
                fs::write(
                    &aux,
                    "\\relax\n\\newlabel{fig}{{1}{1}}\n\\gdef \\@abspage@last{1}\n",
                )?;
                fs::write(fixture.output.join("main.fls"), recorder)?;
                fs::write(fixture.output.join("main.synctex.gz"), "Sync data")?;
                fs::write(fixture.output.join("main.log"), "Build log")?;
                fs::write(fixture.output.join("main.pdf"), b"%PDF-fixture")?;
                Ok(success("rendered"))
            })
            .unwrap();
        assert_eq!(passes, expected, "{edit}");
        assert_eq!(outline.exists(), bookmarks.is_some(), "{edit}");
        assert!(result.pdf.is_some());
    }
    fs::write(
        fixture.output.join("main.fls"),
        "INPUT main.tex\nOUTPUT .refract-build/main.aux\n\
         OUTPUT .refract-build/main.out\nINPUT .refract-build/main.out\n",
    )
    .unwrap();
    assert!(recorded_pass(&fixture.dir, &fixture.output, LatexEngine::PdfLatex).is_none());
}

#[test]
fn preview_rejects_invalid_and_linked_build_artifacts_and_honors_cancellation() {
    let fixture = Fixture::new();
    fs::create_dir(&fixture.output).unwrap();
    let pdf = fixture.output.join("main.pdf");
    let cancel = AtomicBool::new(false);
    let read = || retain_compiled_pdf(&fixture.projects, &fixture.project, &cancel);
    fs::write(&pdf, b"incomplete build").unwrap();
    assert_eq!(read().unwrap_err().kind(), io::ErrorKind::InvalidData);
    fs::write(&pdf, b"%PDF-1.4\n").unwrap();
    cancel.store(true, Ordering::Relaxed);
    assert_eq!(read().unwrap_err().kind(), io::ErrorKind::Interrupted);
    cancel.store(false, Ordering::Relaxed);
    fs::hard_link(&pdf, fixture.dir.join("linked.pdf")).unwrap();
    assert_eq!(read().unwrap_err().kind(), io::ErrorKind::InvalidData);
}

fn tool_name(command: &Command) -> String {
    Path::new(command.get_program())
        .file_stem()
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

fn success(log: &str) -> ProcessOutput {
    ProcessOutput {
        code: Some(0),
        log: log.to_owned(),
    }
}

#[test]
fn a_timed_out_step_fails_the_build_without_more_passes() {
    // The subprocess kill itself is covered in tex::process tests; here the
    // fake runner returns the timeout the real runner produces.
    let project = Fixture::new();
    let mut passes = 0;
    let result = project.build(&AtomicBool::new(false), |_, _| {
        passes += 1;
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "TeX step timed out",
        ))
    });
    let error = result.err().unwrap();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert_eq!(passes, 1);
}

#[test]
fn inspect_aux_stops_scanning_at_the_byte_cap() {
    let fixture = Fixture::new();
    fs::create_dir_all(&fixture.output).unwrap();
    let path = fixture.output.join("main.aux");
    let mut bytes = vec![b'x'; 8 * 1024 * 1024];
    bytes.extend_from_slice(br"\bibdata{references}");
    fs::write(&path, &bytes).unwrap();
    let info = inspect_aux(&path).unwrap();
    assert!(
        !info.bibliography,
        "needle past the scan cap must not be found"
    );
    assert!(!info.single_pass_candidate);
    fs::write(&path, b"\\relax\n\\bibdata{references}").unwrap();
    assert!(inspect_aux(&path).unwrap().bibliography);
}

#[test]
fn reads_only_the_compiled_pdf_for_the_library_thumbnail() {
    let fixture = Fixture::new();
    let read = || compiled_pdf_for_thumbnail(&fixture.projects, &fixture.project);
    assert!(read().unwrap().is_none());
    fs::create_dir(&fixture.output).unwrap();
    let pdf = fixture.output.join("main.pdf");
    fs::write(&pdf, b"incomplete build").unwrap();
    assert!(read().is_err());
    let bytes = b"%PDF-1.4\n";
    fs::write(&pdf, bytes).unwrap();
    assert_eq!(read().unwrap().as_deref(), Some(bytes.as_slice()));
    fs::hard_link(&pdf, fixture.dir.join("linked.pdf")).unwrap();
    assert!(read().is_err());
}

#[test]
fn loops_until_rerun_warnings_clear_and_stops_at_the_pass_cap() {
    // Converges on the third pass: the second pass still asks for a rerun
    // and changes the reference files, the third is clean.
    let project = Fixture::new();
    let mut passes = 0;
    let result = project
        .build(&AtomicBool::new(false), |_, _| {
            passes += 1;
            let version = passes.min(2);
            fs::write(
                project.output.join("main.aux"),
                format!(
                    "\\relax\n\\newlabel{{s}}{{{version}}}{{1}}\n\\gdef \\@abspage@last{{1}}\n"
                ),
            )?;
            fs::write(
                project.output.join("main.toc"),
                format!("contents-{version}"),
            )?;
            fs::write(
                project.output.join("main.fls"),
                "INPUT main.tex\nOUTPUT .refract-build/main.aux\nOUTPUT .refract-build/main.toc\n",
            )?;
            fs::write(project.output.join("main.synctex.gz"), "Sync data")?;
            fs::write(project.output.join("main.log"), "Build log")?;
            fs::write(project.output.join("main.pdf"), b"%PDF-fixture")?;
            Ok(success(if passes < 3 {
                "LaTeX Warning: Rerun to get cross-references right."
            } else {
                "rendered"
            }))
        })
        .unwrap();
    assert_eq!(passes, 3);
    assert!(result.pdf.is_some());

    // Never converges: reference files keep changing under a persistent
    // rerun warning, so the build stops at the five-pass cap.
    let project = Fixture::new();
    let mut passes = 0;
    let result = project
        .build(&AtomicBool::new(false), |_, _| {
            passes += 1;
            fs::write(
                project.output.join("main.aux"),
                format!("\\relax\n\\newlabel{{s}}{{{passes}}}{{1}}\n\\gdef \\@abspage@last{{1}}\n"),
            )?;
            fs::write(
                project.output.join("main.fls"),
                "INPUT main.tex\nOUTPUT .refract-build/main.aux\n",
            )?;
            fs::write(project.output.join("main.synctex.gz"), "Sync data")?;
            fs::write(project.output.join("main.log"), "Build log")?;
            fs::write(project.output.join("main.pdf"), b"%PDF-fixture")?;
            Ok(success(
                "LaTeX Warning: Rerun to get cross-references right.",
            ))
        })
        .unwrap();
    assert_eq!(passes, MAX_LATEX_PASSES);
    assert!(result.pdf.is_some());

    // The recorder does not show a read of the previous bookmarks. The
    // loop must still stop at the fixed point under a persistent warning.
    // Hyperref's main.out changes on the second pass and stabilizes on
    // the third, so the loop owes that third pass even though the aux
    // was already stable after the second.
    let project = Fixture::new();
    let mut passes = 0;
    let result = project
        .build(&AtomicBool::new(false), |_, _| {
            passes += 1;
            fs::write(
                project.output.join("main.aux"),
                "\\relax\n\\newlabel{s}{{1}{1}}\n\\gdef \\@abspage@last{1}\n",
            )?;
            fs::write(
                project.output.join("main.out"),
                format!("bookmarks-v{}", passes.min(2)),
            )?;
            fs::write(
                project.output.join("main.fls"),
                "INPUT main.tex\nOUTPUT .refract-build/main.aux\nOUTPUT .refract-build/main.out\n",
            )?;
            fs::write(project.output.join("main.synctex.gz"), "Sync data")?;
            fs::write(project.output.join("main.log"), "Build log")?;
            fs::write(project.output.join("main.pdf"), b"%PDF-fixture")?;
            Ok(success(
                "LaTeX Warning: Rerun to get cross-references right.",
            ))
        })
        .unwrap();
    assert_eq!(passes, 3);
    assert!(result.pdf.is_some());
}

#[cfg(not(windows))]
#[test]
fn draft_roots_with_literal_backslashes_are_unsafe_off_windows() {
    assert!(draft_root_is_safe(Path::new("/tmp/paper/main.tex")));
    assert!(!draft_root_is_safe(Path::new("/tmp/pa\\per/main.tex")));
    assert!(!draft_root_is_safe(Path::new("/tmp/paper/re%port.tex")));
}

#[test]
fn bibliography_hashes_keep_path_order_and_share_one_read_limit() {
    let f = Fixture::new();
    fs::create_dir_all(f.toolchain.bin()).unwrap();
    fs::write(f.toolchain.executable("biber"), "biber").unwrap();
    fs::create_dir(&f.output).unwrap();
    let mut request = String::new();
    for index in (0..12).rev() {
        let name = format!("volume{index}.bib");
        fs::write(f.dir.join(&name), index.to_string()).unwrap();
        request.push_str(&format!("<bcf:datasource>{name}</bcf:datasource>"));
    }
    fs::write(f.output.join("main.bcf"), &request).unwrap();
    let cancel = AtomicBool::new(false);
    let inputs = || {
        Backend::Biber.inputs(
            &f.dir,
            &f.output,
            &f.toolchain,
            LatexEngine::PdfLatex,
            None,
            &cancel,
        )
    };
    let original = inputs().unwrap();
    assert_eq!(original.1, request);
    for _ in 0..3 {
        assert!(inputs().unwrap() == original);
    }
    fs::write(f.dir.join("volume9.bib"), "x").unwrap();
    assert!(inputs().unwrap().0 != original.0);
    for index in [2, 10] {
        File::create(f.dir.join(format!("volume{index}.bib")))
            .unwrap()
            .set_len(16 * 1024 * 1024)
            .unwrap();
    }
    assert!(inputs().is_none());
}

#[test]
fn reuses_a_bibliography_only_when_its_requests_inputs_and_output_match() {
    for bibliography in ["bibtex", "biber"] {
        let fixture = Fixture::new();
        fs::create_dir_all(fixture.toolchain.bin()).unwrap();
        for tool in ["pdflatex", "bibtex", "biber"] {
            fs::write(fixture.toolchain.executable(tool), "engine").unwrap();
        }
        fs::write(fixture.dir.join("references.bib"), "bib v1").unwrap();
        fs::write(fixture.dir.join("local.bst"), "bst v1").unwrap();
        let source = fixture.dir.join("main.tex");
        let bbl = fixture.output.join("main.bbl");
        let aux = fixture.output.join("main.aux");
        fs::create_dir_all(&fixture.output).unwrap();
        // BibTeX searches the output directory before distribution styles.
        fs::write(fixture.output.join("local.bst"), "bst v1").unwrap();
        let compile = |may_run: bool, runs: &mut Vec<String>| {
            fixture
                .build(&AtomicBool::new(false), |command, _| {
                    assert!(
                        may_run,
                        "the bibliography build ran despite a current cache"
                    );
                    let tool = tool_name(&command);
                    let mut log = "rendered";
                    if tool == "pdflatex" {
                        let mut recorder = String::from("INPUT main.tex\n");
                        if aux.exists() {
                            recorder.push_str("INPUT .refract-build/main.aux\n");
                        }
                        let text = fs::read_to_string(&source)?;
                        let contents = fixture.output.join("main.toc");
                        let late_citation = text == "late citation"
                            && (contents.exists() || !bbl.exists());
                        if matches!(text.as_str(), "new heading" | "late citation") {
                            recorder.push_str("OUTPUT .refract-build/main.toc\n");
                            fs::write(contents, "New section")?;
                        }
                        if text == "rerun" && runs.is_empty() {
                            log = if bibliography == "biber" {
                                "Package biblatex Warning: Please (re)run Biber on the file"
                            } else {
                                "Please re-run BibTeX"
                            };
                        }
                        if bbl.exists() && text != "not read" {
                            recorder.push_str("INPUT .refract-build/main.bbl\n");
                        }
                        recorder.push_str("OUTPUT .refract-build/main.aux\n");
                        let key = if text == "new citation" || late_citation { "second" } else { "first" };
                        if bibliography == "bibtex" {
                            fs::write(&aux, format!(
                                "\\relax\n\\citation{{{key}}}\n\\bibdata{{references}}\n\\bibstyle{{local}}\n"
                            ))?;
                        } else {
                            // The Biber request can change with an identical aux.
                            fs::write(&aux, "\\relax\n\\gdef \\@abspage@last{1}\n")?;
                            recorder.push_str("OUTPUT .refract-build/main.bcf\nOUTPUT .refract-build/main.run.xml\n");
                            fs::write(fixture.output.join("main.run.xml"), "requests")?;
                            fs::write(
                                fixture.output.join("main.bcf"),
                                format!("<bcf:controlfile><bcf:section>\
                                 <bcf:datasource type=\"bibdata\">references.bib\
                                 </bcf:datasource><bcf:citekey>{key}</bcf:citekey>\
                                 </bcf:section></bcf:controlfile>"),
                            )?;
                        }
                        fs::write(fixture.output.join("main.fls"), recorder)?;
                        fs::write(fixture.output.join("main.synctex.gz"), "Sync data")?;
                        fs::write(fixture.output.join("main.log"), "Build log")?;
                        fs::write(fixture.output.join("main.pdf"), b"%PDF-fixture")?;
                    } else {
                        assert_eq!(tool, bibliography);
                        assert!(!bbl.exists(), "stale bibliography survived a clean retry");
                        assert!(aux.is_file());
                        assert_eq!(fixture.output.join("main.bcf").is_file(), bibliography == "biber");
                        fs::write(&bbl, "bibliography")?;
                    }
                    runs.push(tool);
                    Ok(success(log))
                })
                .unwrap()
        };
        let mut runs = Vec::new();
        let first = compile(true, &mut runs);
        assert_eq!(runs, ["pdflatex", bibliography, "pdflatex", "pdflatex"]);
        assert!(!first.cached);
        assert!(first.pdf.is_some());
        runs.clear();
        for tool in ["pdflatex", bibliography] {
            File::options()
                .write(true)
                .open(fixture.toolchain.executable(tool))
                .unwrap()
                .set_modified(std::time::SystemTime::UNIX_EPOCH)
                .unwrap();
        }
        let second = compile(false, &mut runs);
        assert!(second.cached, "{bibliography} build was not reused");
        assert!(runs.is_empty());
        // The Biber control file is removed before LaTeX starts. An
        // interrupted pass must leave the verified request available.
        fs::write(&source, "typing").unwrap();
        let interrupted = fixture
            .build(&AtomicBool::new(false), |command, flag| {
                assert_eq!(tool_name(&command), "pdflatex");
                fs::write(&aux, "unfinished")?;
                if bibliography == "biber" {
                    fs::write(fixture.output.join("main.bcf"), "truncated")?;
                    fs::write(fixture.output.join("main.run.xml"), "")?;
                }
                flag.store(true, Ordering::Relaxed);
                Ok(success("cancelled"))
            })
            .unwrap();
        assert!(interrupted.cancelled);
        fs::write(&source, "finished typing").unwrap();
        assert!(!compile(true, &mut runs).cached);
        assert_eq!(runs, ["pdflatex"]);
        runs.clear();
        for tamper in [false, true] {
            fs::write(&source, "invalid syntax").unwrap();
            let mut attempts = 0;
            let failed = fixture
                .build(&AtomicBool::new(false), |command, _| {
                    assert_eq!(tool_name(&command), "pdflatex");
                    attempts += 1;
                    assert_eq!(bbl.exists(), attempts == 1);
                    if tamper && attempts == 1 {
                        fs::write(&bbl, "unverified output")?;
                    }
                    fs::write(&aux, "unfinished")?;
                    fs::write(fixture.output.join("main.pdf"), "%PDF-incomplete")?;
                    Ok(ProcessOutput {
                        code: Some(1),
                        log: format!("error on attempt {attempts}"),
                    })
                })
                .unwrap();
            assert_eq!(attempts, 2);
            assert_eq!(failed.exit_code, Some(1));
            assert_eq!(failed.log.trim(), "error on attempt 2");
            assert!(!failed.cancelled && failed.pdf.is_none());
            assert!(!fixture.output.join("main.pdf").exists());
            assert!(!fixture.output.join("preview-v1.json").exists());
            assert_eq!(bbl.exists(), !tamper);
            fs::write(&source, "corrected").unwrap();
            assert!(!compile(true, &mut runs).cached);
            if tamper {
                assert_eq!(runs, ["pdflatex", bibliography, "pdflatex", "pdflatex"]);
            } else {
                assert_eq!(runs, ["pdflatex"]);
            }
            runs.clear();
        }
        // Same-size database edit, followed by a simultaneous data and
        // source edit. Only the first can use the old control file.
        let data = fixture.dir.join("references.bib");
        fs::write(&data, "bib v2").unwrap();
        assert!(!compile(true, &mut runs).cached);
        assert_eq!(runs, [bibliography, "pdflatex"]);
        runs.clear();
        fs::write(&data, "bib v3").unwrap();
        fs::write(&source, "combined edit").unwrap();
        assert!(!compile(true, &mut runs).cached);
        assert_eq!(runs, ["pdflatex", bibliography, "pdflatex", "pdflatex"]);
        runs.clear();
        let control = if bibliography == "biber" {
            fixture.output.join("main.bcf")
        } else {
            aux.clone()
        };
        fs::write(&control, "untrusted request").unwrap();
        fs::write(&data, "bib v4").unwrap();
        assert!(!compile(true, &mut runs).cached);
        assert_eq!(runs, ["pdflatex", bibliography, "pdflatex", "pdflatex"]);
        runs.clear();
        fs::write(&source, "prose edit").unwrap();
        assert!(!compile(true, &mut runs).cached);
        assert_eq!(runs, ["pdflatex"]);
        runs.clear();
        fs::write(&source, "new heading").unwrap();
        assert!(!compile(true, &mut runs).cached);
        assert_eq!(runs, ["pdflatex", "pdflatex"]);
        runs.clear();
        for edit in ["rerun", "new citation"] {
            fs::write(&source, edit).unwrap();
            assert!(!compile(true, &mut runs).cached);
            // The first LaTeX pass has already produced the new request.
            assert_eq!(runs, ["pdflatex", bibliography, "pdflatex", "pdflatex"]);
            runs.clear();
        }
        fs::write(&bbl, "bibliographX").unwrap();
        fs::write(&source, "another edit").unwrap();
        assert!(!compile(true, &mut runs).cached);
        assert_eq!(runs, ["pdflatex", bibliography, "pdflatex", "pdflatex"]);
        runs.clear();
        fs::write(&source, "not read").unwrap();
        assert!(!compile(true, &mut runs).cached);
        assert_eq!(
            runs,
            ["pdflatex", "pdflatex", bibliography, "pdflatex", "pdflatex"]
        );
        runs.clear();
        fs::write(&source, "restore").unwrap();
        compile(true, &mut runs);
        runs.clear();
        fs::write(&source, "late citation").unwrap();
        assert!(!compile(true, &mut runs).cached);
        // A citation only visible after the new TOC is read must still
        // invalidate the retained bibliography on the second pass.
        assert_eq!(
            runs,
            [
                "pdflatex",
                "pdflatex",
                "pdflatex",
                bibliography,
                "pdflatex",
                "pdflatex"
            ]
        );
        runs.clear();
        fs::write(fixture.dir.join("references.bib"), "bib v2 changed").unwrap();
        let third = compile(true, &mut runs);
        assert!(!third.cached, "{bibliography} build ignored a .bib change");
        assert_eq!(runs, [bibliography, "pdflatex"]);
        if bibliography == "bibtex" {
            // The style BibTeX reads lives in the output directory; changing
            // only that copy must invalidate (a project-first resolution
            // would keep reusing the cached build here).
            runs.clear();
            fs::write(
                fixture.output.join("local.bst"),
                "bst v2 with a different length",
            )
            .unwrap();
            let fourth = compile(true, &mut runs);
            assert!(!fourth.cached, "build ignored an output .bst change");
            assert_eq!(runs, ["pdflatex", bibliography, "pdflatex", "pdflatex"]);
        }
        for tool in ["pdflatex", bibliography] {
            runs.clear();
            fs::write(fixture.toolchain.executable(tool), "enginX").unwrap();
            assert!(
                !compile(true, &mut runs).cached,
                "build ignored a changed {tool}"
            );
            assert_eq!(runs, ["pdflatex", bibliography, "pdflatex", "pdflatex"]);
        }

        // Cancelling during the early tool step must not run LaTeX or
        // let a partial bibliography survive into the next request.
        fs::write(&data, "another database edit").unwrap();
        let interrupted = fixture
            .build(&AtomicBool::new(false), |command, cancel| {
                assert_eq!(tool_name(&command), bibliography);
                assert!(!bbl.exists());
                fs::write(&bbl, "partial")?;
                cancel.store(true, Ordering::Relaxed);
                Ok(success("cancel"))
            })
            .unwrap();
        assert!(interrupted.cancelled && interrupted.pdf.is_none());
        runs.clear();
        assert!(!compile(true, &mut runs).cached);
        assert_eq!(runs, ["pdflatex", bibliography, "pdflatex", "pdflatex"]);
    }
}

#[test]
fn toc_tampering_and_same_size_output_replacement_invalidate_reuse() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.toolchain.bin()).unwrap();
    fs::write(fixture.toolchain.executable("pdflatex"), "engine").unwrap();
    let compile = |may_run: bool| {
        fixture
            .build(&AtomicBool::new(false), |_, _| {
                assert!(may_run, "a tampered output was reused from cache");
                fs::write(fixture.output.join("main.pdf"), b"%PDF-fixture")?;
                fs::write(fixture.output.join("main.log"), "Build log")?;
                fs::write(fixture.output.join("main.synctex.gz"), "Sync data")?;
                fs::write(
                    fixture.output.join("main.aux"),
                    "\\relax\n\\gdef \\@abspage@last{1}\n",
                )?;
                fs::write(fixture.output.join("main.toc"), "Contents v1")?;
                fs::write(
                    fixture.output.join("main.fls"),
                    "INPUT main.tex\nOUTPUT .refract-build/main.aux\n\
                     OUTPUT .refract-build/main.toc\n",
                )?;
                Ok(success("rendered"))
            })
            .unwrap()
    };
    assert!(!compile(true).cached);
    assert!(compile(false).cached);
    fs::write(fixture.output.join("main.toc"), "Tampered contents").unwrap();
    assert!(!compile(true).cached);
    assert!(compile(false).cached);
    // Metadata alone cannot invalidate an otherwise identical snapshot.
    // A change to even one byte of either output still must invalidate it.
    for name in ["main.pdf", "main.synctex.gz"] {
        let output = fixture.output.join(name);
        let mut replaced = fs::read(&output).unwrap();
        File::options()
            .write(true)
            .open(&output)
            .unwrap()
            .set_modified(std::time::SystemTime::UNIX_EPOCH)
            .unwrap();
        assert!(compile(false).cached);
        replaced[6] = b'X';
        fs::write(&output, &replaced).unwrap();
        assert!(!compile(true).cached);
        fs::remove_file(&output).unwrap();
        assert!(!compile(true).cached);
    }
}

#[test]
fn large_preview_hashes_cover_full_windows_and_the_last_partial_block() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().canonicalize().unwrap().join("main.pdf");
    let cancel = AtomicBool::new(false);
    let mut bytes = vec![0; 16 * 1024 * 1024 + 17];
    bytes[..5].copy_from_slice(b"%PDF-");
    for (index, chunk) in bytes[5..].chunks_mut(1024).enumerate() {
        chunk[..4].copy_from_slice(&(index as u32).to_le_bytes());
    }
    fs::write(&path, &bytes).unwrap();
    let expected = *blake3::hash(&bytes).as_bytes();
    let (memory, hash) = snapshot_with_digest(&path, &cancel).unwrap();
    assert_eq!(hash, expected);
    let (disk, hash) = snapshot_pdf(build_file(&path).unwrap(), 0, &cancel).unwrap();
    assert_eq!(hash, expected);
    assert!(memory.same_content(&disk));
    let mut input = build_file(&path).unwrap();
    let mut copied = Vec::new();
    let hash =
        copy_and_hash_output(&mut input, bytes.len() as u64, &[], &mut copied, &cancel).unwrap();
    assert_eq!(hash, expected);
    assert!(copied == bytes);
}

#[test]
fn streaming_output_rejects_length_changes_and_cancellation_during_copy() {
    struct Interrupt<'a>(&'a AtomicBool);
    impl Write for Interrupt<'_> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.store(true, Ordering::Relaxed);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("main.pdf");
    let bytes = b"%PDF-1.4\nTest\n";
    fs::write(&path, bytes).unwrap();
    let cancel = AtomicBool::new(false);
    let copy = |size, sink: &mut dyn Write| {
        copy_and_hash_output(&mut build_file(&path).unwrap(), size, &[], sink, &cancel)
    };
    let size = bytes.len() as u64;
    assert_eq!(
        copy(size - 1, &mut io::sink()).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(
        copy(size + 1, &mut io::sink()).unwrap_err().kind(),
        io::ErrorKind::UnexpectedEof
    );
    assert_eq!(
        copy(size, &mut Interrupt(&cancel)).unwrap_err().kind(),
        io::ErrorKind::Interrupted
    );
}

#[test]
fn oversized_pdf_snapshots_are_refused() {
    let fixture = Fixture::new();
    fs::create_dir_all(&fixture.output).unwrap();
    let path = fixture.output.join("main.pdf");
    let file = File::create(&path).unwrap();
    file.set_len(MAX_SNAPSHOT_PDF_BYTES + 1).unwrap();
    let error = snapshot_pdf(file, IN_MEMORY_PDF_LIMIT, &AtomicBool::new(false))
        .err()
        .unwrap();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("too large"), "{error}");
}

#[test]
fn retained_snapshots_compare_by_content_across_variants() {
    let bytes = b"%PDF-1.4\nsame content";
    let memory = RetainedPdf::Bytes(Arc::new(bytes.to_vec()));
    let disk = disk_pdf_fixture(bytes).unwrap();
    assert!(memory.same_content(&disk));
    assert!(disk.same_content(&memory));
    let other = disk_pdf_fixture(b"%PDF-1.4\ndifferent!!").unwrap();
    assert!(!memory.same_content(&other));
}

#[cfg(unix)]
#[test]
fn finished_build_unlocks_even_when_a_duplicate_handle_survives() {
    let dir = tempfile::tempdir().unwrap();
    let lock = lock_build_directory(dir.path()).unwrap();
    let _inherited = lock.0.try_clone().unwrap();
    assert!(lock_build_directory(dir.path()).is_err());
    drop(lock);
    let _next = lock_build_directory(dir.path()).unwrap();
}

#[test]
fn live_pdf_readers_take_the_build_lock() {
    let fixture = Fixture::new();
    fs::create_dir(&fixture.output).unwrap();
    let pdf = fixture.output.join("main.pdf");
    fs::write(&pdf, b"%PDF-1.4\nbody").unwrap();
    let destination = fixture._profile.path().join("downloaded.pdf");
    let lock = lock_build_directory(&fixture.output).unwrap();
    assert_eq!(
        save_compiled_pdf(&pdf, &destination).err().unwrap().kind(),
        io::ErrorKind::WouldBlock
    );
    assert_eq!(
        compiled_pdf_for_thumbnail(&fixture.projects, &fixture.project)
            .err()
            .unwrap()
            .kind(),
        io::ErrorKind::WouldBlock
    );
    drop(lock);
    save_compiled_pdf(&pdf, &destination).unwrap();
    assert!(fs::read(&destination).unwrap().starts_with(b"%PDF-"));
    assert_eq!(
        compiled_pdf_for_thumbnail(&fixture.projects, &fixture.project)
            .unwrap()
            .as_deref(),
        Some(b"%PDF-1.4\nbody".as_slice())
    );
}

#[test]
fn draft_mode_falls_back_for_tex_special_root_names() {
    let project = Fixture::new();
    let metadata = project.dir.join(".refract.json");
    let mut properties: Value = serde_json::from_slice(&fs::read(&metadata).unwrap()).unwrap();
    properties["rootFile"] = r"sections\report%2026.tex".into();
    properties["draftMode"] = true.into();
    fs::write(&metadata, properties.to_string()).unwrap();
    fs::create_dir(project.dir.join("sections")).unwrap();
    fs::write(project.dir.join("sections/report%2026.tex"), "Report").unwrap();
    let result = project
        .build(&AtomicBool::new(false), |command, _| {
            assert_eq!(
                command.get_args().last().unwrap(),
                "./sections/report%2026.tex"
            );
            fs::write(project.output.join("main.pdf"), b"%PDF-fixture")?;
            Ok(success("rendered"))
        })
        .unwrap();
    assert!(result.pdf.is_some());
    assert!(
        result.log.contains("Draft mode is unavailable"),
        "{}",
        result.log
    );
    assert!(!project.output.join("refract-internal/draft.tex").exists());
}

#[test]
fn loads_engine_root_and_draft_mode_from_current_metadata() {
    let project = Fixture::new();
    let metadata = project.dir.join(".refract.json");
    let mut properties: Value = serde_json::from_slice(&fs::read(&metadata).unwrap()).unwrap();
    properties["engine"] = "xelatex".into();
    properties["rootFile"] = r"sections\report2026.tex".into();
    properties["draftMode"] = true.into();
    fs::write(&metadata, properties.to_string()).unwrap();
    fs::create_dir(project.dir.join("sections")).unwrap();
    fs::write(project.dir.join("sections/report2026.tex"), "Report").unwrap();
    let build = project
        .build(&AtomicBool::new(false), |command, _| {
            assert_eq!(tool_name(&command), "xelatex");
            assert_eq!(
                command.get_args().last().unwrap(),
                "./.refract-build/refract-internal/draft.tex"
            );
            assert!(command.get_args().any(|arg| arg == "-no-shell-escape"));
            assert!(command.get_args().any(|arg| arg == "-synctex=1"));
            let wrapper =
                fs::read_to_string(project.output.join("refract-internal/draft.tex")).unwrap();
            assert!(wrapper.contains(r"\readline\refractrootstream"));
            let root =
                fs::read_to_string(project.output.join("refract-internal/draft-root.txt")).unwrap();
            assert!(root.ends_with("/sections/report2026.tex\n"));
            fs::write(project.output.join("main.pdf"), b"%PDF-fixture").unwrap();
            Ok(success("rendered"))
        })
        .unwrap();
    assert_eq!(
        build.pdf.as_deref(),
        Some(project.output.join("main.pdf").as_path())
    );
    properties["engine"] = "unsupported".into();
    fs::write(&metadata, properties.to_string()).unwrap();
    assert!(build_settings(&project.projects, &project.project).is_err());
}

#[test]
fn skips_the_second_pass_only_when_the_recorder_and_aux_are_complete() {
    let headings = concat!(
        "\\@writefile{toc}{\\contentsline {section}{\\numberline {1}Results}{1}{}\\protected@file@percent }\r\n",
        "\\@writefile{lof}{\\contentsline {figure}{\\numberline {1}Image with \\{braces\\}}{1}{}\\protected@file@percent }\r\n",
        "\\@writefile{lot}{\\contentsline {table}{\\numberline {1}Measurements}{1}{}\\protected@file@percent }\r\n",
    );
    let source_code = r"\@writefile{lol}{\contentsline {lstlisting}{\numberline {1}Example}{1}{}}";
    let algorithms = r"\@writefile{loa}{\contentsline {algorithm}{\numberline {1}Estimate}{1}{}}";
    let hyperref = concat!(
        "\\providecommand\\hyper@newdestlabel[2]{}\r\n",
        "\\providecommand\\HyField@AuxAddToFields[1]{}\r\n",
        "\\providecommand\\HyField@AuxAddToCoFields[2]{}",
    );
    let changed = hyperref.replace("[1]{}", "[1]{changed}");
    let figure_gap = r"\@writefile{lof}{\addvspace {10\p@ }}";
    let table_gap = r"\@writefile{lot}{\addvspace {10\p@ }}";
    for (records, extra, warning, passes) in [
        ("", "", "", 1),
        (hyperref, "", "", 1),
        (&changed, "", "", 2),
        (r"\providecommand\hyper@newdestlabel[2]{}", "", "", 2),
        (hyperref, "OUTPUT .refract-build/main.out\n", "", 2),
        (hyperref, "OUTPUT .refract-build/main.toc\n", "", 2),
        (hyperref, "", "Rerun to get outlines right.", 2),
        (headings, "", "", 1),
        (figure_gap, "", "", 1),
        (table_gap, "", "", 1),
        (figure_gap, "OUTPUT .refract-build/main.lof\n", "", 2),
        (table_gap, "OUTPUT .refract-build/main.lot\n", "", 2),
        (r"\@writefile{lof}{\addvspace {10\p@ }}\extra", "", "", 2),
        (r"\@writefile{lot}{\addvspace {\custom }}", "", "", 2),
        (r"\@writefile{toc}{\addvspace {10\p@ }}", "", "", 2),
        (source_code, "", "", 1),
        (algorithms, "", "", 1),
        (source_code, "OUTPUT .refract-build/main.lol\n", "", 2),
        (algorithms, "OUTPUT .refract-build/main.loa\n", "", 2),
        (
            r"\@writefile{lol}{\contentsline {lstlisting}{Title}{1}{}}\extra",
            "",
            "",
            2,
        ),
        (headings, "OUTPUT .refract-build/main.toc\n", "", 2),
        (headings, "OUTPUT .refract-build/main.lof\n", "", 2),
        (headings, "OUTPUT .refract-build/main.lot\n", "", 2),
        (
            headings,
            "",
            "LaTeX Warning: Rerun to get cross-references right.",
            2,
        ),
        (r"\newlabel{figure}{{1}{2}}", "", "", 2),
        (r"\@input{sections/chapter.aux}", "", "", 2),
        (
            r"\@writefile{custom}{\contentsline {x}{Title}{1}{}}",
            "",
            "",
            2,
        ),
        (
            r"\@writefile{toc}{\contentsline {section}{Title}{1}{}}\custom{extra}",
            "",
            "",
            2,
        ),
        ("", "OUTPUT extra.toc\n", "", 2),
        ("", "INPUT main.aux\n", "", 2),
    ] {
        let project = Fixture::new();
        let mut actual = 0;
        let result = project
            .build(&AtomicBool::new(false), |command, _| {
                assert_eq!(tool_name(&command), "pdflatex");
                assert_eq!(command.get_args().last().unwrap(), "./main.tex");
                assert_eq!(command.get_current_dir(), Some(tool_path(&project.dir)));
                actual += 1;
                fs::write(
                    project.output.join("main.aux"),
                    format!("\\relax\r\n{records}\r\n\\gdef \\@abspage@last{{1}}\r\n")
                        .replace("\r\n\r\n", "\r\n"),
                )
                .unwrap();
                fs::write(
                    project.output.join("main.fls"),
                    format!(
                        "OUTPUT .refract-build/main.aux\nOUTPUT .refract-build/main.pdf\n{extra}"
                    ),
                )
                .unwrap();
                fs::write(project.output.join("main.pdf"), b"%PDF-fixture").unwrap();
                Ok(success(&format!("No file main.aux.\n{warning}\n")))
            })
            .unwrap();
        assert!(result.pdf.is_some());
        assert_eq!(actual, passes);
    }
}

#[test]
fn defers_graphics_only_until_the_final_pass_and_preserves_the_engine() {
    for (engine, flag) in [
        (LatexEngine::PdfLatex, "-draftmode"),
        (LatexEngine::LuaLatex, "-draftmode"),
        (LatexEngine::XeLatex, "-no-pdf"),
    ] {
        let f = Fixture::illustrated();
        let mut settings = build_settings(&f.projects, &f.project).unwrap();
        settings.engine = engine;
        let mut passes = Vec::new();
        let result = build(
            &f.dir,
            &settings,
            &f.toolchain,
            &AtomicBool::new(false),
            false,
            |command, _| {
                assert_eq!(tool_name(&command), engine.name());
                let deferred = command.get_args().any(|arg| arg == flag);
                let skip_sync = deferred && engine == LatexEngine::PdfLatex;
                assert_eq!(command.get_args().any(|arg| arg == "-synctex=0"), skip_sync);
                assert_eq!(command.get_args().any(|arg| arg == "-synctex=1"), !skip_sync);
                passes.push(deferred);
                for file in ["main.pdf", "main.xdv", "main.synctex.gz", "main.fls"] {
                    assert!(!f.output.join(file).exists());
                }
                let previous = if f.output.join("main.aux").exists() {
                    "INPUT .refract-build/main.aux\nINPUT .refract-build/main.out\n"
                } else {
                    ""
                };
                fs::write(f.output.join("main.aux"), "labels")?;
                fs::write(f.output.join("main.out"), "bookmarks")?;
                fs::write(f.output.join("main.toc"), vec![b'a'; 4096])?;
                fs::write(f.output.join("main.fls"),
                    format!("INPUT main.tex\nINPUT chapter.tex\n{previous}OUTPUT .refract-build/main.aux\nOUTPUT .refract-build/main.toc\nOUTPUT .refract-build/main.out\n"))?;
                if deferred {
                    fs::write(f.output.join("main.xdv"), b"temporary")?;
                    fs::write(f.output.join("main.synctex.gz"), b"temporary")?;
                    return Ok(success(r"pdfTeX warning: \pdfdraftmode enabled, not changing output pdf"));
                }
                fs::write(f.output.join("main.pdf"), b"%PDF-final")?;
                fs::write(f.output.join("main.synctex.gz"), b"final")?;
                Ok(success("final"))
            },
            |_, _, _| None,
        ).unwrap();
        assert_eq!(passes, [true, true, false]);
        assert!(!result.arguments.iter().any(|arg| arg == flag));
        assert!(result.arguments.iter().any(|arg| arg == "-synctex=1"));
        assert!(!result.log.contains("draftmode"));
        assert_eq!(fs::read(result.pdf.unwrap()).unwrap(), b"%PDF-final");
        assert_eq!(
            fs::read(f.output.join("main.synctex.gz")).unwrap(),
            b"final"
        );
    }
}

#[test]
fn discards_unusable_reference_passes_and_does_not_retry_cancellation() {
    for scenario in [
        "unsupported flag",
        "draft branch",
        "sync branch",
        "missing recorder",
        "cancel",
        "cancel after exit",
    ] {
        let f = Fixture::illustrated();
        if scenario.ends_with("branch") {
            let condition = if scenario == "sync branch" {
                r"\ifnum\synctex=0 Different\fi"
            } else {
                r"\ifnum\pdfdraftmode=1 Different\fi"
            };
            // The project scan only saw main.tex and chapter.tex.
            fs::write(f.dir.join("extra.sty"), condition).unwrap();
        }
        let mut passes = Vec::new();
        let result = f
            .build(&AtomicBool::new(false), |command, cancel| {
                let deferred = command.get_args().any(|arg| arg == "-draftmode");
                passes.push(deferred);
                let aux = f.output.join("main.aux");
                if deferred {
                    fs::write(aux, "stale")?;
                    fs::write(f.output.join("main.xdv"), b"partial")?;
                    fs::write(f.output.join("main.pdf"), b"%PDF-partial")?;
                    if scenario != "missing recorder" {
                        let mut record = String::from("INPUT main.tex\nINPUT chapter.tex\n");
                        if scenario.ends_with("branch") {
                            record.push_str("INPUT extra.sty\n");
                        }
                        record.push_str("OUTPUT .refract-build/main.aux\n");
                        fs::write(f.output.join("main.fls"), record)?;
                    }
                    if scenario.starts_with("cancel") {
                        cancel.store(true, Ordering::Relaxed);
                        return Ok(ProcessOutput {
                            code: (scenario == "cancel after exit").then_some(0),
                            log: "cancelled".into(),
                        });
                    }
                    return Ok(ProcessOutput {
                        code: Some(i32::from(scenario == "unsupported flag")),
                        log: "speculative".into(),
                    });
                }
                assert!(!aux.exists());
                assert!(!f.output.join("main.xdv").exists());
                assert!(!f.output.join("main.pdf").exists());
                fs::write(aux, "\\relax\n\\gdef \\@abspage@last{1}\n")?;
                fs::write(
                    f.output.join("main.fls"),
                    "INPUT main.tex\nOUTPUT .refract-build/main.aux\n",
                )?;
                fs::write(f.output.join("main.pdf"), b"%PDF-recovered")?;
                Ok(success("recovered"))
            })
            .unwrap();
        if scenario.starts_with("cancel") {
            assert_eq!(passes, [true]);
            assert!(result.cancelled && result.pdf.is_none());
            assert_eq!(result.exit_code, None);
            assert!(!f.output.join("main.pdf").exists());
            assert!(!f.output.join("main.xdv").exists());
        } else {
            assert_eq!(passes, [true, false], "{scenario}");
            assert!(!result.log.contains("speculative"));
            assert_eq!(fs::read(result.pdf.unwrap()).unwrap(), b"%PDF-recovered");
        }
    }
}

#[test]
fn nested_layout_hints_distinguish_prose_from_changed_citations_and_headings() {
    let f = Fixture::illustrated();
    fs::write(f.dir.join("main.tex"), r"\input{chapter}").unwrap();
    let settings = build_settings(&f.projects, &f.project).unwrap();
    let cancel = AtomicBool::new(false);
    let hint = |source: &str| {
        fs::write(f.dir.join("chapter.tex"), source).unwrap();
        build_cache::build_key(&f.dir, &settings, &f.toolchain, &cancel)
            .unwrap()
            .layout_hint(&f.dir, &cancel)
            .unwrap()
    };
    let first = hint(r"\section{Methods}\label{intro}Text. \parencite{one}.");
    assert!(first.multiple_passes);
    assert_eq!(
        first.outline,
        hint(r"\section{Methods}\label{intro}Other text. \parencite{one}.").outline
    );
    for edit in [
        r"\section{Results}\label{intro}Text. \parencite{one}.",
        r"\section{Methods}\label{intro}Text. \parencite{two}.",
        r"\section{Methods}\label{intro}Text.",
        r"\section{Methods}\label{intro}\newpage Text. \parencite{one}.",
    ] {
        assert_ne!(first.outline, hint(edit).outline);
    }
    for citation in [
        r"\cite[p.~4]{one}",
        r"\parencite[see][p.~4]{one}",
        r"\Textcite* [cf.] [p.~4] {one}",
    ] {
        let before = hint(citation);
        assert_eq!(before.outline, hint(&citation.replace('4', "5")).outline);
        assert_ne!(
            before.outline,
            hint(&citation.replace("one", "two")).outline
        );
    }
    fs::write(f.dir.join("main.tex"), "A standalone letter.").unwrap();
    let letter = hint(r"\tableofcontents\section{Afterword}");
    assert!(!letter.multiple_passes);
    assert_eq!(letter.outline, hint(r"\chapter{Elsewhere}").outline);
}

#[test]
fn layout_planning_accounts_for_root_and_chapters_together() {
    let f = Fixture::new();
    let cancel = AtomicBool::new(false);
    let settings = build_settings(&f.projects, &f.project).unwrap();
    let hint = || {
        let key = build_cache::build_key(&f.dir, &settings, &f.toolchain, &cancel).unwrap();
        key.layout_hint(&f.dir, &cancel)
    };
    let root = f.dir.join("main.tex");
    let chapter = f.dir.join("chapter.tex");
    let input = r"\tableofcontents\input{chapter}";
    fs::write(root, input).unwrap();
    let room = PROJECT_SCAN_LIMIT - input.len() as u64;
    File::create(&chapter).unwrap().set_len(room).unwrap();
    assert!(hint().is_some_and(|h| h.long_text && h.multiple_passes));
    File::create(chapter).unwrap().set_len(room + 1).unwrap();
    assert!(hint().is_none());
}

#[test]
fn layout_hints_follow_the_engine_document_size_and_output_requirements() {
    let f = Fixture::new();
    let cancel = AtomicBool::new(false);
    let mut settings = build_settings(&f.projects, &f.project).unwrap();
    let hint = |root: &str, settings: &BuildSettings| {
        fs::write(f.dir.join("main.tex"), root).unwrap();
        let key = build_cache::build_key(&f.dir, settings, &f.toolchain, &cancel).unwrap();
        key.layout_hint(&f.dir, &cancel)
            .is_some_and(|hint| hint.multiple_passes)
    };
    let text = "Long paragraph. ".repeat(20_000);
    fs::write(f.dir.join("chapter.tex"), &text).unwrap();
    assert!(!hint(r"\tableofcontents Short article.", &settings));
    assert!(!hint(r"\input{chapter}", &settings));
    assert!(hint(
        &format!(r"\usepackage{{xcolor, hyperref, amsmath}}{text}"),
        &settings
    ));
    assert!(!hint(
        &format!(r"\usepackage[bookmarks=false]{{hyperref}}{text}"),
        &settings
    ));
    assert!(!hint(
        &format!(r"\usepackage{{myhyperref}}{text}"),
        &settings
    ));
    assert!(hint(
        &format!(r"\usepackage[hidelinks]{{hyperref}}{text}"),
        &settings
    ));
    assert!(!hint(
        &format!(r"\usepackage[colorlinks, bookmarks = false]{{hyperref}}{text}"),
        &settings
    ));
    for packages in [
        r"\usepackage[english]{babel}",
        r"\RequirePackage{xcolor, lastpage}",
        r"\usepackage[bookmarks=false]{hyperref,babel}",
        "\\usepackage[english,\n french]{babel}",
        "\\usepackage{graphicx,\n hyperref}",
    ] {
        assert!(hint(&format!("{packages}{text}"), &settings));
    }
    assert!(!hint(&format!(r"\usepackage{{mybabel}}{text}"), &settings));
    let book = r"\tableofcontents\input{chapter}";
    assert!(hint(book, &settings));
    assert!(hint(&format!("\\label{{x}}{text}"), &settings));
    for command in [
        r"\synctex",
        r"\pdfdraftmode",
        r"\pdfsavepos",
        r"\PreviousTotalPages",
    ] {
        assert!(!hint(&format!("{command}{book}"), &settings));
        fs::write(f.dir.join("chapter.tex"), format!("{command}{text}")).unwrap();
        assert!(!hint(book, &settings));
        fs::write(f.dir.join("chapter.tex"), &text).unwrap();
    }
    settings.draft_mode = true;
    assert!(!hint(book, &settings));
    settings.draft_mode = false;
    settings.engine = LatexEngine::LuaLatex;
    assert!(!hint(book, &settings));
    settings.engine = LatexEngine::XeLatex;
    assert!(hint(book, &settings));
    assert!(hint(
        r"See \ref{part}. \section{First}\label{part}",
        &settings
    ));
    assert!(!hint("A short note.", &settings));
}

#[test]
fn long_pdftex_builds_keep_the_exact_map_and_retry_unverifiable_output() {
    let map = "SyncTeX Version:1\nInput:1:./main.tex\n".repeat(4000);
    for scenario in [
        "normal",
        "single pass",
        "single pass missing map",
        "single pass reads setting",
        "package reads setting",
        "last pass skips aux",
        "missing map",
        "cancel",
    ] {
        let f = Fixture::new();
        fs::create_dir_all(f.toolchain.bin()).unwrap();
        fs::write(f.toolchain.executable("pdflatex"), "engine").unwrap();
        let label = if scenario.starts_with("single pass") {
            ""
        } else {
            r"\label{start}"
        };
        fs::write(
            f.dir.join("main.tex"),
            format!("{label}\n{}", "Some text. ".repeat(25_000)),
        )
        .unwrap();
        fs::write(f.dir.join("extra.sty"), r"\ifnum\synctex<0 Different\fi").unwrap();
        let mut passes = Vec::new();
        let result = f
            .build(&AtomicBool::new(false), |command, cancel| {
                let sync = command
                    .get_args()
                    .find_map(|arg| arg.to_str()?.strip_prefix("-synctex=")?.parse::<i8>().ok())
                    .unwrap();
                passes.push(sync);
                assert_eq!(command.get_args().any(|arg| arg == "-draftmode"), sync == 0);
                assert!(!f.output.join("main.synctex").exists());
                assert!(!f.output.join("main.synctex.gz").exists());
                let mut recorder = String::from("INPUT main.tex\n");
                if sync == -1 && scenario.ends_with("reads setting") {
                    recorder.push_str("INPUT extra.sty\n");
                }
                if f.output.join("main.aux").is_file()
                    && !(scenario == "last pass skips aux" && passes.len() == 3)
                {
                    recorder.push_str("INPUT .refract-build/main.aux\n");
                }
                recorder.push_str("OUTPUT .refract-build/main.aux\n");
                fs::write(f.output.join("main.fls"), recorder)?;
                fs::write(f.output.join("main.log"), "log")?;
                fs::write(
                    f.output.join("main.aux"),
                    "\\relax\n\\gdef \\@abspage@last{1}\n",
                )?;
                if sync == -1 {
                    if !scenario.ends_with("missing map") {
                        fs::write(f.output.join("main.synctex"), &map)?;
                    }
                    fs::write(f.output.join("main.pdf"), b"%PDF-plain")?;
                    if scenario == "cancel" {
                        cancel.store(true, Ordering::Relaxed);
                    }
                } else if sync == 1 {
                    fs::write(f.output.join("main.synctex.gz"), b"normal gzip")?;
                    fs::write(f.output.join("main.pdf"), b"%PDF-recovered")?;
                }
                if scenario == "last pass skips aux" && passes.len() == 2 {
                    fs::write(f.output.join("main.aux"), "changed labels")?;
                    return Ok(success(
                        "LaTeX Warning: Rerun to get cross-references right.",
                    ));
                }
                Ok(success("pass"))
            })
            .unwrap();
        assert!(!f.output.join("main.synctex").exists());
        let compressed = f.output.join("main.synctex.gz");
        match scenario {
            "normal" | "single pass" => {
                if scenario == "single pass" {
                    assert_eq!(passes, [-1]);
                    assert!(build_cache::take(&f.dir).is_none());
                } else {
                    assert_eq!(passes, [0, -1]);
                    assert!(build_cache::take(&f.dir).is_some());
                }
                assert_eq!(fs::read(result.pdf.unwrap()).unwrap(), b"%PDF-plain");
                let mut decoder = flate2::read::GzDecoder::new(File::open(compressed).unwrap());
                let mut recovered = String::new();
                decoder.read_to_string(&mut recovered).unwrap();
                assert_eq!(recovered, map);
            }
            "last pass skips aux" => {
                assert_eq!(passes, [0, -1, -1]);
                assert!(result.pdf.is_some());
                assert!(build_cache::take(&f.dir).is_none());
            }
            "cancel" => {
                assert_eq!(passes, [0, -1]);
                assert!(result.cancelled && result.pdf.is_none() && !compressed.exists());
            }
            _ => {
                if scenario.starts_with("single pass") {
                    assert_eq!(passes, [-1, 1], "{scenario}");
                } else {
                    assert_eq!(passes, [0, -1, 1], "{scenario}");
                }
                assert_eq!(fs::read(result.pdf.unwrap()).unwrap(), b"%PDF-recovered");
                assert_eq!(fs::read(compressed).unwrap(), b"normal gzip");
            }
        }
    }
}

#[test]
fn sync_compression_is_bounded_and_preserves_existing_files() {
    let f = Fixture::new();
    fs::create_dir(&f.output).unwrap();
    let raw = f.output.join("main.synctex");
    let compressed = f.output.join("main.synctex.gz");
    let compress = || synctex::compress_output(&f.output, &AtomicBool::new(false));
    File::create(&raw)
        .unwrap()
        .set_len(synctex::MAX_PLAIN_SYNC_BYTES + 1)
        .unwrap();
    assert!(compress().is_err());
    assert!(!compressed.exists());

    // A map too large to index still streams through the compressor.
    let size = synctex::MAX_SYNC_BYTES + 1;
    File::create(&raw).unwrap().set_len(size).unwrap();
    compress().unwrap();
    assert!(!raw.exists());
    let mut decoder = flate2::read::GzDecoder::new(File::open(&compressed).unwrap());
    assert_eq!(io::copy(&mut decoder, &mut io::sink()).unwrap(), size);
    drop(decoder);
    fs::remove_file(&compressed).unwrap();

    fs::write(&raw, b"original").unwrap();
    let other = f.dir.join("other");
    fs::hard_link(&raw, &other).unwrap();
    assert!(compress().is_err());
    assert!(!compressed.exists());
    fs::remove_file(&other).unwrap();
    fs::write(&compressed, b"existing").unwrap();
    assert!(compress().is_err());
    assert_eq!(fs::read(raw).unwrap(), b"original");
    assert_eq!(fs::read(compressed).unwrap(), b"existing");
}

#[test]
fn leaves_single_pass_and_user_draft_documents_alone() {
    for draft_mode in [true, false] {
        let f = Fixture::illustrated();
        if !draft_mode {
            fs::write(f.dir.join("main.tex"), r"\includegraphics{figure.PNG}").unwrap();
        }
        let mut settings = build_settings(&f.projects, &f.project).unwrap();
        settings.draft_mode = draft_mode;
        let mut passes = 0;
        let result = build(
            &f.dir,
            &settings,
            &f.toolchain,
            &AtomicBool::new(false),
            false,
            |command, _| {
                passes += 1;
                assert!(!command.get_args().any(|arg| arg == "-draftmode"));
                assert_eq!(
                    command.get_args().last().unwrap()
                        == "./.refract-build/refract-internal/draft.tex",
                    draft_mode
                );
                fs::write(
                    f.output.join("main.fls"),
                    "INPUT main.tex\nOUTPUT .refract-build/main.aux\n",
                )?;
                fs::write(
                    f.output.join("main.aux"),
                    "\\relax\n\\gdef \\@abspage@last{1}\n",
                )?;
                fs::write(f.output.join("main.pdf"), b"%PDF-final")?;
                Ok(success("final"))
            },
            |_, _, _| None,
        )
        .unwrap();
        assert!(result.pdf.is_some());
        assert_eq!(passes, 1);
    }
}

#[test]
fn runs_bibliography_tools_and_the_additional_latex_passes() {
    for bibliography in ["bibtex", "biber"] {
        let project = Fixture::new();
        let mut runs = Vec::new();
        let result = project
            .build(&AtomicBool::new(false), |command, _| {
                let tool = tool_name(&command);
                if runs.is_empty() {
                    if bibliography == "bibtex" {
                        fs::write(project.output.join("main.aux"), br"\bibdata{references}")
                            .unwrap();
                    } else {
                        fs::write(project.output.join("main.bcf"), b"biber fixture").unwrap();
                    }
                }
                if tool == bibliography {
                    assert_eq!(command.get_args().last().unwrap(), "main");
                    if tool == "bibtex" {
                        assert_eq!(command.get_current_dir(), Some(tool_path(&project.output)));
                    } else {
                        assert!(command.get_args().any(|arg| arg == "--input-directory"));
                        assert!(
                            command
                                .get_args()
                                .any(|arg| arg == tool_path(&project.output).as_os_str())
                        );
                    }
                }
                runs.push(tool);
                fs::write(project.output.join("main.pdf"), b"%PDF-fixture").unwrap();
                Ok(success("rendered"))
            })
            .unwrap();
        assert_eq!(runs, ["pdflatex", bibliography, "pdflatex", "pdflatex"]);
        assert!(result.pdf.is_some());
    }
}

#[test]
fn only_publishes_pdf_and_synctex_from_the_final_latex_pass() {
    for final_pdf in [false, true] {
        let project = Fixture::new();
        let pdf = project.output.join("main.pdf");
        let sync = project.output.join("main.synctex.gz");
        let mut passes = 0;
        let result = project
            .build(&AtomicBool::new(false), |_, _| {
                passes += 1;
                if passes == 1 {
                    fs::write(&pdf, b"%PDF-first-pass")?;
                    fs::write(&sync, b"first pass sync data")?;
                } else if final_pdf {
                    fs::write(&pdf, b"%PDF-final-pass")?;
                }
                Ok(success("pass finished"))
            })
            .unwrap();
        assert_eq!(passes, 2);
        assert_eq!(result.pdf.is_some(), final_pdf);
        assert!(!sync.exists());
        if final_pdf {
            assert_eq!(fs::read(pdf).unwrap(), b"%PDF-final-pass");
        } else {
            assert!(!pdf.exists());
        }
    }
}

#[test]
fn removes_pdf_and_synctex_output_from_failed_or_cancelled_builds() {
    for cancelled in [false, true] {
        let project = Fixture::new();
        fs::create_dir(&project.output).unwrap();
        fs::write(project.output.join("main.pdf"), b"%PDF-old").unwrap();
        fs::write(project.output.join("main.synctex.gz"), b"old").unwrap();
        let result = project
            .build(&AtomicBool::new(false), |_, cancel| {
                assert!(!project.output.join("main.pdf").exists());
                assert!(!project.output.join("main.synctex.gz").exists());
                fs::write(project.output.join("main.pdf"), b"%PDF-incomplete").unwrap();
                fs::write(project.output.join("main.synctex.gz"), b"partial").unwrap();
                cancel.store(cancelled, Ordering::Relaxed);
                Ok(ProcessOutput {
                    code: if cancelled { None } else { Some(1) },
                    log: "Compilation stopped".into(),
                })
            })
            .unwrap();
        assert!(result.pdf.is_none());
        assert_eq!(result.cancelled, cancelled);
        assert!(result.log.contains("Compilation stopped"));
        assert!(!project.output.join("main.pdf").exists());
        assert!(!project.output.join("main.synctex.gz").exists());
    }
}

#[cfg(windows)]
#[test]
fn a_cleanup_failure_does_not_mask_the_step_error() {
    use std::os::windows::fs::OpenOptionsExt;
    let project = Fixture::new();
    let pdf = project.output.join("main.pdf");
    let mut locked = None;
    let result = project.build(&AtomicBool::new(false), |_, _| {
        fs::write(&pdf, b"%PDF-partial")?;
        locked = Some(
            File::options()
                .read(true)
                .write(true)
                .share_mode(0)
                .open(&pdf)?,
        );
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "TeX step timed out",
        ))
    });
    let error = result.err().unwrap();
    drop(locked);
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert_eq!(error.to_string(), "TeX step timed out");
}

#[cfg(windows)]
#[test]
fn restore_recovers_bibliography_after_a_briefly_locked_aux() {
    use std::os::windows::fs::OpenOptionsExt;

    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().canonicalize().unwrap();
    let aux = output.join("main.aux");
    let bbl = output.join("main.bbl");
    fs::write(&aux, b"interrupted").unwrap();
    let restore = || {
        let mut backup = ReferenceBackup::default();
        backup.keep("main.aux", b"complete".to_vec());
        backup.keep("main.bbl", b"citations".to_vec());
        backup.restore(&output)
    };
    let reader = File::options().read(true).share_mode(1).open(&aux).unwrap();
    let error = restore().unwrap_err();
    assert!(matches!(error.raw_os_error(), Some(5 | 32 | 33)));
    assert_eq!(fs::read(&aux).unwrap(), b"interrupted");
    std::thread::scope(|scope| {
        scope.spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(12));
            drop(reader);
        });
        restore().unwrap();
    });
    assert_eq!(fs::read(aux).unwrap(), b"complete");
    assert_eq!(fs::read(bbl).unwrap(), b"citations");
}

#[cfg(windows)]
#[test]
fn output_cleanup_tolerates_brief_windows_readers_and_reports_persistent_locks() {
    use std::os::windows::fs::OpenOptionsExt;

    let dir = tempfile::tempdir().unwrap();
    let pdf = dir.path().join("main.pdf");
    fs::write(&pdf, b"%PDF-locked").unwrap();
    let lock = File::options().read(true).share_mode(1).open(&pdf).unwrap();
    let error = remove_outputs(dir.path(), ["main.pdf"]).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(32));
    assert!(pdf.exists());
    std::thread::scope(|scope| {
        scope.spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(8));
            drop(lock);
        });
        remove_outputs(dir.path(), ["main.pdf"]).unwrap();
    });
    assert!(!pdf.exists());
}

#[test]
fn rejects_hard_linked_build_outputs_and_serializes_compilation() {
    let project = Fixture::new();
    fs::create_dir(&project.output).unwrap();
    let original = project.dir.join("main.tex");
    // Exercise the parallel verifier, including a link in a nested folder.
    let chapters = project.output.join("chapters");
    fs::create_dir(&chapters).unwrap();
    for index in 0..40 {
        fs::write(chapters.join(format!("{index}.aux")), "chapter").unwrap();
    }
    let linked = chapters.join("alias.aux");
    fs::hard_link(&original, &linked).unwrap();
    assert_eq!(
        validate_build_directory(&project.output)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
    fs::remove_file(linked).unwrap();
    validate_build_directory(&project.output).unwrap();

    let pdf = project.output.join("main.pdf");
    fs::hard_link(&original, &pdf).unwrap();
    let before = fs::read(&original).unwrap();
    let cancel = AtomicBool::new(false);
    let result = project.build(&cancel, |_, _| {
        panic!("unsafe output directory reached the compiler")
    });
    assert_eq!(result.err().unwrap().kind(), io::ErrorKind::InvalidData);
    assert_eq!(fs::read(&original).unwrap(), before);
    assert!(pdf.exists());
    fs::remove_file(pdf).unwrap();

    let lock = lock_build_directory(&project.output).unwrap();
    let result = project.build(&cancel, |_, _| {
        panic!("another build still owns this output directory")
    });
    assert_eq!(result.err().unwrap().kind(), io::ErrorKind::WouldBlock);
    drop(lock);
}

fn write_large_png(path: &Path, shade: u8) {
    write_rgb_png(path, shade, 2048, 1536);
}

fn write_rgb_png(path: &Path, shade: u8, width: u32, height: u32) {
    // Uncompressed RGB keeps the test independent of binary fixtures.
    let mut pixels = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::none());
    let mut row = vec![shade; 1 + width as usize * 3];
    row[0] = 0;
    for _ in 0..height {
        pixels.write_all(&row).unwrap();
    }
    write_png(path, width, height, 2, &pixels.finish().unwrap(), &[]);
}

fn write_chart(path: &Path, shade: u8) {
    write_grid(
        path,
        6,
        [
            [55, 110, 162, 160],
            [255, 255, 255, 0],
            [shade, 122, 147, 160],
        ],
        &[],
    );
}

fn write_indexed_chart(path: &Path, shade: u8) {
    write_grid(
        path,
        3,
        [[1], [0], [2]],
        &[
            (b"PLTE", &[255, 255, 255, 55, 110, 162, shade, 122, 147]),
            (b"tRNS", &[0, 160, 200]),
        ],
    );
}

fn write_color_key_chart(path: &Path, shade: u8) {
    write_grid(
        path,
        2,
        [[55, 110, 162], [255, 255, 255], [shade, 122, 147]],
        &[(b"tRNS", &[0, 255, 0, 255, 0, 255])],
    );
}

fn write_grid<const N: usize>(
    path: &Path,
    color_type: u8,
    [line, background, fill]: [[u8; N]; 3],
    extra: &[(&[u8; 4], &[u8])],
) {
    // A colored grid with transparent cells, like an exported plot.
    let mut grid = vec![0; 1 + 2048 * N];
    let mut bar = grid.clone();
    for (x, pixel) in grid[1..].as_chunks_mut::<N>().0.iter_mut().enumerate() {
        *pixel = if x % 96 < 3 { line } else { background };
    }
    bar[1..].as_chunks_mut::<N>().0.fill(fill);
    let mut pixels = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    for y in 0..1536 {
        pixels
            .write_all(if y % 64 < 8 { &bar } else { &grid })
            .unwrap();
    }
    write_png(
        path,
        2048,
        1536,
        color_type,
        &pixels.finish().unwrap(),
        extra,
    );
}

fn write_png(
    path: &Path,
    width: u32,
    height: u32,
    color_type: u8,
    data: &[u8],
    extra: &[(&[u8; 4], &[u8])],
) {
    let mut image = File::create(path).unwrap();
    image.write_all(b"\x89PNG\r\n\x1a\n").unwrap();
    let mut chunk = |kind: &[u8; 4], data: &[u8]| {
        let mut crc = flate2::Crc::new();
        crc.update(kind);
        crc.update(data);
        image.write_all(&(data.len() as u32).to_be_bytes()).unwrap();
        image.write_all(kind).unwrap();
        image.write_all(data).unwrap();
        image.write_all(&crc.sum().to_be_bytes()).unwrap();
    };
    let mut header = [0; 13];
    header[..4].copy_from_slice(&width.to_be_bytes());
    header[4..8].copy_from_slice(&height.to_be_bytes());
    header[8..10].copy_from_slice(&[8, color_type]);
    chunk(b"IHDR", &header);
    for &(kind, bytes) in extra {
        chunk(kind, bytes);
    }
    chunk(b"IDAT", data);
    chunk(b"IEND", &[]);
}

fn measured_tex_step(
    mut command: Command,
    cancel: &AtomicBool,
    steps: &mut Vec<String>,
) -> io::Result<ProcessOutput> {
    if matches!(tool_name(&command).as_str(), "xelatex" | "lualatex") {
        // Keep PDF dates and document IDs stable between clean builds.
        command
            .env("SOURCE_DATE_EPOCH", "1704067200")
            .env("FORCE_SOURCE_DATE", "1")
            .env("TZ", "UTC");
    }
    let step = if command
        .get_args()
        .any(|arg| arg == "-draftmode" || arg == "-no-pdf")
    {
        "layout".to_owned()
    } else {
        tool_name(&command)
    };
    let start = std::time::Instant::now();
    let result = run_process(command, cancel);
    eprintln!("{step} took {:.3} s", start.elapsed().as_secs_f64());
    steps.push(step);
    result
}

fn measured_preview(
    f: &Fixture,
    toolchain: &TexToolchain,
    force: bool,
) -> (Vec<String>, RetainedPdf) {
    let mut steps = Vec::new();
    let start = std::time::Instant::now();
    let (result, preview) = compile_with_preview(
        &f.projects,
        &f.project,
        toolchain,
        &AtomicBool::new(false),
        force,
        |command, cancel| measured_tex_step(command, cancel, &mut steps),
    )
    .unwrap();
    eprintln!(
        "Build through retained preview took {:.3} s",
        start.elapsed().as_secs_f64()
    );
    assert_eq!(result.exit_code, Some(0), "{}", result.log);
    assert!(!result.cached);
    assert!(f.output.join("main.synctex.gz").is_file());
    let log = fs::read_to_string(f.output.join("main.log")).unwrap();
    assert!(
        !log.contains("undefined on input line") && !requests_bibliography(&log),
        "{log}"
    );
    (steps, preview.unwrap().unwrap())
}

fn assert_full_output_matches(f: &Fixture, toolchain: &TexToolchain, optimized: &RetainedPdf) {
    let sync = || {
        let file = File::open(f.output.join("main.synctex.gz")).unwrap();
        let mut hash = blake3::Hasher::new();
        let len = io::copy(&mut flate2::read::GzDecoder::new(file), &mut hash).unwrap();
        assert!(len > 0);
        hash.finalize()
    };
    let cancel = AtomicBool::new(false);
    let settings = build_settings(&f.projects, &f.project).unwrap();
    let references = reference_digest(&f.output).unwrap();
    let positions = sync();
    let aux = fs::read_to_string(f.output.join("main.aux")).unwrap();
    for chapter in chapters::names(&aux).unwrap() {
        fs::remove_file(f.output.join(chapter)).unwrap();
    }
    clear_build_outputs(&f.output, Start::default()).unwrap();
    let mut steps = Vec::new();
    let (clean, _) = execute_build(
        &f.dir,
        &f.output,
        &f.dir.join("main.tex"),
        &settings,
        toolchain,
        &cancel,
        Start::default(),
        |command, cancel| measured_tex_step(command, cancel, &mut steps),
    )
    .unwrap();
    assert_eq!(clean.exit_code, Some(0), "{}", clean.log);
    assert!(!steps.iter().any(|step| step == "layout"));
    let normal = retain_compiled_pdf(&f.projects, &f.project, &cancel).unwrap();
    assert!(optimized.same_content(&normal));
    assert_eq!(reference_digest(&f.output), Some(references));
    assert_eq!(sync(), positions);
}

#[test]
#[ignore = "requires pdfLaTeX, graphicx, hyperref and BibTeX"]
fn compiles_with_the_configured_toolchain_with_illustrations() {
    let f = Fixture::new();
    let toolchain = TexToolchain::discover().unwrap();
    write_large_png(&f.dir.join("figure.png"), 0);
    fs::write(
        f.dir.join("main.tex"),
        r"\documentclass{article}
\pdfinfoomitdate=1\pdftrailerid{}
\usepackage{graphicx,hyperref}
\begin{document}
\tableofcontents
See Figure~\ref{result}.
\include{chapter}
\bibliographystyle{plain}\bibliography{refs}
\end{document}",
    )
    .unwrap();
    fs::write(
        f.dir.join("chapter.tex"),
        r"\section{Results}See~\cite{source}.\input{measurement}",
    )
    .unwrap();
    fs::write(
        f.dir.join("measurement.tex"),
        r"\begin{figure}[ht]\includegraphics[width=\linewidth]{figure.png}
\caption{Measurements}\label{result}\end{figure}",
    )
    .unwrap();
    fs::write(
        f.dir.join("refs.bib"),
        "@misc{source,title={Measurements},year={2026}}\n\
         @misc{extra,title={Another study},year={2025}}",
    )
    .unwrap();
    let (steps, initial) = measured_preview(&f, &toolchain, false);
    assert_eq!(steps, ["layout", "bibtex", "layout", "pdflatex"]);
    assert!(f.output.join("chapter.aux").is_file());
    assert!(
        fs::read_to_string(f.output.join("main.bbl"))
            .unwrap()
            .contains("Measurements")
    );
    assert_full_output_matches(&f, &toolchain, &initial);
    let mut previous = initial;
    for (chapter, expected) in [
        (
            r"\section{Results}Revised text. See~\cite{source}.",
            &["pdflatex"][..],
        ),
        (
            r"\section{Findings}Revised text. See~\cite{source}.",
            &["layout", "pdflatex"],
        ),
        (
            r"\section{Findings}Revised text. See~\cite{source,extra}.",
            &["layout", "bibtex", "layout", "pdflatex"],
        ),
    ] {
        fs::write(
            f.dir.join("chapter.tex"),
            format!(r"{chapter}\input{{measurement}}"),
        )
        .unwrap();
        let (tools, optimized) = measured_preview(&f, &toolchain, false);
        assert_eq!(tools, expected);
        assert!(!optimized.same_content(&previous));
        assert_full_output_matches(&f, &toolchain, &optimized);
        previous = optimized;
    }
}

#[test]
#[ignore = "requires pdfLaTeX and graphicx"]
fn transparent_charts_match_full_output_after_text_and_heading_edits() {
    check_transparent_charts(LatexEngine::PdfLatex, false, write_chart);
}

#[test]
#[ignore = "requires pdfLaTeX, graphicx and BibTeX"]
fn transparent_charts_with_bibtex_match_full_output_after_adding_a_citation() {
    check_transparent_charts(LatexEngine::PdfLatex, true, write_chart);
}

#[test]
#[ignore = "requires LuaLaTeX, graphicx and BibTeX"]
fn lualatex_transparent_charts_match_full_passes_after_adding_a_citation() {
    check_transparent_charts(LatexEngine::LuaLatex, true, write_chart);
}

#[test]
#[ignore = "requires pdfLaTeX, graphicx and BibTeX"]
fn transparent_charts_with_palettes_or_a_color_key_match_full_passes() {
    check_transparent_charts(LatexEngine::PdfLatex, true, write_indexed_chart);
    check_transparent_charts(LatexEngine::PdfLatex, true, write_color_key_chart);
}

fn check_transparent_charts(engine: LatexEngine, bibtex: bool, plot: fn(&Path, u8)) {
    let mut f = Fixture::new();
    let toolchain = TexToolchain::discover().unwrap();
    let mut root = String::from("\\documentclass{article}\n");
    if engine == LatexEngine::PdfLatex {
        root.push_str("\\pdfinfoomitdate=1\\pdftrailerid{}\n");
    } else {
        f.project = crate::update_project_setting(
            &f.projects,
            &f.project,
            crate::ProjectSetting::Engine(engine),
        )
        .unwrap();
    }
    root.push_str(
        r"\usepackage{graphicx}
\begin{document}
\tableofcontents
See Section~\ref{results}",
    );
    if bibtex {
        fs::write(
            f.dir.join("papers.bib"),
            "@book{sample, author={Smith, Sean}, title={A map}, year={2020}, publisher={Examples}}\n\
             @book{other, author={Jones, J.}, title={A river atlas}, year={2019}, publisher={Examples}}",
        )
        .unwrap();
        root.push_str(r" and Reference~\cite{sample}");
    }
    root.push_str(".\n");
    let mut size = 0;
    for chart in 1..=12 {
        let name = format!("plot{chart}.png");
        let path = f.dir.join(&name);
        plot(&path, chart * 5);
        size += path.metadata().unwrap().len();
        root.push_str(&format!("\\section{{Site {chart}}}\\includegraphics[width=0.6\\linewidth]{{{name}}}\\clearpage\n"));
    }
    // File sizes alone would not predict an expensive image pass.
    assert!(size < 8 * 1024 * 1024);
    root.push_str(r"EXTRA\section{Results}\label{results}Revision REVISION.");
    let addition = if bibtex {
        root.push_str(r"\bibliographystyle{plain}\bibliography{papers}");
        r"\section{Another site}\cite{other}.\clearpage"
    } else {
        r"\section{Another site}\clearpage"
    };
    root.push_str(r"\end{document}");
    let mut prior = None;
    for (revision, extra) in [("one", ""), ("two", ""), ("three", addition)] {
        fs::write(
            f.dir.join("main.tex"),
            root.replace("REVISION", revision).replace("EXTRA", extra),
        )
        .unwrap();
        let (steps, preview) = measured_preview(&f, &toolchain, false);
        if revision == "two" {
            assert_eq!(steps, [engine.name()]);
        } else if bibtex {
            assert_eq!(steps, ["layout", "bibtex", "layout", engine.name()]);
        } else {
            assert_eq!(steps, ["layout", engine.name()]);
        }
        assert!(prior.as_ref().is_none_or(|old| !preview.same_content(old)));
        assert_full_output_matches(&f, &toolchain, &preview);
        prior = Some(preview);
    }
}

#[test]
#[ignore = "requires pdfLaTeX, graphicx, hyperref and lastpage"]
fn illustrated_page_numbers_match_full_passes_after_replacing_an_image() {
    let f = Fixture::new();
    let toolchain = TexToolchain::discover().unwrap();
    let image = f.dir.join("figure.png");
    write_large_png(&image, 20);
    fs::write(
        f.dir.join("main.tex"),
        r"\documentclass{article}
\pdfinfoomitdate=1\pdftrailerid{}
\usepackage{graphicx,hyperref,lastpage}
\begin{document}
\tableofcontents
\section{Map}
Page \thepage{} of \pageref{LastPage}.
\par\includegraphics[width=\linewidth]{figure.png}
\clearpage
\section{Measurements}
Page \thepage{} of \pageref{LastPage}.
\end{document}",
    )
    .unwrap();
    let stamp = image.metadata().unwrap();
    let (first_steps, first) = measured_preview(&f, &toolchain, false);
    assert_eq!(first_steps, ["layout", "pdflatex"]);
    let (result, cached) = compile_project_with_preview(
        &f.projects,
        &f.project,
        &toolchain,
        &AtomicBool::new(false),
        false,
    )
    .unwrap();
    assert!(result.cached);
    assert!(first.same_content(&cached.unwrap().unwrap()));
    assert_full_output_matches(&f, &toolchain, &first);

    // Change the pixels without changing the source, file size or mtime.
    write_large_png(&image, 210);
    File::options()
        .write(true)
        .open(&image)
        .unwrap()
        .set_modified(stamp.modified().unwrap())
        .unwrap();
    let rewritten = image.metadata().unwrap();
    assert_eq!(stamp.len(), rewritten.len());
    assert_eq!(stamp.modified().unwrap(), rewritten.modified().unwrap());
    let (steps, updated) = measured_preview(&f, &toolchain, false);
    assert_eq!(steps, ["pdflatex"]);
    assert!(!first.same_content(&updated));
    assert_full_output_matches(&f, &toolchain, &updated);

    // A taller replacement moves the final section. Reuse must stop
    // until both the contents and the last-page label agree again.
    let last_page = || {
        fs::read_to_string(f.output.join("main.aux"))
            .unwrap()
            .lines()
            .find(|line| line.starts_with(r"\newlabel{LastPage}"))
            .unwrap()
            .to_owned()
    };
    let previous = last_page();
    write_rgb_png(&image, 210, 1536, 2048);
    let (steps, taller) = measured_preview(&f, &toolchain, false);
    assert!(steps.len() >= 2);
    assert_ne!(last_page(), previous);
    assert_full_output_matches(&f, &toolchain, &taller);
}

#[test]
#[ignore = "requires pdfLaTeX, listings, algorithm and graphicx"]
fn captions_without_an_index_match_two_full_passes() {
    let toolchain = TexToolchain::discover().unwrap();
    let f = Fixture::new();
    fs::write(
        f.dir.join("main.tex"),
        r"\documentclass{article}
\pdfinfoomitdate=1\pdftrailerid{}
\usepackage{graphicx,algorithm,listings}
\begin{document}
\section{Method}
\begin{algorithm}[H]\caption{Estimate trend}
Compute the mean.
\end{algorithm}
\begin{lstlisting}[caption={Summation}]
total = sum(samples)
\end{lstlisting}
\includegraphics[width=4cm]{chart.png}
\end{document}",
    )
    .unwrap();
    write_chart(&f.dir.join("chart.png"), 40);
    assert_single_pass_matches_control(&f, &toolchain, [5, 7, 10]);
}

#[test]
#[ignore = "large integration test, requires pdfLaTeX and graphicx"]
fn chapters_without_lists_match_two_full_passes() {
    let toolchain = TexToolchain::discover().unwrap();
    for (class, chapters, plots) in [("report", 6, 0), ("book", 512, 12)] {
        let f = Fixture::new();
        let mut source = format!(
            r"\documentclass{{{class}}}
\pdfinfoomitdate=1\pdftrailerid{{}}
\usepackage{{graphicx}}
\begin{{document}}
"
        );
        for n in 0..plots {
            write_chart(&f.dir.join(format!("plot{n}.png")), n as u8 * 7);
        }
        for n in 0..chapters {
            source.push_str(&format!("\\chapter{{Measurements for region {n}}}\n"));
            source.push_str("An update from each reporting site. Confidence intervals follow. Equation $y=2x+3$.\\par\n");
            if plots > 0 {
                source.push_str(&format!(
                    "\\begin{{figure}}[ht]\\includegraphics[width=8cm]{{plot{}.png}}\\caption{{Region {n} results}}\\end{{figure}}\n",
                    n % plots,
                ));
            }
            source
                .push_str("Raw measurements recorded at noon local time after calibration.\\par\n");
        }
        source.push_str("\\end{document}\n");
        fs::write(f.dir.join("main.tex"), source).unwrap();
        // Check both ends of the document. Figure chapters add one line.
        let lines = if plots == 0 { [6, 7, 21] } else { [6, 8, 2050] };
        assert_single_pass_matches_control(&f, &toolchain, lines);
    }
}

#[test]
#[ignore = "requires pdfLaTeX, graphicx and hyperref"]
fn linked_reports_preserve_bookmarks_and_editor_positions() {
    let toolchain = TexToolchain::discover().unwrap();
    let f = Fixture::new();
    let mut charts = String::new();
    for n in 0..3 {
        let name = format!("chart{n}.png");
        write_chart(&f.dir.join(&name), n * 7);
        charts.push_str(&format!("\\includegraphics[width=4cm]{{{name}}}\n"));
    }
    let report = |packages: &str| {
        fs::write(
            f.dir.join("main.tex"),
            format!(
                r"\documentclass{{article}}
\pdfinfoomitdate=1\pdftrailerid{{}}
{packages}
\begin{{document}}
\section{{Methods}}
Visit \href{{https://example.com/}}{{the study}} for the underlying measurements.
\par Raw measurements follow.
{charts}
\end{{document}}"
            ),
        )
        .unwrap();
    };
    report(r"\usepackage{graphicx}\usepackage[bookmarks=false]{hyperref}");
    assert_single_pass_matches_control(&f, &toolchain, [5, 6, 7]);

    build_cache::take(&f.dir);
    report(r"\usepackage{graphicx,hyperref}");
    let (steps, preview) = measured_preview(&f, &toolchain, true);
    assert_eq!(steps, ["layout", "pdflatex"]);
    assert!(fs::metadata(f.output.join("main.out")).unwrap().len() > 0);
    assert_full_output_matches(&f, &toolchain, &preview);
}

fn assert_single_pass_matches_control(f: &Fixture, toolchain: &TexToolchain, lines: [u32; 3]) {
    let (steps, preview) = measured_preview(f, toolchain, false);
    assert_eq!(steps, ["pdflatex"]);
    let refs = reference_digest(&f.output).unwrap();
    // A second pass adds main.aux as an input to the position map.
    // Compare the actual editor queries across the two builds.
    let cancel = AtomicBool::new(false);
    let locations = || {
        lines.map(|line| {
            let position = synctex::forward(
                &f.projects,
                &f.project,
                toolchain,
                "main.tex",
                line,
                &cancel,
            )
            .unwrap();
            let source =
                synctex::reverse(&f.projects, &f.project, toolchain, position, &cancel).unwrap();
            assert_eq!(source.file, "main.tex");
            (position, source)
        })
    };
    let positions = locations();
    let mut control = Vec::new();
    let (result, clean) = compile_with_preview(
        &f.projects,
        &f.project,
        toolchain,
        &cancel,
        true,
        |command, cancel| {
            let mut step = measured_tex_step(command, cancel, &mut control)?;
            if control.len() == 1 {
                step.log
                    .push_str("\nRerun to get cross-references right.\n");
            }
            Ok(step)
        },
    )
    .unwrap();
    assert_eq!(result.exit_code, Some(0), "{}", result.log);
    assert_eq!(control, ["pdflatex", "pdflatex"]);
    assert!(preview.same_content(&clean.unwrap().unwrap()));
    assert_eq!(reference_digest(&f.output), Some(refs));
    assert_eq!(locations(), positions);
}

#[test]
#[ignore = "requires pdfLaTeX, Beamer, listings, algorithm and graphicx"]
fn illustrated_slides_and_listings_match_full_passes() {
    let toolchain = TexToolchain::discover().unwrap();
    for (class, source, extra, lists) in [
        (
            "slides",
            r"\documentclass[aspectratio=169]{beamer}
\pdfinfoomitdate=1\pdftrailerid{}
\usetheme{Madrid}
\setbeamertemplate{footline}[frame number]
\begin{document}
\begin{frame}{Contents}\tableofcontents\end{frame}
\section{Approach}
\begin{frame}[label=observed]{Observations}
\includegraphics[width=3cm]{plot.png}
\pause Results from revision REVISION on slide \ref{observed}.
\end{frame}
EXTRA
\begin{frame}{Results}
Slide \insertframenumber{} of \inserttotalframenumber.
\end{frame}
\end{document}",
            r"\section{New results}\begin{frame}{Analysis}Extra slide.\end{frame}",
            &["main.nav", "main.snm"][..],
        ),
        (
            "fragile",
            r"\documentclass{beamer}
\pdfinfoomitdate=1\pdftrailerid{}
\begin{document}
\begin{frame}[fragile,label=setup]{Setup}
\begin{verbatim}
total = 1
\end{verbatim}
\includegraphics[width=3cm]{plot.png}
\end{frame}
\begin{frame}[fragile]{Program}
\begin{verbatim}
total += REVISION
\end{verbatim}
\end{frame}
EXTRA
\begin{frame}[fragile]{Results}
\verb|total| on slide \insertframenumber{} of \inserttotalframenumber.
\end{frame}
\againframe{setup}
\end{document}",
            r"\begin{frame}[fragile]{Check}
\verb|print(total)|
\end{frame}",
            &["main.nav", "main.snm", "main.vrb", "main.1.vrb"][..],
        ),
        (
            "listings",
            r"\documentclass{article}
\pdfinfoomitdate=1\pdftrailerid{}
\usepackage{graphicx,listings,hyperref}
\begin{document}
\lstlistoflistings
\includegraphics[width=3cm]{plot.png}
Revision REVISION.
EXTRA
\begin{lstlisting}[caption={Count},label={code:count}]
count = 1
\end{lstlisting}
See Listing~\ref{code:count}.
\end{document}",
            r"\begin{lstlisting}[caption={Example}]
name = 'Book'
\end{lstlisting}",
            &["main.lol"][..],
        ),
        (
            "algorithms",
            r"\documentclass{article}
\pdfinfoomitdate=1\pdftrailerid{}
\usepackage{graphicx,algorithm,hyperref}
\begin{document}
\listofalgorithms
\includegraphics[width=3cm]{plot.png}
Revision REVISION.
EXTRA
\begin{algorithm}[H]\caption{Estimate trend}\label{alg:trend}
Compute the mean.
\end{algorithm}
See Algorithm~\ref{alg:trend}.
\end{document}",
            r"\begin{algorithm}[H]\caption{Collect data}
Read the samples.
\end{algorithm}",
            &["main.loa"][..],
        ),
    ] {
        let f = Fixture::new();
        write_large_png(&f.dir.join("plot.png"), 120);
        let mut previous = None;
        for (revision, addition) in [("one", ""), ("two", ""), ("three", extra)] {
            eprintln!("Testing {class} revision {revision}");
            fs::write(
                f.dir.join("main.tex"),
                source
                    .replace("REVISION", revision)
                    .replace("EXTRA", addition),
            )
            .unwrap();
            let (steps, preview) = measured_preview(&f, &toolchain, false);
            assert!(lists.iter().all(|name| f.output.join(name).is_file()));
            assert!(
                previous
                    .as_ref()
                    .is_none_or(|old| !preview.same_content(old))
            );
            if revision == "two" {
                assert_eq!(steps, ["pdflatex"]);
            } else if matches!(class, "fragile" | "algorithms") {
                assert_eq!(steps, ["layout", "pdflatex"]);
            }
            assert_full_output_matches(&f, &toolchain, &preview);
            previous = Some(preview);
        }
    }
}

#[cfg(windows)]
#[test]
fn xelatex_font_cache_is_local_first_with_an_optional_installed_index() {
    let f = Fixture::new();
    let root = f._profile.path().join("TeX & Fonts");
    fs::create_dir_all(root.join("texmf-dist/fonts")).unwrap();
    let toolchain = TexToolchain::from_bin(root.join("bin/windows")).unwrap();
    let config = || {
        let path = font_config(&f.output, &toolchain, LatexEngine::XeLatex)
            .unwrap()
            .unwrap();
        fs::read_to_string(path).unwrap()
    };
    let local = config();
    assert_eq!(local.matches("<cachedir>").count(), 1);
    assert!(local.contains("/font-cache</cachedir>"));
    let installed = root.join("texmf-var/fonts/cache");
    fs::create_dir_all(&installed).unwrap();
    let both = config();
    assert_eq!(both.matches("<cachedir>").count(), 2);
    let (first, second) = both.split_once("/font-cache</cachedir>").unwrap();
    assert!(first.contains("<cachedir>"));
    assert!(second.contains("TeX &amp; Fonts/texmf-var/fonts/cache</cachedir>"));
    assert_eq!(fs::read_dir(&installed).unwrap().count(), 0);
}

#[test]
#[ignore = "requires XeLaTeX and xdvipdfmx"]
fn xelatex_converts_only_the_final_pass_of_a_short_paper() {
    let mut f = Fixture::new();
    let toolchain = TexToolchain::discover().unwrap();
    f.project = crate::update_project_setting(
        &f.projects,
        &f.project,
        crate::ProjectSetting::Engine(LatexEngine::XeLatex),
    )
    .unwrap();
    fs::write(
        f.dir.join("main.tex"),
        r"\documentclass{article}
\begin{document}
\input{intro}
See Section~\ref{result}.
\section{Findings}\label{result} Some results.
\end{document}",
    )
    .unwrap();
    fs::write(f.dir.join("intro.tex"), "Introduction.").unwrap();
    let (steps, initial) = measured_preview(&f, &toolchain, false);
    assert_eq!(steps, ["layout", "xelatex"]);
    assert!(!f.output.join("main.xdv").exists());
    assert_full_output_matches(&f, &toolchain, &initial);
    fs::write(f.dir.join("intro.tex"), "Edited introduction.").unwrap();
    let (steps, edited) = measured_preview(&f, &toolchain, false);
    assert_eq!(steps, ["xelatex"]);
    assert!(!initial.same_content(&edited));
    assert_full_output_matches(&f, &toolchain, &edited);
}

#[test]
#[ignore = "requires LuaLaTeX, graphicx, amsmath, amssymb and hyperref"]
fn lualatex_verifies_large_sources_alongside_the_font_loader() {
    let mut f = Fixture::new();
    let toolchain = TexToolchain::discover().unwrap();
    f.project = crate::update_project_setting(
        &f.projects,
        &f.project,
        crate::ProjectSetting::Engine(LatexEngine::LuaLatex),
    )
    .unwrap();
    // Exercise the source scan without typesetting thousands of pages.
    let data = format!("%{}\n", "x".repeat(254)).repeat(8192);
    fs::write(f.dir.join("data.tex"), data).unwrap();
    fs::write(
        f.dir.join("main.tex"),
        r"\documentclass{article}
\usepackage{amsmath,amssymb,graphicx,hyperref}
\begin{document}
\input{data}\input{intro} See Section~\ref{result}.
\section{Findings}\label{result} Some results.
\end{document}",
    )
    .unwrap();
    fs::write(f.dir.join("intro.tex"), "Introduction.").unwrap();
    let (steps, first) = measured_preview(&f, &toolchain, false);
    assert_eq!(steps.len(), 2, "{steps:?}");
    assert_full_output_matches(&f, &toolchain, &first);
    fs::write(f.dir.join("intro.tex"), "Revised introduction.").unwrap();
    let (steps, edited) = measured_preview(&f, &toolchain, false);
    assert_eq!(steps, ["lualatex"]);
    assert!(!first.same_content(&edited));
    assert_full_output_matches(&f, &toolchain, &edited);
}

#[test]
#[ignore = "requires pdfLaTeX"]
fn switching_project_tabs_preserves_verified_references() {
    let toolchain = TexToolchain::discover().unwrap();
    let mut tabs = Vec::new();
    for number in 1..=5 {
        let f = Fixture::new();
        fs::write(
            f.dir.join("main.tex"),
            r"\documentclass{article}
\pdfinfoomitdate=1\pdftrailerid{}
\begin{document}
\input{intro} See Section~\ref{result}.
\section{Findings}\label{result} Some results.
\end{document}",
        )
        .unwrap();
        fs::write(f.dir.join("intro.tex"), format!("Project {number}.")).unwrap();
        let (steps, first) = measured_preview(&f, &toolchain, false);
        assert_eq!(steps, ["pdflatex", "pdflatex"]);
        tabs.push((f, first));
    }
    let (f, first) = &tabs[0];
    let (cached, preview) = compile_project_with_preview(
        &f.projects,
        &f.project,
        &toolchain,
        &AtomicBool::new(false),
        false,
    )
    .unwrap();
    assert!(cached.cached && preview.unwrap().unwrap().same_content(first));
    fs::write(f.dir.join("intro.tex"), "Updated project one.").unwrap();
    let (steps, edited) = measured_preview(f, &toolchain, false);
    assert_eq!(steps, ["pdflatex"]);
    assert!(!first.same_content(&edited));
    assert_full_output_matches(f, &toolchain, &edited);
}

#[test]
#[ignore = "requires pdfLaTeX"]
fn long_single_pass_article_matches_full_output() {
    let f = Fixture::new();
    let toolchain = TexToolchain::discover().unwrap();
    let text = "These observations were made at a single site over the course of a day. ";
    fs::write(
        f.dir.join("main.tex"),
        format!(
            "\\documentclass{{article}}\n\\pdfinfoomitdate=1\\pdftrailerid{{}}\n\
             \\begin{{document}}\n{}\\end{{document}}\n",
            format!("{}\\par\n", text.repeat(8)).repeat(600)
        ),
    )
    .unwrap();
    let mut steps = Vec::new();
    let (result, preview) = compile_with_preview(
        &f.projects,
        &f.project,
        &toolchain,
        &AtomicBool::new(false),
        false,
        |command, cancel| measured_tex_step(command, cancel, &mut steps),
    )
    .unwrap();
    assert_eq!(result.exit_code, Some(0), "{}", result.log);
    assert_eq!(steps, ["pdflatex"]);
    assert!(result.arguments.iter().any(|arg| arg == "-synctex=-1"));
    assert_full_output_matches(&f, &toolchain, &preview.unwrap().unwrap());
}

#[test]
#[ignore = "large integration test, requires pdfLaTeX, graphicx, BibTeX and 1 GiB of temporary space"]
fn large_illustrated_book_matches_full_output_after_editing() {
    check_large_book(Book::Illustrated);
}

#[test]
#[ignore = "large integration test, requires pdfLaTeX, graphicx, lastpage, BibTeX and 1 GiB of temporary space"]
fn large_numbered_book_matches_full_output_after_editing() {
    check_large_book(Book::IllustratedWithPageTotal);
}

#[test]
#[ignore = "large integration test, requires pdfLaTeX and graphicx"]
fn large_prose_book_matches_full_output_after_editing() {
    check_large_book(Book::Prose);
}

#[test]
#[ignore = "large integration test, requires pdfLaTeX, graphicx, lastpage, BibTeX, SyncTeX and 2 GiB of temporary space"]
fn very_long_illustrated_book_keeps_its_large_position_map() {
    check_large_book(Book::LongIllustrated);
}

enum Book {
    Prose,
    Illustrated,
    LongIllustrated,
    IllustratedWithPageTotal,
}

fn check_large_book(book: Book) {
    let illustrated = !matches!(book, Book::Prose);
    let f = Fixture::new();
    let toolchain = TexToolchain::discover().unwrap();
    let mut root = String::from(
        r"\documentclass[oneside]{book}
\pdfinfoomitdate=1\pdftrailerid{}
",
    );
    let long = matches!(book, Book::LongIllustrated);
    let numbered = long || matches!(book, Book::IllustratedWithPageTotal);
    root.push_str(if numbered {
        "\\usepackage{graphicx,lastpage}\n"
    } else {
        "\\usepackage{graphicx}\n"
    });
    root.push_str(
        r"\begin{document}
\input{summary}
\tableofcontents
See Section~\ref{result:16:64}",
    );
    if numbered {
        root.push_str(r" and page~\pageref{LastPage}");
    }
    root.push_str(".\n");
    let paragraph = "The observations were collected at the same site each day. \
        Each chapter includes the measurements and estimates for one site. \
        The following section compares the observed values and the estimated mean. ";
    for chapter in 1..=16 {
        if illustrated && !long {
            write_large_png(&f.dir.join(format!("site{chapter}.png")), chapter * 15);
        }
        root.push_str(&format!("\\include{{site{chapter}}}\n"));
        let mut text = format!("\\chapter{{Site {chapter}}}");
        if illustrated {
            text.push_str("See~\\cite{source}.\n");
        }
        for section in 1..=64 {
            text.push_str(&format!(
                "\\clearpage\\section{{Day {section}}}\\label{{result:{chapter}:{section}}}\n\
                \\[S = \\sum_{{i=1}}^{{{section}}} x_i\\]\n"
            ));
            if illustrated && section % 4 == 0 {
                let image = if long {
                    // Each placement has its own file and distinct pixels.
                    let name = format!("site{chapter}-{section}.png");
                    let shade = (chapter - 1) * 16 + (section / 4 - 1);
                    if section == 64 {
                        write_chart(&f.dir.join(&name), shade);
                    } else {
                        write_rgb_png(&f.dir.join(&name), shade, 640, 480);
                    }
                    name
                } else {
                    format!("site{chapter}.png")
                };
                text.push_str(&format!(
                    "\\includegraphics[width=0.6\\linewidth]{{{image}}}\\par\n"
                ));
            }
            text.push_str(&paragraph.repeat(if long { 44 } else { 6 }));
            text.push('\n');
        }
        fs::write(f.dir.join(format!("site{chapter}.tex")), text).unwrap();
    }
    if illustrated {
        root.push_str(r"\bibliographystyle{plain}\bibliography{refs}");
        fs::write(
            f.dir.join("refs.bib"),
            "@misc{source,author={A. Writer},title={Observations},year={2026}}",
        )
        .unwrap();
    }
    root.push_str(r"\end{document}");
    fs::write(f.dir.join("main.tex"), root).unwrap();
    let compile = |summary, expected: &[&str]| {
        fs::write(f.dir.join("summary.tex"), summary).unwrap();
        let (steps, preview) = measured_preview(&f, &toolchain, false);
        assert_eq!(steps, expected);
        let log = fs::read_to_string(f.output.join("main.log")).unwrap();
        assert!(!needs_rerun(&log));
        preview
    };
    let initial: &[&str] = if illustrated {
        &["layout", "bibtex", "layout", "pdflatex"]
    } else {
        &["layout", "layout", "pdflatex"]
    };
    let first = compile("First edition.", initial);
    assert_full_output_matches(&f, &toolchain, &first);
    let edited = compile("Second edition.", &["pdflatex"]);
    assert!(!edited.same_content(&first));
    drop(first);
    if long {
        let file = File::open(f.output.join("main.synctex.gz")).unwrap();
        let mut map = flate2::read::GzDecoder::new(file);
        let bytes = io::copy(&mut map, &mut io::sink()).unwrap();
        eprintln!("Uncompressed SyncTeX map contains {bytes} bytes");
        assert!(bytes > synctex::MAX_SYNC_BYTES);
    }
    if !illustrated || long {
        // Check the native index on long prose and the CLI on larger maps.
        let cancel = AtomicBool::new(false);
        let position = synctex::forward(
            &f.projects,
            &f.project,
            &toolchain,
            "site16.tex",
            180,
            &cancel,
        )
        .unwrap();
        assert!(position.page > 900);
        let source =
            synctex::reverse(&f.projects, &f.project, &toolchain, position, &cancel).unwrap();
        assert_eq!(source.file, "site16.tex");
    }
    assert_full_output_matches(&f, &toolchain, &edited);
}

#[test]
#[ignore = "requires pdfLaTeX, graphicx, BibTeX, Biber and biblatex"]
fn compiles_with_the_configured_toolchain_after_bibliography_edits() {
    let toolchain = TexToolchain::discover().unwrap();
    for (backend, preamble, references) in [
        (
            "bibtex",
            "",
            r"\bibliographystyle{plain}\bibliography{refs}",
        ),
        (
            "biber",
            r"\usepackage[backend=biber]{biblatex}\addbibresource{refs.bib}",
            r"\printbibliography",
        ),
    ] {
        let fixture = Fixture::new();
        fs::write(
            fixture.dir.join("main.tex"),
            format!(
                r"\documentclass{{article}}
\pdfinfoomitdate=1\pdftrailerid{{}}
{preamble}
\usepackage{{graphicx,hyperref}}
\begin{{document}}
\tableofcontents
\section{{Results}}\label{{results}}
\input{{body}}
{references}
\end{{document}}"
            ),
        )
        .unwrap();
        let bib = fixture.dir.join("refs.bib");
        let book = "@book{a,author={A. Writer},title={First},year={2025},publisher={Press}}\n\
                    @book{b,author={B. Writer},title={Second},year={2026},publisher={Press}}";
        fs::write(&bib, book).unwrap();
        let compile = |text: &str| {
            fs::write(
                fixture.dir.join("body.tex"),
                format!(r"{text} See~\ref{{results}} and~\cite{{a}}."),
            )
            .unwrap();
            let (steps, preview) = measured_preview(&fixture, &toolchain, true);
            let passes = steps.iter().filter(|step| *step != backend).count();
            (passes, preview)
        };
        assert!(compile("Initial.").0 >= 3);
        // Stop after the engine has actually replaced the labels, contents
        // and citation request but before the bibliography tool runs.
        let prior = reference_digest(&fixture.output).unwrap();
        fs::write(
            fixture.dir.join("body.tex"),
            r"\section{Abandoned}\label{abandoned}\cite{b}",
        )
        .unwrap();
        let (cancelled, preview) = compile_with_preview(
            &fixture.projects,
            &fixture.project,
            &toolchain,
            &AtomicBool::new(false),
            false,
            |command, cancel| {
                assert_eq!(tool_name(&command), "pdflatex");
                let result = run_process(command, cancel)?;
                assert_eq!(result.code, Some(0));
                assert_ne!(reference_digest(&fixture.output), Some(prior));
                cancel.store(true, Ordering::Relaxed);
                Ok(result)
            },
        )
        .unwrap();
        assert!(cancelled.cancelled && preview.is_none());
        assert_eq!(reference_digest(&fixture.output), Some(prior));
        let (passes, edited) = compile("Revised.");
        assert_eq!(passes, 1, "{backend}");
        assert_full_output_matches(&fixture, &toolchain, &edited);
        build_cache::take(&fixture.dir);
        let (passes, clean) = compile("Revised.");
        assert!(passes >= 3);
        assert!(edited.same_content(&clean), "{backend}");

        let verified = fs::read(fixture.output.join("main.bbl")).unwrap();
        for typo in [r"\unfinishedTyp", r"\unfinishedTypo"] {
            fs::write(fixture.dir.join("body.tex"), typo).unwrap();
            let (failed, preview) = compile_project_with_preview(
                &fixture.projects,
                &fixture.project,
                &toolchain,
                &AtomicBool::new(false),
                false,
            )
            .unwrap();
            assert!(failed.exit_code.is_some_and(|code| code != 0));
            assert!(failed.log.contains("Undefined control sequence"));
            assert!(failed.pdf.is_none() && preview.is_none());
            assert_eq!(fs::read(fixture.output.join("main.bbl")).unwrap(), verified);
        }
        let (passes, corrected) = compile("Corrected.");
        assert_eq!(passes, 1, "{backend}");
        assert_full_output_matches(&fixture, &toolchain, &corrected);

        let heading = r"\subsection{Summary}\label{summary}Revised.";
        let (passes, renamed) = compile(heading);
        assert_eq!(passes, 2, "{backend}");
        build_cache::take(&fixture.dir);
        let (passes, rebuilt) = compile(heading);
        assert!(passes >= 3);
        assert!(renamed.same_content(&rebuilt), "{backend}");

        let citation = r"\subsection{Summary}\label{summary}See also~\cite{b}.";
        let (passes, cited) = compile(citation);
        assert_eq!(passes, 3, "{backend}");
        assert!(!cited.same_content(&rebuilt));
        let references = reference_digest(&fixture.output);
        let bbl = fs::read(fixture.output.join("main.bbl")).unwrap();
        build_cache::take(&fixture.dir);
        let (_, clean) = compile(citation);
        assert!(cited.same_content(&clean), "{backend}");
        assert_eq!(references, reference_digest(&fixture.output));
        assert_eq!(bbl, fs::read(fixture.output.join("main.bbl")).unwrap());

        fs::write(&bib, book.replace("First", "Updated")).unwrap();
        let (steps, changed) = measured_preview(&fixture, &toolchain, true);
        // biblatex versions that write a .bbl checksum into the aux file
        // take another pass to confirm the new reference state.
        assert!(
            steps == [backend, "pdflatex"]
                || (backend == "biber" && steps == [backend, "pdflatex", "pdflatex"]),
            "{steps:?}"
        );
        assert!(!changed.same_content(&clean));
        let updated = fs::read_to_string(fixture.output.join("main.bbl")).unwrap();
        assert!(updated.contains("Updated"));
        assert_full_output_matches(&fixture, &toolchain, &changed);
        assert_eq!(
            updated,
            fs::read_to_string(fixture.output.join("main.bbl")).unwrap()
        );

        // Changing the sort order can also renumber citations in the text.
        fs::write(&bib, book.replace("A. Writer", "Z. Writer")).unwrap();
        let (steps, reordered) = measured_preview(&fixture, &toolchain, false);
        assert_eq!(steps[0], backend);
        assert!((2..=3).contains(&steps.len()), "{steps:?}");
        assert!(!reordered.same_content(&changed));
        assert_full_output_matches(&fixture, &toolchain, &reordered);

        // The same edit on a document with a large image may use a
        // preliminary layout pass before producing the final PDF.
        write_large_png(&fixture.dir.join("plot.png"), 64);
        let (_, illustrated) = compile(&format!(
            r"{citation}\includegraphics[width=4cm]{{plot.png}}"
        ));
        fs::write(
            &bib,
            book.replace("A. Writer", "Z. Writer")
                .replace("Press", "PressTwo"),
        )
        .unwrap();
        let (steps, updated) = measured_preview(&fixture, &toolchain, false);
        if backend == "biber" {
            assert_eq!(steps, ["biber", "layout", "pdflatex"]);
        } else {
            assert_eq!(steps, ["bibtex", "pdflatex"]);
        }
        assert!(!updated.same_content(&illustrated));
        assert!(
            fs::read_to_string(fixture.output.join("main.bbl"))
                .unwrap()
                .contains("PressTwo")
        );
        assert_full_output_matches(&fixture, &toolchain, &updated);

        // Notes change the rendered citation. Only changing which book
        // is cited should schedule the bibliography tool and layout passes.
        let cited_body = fs::read_to_string(fixture.dir.join("body.tex")).unwrap();
        let note = if backend == "bibtex" {
            r"\cite[p.~4]{b}"
        } else {
            r"\parencite[see][p.~4]{b}"
        };
        let with_note = cited_body.replace(r"\cite{b}", note);
        fs::write(fixture.dir.join("body.tex"), &with_note).unwrap();
        let (steps, annotated) = measured_preview(&fixture, &toolchain, false);
        assert_eq!(steps, ["pdflatex"], "{backend}");
        assert!(!annotated.same_content(&updated));
        assert_full_output_matches(&fixture, &toolchain, &annotated);

        fs::write(
            fixture.dir.join("body.tex"),
            with_note.replace("]{b}", "]{a}"),
        )
        .unwrap();
        let (steps, recited) = measured_preview(&fixture, &toolchain, false);
        assert_eq!(steps, ["layout", backend, "layout", "pdflatex"]);
        assert!(!recited.same_content(&annotated));
        assert_full_output_matches(&fixture, &toolchain, &recited);
    }
}

#[test]
#[ignore = "requires TeX and launches a compiler, run by the Windows CI fixture"]
fn compiles_with_the_configured_toolchain() {
    let project = Fixture::new();
    fs::create_dir(project.dir.join("sections")).unwrap();
    fs::write(
        project.dir.join("sections/résumé.tex"),
        "A Refract compiler fixture.\n",
    )
    .unwrap();
    fs::write(
        project.dir.join("main.tex"),
        r"\documentclass{article}
\begin{document}
\section{Illustrated results}
\input{sections/résumé}
\end{document}
",
    )
    .unwrap();
    let toolchain = TexToolchain::discover().unwrap();
    let result = compile_project(
        &project.projects,
        &project.project,
        &toolchain,
        &AtomicBool::new(false),
        false,
    )
    .unwrap();
    let Some(pdf) = result.pdf else {
        panic!("Compilation failed. {}", result.log);
    };
    assert_eq!(result.exit_code, Some(0));
    assert_eq!(result.log.matches("This is pdfTeX").count(), 1);
    assert!(fs::read(pdf).unwrap().starts_with(b"%PDF-"));
    assert!(project.output.join("main.synctex.gz").is_file());
    build_cache::take(&project.dir);
    let (cached, preview) = compile_project_with_preview(
        &project.projects,
        &project.project,
        &toolchain,
        &AtomicBool::new(false),
        false,
    )
    .unwrap();
    assert!(
        cached.cached,
        "unchanged TeX inputs should reuse the last build"
    );
    assert!(matches!(preview, Some(Ok(RetainedPdf::Bytes(_)))));
    let position = synctex::forward(
        &project.projects,
        &project.project,
        &toolchain,
        "sections/résumé.tex",
        1,
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(position.page, 1);
    let source = synctex::reverse(
        &project.projects,
        &project.project,
        &toolchain,
        position,
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(source.file, "sections/résumé.tex");
    assert_eq!(source.line, 1);

    fs::write(
        project.dir.join("sections/résumé.tex"),
        r"\typeout{Previous page count: \PreviousTotalPages}
Total pages: \PreviousTotalPages",
    )
    .unwrap();
    let pages = compile_project(
        &project.projects,
        &project.project,
        &toolchain,
        &AtomicBool::new(false),
        true,
    )
    .unwrap();
    assert_eq!(pages.exit_code, Some(0), "{}", pages.log);
    assert_eq!(pages.log.matches("This is pdfTeX").count(), 2);
    assert!(pages.log.contains("Previous page count: 1"));

    let section = project.dir.join("sections/résumé.tex");
    fs::write(
        &section,
        r"\section{Cross-references}\label{results} See Section~\ref{results}.",
    )
    .unwrap();
    let compile = || {
        let result = compile_project(
            &project.projects,
            &project.project,
            &toolchain,
            &AtomicBool::new(false),
            true,
        )
        .unwrap();
        assert_eq!(result.exit_code, Some(0), "{}", result.log);
        assert!(!result.cached);
        assert!(result.pdf.is_some());
        result
    };
    assert_eq!(compile().log.matches("This is pdfTeX").count(), 2);
    let pdf = project.output.join("main.pdf");
    let original = fs::read(&pdf).unwrap();
    fs::write(
        &section,
        r"\section{Cross-references}\label{results} Edited text about Section~\ref{results}.",
    )
    .unwrap();
    let edited = compile();
    assert_eq!(edited.log.matches("This is pdfTeX").count(), 1);
    assert!(!edited.log.contains("undefined references"));
    assert_ne!(fs::read(&pdf).unwrap(), original);

    fs::write(&section, r"See Section~\ref{results}.").unwrap();
    let removed = compile();
    assert_eq!(removed.log.matches("This is pdfTeX").count(), 2);
    assert!(removed.log.contains("undefined references"));

    fs::write(&section, r"\label{restored}A reference.").unwrap();
    compile();
    let root = project.dir.join("main.tex");
    let source = fs::read_to_string(&root).unwrap();
    fs::write(
        &root,
        source.replace(r"\begin{document}", "\\nofiles\n\\begin{document}"),
    )
    .unwrap();
    fs::write(&section, r"See Section~\ref{restored}.").unwrap();
    assert!(compile().log.contains("undefined references"));

    fs::write(&root, source).unwrap();
    fs::write(&section, r"\label{first}First page.\newpage Second page.").unwrap();
    assert!(compile().log.contains("(2 pages,"));
    fs::write(
        &section,
        r"\label{first}First page.\ifnum\PreviousTotalPages>1\relax\newpage\fi Rest of document.",
    )
    .unwrap();
    let conditional = compile();
    assert_eq!(conditional.log.matches("This is pdfTeX").count(), 2);
    assert!(!conditional.log.contains("(2 pages,"));
    assert!(conditional.log.contains("(1 page,"));
}
