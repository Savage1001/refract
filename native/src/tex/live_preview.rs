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
    text: String,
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
    root: String,
    exe: PathBuf,
    files: Vec<(PathBuf, PathBuf)>,
    stamps: Vec<(u64, Option<std::time::SystemTime>)>,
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
    let root_dir_id =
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
        && w.root_dir_id == root_dir_id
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
    let key = if cfg!(any(windows, target_os = "macos")) {
        root.to_lowercase()
    } else {
        root.to_owned()
    };
    let prefix = key.rsplit_once('/').map_or("", |(p, _)| p);
    // Collect relative paths, directory identities, and WIN32_FIND_DATA stamps
    // in one directory walk so unchanged private-snapshot inputs skip
    // canonicalize/open/read/hash without trusting async watcher delivery.
    collect_live_tree(
        dir,
        Path::new(""),
        Some(""),
        0,
        &[key.clone()].into(),
        &[prefix].into(),
        &mut files,
        &mut stamps,
        &mut dirs,
        &mut dir_ids,
        None,
        cancel,
    )?;
    if cancel.load(Ordering::Relaxed) {
        return Ok(None);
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
            .is_some_and(|w| w.stamps == stamps && stamps.iter().all(|(_, m)| m.is_some()));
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

/// Non-blocking ultra-fast path for warm single-line BloodTex delta frames.
/// Returns `Some((pdf, hint))` only when a warm worker is immediately free,
/// directory identities (volume+file-index / dev+ino, non-link) and every
/// tracked file's `(path, len, mtime)` authoritatively match the snapshot,
/// the OS watcher reports no same-size/same-mtime overwrite event, and
/// BloodTex replies within the shared 4 ms budget. Never blocks the UI thread
/// waiting for a full compile, never spawns a process, and never kills a
/// worker on a 4 ms timeout (leaves `in_flight = true` to drain safely next).
#[cfg(feature = "desktop")]
pub(crate) fn try_compile_delta_sync(
    dir: &Path,
    tools: &TexToolchain,
    root: &str,
    text: &str,
) -> Option<(RetainedPdf, Option<PdfDeltaHint>)> {
    if STOP.load(Ordering::Acquire) || text.is_empty() || text.len() > 32 * 1024 * 1024 {
        return None;
    }
    let deadline = Instant::now() + Duration::from_millis(4);
    let root_dir_id = dir_identity(dir)?;
    let canonical_dir = dir.canonicalize().ok()?;
    let exe = tools.bloodtex().ok()?;
    let mut guard = POOL.iter().find_map(|s| {
        s.try_lock().ok().filter(|g| {
            g.as_ref().is_some_and(|w| {
                !w.in_flight
                    && w.dir == dir
                    && w.canonical_dir == canonical_dir
                    && w.root_dir_id == root_dir_id
                    && w.root == root
                    && w.exe == exe.path
                    && w._watcher.is_some()
                    && !w.watcher_dirty.load(Ordering::Acquire)
            })
        })
    })?;
    let w = guard.as_mut()?;
    let key = if cfg!(any(windows, target_os = "macos")) {
        root.to_lowercase()
    } else {
        root.to_owned()
    };
    let prefix = key.rsplit_once('/').map_or("", |(p, _)| p);
    let mut files = Vec::with_capacity(w.files.len());
    let mut stamps = Vec::with_capacity(w.stamps.len());
    let mut dirs = Vec::with_capacity(w.dirs.len());
    let mut dir_ids = Vec::with_capacity(w.dir_ids.len());
    let cancel = AtomicBool::new(false);
    collect_live_tree(
        dir,
        Path::new(""),
        Some(""),
        0,
        &[key.clone()].into(),
        &[prefix].into(),
        &mut files,
        &mut stamps,
        &mut dirs,
        &mut dir_ids,
        Some((deadline, 512, 32)),
        &cancel,
    )
    .ok()?;
    if w.files != files
        || w.dirs != dirs
        || w.dir_ids != dir_ids
        || w.stamps != stamps
        || !stamps.iter().all(|(_, m)| m.is_some())
        || w.watcher_dirty.load(Ordering::Acquire)
    {
        return None;
    }
    let remaining = deadline.checked_duration_since(Instant::now())?;
    if remaining.is_zero() {
        return None;
    }
    if w.io
        .req_tx
        .try_send(WorkerIoRequest {
            text: text.to_owned(),
            prev_pdf: w.prev_pdf.clone(),
        })
        .is_err()
    {
        guard.take();
        return None;
    }
    w.in_flight = true;
    let remaining = deadline.saturating_duration_since(Instant::now());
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
            text: text.to_owned(),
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

#[allow(clippy::too_many_arguments)]
fn collect_live_tree(
    source_root: &Path,
    stage_root: &Path,
    prefix: Option<&str>,
    depth: usize,
    overlaid: &std::collections::HashSet<String>,
    overlaid_dirs: &std::collections::HashSet<&str>,
    files: &mut Vec<(PathBuf, PathBuf)>,
    stamps: &mut Vec<(u64, Option<std::time::SystemTime>)>,
    directories: &mut Vec<PathBuf>,
    dir_ids: &mut Vec<DirId>,
    limits: Option<(Instant, usize, usize)>,
    cancel: &AtomicBool,
) -> io::Result<()> {
    if depth >= crate::MAX_PROJECT_FILE_DEPTH {
        return Ok(());
    }
    if let Some((deadline, _, _)) = limits
        && Instant::now() >= deadline
    {
        return Err(invalid("Preview fast check timed out"));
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
        if let Some((deadline, _, _)) = limits
            && Instant::now() >= deadline
        {
            return Err(invalid("Preview fast check timed out"));
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let name = entry.file_name();
        let name_str = name.to_str();
        if name_str.is_some_and(crate::ProjectFilePath::is_refract_reserved) {
            continue;
        }
        let src_path = entry.path();
        #[cfg(windows)]
        let meta_result = entry.metadata();
        #[cfg(not(windows))]
        let meta_result = fs::symlink_metadata(&src_path);
        let meta = match meta_result {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if is_link(&meta) {
            continue;
        }
        let dst_path = stage_root.join(&name);
        if meta.is_dir() {
            if let Some((_, _, max_dirs)) = limits
                && directories.len() >= max_dirs
            {
                return Err(invalid("Preview fast check directory limit"));
            }
            let Some(id) = dir_identity(&src_path) else {
                if limits.is_some() {
                    return Err(invalid("Preview directory changed during check"));
                }
                continue;
            };
            let next_prefix = match (prefix, name_str) {
                (Some(""), Some(s)) => Some(s.to_owned()),
                (Some(p), Some(s)) => Some(format!("{p}/{s}")),
                _ => None,
            };
            directories.push(dst_path.clone());
            dir_ids.push(id);
            collect_live_tree(
                &src_path,
                &dst_path,
                next_prefix.as_deref(),
                depth + 1,
                overlaid,
                overlaid_dirs,
                files,
                stamps,
                directories,
                dir_ids,
                limits,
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
                if let Some((_, max_files, _)) = limits
                    && files.len() >= max_files
                {
                    return Err(invalid("Preview fast check file limit"));
                }
                files.push((src_path, dst_path));
                stamps.push((meta.len(), meta.modified().ok()));
            }
        }
    }
    Ok(())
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
}
