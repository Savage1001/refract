use crate::{
    Project,
    project_entries::{checked_project_directory, write_transfer},
    project_management::{has_one_link, is_link, read_project_metadata},
    valid_project_component,
};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    process::Command,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

mod bibliography;
mod build_cache;
mod chapters;
pub mod diagnostics;
mod live_preview;
pub(crate) mod process;
pub mod synctex;
#[cfg(test)]
mod tests;
mod toolchain;
mod workers;

use bibliography::{Backend, Bibliography};
use process::{ProcessOutput, run_process};
pub use toolchain::{LatexEngine, TexToolchain};

const SYNC_FILES: [&str; 4] = [
    "main.synctex.gz",
    "main.synctex",
    "main.synctex(busy)",
    "main.synctex.gz(busy)",
];
const BUILD_LOG_LIMIT: usize = 250_000;
/// Upper bound on bytes scanned for `\bibdata` in an aux file, matching the
/// 8 MiB recorder limit: a larger aux is not simple, and the scan stops there.
const AUX_SCAN_LIMIT: usize = 8 * 1024 * 1024;
// Bound the whole project's source scan separately from any one aux
// file. A multi-chapter book can contain much more prose than labels.
const PROJECT_SCAN_LIMIT: u64 = 16 * 1024 * 1024;
const THUMBNAIL_PDF_LIMIT: u64 = 64 * 1024 * 1024;
const IN_MEMORY_PDF_LIMIT: u64 = 128 * 1024 * 1024;
/// Snapshots larger than this are refused instead of being copied into a
/// preview file; the build output itself stays on disk for download.
const MAX_SNAPSHOT_PDF_BYTES: u64 = 512 * 1024 * 1024;
/// Hard bound on retained LaTeX passes in one build, including the first.
/// The loop stops earlier when rerun warnings clear or outputs stabilize.
const MAX_LATEX_PASSES: usize = 5;
const PASS_OUTPUTS: [&str; 4] = ["main.pdf", "main.log", "main.fls", "main.xdv"];
// Hyperref reads the previous outline before writing a replacement. Track
// it alongside the contents and figure lists for both warm passes and reruns.
const CONTENT_LISTS: [&str; 9] = [
    "main.toc",
    "main.lof",
    "main.lot",
    "main.out",
    "main.run.xml",
    // Beamer navigation and the lists of source code and algorithms
    // are generated from the aux file and can affect the next pass.
    "main.nav",
    "main.snm",
    "main.lol",
    "main.loa",
];

const DRAFT_WRAPPER: &str = r"\PassOptionsToPackage{draft}{graphics}
\PassOptionsToPackage{draft}{graphicx}
\newread\refractrootstream
\openin\refractrootstream=.refract-build/refract-internal/draft-root.txt
\begingroup\endlinechar=-1
\global\readline\refractrootstream to\refractroot
\endgroup
\closein\refractrootstream
\expandafter\input\expandafter{\refractroot}
";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BuildSettings {
    pub root_file: String,
    pub engine: LatexEngine,
    pub draft_mode: bool,
}

#[derive(Clone)]
pub struct BuildResult {
    pub arguments: Vec<OsString>,
    pub exit_code: Option<i32>,
    pub log: String,
    pub pdf: Option<PathBuf>,
    pub cached: bool,
    pub cancelled: bool,
}

impl Project {
    pub fn latex_engine(&self) -> io::Result<LatexEngine> {
        match &self.engine {
            Value::String(engine) => LatexEngine::parse(engine),
            Value::Null | Value::Bool(false) => Ok(LatexEngine::PdfLatex),
            _ => Err(invalid("Unsupported LaTeX engine in project settings")),
        }
    }

    pub fn draft_mode(&self) -> bool {
        self.draft_mode == Value::Bool(true)
    }
}

pub fn build_settings(projects_dir: &Path, project: &Project) -> io::Result<BuildSettings> {
    let dir = checked_project_directory(projects_dir, project)?;
    read_build_settings(&dir, project)
}

pub fn compile_project(
    projects_dir: &Path,
    project: &Project,
    toolchain: &TexToolchain,
    cancel: &AtomicBool,
    force: bool,
) -> io::Result<BuildResult> {
    compile_with_output(
        projects_dir,
        project,
        toolchain,
        cancel,
        force,
        run_process,
        |_, _, _| None,
    )
}

pub fn compile_project_with_preview(
    projects_dir: &Path,
    project: &Project,
    toolchain: &TexToolchain,
    cancel: &AtomicBool,
    force: bool,
) -> io::Result<(BuildResult, Option<io::Result<RetainedPdf>>)> {
    compile_with_preview(projects_dir, project, toolchain, cancel, force, run_process)
}

/// Release preview processes and their private project copies on app quit.
pub fn shutdown_live_previews() {
    live_preview::shutdown();
}

fn preview_directory(dir: &Path) -> io::Result<PathBuf> {
    let previews_root = dir
        .parent()
        .ok_or_else(|| invalid("Invalid preview staging directory"))?
        .join(".refract-previews");
    match fs::create_dir(&previews_root) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let previews_meta = fs::symlink_metadata(&previews_root)?;
    if !previews_meta.is_dir() || is_link(&previews_meta) {
        return Err(invalid("Invalid preview staging directory"));
    }
    Ok(previews_root)
}

/// Best-effort warmup. Never publish its PDF or fall back to a saved build.
pub fn prime_preview(
    projects: &Path,
    project: &Project,
    tools: &TexToolchain,
    source: &str,
    cancel: &AtomicBool,
) {
    if source.is_empty() || source.len() > 32 * 1024 * 1024 || live_preview::stopping() {
        return;
    }
    let Ok(dir) = checked_project_directory(projects, project) else {
        return;
    };
    let Ok(settings) = read_build_settings(&dir, project) else {
        return;
    };
    if settings.engine == LatexEngine::BloodTex
        && let Ok(parent) = preview_directory(&dir)
    {
        let _ = live_preview::compile(&dir, &parent, tools, &settings.root_file, source, cancel);
    }
}

/// Compile an isolated BloodTex preview from unsaved in-memory editor buffers
/// overlaid onto private copies or temporary hardlinks. Never writes to saved
/// project files, `.refract-build/main.pdf`, SyncTeX, or the build cache.
///
/// Stages under `<projects_dir>/.refract-previews/preview-*` (outside
/// `.refract-build` and outside `<project_dir>`) so hardlinks can never
/// trip `validate_build_directory`'s single-link check or expose sibling
/// `.refract-*` files via `../`.
pub fn compile_project_draft_preview(
    projects_dir: &Path,
    project: &Project,
    toolchain: &TexToolchain,
    overlay: &[(String, Arc<str>)],
    cancel: &AtomicBool,
) -> io::Result<Option<RetainedPdf>> {
    if live_preview::stopping() || cancel.load(Ordering::Relaxed) || overlay.is_empty() {
        return Ok(None);
    }
    let dir = checked_project_directory(projects_dir, project)?;
    let settings = read_build_settings(&dir, project)?;
    if settings.engine != LatexEngine::BloodTex {
        live_preview::forget(&dir);
        return Ok(None);
    }
    let mut normalized: Vec<(crate::ProjectFilePath, &Arc<str>)> =
        Vec::with_capacity(overlay.len());
    let mut overlaid = std::collections::HashSet::with_capacity(overlay.len());
    let mut index_by_key: std::collections::HashMap<String, usize> =
        std::collections::HashMap::with_capacity(overlay.len());
    let fold_case = cfg!(any(windows, target_os = "macos"));
    for (relative, content) in overlay {
        let checked = crate::ProjectFilePath::new(relative)
            .map_err(|_| invalid("Invalid preview file path"))?;
        if checked.is_root() {
            return Err(invalid("Invalid preview file path"));
        }
        let key = if fold_case {
            checked.as_str().to_lowercase()
        } else {
            checked.as_str().to_owned()
        };
        if let Some(&existing) = index_by_key.get(&key) {
            normalized[existing] = (checked, content);
        } else {
            index_by_key.insert(key.clone(), normalized.len());
            overlaid.insert(key);
            normalized.push((checked, content));
        }
    }
    // Derive previews_root from the canonical project directory parent so
    // `stage.path()` is canonical (required by `snapshot_without_digest`) and
    // stays on the same volume for hardlinks.
    let previews_root = preview_directory(&dir)?;
    if let [(path, text)] = normalized.as_slice()
        && path.as_str() == settings.root_file
        && !text.is_empty()
        && text.len() <= 32 * 1024 * 1024
        && let Ok(pdf) =
            live_preview::compile(&dir, &previews_root, toolchain, path.as_str(), text, cancel)
    {
        return Ok(pdf);
    }
    if live_preview::stopping() || cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }
    let stage = tempfile::Builder::new()
        .prefix("preview-")
        .tempdir_in(&previews_root)?;
    let run = (|| -> io::Result<Option<RetainedPdf>> {
        let mut links = Vec::new();
        let overlaid_dirs: std::collections::HashSet<&str> = overlaid
            .iter()
            .map(|path| path.rsplit_once('/').map_or("", |(dir, _)| dir))
            .collect();
        stage_project_tree(
            &dir,
            stage.path(),
            Some(""),
            0,
            &overlaid,
            &overlaid_dirs,
            &mut links,
            None,
            cancel,
        )?;
        if !cancel.load(Ordering::Relaxed) && !links.is_empty() {
            workers::verify_files(&links, |(src, dst)| {
                if live_preview::stopping() || cancel.load(Ordering::Relaxed) {
                    return Ok(());
                }
                match fs::hard_link(src, dst) {
                    Ok(()) => Ok(()),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                    Err(error) => Err(error),
                }
            })?;
        }
        if live_preview::stopping() || cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        for (checked, content) in normalized {
            let dest = stage
                .path()
                .join(checked.as_str().split('/').collect::<PathBuf>());
            let create = || File::options().write(true).create_new(true).open(&dest);
            let mut file = match create() {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    if let Some(parent) = dest.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    create()?
                }
                Err(error) => return Err(error),
            };
            file.write_all(content.as_bytes())?;
        }
        let output = stage.path().join(".refract-build");
        fs::create_dir(&output)?;
        let mut preview = None;
        let mut capture = |path: &Path, streamed: Option<Vec<u8>>| {
            if let Some(bytes) = streamed {
                preview = Some(RetainedPdf::Bytes(Arc::new(bytes)));
                return;
            }
            // Draft previews never record a build-cache digest, so skip hashing
            // the PDF bytes on the critical path to first paint.
            if let Ok((pdf, _)) = snapshot_without_digest(path, cancel) {
                preview = Some(pdf);
            }
        };
        if live_preview::stopping() {
            return Ok(None);
        }
        let result = build_bloodtex(
            stage.path(),
            &output,
            toolchain,
            &settings,
            cancel,
            false,
            &mut |path, _, streamed| {
                capture(path, streamed);
                None
            },
        )?;
        Ok(preview.filter(|_| {
            !result.cancelled && !cancel.load(Ordering::Relaxed) && result.exit_code == Some(0)
        }))
    })();
    cleanup_stage(stage, &previews_root);
    run
}

