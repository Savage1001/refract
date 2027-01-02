use crate::process_output::CapturedOutput;
use std::{
    io,
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

const PROCESS_LOG_LIMIT: usize = 100_000;
/// Generous wall-clock bound for one LaTeX/BibTeX/Biber step. A build may run
/// several steps, each bounded separately; Cancel remains available meanwhile.
pub(crate) const STEP_TIMEOUT: Duration = Duration::from_secs(900);

pub(crate) struct ProcessOutput {
    pub(crate) code: Option<i32>,
    pub(crate) log: String,
}

pub(crate) fn run_process(command: Command, cancel: &AtomicBool) -> io::Result<ProcessOutput> {
    run_process_with_timeout(command, cancel, STEP_TIMEOUT)
}

pub(crate) fn run_process_with_timeout(
    command: Command,
    cancel: &AtomicBool,
    timeout: Duration,
) -> io::Result<ProcessOutput> {
    if cancel.load(Ordering::Relaxed) {
        return Ok(ProcessOutput {
            code: None,
            log: "Compilation cancelled.".into(),
        });
    }
    // Name the tool that actually failed to start so the install hint is not
    // misleading when xelatex, lualatex, bibtex or biber is the missing step.
    let tool = Path::new(command.get_program())
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .unwrap_or("pdflatex")
        .to_owned();
    // Only a missing executable is flattened to the install hint; a timeout
    // keeps its TimedOut kind and message so a hung step is not misreported.
    let (code, output) = capture_process(
        command,
        cancel,
        Some(timeout),
        PROCESS_LOG_LIMIT,
        "TeX step timed out",
        None,
    )
    .map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("A local LaTeX installation with {tool} is required."),
            )
        } else {
            error
        }
    })?;
    let mut log = String::from_utf8_lossy(&output.bytes).into_owned();
    if cancel.load(Ordering::Relaxed) {
        log.push_str("\nCompilation cancelled.");
    }
    Ok(ProcessOutput { code, log })
}

pub(super) fn query_process(
    command: Command,
    cancel: &AtomicBool,
    timeout: Duration,
    limit: usize,
) -> io::Result<Vec<u8>> {
    if cancel.load(Ordering::Relaxed) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "SyncTeX query cancelled",
        ));
    }
    let (code, output) = capture_process(
        command,
        cancel,
        Some(timeout),
        limit,
        "SyncTeX query timed out",
        None,
    )?;
    if cancel.load(Ordering::Relaxed) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "SyncTeX query cancelled",
        ));
    }
    if output.truncated {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "SyncTeX output is too large",
        ));
    }
    match code {
        Some(0) => Ok(output.bytes),
        _ => Err(io::Error::other(format!(
            "SyncTeX query failed. {}",
            error_excerpt(&String::from_utf8_lossy(&output.bytes))
        ))),
    }
}

/// The first ~500 bytes of a failed tool's output, on a char boundary.
/// The captured output itself can be far larger than a useful message.
fn error_excerpt(output: &str) -> &str {
    let output = output.trim();
    if output.len() <= 500 {
        return output;
    }
    let mut end = 500;
    while !output.is_char_boundary(end) {
        end -= 1;
    }
    output[..end].trim_end()
}

/// Keep binary stdout separate from the bounded diagnostic tail. Both
/// readers must run while the compiler is alive or a full pipe can stall it.
pub(super) fn run_pdf<T: Send>(
    command: Command,
    cancel: &AtomicBool,
    read_pdf: impl FnOnce(io::PipeReader) -> io::Result<T> + Send,
) -> io::Result<(ProcessOutput, io::Result<T>)> {
    if cancel.load(Ordering::Relaxed) {
        return Ok((
            ProcessOutput {
                code: None,
                log: String::new(),
            },
            Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "Compilation cancelled",
            )),
        ));
    }
    let (reader, writer) = io::pipe()?;
    thread::scope(|scope| {
        let pdf = scope.spawn(move || read_pdf(reader));
        let (code, diagnostics) = capture_process(
            command,
            cancel,
            Some(STEP_TIMEOUT),
            PROCESS_LOG_LIMIT,
            "BloodTex timed out",
            Some(writer),
        )?;
        let output = ProcessOutput {
            code,
            log: String::from_utf8_lossy(&diagnostics.bytes).into_owned(),
        };
        Ok((
            output,
            pdf.join()
                .map_err(|_| io::Error::other("PDF reader failed"))?,
        ))
    })
}

