use super::{
    AUX_SCAN_LIMIT, BuildResult, BuildSettings, CONTENT_LISTS, LatexEngine, MAX_SNAPSHOT_PDF_BYTES,
    PreviewFile, ReferenceBackup, ReferenceFiles, ReferenceState, RetainedPdf, TexToolchain,
    WarmStart, build_file, chapters, check_preview_cancel, invalid, recorded_pass, recorder_path,
    uses_previous_page_count, workers::verify_files, write_transfer,
};
use crate::file_hash::{FileStamp, HashMemo, file_stamp};
use crate::{ProjectFilePath, project_store::visit_project_directory, source_path};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    env,
    ffi::OsString,
    fs::File,
    io::{self, BufWriter, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::SystemTime,
};

// Each tab leaves only reference digests, tool identity, settings and
// weak PDF pointers here. Keep a bounded history across project switches
// without keeping any PDF, file handle or project file list alive.
const MAX_ENTRIES: usize = 16;
const MAX_FILES: usize = 10_000;
// A project can contain up to 1,000 MiB of imported figures. Hashes are
// streamed, so covering that full range costs no document-sized allocation.
const MAX_SOURCE_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_RECORDER_BYTES: u64 = 8 * 1024 * 1024;
const CACHE_FILE: &str = "preview-v1.json";
const MAX_CACHE_BYTES: u64 = 2 * 1024 * 1024;

static CACHE: Mutex<VecDeque<(PathBuf, CachedBuild)>> = Mutex::new(VecDeque::new());

// Reopening an unchanged preview can otherwise write a second temporary
// copy of a several-hundred-MiB PDF. Weak references never keep a snapshot
// or its file handle alive after the renderer releases it.
enum OpenPdf {
    Memory(Weak<Vec<u8>>),
    File(Weak<PreviewFile>),
}

struct OpenPreview {
    path: PathBuf,
    hash: [u8; 32],
    pdf: OpenPdf,
}

static PREVIEWS: Mutex<VecDeque<OpenPreview>> = Mutex::new(VecDeque::new());

pub(super) fn remember_preview(path: &Path, hash: [u8; 32], pdf: &RetainedPdf) {
    let Ok(mut previews) = PREVIEWS.lock() else {
        return;
    };
    previews.retain(|entry| entry.path != path);
    if previews.len() == MAX_ENTRIES {
        previews.pop_front();
    }
    previews.push_back(OpenPreview {
        path: path.to_owned(),
        hash,
        pdf: match pdf {
            RetainedPdf::Bytes(bytes) => OpenPdf::Memory(Arc::downgrade(bytes)),
            RetainedPdf::File(file) => OpenPdf::File(Arc::downgrade(file)),
        },
    });
}

pub(super) fn open_preview(path: &Path, hash: [u8; 32]) -> Option<RetainedPdf> {
    if path.canonicalize().ok()? != path {
        return None;
    }
    let previews = PREVIEWS.lock().ok()?;
    let entry = previews.iter().find(|p| p.path == path && p.hash == hash)?;
    match &entry.pdf {
        OpenPdf::Memory(bytes) => bytes.upgrade().map(RetainedPdf::Bytes),
        OpenPdf::File(file) => file.upgrade().map(RetainedPdf::File),
    }
}

// The pixel estimate only affects scheduling. Keep the existing preview
// fingerprint and the full content hash for every source.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(transparent)]
struct SourceHash {
    digest: [u8; 32],
    #[serde(skip)]
    converted_pixels: u32,
}

// Leave room for the compiler and bibliography tool for each build. A
// cyclic scan larger than the memo would evict every hit before use.
static HASH_MEMO: LazyLock<Mutex<HashMemo<SourceHash>>> =
    LazyLock::new(|| Mutex::new(HashMemo::with_capacity(MAX_FILES + 2 * MAX_ENTRIES)));

fn memoized_hash(path: &Path, stamp: &FileStamp) -> Option<SourceHash> {
    HASH_MEMO.lock().ok()?.get(path, stamp)
}

fn remember_hash(path: PathBuf, stamp: FileStamp, hash: SourceHash, recorded_at: SystemTime) {
    if let Ok(mut memo) = HASH_MEMO.lock() {
        memo.insert(path, stamp, hash, recorded_at);
    }
}

pub(super) struct BuildKey {
    toolchain: TexToolchain,
    executable: PathBuf,
    settings: BuildSettings,
    environment: Vec<(OsString, OsString)>,
    files: Sources,
}

// Scheduling only. A chapter's content hash already forms part of the
// build key. Keep its small, path-independent outline instead of opening
// thousands of unchanged inputs again after an edit.
#[derive(Clone, Copy)]
struct Outline {
    multiple: bool,
    nested: bool,
    needs_full_output: bool,
    digest: blake3::Hash,
}

static OUTLINES: LazyLock<Mutex<HashMap<[u8; 32], Outline>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

impl BuildKey {
    // Keep a bounded proof for edits to .bib data without holding on to
    // the source map. A simultaneous edit to TeX, styles or figures must
    // let LaTeX issue a new request before running the bibliography tool.
    fn other_sources(&self) -> blake3::Hash {
        let mut hash = blake3::Hasher::new();
        for (name, (_, contents)) in &self.files {
            if !super::bibliography::database(Path::new(name)) {
                hash.update(name.as_bytes())
                    .update(&[0])
                    .update(&contents.digest);
            }
        }
        hash.finalize()
    }

    fn has_large_figures(&self) -> bool {
        let mut bytes = 0;
        let mut converted_pixels = 0u64;
        for (name, (stamp, hash)) in &self.files {
            let Some(ext) = Path::new(name).extension() else {
                continue;
            };
            if ext.eq_ignore_ascii_case("png") {
                converted_pixels += u64::from(hash.converted_pixels);
            } else if !["jpg", "jpeg", "pdf"]
                .iter()
                .any(|kind| ext.eq_ignore_ascii_case(kind))
            {
                continue;
            }
            bytes += stamp.size;
        }
        // Expanding a palette or separating transparency can be costly
        // even for charts compressed to a few kilobytes.
        bytes >= 8 * 1024 * 1024 || converted_pixels >= 4 * 1024 * 1024
    }