/// Remove staged hardlinks and build outputs synchronously, unlinking files
/// in parallel across `workers::pool()` before dropping the empty directories.
fn cleanup_stage(stage: tempfile::TempDir, previews_root: &Path) {
    let mut files = Vec::new();
    let mut dirs = Vec::new();
    let mut stack = vec![stage.path().to_owned()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let meta = entry.metadata();
            let is_real_dir = meta
                .as_ref()
                .map(|m| !is_link(m) && m.is_dir())
                .unwrap_or(false);
            let is_link_dir = meta
                .as_ref()
                .map(|m| is_link(m) && m.is_dir())
                .unwrap_or(false);
            if is_real_dir {
                dirs.push(path.clone());
                stack.push(path);
            } else if is_link_dir {
                dirs.push(path);
            } else {
                files.push(path);
            }
        }
    }
    let _ = workers::verify_files(&files, |path| {
        for attempt in 0..4 {
            match fs::remove_file(path) {
                Ok(()) => break,
                Err(error)
                    if attempt < 3
                        && cfg!(windows)
                        && matches!(error.raw_os_error(), Some(32 | 33)) =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
        Ok(())
    });
    for dir in dirs.into_iter().rev() {
        let _ = fs::remove_dir(dir);
    }
    drop(stage);
    let _ = fs::remove_dir(previews_root);
}

#[allow(clippy::too_many_arguments)]
fn stage_project_tree(
    source_root: &Path,
    stage_root: &Path,
    prefix: Option<&str>,
    depth: usize,
    overlaid: &std::collections::HashSet<String>,
    overlaid_dirs: &std::collections::HashSet<&str>,
    links: &mut Vec<(PathBuf, PathBuf)>,
    mut directories: Option<&mut Vec<PathBuf>>,
    cancel: &AtomicBool,
) -> io::Result<()> {
    if depth >= crate::MAX_PROJECT_FILE_DEPTH {
        return Ok(());
    }
    let entries = match fs::read_dir(source_root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let fold_case = cfg!(any(windows, target_os = "macos"));
    let dir_has_overlay = prefix.is_some_and(|p| {
        let prefix_key = if fold_case {
            p.to_lowercase()
        } else {
            p.to_owned()
        };
        overlaid_dirs.contains(prefix_key.as_str())
    });
    for entry in entries {
        if cancel.load(Ordering::Relaxed) {
            return Ok(());
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let name = entry.file_name();
        let name_str = name.to_str();
        // Skip all `.refract*` reserved files/dirs (including chat,
        // attachments, trash, and temp atomic-save files) at every level.
        if name_str.is_some_and(crate::ProjectFilePath::is_refract_reserved) {
            continue;
        }
        let src_path = entry.path();
        // `entry.metadata()` reuses WIN32_FIND_DATA from FindNextFileW on
        // Windows (no extra open/stat syscall per file) while preserving
        // full reparse-point attributes for `is_link`.
        let meta = match entry.metadata() {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if is_link(&meta) {
            continue;
        }
        let dst_path = stage_root.join(&name);
        if meta.is_dir() {
            let next_prefix = match (prefix, name_str) {
                (Some(""), Some(s)) => Some(s.to_owned()),
                (Some(p), Some(s)) => Some(format!("{p}/{s}")),
                _ => None,
            };
            if let Some(dirs) = directories.as_mut() {
                dirs.push(dst_path.clone());
            } else {
                fs::create_dir(&dst_path)?;
            }
            stage_project_tree(
                &src_path,
                &dst_path,
                next_prefix.as_deref(),
                depth + 1,
                overlaid,
                overlaid_dirs,
                links,
                directories.as_deref_mut(),
                cancel,
            )?;
        } else if meta.is_file() {
            let is_overlaid = dir_has_overlay
                && match (prefix, name_str) {
                    (Some(p), Some(s)) => {
                        let rel = if p.is_empty() {
                            s.to_owned()
                        } else {
                            format!("{p}/{s}")
                        };
                        let key = if fold_case { rel.to_lowercase() } else { rel };
                        overlaid.contains(&key)
                    }
                    _ => false,
                };
            if !is_overlaid {
                links.push((src_path, dst_path));
            }
        }
    }
    Ok(())
}

fn compile_with_preview(
    projects_dir: &Path,
    project: &Project,
    toolchain: &TexToolchain,
    cancel: &AtomicBool,
    force: bool,
    runner: impl FnMut(Command, &AtomicBool) -> io::Result<ProcessOutput>,
) -> io::Result<(BuildResult, Option<io::Result<RetainedPdf>>)> {
    let mut preview = None;
    let build = compile_with_output(
        projects_dir,
        project,
        toolchain,
        cancel,
        force,
        runner,
        |path, expected, streamed| {
            if let Some(bytes) = streamed {
                preview = Some(Ok(RetainedPdf::Bytes(Arc::new(bytes))));
                return None;
            }
            preview = None;
            if let Some(held) = expected.and_then(|hash| build_cache::open_preview(path, hash)) {
                // No new snapshot, so no digest of the current output.
                // try_reuse must still hash the entire file under the lock.
                preview = Some(Ok(held));
                return None;
            }
            let snapshot = snapshot_with_digest(path, cancel);
            let digest = snapshot.as_ref().ok().map(|(pdf, digest)| {
                build_cache::remember_preview(path, *digest, pdf);
                *digest
            });
            preview = Some(snapshot.map(|(pdf, _)| pdf));
            digest
        },
    )?;
    // A candidate snapshot can fail cache verification. Never publish it
    // if the following rebuild failed or was cancelled.
    let preview = preview.filter(|_| build.pdf.is_some());
    Ok((build, preview))
}

fn compile_with_output(
    projects_dir: &Path,
    project: &Project,
    toolchain: &TexToolchain,
    cancel: &AtomicBool,
    force: bool,
    runner: impl FnMut(Command, &AtomicBool) -> io::Result<ProcessOutput>,
    capture: impl FnMut(&Path, Option<[u8; 32]>, Option<Vec<u8>>) -> Option<[u8; 32]>,
) -> io::Result<BuildResult> {
    if cancel.load(Ordering::Relaxed) {
        return Ok(cancelled_build());
    }
    let dir = checked_project_directory(projects_dir, project)?;
    let settings = read_build_settings(&dir, project)?;
    build(&dir, &settings, toolchain, cancel, force, runner, capture)
}

pub fn save_compiled_pdf(source: &Path, destination: &Path) -> io::Result<()> {
    // A compiled PDF lives in the project's build directory, which a running
    // build holds exclusively. Take the same lock before reading the live
    // file so a rebuild cannot replace it halfway through the copy. A
    // source outside a build directory is not a live build output.
    let _lock = match source.parent().and_then(|parent| parent.file_name()) {
        Some(name) if name == ".refract-build" => {
            Some(lock_build_directory(source.parent().unwrap())?)
        }
        _ => None,
    };
    let mut pdf = build_file(source)?;
    let mut header = [0; 5];
    if pdf.read_exact(&mut header).is_err() || &header != b"%PDF-" {
        return Err(invalid("Invalid PDF data"));
    }
    // The picker can only confirm replacement for the path it returned.
    let add_extension = destination.extension().is_none() && destination.file_name().is_some();
    let destination = if add_extension {
        std::borrow::Cow::Owned(destination.with_extension("pdf"))
    } else {
        std::borrow::Cow::Borrowed(destination)
    };
    write_transfer(&destination, !add_extension, |file| {
        file.write_all(&header)?;
        io::copy(&mut pdf, file)?;
        Ok(())
    })
}

#[derive(Debug)]
pub enum RetainedPdf {
    Bytes(Arc<Vec<u8>>),
    File(Arc<PreviewFile>),
}

#[cfg(any(feature = "portable-pdf", feature = "pdf-links", feature = "pdf-text"))]
impl RetainedPdf {
    pub fn pdf_data(&self) -> io::Result<hayro_syntax::PdfData> {
        match self {
            Self::Bytes(bytes) => Ok(bytes.clone().into()),
            Self::File(file) => Ok(Arc::new(file.map()?).into()),
        }
    }
}

impl RetainedPdf {
    /// Whether two snapshots hold exactly the same bytes. Lets the preview
    /// keep its parsed layout and rendered pages when a rebuild (for
    /// example a cache hit) produces an unchanged PDF. File snapshots
    /// compare the digest taken while copying instead of rereading them.
    #[doc(hidden)]
    pub fn same_content(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Bytes(left), Self::Bytes(right)) => {
                Arc::ptr_eq(left, right) || left.as_slice() == right.as_slice()
            }
            (Self::File(left), Self::File(right)) => {
                left.len == right.len && left.digest == right.digest
            }
            (Self::Bytes(bytes), Self::File(file)) | (Self::File(file), Self::Bytes(bytes)) => {
                bytes.len() as u64 == file.len && *blake3::hash(bytes).as_bytes() == file.digest
            }
        }
    }
}

/// An app-owned snapshot of a PDF that is too large to keep in the heap.
#[derive(Debug)]
pub struct PreviewFile {
    // Keep the snapshot open even in builds without PDF mapping, and release
    // the handle before TempPath attempts to remove the snapshot on Windows.
    #[cfg_attr(
        not(any(feature = "portable-pdf", feature = "pdf-links", feature = "pdf-text")),
        allow(dead_code)
    )]
    file: File,
    len: u64,
    digest: [u8; 32],
    #[cfg(windows)]
    path: tempfile::TempPath,
}

impl PreviewFile {
    #[cfg(windows)]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[cfg(any(feature = "portable-pdf", feature = "pdf-links", feature = "pdf-text"))]
    fn map(self: &Arc<Self>) -> io::Result<MappedPreview> {
        // Unix keeps an anonymous file with no public writable handles. Windows holds
        // a read-only file handle that denies concurrent writes and deletion.
        let bytes = unsafe { memmap2::Mmap::map(&self.file) }?;
        Ok(MappedPreview {
            bytes,
            _file: self.clone(),
        })
    }
}

#[cfg(any(feature = "portable-pdf", feature = "pdf-links", feature = "pdf-text"))]
struct MappedPreview {
    // Unmap before releasing the backing file and its immutability guarantee.
    bytes: memmap2::Mmap,
    _file: Arc<PreviewFile>,
}

