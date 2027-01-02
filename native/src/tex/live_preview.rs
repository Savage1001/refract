use super::*;
use std::{
    io::{BufRead, BufReader},
    process::{Child, ChildStdout, Stdio},
    sync::{Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

static STOP: AtomicBool = AtomicBool::new(false);

type Slot = Mutex<Option<Worker>>;
static POOL: [Slot; 2] = [const { Mutex::new(None) }; 2];
const IDLE: Duration = Duration::from_secs(10);

struct WorkerIoRequest {
    text: Arc<str>,
    prev_pdf: Option<Arc<Vec<u8>>>,
}

enum WorkerIoReply {
    Full(Arc<Vec<u8>>),
    Delta(Arc<Vec<u8>>, PdfDeltaHint),
    Err(io::Error),
}

/// Metadata identifying the exact single-string edit performed by a `D` delta
/// frame so the incremental PDF renderer can skip full document diffing and
/// reuse its cached single-line mini-PDF template.
#[derive(Clone)]
pub struct PdfDeltaHint {
    pub prev_pdf: Arc<Vec<u8>>,
    pub content_obj_id: usize,
    pub str_start: usize,
    pub old_len: usize,
    pub new_bytes: Vec<u8>,
}

struct WorkerIo {
    req_tx: mpsc::SyncSender<WorkerIoRequest>,
    res_rx: mpsc::Receiver<WorkerIoReply>,
}

fn spawn_worker_io(
    mut stdin: std::process::ChildStdin,
    stdout: ChildStdout,
) -> io::Result<WorkerIo> {
    let (req_tx, req_rx) = mpsc::sync_channel::<WorkerIoRequest>(1);
    let (res_tx, res_rx) = mpsc::sync_channel::<WorkerIoReply>(1);
    thread::Builder::new()
        .name("bloodtex-io".into())
        .spawn(move || {
            let mut reader = BufReader::new(stdout);
            while let Ok(req) = req_rx.recv() {
                let reply = (|| -> io::Result<WorkerIoReply> {
                    write!(stdin, "{:08}", req.text.len())?;
                    stdin.write_all(req.text.as_bytes())?;
                    stdin.flush()?;
                    let mut header = String::new();
                    reader.by_ref().take(128).read_line(&mut header)?;
                    let line = header
                        .strip_suffix('\n')
                        .ok_or_else(|| invalid("Invalid preview frame"))?;
                    if let Some(rest) = line.strip_prefix('D') {
                        let prev = req
                            .prev_pdf
                            .ok_or_else(|| invalid("Unexpected preview delta"))?;
                        let delta = parse_pdf_delta_header(rest)?;
                        let mut patch = vec![0u8; delta.new_len];
                        reader.read_exact(&mut patch)?;
                        let out = Arc::new(apply_pdf_delta(&prev, &delta, &patch)?);
                        let hint = PdfDeltaHint {
                            prev_pdf: prev,
                            content_obj_id: delta.content_obj_id,
                            str_start: delta.str_start,
                            old_len: delta.old_len,
                            new_bytes: patch,
                        };
                        Ok(WorkerIoReply::Delta(out, hint))
                    } else {
                        let size = line
                            .parse::<usize>()
                            .ok()
                            .filter(|n| (5..=64 * 1024 * 1024).contains(n))
                            .ok_or_else(|| invalid("Invalid preview frame"))?;
                        let mut bytes = vec![0; size];
                        reader.read_exact(&mut bytes)?;
                        if !bytes.starts_with(b"%PDF-") {
                            return Err(invalid("Invalid preview PDF"));
                        }
                        Ok(WorkerIoReply::Full(Arc::new(bytes)))
                    }
                })();
                let msg = match reply {
                    Ok(ok) => ok,
                    Err(err) => {
                        let _ = res_tx.send(WorkerIoReply::Err(err));
                        break;
                    }
                };
                if res_tx.send(msg).is_err() {
                    break;
                }
            }
        })?;
    Ok(WorkerIo { req_tx, res_rx })
}

// Metadata is opportunistic. Never wait for a busy worker or reuse a
// hint from a different compile, even if the PDF bytes happen to match.
pub fn preview_delta(pdf: &Arc<Vec<u8>>) -> Option<PdfDeltaHint> {
    POOL.iter().find_map(|slot| {
        let guard = slot.try_lock().ok()?;
        let worker = guard.as_ref()?;
        Arc::ptr_eq(worker.prev_pdf.as_ref()?, pdf)
            .then(|| worker.hint.clone())
            .flatten()
    })
}

#[cfg(feature = "desktop")]
fn start_dir_watcher(dir: &Path) -> (Option<notify::RecommendedWatcher>, Arc<AtomicBool>) {
    use notify::{RecursiveMode, Watcher};
    let dirty = Arc::new(AtomicBool::new(false));
    let flag = dirty.clone();
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        if res.is_ok() || res.is_err() {
            flag.store(true, Ordering::Release);
        }
    })
    .ok();
    if let Some(ref mut w) = watcher
        && w.watch(dir, RecursiveMode::Recursive).is_err()
    {
        dirty.store(true, Ordering::Release);
        watcher = None;
    }
    (watcher, dirty)
}

type DirId = (u64, u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    volume: u64,
    file_id: u64,
    len: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

#[cfg(windows)]
fn dir_identity(path: &Path) -> Option<DirId> {
    use std::{
        mem::MaybeUninit,
        os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    };
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        GetFileInformationByHandle,
    };
    let dir = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .ok()?;
    let mut info = MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    if unsafe { GetFileInformationByHandle(dir.as_raw_handle(), info.as_mut_ptr()) } == 0 {
        return None;
    }
    let info = unsafe { info.assume_init() };
    if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0
    {
        return None;
    }
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    Some((u64::from(info.dwVolumeSerialNumber), index))
}

#[cfg(unix)]
fn dir_identity(path: &Path) -> Option<DirId> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.is_symlink() || !meta.is_dir() {
        return None;
    }
    Some((meta.dev(), meta.ino()))
}