    pub(super) fn layout_hint(&self, dir: &Path, cancel: &AtomicBool) -> Option<super::LayoutHint> {
        if self.settings.draft_mode {
            return None;
        }
        // XeLaTeX starts a separate PDF converter even for short documents.
        // Other engines benefit most when there are large images to embed
        // or a long pdfLaTeX position map to write.
        const LONG_TEXT: u64 = 256 * 1024;
        let defer_pdf = self.settings.engine == LatexEngine::XeLatex || self.has_large_figures();
        if !defer_pdf
            && (self.settings.engine != LatexEngine::PdfLatex
                || self
                    .files
                    .values()
                    .map(|(stamp, _)| stamp.size)
                    .sum::<u64>()
                    < LONG_TEXT)
        {
            return None;
        }
        // Only look beyond the root if it may read other chapters. A
        // standalone letter can live beside a book in the same project.
        static INPUT: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
            regex::bytes::Regex::new(r"\\(?:input|include|subfile|(?:sub)?import|includefrom)\b")
                .unwrap()
        });
        static MULTIPLE: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
            regex::bytes::Regex::new(
                r"\\(?:tableofcontents|listoffigures|listoftables|lstlistoflistings|listofalgorithms|bibliography|addbibresource|printbibliography|label|pageref|ref|include)\b|\\documentclass(?:\[[^\]\r\n]*\])?\s*\{beamer\}",
            ).unwrap()
        });
        // Babel records language switches and lastpage writes a label.
        // Hyperref normally writes a bookmark file, even for external links.
        static PACKAGES: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
            regex::bytes::Regex::new(
                r"\\(?:usepackage|RequirePackage)\s*(?:\[[^\]]*\]\s*)?\{([^{}%]+)\}",
            )
            .unwrap()
        });
        static NO_BOOKMARKS: LazyLock<regex::bytes::Regex> =
            LazyLock::new(|| regex::bytes::Regex::new(r"\bbookmarks\s*=\s*false\b").unwrap());
        static OUTLINE: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
            regex::bytes::Regex::new(concat!(
                r"\\(?:newpage|clearpage|cleardoublepage|pagebreak|pause)\b|\\begin\s*\{frame\}|",
                r"\\[a-zA-Z]*[cC]ite[a-zA-Z]*\b\*?(?:\s*\[[^\]\r\n]*\]){0,2}\s*(\{[^{}\r\n]*\})|",
                r"\\(?:(?:sub){0,2}section|chapter|part|caption|label|include|bibliography|addbibresource)\b\*?(?:\s*\[[^\]\r\n]*\])?\s*\{[^{}\r\n]*\}",
            )).unwrap()
        });
        let scan = |name: &str, (stamp, hash): &(FileStamp, SourceHash)| -> io::Result<Outline> {
            check_preview_cancel(cancel)?;
            let key = &hash.digest;
            if let Ok(outlines) = OUTLINES.lock()
                && let Some(outline) = outlines.get(key)
            {
                return Ok(*outline);
            }
            let file = build_file(&source_path(dir, name)?)?;
            let size = stamp.size;
            let mut bytes = Vec::with_capacity(size as usize + 1);
            file.take(size + 1).read_to_end(&mut bytes)?;
            if blake3::hash(&bytes).as_bytes() != key {
                return Err(invalid("A chapter changed during layout planning"));
            }
            let mut hash = blake3::Hasher::new();
            for token in OUTLINE.find_iter(&bytes) {
                let token = token.as_bytes();
                // A changed citation note usually keeps the same bibliography.
                // Only extract captures for tokens that may have such notes.
                // TeX still checks the final layout and the actual keys.
                if token.contains(&b'[')
                    && let Some(keys) = OUTLINE.captures(token).and_then(|m| m.get(1))
                {
                    hash.update(b"\\cite").update(keys.as_bytes());
                } else {
                    hash.update(token);
                }
            }
            let bookmarks = std::cell::LazyCell::new(|| !NO_BOOKMARKS.is_match(&bytes));
            let outline = Outline {
                multiple: MULTIPLE.is_match(&bytes)
                    || PACKAGES.captures_iter(&bytes).any(|list| {
                        list[1]
                            .split(|&c| c == b',')
                            .any(|name| match name.trim_ascii() {
                                b"babel" | b"lastpage" => true,
                                b"hyperref" => *bookmarks,
                                _ => false,
                            })
                    }),
                nested: INPUT.is_match(&bytes),
                // Avoid a predictable retry. The recorder still checks the
                // actual inputs, including packages and generated sources.
                needs_full_output: super::PAGE_COUNT.is_match(&bytes)
                    || super::OUTPUT_DEPENDENT.is_match(&bytes)
                    || super::SYNCTEX.is_match(&bytes),
                digest: hash.finalize(),
            };
            if let Ok(mut outlines) = OUTLINES.lock() {
                if outlines.len() >= 2 * MAX_FILES {
                    outlines.clear();
                }
                outlines.insert(*key, outline);
            }
            Ok(outline)
        };
        let root = &self.settings.root_file;
        let file = self.files.get(root)?;
        let root_size = file.0.size;
        let budget = super::PROJECT_SCAN_LIMIT.checked_sub(root_size)?;
        let root_outline = scan(root, file).ok()?;
        if root_outline.needs_full_output {
            return None;
        }
        let files: Vec<_> = self
            .files
            .iter()
            .filter(|(path, _)| {
                root_outline.nested
                    && *path != root
                    && Path::new(path)
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("tex"))
            })
            .collect();
        let chapter_bytes = files.iter().map(|(_, (stamp, _))| stamp.size).sum::<u64>();
        if chapter_bytes > budget || (!defer_pdf && root_size + chapter_bytes < LONG_TEXT) {
            return None;
        }
        let hints = verify_files(&files, |&(name, file)| scan(name, file)).ok()?;
        let mut multiple_passes = root_outline.multiple;
        let mut outline = blake3::Hasher::new();
        outline.update(root_outline.digest.as_bytes());
        for hint in hints {
            if hint.needs_full_output {
                return None;
            }
            multiple_passes |= hint.multiple;
            outline.update(hint.digest.as_bytes());
        }
        Some(super::LayoutHint {
            multiple_passes,
            long_text: root_size + chapter_bytes >= LONG_TEXT,
            outline: outline.finalize(),
        })
    }
}

type Sources = BTreeMap<String, (FileStamp, SourceHash)>;
type Dependencies = BTreeMap<PathBuf, Dependency>;

#[derive(PartialEq, Serialize)]
pub(super) enum Dependency {
    File { resolved: PathBuf, stamp: FileStamp },
    Content { resolved: PathBuf, hash: [u8; 32] },
}

impl Dependency {
    // An NTFS change time can advance independently of an executable's
    // bytes. Check the actual tool at its resolved path. Reuse hashes for
    // settled installations under the same rules as project sources.
    pub(super) fn tool(path: &Path, cancel: &AtomicBool) -> io::Result<Self> {
        let resolved = path.canonicalize()?;
        let mut file = build_file(&resolved)?;
        let stamp = file_stamp(&file)?;
        const MAX_TOOL_BYTES: u64 = 64 * 1024 * 1024;
        if stamp.size > MAX_TOOL_BYTES {
            return Ok(Self::File { resolved, stamp });
        }
        let hash = hash_source_file(
            &resolved,
            &mut file,
            &stamp,
            &AtomicU64::new(MAX_TOOL_BYTES),
            cancel,
        )?;
        Ok(Self::Content {
            resolved,
            hash: hash.digest,
        })
    }
}

// Warm passes need the engine identity and reference digest. Release the
// project and dependency maps as soon as the disk fingerprint is stored.
pub(super) struct CachedBuild {
    executable: PathBuf,
    compiler: Dependency,
    settings: BuildSettings,
    environment: Vec<(OsString, OsString)>,
    other_sources: Option<blake3::Hash>,
    start: WarmStart,
}

pub(super) fn take(dir: &Path) -> Option<CachedBuild> {
    let mut cache = CACHE.lock().ok()?;
    let index = cache.iter().position(|(path, _)| path == dir)?;
    cache.remove(index).map(|(_, build)| build)
}

pub(super) fn remember(dir: &Path, build: CachedBuild) {
    if let Ok(mut cache) = CACHE.lock() {
        cache.retain(|(path, _)| path != dir);
        if cache.len() == MAX_ENTRIES {
            cache.pop_front();
        }
        cache.push_back((dir.to_owned(), build));
    }
}

impl CachedBuild {
    pub(super) fn reusable_aux(
        &self,
        dir: &Path,
        output: &Path,
        key: &BuildKey,
        cancel: &AtomicBool,
    ) -> Option<(super::Start, ReferenceBackup)> {
        if self.settings != key.settings
            || self.environment != key.environment
            || self.executable != key.executable
        {
            return None;
        }
        if Dependency::tool(&key.executable, cancel).ok()? != self.compiler {
            return None;
        }
        let aux = self.start.references;
        let mut backup = ReferenceBackup::default();
        // Build the BibTeX request from the same bytes as the reference
        // digest. Included books can have thousands of separate aux files.
        let mut bibtex = self
            .start
            .bibliography
            .filter(|bib| bib.backend == super::Backend::Bibtex)
            .map(|_| String::new());
        if ReferenceFiles::read_with_backup(output, aux.lists, Some(&mut backup), bibtex.as_mut())?
            != aux
        {
            return None;
        }
        let mut start = super::Start {
            previous: Some(self.start),
            ..Default::default()
        };
        if let Some(bib) = self.start.bibliography {
            let (inputs, request) = bib.validated_inputs(
                dir,
                output,
                &key.toolchain,
                key.settings.engine,
                bibtex,
                cancel,
            )?;
            if inputs != bib.inputs {
                if self.other_sources != Some(key.other_sources()) {
                    return None;
                }
                start.refresh = Some(inputs);
            } else if bib.backend == super::Backend::Biber {
                // The engine recreates the Biber request on every pass.
                backup.keep("main.bcf", request.into_bytes());
            }
        }
        Some((start, backup))
    }
}