#[cfg(any(feature = "portable-pdf", feature = "pdf-links", feature = "pdf-text"))]
impl AsRef<[u8]> for MappedPreview {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

/// Snapshot this project's compiled output independently of the next build.
pub fn retain_compiled_pdf(
    projects_dir: &Path,
    project: &Project,
    cancel: &AtomicBool,
) -> io::Result<RetainedPdf> {
    let project_dir = checked_project_directory(projects_dir, project)?;
    let output = project_dir.join(".refract-build");
    let _lock = lock_build_directory(&output)?;
    retain_pdf_at(&output.join("main.pdf"), cancel)
}

fn retain_pdf_at(path: &Path, cancel: &AtomicBool) -> io::Result<RetainedPdf> {
    snapshot_with_digest(path, cancel).map(|(pdf, _)| pdf)
}

fn snapshot_with_digest(path: &Path, cancel: &AtomicBool) -> io::Result<(RetainedPdf, [u8; 32])> {
    if path.canonicalize()? != path {
        return Err(invalid("Invalid compiled PDF path"));
    }
    snapshot_pdf_mode(build_file(path)?, IN_MEMORY_PDF_LIMIT, cancel, true)
}

fn snapshot_without_digest(
    path: &Path,
    cancel: &AtomicBool,
) -> io::Result<(RetainedPdf, [u8; 32])> {
    if path.canonicalize()? != path {
        return Err(invalid("Invalid compiled PDF path"));
    }
    snapshot_pdf_mode(build_file(path)?, IN_MEMORY_PDF_LIMIT, cancel, false)
}

#[cfg(any(test, feature = "ui-tests"))]
fn snapshot_pdf(
    file: File,
    memory_limit: u64,
    cancel: &AtomicBool,
) -> io::Result<(RetainedPdf, [u8; 32])> {
    snapshot_pdf_mode(file, memory_limit, cancel, true)
}

fn snapshot_pdf_mode(
    mut file: File,
    memory_limit: u64,
    cancel: &AtomicBool,
    compute_digest: bool,
) -> io::Result<(RetainedPdf, [u8; 32])> {
    check_preview_cancel(cancel)?;
    let length = file.metadata()?.len();
    if length > MAX_SNAPSHOT_PDF_BYTES {
        return Err(invalid("The compiled PDF is too large to preview"));
    }
    let mut header = [0; 5];
    if file.read_exact(&mut header).is_err() || &header != b"%PDF-" {
        return Err(invalid("Invalid PDF data"));
    }
    if length < header.len() as u64 {
        return Err(invalid("Invalid PDF data"));
    }
    if length <= memory_limit {
        // Read straight into the retained allocation. Keep reads bounded
        // so an edit can still interrupt a large snapshot.
        let mut bytes = Vec::with_capacity(length as usize);
        bytes.extend_from_slice(&header);
        while bytes.len() < length as usize {
            check_preview_cancel(cancel)?;
            let count = (length as usize - bytes.len()).min(1024 * 1024);
            if (&mut file).take(count as u64).read_to_end(&mut bytes)? != count {
                return Err(invalid("The compiled PDF was truncated"));
            }
        }
        let digest = if compute_digest {
            let mut hash = blake3::Hasher::new();
            for block in bytes.chunks(16 * 1024 * 1024) {
                check_preview_cancel(cancel)?;
                workers::update_hash(&mut hash, block);
            }
            finish_output_hash(&file, length, hash, cancel)?
        } else {
            check_preview_cancel(cancel)?;
            if file.metadata()?.len() != length {
                return Err(invalid("The build output changed during verification"));
            }
            [0; 32]
        };
        return Ok((RetainedPdf::Bytes(Arc::new(bytes)), digest));
    }

    let mut copy = |snapshot: &mut dyn Write| {
        copy_and_hash_output(&mut file, length, &header, snapshot, cancel)
    };
    // Windows' PDF renderer reopens by name. Retain the cleanup guard for
    // the entire lifetime of the preview and any render work in flight.
    #[cfg(windows)]
    let snapshot = {
        let mut snapshot = tempfile::Builder::new()
            .prefix("refract-pdf-")
            .suffix(".pdf")
            .tempfile()?;
        let digest = copy(&mut snapshot)?;
        let path = snapshot.into_temp_path();
        PreviewFile {
            file: open_preview_read_only(&path)?,
            len: length,
            digest,
            path,
        }
    };
    #[cfg(not(windows))]
    let snapshot = {
        let mut file = tempfile::tempfile()?;
        let digest = copy(&mut file)?;
        PreviewFile {
            file,
            len: length,
            digest,
        }
    };
    let digest = snapshot.digest;
    Ok((RetainedPdf::File(Arc::new(snapshot)), digest))
}

#[cfg(windows)]
fn open_preview_read_only(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ};

    let file = File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || is_link(&metadata) || !has_one_link(&file)? {
        return Err(invalid("Invalid preview snapshot"));
    }
    Ok(file)
}

/// Create an actual file-backed preview from a small test fixture.
#[cfg(any(test, feature = "ui-tests"))]
#[doc(hidden)]
pub fn disk_pdf_fixture(bytes: &[u8]) -> io::Result<RetainedPdf> {
    use std::io::Seek;

    let mut file = tempfile::tempfile()?;
    file.write_all(bytes)?;
    file.rewind()?;
    snapshot_pdf(file, 0, &AtomicBool::new(false)).map(|(pdf, _)| pdf)
}

// File-backed snapshots and cache verification stream the same bounded
// windows. Include any bytes already consumed to validate the PDF header.
fn copy_and_hash_output(
    file: &mut File,
    length: u64,
    prefix: &[u8],
    destination: &mut dyn Write,
    cancel: &AtomicBool,
) -> io::Result<[u8; 32]> {
    let mut input = prefix.chain(&mut *file);
    let mut remaining = length;
    let mut hash = blake3::Hasher::new();
    let mut buffer = vec![0; length.min(4 * 1024 * 1024) as usize];
    while remaining > 0 {
        check_preview_cancel(cancel)?;
        let count = remaining.min(buffer.len() as u64) as usize;
        let block = &mut buffer[..count];
        input.read_exact(block)?;
        check_preview_cancel(cancel)?;
        destination.write_all(block)?;
        workers::update_hash(&mut hash, block);
        remaining -= count as u64;
    }
    finish_output_hash(file, length, hash, cancel)
}

fn finish_output_hash(
    file: &File,
    length: u64,
    hash: blake3::Hasher,
    cancel: &AtomicBool,
) -> io::Result<[u8; 32]> {
    check_preview_cancel(cancel)?;
    if file.metadata()?.len() != length {
        return Err(invalid("The build output changed during verification"));
    }
    Ok(*hash.finalize().as_bytes())
}

fn check_preview_cancel(cancel: &AtomicBool) -> io::Result<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "PDF preview was cancelled",
        ));
    }
    Ok(())
}