struct Worker {
    child: Child,
    io: WorkerIo,
    in_flight: bool,
    hint: Option<PdfDeltaHint>,
    _stage: tempfile::TempDir,
    #[cfg(feature = "desktop")]
    _watcher: Option<notify::RecommendedWatcher>,
    #[cfg(feature = "desktop")]
    watcher_dirty: Arc<AtomicBool>,
    dir: PathBuf,
    canonical_dir: PathBuf,
    root_dir_id: DirId,
    settings_stamp: Option<FileStamp>,
    root: String,
    exe: PathBuf,
    files: Vec<(PathBuf, PathBuf)>,
    stamps: Vec<Option<FileStamp>>,
    hashes: Vec<blake3::Hash>,
    dirs: Vec<PathBuf>,
    dir_ids: Vec<DirId>,
    prev_pdf: Option<Arc<Vec<u8>>>,
    last: Instant,
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub(super) fn forget(dir: &Path) {
    for slot in &POOL {
        if let Ok(mut guard) = slot.try_lock()
            && guard.as_ref().is_some_and(|w| w.dir == dir)
        {
            guard.take();
        }
    }
}

pub(super) fn compile(
    dir: &Path,
    parent: &Path,
    tools: &TexToolchain,
    root: &str,
    text: &str,
    cancel: &AtomicBool,
) -> io::Result<Option<RetainedPdf>> {
    let exe = tools.bloodtex()?;
    let (slot, mut guard) = POOL
        .iter()
        .find_map(|s| s.try_lock().ok().map(|g| (s, g)))
        .ok_or_else(|| invalid("Preview workers busy"))?;
    if STOP.load(Ordering::Acquire) {
        return Ok(None);
    }
    let mut worker = guard
        .take()
        .filter(|w| w.dir == dir && w.root == root && w.exe == exe.path);
    let canonical_dir = dir.canonicalize()?;
    let initial_root_dir_id =
        dir_identity(dir).ok_or_else(|| invalid("Preview directory unavailable or is a link"))?;
    // Arm the watcher before collecting the snapshot so events arriving during
    // verification are never missed. Consume (swap) the dirty flag *before*
    // verification — never clear it afterward. Always run authoritative
    // dir-identity + directory-tree validation; the watcher is an extra signal
    // for same-size/same-mtime overwrites, never a trust shortcut.
    #[cfg(feature = "desktop")]
    let (was_watcher_dirty, pending_watcher) = if let Some(w) = worker.as_ref()
        && w._watcher.is_some()
        && w.canonical_dir == canonical_dir
        && w.root_dir_id == initial_root_dir_id
    {
        (w.watcher_dirty.swap(false, Ordering::AcqRel), None)
    } else {
        (true, Some(start_dir_watcher(&canonical_dir)))
    };
    #[cfg(not(feature = "desktop"))]
    let was_watcher_dirty = false;
    let mut files = Vec::new();
    let mut stamps = Vec::new();
    let mut dirs = Vec::new();
    let mut dir_ids = Vec::new();
    let mut settings_stamp: Option<FileStamp> = None;
    #[cfg(windows)]
    let mut scan_buf = Vec::new();
    let key = if cfg!(any(windows, target_os = "macos")) {
        root.to_lowercase()
    } else {
        root.to_owned()
    };
    let prefix = key.rsplit_once('/').map_or("", |(p, _)| p);
    // Collect relative paths, directory identities, and FileIdBothDirectoryInfo
    // stamps in one directory walk (reusing one buffer and opening each dir
    // once) without trusting async watcher delivery.
    let scanned_root_id = collect_live_tree(
        dir,
        Path::new(""),
        Some(""),
        0,
        &key,
        prefix,
        &mut files,
        &mut stamps,
        &mut dirs,
        &mut dir_ids,
        Some(&mut settings_stamp),
        #[cfg(windows)]
        &mut scan_buf,
        None,
        cancel,
    )?;
    if cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }
    let root_dir_id =
        scanned_root_id.ok_or_else(|| invalid("Preview directory unavailable or is a link"))?;
    if root_dir_id != initial_root_dir_id {
        return Err(invalid("Preview directory changed during scan"));
    }
    let warm_same_tree = worker.as_ref().is_some_and(|w| {
        w.canonical_dir == canonical_dir
            && w.root_dir_id == root_dir_id
            && w.files == files
            && w.dirs == dirs
            && w.dir_ids == dir_ids
    });
    let warm_all_stamps_match = warm_same_tree
        && !was_watcher_dirty
        && worker
            .as_ref()
            .is_some_and(|w| w.stamps == stamps && stamps.iter().all(Option::is_some));
    // Keep persistent copies private. Long-lived hardlinks would make
    // assistant reads reject the original files as multiply linked.
    let verify = || -> io::Result<_> {
        let total = AtomicU64::new(0);
        let contents = workers::verify_files(&files, |(src, _)| {
            const LIMIT: u64 = 32 * 1024 * 1024;
            if STOP.load(Ordering::Acquire) || cancel.load(Ordering::Relaxed) {
                return Err(invalid("Preview interrupted"));
            }
            let file = crate::open_local_file(dir, src)?;
            let len = file.metadata()?.len();
            if len > LIMIT || total.fetch_add(len, Ordering::Relaxed) + len > LIMIT {
                return Err(invalid("Use transient staging for large projects"));
            }
            let mut bytes = Vec::new();
            file.take(len + 1).read_to_end(&mut bytes)?;
            if bytes.len() as u64 != len {
                return Err(invalid("Preview dependency changed"));
            }
            Ok(bytes)
        })?;
        let hashes: Vec<_> = contents.iter().map(|data| blake3::hash(data)).collect();
        Ok((contents, hashes))
    };
    // A warm process reads only its private snapshot. Overlap compilation
    // with verification, but never publish a frame from stale dependencies.
    let (fresh_snapshot, speculative) = if warm_all_stamps_match {
        let w = worker.as_mut().unwrap();
        let pdf = exchange(w, text, cancel);
        (None, Some(pdf))
    } else if warm_same_tree {
        let w = worker.as_mut().unwrap();
        let (snap, pdf) = thread::scope(|scope| {
            let check = scope.spawn(verify);
            let pdf = exchange(w, text, cancel);
            check
                .join()
                .expect("dependency verification panicked")
                .map(|snapshot| (snapshot, pdf))
        })?;
        (Some(snap), Some(pdf))
    } else {
        (Some(verify()?), None)
    };
    if stopping() || cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }
    if let Some((_, ref hashes)) = fresh_snapshot
        && worker.as_ref().is_some_and(|w| w.hashes != *hashes)
    {
        worker = None;
    }
    if speculative.is_none() {
        worker = None;
    }
    let started = worker.is_none();
    // Transfer any already-armed watcher before replacing `worker` so a
    // replacement process inherits an unbroken observation interval.
    #[cfg(feature = "desktop")]
    let carried_watcher = if let Some(pending) = pending_watcher {
        pending
    } else if let Some(w) = worker.as_mut() {
        (w._watcher.take(), w.watcher_dirty.clone())
    } else {
        let (w, d) = start_dir_watcher(&canonical_dir);
        d.store(true, Ordering::Release);
        (w, d)
    };
    let mut w = if let Some(mut w) = worker {
        #[cfg(feature = "desktop")]
        {
            w._watcher = carried_watcher.0;
            w.watcher_dirty = carried_watcher.1;
        }
        w.settings_stamp = settings_stamp;
        if let Some((_, hashes)) = fresh_snapshot {
            w.stamps = stamps;
            w.hashes = hashes;
        }
        w
    } else {
        let (contents, hashes) = fresh_snapshot.expect("cold preview must verify files");
        let stage = tempfile::Builder::new()
            .prefix("live-")
            .tempdir_in(parent)?;
        for path in &dirs {
            fs::create_dir(stage.path().join(path))?;
        }
        workers::verify_files(
            &files.iter().zip(&contents).collect::<Vec<_>>(),
            |((_, dst), data)| File::create_new(stage.path().join(dst))?.write_all(data),
        )?;
        let output = stage.path().join(".refract-build");
        fs::create_dir(&output)?;
        let mut command = Command::new(tool_path(&exe.path));
        command
            .current_dir(tool_path(stage.path()))
            .args([root, "-synctex=0", "-o"])
            .arg(tool_path(&output.join("main.pdf")))
            .env("REFRACT_PDF_STDOUT", "1")
            .env("REFRACT_PREVIEW_WORKER", "1")
            .env("REFRACT_PDF_DELTA", "1")
            // The private tree is immutable until the worker is replaced.
            .env("REFRACT_IMMUTABLE_INPUTS", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x08000000);
        }
        let mut child = command.spawn()?;
        let io = spawn_worker_io(child.stdin.take().unwrap(), child.stdout.take().unwrap())
            .inspect_err(|_| {
                let _ = child.kill();
                let _ = child.wait();
            })?;
        #[cfg(feature = "desktop")]
        let (_watcher, watcher_dirty) = carried_watcher;
        Worker {
            child,
            io,
            in_flight: false,
            hint: None,
            _stage: stage,
            #[cfg(feature = "desktop")]
            _watcher,
            #[cfg(feature = "desktop")]
            watcher_dirty,
            hashes,
            dir: dir.into(),
            canonical_dir,
            root_dir_id,
            settings_stamp,
            root: root.into(),
            exe: exe.path.clone(),
            files,
            stamps,
            dirs,
            dir_ids,
            prev_pdf: None,
            last: Instant::now(),
        }
    };
    let pdf = if started {
        exchange(&mut w, text, cancel)?
    } else {
        speculative.expect("warm preview was started")?
    };
    w.last = Instant::now();
    let pid = w.child.id();
    if !STOP.load(Ordering::Acquire) && w.child.try_wait()?.is_none() {
        *guard = Some(w);
        if started {
            thread::spawn(move || {
                loop {
                    thread::sleep(IDLE);
                    let Ok(mut g) = slot.lock() else { break };
                    let Some(current) = g.as_ref() else { break };
                    if current.child.id() != pid {
                        break;
                    }
                    if current.last.elapsed() >= IDLE {
                        g.take();
                        break;
                    }
                }
            });
        }
    }
    Ok((!cancel.load(Ordering::Relaxed)).then_some(pdf))
}