const PROCESS_POLL_INTERVAL: Duration = Duration::from_millis(25);

fn capture_process(
    mut command: Command,
    cancel: &AtomicBool,
    timeout: Option<Duration>,
    limit: usize,
    timeout_message: &'static str,
    stdout: Option<io::PipeWriter>,
) -> io::Result<(Option<i32>, CapturedOutput)> {
    let (reader, writer) = io::pipe()?;
    let stdout = match stdout {
        Some(pipe) => pipe,
        None => writer.try_clone()?,
    };
    command.stdin(Stdio::null()).stdout(stdout).stderr(writer);
    let mut process = ManagedProcess::spawn(command)?;
    let started = Instant::now();
    thread::scope(|scope| {
        let output = scope.spawn(move || CapturedOutput::read(reader, limit));
        let status = loop {
            if cancel.load(Ordering::Relaxed) {
                process.stop();
                break Ok(None);
            }
            if timeout.is_some_and(|timeout| started.elapsed() >= timeout) {
                process.stop();
                break Err(io::Error::new(io::ErrorKind::TimedOut, timeout_message));
            }
            match process.try_finish() {
                Ok(Some(status)) => break Ok(status.code()),
                #[cfg(windows)]
                Ok(None) => wait_for_process_step(&process.child, timeout, started),
                #[cfg(not(windows))]
                Ok(None) => thread::sleep(PROCESS_POLL_INTERVAL),
                Err(error) => {
                    process.stop();
                    break Err(error);
                }
            }
        };
        // Dropping the process closes its job/group so descendants holding
        // the output pipe cannot block the reader indefinitely.
        drop(process);
        let output = output
            .join()
            .map_err(|_| io::Error::other("Compiler output reader failed"))??;
        Ok((status?, output))
    })
}

#[cfg(windows)]
fn wait_for_process_step(child: &Child, timeout: Option<Duration>, started: Instant) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::{
        Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
        System::Threading::WaitForSingleObject,
    };

    // Wake on exit without delaying cancellation checks or the step timeout.
    let wait = timeout.map_or(PROCESS_POLL_INTERVAL, |limit| {
        PROCESS_POLL_INTERVAL.min(limit.saturating_sub(started.elapsed()))
    });
    // At most 25 ms. Round a positive sub-millisecond remainder up.
    let millis = wait.as_nanos().div_ceil(1_000_000) as u32;
    // `child` owns a live process handle for the lifetime of this borrow.
    let result = unsafe { WaitForSingleObject(child.as_raw_handle(), millis) };
    if result != WAIT_OBJECT_0 && result != WAIT_TIMEOUT {
        thread::sleep(wait);
    }
}

/// Shared supervised child process: one spawn/attach path for provider and
/// TeX processes. Dropping it stops the whole process tree and reaps the
/// child, so a dropped per-turn process cannot outlive its turn.
pub(crate) struct ManagedProcess {
    pub(crate) child: Child,
    tree: Option<ProcessTree>,
}

impl ManagedProcess {
    pub(crate) fn spawn(mut command: Command) -> io::Result<Self> {
        configure_process(&mut command);
        let mut child = command.spawn()?;
        match ProcessTree::attach(&child) {
            Ok(tree) => Ok(Self {
                child,
                tree: Some(tree),
            }),
            Err(_) if child.try_wait().is_ok_and(|status| status.is_some()) => {
                // A short-lived probe can exit before Windows assigns it to the job.
                Ok(Self { child, tree: None })
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                Err(error)
            }
        }
    }