pub fn compiled_pdf_for_thumbnail(
    projects_dir: &Path,
    project: &Project,
) -> io::Result<Option<Vec<u8>>> {
    let directory = checked_project_directory(projects_dir, project)?.join(".refract-build");
    let info = match directory.symlink_metadata() {
        Ok(info) => info,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !info.is_dir() || is_link(&info) {
        return Err(invalid("Invalid compilation directory"));
    }
    // Hold the build lock while reading so the thumbnail never captures a
    // PDF a running build is replacing. Callers fall back to any existing
    // thumbnail when the lock is unavailable.
    let _lock = lock_build_directory(&directory)?;
    let file = match build_file(&directory.join("main.pdf")) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if file.metadata()?.len() > THUMBNAIL_PDF_LIMIT {
        return Err(invalid(
            "The compiled PDF is too large for a library thumbnail",
        ));
    }
    let mut bytes = Vec::new();
    file.take(THUMBNAIL_PDF_LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > THUMBNAIL_PDF_LIMIT || !bytes.starts_with(b"%PDF-") {
        return Err(invalid("Invalid thumbnail PDF data"));
    }
    Ok(Some(bytes))
}

fn read_build_settings(dir: &Path, project: &Project) -> io::Result<BuildSettings> {
    let metadata = read_project_metadata(dir, &dir.join(".refract.json"))?;
    let current: Project = serde_json::from_slice(&metadata)?;
    if current.id != project.id {
        return Err(invalid("Project metadata changed"));
    }
    let root_file = current
        .root_path()
        .filter(|path| !path.is_root())
        .map(|path| path.to_string())
        .ok_or_else(|| invalid("Invalid LaTeX root file"))?;
    Ok(BuildSettings {
        root_file,
        engine: current.latex_engine()?,
        draft_mode: current.draft_mode(),
    })
}

fn build(
    dir: &Path,
    settings: &BuildSettings,
    toolchain: &TexToolchain,
    cancel: &AtomicBool,
    force: bool,
    mut runner: impl FnMut(Command, &AtomicBool) -> io::Result<ProcessOutput>,
    mut capture: impl FnMut(&Path, Option<[u8; 32]>, Option<Vec<u8>>) -> Option<[u8; 32]>,
) -> io::Result<BuildResult> {
    if cancel.load(Ordering::Relaxed) {
        return Ok(cancelled_build());
    }
    let root = validate_input(dir, &settings.root_file)?;
    let output = dir.join(".refract-build");
    match fs::create_dir(&output) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let _lock = lock_build_directory(&output)?;
    validate_build_directory(&output)?;
    if cancel.load(Ordering::Relaxed) {
        return Ok(cancelled_build());
    }
    if settings.engine == LatexEngine::BloodTex {
        build_cache::forget(&output);
        return build_bloodtex(
            dir,
            &output,
            toolchain,
            settings,
            cancel,
            true,
            &mut capture,
        );
    }
    let key = build_cache::build_key(dir, settings, toolchain, cancel);
    if !force
        && let Some(key) = &key
        && let Some(result) =
            build_cache::try_reuse(dir, &output, key, cancel, &mut |path, hash| {
                capture(path, hash, None)
            })
    {
        return Ok(result);
    }
    let previous = build_cache::take(dir);
    let (mut start, mut backup) = previous
        .as_ref()
        .zip(key.as_ref())
        .and_then(|(previous, key)| previous.reusable_aux(dir, &output, key, cancel))
        .unwrap_or_default();
    start.layout = key.as_ref().and_then(|key| key.layout_hint(dir, cancel));
    if cancel.load(Ordering::Relaxed) {
        // Validation has not touched any outputs. The superseding edit
        // can still check these references under the same build lock.
        if let Some(previous) = previous {
            build_cache::remember(dir, previous);
        }
        return Ok(cancelled_build());
    }
    build_cache::forget(&output);
    let mut run = |start| {
        clear_build_outputs(&output, start)?;
        execute_build(
            dir,
            &output,
            &root,
            settings,
            toolchain,
            cancel,
            start,
            &mut runner,
        )
        .inspect_err(|_| {
            // A sharing violation during cleanup must not mask a step error.
            let _ = remove_outputs(
                &output,
                SYNC_FILES.into_iter().chain(["main.pdf", "main.xdv"]),
            );
        })
    };
    let (mut result, mut references) = run(start)?;
    let mut can_restore = start.previous.is_some() && start.refresh.is_none();
    if (start.previous.is_some() || start.preliminary() || start.plain_sync(settings.engine))
        && result.pdf.is_none()
        && !cancel.load(Ordering::Relaxed)
    {
        // A speculative pass may fail on old aux commands, an unsupported
        // engine flag or a document that branches on the output mode.
        can_restore = can_restore
            && result.exit_code.is_some_and(|code| code != 0)
            && backup.prepare_for_retry(&output, start);
        (result, references) = run(Start::default())?;
    }
    if let Some(path) = result.pdf.as_deref() {
        let digest = capture(path, None, None);
        let recorded = key.and_then(|key| {
            build_cache::record(dir, &output, key, &result, cancel, digest, references)
        });
        let cancelled = cancel.load(Ordering::Relaxed);
        if let Some(current) = recorded {
            build_cache::remember(dir, current);
        } else if cancelled
            && can_restore
            && let Some(previous) = previous
        {
            // A new edit can arrive while we copy the PDF or verify its
            // dependencies. Leave the completed files alone. Reuse the
            // old evidence only if the next edit verifies them again.
            build_cache::remember(dir, previous);
        }
        if cancelled {
            return Ok(cancelled_build());
        }
    } else {
        remove_outputs(
            &output,
            SYNC_FILES.into_iter().chain(["main.pdf", "main.xdv"]),
        )?;
        if cancel.load(Ordering::Relaxed) {
            result.cancelled = true;
            result.exit_code = None;
        }
        // Typing can stop the engine just after it truncates main.aux.
        // A syntax error can also fail both the warm and clean attempts.
        // Keep the clean diagnostic, and require the next edit to validate
        // the tools, references and bibliography again under the build lock.
        if can_restore
            && (result.cancelled || result.exit_code.is_some_and(|code| code != 0))
            && let Some(previous) = previous
            && backup.restore(&output).is_ok()
        {
            build_cache::remember(dir, previous);
        }
    }
    Ok(result)
}

#[cfg(test)]
use crate::updates::bloodtex::BUNDLED_VERSION as BLOODTEX_VERSION;

enum StreamedPdf {
    Memory(Vec<u8>),
    Large(tempfile::NamedTempFile),
}

fn read_bloodtex_pdf(
    mut reader: impl Read,
    output: &Path,
    memory_limit: u64,
) -> io::Result<StreamedPdf> {
    let mut bytes = Vec::new();
    reader
        .by_ref()
        .take(memory_limit + 1)
        .read_to_end(&mut bytes)?;
    if !bytes.starts_with(b"%PDF-") {
        return Err(invalid("BloodTex did not return a PDF"));
    }
    if bytes.len() as u64 <= memory_limit {
        return Ok(StreamedPdf::Memory(bytes));
    }
    // Preserve file-backed previews for large PDFs. Drain overflow so the
    // compiler can exit and its diagnostic reader can finish.
    let mut file = tempfile::NamedTempFile::new_in(output)?;
    file.write_all(&bytes)?;
    let remaining = MAX_SNAPSHOT_PDF_BYTES.saturating_sub(bytes.len() as u64);
    drop(bytes);
    if io::copy(&mut reader.by_ref().take(remaining + 1), &mut file)? > remaining {
        io::copy(&mut reader, &mut io::sink())?;
        return Err(invalid("The compiled PDF is too large to preview"));
    }
    Ok(StreamedPdf::Large(file))
}

fn build_bloodtex(
    dir: &Path,
    output: &Path,
    toolchain: &TexToolchain,
    settings: &BuildSettings,
    cancel: &AtomicBool,
    persist_pdf: bool,
    capture: &mut impl FnMut(&Path, Option<[u8; 32]>, Option<Vec<u8>>) -> Option<[u8; 32]>,
) -> io::Result<BuildResult> {
    let executable = toolchain.bloodtex()?;
    clear_build_outputs(output, Start::default())?;
    let relative: PathBuf = settings.root_file.split('/').collect();
    let pdf = output.join("main.pdf");
    let mut arguments = vec![relative.into_os_string()];
    if !persist_pdf {
        // Only saved builds publish source navigation data.
        arguments.push(OsString::from("-synctex=0"));
    }
    arguments.push(OsString::from("-o"));
    arguments.push(tool_path(&pdf).as_os_str().to_owned());
    let mut command = Command::new(tool_path(&executable.path));
    command.current_dir(tool_path(dir)).args(&arguments);
    command.env("REFRACT_PDF_STDOUT", "1");
    let (output_result, stream) = process::run_pdf(command, cancel, |reader| {
        read_bloodtex_pdf(reader, output, IN_MEMORY_PDF_LIMIT)
    })?;
    let cancelled = cancel.load(Ordering::Relaxed);
    let mut log = output_result.log;
    if settings.draft_mode {
        log.push_str("\nDraft mode is not available with BloodTex; compiled normally.");
    }
    if cancelled {
        log.push_str("\nCompilation cancelled.");
    }
    let mut result = BuildResult {
        arguments,
        exit_code: if cancelled { None } else { output_result.code },
        log,
        pdf: None,
        cached: false,
        cancelled,
    };
    let cleanup = SYNC_FILES.into_iter().chain(["main.pdf"]);
    if cancelled {
        remove_outputs(output, cleanup)?;
        return Ok(result);
    }
    if result.exit_code == Some(0) {
        // Publish only after successful completion, including SyncTeX.
        // Persist the download under the build lock without reopening it.
        let streamed = match stream {
            Ok(streamed) => streamed,
            Err(error) => {
                remove_outputs(output, cleanup)?;
                return Err(error);
            }
        };
        let (memory, wrote_pdf) = match streamed {
            StreamedPdf::Memory(bytes) => {
                if persist_pdf {
                    let mut file = File::options().write(true).create_new(true).open(&pdf)?;
                    if let Err(error) = file.write_all(&bytes) {
                        drop(file);
                        remove_outputs(output, cleanup)?;
                        return Err(error);
                    }
                }
                (Some(bytes), persist_pdf)
            }
            StreamedPdf::Large(file) => {
                file.persist_noclobber(&pdf).map_err(|error| error.error)?;
                (None, true)
            }
        };
        if wrote_pdf {
            result.pdf = Some(pdf.clone());
        }
        capture(&pdf, None, memory);
        if persist_pdf && cancel.load(Ordering::Relaxed) {
            return Ok(cancelled_build());
        }
    } else {
        remove_outputs(output, cleanup)?;
    }
    Ok(result)
}

#[derive(Clone, Copy)]
struct WarmStart {
    references: ReferenceFiles,
    bibliography: Option<Bibliography>,
    outline: Option<blake3::Hash>,
}

// A stable edit and a pass checked during map compression can both
// supply verified references. Only a further pass changes that evidence.
enum ReferenceState {
    Verified(WarmStart),
    Inspect {
        bibliography: Option<Bibliography>,
        outline: Option<blake3::Hash>,
    },
}

#[derive(Clone, Copy)]
struct LayoutHint {
    multiple_passes: bool,
    long_text: bool,
    outline: blake3::Hash,
}

#[derive(Clone, Copy, Default)]
struct Start {
    previous: Option<WarmStart>,
    refresh: Option<bibliography::InputHashes>,
    layout: Option<LayoutHint>,
}

impl Start {
    fn plain_sync(self, engine: LatexEngine) -> bool {
        engine == LatexEngine::PdfLatex && self.layout.is_some_and(|hint| hint.long_text)
    }

    // A scheduling hint can avoid an expensive discarded PDF. It never
    // proves convergence or decides whether to reuse a bibliography.
    fn preliminary(self) -> bool {
        let Some(layout) = self.layout else {
            return false;
        };
        match self.previous {
            None => layout.multiple_passes,
            Some(last) => last
                .outline
                .is_some_and(|outline| outline != layout.outline),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Pass {
    Full,
    ReferencesOnly,
}

// The build paths, toolchain, cancellation flag, and test runner are all
// independent inputs; grouping them would only obscure the call sites.
#[allow(clippy::too_many_arguments)]
fn execute_build(
    dir: &Path,
    output: &Path,
    root: &Path,
    settings: &BuildSettings,
    toolchain: &TexToolchain,
    cancel: &AtomicBool,
    start: Start,
    runner: impl FnMut(Command, &AtomicBool) -> io::Result<ProcessOutput>,
) -> io::Result<(BuildResult, Option<ReferenceState>)> {
    // The draft wrapper reads the root path back through \input, where
    // TeX-special characters in a file name (%{}#) would be tokenized
    // instead of naming the file. Fall back to a plain build for such
    // names rather than escaping paths \readline cannot represent.
    let draft_mode = settings.draft_mode && draft_root_is_safe(root);
    let input = if draft_mode {
        write_draft_wrapper(output, root)?;
        "./.refract-build/refract-internal/draft.tex".to_owned()
    } else {
        format!("./{}", settings.root_file)
    };
    // pdfTeX's serial gzip step can dominate even a single pass on long prose.
    let plain_sync = start.plain_sync(settings.engine);
    let mut arguments: Vec<OsString> = [
        "-interaction=nonstopmode",
        "-halt-on-error",
        "-file-line-error",
        "-no-shell-escape",
        "-recorder",
        if plain_sync {
            "-synctex=-1"
        } else {
            "-synctex=1"
        },
        "-jobname=main",
    ]
    .into_iter()
    .map(OsString::from)
    .collect();
    let mut output_arg = OsString::from("-output-directory=");
    output_arg.push(tool_path(output));
    arguments.push(output_arg);
    arguments.push(input.into());
    let environment = BuildEnvironment::new(dir, output, toolchain, settings.engine)?;
    let mut build = BuildExecution {
        environment,
        toolchain,
        cancel,
        plain_sync,
        checked_pass: None,
        runner,
        result: BuildResult {
            arguments,
            exit_code: None,
            log: String::new(),
            pdf: None,
            cached: false,
            cancelled: false,
        },
        last_step_log: String::new(),
    };
    let mut preliminary = start.preliminary();
    let mut previous = start.previous;
    if let Some(previous) = &mut previous {
        // Drop any leftover list files (for instance a stale main.out from an
        // older build) that were not verified as part of this warm start.
        remove_untracked_lists(output, previous.references.lists)?;
        // Only database bytes changed. Feed the verified request directly
        // to the tool, then require LaTeX to regenerate the request and
        // actually read the new .bbl before accepting the result.
        if let (Some(inputs), Some(bib)) = (start.refresh, previous.bibliography) {
            if !build.bibliography(dir, output, bib.backend)? {
                return Ok((build.result, None));
            }
            remove_outputs(output, ["main.bcf"])?;
            let Some(updated) = Bibliography::capture(output, bib.backend, inputs) else {
                return Ok((build.result, None));
            };
            // biblatex records the .bbl checksum in the aux file. When it
            // changes, use a layout pass to update it on large documents.
            preliminary |= start.layout.is_some() && bib.biber_output_changed(updated);
            previous.bibliography = Some(updated);
        }
    }
    let initial = if preliminary {
        Pass::ReferencesOnly
    } else {
        Pass::Full
    };
    if !build.latex(dir, output, settings.engine, initial)? {
        return Ok((build.result, None));
    }
    let aux = inspect_aux(&output.join("main.aux"))?;
    let backend = if output.join("main.bcf").try_exists()? {
        Some(Backend::Biber)
    } else if aux.bibliography {
        Some(Backend::Bibtex)
    } else {
        None
    };
    let retained_bibliography = previous.and_then(|start| start.bibliography);
    let warm = previous.and_then(|previous| {
        let pass = build.verified_pass(dir, output, settings.engine)?;
        if let Some(bib) = retained_bibliography
            && (backend != Some(bib.backend) || pass.backend != backend || !pass.read_aux)
        {
            return None;
        }
        Some((previous.references, pass))
    });
    if previous.is_some() && warm.is_none() {
        return Ok((build.result, None));
    }
    // For a stable edit, the same aux files establish convergence and
    // supply BibTeX's control records. Check the bibliography separately
    // even if the reference files match, since a database may have changed.
    let warm_lists = warm.as_ref().map(|(_, pass)| pass.lists);
    let mut bibtex = retained_bibliography
        .filter(|bib| bib.backend == Backend::Bibtex)
        .map(|_| String::new());
    let settled = !preliminary
        && (backend.is_none() || retained_bibliography.is_some())
        && (aux.single_pass_candidate || warm.is_some())
        && build.first_pass_complete(dir, output, settings.engine, warm, bibtex.as_mut());
    // A new citation changes the bibliography request, but LaTeX already
    // wrote the new control file. Feed it directly to the same backend.
    // The final pass must confirm the new request, even on a warm start.
    let mut bibliography = retained_bibliography.filter(|bib| {
        !requests_bibliography(&build.last_step_log)
            && bib.matches(
                dir,
                output,
                toolchain,
                settings.engine,
                if settled { bibtex } else { None },
                cancel,
            )
    });
    let run_tool = backend.filter(|_| bibliography.is_none());
    if let Some(backend) = run_tool {
        let inputs = backend
            .inputs(dir, output, toolchain, settings.engine, None, cancel)
            .map(|(inputs, _)| inputs);
        if (preliminary || retained_bibliography.is_some()) && inputs.is_none() {
            return Ok((build.result, None));
        }
        if retained_bibliography.is_some() {
            remove_outputs(output, ["main.bbl"])?;
        }
        if !build.bibliography(dir, output, backend)? {
            return Ok((build.result, None));
        }
        bibliography = inputs.and_then(|inputs| Bibliography::capture(output, backend, inputs));
    }
    if settings.draft_mode && !draft_mode {
        build.result.log.push_str(
            "Draft mode is unavailable for a root file name containing TeX-special \
             characters; compiling without draft mode.\n",
        );
    }
    // A new bibliography request needs two passes after running the tool.
    // An unchanged request follows normal reference convergence.
    // Beyond that minimum, keep passing while the last pass still asks for
    // a rerun, up to MAX_LATEX_PASSES retained passes in total. A pass
    // whose reference files are unchanged from the pass before it has
    // reached a fixed point, so persistent warnings (for example a
    // permanently undefined reference) stop there instead of at the cap.
    let second_pass = !settled || run_tool.is_some();
    if second_pass {
        if let Some(lists) = warm_lists {
            // Remove list files from the prior build that this pass stopped
            // producing so they do not affect convergence or stay stale.
            remove_untracked_lists(output, lists)?;
        }
        // Embedding hundreds of figures into a PDF we immediately delete can
        // dominate a build. Bibliographies always need another pass. A large
        // contents list usually moves labels as it fills in on pass two.
        let defer_second = (run_tool.is_some()
            && (preliminary || (start.layout.is_some() && retained_bibliography.is_some())))
            || (preliminary
                && previous.is_none()
                && ["main.toc", "main.lof", "main.lot"].iter().any(|name| {
                    build_file(&output.join(name))
                        .and_then(|f| f.metadata())
                        .is_ok_and(|m| m.len() >= 2048)
                }));
        let minimum_additional = 1 + usize::from(run_tool.is_some() || defer_second);
        // No comparison is possible until the pass immediately before
        // the minimum. A bibliography or a second layout pass makes the
        // first set of chapter digests redundant.
        let mut previous_digest = if minimum_additional == 1 {
            reference_digest(output)
        } else {
            None
        };
        for additional_passes in 1..MAX_LATEX_PASSES {
            remove_outputs(output, SYNC_FILES.into_iter().chain(PASS_OUTPUTS))?;
            let pass = if defer_second && additional_passes == 1 {
                Pass::ReferencesOnly
            } else {
                Pass::Full
            };
            if !build.latex(dir, output, settings.engine, pass)? {
                return Ok((build.result, None));
            }
            let minimum_met = additional_passes >= minimum_additional;
            if additional_passes + 1 == MAX_LATEX_PASSES
                || minimum_met && !needs_rerun(&build.last_step_log)
            {
                break;
            }
            let current_digest = reference_digest(output);
            if minimum_met && current_digest.is_some() && current_digest == previous_digest {
                break;
            }
            previous_digest = current_digest;
        }
    }
    if cancel.load(Ordering::Relaxed) {
        build.result.exit_code = None;
        build.result.cancelled = true;
        build.result.log.push_str("\nCompilation cancelled.");
        return Ok((build.result, None));
    }
    // A conditional citation or data source can change when TeX switches
    // back to PDF output or reads a new contents list. Check the final
    // request and ensure the generated file was actually read.
    let final_backend = || {
        build
            .checked_pass
            .as_ref()
            .map(|pass| pass.backend)
            .or_else(|| recorded_pass(dir, output, settings.engine).map(|pass| pass.backend))
    };
    if (preliminary || (retained_bibliography.is_some() && second_pass))
        && (inspect_aux(&output.join("main.aux"))?.bibliography != aux.bibliography
            || final_backend() != Some(backend)
            || backend.is_some()
                && (requests_bibliography(&build.last_step_log)
                    || bibliography.is_none_or(|bib| {
                        !bib.matches(dir, output, toolchain, settings.engine, None, cancel)
                    })))
    {
        return Ok((build.result, None));
    }
    let pdf = output.join("main.pdf");
    let mut header = [0; 5];
    if build_file(&pdf)
        .and_then(|mut file| file.read_exact(&mut header))
        .is_ok()
        && &header == b"%PDF-"
    {
        build.result.pdf = Some(pdf);
    } else {
        build
            .result
            .log
            .insert_str(0, "Compilation finished without producing a PDF.\n");
    }
    let outline = start.layout.map(|layout| layout.outline);
    let references = if !second_pass {
        previous.map(|last| ReferenceState::Verified(WarmStart { outline, ..last }))
    } else if let Some(pass) = build.checked_pass {
        // finish_plain_sync already checked every recorded source for
        // previous page counts. Still hash the final reference files.
        pass.warm_start(output, bibliography, outline)
            .map(ReferenceState::Verified)
    } else {
        Some(ReferenceState::Inspect {
            bibliography,
            outline,
        })
    };
    Ok((build.result, references))
}

struct BuildExecution<'a, R> {
    environment: BuildEnvironment,
    toolchain: &'a TexToolchain,
    cancel: &'a AtomicBool,
    plain_sync: bool,
    checked_pass: Option<RecordedPass>,
    runner: R,
    result: BuildResult,
    last_step_log: String,
}

impl<R> BuildExecution<'_, R>
where
    R: FnMut(Command, &AtomicBool) -> io::Result<ProcessOutput>,
{
    fn verified_pass(
        &mut self,
        dir: &Path,
        output: &Path,
        engine: LatexEngine,
    ) -> Option<RecordedPass> {
        self.checked_pass.take().or_else(|| {
            recorded_pass(dir, output, engine).filter(|pass| {
                !uses_previous_page_count(dir, &pass.sources, self.cancel).unwrap_or(true)
            })
        })
    }

    fn first_pass_complete(
        &mut self,
        dir: &Path,
        output: &Path,
        engine: LatexEngine,
        warm: Option<(ReferenceFiles, RecordedPass)>,
        bibtex: Option<&mut String>,
    ) -> bool {
        if needs_rerun(&self.last_step_log) {
            return false;
        }
        if let Some((previous, pass)) = warm {
            return pass.read_aux
                && ReferenceFiles::read_with_backup(output, pass.lists, None, bibtex)
                    == Some(previous);
        }
        self.verified_pass(dir, output, engine)
            .is_some_and(|pass| !pass.lists.into_iter().any(|present| present))
    }

    fn latex(
        &mut self,
        dir: &Path,
        output: &Path,
        engine: LatexEngine,
        pass: Pass,
    ) -> io::Result<bool> {
        // A recorder check belongs only to the pass that produced it.
        self.checked_pass = None;
        let mut arguments = self.result.arguments.clone();
        if pass == Pass::Full {
            if !self.step(engine.name(), dir, arguments)? {
                return Ok(false);
            }
            if self.plain_sync {
                self.checked_pass = finish_plain_sync(dir, output, engine, self.cancel);
                return Ok(self.checked_pass.is_some());
            }
            return Ok(true);
        }
        // These engine switches still typeset every page and measure each
        // graphic without changing the document's graphicx options.
        let option = match engine {
            LatexEngine::PdfLatex | LatexEngine::LuaLatex | LatexEngine::BloodTex => "-draftmode",
            LatexEngine::XeLatex => "-no-pdf",
        };
        arguments.insert(arguments.len() - 1, option.into());
        // pdfTeX still generates a full SyncTeX map in draft mode. It is
        // discarded before the next pass, just like the intermediate PDF.
        if engine == LatexEngine::PdfLatex
            && let Some(sync) = arguments
                .iter_mut()
                .find(|arg| *arg == "-synctex=1" || *arg == "-synctex=-1")
        {
            *sync = "-synctex=0".into();
        }
        if !self.step(engine.name(), dir, arguments)? {
            return Ok(false);
        }
        // This expected engine notice would otherwise show up as a warning
        // in the editor even after the final PDF was built successfully.
        for notice in [
            r"pdfTeX warning: \pdfdraftmode enabled, not changing output pdf",
            "warning  (pdf backend): draftmode enabled, not changing output pdf",
        ] {
            if self.last_step_log.contains(notice) {
                self.result.log = self.result.log.replace(notice, "");
            }
        }
        let Some(record) = read_pass(dir, output, engine, pass) else {
            return Ok(false);
        };
        Ok(!requires_full_passes(dir, &record.sources, Some(engine), self.cancel).unwrap_or(true))
    }

    fn bibliography(&mut self, dir: &Path, output: &Path, backend: Backend) -> io::Result<bool> {
        match backend {
            Backend::Bibtex => self.step("bibtex", output, ["main"]),
            Backend::Biber => {
                let out = tool_path(output).as_os_str();
                self.step(
                    "biber",
                    dir,
                    [
                        OsStr::new("--input-directory"),
                        out,
                        OsStr::new("--output-directory"),
                        out,
                        OsStr::new("main"),
                    ],
                )
            }
        }
    }

    fn step(
        &mut self,
        name: &str,
        dir: &Path,
        args: impl IntoIterator<Item = impl AsRef<OsStr>>,
    ) -> io::Result<bool> {
        let executable = self.toolchain.executable(name);
        let mut command = Command::new(tool_path(&executable));
        command.current_dir(tool_path(dir)).args(args);
        self.environment.apply(&mut command);
        let output = (self.runner)(command, self.cancel)?;
        self.result.exit_code = output.code;
        if self.cancel.load(Ordering::Relaxed) {
            self.result.exit_code = None;
            self.result.cancelled = true;
        }
        self.result.log.push('\n');
        self.result.log.push_str(&output.log);
        self.last_step_log = output.log;
        let mut trim = self.result.log.len().saturating_sub(BUILD_LOG_LIMIT);
        while !self.result.log.is_char_boundary(trim) {
            trim += 1;
        }
        self.result.log.drain(..trim);
        Ok(self.result.exit_code == Some(0))
    }
}

// A negative SyncTeX setting is visible to TeX code. Check every recorded
// source, including packages, just as for a pass with SyncTeX disabled.
// The worker only touches the map. Join it under the build lock before
// publishing the PDF, retrying with normal settings or starting another pass.
fn finish_plain_sync(
    dir: &Path,
    output: &Path,
    engine: LatexEngine,
    cancel: &AtomicBool,
) -> Option<RecordedPass> {
    std::thread::scope(|scope| {
        let compression = std::thread::Builder::new()
            .spawn_scoped(scope, || synctex::compress_output(output, cancel))
            .ok()?;
        let pass = recorded_pass(dir, output, engine).filter(|pass| {
            !requires_full_passes(dir, &pass.sources, Some(engine), cancel).unwrap_or(true)
        });
        compression.join().ok()?.ok()?;
        pass
    })
}

struct BuildEnvironment {
    path: OsString,
    bibliography: OsString,
    font_config: Option<PathBuf>,
}

impl BuildEnvironment {
    fn new(
        dir: &Path,
        output: &Path,
        toolchain: &TexToolchain,
        engine: LatexEngine,
    ) -> io::Result<Self> {
        let separator = if cfg!(windows) { ";" } else { ":" };
        let mut path = tool_path(toolchain.bin()).as_os_str().to_owned();
        path.push(separator);
        path.push(env::var_os("PATH").unwrap_or_default());
        let mut bibliography = tool_path(dir).as_os_str().to_owned();
        bibliography.push(format!("{}//{separator}", std::path::MAIN_SEPARATOR));
        bibliography.push(env::var_os("BIBINPUTS").unwrap_or_default());
        Ok(Self {
            path,
            bibliography,
            font_config: font_config(output, toolchain, engine)?,
        })
    }

    fn apply(&self, command: &mut Command) {
        command
            .env("PATH", &self.path)
            .env("BIBINPUTS", &self.bibliography);
        if let Some(config) = &self.font_config {
            command.env("FONTCONFIG_FILE", tool_path(config));
        }
    }
}

#[cfg(windows)]
fn font_config(
    output: &Path,
    toolchain: &TexToolchain,
    engine: LatexEngine,
) -> io::Result<Option<PathBuf>> {
    if engine != LatexEngine::XeLatex {
        return Ok(None);
    }
    let Some(root) = toolchain.bin().parent().and_then(Path::parent) else {
        return Ok(None);
    };
    let fonts = root.join("texmf-dist/fonts");
    if !fonts.is_dir() {
        return Ok(None);
    }
    let cache = output.join("font-cache");
    fs::create_dir_all(&cache)?;
    let mut system_fonts =
        PathBuf::from(env::var_os("WINDIR").unwrap_or_else(|| r"C:\Windows".into())).join("Fonts");
    let convert = |path: &Path| {
        tool_path(path)
            .to_string_lossy()
            .replace('\\', "/")
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    };
    // TinyTeX's fontconfig cache keys include the exact directory spelling.
    // Prefer its spelling of Windows/fonts only if it resolves to the same
    // directory. Fontconfig checks freshness and writes new entries locally.
    let installed = root.join("texmf-var/fonts/cache");
    let fallback = if installed
        .symlink_metadata()
        .is_ok_and(|meta| meta.is_dir() && !is_link(&meta))
    {
        if let Ok(actual) = system_fonts.canonicalize() {
            let name = actual.with_file_name("fonts");
            if name.canonicalize().is_ok_and(|path| path == actual) {
                system_fonts = name;
            }
        }
        format!("<cachedir>{}</cachedir>", convert(&installed))
    } else {
        String::new()
    };
    let config = output.join("fontconfig.conf");
    fs::write(
        &config,
        format!(
            "<?xml version=\"1.0\"?><!DOCTYPE fontconfig SYSTEM \"fonts.dtd\"><fontconfig><dir>{}</dir><dir>{}</dir><dir>{}</dir><cachedir>{}</cachedir>{fallback}</fontconfig>",
            convert(&fonts.join("opentype")),
            convert(&fonts.join("truetype")),
            convert(&system_fonts),
            convert(&cache)
        ),
    )?;
    Ok(Some(config))
}

#[cfg(not(windows))]
fn font_config(_: &Path, _: &TexToolchain, _: LatexEngine) -> io::Result<Option<PathBuf>> {
    Ok(None)
}

fn tool_path(path: &Path) -> &Path {
    #[cfg(windows)]
    return dunce::simplified(path);
    #[cfg(not(windows))]
    path
}

fn validate_input(dir: &Path, relative: &str) -> io::Result<PathBuf> {
    if !relative.split('/').all(valid_project_component) {
        return Err(invalid("Invalid LaTeX root file"));
    }
    let mut target = dir.to_path_buf();
    let mut parts = relative.split('/').peekable();
    while let Some(part) = parts.next() {
        target.push(part);
        let info = target.symlink_metadata()?;
        let expected = if parts.peek().is_some() {
            info.is_dir()
        } else {
            info.is_file()
        };
        if !expected || is_link(&info) {
            return Err(invalid("Invalid LaTeX root file"));
        }
    }
    Ok(target)
}

fn validate_build_directory(dir: &Path) -> io::Result<()> {
    // A book can leave thousands of chapter .aux files. Check the same
    // handles as before, with bounded batches for large directories.
    let verify = |paths: &[PathBuf]| {
        workers::verify_files(paths, |path| open_build_file(path, true).map(drop)).map(drop)
    };
    let mut files = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let info = dir.symlink_metadata()?;
        if !info.is_dir() || is_link(&info) {
            return Err(invalid("Invalid compilation directory"));
        }
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_symlink() {
                return Err(invalid(
                    "Links are not allowed in the compilation directory",
                ));
            }
            if kind.is_dir() {
                pending.push(entry.path());
            } else {
                files.push(entry.path());
                if files.len() == 512 {
                    verify(&files)?;
                    files.clear();
                }
            }
        }
    }
    verify(&files)
}

#[derive(Debug)]
struct BuildLock(File);

impl Drop for BuildLock {
    fn drop(&mut self) {
        // A concurrent fork can retain the file description until exec.
        // Release the lock when this build ends, even if another handle survives.
        let _ = self.0.unlock();
    }
}

fn lock_build_directory(dir: &Path) -> io::Result<BuildLock> {
    let directory = dir.symlink_metadata()?;
    if !directory.is_dir() || is_link(&directory) {
        return Err(invalid("Invalid compilation directory"));
    }
    let path = dir.join(".refract-lock");
    let file = match File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            build_file(&path)?;
            File::options().read(true).write(true).open(&path)?
        }
        Err(error) => return Err(error),
    };
    file.try_lock().map_err(|error| {
        let error = io::Error::from(error);
        if error.kind() == io::ErrorKind::WouldBlock {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                "A build is already running for this project",
            )
        } else {
            error
        }
    })?;
    Ok(BuildLock(file))
}