#[cfg(feature = "desktop")]
struct FastDeltaRequest {
    projects_dir: PathBuf,
    project: Project,
    relative: String,
    text: Arc<str>,
    deadline: Instant,
    reply_tx: mpsc::SyncSender<Option<(RetainedPdf, Option<PdfDeltaHint>)>>,
}

#[cfg(feature = "desktop")]
struct FastBusyGuard;

#[cfg(feature = "desktop")]
impl Drop for FastBusyGuard {
    fn drop(&mut self) {
        FAST_BUSY.store(false, Ordering::Release);
    }
}

#[cfg(feature = "desktop")]
static FAST_BUSY: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "desktop")]
static FAST_TX: std::sync::OnceLock<mpsc::SyncSender<FastDeltaRequest>> =
    std::sync::OnceLock::new();

#[cfg(feature = "desktop")]
fn fast_delta_sender() -> &'static mpsc::SyncSender<FastDeltaRequest> {
    FAST_TX.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel::<FastDeltaRequest>(1);
        let _ = thread::Builder::new()
            .name("bloodtex-fast".into())
            .spawn(move || {
                while let Ok(req) = rx.recv() {
                    let _busy = FastBusyGuard;
                    let result = run_fast_delta_bg(&req);
                    let _ = req.reply_tx.try_send(result);
                }
            });
        tx
    })
}

/// Non-blocking ultra-fast path for warm single-line BloodTex delta frames.
/// Performs ZERO filesystem syscalls and acquires ZERO `POOL` locks on the UI
/// thread: all toolchain lookup, directory-identity, per-file stamp/ID, and
/// BloodTex IPC work runs on the dedicated `bloodtex-fast` thread while the UI
/// waits on a hard 4 ms `recv_timeout`. Never blocks the UI on slow storage
/// or filesystem filters, never spawns a BloodTex process, and never kills a
/// worker on timeout (leaves `in_flight = true` to drain safely next).
#[cfg(feature = "desktop")]
pub(crate) fn try_compile_delta_sync(
    projects_dir: &Path,
    project: &Project,
    relative: &str,
    text: Arc<str>,
) -> Option<(RetainedPdf, Option<PdfDeltaHint>)> {
    if STOP.load(Ordering::Acquire) || text.is_empty() || text.len() > 32 * 1024 * 1024 {
        return None;
    }
    if FAST_BUSY
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return None;
    }
    let deadline = Instant::now() + Duration::from_millis(4);
    let (reply_tx, reply_rx) = mpsc::sync_channel(1);
    let req = FastDeltaRequest {
        projects_dir: projects_dir.to_owned(),
        project: project.clone(),
        relative: relative.to_owned(),
        text,
        deadline,
        reply_tx,
    };
    if fast_delta_sender().try_send(req).is_err() {
        FAST_BUSY.store(false, Ordering::Release);
        return None;
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    reply_rx.recv_timeout(remaining).ok().flatten()
}

