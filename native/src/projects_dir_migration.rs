//! Safe transfer of the projects directory to a user-chosen folder.
//!
//! The move copies every entry under the current projects directory
//! (project folders with their `.refract.json`, nested assets, and the
//! `.refract-project-trash` folder) to the destination, chunk by chunk
//! so cross-volume moves work where `fs::rename` would fail with
//! `EXDEV`. Copied files are verified by size and BLAKE3 hash before
//! the new location is persisted in the profile preference, and the
//! previous entries are removed only after verification and the
//! preference write succeed. Cancellation or any I/O error rolls back
//! exactly the files and directories this move created in the
//! destination, leaving pre-existing destination files and the whole
//! source directory untouched.

use crate::profile_path::{Profile, normalized_absolute, path_starts_with, paths_equal};
use crate::project_management::is_link;
use std::{
    fmt,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

/// Folder holding deleted projects inside the projects directory.
pub const PROJECT_TRASH_DIR: &str = ".refract-project-trash";

const COPY_CHUNK_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProjectsDirStats {
    pub project_count: usize,
    pub file_count: usize,
    pub total_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManifestEntry {
    /// Path relative to the projects directory.
    pub relative: PathBuf,
    pub is_dir: bool,
    pub size: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScannedProjects {
    pub entries: Vec<ManifestEntry>,
    pub stats: ProjectsDirStats,
}

/// A validated move: the scan to transfer plus the normalized
/// destination it was validated against.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectsDirManifest {
    pub source: PathBuf,
    pub destination: PathBuf,
    pub entries: Vec<ManifestEntry>,
    pub stats: ProjectsDirStats,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MovePhase {
    Preparing,
    Moving,
    Verifying,
    UpdatingSettings,
}

impl MovePhase {
    pub fn label(self) -> &'static str {
        match self {
            Self::Preparing => "Preparing files…",
            Self::Moving => "Moving project files…",
            Self::Verifying => "Verifying transferred files…",
            Self::UpdatingSettings => "Updating directory settings…",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MoveProgress {
    pub phase: MovePhase,
    pub percent: u8,
    /// Relative path currently transferring, when one is active.
    pub current_file: Option<PathBuf>,
    pub files_done: usize,
    pub files_total: usize,
    pub bytes_done: u64,
    pub bytes_total: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MoveOutcome {
    pub destination: PathBuf,
    pub stats: ProjectsDirStats,
    /// Non-fatal leftover cleanup failure in the previous directory.
    pub cleanup_warning: Option<String>,
}

#[derive(Debug)]
pub enum MoveError {
    Cancelled,
    Io(io::Error),
}

impl fmt::Display for MoveError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => formatter.write_str("Move cancelled"),
            Self::Io(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for MoveError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Cancelled => None,
            Self::Io(error) => Some(error),
        }
    }
}

impl From<io::Error> for MoveError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

pub type MoveResult<T> = Result<T, MoveError>;

/// Finder/Explorer sidecar files that operating systems drop into
/// freshly created folders. They carry no user content, so they do
/// not make a destination "non-empty" — and rollback never deletes
/// them (only paths this move created are tracked for removal).
fn is_os_metadata_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let is_sidecar =
        matches!(name, ".DS_Store" | "Thumbs.db" | "desktop.ini") || name.starts_with("._");
    is_sidecar && fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file())
}

fn invalid_input(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn check_cancel(cancel: &AtomicBool) -> MoveResult<()> {
    if cancel.load(Ordering::Relaxed) {
        Err(MoveError::Cancelled)
    } else {
        Ok(())
    }
}

/// Scan `source` without creating or modifying anything. A missing
/// source scans as empty. Symbolic links and reparse points anywhere
/// below the root are rejected, matching the project store's refusal
/// to follow linked folders.
pub fn scan_projects_dir(source: &Path) -> io::Result<ScannedProjects> {
    match fs::symlink_metadata(source) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => {
            return Err(invalid_input(format!(
                "The current projects directory is not a folder: {}",
                source.display()
            )));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(ScannedProjects::default());
        }
        Err(error) => return Err(error),
    }
    let mut scanned = ScannedProjects::default();
    scan_directory(source, Path::new(""), 0, &mut scanned)?;
    scanned.stats.file_count = scanned.entries.iter().filter(|entry| !entry.is_dir).count();
    scanned.stats.total_bytes = scanned
        .entries
        .iter()
        .filter(|entry| !entry.is_dir)
        .map(|entry| entry.size)
        .sum();
    scanned.stats.project_count = scanned
        .entries
        .iter()
        .filter(|entry| {
            entry.is_dir
                && entry
                    .relative
                    .parent()
                    .is_none_or(|parent| parent.as_os_str().is_empty())
                && entry
                    .relative
                    .file_name()
                    .is_some_and(|name| name != PROJECT_TRASH_DIR)
                && source
                    .join(&entry.relative)
                    .join(".refract.json")
                    .symlink_metadata()
                    .is_ok_and(|metadata| metadata.is_file() && !is_link(&metadata))
        })
        .count();
    Ok(scanned)
}

fn scan_directory(
    root: &Path,
    relative: &Path,
    depth: usize,
    scanned: &mut ScannedProjects,
) -> io::Result<()> {
    let mut entries: Vec<_> = fs::read_dir(root.join(relative))?.collect::<io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let name = entry.file_name();
        let child_relative = relative.join(&name);
        // Finder/Explorer sidecars are OS-generated, carry no user
        // content, and the destination may hold its own copy: skipping
        // them avoids an AlreadyExists collision when both folders
        // contain a `.DS_Store` or `Thumbs.db`.
        if is_os_metadata_file(&entry.path()) {
            continue;
        }
        let metadata = entry.path().symlink_metadata()?;
        if metadata.file_type().is_symlink() || is_link(&metadata) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "Symbolic links cannot be moved safely: {}",
                    child_relative.display()
                ),
            ));
        }
        let child_depth = depth + 1;
        if child_depth > crate::MAX_PROJECT_FILE_DEPTH {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "Project folder is nested too deeply: {}",
                    child_relative.display()
                ),
            ));
        }
        if metadata.is_dir() {
            scanned.entries.push(ManifestEntry {
                relative: child_relative.clone(),
                is_dir: true,
                size: 0,
            });
            scan_directory(root, &child_relative, child_depth, scanned)?;
        } else if metadata.is_file() {
            scanned.entries.push(ManifestEntry {
                relative: child_relative,
                is_dir: false,
                size: metadata.len(),
            });
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "Unsupported file type cannot be moved: {}",
                    child_relative.display()
                ),
            ));
        }
    }
    Ok(())
}