fn build_file(path: &Path) -> io::Result<File> {
    open_build_file(path, false)
}

fn open_build_file(path: &Path, _metadata_only: bool) -> io::Result<File> {
    let info = path.symlink_metadata()?;
    if !info.is_file() || is_link(&info) {
        return Err(invalid(
            "Only unlinked regular files are allowed in the compilation directory",
        ));
    }
    let mut options = File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        if _metadata_only {
            // Validation checks the handle and link count without reading
            // content. Opening the previous PDF for data can block the next
            // build for hundreds of milliseconds on Windows.
            options.access_mode(windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES);
        }
    }
    let file = options.open(path)?;
    let info = file.metadata()?;
    if !info.is_file() || is_link(&info) || !has_one_link(&file)? {
        return Err(invalid(
            "Only unlinked regular files are allowed in the compilation directory",
        ));
    }
    Ok(file)
}

fn draft_root_is_safe(root: &Path) -> bool {
    // The wrapper path reaches \input through a \readline token, so any
    // character TeX tokenizes specially in a file name breaks it. Such
    // names compile without draft mode instead.
    let Some(source) = tool_path(root).to_str() else {
        return false;
    };
    // On Windows backslashes are path separators (converted by the
    // wrapper); elsewhere a literal backslash in a directory name would
    // be tokenized as a control sequence and rewritten to '/'.
    #[cfg(not(windows))]
    if source.contains('\\') {
        return false;
    }
    !source.contains(['%', '{', '}', '#', '\r', '\n'])
}