#[cfg(feature = "desktop")]
fn run_fast_delta_bg(req: &FastDeltaRequest) -> Option<(RetainedPdf, Option<PdfDeltaHint>)> {
    if STOP.load(Ordering::Acquire) || Instant::now() >= req.deadline {
        return None;
    }
    // `checked_project_directory` already confirms `!is_link` and `canonicalize() == dir`.
    let dir = checked_project_directory(&req.projects_dir, &req.project).ok()?;
    let tools = TexToolchain::for_engine(LatexEngine::BloodTex).ok()?;
    let exe = tools.bloodtex().ok()?;
    let mut guard = POOL.iter().find_map(|s| {
        s.try_lock().ok().filter(|g| {
            g.as_ref().is_some_and(|w| {
                !w.in_flight
                    && w.dir == dir
                    && w.canonical_dir == dir
                    && w.root == req.relative
                    && w.exe == exe.path
                    && w.settings_stamp.is_some()
                    && w._watcher.is_some()
                    && !w.watcher_dirty.load(Ordering::Acquire)
            })
        })
    })?;
    let w = guard.as_mut()?;
    let key = if cfg!(any(windows, target_os = "macos")) {
        req.relative.to_lowercase()
    } else {
        req.relative.clone()
    };
    let prefix = key.rsplit_once('/').map_or("", |(p, _)| p);
    let mut files = Vec::with_capacity(w.files.len());
    let mut stamps = Vec::with_capacity(w.stamps.len());
    let mut dirs = Vec::with_capacity(w.dirs.len());
    let mut dir_ids = Vec::with_capacity(w.dir_ids.len());
    let mut settings_stamp: Option<FileStamp> = None;
    #[cfg(windows)]
    let mut scan_buf = Vec::new();
    let cancel = AtomicBool::new(false);
    let scanned_root_id = collect_live_tree(
        &dir,
        Path::new(""),
        Some(""),
        0,
        &key,
        prefix,
        &mut files,
        &mut stamps,
        &mut dirs,
        &mut dir_ids,
        Some(&mut settings_stamp),
        #[cfg(windows)]
        &mut scan_buf,
        Some((req.deadline, 512, 32)),
        &cancel,
    )
    .ok()??;
    if scanned_root_id != w.root_dir_id
        || settings_stamp.is_none()
        || settings_stamp != w.settings_stamp
        || w.files != files
        || w.dirs != dirs
        || w.dir_ids != dir_ids
        || w.stamps != stamps
        || !stamps.iter().all(Option::is_some)
        || w.watcher_dirty.load(Ordering::Acquire)
    {
        return None;
    }
    let remaining = req.deadline.checked_duration_since(Instant::now())?;
    if STOP.load(Ordering::Acquire) || remaining.is_zero() {
        return None;
    }
    if w.io
        .req_tx
        .try_send(WorkerIoRequest {
            text: Arc::clone(&req.text),
            prev_pdf: w.prev_pdf.clone(),
        })
        .is_err()
    {
        guard.take();
        return None;
    }
    w.in_flight = true;
    let remaining = req.deadline.saturating_duration_since(Instant::now());
    match w.io.res_rx.recv_timeout(remaining) {
        Ok(WorkerIoReply::Delta(bytes, hint)) => {
            w.in_flight = false;
            w.prev_pdf = Some(Arc::clone(&bytes));
            w.hint = Some(hint.clone());
            w.last = Instant::now();
            if w.watcher_dirty.load(Ordering::Acquire) {
                return None;
            }
            Some((RetainedPdf::Bytes(bytes), Some(hint)))
        }
        Ok(WorkerIoReply::Full(bytes)) => {
            w.in_flight = false;
            w.prev_pdf = Some(Arc::clone(&bytes));
            w.hint = None;
            w.last = Instant::now();
            if w.watcher_dirty.load(Ordering::Acquire) {
                return None;
            }
            Some((RetainedPdf::Bytes(bytes), None))
        }
        Ok(WorkerIoReply::Err(_)) | Err(mpsc::RecvTimeoutError::Disconnected) => {
            let _ = w.child.kill();
            guard.take();
            None
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            // Leave `in_flight = true` so the next `compile()` drains this
            // reply cleanly before writing another frame to stdin.
            None
        }
    }
}

fn drain_in_flight(w: &mut Worker, cancel: &AtomicBool) -> io::Result<()> {
    if !w.in_flight {
        return Ok(());
    }
    let start = Instant::now();
    loop {
        match w.io.res_rx.recv_timeout(Duration::from_millis(10)) {
            Ok(WorkerIoReply::Full(bytes)) => {
                w.in_flight = false;
                w.prev_pdf = Some(bytes);
                w.hint = None;
                return Ok(());
            }
            Ok(WorkerIoReply::Delta(bytes, hint)) => {
                w.in_flight = false;
                w.prev_pdf = Some(bytes);
                w.hint = Some(hint);
                return Ok(());
            }
            Ok(WorkerIoReply::Err(err)) => {
                w.in_flight = false;
                let _ = w.child.kill();
                return Err(err);
            }
            Err(mpsc::RecvTimeoutError::Timeout)
                if !STOP.load(Ordering::Acquire)
                    && !cancel.load(Ordering::Relaxed)
                    && start.elapsed() < Duration::from_secs(10) =>
            {
                continue;
            }
            Err(_) => {
                w.in_flight = false;
                let _ = w.child.kill();
                return Err(invalid("Preview interrupted"));
            }
        }
    }
}

fn exchange(w: &mut Worker, text: &str, cancel: &AtomicBool) -> io::Result<RetainedPdf> {
    drain_in_flight(w, cancel)?;
    let start = Instant::now();
    w.io.req_tx
        .try_send(WorkerIoRequest {
            text: Arc::from(text),
            prev_pdf: w.prev_pdf.clone(),
        })
        .map_err(|_| invalid("Preview worker closed"))?;
    w.in_flight = true;
    let (pdf, hint) = loop {
        match w.io.res_rx.recv_timeout(Duration::from_millis(10)) {
            Ok(WorkerIoReply::Full(bytes)) => break (bytes, None),
            Ok(WorkerIoReply::Delta(bytes, hint)) => break (bytes, Some(hint)),
            Ok(WorkerIoReply::Err(err)) => {
                w.in_flight = false;
                let _ = w.child.kill();
                return Err(err);
            }
            Err(mpsc::RecvTimeoutError::Timeout)
                if !STOP.load(Ordering::Acquire)
                    && !cancel.load(Ordering::Relaxed)
                    && start.elapsed() < Duration::from_secs(10) =>
            {
                continue;
            }
            Err(_) => {
                w.in_flight = false;
                let _ = w.child.kill();
                return Err(invalid("Preview interrupted"));
            }
        }
    };
    w.in_flight = false;
    w.prev_pdf = Some(Arc::clone(&pdf));
    w.hint = hint;
    Ok(RetainedPdf::Bytes(pdf))
}

struct PdfDelta {
    new_total: usize,
    str_start: usize,
    old_len: usize,
    new_len: usize,
    len_pos: usize,
    new_stream_len: u64,
    content_obj_id: usize,
    delta: i64,
}

