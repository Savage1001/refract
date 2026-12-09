use super::{
    AUX_SCAN_LIMIT, BuildResult, BuildSettings, CONTENT_LISTS, MAX_SNAPSHOT_PDF_BYTES,
    ReferenceFiles, build_file, check_preview_cancel, invalid, recorded_pass, recorder_path,
    uses_previous_page_count, write_transfer,
};
use crate::{ProjectEntry, read_project_entries, source_path};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    env,
    ffi::OsString,
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex, atomic::AtomicBool},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const MAX_ENTRIES: usize = 3;
const MAX_FILES: usize = 10_000;
const MAX_SOURCE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_RECORDER_BYTES: u64 = 8 * 1024 * 1024;
const CACHE_FILE: &str = "preview-v1.json";
const MAX_CACHE_BYTES: u64 = 2 * 1024 * 1024;

static CACHE: Mutex<VecDeque<(PathBuf, CachedBuild)>> = Mutex::new(VecDeque::new());

const MAX_HASH_MEMO_ENTRIES: usize = 1024;

/// How long after a stamp's latest time a hash must have been recorded
/// before a memo hit is trusted. Some filesystems report coarse
/// timestamps (Linux multigrain ticks, FAT's two-second resolution), so
/// a same-size edit made inside the same tick can reproduce the whole
/// stamp. An edit after a hash recorded at least this long after the
/// stamp cannot land in the stamp's tick, so only then does a stamp
/// match prove the bytes are unchanged. Fresher files simply rehash and
/// re-record on each compile until a recording is settled.
const STABLE_STAMP_AGE: Duration = Duration::from_secs(2);

struct MemoEntry {
    hash: [u8; 32],
    recorded_at: SystemTime,
}

/// Bounded memo of source content hashes, one stamp and entry per
/// path. Recording a path again overwrites its previous stamp, so
/// stale stamps for edited files never accumulate against the bound.
///
/// Recomputing a build key used to re-read and re-hash every project file
/// on every compile, which is dominated by large binary figures. A
/// settled stamp match (see [`STABLE_STAMP_AGE`]) means the bytes are
/// unchanged, so the remembered hash can be reused without touching the
/// file contents.
struct HashMemo {
    entries: HashMap<PathBuf, (FileStamp, MemoEntry)>,
    /// Insertion order of the paths in `entries`, oldest first, so
    /// eviction drops the least recently inserted path. Hits and
    /// overwrites do not reorder: access is a cyclic scan over the same
    /// project files each compile, so promotion would only tax the
    /// fast path it exists to serve.
    order: VecDeque<PathBuf>,
    capacity: usize,
}

impl HashMemo {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            capacity,
        }
    }

    fn get(&self, path: &Path, stamp: &FileStamp) -> Option<[u8; 32]> {
        let (recorded_stamp, entry) = self.entries.get(path)?;
        if recorded_stamp != stamp {
            return None;
        }
        let settled = entry
            .recorded_at
            .duration_since(stamp.latest())
            .is_ok_and(|age| age >= STABLE_STAMP_AGE);
        settled.then_some(entry.hash)
    }

    fn insert(&mut self, path: PathBuf, stamp: FileStamp, hash: [u8; 32], recorded_at: SystemTime) {
        if !self.entries.contains_key(&path) {
            self.order.push_back(path.clone());
        }
        self.entries
            .insert(path, (stamp, MemoEntry { hash, recorded_at }));
        while self.entries.len() > self.capacity {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }
}

static HASH_MEMO: LazyLock<Mutex<HashMemo>> =
    LazyLock::new(|| Mutex::new(HashMemo::with_capacity(MAX_HASH_MEMO_ENTRIES)));

fn memoized_hash(path: &Path, stamp: &FileStamp) -> Option<[u8; 32]> {
    HASH_MEMO.lock().ok()?.get(path, stamp)
}

fn remember_hash(path: PathBuf, stamp: FileStamp, hash: [u8; 32], recorded_at: SystemTime) {
    if let Ok(mut memo) = HASH_MEMO.lock() {
        memo.insert(path, stamp, hash, recorded_at);
    }
}