fn write_draft_wrapper(output: &Path, root: &Path) -> io::Result<()> {
    let folder = output.join("refract-internal");
    fs::create_dir_all(&folder)?;
    let source = tool_path(root).to_string_lossy().replace('\\', "/");
    fs::write(folder.join("draft-root.txt"), format!("{source}\n"))?;
    fs::write(folder.join("draft.tex"), DRAFT_WRAPPER)
}

fn clear_build_outputs(output: &Path, start: Start) -> io::Result<()> {
    remove_outputs(output, SYNC_FILES.into_iter().chain(PASS_OUTPUTS))?;
    if start.refresh.is_none() {
        remove_outputs(output, ["main.bcf"])?;
    }
    if start.refresh.is_some() || start.previous.and_then(|last| last.bibliography).is_none() {
        remove_outputs(output, ["main.bbl"])?;
    }
    if start.previous.is_none() {
        remove_outputs(output, std::iter::once("main.aux").chain(CONTENT_LISTS))?;
    }
    Ok(())
}

fn remove_untracked_lists(output: &Path, lists: [bool; CONTENT_LISTS.len()]) -> io::Result<()> {
    remove_outputs(
        output,
        CONTENT_LISTS
            .into_iter()
            .zip(lists)
            .filter_map(|(name, keep)| (!keep).then_some(name)),
    )
}