/// Lightweight directory stats for display; see [`scan_projects_dir`].
pub fn projects_dir_stats(source: &Path) -> io::Result<ProjectsDirStats> {
    Ok(scan_projects_dir(source)?.stats)
}

fn missing_directories(destination: &Path) -> Vec<PathBuf> {
    let mut missing = Vec::new();
    let mut cursor = Some(destination);
    while let Some(dir) = cursor {
        if fs::symlink_metadata(dir).is_ok() {
            break;
        }
        missing.push(dir.to_path_buf());
        cursor = dir.parent();
    }
    missing.reverse();
    missing
}

fn cleanup_created_dirs(created_dirs: &[PathBuf]) {
    for dir in created_dirs.iter().rev() {
        let _ = fs::remove_dir(dir);
    }
}

fn prepare_destination(
    source: &Path,
    destination: &Path,
) -> io::Result<(ProjectsDirManifest, Vec<PathBuf>)> {
    if destination.as_os_str().is_empty() {
        return Err(invalid_input(
            "Choose a folder for the new projects directory.",
        ));
    }
    let source = normalized_absolute(source);
    let destination = normalized_absolute(destination);
    if paths_equal(&source, &destination) {
        return Err(invalid_input(
            "The new projects directory is the same as the current directory.",
        ));
    }
    if path_starts_with(&destination, &source) {
        return Err(invalid_input(
            "The new projects directory is inside the current projects directory.",
        ));
    }
    if path_starts_with(&source, &destination) {
        return Err(invalid_input(
            "The new projects directory contains the current projects directory.",
        ));
    }
    if let Ok(metadata) = fs::symlink_metadata(&destination)
        && (!metadata.is_dir() || is_link(&metadata))
    {
        return Err(invalid_input(format!(
            "The destination is not a folder: {}",
            destination.display()
        )));
    }
    let scanned = scan_projects_dir(&source)?;
    let mut created_dirs = Vec::new();
    for dir in missing_directories(&destination) {
        match fs::create_dir(&dir) {
            Ok(()) => created_dirs.push(dir),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let metadata = fs::symlink_metadata(&dir)?;
                if !metadata.is_dir() || is_link(&metadata) {
                    cleanup_created_dirs(&created_dirs);
                    return Err(invalid_input(format!(
                        "The destination is not a folder: {}",
                        destination.display()
                    )));
                }
            }
            Err(error) => {
                cleanup_created_dirs(&created_dirs);
                return Err(io::Error::new(
                    error.kind(),
                    format!(
                        "The destination folder could not be created ({}): {error}",
                        destination.display()
                    ),
                ));
            }
        }
    }
    let probe = destination.join(format!(".refract-move-probe-{}", std::process::id()));
    let mut probe_created = false;
    let probe_result = File::create_new(&probe).and_then(|mut file| {
        probe_created = true;
        file.write_all(b"ok")
    });
    if let Err(error) = probe_result {
        // Only remove the probe when this validation created it; a
        // pre-existing file with the probe name is the user's.
        if probe_created {
            let _ = fs::remove_file(&probe);
        }
        cleanup_created_dirs(&created_dirs);
        return Err(io::Error::new(
            error.kind(),
            format!(
                "The destination folder is not writable ({}): {error}",
                destination.display()
            ),
        ));
    }
    if let Err(error) = fs::remove_file(&probe) {
        cleanup_created_dirs(&created_dirs);
        return Err(io::Error::new(
            error.kind(),
            format!(
                "The destination folder could not be prepared ({}): {error}",
                destination.display()
            ),
        ));
    }
    // The destination must be empty: anything already there is not
    // Refract data, and a later move away from this folder would scan,
    // copy, and delete it as if it were. Refusing non-empty folders
    // keeps every entry under the new projects directory ours.
    // Harmless OS metadata (Finder/Explorer sidecars in a folder the
    // user just created) does not count and is never touched.
    let read_result = fs::read_dir(&destination).and_then(|entries| {
        for entry in entries {
            let entry = entry?;
            if is_os_metadata_file(&entry.path()) {
                continue;
            }
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "The destination folder is not empty (it contains {}). Choose an empty folder for your projects.",
                    entry.path().display()
                ),
            ));
        }
        Ok(())
    });
    if let Err(error) = read_result {
        cleanup_created_dirs(&created_dirs);
        return Err(error);
    }
    Ok((
        ProjectsDirManifest {
            source,
            destination,
            entries: scanned.entries,
            stats: scanned.stats,
        },
        created_dirs,
    ))
}

/// Validate `destination` for a move from `source` and return the
/// manifest to transfer. Rejects the current directory itself,
/// destinations nested inside it or containing it, destinations that
/// cannot be created or written to, and any non-empty destination.
/// Probes missing destinations for creation and writability without
/// leaving empty folders behind; nothing is copied.
pub fn validate_destination(source: &Path, destination: &Path) -> io::Result<ProjectsDirManifest> {
    let (manifest, created_dirs) = prepare_destination(source, destination)?;
    cleanup_created_dirs(&created_dirs);
    Ok(manifest)
}