#[derive(Serialize, Deserialize)]
struct SavedPreview {
    project: String,
    fingerprint: String,
    // Always verify the actual bytes, even if size and timestamps match.
    pdf_hash: [u8; 32],
    arguments: Vec<OsString>,
    log: String,
}

fn fingerprint(value: &impl Serialize) -> Option<String> {
    // Buffer the serializer's many tiny writes, especially for large
    // projects with thousands of file stamps and hash bytes.
    let mut writer = BufWriter::new(blake3::Hasher::new());
    serde_json::to_writer(&mut writer, value).ok()?;
    Some(writer.into_inner().ok()?.finalize().to_hex().to_string())
}

fn project_fingerprint(key: &BuildKey) -> Option<String> {
    fingerprint(&(
        &key.executable,
        &key.settings.root_file,
        key.settings.engine.name(),
        key.settings.draft_mode,
        &key.environment,
        &key.files,
    ))
}

pub(super) fn try_reuse(
    dir: &Path,
    output: &Path,
    key: &BuildKey,
    cancel: &AtomicBool,
    capture: &mut impl FnMut(&Path, Option<[u8; 32]>) -> Option<[u8; 32]>,
) -> Option<BuildResult> {
    let file = build_file(&output.join(CACHE_FILE)).ok()?;
    let size = file.metadata().ok()?.len();
    if size > MAX_CACHE_BYTES {
        return None;
    }
    // A long build log can contain hundreds of KiB. Parse one bounded
    // slice instead of dispatching a read for each byte of the log.
    let mut bytes = Vec::with_capacity(size as usize + 1);
    if file.take(size + 1).read_to_end(&mut bytes).ok()? as u64 != size {
        return None;
    }
    let saved: SavedPreview = serde_json::from_slice(&bytes).ok()?;
    // A normal edit already proves this is a miss. Avoid probing all the
    // package, font and figure paths from the previous TeX run in that case.
    let project = project_fingerprint(key)?;
    if project != saved.project || check_preview_cancel(cancel).is_err() {
        return None;
    }
    let pdf = output.join("main.pdf");
    let verify_inputs = || {
        let current = dependencies(dir, output, key, cancel).ok()?;
        (saved.fingerprint == fingerprint(&(project, current))?).then_some(())
    };
    let mut read_pdf = || pdf_hash(&pdf, capture(&pdf, Some(saved.pdf_hash)), cancel);
    // For large PDFs, check the recorder and fonts while reading the PDF.
    // Capture stays on the calling thread. Both checks finish under the
    // build lock before a candidate can be returned or replaced.
    let digest = if pdf.symlink_metadata().ok()?.len() >= 4 * 1024 * 1024
        && let Some(pool) = super::workers::pool()
    {
        let mut verified = None;
        let digest = pool.in_place_scope(|scope| {
            scope.spawn(|_| verified = verify_inputs());
            read_pdf()
        });
        verified?;
        digest?
    } else {
        verify_inputs()?;
        check_preview_cancel(cancel).ok()?;
        read_pdf()?
    };
    if digest != saved.pdf_hash || check_preview_cancel(cancel).is_err() {
        return None;
    }
    Some(BuildResult {
        arguments: saved.arguments,
        exit_code: Some(0),
        log: saved.log,
        pdf: Some(pdf),
        cached: true,
        cancelled: false,
    })
}

pub(super) fn forget(output: &Path) {
    // The fingerprint also covers the output files, which are recreated before each build.
    let _ = super::remove_outputs(output, [CACHE_FILE]);
}

pub(super) fn record(
    dir: &Path,
    output: &Path,
    key: BuildKey,
    build: &BuildResult,
    cancel: &AtomicBool,
    captured_hash: Option<[u8; 32]>,
    references: Option<ReferenceState>,
) -> Option<CachedBuild> {
    // The cache stores a path and stamps. The PDF itself stays on disk.
    if build.pdf.is_none() || build.exit_code != Some(0) || check_preview_cancel(cancel).is_err() {
        return None;
    }
    let mut dependencies = dependencies(dir, output, &key, cancel).ok()?;
    // Verify inputs by stamp instead of rehashing the whole project: the
    // reuse check recomputes content hashes before trusting this record,
    // so a stamp-preserving edit during the build still misses there.
    if !sources_unchanged(dir, &key, &dependencies, cancel) {
        return None;
    }
    if let Some(project) = project_fingerprint(&key)
        && let Some(fingerprint) = fingerprint(&(&project, &dependencies))
        && let Some(pdf_hash) = pdf_hash(&output.join("main.pdf"), captured_hash, cancel)
    {
        let saved = SavedPreview {
            project,
            fingerprint,
            pdf_hash,
            arguments: build.arguments.clone(),
            log: build.log.clone(),
        };
        let _ = write_transfer(&output.join(CACHE_FILE), true, |file| {
            let mut writer = BufWriter::new(file);
            serde_json::to_writer(&mut writer, &saved).map_err(io::Error::other)?;
            writer.flush()
        });
    }
    let start = match references {
        Some(ReferenceState::Verified(start)) => Some(start),
        Some(ReferenceState::Inspect {
            bibliography,
            outline,
        }) => recorded_pass(dir, output, key.settings.engine)
            .filter(|pass| !uses_previous_page_count(dir, &pass.sources, cancel).unwrap_or(true))
            .and_then(|pass| pass.warm_start(output, bibliography, outline)),
        None => None,
    }?;
    Some(CachedBuild {
        other_sources: start.bibliography.map(|_| key.other_sources()),
        compiler: dependencies.remove(&key.executable)?,
        executable: key.executable,
        settings: key.settings,
        environment: key.environment,
        start,
    })
}

pub(super) fn build_key(
    dir: &Path,
    settings: &BuildSettings,
    toolchain: &TexToolchain,
    cancel: &AtomicBool,
) -> Option<BuildKey> {
    let environment = tracked_environment(env::vars_os());
    let leaves = project_files(dir, cancel).ok()?;
    let files = read_sources(dir, leaves, cancel).ok()?;
    Some(BuildKey {
        executable: toolchain.executable(settings.engine.name()),
        toolchain: toolchain.clone(),
        settings: settings.clone(),
        environment,
        files,
    })
}

fn tracked_environment_name(name: &str) -> bool {
    [
        "PATH",
        "BIBINPUTS",
        "BIBER",
        "XDG_CONFIG_HOME",
        "APPDATA",
        "BSTINPUTS",
        "TEX",
        "LUAINPUTS",
        "OSFONTDIR",
        "FONTCONFIG",
        "SOURCE_DATE_EPOCH",
        "FORCE_SOURCE_DATE",
        "TZ",
        "WINDIR",
        "HOME",
        "USERPROFILE",
        "LANG",
        "LANGUAGE",
        "LC_",
    ]
    .iter()
    .any(|prefix| name.starts_with(prefix))
}