// Windows readers can briefly deny delete sharing on a freshly written
// output. File replacement can report access denied (5) for the same
// lock that deletion reports as a sharing violation (32). Retry just
// that file and propagate persistent errors.
fn retry_shared_output(mut operation: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    let mut delays = [4, 16, 48].into_iter();
    loop {
        match operation() {
            Err(error) if cfg!(windows) && matches!(error.raw_os_error(), Some(5 | 32 | 33)) => {
                let Some(delay) = delays.next() else {
                    return Err(error);
                };
                std::thread::sleep(std::time::Duration::from_millis(delay));
            }
            result => return result,
        }
    }
}

fn remove_outputs<'a>(dir: &Path, names: impl IntoIterator<Item = &'a str>) -> io::Result<()> {
    for name in names {
        let path = dir.join(name);
        match retry_shared_output(|| fs::remove_file(&path)) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            result => result?,
        }
    }
    Ok(())
}

struct AuxInfo {
    single_pass_candidate: bool,
    bibliography: bool,
}

fn inspect_aux(path: &Path) -> io::Result<AuxInfo> {
    let mut file = match build_file(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(AuxInfo {
                single_pass_candidate: false,
                bibliography: false,
            });
        }
        Err(error) => return Err(error),
    };
    const NEEDLE: &[u8] = br"\bibdata{";
    const AUX_LIMIT: usize = 1024 * 1024;
    let mut sample = Vec::new();
    let mut buffer = [0u8; 8192];
    let mut carry = 0;
    let mut scanned = 0usize;
    let mut bibliography = false;
    loop {
        let budget = AUX_SCAN_LIMIT - scanned;
        if budget == 0 {
            break;
        }
        let chunk = budget.min(buffer.len() - carry);
        let read = file.read(&mut buffer[carry..carry + chunk])?;
        if read == 0 {
            break;
        }
        scanned += read;
        let keep = read.min(AUX_LIMIT + 1 - sample.len());
        sample.extend_from_slice(&buffer[carry..carry + keep]);
        let end = carry + read;
        if buffer[..end]
            .windows(NEEDLE.len())
            .any(|part| part == NEEDLE)
        {
            bibliography = true;
            break;
        }
        carry = end.min(NEEDLE.len() - 1);
        buffer.copy_within(end - carry..end, 0);
    }
    Ok(AuxInfo {
        single_pass_candidate: !bibliography
            && sample.len() <= AUX_LIMIT
            && std::str::from_utf8(&sample).is_ok_and(simple_aux),
        bibliography,
    })
}

fn simple_aux(aux: &str) -> bool {
    let mut lines = aux.lines();
    if !lines
        .next()
        .is_some_and(|line| line.trim_end_matches([' ', '\t']) == r"\relax")
    {
        return false;
    }
    let Some(pages) = lines
        .next_back()
        .and_then(|line| line.strip_prefix(r"\gdef \@abspage@last{"))
        .and_then(|line| line.strip_suffix('}'))
    else {
        return false;
    };
    // With bookmarks disabled hyperref can leave just these three
    // empty fallback declarations. Require the complete header. The
    // recorder still rejects an open bookmark file or contents list.
    const HYPERREF: [&str; 3] = [
        r"\providecommand\hyper@newdestlabel[2]{}",
        r"\providecommand\HyField@AuxAddToFields[1]{}",
        r"\providecommand\HyField@AuxAddToCoFields[2]{}",
    ];
    let mut rest = lines.clone();
    if rest.by_ref().take(HYPERREF.len()).eq(HYPERREF) {
        lines = rest;
    }
    matches!(pages.as_bytes().first(), Some(b'1'..=b'9'))
        && pages.bytes().all(|byte| byte.is_ascii_digit())
        && lines.all(contents_record)
}

fn contents_record(line: &str) -> bool {
    // The standard book and report classes separate chapters in the
    // figure and table lists even when neither list is printed.
    if matches!(
        line,
        r"\@writefile{lof}{\addvspace {10\p@ }}" | r"\@writefile{lot}{\addvspace {10\p@ }}"
    ) {
        return true;
    }
    // Headings and captions write \contentsline records even when the document
    // never opens a table of contents or list. The recorder check still requires
    // that TeX didn't open any such output stream.
    let Some(contents) = [
        r"\@writefile{toc}{",
        r"\@writefile{lof}{",
        r"\@writefile{lot}{",
        r"\@writefile{lol}{",
        r"\@writefile{loa}{",
    ]
    .into_iter()
    .find_map(|prefix| line.strip_prefix(prefix))
    .filter(|contents| contents.starts_with(r"\contentsline "))
    .and_then(|contents| contents.strip_suffix('}')) else {
        return false;
    };
    if contents.contains("^^") {
        return false;
    }
    let mut nesting = 0usize;
    let mut bytes = contents.bytes();
    while let Some(byte) = bytes.next() {
        match byte {
            b'\\' => {
                if bytes.next().is_none() {
                    return false;
                }
            }
            b'{' => nesting += 1,
            b'}' if nesting > 0 => nesting -= 1,
            b'}' | b'%' => return false,
            _ => {}
        }
    }
    nesting == 0
}

#[derive(Clone, Copy, PartialEq)]
struct ReferenceFiles {
    lists: [bool; CONTENT_LISTS.len()],
    digest: blake3::Hash,
}

// Keep the bytes already read for a warm start only while the compiler
// runs. The next edit still verifies all the files, including chapters
// and bibliography data.
#[derive(Default)]
struct ReferenceBackup(Vec<(String, Vec<u8>)>);

impl ReferenceBackup {
    fn keep(&mut self, name: &str, contents: Vec<u8>) {
        // Only restore direct children of the locked directory. Nested
        // chapters still participate in the reference digest.
        if valid_project_component(name) {
            self.0.push((name.to_owned(), contents));
        }
    }

    fn prepare_for_retry(&mut self, output: &Path, start: Start) -> bool {
        // A clean retry discards the bibliography. Only keep a copy if
        // the failed pass left the previously verified bytes intact.
        if let Some(bib) = start.previous.and_then(|last| last.bibliography) {
            let Some(bytes) = bib.verified_output(output) else {
                return false;
            };
            self.keep("main.bbl", bytes);
            return true;
        }
        // Small papers without a bibliography can spend as long retrying
        // another typo as they save on the correction. Limit recovery to
        // documents that already use a speculative layout pass when cold.
        start.layout.is_some_and(|layout| layout.multiple_passes)
    }

