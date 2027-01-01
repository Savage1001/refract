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

struct Worker {
    child: Child,
    reader: BufReader<ChildStdout>,
    _stage: tempfile::TempDir,
    dir: PathBuf,
    root: String,
    exe: PathBuf,
    files: Vec<(PathBuf, PathBuf)>,
    hashes: Vec<blake3::Hash>,
    dirs: Vec<PathBuf>,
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
    let mut files = Vec::new();
    let mut dirs = Vec::new();
    let key = if cfg!(any(windows, target_os = "macos")) {
        root.to_lowercase()
    } else {
        root.to_owned()
    };
    let prefix = key.rsplit_once('/').map_or("", |(p, _)| p);
    // Collect relative paths first so removed and atomically replaced inputs
    // invalidate the whole private tree before another frame can use it.
    stage_project_tree(
        dir,
        Path::new(""),
        Some(""),
        0,
        &[key.clone()].into(),
        &[prefix].into(),
        &mut files,
        Some(&mut dirs),
        cancel,
    )?;
    if cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }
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
    let ((contents, hashes), speculative) = if let Some(w) = worker.as_mut()
        && w.files == files
        && w.dirs == dirs
    {
        thread::scope(|scope| {
            let check = scope.spawn(verify);
            let pdf = exchange(w, text, cancel);
            check
                .join()
                .expect("dependency verification panicked")
                .map(|snapshot| (snapshot, Some(pdf)))
        })?
    } else {
        (verify()?, None)
    };
    if stopping() || cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }
    if speculative.is_none() || worker.as_ref().is_some_and(|w| w.hashes != hashes) {
        worker = None;
    }
    let started = worker.is_none();
    let mut w = if let Some(w) = worker {
        w
    } else {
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
        let reader = BufReader::new(child.stdout.take().unwrap());
        Worker {
            child,
            reader,
            _stage: stage,
            hashes,
            dir: dir.into(),
            root: root.into(),
            exe: exe.path.clone(),
            files,
            dirs,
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

fn exchange(w: &mut Worker, text: &str, cancel: &AtomicBool) -> io::Result<RetainedPdf> {
    let mut pipe = w.child.stdin.take().unwrap();
    let input = &mut pipe;
    let reader = &mut w.reader;
    let start = Instant::now();
    let pdf = thread::scope(|scope| {
        let (tx, rx) = mpsc::channel();
        scope.spawn(move || {
            let result = (|| -> io::Result<_> {
                write!(input, "{:08}", text.len())?;
                input.write_all(text.as_bytes())?;
                let mut header = String::new();
                reader.by_ref().take(16).read_line(&mut header)?;
                let size = header
                    .strip_suffix('\n')
                    .and_then(|s| s.parse::<usize>().ok())
                    .filter(|n| (5..=64 * 1024 * 1024).contains(n))
                    .ok_or_else(|| invalid("Invalid preview frame"))?;
                let mut bytes = vec![0; size];
                reader.read_exact(&mut bytes)?;
                if !bytes.starts_with(b"%PDF-") {
                    return Err(invalid("Invalid preview PDF"));
                }
                Ok(RetainedPdf::Bytes(Arc::new(bytes)))
            })();
            let _ = tx.send(result);
        });
        loop {
            match rx.recv_timeout(Duration::from_millis(10)) {
                Ok(result) => break result,
                Err(mpsc::RecvTimeoutError::Timeout)
                    if !STOP.load(Ordering::Acquire)
                        && !cancel.load(Ordering::Relaxed)
                        && start.elapsed() < Duration::from_secs(10) =>
                {
                    continue;
                }
                _ => {
                    let _ = w.child.kill();
                    break Err(invalid("Preview interrupted"));
                }
            }
        }
    })?;
    w.child.stdin = Some(pipe);
    Ok(pdf)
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