fn tracked_environment(
    variables: impl IntoIterator<Item = (OsString, OsString)>,
) -> Vec<(OsString, OsString)> {
    let mut environment: Vec<_> = variables
        .into_iter()
        .filter(|(name, _)| tracked_environment_name(&name.to_string_lossy().to_ascii_uppercase()))
        .collect();
    environment.sort_unstable();
    environment
}

fn sources_unchanged(
    dir: &Path,
    key: &BuildKey,
    dependencies: &Dependencies,
    cancel: &AtomicBool,
) -> bool {
    if check_preview_cancel(cancel).is_err() {
        return false;
    }
    let files: Vec<_> = key.files.iter().collect();
    verify_files(&files, |&(path, (stamp, _))| {
        check_preview_cancel(cancel)?;
        // The recorder scan just opened and stamped the sources used by
        // TeX. Reuse that check only for the exact canonical project path.
        // Probe unrecorded files (including newly unused inputs) normally.
        let source = dir.join(path);
        let unchanged = match dependencies.get(super::tool_path(&source)) {
            Some(Dependency::File {
                resolved,
                stamp: current,
            }) if resolved == &source => current == stamp,
            _ => &file_stamp(&build_file(&source_path(dir, path)?)?)? == stamp,
        };
        if !unchanged {
            return Err(invalid("A project input changed during compilation"));
        }
        Ok(())
    })
    .is_ok()
}

fn project_files(dir: &Path, cancel: &AtomicBool) -> io::Result<Vec<String>> {
    fn collect(
        dir: &Path,
        parent: &ProjectFilePath,
        leaves: &mut Vec<String>,
        cancel: &AtomicBool,
    ) -> io::Result<()> {
        visit_project_directory(dir, parent, |_, path, directory| {
            check_preview_cancel(cancel)?;
            if directory {
                collect(dir, &path, leaves, cancel)?;
            } else {
                if leaves.len() >= MAX_FILES {
                    return Err(invalid("Cannot verify the project input set"));
                }
                leaves.push(path.into());
            }
            Ok(())
        })
    }
    let mut leaves = Vec::new();
    collect(dir, &ProjectFilePath::ROOT, &mut leaves, cancel)?;
    Ok(leaves)
}

fn read_sources(dir: &Path, leaves: Vec<String>, cancel: &AtomicBool) -> io::Result<Sources> {
    check_preview_cancel(cancel)?;
    let remaining = AtomicU64::new(MAX_SOURCE_BYTES);
    let values = verify_files(&leaves, |relative| {
        check_preview_cancel(cancel)?;
        let path = source_path(dir, relative)?;
        if path.canonicalize()? != path {
            return Err(invalid("Cannot verify the project input set"));
        }
        let mut file = build_file(&path)?;
        let before = file_stamp(&file)?;
        let hash = hash_source_file(&path, &mut file, &before, &remaining, cancel)?;
        Ok((before, hash))
    })?;
    Ok(leaves.into_iter().zip(values).collect())
}

// Inspect only complete chunks from the first hash buffer. Color-key
// transparency must be declared before the compressed image data.
fn has_color_key(mut chunks: &[u8], key_bytes: u32) -> bool {
    while let Some(chunk) = chunks.first_chunk::<8>() {
        let len = u32::from_be_bytes(chunk[..4].try_into().unwrap());
        // Include the length, four-byte chunk type and trailing CRC.
        let Some(next) = chunks.get((len as usize).saturating_add(12)..) else {
            return false;
        };
        match &chunk[4..] {
            b"tRNS" => return len == key_bytes,
            b"IDAT" | b"IEND" => return false,
            _ => chunks = next,
        }
    }
    false
}

// This is a scheduling estimate. Never allocate from these dimensions.
fn png_pixels_to_convert(header: &[u8]) -> u32 {
    if header.len() < 26 || !header.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR") {
        return 0;
    }
    match header[25] {
        // Indexed color, grayscale with alpha or RGB with alpha.
        3 | 4 | 6 => {}
        0 if has_color_key(&header[8..], 2) => {}
        2 if has_color_key(&header[8..], 6) => {}
        _ => return 0,
    }
    let width = u32::from_be_bytes(header[16..20].try_into().unwrap());
    let height = u32::from_be_bytes(header[20..24].try_into().unwrap());
    width.saturating_mul(height)
}

/// Hash one already-open source file, reusing the memoized hash when the
/// stamp captured from this handle matches a settled previous hash of
/// the same path (see [`crate::file_hash::STABLE_STAMP_AGE`]). Newly hashed files keep the
/// post-read stamp verification: the open handle's stamp catches an
/// in-place change during the read, and reopening the path catches an
/// atomic replacement of the path (rename or directory swap) that the
/// handle, still bound to the old file, cannot see.
fn hash_source_file(
    path: &Path,
    file: &mut File,
    before: &FileStamp,
    budget: &AtomicU64,
    cancel: &AtomicBool,
) -> io::Result<SourceHash> {
    check_preview_cancel(cancel)?;
    // Reserve the whole file before reading, including memo hits.
    budget
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
            left.checked_sub(before.size)
        })
        .map_err(|_| invalid("The project is too large to cache"))?;
    if let Some(hash) = memoized_hash(path, before) {
        return Ok(hash);
    }
    // Timestamp the recording before the first read: a hash recorded
    // after a long read could cross the settling threshold even though
    // the read began inside the stamp's tick, when a same-tick edit to
    // bytes already read could still reproduce the stamp.
    let read_started_at = SystemTime::now();
    let mut hash = blake3::Hasher::new();
    let mut converted_pixels = 0;
    let mut remaining = before.size;
    let mut chunk = [0; 64 * 1024];
    loop {
        check_preview_cancel(cancel)?;
        let bytes = match file.read(&mut chunk) {
            Ok(0) => break,
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if remaining == before.size {
            converted_pixels = png_pixels_to_convert(&chunk[..bytes]);
        }
        let Some(left) = remaining.checked_sub(bytes as u64) else {
            return Err(invalid("A project input changed during verification"));
        };
        remaining = left;
        hash.update(&chunk[..bytes]);
    }
    if remaining != 0 || before != &file_stamp(file)? || before != &file_stamp(&build_file(path)?)?
    {
        return Err(invalid("A project input changed during verification"));
    }
    let source = SourceHash {
        digest: *hash.finalize().as_bytes(),
        converted_pixels,
    };
    remember_hash(path.to_owned(), before.clone(), source, read_started_at);
    Ok(source)
}

fn open_dependency(path: &Path) -> io::Result<(PathBuf, File)> {
    // On Windows, canonicalize opens a handle just to query its path.
    // Ask the handle we already checked for its final name instead.
    #[cfg(windows)]
    if let Ok(file) = build_file(path) {
        use std::os::windows::{ffi::OsStringExt, io::AsRawHandle};
        use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;
        let mut name = [0; 512];
        // SAFETY: file owns the live handle. name is writable for exactly
        // the advertised number of UTF-16 code units.
        let len = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle(),
                name.as_mut_ptr(),
                name.len() as u32,
                0,
            )
        } as usize;
        if (1..name.len()).contains(&len) {
            return Ok((OsString::from_wide(&name[..len]).into(), file));
        }
    }
    // Preserve link resolution for installed packages and fonts. Long
    // paths and filesystems without handle names take the same path.
    let resolved = path.canonicalize()?;
    let file = build_file(&resolved)?;
    Ok((resolved, file))
}