    fn restore(self, output: &Path) -> io::Result<()> {
        if output.canonicalize()? != output || is_link(&output.symlink_metadata()?) {
            return Err(invalid("Invalid compilation directory"));
        }
        // Check chapters in the same bounded pool as the initial read.
        // Only replace files that TeX changed before the interruption.
        workers::verify_files(&self.0, |(name, bytes)| {
            let path = output.join(name);
            match build_file(&path) {
                Ok(file) => {
                    let mut current = Vec::new();
                    file.take(bytes.len() as u64 + 1)
                        .read_to_end(&mut current)?;
                    if current == *bytes {
                        return Ok(());
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            retry_shared_output(|| write_transfer(&path, true, |file| file.write_all(bytes)))
        })
        .map(drop)
    }
}

impl ReferenceFiles {
    fn read(output: &Path, lists: [bool; CONTENT_LISTS.len()]) -> Option<Self> {
        Self::read_with_backup(output, lists, None, None)
    }

    fn read_with_backup(
        output: &Path,
        lists: [bool; CONTENT_LISTS.len()],
        mut backup: Option<&mut ReferenceBackup>,
        mut bibtex: Option<&mut String>,
    ) -> Option<Self> {
        let mut remaining = 4 * 1024 * 1024;
        let mut hasher = blake3::Hasher::new();
        let mut bytes = Vec::new();
        let names = std::iter::once("main.aux").chain(
            CONTENT_LISTS
                .into_iter()
                .zip(lists)
                .filter_map(|(name, present)| present.then_some(name)),
        );
        for name in names {
            bytes.clear();
            let count = build_file(&output.join(name))
                .ok()?
                .take(remaining + 1)
                .read_to_end(&mut bytes)
                .ok()?;
            remaining = remaining.checked_sub(count as u64)?;
            hasher.update(name.as_bytes());
            hasher.update(blake3::hash(&bytes).as_bytes());
            if name == "main.aux" {
                let main = String::from_utf8_lossy(&bytes);
                let chapters = chapters::read(output, &main, &mut remaining).ok()?;
                if let Some(request) = bibtex.take() {
                    // The reference digest also covers legacy encodings.
                    // BibTeX reuse requires the original request to be UTF-8.
                    *request =
                        chapters::bibtex_request(std::str::from_utf8(&bytes).ok()?, &chapters)
                            .ok()?;
                }
                for (chapter, contents) in chapters {
                    hasher.update(chapter.as_bytes());
                    hasher.update(blake3::hash(contents.as_bytes()).as_bytes());
                    if let Some(backup) = backup.as_deref_mut() {
                        backup.keep(chapter, contents.into_bytes());
                    }
                }
            }
            if let Some(backup) = backup.as_deref_mut() {
                backup.keep(name, std::mem::take(&mut bytes));
            }
        }
        Some(Self {
            lists,
            digest: hasher.finalize(),
        })
    }
}

fn reference_digest(output: &Path) -> Option<blake3::Hash> {
    // Include every list on disk even for complex passes that cannot be
    // reused. The outline can change a pass later than the aux file.
    let mut lists = [false; CONTENT_LISTS.len()];
    for (present, name) in lists.iter_mut().zip(CONTENT_LISTS) {
        match output.join(name).symlink_metadata() {
            Ok(_) => *present = true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    Some(ReferenceFiles::read(output, lists)?.digest)
}

struct RecordedPass {
    read_aux: bool,
    backend: Option<Backend>,
    lists: [bool; CONTENT_LISTS.len()],
    sources: BTreeSet<PathBuf>,
}

impl RecordedPass {
    fn warm_start(
        &self,
        output: &Path,
        bibliography: Option<Bibliography>,
        outline: Option<blake3::Hash>,
    ) -> Option<WarmStart> {
        if !self.read_aux || self.backend != bibliography.map(|bib| bib.backend) {
            return None;
        }
        Some(WarmStart {
            references: ReferenceFiles::read(output, self.lists)?,
            bibliography,
            outline,
        })
    }
}

fn recorded_pass(dir: &Path, output: &Path, engine: LatexEngine) -> Option<RecordedPass> {
    read_pass(dir, output, engine, Pass::Full)
}

// A fragile Beamer frame is written to main.vrb (main.N.vrb when
// labelled) and read back in the same pass, sometimes several times.
fn frame_file(path: &Path, output: &Path) -> bool {
    if path.extension().is_none_or(|ext| ext != "vrb") || path.parent() != Some(output) {
        return false;
    }
    let Some(stem) = path.file_stem().and_then(OsStr::to_str) else {
        return false;
    };
    stem == "main"
        || stem.strip_prefix("main.").is_some_and(|number| {
            !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
        })
}

fn read_pass(dir: &Path, output: &Path, engine: LatexEngine, pass: Pass) -> Option<RecordedPass> {
    let file = build_file(&output.join("main.fls")).ok()?;
    const RECORDER_LIMIT: u64 = 8 * 1024 * 1024;
    let mut text = String::new();
    if file
        .take(RECORDER_LIMIT + 1)
        .read_to_string(&mut text)
        .is_err()
        || text.len() as u64 > RECORDER_LIMIT
    {
        return None;
    }
    let output = tool_path(output);
    let aux = output.join("main.aux");
    let bbl = output.join("main.bbl");
    let bcf = output.join("main.bcf");
    let run_xml = output.join("main.run.xml");
    let standard = ["main.aux", "main.log", "main.pdf", "main.xdv"].map(|name| output.join(name));
    let list_paths = CONTENT_LISTS.map(|name| output.join(name));
    let outline = output.join("main.out");
    let mut read_outline = false;
    let mut wrote_aux = false;
    let mut read_aux = false;
    let mut read_bbl = false;
    let mut wrote_bcf = false;
    let mut wrote_run_xml = false;
    let mut chapter_inputs = BTreeSet::new();
    let mut chapter_outputs = BTreeSet::new();
    let mut frames = BTreeMap::new();
    let mut wrote_navigation = false;
    let mut lists = [false; CONTENT_LISTS.len()];
    let mut sources = BTreeSet::new();
    let mut last_input = None;
    for line in text.lines() {
        if let Some(input) = line.strip_prefix("INPUT ") {
            // TeX records repeated probes of a single input. Keep reads
            // separated by writes distinct for the ordering checks below.
            if last_input.replace(input) == Some(input) {
                continue;
            }
            let path = recorder_path(dir, input);
            if frame_file(&path, output) {
                // A pre-existing file read before replacement is an
                // unverified input. Still check generated sources below.
                *frames.get_mut(&path)? = true;
            }
            if path == outline {
                read_outline = true;
            }
            if path == aux && !wrote_aux {
                read_aux = true;
            }
            if path == bbl {
                read_bbl = true;
            }
            if path
                .file_name()
                .is_some_and(|name| name.eq_ignore_ascii_case("main.aux"))
                && path != aux
            {
                return None;
            }
            if path != aux
                && path.extension().is_some_and(|ext| ext == "aux")
                && let Ok(chapter) = path.strip_prefix(output)
                && !chapter_outputs.contains(chapter)
            {
                chapter_inputs.insert(chapter.to_owned());
            }
            if path != aux
                && !path.extension().is_some_and(|extension| {
                    [
                        "fmt", "tfm", "vf", "pfb", "otf", "ttf", "ttc", "pdf", "png", "jpg",
                        "jpeg", "eps", "jbig2", "jb2",
                    ]
                    .iter()
                    .any(|kind| extension.eq_ignore_ascii_case(kind))
                })
            {
                sources.insert(path);
            }
            continue;
        }
        last_input = None;
        if let Some(file) = line.strip_prefix("OUTPUT ") {
            let path = recorder_path(dir, file);
            if path == aux {
                wrote_aux = true;
            }
            if standard.contains(&path) {
                continue;
            }
            if frame_file(&path, output) {
                if frames.insert(path, false) == Some(false) {
                    return None;
                }
                continue;
            }
            if path.extension().is_some_and(|ext| ext == "aux") {
                chapter_outputs.insert(path.strip_prefix(output).ok()?.to_owned());
                continue;
            }
            if path == bcf {
                wrote_bcf = true;
                continue;
            }
            if path == run_xml {
                wrote_run_xml = true;
            }
            // A read after the first write (e.g. rerunfilecheck) does not
            // establish that TeX used the previous bookmarks.
            if pass == Pass::Full && path == outline && !read_outline {
                return None;
            }
            if let Some(index) = list_paths.iter().position(|list| *list == path) {
                lists[index] = true;
                wrote_navigation |= CONTENT_LISTS[index] == "main.nav";
                continue;
            }
            let discarded_font_probe = engine == LatexEngine::LuaLatex
                && path
                    .file_name()
                    .is_some_and(|name| name == "m_t_x_t_e_s_t.tmp")
                && !path.starts_with(tool_path(dir))
                && path
                    .symlink_metadata()
                    .is_err_and(|error| error.kind() == io::ErrorKind::NotFound);
            if !discarded_font_probe {
                return None;
            }
        }
    }
    if !frames.is_empty() && (!wrote_navigation || frames.values().any(|read| !read)) {
        return None;
    }
    if !chapter_inputs.is_empty() || !chapter_outputs.is_empty() {
        // A normal \include writes every referenced chapter. A partial
        // build (\includeonly), a custom output stream or a chapter read
        // only after being rewritten cannot establish warm convergence.
        let main = build_cache::read_bounded_text(&aux, AUX_SCAN_LIMIT as u64).ok()?;
        let expected = chapters::names(&main).ok()?;
        if chapter_outputs.len() != expected.len()
            || !expected
                .iter()
                .all(|name| chapter_outputs.contains(Path::new(name)))
            || (pass == Pass::Full && chapter_inputs != chapter_outputs)
        {
            return None;
        }
    }
    let backend = match (read_bbl, wrote_bcf, wrote_run_xml) {
        // No .bbl or bookmarks exist on an initial reference pass.
        (false, true, _) if pass == Pass::ReferencesOnly => Some(Backend::Biber),
        (true, true, _) => Some(Backend::Biber),
        (true, false, false) => Some(Backend::Bibtex),
        (false, false, false) => None,
        _ => return None,
    };
    wrote_aux.then_some(RecordedPass {
        read_aux,
        backend,
        lists,
        sources,
    })
}

fn uses_previous_page_count(
    dir: &Path,
    sources: &BTreeSet<PathBuf>,
    cancel: &AtomicBool,
) -> io::Result<bool> {
    requires_full_passes(dir, sources, None, cancel)
}

// LaTeX can silently read the previous page count from the aux file.
static PAGE_COUNT: LazyLock<regex::bytes::Regex> =
    LazyLock::new(|| regex::bytes::Regex::new("PreviousTotalPages|@abspage@last").unwrap());
static OUTPUT_DEPENDENT: LazyLock<regex::bytes::Regex> =
    LazyLock::new(|| regex::bytes::Regex::new("draftmode|savepos|last[xy]pos").unwrap());
static SYNCTEX: LazyLock<regex::bytes::Regex> =
    LazyLock::new(|| regex::bytes::Regex::new("synctex").unwrap());

fn reads_previous_page_count(path: &Path, local: bool, contents: &[u8]) -> bool {
    if !PAGE_COUNT.is_match(contents) {
        return false;
    }
    // Docstrip preserves documentation lines beginning with %% in installed
    // packages. For instance, lastpage describes both kernel commands but
    // uses an ordinary label. Keep checking all project files, inline
    // comments and packages that change category codes conservatively.
    if local || path.extension().is_none_or(|ext| ext != "sty") || !contents.starts_with(b"%%") {
        return true;
    }
    contents.split(|&b| matches!(b, b'\r' | b'\n')).any(|line| {
        !line.starts_with(b"%%")
            && (PAGE_COUNT.is_match(line) || line.windows(7).any(|s| s == b"catcode"))
    })
}

fn requires_full_passes(
    dir: &Path,
    sources: &BTreeSet<PathBuf>,
    preliminary: Option<LatexEngine>,
    cancel: &AtomicBool,
) -> io::Result<bool> {
    // LuaLaTeX alone can record nearly 7 MiB of Unicode data and font code.
    // Keep separate bounds for the project and external inputs. Every
    // worker reserves its whole read before allocating either kind.
    const EXTERNAL_SCAN_LIMIT: u64 = 8 * 1024 * 1024;
    let project = AtomicU64::new(PROJECT_SCAN_LIMIT);
    let external = AtomicU64::new(EXTERNAL_SCAN_LIMIT);
    let dir = tool_path(dir);
    let required = AtomicBool::new(false);
    let paths: Vec<_> = sources.iter().collect();
    workers::verify_files(&paths, |&path| {
        check_preview_cancel(cancel)?;
        if required.load(Ordering::Relaxed) {
            return Ok(());
        }
        // We only need the bytes here. Open a regular file once and
        // resolve links for TeX packages that are installed via symlinks.
        let file = build_file(path).or_else(|_| build_file(&path.canonicalize()?))?;
        let len = file.metadata()?.len();
        let local = path.starts_with(dir);
        let remaining = if local { &project } else { &external };
        remaining
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                left.checked_sub(len)
            })
            .map_err(|_| invalid("Too much source to check for previous page counts"))?;
        let mut contents = Vec::with_capacity(len as usize + 1);
        if file.take(len + 1).read_to_end(&mut contents)? as u64 != len {
            return Err(invalid("A source changed during verification"));
        }
        if reads_previous_page_count(path, local, &contents)
            || preliminary.is_some_and(|engine| {
                (engine == LatexEngine::PdfLatex && SYNCTEX.is_match(&contents))
                    || local && OUTPUT_DEPENDENT.is_match(&contents)
            })
        {
            required.store(true, Ordering::Relaxed);
        }
        Ok(())
    })?;
    Ok(required.into_inner())
}

fn recorder_path(dir: &Path, name: &str) -> PathBuf {
    let file = tool_path(dir).join(name);
    let mut normalized = PathBuf::new();
    for part in tool_path(&file).components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            part => normalized.push(part.as_os_str()),
        }
    }
    normalized
}

fn requests_bibliography(log: &str) -> bool {
    static REQUEST: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(?i)\b(?:re-?)?run\s+(?:bibtex|biber)\b").unwrap());
    REQUEST.is_match(log)
}

fn needs_rerun(log: &str) -> bool {
    let log = log.to_ascii_lowercase();
    log.lines()
        .any(|line| line.starts_with("no file ") && line != "no file main.aux.")
        || [
            "run latex again",
            "run tex again",
            "undefined references",
            "undefined citations",
        ]
        .iter()
        .any(|phrase| log.contains(phrase))
        || log
            .split(|unit: char| !unit.is_ascii_alphanumeric() && unit != '_' && unit != '-')
            .any(|word| matches!(word, "rerun" | "re-run"))
}

fn cancelled_build() -> BuildResult {
    BuildResult {
        arguments: Vec::new(),
        exit_code: None,
        log: "Compilation cancelled.".into(),
        pdf: None,
        cached: false,
        cancelled: true,
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