/// Move every entry under `source` to `destination`, verify the copy,
/// persist the destination in `profile`'s preference, then remove the
/// moved entries from `source`. Reports monotonic progress in
/// `0..=100`. On cancellation or error, removes only what this move
/// created in the destination and leaves `source` and the profile
/// preference untouched.
pub fn move_projects_dir(
    source: &Path,
    destination: &Path,
    profile: &Profile,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(MoveProgress),
) -> MoveResult<MoveOutcome> {
    check_cancel(cancel)?;
    progress(MoveProgress {
        phase: MovePhase::Preparing,
        percent: 0,
        current_file: None,
        files_done: 0,
        files_total: 0,
        bytes_done: 0,
        bytes_total: 0,
    });

    let (manifest, mut created_dirs) = prepare_destination(source, destination)?;
    let stats = manifest.stats;

    let mut created_files: Vec<PathBuf> = Vec::new();

    let transferred = copy_and_verify(
        &manifest,
        cancel,
        progress,
        &mut created_files,
        &mut created_dirs,
    );
    let verified_hashes = match transferred {
        Ok(hashes) => hashes,
        Err(error) => {
            rollback(&created_files, &created_dirs);
            return Err(error);
        }
    };

    progress(MoveProgress {
        phase: MovePhase::UpdatingSettings,
        percent: 97,
        current_file: None,
        files_done: stats.file_count,
        files_total: stats.file_count,
        bytes_done: stats.total_bytes,
        bytes_total: stats.total_bytes,
    });
    // A cancel racing the persist still rolls the destination back.
    if let Err(error) = check_cancel(cancel).and_then(|()| {
        profile
            .save_projects_dir_preference(&manifest.destination)
            .map_err(MoveError::Io)
    }) {
        rollback(&created_files, &created_dirs);
        return Err(error);
    }

    let cleanup_warning = cleanup_source(&manifest, &verified_hashes);

    progress(MoveProgress {
        phase: MovePhase::UpdatingSettings,
        percent: 100,
        current_file: None,
        files_done: stats.file_count,
        files_total: stats.file_count,
        bytes_done: stats.total_bytes,
        bytes_total: stats.total_bytes,
    });
    Ok(MoveOutcome {
        destination: manifest.destination,
        stats,
        cleanup_warning,
    })
}

fn copy_and_verify(
    manifest: &ProjectsDirManifest,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(MoveProgress),
    created_files: &mut Vec<PathBuf>,
    created_dirs: &mut Vec<PathBuf>,
) -> MoveResult<Vec<String>> {
    let stats = manifest.stats;
    progress(MoveProgress {
        phase: MovePhase::Moving,
        percent: if stats.file_count == 0 { 90 } else { 5 },
        current_file: None,
        files_done: 0,
        files_total: stats.file_count,
        bytes_done: 0,
        bytes_total: stats.total_bytes,
    });

    let mut bytes_done: u64 = 0;
    let mut files_done: usize = 0;
    let mut buffer = vec![0u8; COPY_CHUNK_BYTES];
    for entry in &manifest.entries {
        check_cancel(cancel)?;
        let target = manifest.destination.join(&entry.relative);
        if entry.is_dir {
            match fs::create_dir(&target) {
                Ok(()) => created_dirs.push(target),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
            continue;
        }
        let source_path = manifest.source.join(&entry.relative);
        let mut input = File::open(&source_path)?;
        let mut output = File::create_new(&target)?;
        created_files.push(target.clone());
        // Coalesce chunk updates: emit at most ~20/s while copying so
        // a multi-GB file cannot flood (and overflow-drop from) the
        // caller's bounded progress channel. File completions and
        // phase transitions below always emit unconditionally.
        let mut last_emit = Instant::now();
        loop {
            check_cancel(cancel)?;
            let read = input.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            output.write_all(&buffer[..read])?;
            bytes_done += read as u64;
            if last_emit.elapsed() >= Duration::from_millis(50) {
                last_emit = Instant::now();
                progress(MoveProgress {
                    phase: MovePhase::Moving,
                    percent: moving_percent(bytes_done, stats.total_bytes),
                    current_file: Some(entry.relative.clone()),
                    files_done,
                    files_total: stats.file_count,
                    bytes_done,
                    bytes_total: stats.total_bytes,
                });
            }
        }
        output.sync_all()?;
        let metadata = input.metadata()?;
        // Defer read-only permissions until after verification: a
        // read-only destination file cannot be removed by rollback
        // on Windows, which would strand a partial transfer.
        let mut permissions = metadata.permissions();
        clear_readonly(&mut permissions);
        let _ = output.set_permissions(permissions);
        let times = fs::FileTimes::new()
            .set_accessed(
                metadata.accessed().unwrap_or(
                    metadata
                        .modified()
                        .unwrap_or(std::time::SystemTime::UNIX_EPOCH),
                ),
            )
            .set_modified(
                metadata
                    .modified()
                    .unwrap_or(std::time::SystemTime::UNIX_EPOCH),
            );
        let _ = output.set_times(times);
        drop(output);
        files_done += 1;
        progress(MoveProgress {
            phase: MovePhase::Moving,
            percent: moving_percent(bytes_done, stats.total_bytes),
            current_file: Some(entry.relative.clone()),
            files_done,
            files_total: stats.file_count,
            bytes_done,
            bytes_total: stats.total_bytes,
        });
    }

    progress(MoveProgress {
        phase: MovePhase::Verifying,
        percent: 90,
        current_file: None,
        files_done,
        files_total: stats.file_count,
        bytes_done,
        bytes_total: stats.total_bytes,
    });
    let mut verified: usize = 0;
    let mut verified_hashes: Vec<String> = Vec::new();
    for entry in manifest.entries.iter().filter(|entry| !entry.is_dir) {
        check_cancel(cancel)?;
        let source_hash = hash_file(&manifest.source.join(&entry.relative), cancel)?;
        let target_hash = hash_file(&manifest.destination.join(&entry.relative), cancel)?;
        if source_hash != target_hash {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "Verification failed for {}: the copied file does not match the original.",
                    entry.relative.display()
                ),
            )
            .into());
        }
        verified_hashes.push(source_hash);
        verified += 1;
        let percent = if stats.file_count == 0 {
            95
        } else {
            90 + (6 * verified / stats.file_count.max(1)) as u8
        };
        progress(MoveProgress {
            phase: MovePhase::Verifying,
            percent: percent.min(96),
            current_file: Some(entry.relative.clone()),
            files_done: verified,
            files_total: stats.file_count,
            bytes_done,
            bytes_total: stats.total_bytes,
        });
    }
    // Verification passed: restore the original permissions (including
    // read-only) on the destination copies.
    for entry in manifest.entries.iter().filter(|entry| !entry.is_dir) {
        check_cancel(cancel)?;
        let permissions = fs::metadata(manifest.source.join(&entry.relative))?.permissions();
        fs::set_permissions(manifest.destination.join(&entry.relative), permissions)?;
    }
    Ok(verified_hashes)
}