fn parse_pdf_delta_header(s: &str) -> io::Result<PdfDelta> {
    fn next_token<'a>(parts: &mut std::str::Split<'a, char>) -> io::Result<&'a str> {
        parts
            .next()
            .ok_or_else(|| invalid("Invalid preview delta header"))
    }
    fn next_usize(parts: &mut std::str::Split<'_, char>) -> io::Result<usize> {
        next_token(parts)?
            .parse::<usize>()
            .map_err(|_| invalid("Invalid preview delta header"))
    }
    let mut parts = s.split(' ');
    let new_total = next_usize(&mut parts)?;
    let str_start = next_usize(&mut parts)?;
    let old_len = next_usize(&mut parts)?;
    let new_len = next_usize(&mut parts)?;
    let len_pos = next_usize(&mut parts)?;
    let new_stream_len = next_token(&mut parts)?
        .parse::<u64>()
        .map_err(|_| invalid("Invalid preview delta header"))?;
    let content_obj_id = next_usize(&mut parts)?;
    let delta = next_token(&mut parts)?
        .parse::<i64>()
        .map_err(|_| invalid("Invalid preview delta header"))?;
    if parts.next().is_some()
        || !(5..=64 * 1024 * 1024).contains(&new_total)
        || old_len > i64::MAX as usize
        || new_len > 1024
        || new_len as i128 - old_len as i128 != delta as i128
    {
        return Err(invalid("Invalid preview delta bounds"));
    }
    Ok(PdfDelta {
        new_total,
        str_start,
        old_len,
        new_len,
        len_pos,
        new_stream_len,
        content_obj_id,
        delta,
    })
}

fn find_bytes(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    let end = from.checked_add(needle.len())?;
    if needle.is_empty() || end > hay.len() {
        return None;
    }
    hay[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|off| from + off)
}

fn parse_ascii_u64(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(bytes).ok()?.parse().ok()
}

fn apply_pdf_delta(prev: &[u8], d: &PdfDelta, replacement: &[u8]) -> io::Result<Vec<u8>> {
    let str_end = d
        .str_start
        .checked_add(d.old_len)
        .filter(|&end| end <= prev.len())
        .ok_or_else(|| invalid("Invalid preview delta range"))?;
    let len_end = d
        .len_pos
        .checked_add(10)
        .filter(|&end| end <= d.str_start)
        .ok_or_else(|| invalid("Invalid preview delta length slot"))?;
    if d.len_pos < 11
        || &prev[d.len_pos - 11..d.len_pos] != b"<< /Length "
        || !prev[d.len_pos..len_end]
            .iter()
            .all(|b| *b == b' ' || b.is_ascii_digit())
    {
        return Err(invalid("Invalid preview delta length slot"));
    }
    if replacement.len() != d.new_len || !prev.starts_with(b"%PDF-") {
        return Err(invalid("Invalid preview delta payload"));
    }
    let out_len_i128 = prev.len() as i128 + d.delta as i128;
    let out_len = usize::try_from(out_len_i128)
        .ok()
        .filter(|&n| (5..=64 * 1024 * 1024).contains(&n) && n == d.new_total)
        .ok_or_else(|| invalid("Invalid preview delta size"))?;
    let mut out = Vec::with_capacity(out_len);
    out.extend_from_slice(&prev[..d.str_start]);
    out.extend_from_slice(replacement);
    out.extend_from_slice(&prev[str_end..]);
    // Rewrite the fixed 10-char right-aligned /Length slot.
    let len_str = d.new_stream_len.to_string();
    if len_str.len() > 10 {
        return Err(invalid("Invalid preview stream length"));
    }
    out[d.len_pos..len_end].fill(b' ');
    let start_digits = len_end - len_str.len();
    out[start_digits..len_end].copy_from_slice(len_str.as_bytes());
    // Shift xref entries > content_obj_id and update startxref.
    let sx_search = out.len().saturating_sub(128);
    let sx_pos = find_bytes(&out, b"startxref\n", sx_search)
        .map(|p| p + 10)
        .ok_or_else(|| invalid("Missing startxref in preview delta"))?;
    let sx_end = find_bytes(&out, b"\n%%EOF", sx_pos)
        .ok_or_else(|| invalid("Missing EOF in preview delta"))?;
    let old_xref = parse_ascii_u64(&out[sx_pos..sx_end])
        .ok_or_else(|| invalid("Invalid startxref in preview delta"))?;
    let new_xref_i128 = old_xref as i128 + d.delta as i128;
    let new_xref = u64::try_from(new_xref_i128)
        .map_err(|_| invalid("Negative xref offset in preview delta"))?;
    let new_xref_usize =
        usize::try_from(new_xref).map_err(|_| invalid("Xref offset overflow in preview delta"))?;
    if find_bytes(&out, b"xref\n0 ", new_xref_usize) != Some(new_xref_usize) {
        return Err(invalid("Missing xref table in preview delta"));
    }
    let count_start = new_xref_usize + 7;
    let count_end = find_bytes(&out, b"\n", count_start)
        .ok_or_else(|| invalid("Invalid xref count in preview delta"))?;
    let obj_count = parse_ascii_u64(&out[count_start..count_end])
        .ok_or_else(|| invalid("Invalid xref count in preview delta"))?;
    let obj_count =
        usize::try_from(obj_count).map_err(|_| invalid("Xref count overflow in preview delta"))?;
    let entries_start = count_end + 1;
    let entries_len = obj_count
        .checked_mul(20)
        .ok_or_else(|| invalid("Xref table size overflow in preview delta"))?;
    let entries_end = entries_start
        .checked_add(entries_len)
        .filter(|&end| end <= out.len())
        .ok_or_else(|| invalid("Xref table out of bounds"))?;
    let _ = entries_end;
    let first_shifted = d
        .content_obj_id
        .checked_add(1)
        .ok_or_else(|| invalid("Content object ID overflow in preview delta"))?;
    for obj in first_shifted..obj_count {
        let off_pos = entries_start
            .checked_add(
                obj.checked_mul(20)
                    .ok_or_else(|| invalid("Xref entry overflow"))?,
            )
            .filter(|&p| p + 20 <= out.len())
            .ok_or_else(|| invalid("Xref entry out of bounds"))?;
        let entry = &out[off_pos..off_pos + 20];
        if entry[10] != b' ' || entry[16] != b' ' || !matches!(&entry[18..20], b" \n" | b"\r\n") {
            return Err(invalid("Malformed xref entry in preview delta"));
        }
        if entry[17] != b'n' {
            continue;
        }
        let old_off =
            parse_ascii_u64(&entry[..10]).ok_or_else(|| invalid("Invalid xref entry offset"))?;
        let new_off_i128 = old_off as i128 + d.delta as i128;
        let new_off = u64::try_from(new_off_i128)
            .ok()
            .filter(|&v| v <= 9_999_999_999)
            .ok_or_else(|| invalid("Xref entry offset out of range"))?;
        let mut v = new_off;
        for p in (off_pos..off_pos + 10).rev() {
            out[p] = b'0' + (v % 10) as u8;
            v /= 10;
        }
    }
    let new_sx_str = new_xref.to_string();
    if new_sx_str.len() == sx_end - sx_pos {
        out[sx_pos..sx_end].copy_from_slice(new_sx_str.as_bytes());
    } else {
        out.splice(sx_pos..sx_end, new_sx_str.bytes());
    }
    Ok(out)
}