#[derive(PartialEq)]
pub(super) struct BuildKey {
    executable: PathBuf,
    settings: BuildSettings,
    environment: Vec<(OsString, OsString)>,
    files: BTreeMap<String, (FileStamp, [u8; 32])>,
}

type Dependencies = BTreeMap<PathBuf, Dependency>;

#[derive(Serialize)]
struct Dependency {
    resolved: PathBuf,
    stamp: FileStamp,
    /// Streaming BLAKE3 of the PDF itself. A stamp alone can be preserved
    /// by a same-size replacement that restores timestamps; the PDF
    /// contents cannot. Other outputs rely on their stamps.
    content_hash: Option<[u8; 32]>,
}

pub(super) struct CachedBuild {
    key: BuildKey,
    dependencies: Dependencies,
    aux: Option<ReferenceFiles>,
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
    pub(super) fn reusable_aux(&self, output: &Path, key: &BuildKey) -> Option<ReferenceFiles> {
        let aux = self.aux?;
        if self.key.settings != key.settings
            || self.key.environment != key.environment
            || self.key.executable != key.executable
        {
            return None;
        }
        let dependency = self.dependencies.get(&key.executable)?;
        if key.executable.canonicalize().ok()?.as_path() != dependency.resolved
            || file_stamp(&build_file(&dependency.resolved).ok()?).ok()? != dependency.stamp
        {
            return None;
        }
        ReferenceFiles::read(output, aux.lists).filter(|current| *current == aux)
    }
}

#[derive(Serialize, Deserialize)]
struct SavedPreview {
    fingerprint: String,
    arguments: Vec<OsString>,
    log: String,
}

fn fingerprint(key: &BuildKey, dependencies: &Dependencies) -> Option<String> {
    let mut hash = blake3::Hasher::new();
    serde_json::to_writer(
        &mut hash,
        &(
            &key.executable,
            &key.settings.root_file,
            key.settings.engine.name(),
            key.settings.draft_mode,
            &key.environment,
            &key.files,
            dependencies,
        ),
    )
    .ok()?;
    Some(hash.finalize().to_hex().to_string())
}