fn moving_percent(bytes_done: u64, bytes_total: u64) -> u8 {
    if bytes_total == 0 {
        return 90;
    }
    let ratio = (bytes_done as u128).saturating_mul(85) / bytes_total as u128;
    (5 + ratio.min(85) as u8).min(90)
}

fn hash_file(path: &Path, cancel: &AtomicBool) -> MoveResult<String> {
    let mut file = File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0u8; COPY_CHUNK_BYTES];
    loop {
        check_cancel(cancel)?;
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

/// Make a permissions value writable by its owner. On Windows this
/// clears the read-only attribute; on Unix it adds the owner-write
/// bit without widening access for anyone else.
fn clear_readonly(permissions: &mut fs::Permissions) {
    #[cfg(windows)]
    permissions.set_readonly(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        permissions.set_mode(permissions.mode() | 0o200);
    }
    #[cfg(not(any(windows, unix)))]
    let _ = permissions;
}

/// Make a directory usable for removing its entries: clear the
/// read-only attribute on Windows, or add owner read/write/execute on
/// Unix. Best effort: a failure is reported by the retried removal.
fn make_directory_writable(path: &Path) {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return;
    };
    if !metadata.is_dir() {
        return;
    }
    let mut permissions = metadata.permissions();
    // This is the Windows read-only attribute, not Unix mode bits;
    // the Unix branch below only adds owner access.
    #[cfg(windows)]
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        permissions.set_mode(permissions.mode() | 0o700);
    }
    #[cfg(not(any(windows, unix)))]
    let _ = &mut permissions;
    let _ = fs::set_permissions(path, permissions);
}

/// Remove a file, clearing read-only permissions and retrying once
/// (Windows refuses to delete read-only files), then making the
/// containing directory writable and retrying once more (a read-only
/// directory blocks removal of its entries on Unix).
fn remove_file_any(path: &Path) -> io::Result<()> {
    match remove_file_once(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            if let Some(parent) = path.parent() {
                make_directory_writable(parent);
            }
            remove_file_once(path)
        }
        Err(error) => Err(error),
    }
}

fn remove_file_once(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(_) => {
            let metadata = fs::metadata(path)?;
            let mut permissions = metadata.permissions();
            clear_readonly(&mut permissions);
            fs::set_permissions(path, permissions)?;
            match fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error),
            }
        }
    }
}

/// Remove a directory, clearing read-only permissions on it and its
/// parent and retrying once when the first attempt is refused.
fn remove_dir_any(path: &Path) -> io::Result<()> {
    match fs::remove_dir(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            make_directory_writable(path);
            if let Some(parent) = path.parent() {
                make_directory_writable(parent);
            }
            match fs::remove_dir(path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error),
            }
        }
        Err(error) => Err(error),
    }
}

/// Remove OS sidecar files directly inside `dir` so a migrated source
/// folder can still be removed.
fn remove_os_metadata_files(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if is_os_metadata_file(&entry.path()) {
            let _ = remove_file_any(&entry.path());
        }
    }
}

/// Remove only what this move created in the destination, deepest and
/// newest first. Pre-existing destination entries are never touched:
/// validation refused conflicts and creation tracked every new path.
fn rollback(created_files: &[PathBuf], created_dirs: &[PathBuf]) {
    for path in created_files.iter().rev() {
        let _ = remove_file_any(path);
    }
    for path in created_dirs.iter().rev() {
        let _ = remove_dir_any(path);
    }
}