#[cfg(windows)]
type DirEntryList = Vec<(std::ffi::OsString, bool, Option<FileStamp>)>;

#[cfg(windows)]
fn read_dir_entries_with_ids(
    dir_path: &Path,
    buf: &mut Vec<u64>,
) -> io::Result<Option<(DirId, DirEntryList)>> {
    use std::{
        ffi::OsString,
        mem::{MaybeUninit, align_of, offset_of, size_of},
        os::windows::{ffi::OsStringExt, fs::OpenOptionsExt, io::AsRawHandle},
    };
    use windows_sys::Win32::{
        Foundation::{ERROR_MORE_DATA, ERROR_NO_MORE_FILES},
        Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_BOTH_DIR_INFO,
            FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FileIdBothDirectoryInfo,
            GetFileInformationByHandle, GetFileInformationByHandleEx,
        },
    };
    let dir = match std::fs::OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(dir_path)
    {
        Ok(dir) => dir,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut handle_info = MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    if unsafe { GetFileInformationByHandle(dir.as_raw_handle(), handle_info.as_mut_ptr()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let handle_info = unsafe { handle_info.assume_init() };
    if handle_info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || handle_info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0
    {
        return Ok(None);
    }
    let volume = u64::from(handle_info.dwVolumeSerialNumber);
    let dir_id = (
        volume,
        (u64::from(handle_info.nFileIndexHigh) << 32) | u64::from(handle_info.nFileIndexLow),
    );
    if buf.is_empty() {
        buf.resize(8192, 0);
    }
    let mut out = Vec::new();
    let name_offset = offset_of!(FILE_ID_BOTH_DIR_INFO, FileName);
    loop {
        let buf_bytes = buf.len() * size_of::<u64>();
        let ok = unsafe {
            GetFileInformationByHandleEx(
                dir.as_raw_handle(),
                FileIdBothDirectoryInfo,
                buf.as_mut_ptr().cast(),
                u32::try_from(buf_bytes).map_err(|_| invalid("Directory buffer overflow"))?,
            )
        };
        if ok == 0 {
            let err = io::Error::last_os_error();
            match err.raw_os_error() {
                Some(code) if code == ERROR_NO_MORE_FILES as i32 => break,
                Some(code) if code == ERROR_MORE_DATA as i32 && buf.len() < 32_768 => {
                    buf.resize(buf.len() * 2, 0);
                    continue;
                }
                _ => return Err(err),
            }
        }
        let raw = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), buf_bytes) };
        let mut offset = 0usize;
        loop {
            if !offset.is_multiple_of(align_of::<FILE_ID_BOTH_DIR_INFO>())
                || offset
                    .checked_add(size_of::<FILE_ID_BOTH_DIR_INFO>())
                    .is_none_or(|end| end > buf_bytes)
            {
                return Err(invalid("Malformed directory entry buffer"));
            }
            let info = unsafe { &*(raw.as_ptr().add(offset).cast::<FILE_ID_BOTH_DIR_INFO>()) };
            let name_len = info.FileNameLength as usize;
            let name_start = offset
                .checked_add(name_offset)
                .ok_or_else(|| invalid("Directory entry name offset overflow"))?;
            let name_end = name_start
                .checked_add(name_len)
                .filter(|&end| end <= buf_bytes && name_len.is_multiple_of(2))
                .ok_or_else(|| invalid("Malformed directory entry name"))?;
            let name_u16 = unsafe {
                std::slice::from_raw_parts(raw.as_ptr().add(name_start).cast::<u16>(), name_len / 2)
            };
            if name_u16 != [b'.' as u16] && name_u16 != [b'.' as u16, b'.' as u16] {
                let attrs = info.FileAttributes;
                if attrs & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
                    let is_dir = attrs & FILE_ATTRIBUTE_DIRECTORY != 0;
                    let stamp = if !is_dir
                        && info.FileId != 0
                        && info.EndOfFile >= 0
                        && info.LastWriteTime != 0
                        && info.ChangeTime != 0
                    {
                        Some(FileStamp {
                            volume,
                            file_id: info.FileId as u64,
                            len: info.EndOfFile as u64,
                            mtime: (info.LastWriteTime, 0),
                            ctime: (info.ChangeTime, 0),
                        })
                    } else {
                        None
                    };
                    let _ = name_end;
                    out.push((OsString::from_wide(name_u16), is_dir, stamp));
                }
            }
            if info.NextEntryOffset == 0 {
                break;
            }
            offset = offset
                .checked_add(info.NextEntryOffset as usize)
                .filter(|&next| next < buf_bytes)
                .ok_or_else(|| invalid("Malformed directory entry offset"))?;
        }
    }
    Ok(Some((dir_id, out)))
}