fn dependencies(
    dir: &Path,
    output: &Path,
    key: &BuildKey,
    cancel: &AtomicBool,
) -> io::Result<Dependencies> {
    let executable = &key.executable;
    let recorder = output.join("main.fls");
    let mut text = String::new();
    build_file(&recorder)?
        .take(MAX_RECORDER_BYTES + 1)
        .read_to_string(&mut text)?;
    if text.len() as u64 > MAX_RECORDER_BYTES {
        return Err(invalid("The compiler dependency record is too large"));
    }
    // The PDF gets a full content check under the build lock. Its NTFS
    // change time can advance after TeX exits with every byte unchanged.
    // Keep any PDF that TeX actually read in the recorder inputs below.
    let sync = output.join("main.synctex.gz");
    let mut paths = BTreeSet::from([
        executable.to_owned(),
        recorder,
        output.join("main.log"),
        sync.clone(),
    ]);
    // Reference outputs are stamped unconditionally (when present) instead
    // of only when a later pass happens to record them as inputs: a toc
    // tampered with between builds must miss, and a toc deleted after the
    // record changes the dependency set either way.
    let present = |paths: &mut BTreeSet<PathBuf>, name: &str| -> io::Result<bool> {
        let path = output.join(name);
        match path.symlink_metadata() {
            Ok(_) => {
                paths.insert(super::tool_path(&path).to_owned());
                Ok(true)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    };
    present(&mut paths, "main.aux")?;
    for name in CONTENT_LISTS {
        present(&mut paths, name)?;
    }
    let has_bbl = present(&mut paths, "main.bbl")?;
    let has_bcf = present(&mut paths, "main.bcf")?;
    // TeX's recorder does not cover the inputs BibTeX or Biber read, so a
    // bibliography build is only cacheable when every .bib/.bst input can
    // be named from the aux/bcf and resolved to one regular file. Any
    // doubt fails here and the build simply runs again.
    let mut bibliography_tool = None;
    if has_bcf || has_bbl {
        let inputs = bibliography_inputs(dir, output, executable, has_bcf, None, cancel)?;
        // Use the recorder's spelling of Windows paths when safe. The
        // same chapter .aux can appear in both the bibliography and .fls.
        // Count it once against the file limit and open it once below.
        paths.extend(
            inputs
                .files
                .into_iter()
                .chain(inputs.chapters)
                .map(|path| super::tool_path(&path).to_owned()),
        );
        let tool = key
            .toolchain
            .executable(if has_bcf { "biber" } else { "bibtex" });
        paths.insert(tool.clone());
        bibliography_tool = Some(tool);
    }
    let mut last_input = None;
    for line in text.lines().filter_map(|line| line.strip_prefix("INPUT ")) {
        check_preview_cancel(cancel)?;
        // TeX often records several consecutive probes for each figure.
        if last_input.replace(line) == Some(line) {
            continue;
        }
        paths.insert(recorder_path(dir, line));
        if paths.len() > MAX_FILES {
            return Err(invalid("Too many compiler dependencies"));
        }
    }
    if last_input.is_none() {
        return Err(invalid("No compiler dependencies were recorded"));
    }
    let paths: Vec<_> = paths.into_iter().collect();
    let values = verify_files(&paths, |path| {
        check_preview_cancel(cancel)?;
        if path == executable || Some(path) == bibliography_tool.as_ref() {
            return Dependency::tool(path, cancel);
        }
        // System TeX distributions can use symlinks for engines and fonts.
        // Include the target path in the stamp so a retargeted link misses.
        let (resolved, mut file) = open_dependency(path)?;
        if path == &sync {
            // SyncTeX's final rename can also settle after the process
            // exits. Verify all compressed bytes under the build lock.
            let hash = content_hash(&mut file, super::synctex::MAX_SYNC_BYTES, cancel)?;
            return Ok(Dependency::Content { resolved, hash });
        }
        let stamp = file_stamp(&file)?;
        Ok(Dependency::File { resolved, stamp })
    })?;
    Ok(paths.into_iter().zip(values).collect())
}

// Preview builds already hashed the exact bytes retained under the build
// lock. Headless builds still need a bounded streaming digest.
fn pdf_hash(path: &Path, captured: Option<[u8; 32]>, cancel: &AtomicBool) -> Option<[u8; 32]> {
    captured
        .or_else(|| content_hash(&mut build_file(path).ok()?, MAX_SNAPSHOT_PDF_BYTES, cancel).ok())
}

fn content_hash(file: &mut File, limit: u64, cancel: &AtomicBool) -> io::Result<[u8; 32]> {
    let length = file.metadata()?.len();
    if length > limit {
        return Err(invalid("The build output is too large to cache"));
    }
    super::copy_and_hash_output(file, length, &[], &mut io::sink(), cancel)
}

pub(super) struct BibliographyInputs {
    pub(super) request: String,
    pub(super) files: BTreeSet<PathBuf>,
    chapters: Vec<PathBuf>,
}

pub(super) fn bibliography_inputs(
    dir: &Path,
    output: &Path,
    executable: &Path,
    has_bcf: bool,
    bibtex: Option<String>,
    cancel: &AtomicBool,
) -> io::Result<BibliographyInputs> {
    let unverifiable = || invalid("Bibliography dependencies cannot be verified");
    // A bare database name may require a recursive BIBINPUTS search.
    // Share one listing within this verification only. A later request
    // must notice a new file that makes a formerly unique name ambiguous.
    let leaves = OnceLock::new();
    let resolve = |name: &str, style| {
        check_preview_cancel(cancel)?;
        resolve_bibliography_input(dir, output, executable, name, style, || {
            leaves
                .get_or_init(|| project_files(dir, cancel).ok())
                .as_deref()
        })
        .ok_or_else(unverifiable)
    };
    let databases = |mut names: Vec<String>| -> io::Result<BTreeSet<PathBuf>> {
        names.sort_unstable();
        names.dedup();
        if names.is_empty() || names.len() > MAX_FILES {
            return Err(unverifiable());
        }
        Ok(verify_files(&names, |name| resolve(name, false))?
            .into_iter()
            .collect())
    };
    if has_bcf {
        // Biber: the .bcf names its datasources. The .bcf itself is
        // already stamped as a build output above.
        let bcf = read_bounded_text(&output.join("main.bcf"), AUX_SCAN_LIMIT as u64)?;
        return Ok(BibliographyInputs {
            files: databases(bcf_datasources(&bcf))?,
            request: bcf,
            chapters: Vec::new(),
        });
    }
    let (aux, chapters) = if let Some(request) = bibtex {
        // Only a warm-start check supplies a request. A new dependency
        // record always reads and stamps all of the chapter paths below.
        (request, Vec::new())
    } else {
        let main = read_bounded_text(&output.join("main.aux"), AUX_SCAN_LIMIT as u64)?;
        let mut remaining = (AUX_SCAN_LIMIT - main.len()) as u64;
        let chapters = chapters::read(output, &main, &mut remaining)?;
        let request = chapters::bibtex_request(&main, &chapters)?;
        (
            request,
            chapters.keys().map(|name| output.join(name)).collect(),
        )
    };
    let mut names = Vec::new();
    for value in braced_values(&aux, "bibdata") {
        names.extend(
            value
                .split(',')
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(ToOwned::to_owned),
        );
    }
    let styles = braced_values(&aux, "bibstyle");
    if styles.len() != 1 || env::var_os("BSTINPUTS").is_some_and(|value| !value.is_empty()) {
        return Err(unverifiable());
    }
    let mut files = databases(names)?;
    files.insert(resolve(&styles[0], true)?);
    Ok(BibliographyInputs {
        request: aux,
        files,
        chapters,
    })
}

pub(super) fn read_bounded_text(path: &Path, limit: u64) -> io::Result<String> {
    let mut bytes = Vec::new();
    build_file(path)?.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(invalid("Bibliography dependencies cannot be verified"));
    }
    String::from_utf8(bytes).map_err(|_| invalid("Bibliography dependencies cannot be verified"))
}

fn braced_values(text: &str, command: &str) -> Vec<String> {
    let needle = format!("\\{command}{{");
    let mut values = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find(&needle) {
        rest = &rest[start + needle.len()..];
        let Some(end) = rest.find('}') else {
            break;
        };
        values.push(rest[..end].trim().to_owned());
        rest = &rest[end + 1..];
    }
    values
}

fn bcf_datasources(bcf: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut rest = bcf;
    while let Some(open) = rest.find('<') {
        rest = &rest[open..];
        let Some(close) = rest.find('>') else {
            break;
        };
        let tag = &rest[1..close];
        let name = tag
            .trim_start_matches('/')
            .split_whitespace()
            .next()
            .unwrap_or_default();
        let element = name.rsplit(':').next().unwrap_or_default();
        if element == "datasource" && !tag.ends_with('/') {
            let after = &rest[close + 1..];
            if let Some(end) = after.find('<') {
                let value = after[..end].trim();
                if !value.is_empty() {
                    names.push(value.to_owned());
                }
            }
        }
        rest = &rest[close + 1..];
    }
    names
}

fn resolve_bibliography_input<'a>(
    dir: &Path,
    output: &Path,
    executable: &Path,
    name: &str,
    style: bool,
    project: impl FnOnce() -> Option<&'a [String]>,
) -> Option<PathBuf> {
    let name = name.trim().trim_matches('"').replace('\\', "/");
    if name.is_empty() {
        return None;
    }
    let mut variants = vec![name.clone()];
    if !name.rsplit('/').next().unwrap_or_default().contains('.') {
        let extension = if style { "bst" } else { "bib" };
        variants.push(format!("{name}.{extension}"));
    }
    // BibTeX runs in the output directory and searches BSTINPUTS (`.`
    // first) for styles; only BIBINPUTS gets the project directory, so a
    // project-root .bst is never the file BibTeX read and must not be
    // stamped in its place. Styles resolve from the output directory or
    // the distribution roots below, else they stay unverifiable.
    let bases: Vec<PathBuf> = if Path::new(&name).is_absolute() {
        vec![PathBuf::new()]
    } else if style {
        vec![output.to_path_buf()]
    } else {
        vec![dir.to_path_buf(), output.to_path_buf()]
    };
    let mut direct = bases
        .iter()
        .flat_map(|base| variants.iter().map(move |variant| base.join(variant)))
        .filter(|candidate| candidate.is_file());
    if let Some(candidate) = direct.next() {
        return direct.next().is_none().then_some(candidate);
    }
    // BIBINPUTS includes the project directory recursively (dir//), so a
    // bare name may live in a nested folder. Accept only a unique match.
    // Styles skip this search: the project directory is not in BSTINPUTS.
    if !style && !Path::new(&name).is_absolute() {
        let mut matches = Vec::new();
        for leaf in project()? {
            for variant in &variants {
                if leaf
                    .strip_suffix(variant)
                    .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with('/'))
                {
                    if let Ok(path) = source_path(dir, leaf) {
                        matches.push(path);
                    }
                    break;
                }
            }
        }
        if matches.len() == 1 {
            return matches.pop();
        }
        if matches.len() > 1 {
            return None;
        }
    }
    if !style {
        return None;
    }
    // Styles usually come from the TeX distribution beside the engine or
    // from a per-user texmf tree; search those roots directly.
    for variant in &variants {
        let file_name = variant.rsplit('/').next()?;
        for ancestor in executable.ancestors() {
            for candidate in [
                ancestor.join("bibtex/bst").join(file_name),
                ancestor.join("bibtex/bst/base").join(file_name),
                ancestor.join("texmf-dist/bibtex/bst/base").join(file_name),
                ancestor
                    .join("share/texmf-dist/bibtex/bst/base")
                    .join(file_name),
            ] {
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
        for home in ["HOME", "USERPROFILE"] {
            if let Some(root) = env::var_os(home).filter(|value| !value.is_empty()) {
                for candidate in [
                    PathBuf::from(&root)
                        .join("texmf/bibtex/bst")
                        .join(file_name),
                    PathBuf::from(&root)
                        .join(".texmf/bibtex/bst")
                        .join(file_name),
                ] {
                    if candidate.is_file() {
                        return Some(candidate);
                    }
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_hash::STABLE_STAMP_AGE;
    use crate::tex::LatexEngine;
    use std::fs;

    #[test]
    fn recorded_inputs_keep_their_resolved_name_and_reject_hard_links() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().canonicalize().unwrap();
        let source = dir.join("Carte été.tex");
        fs::write(&source, "A map").unwrap();
        let path = crate::tex::tool_path(&source);
        let (name, file) = open_dependency(path).unwrap();
        assert_eq!(name, path.canonicalize().unwrap());
        assert_eq!(std::io::read_to_string(file).unwrap(), "A map");

        fs::hard_link(&source, dir.join("other.tex")).unwrap();
        assert!(open_dependency(path).is_err());
        let sources = BTreeSet::from([path.to_owned()]);
        assert!(uses_previous_page_count(&dir, &sources, &AtomicBool::new(false)).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn long_dependency_paths_are_never_truncated() {
        let temp = tempfile::tempdir().unwrap();
        let mut dir = temp.path().canonicalize().unwrap();
        for _ in 0..6 {
            dir.push("x".repeat(92));
        }
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("map.tex");
        fs::write(&path, "A map").unwrap();
        let (name, file) = open_dependency(&path).unwrap();
        assert_eq!(name, path.canonicalize().unwrap());
        assert_eq!(std::io::read_to_string(file).unwrap(), "A map");
    }

    #[test]
    fn recorded_packages_follow_symlinks_and_read_the_target() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().canonicalize().unwrap();
        let target = dir.join("package.sty");
        let link = dir.join("shortcut.sty");
        fs::write(&target, r"\PreviousTotalPages").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &link).unwrap();
        #[cfg(windows)]
        match std::os::windows::fs::symlink_file(&target, &link) {
            Ok(()) => {}
            Err(error)
                if error.kind() == io::ErrorKind::PermissionDenied
                    || error.raw_os_error() == Some(1314) =>
            {
                return;
            }
            Err(error) => panic!("Could not create test link. {error}"),
        }
        let (name, file) = open_dependency(&link).unwrap();
        assert_eq!(name, target.canonicalize().unwrap());
        assert_eq!(
            std::io::read_to_string(file).unwrap(),
            r"\PreviousTotalPages"
        );
        let sources = BTreeSet::from([link]);
        assert!(uses_previous_page_count(&dir, &sources, &AtomicBool::new(false)).unwrap());
    }

    #[test]
    fn png_pixel_estimates_include_palettes_and_alpha_channels() {
        let mut header = *b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\x08\0\0\0\x06\0\x08\x06";
        assert_eq!(png_pixels_to_convert(&header), 2048 * 1536);
        assert_eq!(png_pixels_to_convert(&header[..25]), 0);
        header[25] = 2; // opaque RGB
        assert_eq!(png_pixels_to_convert(&header), 0);
        header[25] = 3; // indexed color
        assert_eq!(png_pixels_to_convert(&header), 2048 * 1536);
        header[25] = 4; // grayscale with alpha
        assert_eq!(png_pixels_to_convert(&header), 2048 * 1536);
        header[16..24].fill(0xff);
        assert_eq!(png_pixels_to_convert(&header), u32::MAX);
        header[12] = b'X';
        assert_eq!(png_pixels_to_convert(&header), 0);
    }

    #[test]
    fn color_keys_must_fit_the_first_buffer_and_precede_image_data() {
        // Complete IHDR for non-interlaced 8-bit RGB. CRCs are placeholders.
        let rgb = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\x08\0\0\0\x06\0\x08\x02\0\0\0\0\0\0\0";
        let key = b"\0\0\0\x06tRNS\0\xff\0\xff\0\xff\0\0\0\0";
        let image = |prefix: &[u8]| [rgb.as_slice(), prefix, key].concat();
        let pixels = 2048 * 1536;
        assert_eq!(png_pixels_to_convert(&image(b"")), pixels);
        assert_eq!(
            png_pixels_to_convert(&image(b"\0\0\0\x01sRGB\0\0\0\0\0")),
            pixels
        );
        for prefix in [
            b"\0\0\0\0IDAT\0\0\0\0".as_slice(),
            b"\0\0\0\0IEND\0\0\0\0",
            b"\xff\xff\xff\xfftEXt",
            b"\0\0\0\x04tRNS\0\0\0\0\0\0\0\0",
        ] {
            assert_eq!(png_pixels_to_convert(&image(prefix)), 0);
        }
        let mut data = image(b"");
        for length in 0..data.len() {
            assert_eq!(png_pixels_to_convert(&data[..length]), 0);
        }
        data[25] = 0;
        assert_eq!(png_pixels_to_convert(&data), 0);
        data[36] = 2;
        data.truncate(data.len() - 4);
        assert_eq!(png_pixels_to_convert(&data), pixels);
    }

    #[test]
    fn image_hints_survive_memo_hits_without_changing_the_preview_fingerprint() {
        use std::io::Seek;
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().canonicalize().unwrap();
        let path = dir.join("chart.PNG");
        let header = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\x08\0\0\0\x06\0\x08\x06";
        fs::write(&path, header).unwrap();
        let cancel = AtomicBool::new(false);
        let settings = BuildSettings {
            root_file: "main.tex".into(),
            engine: LatexEngine::PdfLatex,
            draft_mode: false,
        };
        let toolchain = TexToolchain::from_bin(dir.clone()).unwrap();
        let mut key = build_key(&dir, &settings, &toolchain, &cancel).unwrap();
        let (stamp, source) = key.files["chart.PNG"].clone();
        assert_eq!(source.converted_pixels, 2048 * 1536);
        assert_eq!(
            fingerprint(&source),
            fingerprint(blake3::hash(header).as_bytes())
        );
        assert!(!key.has_large_figures());
        key.files
            .insert("another.png".into(), (stamp.clone(), source));
        assert!(key.has_large_figures());
        key.settings.engine = LatexEngine::LuaLatex;
        assert!(key.has_large_figures());
        remember_hash(
            path.clone(),
            stamp.clone(),
            source,
            stamp.latest() + STABLE_STAMP_AGE,
        );
        let mut file = build_file(&path).unwrap();
        let hit = hash_source_file(
            &path,
            &mut file,
            &stamp,
            &AtomicU64::new(MAX_SOURCE_BYTES),
            &cancel,
        )
        .unwrap();
        assert_eq!(hit, source);
        assert_eq!(file.stream_position().unwrap(), 0);
    }

    #[test]
    fn project_scan_checks_nested_sources_and_excludes_internal_files() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().canonicalize().unwrap();
        for subdir in ["chapters/figures", ".refract-build", "chapters/.hidden"] {
            fs::create_dir_all(dir.join(subdir)).unwrap();
        }
        for file in [
            ".refract.json",
            ".refract-build/main.pdf",
            "chapters/.hidden/source.tex",
            "chapters/figures/Plot.PNG",
            "chapters/one.tex",
            "main.tex",
        ] {
            fs::write(dir.join(file), file).unwrap();
        }
        let cancel = AtomicBool::new(false);
        let scan = || read_sources(&dir, project_files(&dir, &cancel)?, &cancel);
        let sources = scan().unwrap();
        assert_eq!(
            sources.keys().map(String::as_str).collect::<Vec<_>>(),
            ["chapters/figures/Plot.PNG", "chapters/one.tex", "main.tex"]
        );
        for (name, (_, source)) in sources {
            assert_eq!(&source.digest, blake3::hash(name.as_bytes()).as_bytes());
        }
        // A hard link may look like an ordinary file during enumeration.
        // The independent handle checks must still reject the project.
        fs::hard_link(dir.join("main.tex"), dir.join("chapters/copy.tex")).unwrap();
        assert!(scan().is_err());
        cancel.store(true, Ordering::Relaxed);
        assert_eq!(
            project_files(&dir, &cancel).unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
    }

    #[test]
    fn counts_chapter_inputs_once_across_the_recorder_and_bibliography() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().canonicalize().unwrap();
        let output = dir.join(".refract-build");
        let toolchain = TexToolchain::from_bin(dir.join(".bin")).unwrap();
        fs::create_dir(&output).unwrap();
        fs::create_dir_all(toolchain.bin()).unwrap();
        for tool in ["pdflatex", "bibtex"] {
            fs::write(toolchain.executable(tool), tool).unwrap();
        }
        fs::write(dir.join("refs.bib"), "database").unwrap();
        fs::write(dir.join("main.tex"), r"\include{part}").unwrap();
        for (file, bytes) in [
            (
                "main.aux",
                "\\@input{part.aux}\n\\bibstyle{plain}\n\\bibdata{refs}\n",
            ),
            ("part.aux", r"\citation{source}"),
            ("plain.bst", "style"),
            ("main.bbl", "formatted"),
            ("main.log", "log"),
            ("main.synctex.gz", "positions"),
            (
                "main.fls",
                "INPUT ./main.tex\nINPUT .refract-build/main.aux\nINPUT .refract-build/part.aux\n",
            ),
        ] {
            fs::write(output.join(file), bytes).unwrap();
        }
        let settings = BuildSettings {
            root_file: "main.tex".into(),
            engine: LatexEngine::PdfLatex,
            draft_mode: false,
        };
        let cancel = AtomicBool::new(false);
        let key = build_key(&dir, &settings, &toolchain, &cancel).unwrap();
        let deps = dependencies(&dir, &output, &key, &cancel).unwrap();
        for file in ["main.aux", "part.aux"] {
            assert_eq!(deps.keys().filter(|path| path.ends_with(file)).count(), 1);
        }
    }

    #[test]
    fn recursive_bibliography_lookup_requires_one_matching_path() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().canonicalize().unwrap();
        let output = dir.join(".refract-build");
        fs::create_dir(&output).unwrap();
        fs::create_dir(dir.join("papers")).unwrap();
        fs::create_dir(dir.join("books")).unwrap();
        let found = dir.join("papers/refs.bib");
        fs::write(&found, "paper").unwrap();
        fs::write(dir.join("books/morerefs.bib"), "unrelated").unwrap();
        let mut expected = BTreeSet::from([found]);
        let mut request = String::new();
        for index in 0..16 {
            let name = format!("source{index}.bib");
            let nested = dir.join("papers").join(&name);
            fs::write(&nested, "another database").unwrap();
            expected.insert(nested);
            request.push_str(&format!("<bcf:datasource>{name}</bcf:datasource>"));
        }
        request.push_str("<bcf:datasource>refs</bcf:datasource>".repeat(2).as_str());
        fs::write(output.join("main.bcf"), &request).unwrap();
        let cancel = AtomicBool::new(false);
        let resolve =
            || bibliography_inputs(&dir, &output, Path::new("pdflatex"), true, None, &cancel);
        let verified = resolve().unwrap();
        assert_eq!(verified.files, expected);
        assert_eq!(verified.request, request);
        fs::write(dir.join("books/refs.bib"), "book").unwrap();
        assert!(resolve().is_err());
        fs::remove_file(dir.join("books/refs.bib")).unwrap();
        fs::remove_file(dir.join("papers/source15.bib")).unwrap();
        assert!(resolve().is_err());
        cancel.store(true, Ordering::Relaxed);
        assert_eq!(resolve().err().unwrap().kind(), io::ErrorKind::Interrupted);
    }

    #[test]
    fn tracks_windir_home_and_locale_variables() {
        let variables = [
            ("PATH", "/bin"),
            ("WINDIR", r"C:\Windows"),
            ("HOME", "/home/paper"),
            ("USERPROFILE", r"C:\Users\paper"),
            ("LANG", "en_US.UTF-8"),
            ("LC_TIME", "de_DE.UTF-8"),
            ("LANGUAGE", "de"),
            ("UNRELATED", "ignored"),
        ]
        .into_iter()
        .map(|(name, value)| (OsString::from(name), OsString::from(value)))
        .collect::<Vec<_>>();
        let tracked = tracked_environment(variables);
        let names: Vec<String> = tracked
            .iter()
            .map(|(name, _)| name.to_string_lossy().into_owned())
            .collect();
        for expected in [
            "PATH",
            "WINDIR",
            "HOME",
            "USERPROFILE",
            "LANG",
            "LC_TIME",
            "LANGUAGE",
        ] {
            assert!(names.iter().any(|name| name == expected), "{expected}");
        }
        assert!(!names.iter().any(|name| name == "UNRELATED"));
    }

    #[test]
    fn a_windir_change_changes_the_cache_fingerprint() {
        let key = |windir: &str| BuildKey {
            executable: PathBuf::from("pdflatex"),
            toolchain: TexToolchain::from_bin(std::env::current_dir().unwrap()).unwrap(),
            settings: BuildSettings {
                root_file: "main.tex".into(),
                engine: LatexEngine::PdfLatex,
                draft_mode: false,
            },
            environment: vec![(OsString::from("WINDIR"), OsString::from(windir))],
            files: BTreeMap::new(),
        };
        let before = project_fingerprint(&key(r"C:\Windows")).unwrap();
        let same = project_fingerprint(&key(r"C:\Windows")).unwrap();
        let changed = project_fingerprint(&key(r"D:\WinNT")).unwrap();
        assert_eq!(before, same);
        assert_ne!(before, changed);
    }

    #[test]
    fn refuses_to_cache_a_partial_bibtex_input_set() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("build");
        fs::create_dir(&output).unwrap();
        fs::write(dir.path().join("references.bib"), "").unwrap();
        fs::write(output.join("plain.bst"), "").unwrap();
        fs::write(
            output.join("main.aux"),
            r"\bibdata{references}\bibstyle{plain}\@input{chapter.aux}",
        )
        .unwrap();
        assert!(
            bibliography_inputs(
                dir.path(),
                &output,
                Path::new("pdflatex"),
                false,
                None,
                &AtomicBool::new(false)
            )
            .is_err()
        );
    }

    #[test]
    fn parses_bibliography_inputs_from_aux_and_bcf() {
        let aux = "\\relax\n\\bibdata{references, extra}\n\\bibstyle{plain}\n";
        let data: Vec<String> = braced_values(aux, "bibdata")
            .iter()
            .flat_map(|value| value.split(',').map(|part| part.trim().to_owned()))
            .collect();
        assert_eq!(data, ["references", "extra"]);
        assert_eq!(braced_values(aux, "bibstyle"), ["plain"]);
        let bcf = "<bcf:controlfile><bcf:section><bcf:datasource type=\"bibdata\" \
                   datatype=\"bibtex\">refs.bib</bcf:datasource></bcf:section></bcf:controlfile>";
        assert_eq!(bcf_datasources(bcf), ["refs.bib"]);
    }

    #[test]
    fn hash_memo_hit_skips_reading_for_a_settled_stamp() {
        use std::io::Seek;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("figure.bin");
        let cancel = AtomicBool::new(false);
        let remaining = AtomicU64::new(MAX_SOURCE_BYTES);

        fs::write(&path, b"figure-v1").unwrap();
        let mut file = build_file(&path).unwrap();
        let stamp = file_stamp(&file).unwrap();
        let first = hash_source_file(&path, &mut file, &stamp, &remaining, &cancel).unwrap();
        assert!(HASH_MEMO.lock().unwrap().contains(&path));
        assert_eq!(first.digest, *blake3::hash(b"figure-v1").as_bytes());
        assert!(file.stream_position().unwrap() > 0, "first hash must read");

        // Record the hash as settled (recorded STABLE_STAMP_AGE after
        // the stamp), as a later compile of this unchanged file would.
        HASH_MEMO.lock().unwrap().insert(
            path.clone(),
            stamp.clone(),
            first,
            stamp.latest() + STABLE_STAMP_AGE,
        );

        // A fresh handle on the unchanged file captures the same stamp,
        // hits the memo, and is never read.
        let mut fresh = build_file(&path).unwrap();
        let fresh_stamp = file_stamp(&fresh).unwrap();
        assert_eq!(fresh_stamp, stamp);
        let hit = hash_source_file(&path, &mut fresh, &fresh_stamp, &remaining, &cancel).unwrap();
        assert_eq!(hit, first);
        assert_eq!(fresh.stream_position().unwrap(), 0);

        // Cancellation is honored even on a settled memo hit and does not
        // consume budget.
        let cancelled = AtomicBool::new(true);
        let untouched = AtomicU64::new(MAX_SOURCE_BYTES);
        let err =
            hash_source_file(&path, &mut fresh, &fresh_stamp, &untouched, &cancelled).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        assert_eq!(untouched.load(Ordering::Relaxed), MAX_SOURCE_BYTES);

        // A changed stamp (here guaranteed by the different size) misses
        // the memo and hashes the current bytes.
        fs::write(&path, b"figure-v3-longer").unwrap();
        let mut changed = build_file(&path).unwrap();
        let changed_stamp = file_stamp(&changed).unwrap();
        assert_ne!(changed_stamp, stamp);
        let rehashed =
            hash_source_file(&path, &mut changed, &changed_stamp, &remaining, &cancel).unwrap();
        assert_eq!(
            rehashed.digest,
            *blake3::hash(b"figure-v3-longer").as_bytes()
        );
        assert_ne!(rehashed, first);
    }

    #[test]
    fn settled_large_figures_still_count_against_the_project_budget() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.jpg");
        let length = 160 * 1024 * 1024;
        File::create(&path).unwrap().set_len(length).unwrap();
        let mut file = build_file(&path).unwrap();
        let stamp = file_stamp(&file).unwrap();
        let settled = stamp.latest() + STABLE_STAMP_AGE;
        let expected = SourceHash {
            digest: [1; 32],
            converted_pixels: 0,
        };
        remember_hash(path.clone(), stamp.clone(), expected, settled);
        let cancel = AtomicBool::new(false);
        let remaining = AtomicU64::new(MAX_SOURCE_BYTES);
        let hash = hash_source_file(&path, &mut file, &stamp, &remaining, &cancel).unwrap();
        assert_eq!(hash, expected);
        assert_eq!(remaining.load(Ordering::Relaxed), MAX_SOURCE_BYTES - length);
        let short = AtomicU64::new(length - 1);
        assert!(hash_source_file(&path, &mut file, &stamp, &short, &cancel).is_err());
    }

    #[test]
    fn hash_miss_rejects_a_path_replaced_during_hashing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("figure.bin");
        let cancel = AtomicBool::new(false);
        let remaining = AtomicU64::new(MAX_SOURCE_BYTES);

        fs::write(&path, b"figure-v1").unwrap();
        let mut file = build_file(&path).unwrap();
        let stamp = file_stamp(&file).unwrap();
        // Atomically replace the path's contents while the original
        // handle is still open: the handle keeps validating against the
        // old file, so only reopening the path can see the swap.
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"figure-v2-longer").unwrap();
        let error = hash_source_file(&path, &mut file, &stamp, &remaining, &cancel)
            .err()
            .unwrap();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(
            error.to_string().contains("changed during verification"),
            "{error}"
        );
    }
}