    pub(crate) fn wait_bounded(
        &mut self,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> io::Result<ExitStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            if cancel.load(Ordering::Acquire) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "Process operation cancelled",
                ));
            }
            if let Some(status) = self.try_finish()? {
                return Ok(status);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Process command timed out",
                ));
            }
            thread::sleep(Duration::from_millis(25).min(remaining));
        }
    }

    pub(crate) fn try_finish(&mut self) -> io::Result<Option<ExitStatus>> {
        try_finish_process(&mut self.child, &mut self.tree)
    }

    pub(crate) fn stop(&mut self) {
        if let Some(tree) = self.tree.take() {
            tree.stop(&mut self.child);
        }
        let _ = self.child.wait();
    }
}

impl Drop for ManagedProcess {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(windows)]
pub(crate) fn try_finish_process(
    child: &mut Child,
    tree: &mut Option<ProcessTree>,
) -> io::Result<Option<ExitStatus>> {
    let status = child.try_wait()?;
    if status.is_some() {
        // Closing the job ends any descendants that kept the output pipe open.
        *tree = None;
    }
    Ok(status)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn try_finish_process(
    child: &mut Child,
    tree: &mut Option<ProcessTree>,
) -> io::Result<Option<ExitStatus>> {
    use rustix::{
        io::Errno,
        process::{Pid, WaitId, WaitIdOptions, waitid},
    };

    let pid = Pid::from_raw(child.id() as i32)
        .ok_or_else(|| io::Error::other("Invalid child process ID"))?;
    let options = WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT | WaitIdOptions::EXITED;
    match waitid(WaitId::Pid(pid), options) {
        Ok(Some(_)) => {
            // Stop descendants before reaping the leader so its group ID cannot be reused.
            if let Some(tree) = tree.take() {
                tree.stop(child);
            }
            child.wait().map(Some)
        }
        Ok(None) | Err(Errno::INTR) => Ok(None),
        Err(error @ Errno::CHILD) => {
            *tree = None;
            Err(error.into())
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(windows)]
pub(crate) fn configure_process(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    command.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(unix)]
pub(crate) fn configure_process(command: &mut Command) {
    use std::os::unix::process::CommandExt;

    command.process_group(0);
}

#[cfg(windows)]
pub(crate) struct ProcessTree(std::os::windows::io::OwnedHandle);

#[cfg(windows)]
impl ProcessTree {
    pub(crate) fn attach(child: &Child) -> io::Result<Self> {
        use std::{
            mem::size_of_val,
            os::windows::io::{AsRawHandle, FromRawHandle},
            ptr::null,
        };
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };

        // The job is unnamed and owns only the compiler and its descendants.
        let raw = unsafe { CreateJobObjectW(null(), null()) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        // CreateJobObjectW returns a live handle whose ownership transfers to OwnedHandle.
        let job = unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(raw) };
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // The limits structure and the child process handle remain valid for both calls.
        if unsafe {
            SetInformationJobObject(
                raw,
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of_val(&limits) as u32,
            ) == 0
                || AssignProcessToJobObject(raw, child.as_raw_handle()) == 0
        } {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(job))
    }

    pub(crate) fn stop(&self, child: &mut Child) {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;

        // The owned job handle stays valid until ProcessTree is dropped.
        if unsafe { TerminateJobObject(self.0.as_raw_handle(), 1) } == 0 {
            let _ = child.kill();
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) struct ProcessTree;

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl ProcessTree {
    pub(crate) fn attach(_: &Child) -> io::Result<Self> {
        Ok(Self)
    }

    pub(crate) fn stop(&self, child: &mut Child) {
        use rustix::process::{Pid, Signal, kill_process_group};

        if let Some(group) = Pid::from_raw(child.id() as i32) {
            let _ = kill_process_group(group, Signal::KILL);
        }
        let _ = child.kill();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_before_spawn_does_not_launch_a_process() {
        let output = run_process(
            Command::new("missing-test-compiler"),
            &AtomicBool::new(true),
        )
        .unwrap();
        assert_eq!(output.code, None);
        assert_eq!(output.log, "Compilation cancelled.");
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_query_finishes_when_a_descendant_inherits_the_output_pipe() {
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 8 & printf 'done\\n'"]);
        let start = Instant::now();
        let result = query_process(command, &AtomicBool::new(false), Duration::from_secs(4), 32);
        assert_eq!(result.unwrap(), b"done\n");
        assert!(start.elapsed() < Duration::from_secs(4));
    }

    // Launch the test executable directly so a slow shell startup or
    // shutdown cannot consume the timeout being tested.
    fn sleeping_command() -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--ignored", "sleeping_compiler_fixture"])
            .env("REFRACT_TEST_SLEEPING_COMPILER", "1");
        command
    }

    #[test]
    #[ignore = "child process for the timeout and cancellation tests"]
    fn sleeping_compiler_fixture() {
        if std::env::var_os("REFRACT_TEST_SLEEPING_COMPILER").is_some() {
            thread::sleep(Duration::from_secs(30));
        }
    }

    #[test]
    fn a_never_exiting_step_times_out_and_is_killed() {
        let start = Instant::now();
        let error = run_process_with_timeout(
            sleeping_command(),
            &AtomicBool::new(false),
            Duration::from_millis(200),
        )
        .err()
        .unwrap();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(error.to_string(), "TeX step timed out");
        assert!(
            !error.to_string().contains("pdflatex is required"),
            "a timeout must not be flattened to the missing-install hint"
        );
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "the hung process tree should be killed at the timeout, not run to completion"
        );
    }

    #[test]
    fn a_missing_tool_is_named_in_the_install_hint() {
        // A real toolchain may be installed where the tests run, so an
        // absolute path inside a directory that does not exist forces NotFound
        // while keeping the program's file stem as the tool name.
        let missing_dir =
            std::env::temp_dir().join(format!("refract-missing-tex-tools-{}", std::process::id()));
        for tool in ["pdflatex", "xelatex", "lualatex", "bibtex", "biber"] {
            let error = run_process_with_timeout(
                Command::new(missing_dir.join(tool)),
                &AtomicBool::new(false),
                Duration::from_secs(10),
            )
            .err()
            .unwrap();
            assert_eq!(error.kind(), io::ErrorKind::NotFound, "{tool}");
            assert_eq!(
                error.to_string(),
                format!("A local LaTeX installation with {tool} is required."),
                "{tool}"
            );
        }
    }

    #[test]
    fn running_step_stops_promptly_when_cancelled() {
        let cancel = AtomicBool::new(false);
        let start = Instant::now();
        let output = thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(50));
                cancel.store(true, Ordering::Relaxed);
            });
            run_process_with_timeout(sleeping_command(), &cancel, Duration::from_secs(20))
        })
        .unwrap();
        assert_eq!(output.code, None);
        assert!(output.log.contains("Compilation cancelled."));
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "a cancelled step should stop promptly instead of waiting for timeout or completion"
        );
    }

    #[test]
    fn a_step_within_its_timeout_still_completes() {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.arg("--help");
        let output =
            run_process_with_timeout(command, &AtomicBool::new(false), Duration::from_secs(10))
                .unwrap();
        assert_eq!(output.code, Some(0));
        assert!(!output.log.is_empty());
    }

    #[test]
    fn error_excerpts_stay_within_about_500_bytes() {
        let long = "x".repeat(5000);
        assert!(error_excerpt(&long).len() <= 500);
        assert_eq!(error_excerpt(&long).len(), 500);
        // A multi-byte character straddling the cut is left out whole.
        let text = format!("{}é{}", "a".repeat(499), "b".repeat(100));
        let excerpt = error_excerpt(&text);
        assert_eq!(excerpt.len(), 499);
        assert_eq!(error_excerpt("  brief  "), "brief");
    }
}