#[allow(clippy::too_many_arguments)]
fn collect_live_tree(
    source_root: &Path,
    stage_root: &Path,
    prefix: Option<&str>,
    depth: usize,
    overlaid: &str,
    overlaid_dir: &str,
    files: &mut Vec<(PathBuf, PathBuf)>,
    stamps: &mut Vec<Option<FileStamp>>,
    directories: &mut Vec<PathBuf>,
    dir_ids: &mut Vec<DirId>,
    mut settings_stamp: Option<&mut Option<FileStamp>>,
    #[cfg(windows)] scan_buf: &mut Vec<u64>,
    limits: Option<(Instant, usize, usize)>,
    cancel: &AtomicBool,
) -> io::Result<Option<DirId>> {
    if depth >= crate::MAX_PROJECT_FILE_DEPTH {
        return Ok(None);
    }
    if let Some((deadline, _, _)) = limits
        && Instant::now() >= deadline
    {
        return Err(invalid("Preview fast check timed out"));
    }
    let fold_case = cfg!(any(windows, target_os = "macos"));
    let dir_has_overlay = prefix.is_some_and(|p| {
        if fold_case {
            p.eq_ignore_ascii_case(overlaid_dir) || p.to_lowercase() == overlaid_dir
        } else {
            p == overlaid_dir
        }
    });
    #[cfg(windows)]
    let (this_dir_id, entries) = match read_dir_entries_with_ids(source_root, scan_buf)? {
        Some(pair) => pair,
        None => {
            if limits.is_some() {
                return Err(invalid("Preview directory unavailable or changed"));
            }
            return Ok(None);
        }
    };
    #[cfg(not(windows))]
    let (this_dir_id, entries) = {
        use std::os::unix::fs::MetadataExt;
        let Some(id) = dir_identity(source_root) else {
            if limits.is_some() {
                return Err(invalid("Preview directory unavailable or changed"));
            }
            return Ok(None);
        };
        let iter = match fs::read_dir(source_root) {
            Ok(iter) => iter,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if limits.is_some() {
                    return Err(invalid("Preview directory unavailable or changed"));
                }
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let mut out = Vec::new();
        for entry in iter {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let name = entry.file_name();
            let src_path = entry.path();
            let meta = match fs::symlink_metadata(&src_path) {
                Ok(meta) => meta,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            if is_link(&meta) {
                continue;
            }
            if meta.is_dir() {
                out.push((name, true, None));
            } else if meta.is_file() {
                out.push((
                    name,
                    false,
                    Some(FileStamp {
                        volume: meta.dev(),
                        file_id: meta.ino(),
                        len: meta.len(),
                        mtime: (meta.mtime(), meta.mtime_nsec()),
                        ctime: (meta.ctime(), meta.ctime_nsec()),
                    }),
                ));
            }
        }
        (id, out)
    };
    for (name, is_dir, stamp) in entries {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        if let Some((deadline, _, _)) = limits
            && Instant::now() >= deadline
        {
            return Err(invalid("Preview fast check timed out"));
        }
        let name_str = name.to_str();
        if name_str.is_some_and(crate::ProjectFilePath::is_refract_reserved) {
            if depth == 0
                && !is_dir
                && let Some(slot) = settings_stamp.as_mut()
                && name_str.is_some_and(|n| {
                    if fold_case {
                        n.eq_ignore_ascii_case(".refract.json")
                    } else {
                        n == ".refract.json"
                    }
                })
            {
                **slot = stamp;
            }
            continue;
        }
        let src_path = source_root.join(&name);
        let dst_path = stage_root.join(&name);
        if is_dir {
            if let Some((_, _, max_dirs)) = limits
                && directories.len() >= max_dirs
            {
                return Err(invalid("Preview fast check directory limit"));
            }
            let dir_idx = directories.len();
            directories.push(dst_path.clone());
            dir_ids.push((0, 0));
            let next_prefix = match (prefix, name_str) {
                (Some(""), Some(s)) => Some(s.to_owned()),
                (Some(p), Some(s)) => Some(format!("{p}/{s}")),
                _ => None,
            };
            let child_id = collect_live_tree(
                &src_path,
                &dst_path,
                next_prefix.as_deref(),
                depth + 1,
                overlaid,
                overlaid_dir,
                files,
                stamps,
                directories,
                dir_ids,
                None,
                #[cfg(windows)]
                scan_buf,
                limits,
                cancel,
            )?;
            if let Some(id) = child_id {
                dir_ids[dir_idx] = id;
            } else {
                directories.pop();
                dir_ids.pop();
            }
        } else {
            let is_overlaid = dir_has_overlay
                && match (prefix, name_str) {
                    (Some(p), Some(s)) => {
                        let rel = if p.is_empty() {
                            s.to_owned()
                        } else {
                            format!("{p}/{s}")
                        };
                        if fold_case {
                            rel.to_lowercase() == overlaid
                        } else {
                            rel == overlaid
                        }
                    }
                    _ => false,
                };
            if !is_overlaid {
                if let Some((_, max_files, _)) = limits
                    && files.len() >= max_files
                {
                    return Err(invalid("Preview fast check file limit"));
                }
                files.push((src_path, dst_path));
                stamps.push(stamp);
            }
        }
    }
    Ok(Some(this_dir_id))
}

pub(super) fn stopping() -> bool {
    STOP.load(Ordering::Acquire)
}

pub(super) fn shutdown() {
    STOP.store(true, Ordering::Release);
    for slot in &POOL {
        if let Ok(mut guard) = slot.lock() {
            guard.take();
        }
    }
}

#[cfg(test)]
pub(super) fn pid(dir: &Path) -> Option<u32> {
    POOL.iter().find_map(|slot| {
        let guard = slot.lock().ok()?;
        guard
            .as_ref()
            .filter(|w| w.dir == dir)
            .map(|w| w.child.id())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_pdf(line: &str) -> Vec<u8> {
        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.4\n");
        let off5 = pdf.len();
        let stream = format!("BT\n/F1 10 Tf\n1 0 0 1 149 515 Tm\n({line}) Tj\nET");
        let hdr = format!("5 0 obj\n<< /Length {:>10} >>\nstream\n", stream.len());
        pdf.extend_from_slice(hdr.as_bytes());
        pdf.extend_from_slice(stream.as_bytes());
        pdf.extend_from_slice(b"\nendstream\nendobj\n");
        let off6 = pdf.len();
        pdf.extend_from_slice(b"6 0 obj\n<< /Type /Catalog >>\nendobj\n");
        let xref = pdf.len();
        pdf.extend_from_slice(b"xref\n0 7\n");
        for off in [0usize, 0, 0, 0, 0, off5, off6] {
            pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!("trailer\n<< /Size 7 >>\nstartxref\n{xref}\n%%EOF\n").as_bytes(),
        );
        pdf
    }

    #[test]
    fn delta_patch_reconstructs_exact_pdf_and_updates_xref() {
        let before = sample_pdf("Typing here.");
        let expected = sample_pdf("Typing here.xyz");
        let str_start = find_bytes(&before, b"Typing here.", 0).unwrap();
        let len_pos = find_bytes(&before, b"<< /Length ", 0).unwrap() + 11;
        let hdr = format!(
            "{} {str_start} 12 15 {len_pos} {} 5 3",
            expected.len(),
            b"BT\n/F1 10 Tf\n1 0 0 1 149 515 Tm\n(Typing here.xyz) Tj\nET".len()
        );
        let delta = parse_pdf_delta_header(&hdr).unwrap();
        let got = apply_pdf_delta(&before, &delta, b"Typing here.xyz").unwrap();
        assert_eq!(got, expected);
    }

    #[test]
    fn delta_patch_rejects_mismatched_delta_and_bounds() {
        assert!(parse_pdf_delta_header("100 10 5 6 2 50 5 9").is_err());
        assert!(parse_pdf_delta_header(&format!("100 10 {} 1 2 50 5 0", usize::MAX)).is_err());
        assert_eq!(find_bytes(b"abc", b"b", usize::MAX), None);
        let before = sample_pdf("hi");
        let delta =
            parse_pdf_delta_header(&format!("{} 9999 2 3 0 50 5 1", before.len() + 1)).unwrap();
        assert!(apply_pdf_delta(&before, &delta, b"hi!").is_err());
    }

    #[test]
    fn delta_patch_preserves_free_xref_entries_and_validates_length_slot() {
        let make_pdf_with_free = |line: &str| {
            let mut pdf = Vec::new();
            pdf.extend_from_slice(b"%PDF-1.4\n");
            let off5 = pdf.len();
            let stream = format!("BT\n/F1 10 Tf\n1 0 0 1 149 515 Tm\n({line}) Tj\nET");
            let hdr = format!("5 0 obj\n<< /Length {:>10} >>\nstream\n", stream.len());
            pdf.extend_from_slice(hdr.as_bytes());
            pdf.extend_from_slice(stream.as_bytes());
            pdf.extend_from_slice(b"\nendstream\nendobj\n");
            let off7 = pdf.len();
            pdf.extend_from_slice(b"7 0 obj\n<< /Type /Catalog >>\nendobj\n");
            let xref = pdf.len();
            pdf.extend_from_slice(b"xref\n0 8\n");
            for (idx, off) in [0usize, 0, 0, 0, 0, off5, 123, off7]
                .into_iter()
                .enumerate()
            {
                let (generation, flag) = if idx == 6 { (1, 'f') } else { (0, 'n') };
                pdf.extend_from_slice(format!("{off:010} {generation:05} {flag} \n").as_bytes());
            }
            pdf.extend_from_slice(
                format!("trailer\n<< /Size 8 >>\nstartxref\n{xref}\n%%EOF\n").as_bytes(),
            );
            pdf
        };
        let before = make_pdf_with_free("ab");
        let expected = make_pdf_with_free("abcde");
        let str_start = find_bytes(&before, b"ab", 0).unwrap();
        let len_pos = find_bytes(&before, b"<< /Length ", 0).unwrap() + 11;
        let hdr = format!(
            "{} {str_start} 2 5 {len_pos} {} 5 3",
            expected.len(),
            b"BT\n/F1 10 Tf\n1 0 0 1 149 515 Tm\n(abcde) Tj\nET".len()
        );
        let delta = parse_pdf_delta_header(&hdr).unwrap();
        let got = apply_pdf_delta(&before, &delta, b"abcde").unwrap();
        assert_eq!(got, expected);

        // Invalid /Length prefix must be rejected even if bounds are otherwise valid.
        let bad_len = parse_pdf_delta_header(&format!(
            "{} {str_start} 2 5 {} {} 5 3",
            expected.len(),
            len_pos - 1,
            b"BT\n/F1 10 Tf\n1 0 0 1 149 515 Tm\n(abcde) Tj\nET".len()
        ))
        .unwrap();
        assert!(apply_pdf_delta(&before, &bad_len, b"abcde").is_err());

        // Non-digit/space byte inside the /Length slot must be rejected.
        let mut corrupt = before.clone();
        corrupt[len_pos] = b'X';
        assert!(apply_pdf_delta(&corrupt, &delta, b"abcde").is_err());
    }

    #[test]
    fn collect_live_tree_detects_same_length_mtime_preserving_replacement() {
        let temp = tempfile::tempdir().unwrap();
        let dep = temp.path().join("dep.tex");
        fs::write(&dep, b"hello").unwrap();
        let orig_mtime = fs::metadata(&dep).unwrap().modified().unwrap();
        let snapshot = |dir: &Path| {
            let mut files = Vec::new();
            let mut stamps = Vec::new();
            let mut dirs = Vec::new();
            let mut dir_ids = Vec::new();
            #[cfg(windows)]
            let mut scan_buf = Vec::new();
            let cancel = AtomicBool::new(false);
            collect_live_tree(
                dir,
                Path::new(""),
                Some(""),
                0,
                "",
                "",
                &mut files,
                &mut stamps,
                &mut dirs,
                &mut dir_ids,
                None,
                #[cfg(windows)]
                &mut scan_buf,
                None,
                &cancel,
            )
            .unwrap();
            (files, stamps)
        };
        let (files_a, stamps_a) = snapshot(temp.path());
        assert_eq!(files_a.len(), 1);
        assert!(stamps_a[0].is_some());

        // Replace with a same-length file whose mtime matches `orig_mtime`.
        let replacement = temp.path().join("dep.new");
        let f = File::create(&replacement).unwrap();
        f.set_modified(orig_mtime).unwrap();
        drop(f);
        fs::write(&replacement, b"world").unwrap();
        File::options()
            .write(true)
            .open(&replacement)
            .unwrap()
            .set_modified(orig_mtime)
            .unwrap();
        fs::rename(&replacement, &dep).unwrap();
        let (files_b, stamps_b) = snapshot(temp.path());
        assert_eq!(files_a, files_b);
        assert!(stamps_b[0].is_some());
        assert_ne!(stamps_a[0], stamps_b[0]);
    }

    #[test]
    fn collect_live_tree_tracks_settings_stamp() {
        let temp = tempfile::tempdir().unwrap();
        let settings = temp.path().join(".refract.json");
        fs::write(&settings, br#"{"latexEngine":"bloodtex"}"#).unwrap();
        let scan = |dir: &Path| {
            let mut files = Vec::new();
            let mut stamps = Vec::new();
            let mut dirs = Vec::new();
            let mut dir_ids = Vec::new();
            let mut settings_stamp: Option<FileStamp> = None;
            #[cfg(windows)]
            let mut scan_buf = Vec::new();
            let cancel = AtomicBool::new(false);
            collect_live_tree(
                dir,
                Path::new(""),
                Some(""),
                0,
                "",
                "",
                &mut files,
                &mut stamps,
                &mut dirs,
                &mut dir_ids,
                Some(&mut settings_stamp),
                #[cfg(windows)]
                &mut scan_buf,
                None,
                &cancel,
            )
            .unwrap();
            assert!(
                files.is_empty(),
                ".refract.json must stay excluded from stage"
            );
            settings_stamp
        };
        let stamp_a = scan(temp.path()).expect("expected .refract.json stamp");
        let orig_mtime = fs::metadata(&settings).unwrap().modified().unwrap();
        let replacement = temp.path().join(".refract.json.new");
        fs::write(&replacement, br#"{"latexEngine":"pdflatex"}"#).unwrap();
        File::options()
            .write(true)
            .open(&replacement)
            .unwrap()
            .set_modified(orig_mtime)
            .unwrap();
        fs::rename(&replacement, &settings).unwrap();
        let stamp_b = scan(temp.path()).expect("expected updated .refract.json stamp");
        assert_ne!(stamp_a, stamp_b);
    }
}