/// Remove the transferred entries from the previous directory. Runs
/// only after the copy verified and the new location persisted; a
/// failure is a non-fatal warning because the new directory is
/// already the verified, active location.
///
/// Only files whose current contents still match the hash retained
/// from verification are removed. The destination is rehashed first
/// and the source immediately before removal, so an edit landing
/// while an earlier file is being checked cannot be mistaken for
/// the verified contents. Directories are then removed bottom-up
/// only when empty. Anything added or edited after the scan was
/// never transferred and is preserved (with a warning).
fn cleanup_source(manifest: &ProjectsDirManifest, verified_hashes: &[String]) -> Option<String> {
    let mut warning: Option<String> = None;
    let no_cancel = AtomicBool::new(false);
    let files: Vec<_> = manifest
        .entries
        .iter()
        .filter(|entry| !entry.is_dir)
        .collect();
    for (entry, verified_hash) in files.iter().zip(verified_hashes.iter()) {
        let source_path = manifest.source.join(&entry.relative);
        let destination_path = manifest.destination.join(&entry.relative);
        match fs::symlink_metadata(&source_path) {
            Ok(metadata) if metadata.is_file() => {}
            Ok(_) => {
                set_cleanup_warning(&mut warning, manifest, "a file changed type");
                continue;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                set_cleanup_warning(&mut warning, manifest, &error.to_string());
                continue;
            }
        }
        let unchanged = matches!(
            hash_file(&destination_path, &no_cancel),
            Ok(hash) if &hash == verified_hash
        ) && matches!(
            hash_file(&source_path, &no_cancel),
            Ok(hash) if &hash == verified_hash
        );
        if !unchanged {
            set_cleanup_warning(&mut warning, manifest, "a file changed during the move");
            continue;
        }
        if let Err(error) = remove_file_any(&source_path) {
            set_cleanup_warning(&mut warning, manifest, &error.to_string());
        }
    }
    if files.len() != verified_hashes.len() {
        set_cleanup_warning(
            &mut warning,
            manifest,
            "the verified file list did not match the move manifest",
        );
    }
    for entry in manifest.entries.iter().rev().filter(|entry| entry.is_dir) {
        let target = manifest.source.join(&entry.relative);
        match remove_dir_any(&target) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) if error.kind() == io::ErrorKind::DirectoryNotEmpty => {
                // OS sidecars were never migrated, so they are the only
                // files a fully transferred folder may still hold.
                remove_os_metadata_files(&target);
                match remove_dir_any(&target) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(_) => set_cleanup_warning(
                        &mut warning,
                        manifest,
                        "some folders still contain files that were added or changed during the move",
                    ),
                }
            }
            Err(_) => set_cleanup_warning(
                &mut warning,
                manifest,
                "some folders still contain files that were added or changed during the move",
            ),
        }
    }
    if let Ok(mut entries) = fs::read_dir(&manifest.source)
        && entries.any(|entry| match entry {
            Ok(entry) => !is_os_metadata_file(&entry.path()),
            Err(_) => true,
        })
    {
        set_cleanup_warning(
            &mut warning,
            manifest,
            "some files were added to the previous directory during the move",
        );
    }
    warning
}

fn set_cleanup_warning(warning: &mut Option<String>, manifest: &ProjectsDirManifest, detail: &str) {
    if warning.is_none() {
        *warning = Some(format!(
            "The new directory is active, but some files were left in the previous directory ({}): {detail}. They were not part of the verified move.",
            manifest.source.display()
        ));
    }
}

/// Open `path` in the native file manager (Explorer, Finder, or the
/// Linux file manager), creating nothing. Callers create the folder
/// first when it may not exist yet.
pub fn open_directory(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    let mut command = std::process::Command::new("explorer");
    #[cfg(target_os = "macos")]
    let mut command = std::process::Command::new("open");
    #[cfg(target_os = "linux")]
    let mut command = std::process::Command::new("xdg-open");
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        let _ = path;
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Opening the file manager is not supported on this platform.",
        ));
    }
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    command
        .arg(path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
}