pub(super) fn try_reuse(
    dir: &Path,
    output: &Path,
    key: &BuildKey,
    cancel: &AtomicBool,
) -> Option<BuildResult> {
    let file = build_file(&output.join(CACHE_FILE)).ok()?;
    if file.metadata().ok()?.len() > MAX_CACHE_BYTES {
        return None;
    }
    let saved: SavedPreview = serde_json::from_reader(file.take(MAX_CACHE_BYTES)).ok()?;
    let current = dependencies(dir, output, &key.executable, cancel).ok()?;
    if saved.fingerprint != fingerprint(key, &current)? || check_preview_cancel(cancel).is_err() {
        return None;
    }
    Some(BuildResult {
        arguments: saved.arguments,
        exit_code: Some(0),
        log: saved.log,
        pdf: Some(output.join("main.pdf")),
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
    settings: &BuildSettings,
    key: BuildKey,
    build: &BuildResult,
    cancel: &AtomicBool,
) {
    // The cache stores a path and stamps. The PDF itself stays on disk.
    if build.pdf.is_none() || build.exit_code != Some(0) || check_preview_cancel(cancel).is_err() {
        return;
    }
    let Ok(dependencies) = dependencies(dir, output, &key.executable, cancel) else {
        return;
    };
    // Verify inputs by stamp instead of rehashing the whole project: the
    // reuse check recomputes content hashes before trusting this record,
    // so a stamp-preserving edit during the build still misses there.
    if !sources_unchanged(dir, &key) {
        return;
    }
    if let Some(fingerprint) = fingerprint(&key, &dependencies) {
        let saved = SavedPreview {
            fingerprint,
            arguments: build.arguments.clone(),
            log: build.log.clone(),
        };
        let _ = write_transfer(&output.join(CACHE_FILE), true, |file| {
            serde_json::to_writer(file, &saved).map_err(io::Error::other)
        });
    }
    let aux = recorded_pass(dir, output, settings.engine)
        .filter(|pass| pass.read_aux && !uses_previous_page_count(&pass.sources).unwrap_or(true))
        .and_then(|pass| ReferenceFiles::read(output, pass.lists));
    if aux.is_some() {
        remember(
            dir,
            CachedBuild {
                key,
                dependencies,
                aux,
            },
        );
    }
}

pub(super) fn build_key(
    dir: &Path,
    settings: &BuildSettings,
    executable: &Path,
    cancel: &AtomicBool,
) -> Option<BuildKey> {
    let environment = tracked_environment(env::vars_os());
    let entries = read_project_entries(dir, &crate::ProjectFilePath::ROOT).ok()?;
    let mut files = BTreeMap::new();
    let mut remaining = MAX_SOURCE_BYTES;
    read_sources(dir, &entries, &mut files, &mut remaining, cancel).ok()?;
    Some(BuildKey {
        executable: executable.to_owned(),
        settings: settings.clone(),
        environment,
        files,
    })
}

fn tracked_environment_name(name: &str) -> bool {
    [
        "PATH",
        "BIBINPUTS",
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

fn sources_unchanged(dir: &Path, key: &BuildKey) -> bool {
    key.files.iter().all(|(path, (stamp, _))| {
        source_path(dir, path).is_ok_and(|source| {
            build_file(&source).is_ok_and(|file| file_stamp(&file).is_ok_and(|s| &s == stamp))
        })
    })
}

fn read_sources(
    dir: &Path,
    entries: &[ProjectEntry],
    files: &mut BTreeMap<String, (FileStamp, [u8; 32])>,
    remaining: &mut u64,
    cancel: &AtomicBool,
) -> io::Result<()> {
    for entry in entries {
        check_preview_cancel(cancel)?;
        if let Some(children) = &entry.children {
            read_sources(dir, children, files, remaining, cancel)?;
            continue;
        }
        let path = source_path(dir, &entry.path)?;
        if files.len() == MAX_FILES || path.canonicalize()? != path {
            return Err(invalid("Cannot verify the project input set"));
        }
        let mut file = build_file(&path)?;
        let before = file_stamp(&file)?;
        let hash = hash_source_file(&path, &mut file, &before, remaining, cancel)?;
        files.insert(entry.path.to_string(), (before, hash));
    }
    Ok(())
}

/// Hash one already-open source file, reusing the memoized hash when the
/// stamp captured from this handle matches a settled previous hash of
/// the same path (see [`STABLE_STAMP_AGE`]). Newly hashed files keep the
/// post-read stamp verification: the open handle's stamp catches an
/// in-place change during the read, and reopening the path catches an
/// atomic replacement of the path (rename or directory swap) that the
/// handle, still bound to the old file, cannot see.
fn hash_source_file(
    path: &Path,
    file: &mut File,
    before: &FileStamp,
    remaining: &mut u64,
    cancel: &AtomicBool,
) -> io::Result<[u8; 32]> {
    if before.size > *remaining {
        return Err(invalid("The project is too large to cache"));
    }
    if let Some(hash) = memoized_hash(path, before) {
        *remaining -= before.size;
        return Ok(hash);
    }
    // Timestamp the recording before the first read: a hash recorded
    // after a long read could cross the settling threshold even though
    // the read began inside the stamp's tick, when a same-tick edit to
    // bytes already read could still reproduce the stamp.
    let read_started_at = SystemTime::now();
    let mut hash = blake3::Hasher::new();
    let mut chunk = [0; 32 * 1024];
    loop {
        check_preview_cancel(cancel)?;
        let bytes = file.read(&mut chunk)?;
        if bytes == 0 {
            break;
        }
        *remaining = remaining
            .checked_sub(bytes as u64)
            .ok_or_else(|| invalid("The project is too large to cache"))?;
        hash.update(&chunk[..bytes]);
    }
    if before != &file_stamp(file)? || before != &file_stamp(&build_file(path)?)? {
        return Err(invalid("A project input changed during verification"));
    }
    let digest = *hash.finalize().as_bytes();
    remember_hash(path.to_owned(), before.clone(), digest, read_started_at);
    Ok(digest)
}

fn dependencies(
    dir: &Path,
    output: &Path,
    executable: &Path,
    cancel: &AtomicBool,
) -> io::Result<Dependencies> {
    let recorder = output.join("main.fls");
    let mut text = String::new();
    build_file(&recorder)?
        .take(MAX_RECORDER_BYTES + 1)
        .read_to_string(&mut text)?;
    if text.len() as u64 > MAX_RECORDER_BYTES {
        return Err(invalid("The compiler dependency record is too large"));
    }
    let pdf = output.join("main.pdf");
    let mut paths = BTreeSet::from([
        executable.to_owned(),
        recorder,
        pdf.clone(),
        output.join("main.log"),
        output.join("main.synctex.gz"),
    ]);
    // Reference outputs are stamped unconditionally (when present) instead
    // of only when a later pass happens to record them as inputs: a toc
    // tampered with between builds must miss, and a toc deleted after the
    // record changes the dependency set either way. The PDF additionally
    // carries a content hash (see Dependency).
    let hashed = BTreeSet::from([pdf]);
    let present = |paths: &mut BTreeSet<PathBuf>, name: &str| -> io::Result<bool> {
        let path = output.join(name);
        match path.symlink_metadata() {
            Ok(_) => {
                paths.insert(path);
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
    if has_bcf || has_bbl {
        bibliography_dependencies(dir, output, executable, has_bcf, &mut paths)?;
    }
    let mut saw_input = false;
    for line in text.lines().filter_map(|line| line.strip_prefix("INPUT ")) {
        check_preview_cancel(cancel)?;
        saw_input = true;
        paths.insert(recorder_path(dir, line));
        if paths.len() > MAX_FILES {
            return Err(invalid("Too many compiler dependencies"));
        }
    }
    if !saw_input {
        return Err(invalid("No compiler dependencies were recorded"));
    }
    paths
        .into_iter()
        .map(|path| {
            check_preview_cancel(cancel)?;
            // System TeX distributions can use symlinks for engines and fonts.
            // Include the target path in the stamp so a retargeted link misses.
            let resolved = path.canonicalize()?;
            let mut file = build_file(&resolved)?;
            let stamp = file_stamp(&file)?;
            let content_hash = hashed
                .contains(&path)
                .then(|| content_hash(&mut file, cancel))
                .transpose()?;
            Ok((
                path,
                Dependency {
                    resolved,
                    stamp,
                    content_hash,
                },
            ))
        })
        .collect()
}

fn content_hash(file: &mut File, cancel: &AtomicBool) -> io::Result<[u8; 32]> {
    let mut remaining = MAX_SNAPSHOT_PDF_BYTES;
    let mut hash = blake3::Hasher::new();
    let mut chunk = [0; 64 * 1024];
    loop {
        check_preview_cancel(cancel)?;
        let bytes = file.read(&mut chunk)?;
        if bytes == 0 {
            break;
        }
        remaining = remaining
            .checked_sub(bytes as u64)
            .ok_or_else(|| invalid("The compiled PDF is too large to cache"))?;
        hash.update(&chunk[..bytes]);
    }
    Ok(*hash.finalize().as_bytes())
}

fn bibliography_dependencies(
    dir: &Path,
    output: &Path,
    executable: &Path,
    has_bcf: bool,
    paths: &mut BTreeSet<PathBuf>,
) -> io::Result<()> {
    let unverifiable = || invalid("Bibliography dependencies cannot be verified");
    if has_bcf {
        // Biber: the .bcf names its datasources. The .bcf itself is
        // already stamped as a build output above.
        let bcf = read_bounded_text(&output.join("main.bcf"), AUX_SCAN_LIMIT as u64)?;
        let names = bcf_datasources(&bcf);
        if names.is_empty() {
            return Err(unverifiable());
        }
        for name in &names {
            let resolved =
                resolve_bibliography_input(dir, output, executable, name, &[".bib"], false)
                    .ok_or_else(unverifiable)?;
            paths.insert(resolved);
        }
        return Ok(());
    }
    // BibTeX: the aux names \bibdata files and the \bibstyle style.
    let aux = read_bounded_text(&output.join("main.aux"), AUX_SCAN_LIMIT as u64)?;
    // BibTeX recursively reads included aux files. The top-level file is
    // insufficient to verify the complete bibliography input set.
    if aux.contains(r"\@input") {
        return Err(unverifiable());
    }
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
    if names.is_empty() {
        return Err(unverifiable());
    }
    names.sort_unstable();
    names.dedup();
    for name in &names {
        let resolved = resolve_bibliography_input(dir, output, executable, name, &[".bib"], false)
            .ok_or_else(unverifiable)?;
        paths.insert(resolved);
    }
    let styles = braced_values(&aux, "bibstyle");
    if styles.len() != 1 || env::var_os("BSTINPUTS").is_some_and(|value| !value.is_empty()) {
        return Err(unverifiable());
    }
    for style in styles {
        let resolved = resolve_bibliography_input(dir, output, executable, &style, &[".bst"], true)
            .ok_or_else(unverifiable)?;
        paths.insert(resolved);
    }
    Ok(())
}

fn read_bounded_text(path: &Path, limit: u64) -> io::Result<String> {
    let mut bytes = Vec::new();
    build_file(path)?.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(invalid("Bibliography dependencies cannot be verified"));
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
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

fn resolve_bibliography_input(
    dir: &Path,
    output: &Path,
    executable: &Path,
    name: &str,
    extensions: &[&str],
    style: bool,
) -> Option<PathBuf> {
    let name = name.trim().trim_matches('"').replace('\\', "/");
    if name.is_empty() {
        return None;
    }
    let mut variants = vec![name.clone()];
    if !name.rsplit('/').next().unwrap_or_default().contains('.') {
        for extension in extensions {
            variants.push(format!("{name}{extension}"));
        }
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
        let mut leaves = Vec::new();
        if let Ok(entries) = read_project_entries(dir, &crate::ProjectFilePath::ROOT) {
            collect_project_leaves(&entries, &mut leaves);
        }
        let mut matches = Vec::new();
        for leaf in &leaves {
            for variant in &variants {
                if leaf == variant || leaf.ends_with(&format!("/{variant}")) {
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

fn collect_project_leaves(entries: &[ProjectEntry], leaves: &mut Vec<String>) {
    for entry in entries {
        match &entry.children {
            Some(children) => collect_project_leaves(children, leaves),
            None => leaves.push(entry.path.to_string()),
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize)]
struct FileStamp {
    size: u64,
    #[cfg(unix)]
    identity: (u64, u64, u32),
    #[cfg(unix)]
    times: [(i64, i64); 2],
    #[cfg(windows)]
    identity: (u64, [u8; 16], u32),
    #[cfg(windows)]
    times: [i64; 3],
}

impl FileStamp {
    /// The newest timestamp in the stamp, for settling-age checks.
    fn latest(&self) -> SystemTime {
        #[cfg(unix)]
        {
            let (seconds, nanos) = self.times.iter().max().copied().unwrap_or((0, 0));
            if seconds <= 0 {
                UNIX_EPOCH
            } else {
                UNIX_EPOCH + Duration::new(seconds as u64, nanos.clamp(0, 999_999_999) as u32)
            }
        }
        #[cfg(windows)]
        {
            // FILETIME counts 100ns intervals since 1601-01-01.
            const FILETIME_EPOCH_OFFSET_SECONDS: i64 = 11_644_473_600;
            let filetime = self.times.iter().max().copied().unwrap_or(0);
            let seconds = filetime / 10_000_000 - FILETIME_EPOCH_OFFSET_SECONDS;
            if seconds <= 0 {
                UNIX_EPOCH
            } else {
                UNIX_EPOCH + Duration::new(seconds as u64, ((filetime % 10_000_000) * 100) as u32)
            }
        }
    }
}

#[cfg(unix)]
fn file_stamp(file: &File) -> io::Result<FileStamp> {
    use std::os::unix::fs::MetadataExt;
    let info = file.metadata()?;
    Ok(FileStamp {
        size: info.len(),
        identity: (info.dev(), info.ino(), info.mode()),
        times: [
            (info.mtime(), info.mtime_nsec()),
            (info.ctime(), info.ctime_nsec()),
        ],
    })
}

#[cfg(windows)]
fn file_stamp(file: &File) -> io::Result<FileStamp> {
    use std::{mem::MaybeUninit, os::windows::io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_BASIC_INFO, FILE_ID_INFO, FileBasicInfo, FileIdInfo, GetFileInformationByHandleEx,
    };
    let mut basic = MaybeUninit::<FILE_BASIC_INFO>::uninit();
    let mut id = MaybeUninit::<FILE_ID_INFO>::uninit();
    let handle = file.as_raw_handle();
    // Windows initializes each buffer only when the corresponding call succeeds.
    let (basic, id) = unsafe {
        if GetFileInformationByHandleEx(
            handle,
            FileBasicInfo,
            basic.as_mut_ptr().cast(),
            size_of::<FILE_BASIC_INFO>() as u32,
        ) == 0
            || GetFileInformationByHandleEx(
                handle,
                FileIdInfo,
                id.as_mut_ptr().cast(),
                size_of::<FILE_ID_INFO>() as u32,
            ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        (basic.assume_init(), id.assume_init())
    };
    Ok(FileStamp {
        size: file.metadata()?.len(),
        identity: (
            id.VolumeSerialNumber,
            id.FileId.Identifier,
            basic.FileAttributes,
        ),
        times: [basic.CreationTime, basic.LastWriteTime, basic.ChangeTime],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tex::LatexEngine;
    use std::fs;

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
            settings: BuildSettings {
                root_file: "main.tex".into(),
                engine: LatexEngine::PdfLatex,
                draft_mode: false,
            },
            environment: vec![(OsString::from("WINDIR"), OsString::from(windir))],
            files: BTreeMap::new(),
        };
        let dependencies = Dependencies::new();
        let before = fingerprint(&key(r"C:\Windows"), &dependencies).unwrap();
        let same = fingerprint(&key(r"C:\Windows"), &dependencies).unwrap();
        let changed = fingerprint(&key(r"D:\WinNT"), &dependencies).unwrap();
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
            bibliography_dependencies(
                dir.path(),
                &output,
                Path::new("pdflatex"),
                false,
                &mut BTreeSet::new(),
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
        let mut remaining = MAX_SOURCE_BYTES;

        fs::write(&path, b"figure-v1").unwrap();
        let mut file = build_file(&path).unwrap();
        let stamp = file_stamp(&file).unwrap();
        let first = hash_source_file(&path, &mut file, &stamp, &mut remaining, &cancel).unwrap();
        assert_eq!(first, *blake3::hash(b"figure-v1").as_bytes());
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
        let hit =
            hash_source_file(&path, &mut fresh, &fresh_stamp, &mut remaining, &cancel).unwrap();
        assert_eq!(hit, first);
        assert_eq!(fresh.stream_position().unwrap(), 0);

        // A changed stamp (here guaranteed by the different size) misses
        // the memo and hashes the current bytes.
        fs::write(&path, b"figure-v3-longer").unwrap();
        let mut changed = build_file(&path).unwrap();
        let changed_stamp = file_stamp(&changed).unwrap();
        assert_ne!(changed_stamp, stamp);
        let rehashed =
            hash_source_file(&path, &mut changed, &changed_stamp, &mut remaining, &cancel).unwrap();
        assert_eq!(rehashed, *blake3::hash(b"figure-v3-longer").as_bytes());
        assert_ne!(rehashed, first);
    }

    #[test]
    fn hash_memo_requires_the_hash_to_be_recorded_after_the_stamp_settles() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("figure.bin");
        fs::write(&path, b"x").unwrap();
        let stamp = file_stamp(&build_file(&path).unwrap()).unwrap();
        let mut memo = HashMemo::with_capacity(4);
        // Recorded at the stamp's own instant: a same-tick edit could
        // reproduce this stamp, so the entry must not be trusted yet.
        memo.insert(
            PathBuf::from("a.bin"),
            stamp.clone(),
            [1; 32],
            stamp.latest(),
        );
        assert_eq!(memo.get(Path::new("a.bin"), &stamp), None);
        // Recorded once settled, the same stamp is a dependable hit.
        memo.insert(
            PathBuf::from("a.bin"),
            stamp.clone(),
            [1; 32],
            stamp.latest() + STABLE_STAMP_AGE,
        );
        assert_eq!(memo.get(Path::new("a.bin"), &stamp), Some([1; 32]));
    }

    #[test]
    fn read_sources_populates_the_hash_memo_for_unchanged_files() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        fs::write(dir.join("figure.bin"), b"figure-bytes").unwrap();
        let entries = vec![ProjectEntry {
            name: "figure.bin".into(),
            path: crate::ProjectFilePath::new("figure.bin").unwrap(),
            children: None,
            thumbnail_stamp: None,
        }];
        let cancel = AtomicBool::new(false);
        let mut files = BTreeMap::new();
        let mut remaining = MAX_SOURCE_BYTES;
        read_sources(&dir, &entries, &mut files, &mut remaining, &cancel).unwrap();
        let (stamp, hash) = files["figure.bin"].clone();
        assert_eq!(hash, *blake3::hash(b"figure-bytes").as_bytes());
        // The hash is recorded in the memo (fresh files are recorded
        // unsettled, so this pass only proves the recording happened).
        assert!(
            HASH_MEMO
                .lock()
                .unwrap()
                .entries
                .contains_key(&dir.join("figure.bin"))
        );

        // Second pass over the unchanged file reports the same stamp
        // and hash again.
        let mut files = BTreeMap::new();
        let mut remaining = MAX_SOURCE_BYTES;
        read_sources(&dir, &entries, &mut files, &mut remaining, &cancel).unwrap();
        assert_eq!(files["figure.bin"], (stamp, hash));
    }

    #[test]
    fn hash_memo_is_bounded_and_evicts_the_oldest_entry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("figure.bin");
        fs::write(&path, b"x").unwrap();
        let base = file_stamp(&build_file(&path).unwrap()).unwrap();
        let stamp = |size: u64| FileStamp {
            size,
            ..base.clone()
        };
        let settled = base.latest() + Duration::from_secs(3600);
        let mut memo = HashMemo::with_capacity(2);
        memo.insert(PathBuf::from("a.bin"), stamp(1), [1; 32], settled);
        memo.insert(PathBuf::from("b.bin"), stamp(2), [2; 32], settled);
        // A hit does not protect an entry from eviction.
        assert_eq!(memo.get(Path::new("a.bin"), &stamp(1)), Some([1; 32]));
        memo.insert(PathBuf::from("c.bin"), stamp(3), [3; 32], settled);
        assert_eq!(memo.get(Path::new("a.bin"), &stamp(1)), None);
        assert_eq!(memo.get(Path::new("b.bin"), &stamp(2)), Some([2; 32]));
        assert_eq!(memo.get(Path::new("c.bin"), &stamp(3)), Some([3; 32]));
        assert_eq!(memo.entries.len(), 2);
    }

    #[test]
    fn hash_memo_overwriting_a_path_replaces_its_previous_stamp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("figure.bin");
        fs::write(&path, b"x").unwrap();
        let base = file_stamp(&build_file(&path).unwrap()).unwrap();
        let stamp = |size: u64| FileStamp {
            size,
            ..base.clone()
        };
        let settled = base.latest() + Duration::from_secs(3600);
        let mut memo = HashMemo::with_capacity(4);
        memo.insert(PathBuf::from("a.bin"), stamp(1), [1; 32], settled);
        memo.insert(PathBuf::from("a.bin"), stamp(2), [2; 32], settled);
        // One entry per path: the previous stamp no longer hits and
        // does not consume capacity.
        assert_eq!(memo.entries.len(), 1);
        assert_eq!(memo.get(Path::new("a.bin"), &stamp(1)), None);
        assert_eq!(memo.get(Path::new("a.bin"), &stamp(2)), Some([2; 32]));
    }

    #[test]
    fn hash_miss_rejects_a_path_replaced_during_hashing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("figure.bin");
        let cancel = AtomicBool::new(false);
        let mut remaining = MAX_SOURCE_BYTES;

        fs::write(&path, b"figure-v1").unwrap();
        let mut file = build_file(&path).unwrap();
        let stamp = file_stamp(&file).unwrap();
        // Atomically replace the path's contents while the original
        // handle is still open: the handle keeps validating against the
        // old file, so only reopening the path can see the swap.
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"figure-v2-longer").unwrap();
        let error = hash_source_file(&path, &mut file, &stamp, &mut remaining, &cancel)
            .err()
            .unwrap();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(
            error.to_string().contains("changed during verification"),
            "{error}"
        );
    }
}