/// Human-readable byte size matching the app's MiB/KiB style.
pub fn format_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024. * 1024.))
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;

    fn write_project(root: &Path, id: &str, files: &[(&str, &[u8])]) {
        let dir = root.join(id);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(".refract.json"),
            format!("{{\"id\":\"{id}\",\"name\":\"{id}\"}}"),
        )
        .unwrap();
        for (name, contents) in files {
            let path = dir.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, contents).unwrap();
        }
    }

    /// Make `path` read-only the way its platform enforces it: the
    /// read-only attribute on Windows, an owner-only read/execute mode
    /// on Unix.
    fn set_readonly(path: &Path, readonly: bool) {
        let mut permissions = fs::metadata(path).unwrap().permissions();
        #[cfg(windows)]
        permissions.set_readonly(readonly);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            permissions.set_mode(if readonly { 0o500 } else { 0o700 });
        }
        fs::set_permissions(path, permissions).unwrap();
    }

    #[test]
    fn moves_multiple_projects_recursively_and_switches_the_preference() {
        let source_root = tempfile::tempdir().unwrap();
        let profile_root = tempfile::tempdir().unwrap();
        let destination_root = tempfile::tempdir().unwrap();
        let source = source_root.path().join("projects");
        let destination = destination_root.path().join("elsewhere/papers");
        write_project(
            &source,
            "11111111-1111-1111-1111-111111111111",
            &[
                ("main.tex", b"one"),
                ("sections/a.tex", b"nested"),
                ("fig.bin", &[0, 1, 2]),
            ],
        );
        write_project(
            &source,
            "22222222-2222-2222-2222-222222222222",
            &[("main.tex", b"two")],
        );
        // Deleted-project trash inside the projects directory moves too.
        let trash = source.join(PROJECT_TRASH_DIR).join("gone");
        fs::create_dir_all(&trash).unwrap();
        fs::write(trash.join(".refract.json"), "{}").unwrap();
        fs::create_dir_all(source.join("empty-dir")).unwrap();

        let profile = Profile::new(profile_root.path());
        let percents = Rc::new(RefCell::new(Vec::new()));
        let seen = percents.clone();
        let outcome = move_projects_dir(
            &source,
            &destination,
            &profile,
            &AtomicBool::new(false),
            &mut |progress| seen.borrow_mut().push(progress.percent),
        )
        .unwrap();

        let percents = percents.borrow();
        assert_eq!(percents.first(), Some(&0));
        assert_eq!(percents.last(), Some(&100));
        assert!(
            percents.windows(2).all(|pair| pair[0] <= pair[1]),
            "progress must be monotonic: {percents:?}"
        );
        assert!(percents.iter().all(|percent| *percent <= 100));

        assert_eq!(outcome.stats.project_count, 2);
        assert_eq!(outcome.cleanup_warning, None);
        let moved = destination.join("11111111-1111-1111-1111-111111111111");
        assert_eq!(fs::read(moved.join("sections/a.tex")).unwrap(), b"nested");
        assert_eq!(fs::read(moved.join("fig.bin")).unwrap(), [0, 1, 2]);
        assert_eq!(
            fs::read(
                destination
                    .join(PROJECT_TRASH_DIR)
                    .join("gone/.refract.json")
            )
            .unwrap(),
            b"{}"
        );
        assert!(destination.join("empty-dir").is_dir());
        // Source entries are gone only after verification + persist.
        assert!(!source.join("11111111-1111-1111-1111-111111111111").exists());
        assert!(!source.join(PROJECT_TRASH_DIR).exists());
        // The preference switched; configuration stayed in the profile.
        assert_eq!(profile.configured_projects_dir(), outcome.destination);
        assert!(profile.projects_dir_is_custom());
        assert_eq!(
            profile.default_projects_dir(),
            profile_root.path().join("projects")
        );
        assert_eq!(
            profile.projects_dir_preference_file().parent(),
            Some(profile_root.path())
        );
    }

    #[test]
    fn validation_rejects_same_nested_ancestor_conflicting_and_unwritable_destinations() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("projects");
        write_project(
            &source,
            "33333333-3333-3333-3333-333333333333",
            &[("main.tex", b"x")],
        );

        // Same path, spelled differently.
        assert!(validate_destination(&source, &source.join(".")).is_err());
        // Inside the current directory.
        let nested = validate_destination(&source, &source.join("inner"));
        assert!(nested.is_err_and(|error| error.to_string().contains("inside")));
        // An ancestor containing the current directory.
        let ancestor = validate_destination(&source, root.path());
        assert!(ancestor.is_err_and(|error| error.to_string().contains("contains")));
        // A destination that is a file.
        let file = root.path().join("a-file");
        fs::write(&file, "x").unwrap();
        assert!(validate_destination(&source, &file).is_err());
        // Below a file: cannot be created.
        assert!(validate_destination(&source, &file.join("child")).is_err());
        // Conflicting project file already at the destination.
        let occupied = root.path().join("occupied");
        let conflict = occupied.join("33333333-3333-3333-3333-333333333333/main.tex");
        fs::create_dir_all(conflict.parent().unwrap()).unwrap();
        fs::write(&conflict, "keep me").unwrap();
        let error = validate_destination(&source, &occupied).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&conflict).unwrap(), "keep me");
    }

    #[test]
    fn validation_ignores_harmless_os_metadata_files() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("projects");
        write_project(
            &source,
            "77777777-7777-7777-7777-777777777777",
            &[("main.tex", b"x")],
        );
        let destination = root.path().join("fresh-folder");
        fs::create_dir_all(&destination).unwrap();
        for name in [".DS_Store", "Thumbs.db", "desktop.ini", "._main.tex"] {
            fs::write(destination.join(name), "sidecar").unwrap();
        }
        assert!(validate_destination(&source, &destination).is_ok());
        // Real content still rejects.
        fs::write(destination.join("notes.txt"), "mine").unwrap();
        let error = validate_destination(&source, &destination).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    }

    #[test]
    fn validation_leaves_missing_destination_uncreated() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("projects");
        write_project(
            &source,
            "99999999-9999-9999-9999-999999999999",
            &[("main.tex", b"x")],
        );
        let nested_missing = root.path().join("missing-parent/papers");
        assert!(validate_destination(&source, &nested_missing).is_ok());
        assert!(!root.path().join("missing-parent").exists());
    }

    #[test]
    fn cancellation_preserves_os_metadata_in_the_destination() {
        let source_root = tempfile::tempdir().unwrap();
        let profile_root = tempfile::tempdir().unwrap();
        let destination_root = tempfile::tempdir().unwrap();
        let source = source_root.path().join("projects");
        write_project(
            &source,
            "88888888-8888-8888-8888-888888888888",
            &[("a.tex", b"aaaa"), ("b.tex", b"bbbb")],
        );
        let destination = destination_root.path().join("target");
        fs::create_dir_all(&destination).unwrap();
        fs::write(destination.join(".DS_Store"), "sidecar").unwrap();

        let profile = Profile::new(profile_root.path());
        let cancel = Arc::new(AtomicBool::new(false));
        let cancelling = cancel.clone();
        let error = move_projects_dir(&source, &destination, &profile, &cancel, &mut |progress| {
            if progress.phase == MovePhase::Moving && progress.files_done > 0 {
                cancelling.store(true, Ordering::Relaxed);
            }
        })
        .unwrap_err();
        assert!(matches!(error, MoveError::Cancelled), "{error}");
        assert_eq!(
            fs::read_to_string(destination.join(".DS_Store")).unwrap(),
            "sidecar",
            "pre-existing OS metadata is never rolled back"
        );
        assert!(
            !destination
                .join("88888888-8888-8888-8888-888888888888")
                .exists()
        );
    }

    #[test]
    fn cancellation_rolls_back_only_new_destination_files() {
        let source_root = tempfile::tempdir().unwrap();
        let profile_root = tempfile::tempdir().unwrap();
        let destination_root = tempfile::tempdir().unwrap();
        let source = source_root.path().join("projects");
        write_project(
            &source,
            "44444444-4444-4444-4444-444444444444",
            &[("a.tex", b"aaaa"), ("b.tex", b"bbbb"), ("c.tex", b"cccc")],
        );
        let destination = destination_root.path().join("target");

        let profile = Profile::new(profile_root.path());
        let cancel = Arc::new(AtomicBool::new(false));
        let cancelling = cancel.clone();
        let error = move_projects_dir(&source, &destination, &profile, &cancel, &mut |progress| {
            if progress.phase == MovePhase::Moving && progress.bytes_done > 0 {
                cancelling.store(true, Ordering::Relaxed);
            }
        })
        .unwrap_err();
        assert!(matches!(error, MoveError::Cancelled), "{error}");

        // Source untouched, preference unchanged, destination clean.
        assert_eq!(
            fs::read(source.join("44444444-4444-4444-4444-444444444444/a.tex")).unwrap(),
            b"aaaa"
        );
        assert_eq!(
            profile.configured_projects_dir(),
            profile.default_projects_dir()
        );
        // The destination root was created by this move and rolled back.
        assert!(!destination.exists());
    }

    #[test]
    fn cleanup_preserves_files_changed_or_added_after_verification() {
        let source_root = tempfile::tempdir().unwrap();
        let profile_root = tempfile::tempdir().unwrap();
        let destination_root = tempfile::tempdir().unwrap();
        let source = source_root.path().join("projects");
        let id = "66666666-6666-6666-6666-666666666666";
        write_project(
            &source,
            id,
            &[("main.tex", b"original"), ("notes.tex", b"keep")],
        );
        let destination = destination_root.path().join("target");
        let profile = Profile::new(profile_root.path());
        let edited_source = source.clone();
        let outcome = move_projects_dir(
            &source,
            &destination,
            &profile,
            &AtomicBool::new(false),
            &mut |progress| {
                if progress.phase == MovePhase::UpdatingSettings && progress.percent == 97 {
                    // Simulates an edit landing after verification.
                    fs::write(
                        edited_source.join(id).join("main.tex"),
                        "edited during move",
                    )
                    .unwrap();
                    fs::write(edited_source.join("stray.txt"), "added during move").unwrap();
                }
            },
        )
        .unwrap();

        assert!(outcome.cleanup_warning.is_some());
        // The verified copy switched; the late edit was not transferred
        // and is preserved in the previous directory.
        assert_eq!(
            fs::read_to_string(destination.join(id).join("main.tex")).unwrap(),
            "original"
        );
        assert_eq!(
            fs::read_to_string(source.join(id).join("main.tex")).unwrap(),
            "edited during move"
        );
        assert_eq!(
            fs::read_to_string(source.join("stray.txt")).unwrap(),
            "added during move"
        );
        assert!(!source.join(id).join("notes.tex").exists());
        assert_eq!(profile.configured_projects_dir(), outcome.destination);
    }

    #[test]
    fn cleanup_revalidates_against_retained_verification_hashes() {
        let source_root = tempfile::tempdir().unwrap();
        let destination_root = tempfile::tempdir().unwrap();
        let source = source_root.path().join("projects");
        let destination = destination_root.path().join("papers");
        for root in [&source, &destination] {
            fs::create_dir_all(root.join("proj")).unwrap();
            fs::write(root.join("proj/a.tex"), "original").unwrap();
            fs::write(root.join("proj/b.tex"), "keep").unwrap();
        }
        let no_cancel = AtomicBool::new(false);
        let hashes = vec![
            hash_file(&source.join("proj/a.tex"), &no_cancel).unwrap(),
            hash_file(&source.join("proj/b.tex"), &no_cancel).unwrap(),
        ];
        // An edit landing after verification must survive cleanup,
        // while the untouched sibling is removed.
        fs::write(source.join("proj/a.tex"), "edited").unwrap();
        let manifest = ProjectsDirManifest {
            source: source.clone(),
            destination: destination.clone(),
            entries: vec![
                ManifestEntry {
                    relative: PathBuf::from("proj"),
                    is_dir: true,
                    size: 0,
                },
                ManifestEntry {
                    relative: PathBuf::from("proj/a.tex"),
                    is_dir: false,
                    size: 8,
                },
                ManifestEntry {
                    relative: PathBuf::from("proj/b.tex"),
                    is_dir: false,
                    size: 4,
                },
            ],
            stats: ProjectsDirStats::default(),
        };
        let warning = cleanup_source(&manifest, &hashes);
        assert!(warning.is_some());
        assert_eq!(
            fs::read_to_string(source.join("proj/a.tex")).unwrap(),
            "edited"
        );
        assert!(!source.join("proj/b.tex").exists());
        assert_eq!(
            fs::read_to_string(destination.join("proj/a.tex")).unwrap(),
            "original"
        );
    }

    #[test]
    fn moves_an_empty_projects_directory() {
        let source_root = tempfile::tempdir().unwrap();
        let profile_root = tempfile::tempdir().unwrap();
        let destination_root = tempfile::tempdir().unwrap();
        let source = source_root.path().join("projects");
        fs::create_dir_all(&source).unwrap();
        let destination = destination_root.path().join("fresh");
        let profile = Profile::new(profile_root.path());
        let outcome = move_projects_dir(
            &source,
            &destination,
            &profile,
            &AtomicBool::new(false),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(outcome.stats, ProjectsDirStats::default());
        assert!(destination.is_dir());
        // The stored path is normalized (macOS canonicalizes /var to
        // /private/var), so compare against the outcome destination.
        assert_eq!(profile.configured_projects_dir(), outcome.destination);
        assert!(outcome.destination.ends_with("fresh"));
    }

    #[cfg(unix)]
    #[test]
    fn scan_rejects_symbolic_links() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("projects");
        write_project(
            &source,
            "55555555-5555-5555-5555-555555555555",
            &[("main.tex", b"x")],
        );
        let outside = root.path().join("outside.txt");
        fs::write(&outside, "secret").unwrap();
        std::os::unix::fs::symlink(
            &outside,
            source.join("55555555-5555-5555-5555-555555555555/link.txt"),
        )
        .unwrap();
        let error = scan_projects_dir(&source).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn validation_treats_case_variant_ancestors_like_the_platform_filesystem() {
        let root = tempfile::tempdir().unwrap();
        // Neither path exists yet, so normalization keeps the typed
        // casing and the platform's case rule decides the answer.
        let nested = validate_destination(
            &root.path().join("later-projects"),
            &root.path().join("LATER-PROJECTS").join("inner"),
        );
        let ancestor = validate_destination(
            &root.path().join("OUTER").join("projects"),
            &root.path().join("outer"),
        );
        if cfg!(windows) {
            let error = nested.unwrap_err();
            assert!(error.to_string().contains("inside"), "{error}");
            let error = ancestor.unwrap_err();
            assert!(error.to_string().contains("contains"), "{error}");
        } else {
            assert!(nested.is_ok(), "{:?}", nested.err());
            assert!(ancestor.is_ok(), "{:?}", ancestor.err());
        }
    }

    #[test]
    fn moves_when_source_and_destination_both_contain_os_metadata() {
        let source_root = tempfile::tempdir().unwrap();
        let profile_root = tempfile::tempdir().unwrap();
        let destination_root = tempfile::tempdir().unwrap();
        let source = source_root.path().join("projects");
        let id = "cccccccc-cccc-cccc-cccc-cccccccccccc";
        write_project(&source, id, &[("main.tex", b"x")]);
        fs::write(source.join(".DS_Store"), "source root").unwrap();
        fs::write(source.join(id).join("Thumbs.db"), "source project").unwrap();
        let destination = destination_root.path().join("target");
        fs::create_dir_all(&destination).unwrap();
        fs::write(destination.join(".DS_Store"), "destination root").unwrap();
        fs::write(destination.join("Thumbs.db"), "destination folder").unwrap();

        let profile = Profile::new(profile_root.path());
        let outcome = move_projects_dir(
            &source,
            &destination,
            &profile,
            &AtomicBool::new(false),
            &mut |_| {},
        )
        .unwrap();

        assert_eq!(outcome.cleanup_warning, None);
        // The destination's own sidecars are never touched or overwritten.
        assert_eq!(
            fs::read_to_string(destination.join(".DS_Store")).unwrap(),
            "destination root"
        );
        assert_eq!(
            fs::read_to_string(destination.join("Thumbs.db")).unwrap(),
            "destination folder"
        );
        // Sidecars are not migrated; the project's real files are.
        assert!(!destination.join(id).join("Thumbs.db").exists());
        assert_eq!(
            fs::read_to_string(destination.join(id).join("main.tex")).unwrap(),
            "x"
        );
        // The migrated source folder is cleaned despite its sidecar; the
        // source root's sidecar is left safely without a warning.
        assert!(!source.join(id).exists());
        assert!(source.join(".DS_Store").exists());
    }

    #[test]
    fn scan_rejects_trees_deeper_than_the_project_depth_cap() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("projects");
        fs::create_dir_all(&source).unwrap();
        // Canonicalize the base so long Windows paths keep working.
        let source = source.canonicalize().unwrap();
        let mut deep = source.clone();
        for _ in 0..=crate::MAX_PROJECT_FILE_DEPTH {
            deep.push("d");
        }
        fs::create_dir_all(&deep).unwrap();
        let error = scan_projects_dir(&source).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("deeply"), "{error}");
    }

    #[test]
    fn cleanup_removes_a_read_only_source_directory() {
        let source_root = tempfile::tempdir().unwrap();
        let profile_root = tempfile::tempdir().unwrap();
        let destination_root = tempfile::tempdir().unwrap();
        let source = source_root.path().join("projects");
        let id = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
        write_project(&source, id, &[("main.tex", b"content")]);
        let project_dir = source.join(id);
        set_readonly(&project_dir, true);
        let destination = destination_root.path().join("target");
        let profile = Profile::new(profile_root.path());
        let outcome = move_projects_dir(
            &source,
            &destination,
            &profile,
            &AtomicBool::new(false),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(outcome.cleanup_warning, None);
        assert!(!project_dir.exists());
        assert_eq!(
            fs::read_to_string(destination.join(id).join("main.tex")).unwrap(),
            "content"
        );
    }

    #[test]
    fn rollback_removes_files_inside_a_read_only_destination_directory() {
        let source_root = tempfile::tempdir().unwrap();
        let profile_root = tempfile::tempdir().unwrap();
        let destination_root = tempfile::tempdir().unwrap();
        let source = source_root.path().join("projects");
        let id = "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb";
        write_project(
            &source,
            id,
            &[("a.tex", b"aaaa"), ("b.tex", b"bbbb"), ("c.tex", b"cccc")],
        );
        let destination = destination_root.path().join("target");
        let profile = Profile::new(profile_root.path());
        let cancel = Arc::new(AtomicBool::new(false));
        let cancelling = cancel.clone();
        let target_dir = destination.join(id);
        let mut locked = false;
        let error = move_projects_dir(&source, &destination, &profile, &cancel, &mut |progress| {
            if progress.phase == MovePhase::Moving && progress.files_done > 0 && !locked {
                locked = true;
                set_readonly(&target_dir, true);
                cancelling.store(true, Ordering::Relaxed);
            }
        })
        .unwrap_err();
        assert!(matches!(error, MoveError::Cancelled), "{error}");
        assert!(
            !destination.exists(),
            "rollback removes everything the move created"
        );
    }
}
