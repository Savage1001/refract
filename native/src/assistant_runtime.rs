use crate::{
    assistant_protocol::{
        CodexEvent, CodexEventKind, CodexItemKind, CodexMessage, CodexMessages, CodexRequest,
        CodexResult, CodexServerRequest, CodexThreadOptions,
    },
    process_output::CapturedOutput,
    provider_error::{diagnostics_text, redact_secrets},
    tex::process::ManagedProcess,
};

pub use crate::provider_error::{ProviderError, ProviderErrorKind};

#[cfg(feature = "desktop")]
pub mod antigravity;
pub mod codex_catalog;
pub mod opencode;
pub mod warm;
pub use warm::{WarmAssistantPool, WarmKey, WarmSession};
#[cfg(feature = "desktop")]
mod provider;
#[cfg(feature = "desktop")]
pub use provider::*;
use std::{
    collections::VecDeque,
    io::{self, BufReader, Write},
    path::PathBuf,
    process::{ChildStdin, ChildStdout, Command, ExitStatus, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError},
    },
    thread,
    time::{Duration, Instant},
};

const RPC_TIMEOUT: Duration = Duration::from_secs(30);
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
/// Total bound on one provider turn, and the longest silence (no provider
/// messages or events) tolerated within it. Both are generous backstops
/// against a hung CLI; user cancellation is checked first and unchanged.
const TURN_TOTAL_TIMEOUT: Duration = Duration::from_secs(3600);
const TURN_IDLE_TIMEOUT: Duration = Duration::from_secs(600);

/// Wall-clock deadline for a provider turn: expires after `total`, or after
/// `idle` without observed activity, whichever comes first.
pub(super) struct TurnDeadline {
    started: Instant,
    last_activity: Instant,
    total: Duration,
    idle: Duration,
}

impl TurnDeadline {
    pub(super) fn new(total: Duration, idle: Duration) -> Self {
        let now = Instant::now();
        Self {
            started: now,
            last_activity: now,
            total,
            idle,
        }
    }

    pub(super) fn observe(&mut self) {
        self.last_activity = Instant::now();
    }

    pub(super) fn expired(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.started) >= self.total
            || now.saturating_duration_since(self.last_activity) >= self.idle
    }
}

impl Default for TurnDeadline {
    fn default() -> Self {
        Self::new(TURN_TOTAL_TIMEOUT, TURN_IDLE_TIMEOUT)
    }
}
const CANCEL_POLL: Duration = Duration::from_millis(25);
const SEND_POLL: Duration = Duration::from_millis(2);
const OUTGOING_LIMIT: usize = 8 * 1024 * 1024;

pub(super) const REPLY_LIMIT: usize = 64 * 1024 * 1024;

pub(super) fn send_bounded<T>(
    sender: &SyncSender<T>,
    mut value: T,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    disconnected: impl FnOnce() -> ProviderError,
    timed_out: impl FnOnce() -> ProviderError,
) -> Result<(), ProviderError> {
    let deadline = Instant::now() + timeout;
    loop {
        match sender.try_send(value) {
            Ok(()) => return Ok(()),
            Err(TrySendError::Disconnected(_)) => return Err(disconnected()),
            Err(TrySendError::Full(returned)) => {
                if cancel.is_some_and(cancelled) {
                    return Err(ProviderError::cancelled());
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(timed_out());
                }
                thread::sleep(SEND_POLL.min(remaining));
                value = returned;
            }
        }
    }
}

pub struct CodexTurnRequest<'a> {
    pub account_connection: bool,
    pub session_id: Option<&'a str>,
    pub prompt: &'a str,
    pub images: &'a [PathBuf],
    pub options: CodexThreadOptions<'a>,
    /// Prepared steers submitted while this turn runs. Drained
    /// non-blockingly during the turn; anything not delivered in-turn is
    /// returned in [`CodexTurnReply::undelivered_steers`].
    pub steer_rx: Option<&'a Receiver<SteerInput>>,
}

/// A user message submitted while a turn is actively running, already
/// persisted by the caller and prepared for the provider (attachment
/// previews folded into `prompt`, image attachments as paths).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SteerInput {
    pub id: u64,
    pub prompt: String,
    pub images: Vec<PathBuf>,
}

pub enum CodexUpdate<'a> {
    Session(&'a str),
    Progress(&'static str),
    /// The provider accepted a queued steer (`turn/steer` reply succeeded).
    SteerAcknowledged(u64),
    /// Internal tick emitted each poll of a steer-aware turn so the
    /// worker can persist and forward newly submitted steers. Providers
    /// without live delivery may ignore it; their queued steers are
    /// collected after the turn instead.
    SteerDrain,
    #[cfg(feature = "desktop")]
    Permission(antigravity::PermissionRequest),
}

#[derive(Debug)]
pub struct CodexTurnReply {
    pub session_id: String,
    pub text: String,
    /// Steers that were not delivered into this turn (unsupported or
    /// stale `turn/steer`, or racing turn completion). The caller runs
    /// them as a follow-up instead of dropping them.
    pub undelivered_steers: Vec<SteerInput>,
}

/// Run one turn with a configured Codex app-server command. Call on a worker
/// thread. The command must use the project as its working directory.
pub fn run_codex(
    command: Command,
    request: CodexTurnRequest<'_>,
    cancel: &AtomicBool,
    mut update: impl FnMut(CodexUpdate<'_>),
) -> Result<CodexTurnReply, ProviderError> {
    let mut session_id = request.session_id.map(str::to_owned);
    if cancelled(cancel) {
        return Err(ProviderError::cancelled().with_session(session_id));
    }
    let tool_token = request
        .options
        .tools
        .as_ref()
        .map(|tools| tools.token.to_owned());
    let handle = CodexServerHandle::spawn(command)?;
    let cwd = handle.cwd.clone();
    let mut undelivered_steers = Vec::new();
    let result = run_connection(
        handle.connection(),
        &cwd,
        request,
        cancel,
        &mut session_id,
        &mut update,
        true,
        &mut undelivered_steers,
    );
    let (status, stderr) = handle.shutdown();
    match result {
        Ok(text) => Ok(CodexTurnReply {
            session_id: session_id.expect("completed Codex turns have a session"),
            text,
            undelivered_steers,
        }),
        Err(error) => {
            let secrets = [tool_token.as_deref().unwrap_or("")];
            let error = redact_provider_error(error, &secrets);
            Err(
                attach_diagnostics(error, status.as_ref(), &stderr, &secrets)
                    .with_session(session_id)
                    .with_undelivered_steers(undelivered_steers),
            )
        }
    }
}

fn with_connection<T>(
    command: Command,
    cancel: &AtomicBool,
    run: impl FnOnce(&Connection, &str) -> Result<T, ProviderError>,
) -> Result<T, ProviderError> {
    if cancelled(cancel) {
        return Err(ProviderError::cancelled());
    }
    let handle = CodexServerHandle::spawn(command)?;
    let cwd = handle.cwd.clone();
    let result = run(handle.connection(), &cwd);
    let (status, stderr) = handle.shutdown();
    match result {
        Ok(value) => Ok(value),
        Err(error) => {
            let error = redact_provider_error(error, &[]);
            Err(attach_diagnostics(error, status.as_ref(), &stderr, &[]))
        }
    }
}

fn redact_provider_error(error: ProviderError, secrets: &[&str]) -> ProviderError {
    let message = redact_secrets(error.message(), secrets);
    let diagnostics = error
        .diagnostics()
        .map(|diagnostics| redact_secrets(diagnostics, secrets));
    let mut redacted = ProviderError::new(error.kind(), message)
        .with_session(error.session_id().map(str::to_owned))
        .with_diagnostics(diagnostics)
        .with_exit_code(error.exit_code())
        .with_undelivered_steers(error.undelivered_steers().to_vec());
    if let Some(io_kind) = error.io_kind() {
        redacted = redacted.with_io_kind(io_kind);
    }
    redacted
}

fn attach_diagnostics(
    mut error: ProviderError,
    status: Option<&ExitStatus>,
    stderr: &[u8],
    secrets: &[&str],
) -> ProviderError {
    if error.diagnostics().is_none() {
        let diagnostics = diagnostics_text(status, stderr, secrets);
        if !diagnostics.is_empty() {
            error = error
                .with_exit_code(status.and_then(|status| status.code()))
                .with_diagnostics(Some(diagnostics));
        }
    }
    error
}

/// A spawned Codex app-server process plus the threads serving its pipes.
///
/// Unlike the previous scoped one-turn connection, the reader/writer
/// threads are detached and the channels stay open, so the process can be
/// kept warm between turns: request ids come from a per-connection counter
/// and `initialize` runs only on the first turn. Dropping the handle stops
/// the whole process tree.
pub struct CodexServerHandle {
    connection: Option<Connection>,
    process: Option<ManagedProcess>,
    io_threads: Vec<thread::JoinHandle<()>>,
    stderr_thread: Option<thread::JoinHandle<io::Result<Vec<u8>>>>,
    cwd: String,
    initialized: bool,
}

impl CodexServerHandle {
    pub fn spawn(mut command: Command) -> Result<Self, ProviderError> {
        let cwd = command
            .get_current_dir()
            .filter(|path| path.is_absolute())
            .and_then(protocol_path)
            .ok_or_else(|| {
                ProviderError::other("Codex requires an absolute UTF-8 project directory")
            })?
            .to_owned();
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // Stderr is captured as a bounded, redacted tail for diagnostics;
            // it is never persisted into chat history.
            .stderr(Stdio::piped());
        let mut process = ManagedProcess::spawn(command).map_err(|error| {
            ProviderError::new(ProviderErrorKind::Spawn, "Could not start Codex app server")
                .with_io_kind(error.kind())
        })?;
        let mut handle = Self {
            connection: None,
            process: None,
            io_threads: Vec::new(),
            stderr_thread: None,
            cwd,
            initialized: false,
        };
        let spawn_threads = (|| -> Result<(), ProviderError> {
            let stdin = process
                .child
                .stdin
                .take()
                .ok_or_else(|| ProviderError::other("Codex input pipe is unavailable"))?;
            let stdout = process
                .child
                .stdout
                .take()
                .ok_or_else(|| ProviderError::other("Codex output pipe is unavailable"))?;
            let stderr_pipe = process
                .child
                .stderr
                .take()
                .ok_or_else(|| ProviderError::other("Codex error pipe is unavailable"))?;
            let (events, incoming) = mpsc::sync_channel(2);
            // Headroom so interleaved turn/steer, denial, and interrupt
            // writes cannot spuriously fail or stall.
            let (outgoing, requests) = mpsc::sync_channel(32);
            let reader_events = events.clone();
            handle.io_threads.push(
                thread::Builder::new()
                    .name("refract-codex-output".into())
                    .spawn(move || read_pipe(stdout, reader_events))
                    .map_err(|_| ProviderError::other("Could not start the Codex output reader"))?,
            );
            handle.io_threads.push(
                thread::Builder::new()
                    .name("refract-codex-input".into())
                    .spawn(move || write_pipe(stdin, requests, events))
                    .map_err(|_| ProviderError::other("Could not start the Codex input writer"))?,
            );
            handle.stderr_thread = Some(
                thread::Builder::new()
                    .name("refract-codex-stderr".into())
                    .spawn(move || {
                        CapturedOutput::read(stderr_pipe, crate::provider_error::DIAGNOSTICS_LIMIT)
                            .map(|output| output.bytes)
                    })
                    .map_err(|_| ProviderError::other("Could not start the Codex error reader"))?,
            );
            handle.connection = Some(Connection {
                incoming,
                outgoing,
                next_id: AtomicU64::new(1),
            });
            Ok(())
        })();
        match spawn_threads {
            Ok(()) => {
                handle.process = Some(process);
                Ok(handle)
            }
            Err(error) => {
                process.stop();
                Err(error)
            }
        }
    }

    fn connection(&self) -> &Connection {
        self.connection
            .as_ref()
            .expect("a spawned handle always has a connection")
    }

    fn is_alive(&mut self) -> bool {
        match self.process.as_mut() {
            Some(process) => process.try_finish().is_ok_and(|status| status.is_none()),
            None => false,
        }
    }

    fn process_group(&self) -> Option<i32> {
        self.process
            .as_ref()
            .map(|process| process.child.id() as i32)
    }

    /// Stop the process tree, close the pipes, and collect the exit status
    /// and stderr tail for diagnostics.
    fn shutdown(mut self) -> (Option<ExitStatus>, Vec<u8>) {
        let status = match self.process.take() {
            Some(mut process) => {
                process.stop();
                process.child.wait().ok()
            }
            None => None,
        };
        drop(self.connection.take());
        for worker in self.io_threads.drain(..) {
            let _ = worker.join();
        }
        let stderr = self
            .stderr_thread
            .take()
            .and_then(|worker| worker.join().ok())
            .and_then(Result::ok)
            .unwrap_or_default();
        (status, stderr)
    }
}

impl Drop for CodexServerHandle {
    fn drop(&mut self) {
        // Stop the tree synchronously; the pipe threads then exit on their
        // own once the dropped connection closes their channels, so they
        // are detached instead of joined on paths like pool invalidation.
        if let Some(mut process) = self.process.take() {
            process.stop();
        }
        drop(self.connection.take());
        drop(std::mem::take(&mut self.io_threads));
        drop(self.stderr_thread.take());
    }
}

/// A warm Codex app-server process kept between turns by
/// [`warm::WarmAssistantPool`]. `handle` is `None` once the process has
/// been torn down after a failed turn or a failed unsubscribe; the pool
/// then discards the session via [`WarmSession::is_alive`].
pub struct CodexWarmSession {
    handle: Option<CodexServerHandle>,
}

impl CodexWarmSession {
    pub fn spawn(command: Command) -> Result<Self, ProviderError> {
        Ok(Self {
            handle: Some(CodexServerHandle::spawn(command)?),
        })
    }

    pub fn run_turn(
        &mut self,
        request: CodexTurnRequest<'_>,
        cancel: &AtomicBool,
        mut update: impl FnMut(CodexUpdate<'_>),
    ) -> Result<CodexTurnReply, ProviderError> {
        let mut session_id = request.session_id.map(str::to_owned);
        let Some(handle) = self.handle.as_mut() else {
            return Err(ProviderError::other(
                "Codex warm session is no longer usable",
            ));
        };
        let tool_token = request
            .options
            .tools
            .as_ref()
            .map(|tools| tools.token.to_owned());
        let cwd = handle.cwd.clone();
        let initialize = !handle.initialized;
        let mut undelivered_steers = Vec::new();
        let result = run_connection(
            handle.connection(),
            &cwd,
            request,
            cancel,
            &mut session_id,
            &mut update,
            initialize,
            &mut undelivered_steers,
        );
        match result {
            Ok(text) => {
                let thread_id = session_id.expect("completed Codex turns have a session");
                if let Some(handle) = self.handle.as_mut() {
                    handle.initialized = true;
                    // The pinned server ignores thread/resume configuration
                    // overrides (per-turn MCP token, model, instructions)
                    // while this connection is still subscribed to the
                    // thread. Unsubscribing after every turn lets the next
                    // resume apply the fresh configuration; if that fails,
                    // tear the process down (the reply above still stands)
                    // so the next turn starts cold with correct config.
                    if unsubscribe_thread(handle.connection(), &thread_id, cancel).is_err() {
                        self.shutdown_handle();
                    }
                }
                Ok(CodexTurnReply {
                    session_id: thread_id,
                    text,
                    undelivered_steers,
                })
            }
            Err(error) => {
                let secrets = [tool_token.as_deref().unwrap_or("")];
                let error = redact_provider_error(error, &secrets);
                let error = self.discard_with_diagnostics(error, &secrets);
                Err(error
                    .with_session(session_id)
                    .with_undelivered_steers(undelivered_steers))
            }
        }
    }

    fn shutdown_handle(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = handle.shutdown();
        }
    }

    /// Tear the process down and fold its exit status and redacted stderr
    /// tail into the error, exactly as the cold path reports them.
    fn discard_with_diagnostics(
        &mut self,
        error: ProviderError,
        secrets: &[&str],
    ) -> ProviderError {
        match self.handle.take() {
            Some(handle) => {
                let (status, stderr) = handle.shutdown();
                attach_diagnostics(error, status.as_ref(), &stderr, secrets)
            }
            None => error,
        }
    }
}

fn unsubscribe_thread(
    connection: &Connection,
    thread_id: &str,
    cancel: &AtomicBool,
) -> Result<(), ProviderError> {
    let id = connection.next_id();
    connection.request_with_cancel(CodexRequest::unsubscribe(id, thread_id), cancel)?;
    // Unsubscribing only starts the close: a resume raced against it is
    // rejected ("thread is closing; retry ... after the thread is
    // closed"). Wait for both the reply and the thread/closed
    // notification (either order) before the session is reusable.
    let deadline = Instant::now() + RPC_TIMEOUT;
    let (mut replied, mut closed) = (false, false);
    while !(replied && closed) {
        if cancelled(cancel) {
            return Err(ProviderError::cancelled());
        }
        if Instant::now() >= deadline {
            return Err(ProviderError::timeout("Codex thread/unsubscribe timed out"));
        }
        match connection.poll_with_cancel(Some(deadline), Some(cancel))?.1 {
            Some(CodexMessage::Reply {
                id: reply_id,
                result,
            }) if reply_id == id => {
                result.map_err(|error| {
                    ProviderError::protocol(redact_secrets(&error.message, &[]))
                })?;
                replied = true;
            }
            Some(CodexMessage::Notification(event))
                if event.thread_id.as_deref() == Some(thread_id)
                    && matches!(event.kind, CodexEventKind::ThreadClosed) =>
            {
                closed = true;
            }
            _ => {}
        }
    }
    Ok(())
}

impl WarmSession for CodexWarmSession {
    fn is_alive(&mut self) -> bool {
        self.handle.as_mut().is_some_and(|handle| handle.is_alive())
    }

    fn process_group(&self) -> Option<i32> {
        self.handle
            .as_ref()
            .and_then(|handle| handle.process_group())
    }
}

enum Incoming {
    Message(CodexMessage),
    Closed,
    Invalid(String),
}

enum Outgoing {
    Request(CodexRequest),
    Denial(CodexServerRequest),
}

fn read_pipe(stdout: ChildStdout, events: SyncSender<Incoming>) {
    let mut messages = CodexMessages::new(BufReader::new(stdout));
    loop {
        let event = match messages.read_next() {
            Ok(Some(message)) => Incoming::Message(message),
            Ok(None) => {
                let _ = events.send(Incoming::Closed);
                return;
            }
            Err(error) => {
                let _ = events.send(Incoming::Invalid(error.to_string()));
                return;
            }
        };
        if events.send(event).is_err() {
            return;
        }
    }
}

fn write_pipe(mut stdin: ChildStdin, requests: Receiver<Outgoing>, events: SyncSender<Incoming>) {
    for request in requests {
        let mut output = LimitedWriter {
            output: &mut stdin,
            remaining: OUTGOING_LIMIT,
        };
        let result = match request {
            Outgoing::Request(request) => request.write_to(&mut output),
            Outgoing::Denial(request) => request.deny(&mut output),
        };
        if result.is_err() {
            let _ = events.send(Incoming::Invalid(
                "Could not write the request to Codex".into(),
            ));
            return;
        }
    }
}

struct LimitedWriter<'a, W> {
    output: &'a mut W,
    remaining: usize,
}

impl<W: Write> Write for LimitedWriter<'_, W> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        if buffer.len() > self.remaining {
            return Err(io::Error::other("Codex request is too large"));
        }
        let written = self.output.write(buffer)?;
        self.remaining -= written;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}

struct Connection {
    incoming: Receiver<Incoming>,
    outgoing: SyncSender<Outgoing>,
    next_id: AtomicU64,
}

impl Connection {
    fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    fn send_with_timeout(
        &self,
        message: Outgoing,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<(), ProviderError> {
        send_bounded(
            &self.outgoing,
            message,
            timeout,
            cancel,
            || ProviderError::other("Codex app-server input is unavailable"),
            || ProviderError::timeout("Codex app-server input timed out"),
        )
    }

    fn send(&self, message: Outgoing) -> Result<(), ProviderError> {
        self.send_with_timeout(message, RPC_TIMEOUT, None)
    }

    fn request(&self, request: CodexRequest) -> Result<(), ProviderError> {
        self.send(Outgoing::Request(request))
    }

    fn request_with_cancel(
        &self,
        request: CodexRequest,
        cancel: &AtomicBool,
    ) -> Result<(), ProviderError> {
        self.send_with_timeout(Outgoing::Request(request), RPC_TIMEOUT, Some(cancel))
    }

    /// Poll once. The bool reports any provider activity, including a server
    /// request that was denied here and therefore surfaces as no message, so
    /// turn idle deadlines are not tripped by ongoing protocol exchanges.
    fn poll(
        &self,
        deadline: Option<Instant>,
    ) -> Result<(bool, Option<CodexMessage>), ProviderError> {
        self.poll_with_cancel(deadline, None)
    }

    fn poll_with_cancel(
        &self,
        deadline: Option<Instant>,
        cancel: Option<&AtomicBool>,
    ) -> Result<(bool, Option<CodexMessage>), ProviderError> {
        let wait = deadline.map_or(CANCEL_POLL, |deadline| {
            CANCEL_POLL.min(deadline.saturating_duration_since(Instant::now()))
        });
        match self.incoming.recv_timeout(wait) {
            Ok(Incoming::Message(CodexMessage::ServerRequest(request))) => {
                let send_timeout = deadline.map_or(RPC_TIMEOUT, |deadline| {
                    RPC_TIMEOUT.min(deadline.saturating_duration_since(Instant::now()))
                });
                self.send_with_timeout(Outgoing::Denial(request), send_timeout, cancel)?;
                Ok((true, None))
            }
            Ok(Incoming::Message(message)) => Ok((true, Some(message))),
            Ok(Incoming::Invalid(error)) => Err(ProviderError::protocol(error)),
            Err(RecvTimeoutError::Timeout) => Ok((false, None)),
            Ok(Incoming::Closed) | Err(RecvTimeoutError::Disconnected) => {
                Err(ProviderError::protocol("Codex app server stopped"))
            }
        }
    }

    fn reply(
        &self,
        request_id: u64,
        method: &str,
        cancel: &AtomicBool,
    ) -> Result<CodexResult, ProviderError> {
        let deadline = Instant::now() + RPC_TIMEOUT;
        while Instant::now() < deadline {
            if cancelled(cancel) {
                return Err(ProviderError::cancelled());
            }
            if let Some(CodexMessage::Reply { id, result }) =
                self.poll_with_cancel(Some(deadline), Some(cancel))?.1
                && id == request_id
            {
                return result
                    .map_err(|error| ProviderError::protocol(redact_secrets(&error.message, &[])));
            }
        }
        Err(ProviderError::timeout(format!("Codex {method} timed out")))
    }
}

#[allow(clippy::too_many_arguments)]
fn run_connection(
    connection: &Connection,
    cwd: &str,
    request: CodexTurnRequest<'_>,
    cancel: &AtomicBool,
    session_id: &mut Option<String>,
    update: &mut impl FnMut(CodexUpdate<'_>),
    initialize: bool,
    undelivered_steers: &mut Vec<SteerInput>,
) -> Result<String, ProviderError> {
    run_connection_with_deadline(
        connection,
        cwd,
        request,
        cancel,
        session_id,
        update,
        TurnDeadline::default(),
        initialize,
        undelivered_steers,
        RPC_TIMEOUT,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_connection_with_deadline(
    connection: &Connection,
    cwd: &str,
    request: CodexTurnRequest<'_>,
    cancel: &AtomicBool,
    session_id: &mut Option<String>,
    update: &mut impl FnMut(CodexUpdate<'_>),
    deadline: TurnDeadline,
    initialize: bool,
    undelivered_steers: &mut Vec<SteerInput>,
    steer_timeout: Duration,
) -> Result<String, ProviderError> {
    let images = request
        .images
        .iter()
        .map(|path| {
            protocol_path(path)
                .map(str::to_owned)
                .ok_or_else(|| ProviderError::other("Codex requires UTF-8 attachment paths"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    if initialize {
        let initialize_id = connection.next_id();
        connection.request_with_cancel(
            CodexRequest::initialize(initialize_id, request.account_connection),
            cancel,
        )?;
        connection.reply(initialize_id, "initialize", cancel)?;
        connection.request_with_cancel(CodexRequest::initialized(), cancel)?;
    }
    let thread_request_id = connection.next_id();
    connection.request_with_cancel(
        CodexRequest::thread(
            thread_request_id,
            cwd,
            request.session_id,
            &request.options,
            request.account_connection,
        ),
        cancel,
    )?;
    let thread = connection
        .reply(thread_request_id, "thread", cancel)?
        .thread
        .map(|thread| thread.id)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| ProviderError::protocol("Codex returned no thread ID"))?;
    *session_id = Some(thread.clone());
    update(CodexUpdate::Session(&thread));
    if cancelled(cancel) {
        return Err(ProviderError::cancelled());
    }

    let turn_request_id = connection.next_id();
    connection.request_with_cancel(
        CodexRequest::start_turn(
            turn_request_id,
            cwd,
            &thread,
            request.prompt,
            &images,
            request.options.reasoning_effort,
        ),
        cancel,
    )?;
    let mut turn = TurnState::default();
    run_turn_with_deadline(
        connection,
        &thread,
        &mut turn,
        cancel,
        update,
        deadline,
        turn_request_id,
        request.steer_rx,
        undelivered_steers,
        steer_timeout,
    )
}

#[derive(Default)]
struct TurnState {
    id: Option<String>,
    text: String,
    outcome: Option<Result<(), ProviderError>>,
}

impl TurnState {
    fn observe(&mut self, event: CodexEvent, update: &mut impl FnMut(CodexUpdate<'_>)) {
        if self.outcome.is_some() {
            return;
        }
        if let Some(progress) = event.progress() {
            update(CodexUpdate::Progress(progress));
        }
        match event.kind {
            CodexEventKind::TurnStarted(Some(turn)) => self.id = Some(turn.id),
            CodexEventKind::ItemCompleted(Some(item))
                if matches!(item.kind, CodexItemKind::AgentMessage) =>
            {
                if let Some(text) = item.text {
                    if text.len() > REPLY_LIMIT {
                        self.outcome = Some(Err(ProviderError::protocol(
                            "Codex response exceeds the chat history limit",
                        )));
                    } else {
                        self.text = text;
                    }
                }
            }
            CodexEventKind::TurnCompleted(turn) => {
                if let Some(turn) = turn {
                    if self.id.as_ref().is_some_and(|id| id != &turn.id) {
                        return;
                    }
                    self.outcome =
                        Some(turn.outcome().map_err(|message| {
                            ProviderError::protocol(redact_secrets(message, &[]))
                        }));
                } else {
                    self.outcome = Some(Err(ProviderError::protocol("Codex turn failed")));
                }
            }
            _ => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_turn_with_deadline(
    connection: &Connection,
    thread_id: &str,
    turn: &mut TurnState,
    cancel: &AtomicBool,
    update: &mut impl FnMut(CodexUpdate<'_>),
    mut deadline: TurnDeadline,
    turn_request_id: u64,
    steer_rx: Option<&Receiver<SteerInput>>,
    undelivered_steers: &mut Vec<SteerInput>,
    steer_timeout: Duration,
) -> Result<String, ProviderError> {
    let startup_deadline = Instant::now() + RPC_TIMEOUT;
    let mut stop_deadline = None;
    let mut started = false;
    let mut interrupt_id: Option<u64> = None;
    let mut pending_steers: VecDeque<SteerInput> = VecDeque::new();
    let mut in_flight_steer: Option<(u64, SteerInput, Instant)> = None;
    // Once a `turn/steer` is rejected (stale turn or an older CLI without
    // the method), stop dispatching: queued steers are returned to the
    // caller, which chains them as a follow-up turn instead of dropping.
    let mut steer_dispatch_failed = false;
    macro_rules! collect_undelivered {
        () => {
            // Steers never drained from the channel (dispatch failed,
            // gated off, or cancelled first) belong at the tail.
            if let Some(rx) = steer_rx {
                while let Ok(steer) = rx.try_recv() {
                    pending_steers.push_back(steer);
                }
            }
            if let Some((_, steer, _)) = in_flight_steer.take() {
                undelivered_steers.push(steer);
            }
            undelivered_steers.extend(pending_steers.drain(..));
        };
    }
    loop {
        let stopping = stop_deadline.is_some() || cancelled(cancel);
        if stopping {
            let deadline = stop_deadline.get_or_insert_with(|| Instant::now() + STOP_TIMEOUT);
            if turn.outcome.is_some() || Instant::now() >= *deadline {
                collect_undelivered!();
                return Err(ProviderError::cancelled());
            }
            if interrupt_id.is_none()
                && let Some(turn_id) = &turn.id
            {
                let id = connection.next_id();
                if connection
                    .send_with_timeout(
                        Outgoing::Request(CodexRequest::interrupt(id, thread_id, turn_id)),
                        STOP_TIMEOUT,
                        None,
                    )
                    .is_err()
                {
                    collect_undelivered!();
                    return Err(ProviderError::cancelled());
                }
                interrupt_id = Some(id);
            }
        } else if started && let Some(result) = &turn.outcome {
            let outcome_result = result.as_ref().map_err(Clone::clone);
            collect_undelivered!();
            outcome_result?;
            return if turn.text.is_empty() {
                Err(ProviderError::protocol("Codex returned no response"))
            } else {
                Ok(std::mem::take(&mut turn.text))
            };
        } else if !started && Instant::now() >= startup_deadline {
            collect_undelivered!();
            return Err(ProviderError::timeout("Codex turn/start timed out"));
        } else if deadline.expired(Instant::now()) {
            collect_undelivered!();
            return Err(ProviderError::timeout("Codex turn timed out"));
        }
        // An unanswered `turn/steer` must not wedge later steers: past
        // its deadline it is treated like a rejection and handed back
        // for a chained follow-up while this turn runs on.
        if !stopping
            && in_flight_steer
                .as_ref()
                .is_some_and(|(_, _, steer_deadline)| Instant::now() >= *steer_deadline)
        {
            if let Some((_, steer, _)) = in_flight_steer.take() {
                undelivered_steers.push(steer);
            }
            undelivered_steers.extend(pending_steers.drain(..));
            steer_dispatch_failed = true;
        }
        // Only drain/forward steers while live in-turn delivery is
        // actually eligible; otherwise they stay in the channel (or
        // the pending queue) for the caller to chain after the
        // intermediate reply is recorded.
        if !stopping && !steer_dispatch_failed && started && turn.outcome.is_none() {
            // Let the worker prepare and forward freshly submitted
            // steers, then dispatch at most one `turn/steer` at a time.
            // Incoming notifications and server requests keep flowing
            // through `poll` below while a steer reply is outstanding.
            if let Some(rx) = steer_rx {
                update(CodexUpdate::SteerDrain);
                while let Ok(steer) = rx.try_recv() {
                    pending_steers.push_back(steer);
                }
            }
            if started
                && turn.outcome.is_none()
                && in_flight_steer.is_none()
                && !steer_dispatch_failed
                && let Some(steer) = pending_steers.front().cloned()
                && let Some(turn_id) = turn.id.as_deref()
            {
                let images = steer
                    .images
                    .iter()
                    .map(|path| protocol_path(path).map(str::to_owned))
                    .collect::<Option<Vec<_>>>();
                match images {
                    Some(images) => {
                        let id = connection.next_id();
                        match connection.request_with_cancel(
                            CodexRequest::steer_turn(
                                id,
                                thread_id,
                                turn_id,
                                &steer.prompt,
                                &images,
                            ),
                            cancel,
                        ) {
                            Ok(()) => {
                                pending_steers.pop_front();
                                in_flight_steer = Some((id, steer, Instant::now() + steer_timeout));
                            }
                            Err(_) => {
                                pending_steers.pop_front();
                                undelivered_steers.push(steer);
                                steer_dispatch_failed = true;
                            }
                        }
                    }
                    // A non-UTF-8 image path cannot be delivered in-turn;
                    // hand the steer back rather than dropping it.
                    None => {
                        pending_steers.pop_front();
                        undelivered_steers.push(steer);
                    }
                }
            }
        }
        let mut poll_deadline = stop_deadline;
        if !started {
            poll_deadline = Some(
                poll_deadline.map_or(startup_deadline, |deadline| deadline.min(startup_deadline)),
            );
        }
        if let Some((_, _, steer_deadline)) = &in_flight_steer {
            poll_deadline = Some(
                poll_deadline.map_or(*steer_deadline, |deadline| deadline.min(*steer_deadline)),
            );
        }
        let (active, message) =
            match connection.poll_with_cancel(poll_deadline, (!stopping).then_some(cancel)) {
                Ok(polled) => polled,
                Err(error) => {
                    collect_undelivered!();
                    return Err(if stopping || cancelled(cancel) {
                        ProviderError::cancelled()
                    } else {
                        error
                    });
                }
            };
        if active {
            deadline.observe();
        }
        match message {
            Some(CodexMessage::Reply { id, result })
                if in_flight_steer
                    .as_ref()
                    .is_some_and(|(steer_id, _, _)| *steer_id == id) =>
            {
                let (_, steer, _) = in_flight_steer.take().expect("matched in flight");
                match result {
                    Ok(_) => {
                        update(CodexUpdate::SteerAcknowledged(steer.id));
                        deadline.observe();
                    }
                    Err(_) => {
                        undelivered_steers.push(steer);
                        undelivered_steers.extend(pending_steers.drain(..));
                        steer_dispatch_failed = true;
                    }
                }
            }
            Some(CodexMessage::Reply { id, result }) if id == turn_request_id => {
                let result = match result {
                    Ok(result) => result,
                    Err(error) => {
                        collect_undelivered!();
                        return Err(if stopping {
                            ProviderError::cancelled()
                        } else {
                            ProviderError::protocol(redact_secrets(&error.message, &[]))
                        });
                    }
                };
                if let Some(started_turn) = result.turn {
                    turn.id = Some(started_turn.id);
                }
                started = true;
            }
            Some(CodexMessage::Reply { id, result: Err(_) }) if Some(id) == interrupt_id => {
                collect_undelivered!();
                return Err(ProviderError::cancelled());
            }
            Some(CodexMessage::Notification(event))
                if event.thread_id.as_deref() == Some(thread_id) =>
            {
                turn.observe(event, update);
            }
            _ => {}
        }
    }
}

fn cancelled(cancel: &AtomicBool) -> bool {
    cancel.load(Ordering::Relaxed)
}

fn protocol_path(path: &std::path::Path) -> Option<&str> {
    #[cfg(windows)]
    let path = dunce::simplified(path);
    path.to_str()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn fixture(wire: &str) -> (Connection, Receiver<Outgoing>) {
        let (events, incoming) = mpsc::sync_channel(16);
        let (outgoing, requests) = mpsc::sync_channel(16);
        let mut messages = CodexMessages::new(wire.as_bytes());
        while let Some(message) = messages.read_next().unwrap() {
            events.send(Incoming::Message(message)).unwrap();
        }
        (
            Connection {
                incoming,
                outgoing,
                next_id: AtomicU64::new(1),
            },
            requests,
        )
    }

    #[cfg(all(unix, feature = "codex-account"))]
    #[test]
    #[ignore = "downloads the pinned runtime and exercises the native sandbox"]
    fn managed_codex_sandbox_denies_account_credentials() {
        use crate::{
            codex_connection::{AccountWorkspace, PRIVATE_ACCOUNT_DIRECTORY},
            managed_codex,
        };
        use std::fs;

        let profile = tempfile::tempdir().unwrap();
        let account = profile.path().join("codex-account");
        let cancel = AtomicBool::new(false);
        let executable = managed_codex::install(&account, &cancel, |_| {}).unwrap();
        assert_eq!(
            managed_codex::executable(&account),
            Some(executable.clone())
        );
        let reused =
            managed_codex::install(&account, &cancel, |_| panic!("already installed")).unwrap();
        assert_eq!(reused, executable);

        let workspace = profile.path().join("project");
        fs::create_dir(&workspace).unwrap();
        let private = account.join(PRIVATE_ACCOUNT_DIRECTORY);
        fs::create_dir(&private).unwrap();
        let protected = private.join("probe");
        fs::write(&protected, b"synthetic credential").unwrap();
        let backend = AccountWorkspace::prepare(profile.path(), "fixture-client").unwrap();
        let command = backend
            .app_server_command(&executable, &workspace, "synthetic-authorization")
            .unwrap();
        with_connection(command, &cancel, |connection, cwd| {
            connection.request(CodexRequest::initialize_with_permission_profiles(1))?;
            connection.reply(1, "initialize", &cancel)?;
            connection.request(CodexRequest::initialized())?;
            connection.request(CodexRequest::thread(2, cwd, None, &Default::default(), true))?;
            let thread = connection.reply(2, "thread/start", &cancel)?;
            assert_eq!(thread.active_permission_profile.unwrap()["id"], "refract_account");
            let thread_id = thread.thread.unwrap().id;
            connection.request(CodexRequest::inject_fixture_history(3, &thread_id))?;
            connection.reply(3, "thread/inject_items", &cancel)?;
            connection.request(CodexRequest::thread(
                4, cwd, Some(&thread_id), &Default::default(), true,
            ))?;
            let resumed = connection.reply(4, "thread/resume", &cancel)?;
            assert_eq!(resumed.active_permission_profile.unwrap()["id"], "refract_account");
            assert_eq!(resumed.thread.unwrap().id, thread_id);
            connection.request(CodexRequest::command_exec(
                5,
                &[
                    "/bin/sh",
                    "-c",
                    "touch workspace-probe && test -r workspace-probe && ! test -r \"$1\" && test -z \"$REFRACT_CHATGPT_ACCESS_TOKEN\" && ! test -w \"$2\" && ! touch \"$3\"",
                    "probe",
                    protected.to_str().unwrap(),
                    executable.to_str().unwrap(),
                    account.join("runtime").join("write-probe").to_str().unwrap(),
                ],
            ))?;
            let result = connection.reply(5, "command/exec", &cancel)?;
            assert_eq!(result.exit_code, Some(0));
            assert!(workspace.join("workspace-probe").is_file());
            Ok(())
        })
        .unwrap();
    }

    fn request() -> CodexTurnRequest<'static> {
        CodexTurnRequest {
            account_connection: false,
            session_id: None,
            prompt: "Improve the introduction",
            images: &[],
            options: CodexThreadOptions::default(),
            steer_rx: None,
        }
    }

    fn describe(update: &CodexUpdate<'_>) -> String {
        match update {
            CodexUpdate::Session(id) => id.to_string(),
            CodexUpdate::Progress(status) => (*status).to_owned(),
            CodexUpdate::SteerAcknowledged(id) => format!("steer-ack-{id}"),
            CodexUpdate::SteerDrain => "drain".to_owned(),
            #[cfg(feature = "desktop")]
            CodexUpdate::Permission(_) => {
                unreachable!("Codex does not request permissions")
            }
        }
    }

    fn steered_request<'a>(
        prompt: &'a str,
        steer_rx: &'a Receiver<SteerInput>,
    ) -> CodexTurnRequest<'a> {
        CodexTurnRequest {
            account_connection: false,
            session_id: None,
            prompt,
            images: &[],
            options: CodexThreadOptions::default(),
            steer_rx: Some(steer_rx),
        }
    }

    fn methods(requests: Receiver<Outgoing>) -> Vec<String> {
        requests
            .try_iter()
            .map(|request| {
                let mut bytes = Vec::new();
                match request {
                    Outgoing::Request(request) => request.write_to(&mut bytes).unwrap(),
                    Outgoing::Denial(request) => request.deny(&mut bytes).unwrap(),
                }
                let message: Value = serde_json::from_slice(&bytes).unwrap();
                message["method"].as_str().unwrap_or("deny").to_owned()
            })
            .collect()
    }

    #[test]
    fn completes_a_turn_with_notifications_before_its_acknowledgement() {
        let (connection, requests) = fixture(concat!(
            "{\"id\":1,\"result\":{}}\n",
            "{\"id\":2,\"result\":{\"thread\":{\"id\":\"thread-1\"}}}\n",
            "{\"method\":\"turn/started\",\"params\":{\"threadId\":\"thread-1\",\"turn\":{\"id\":\"turn-1\"}}}\n",
            "{\"id\":\"approval\",\"method\":\"item/requestApproval\"}\n",
            "{\"method\":\"item/completed\",\"params\":{\"threadId\":\"thread-1\",\"item\":{\"type\":\"agentMessage\",\"text\":\"The introduction is ready.\"}}}\n",
            "{\"method\":\"item/completed\",\"params\":{\"threadId\":\"other-thread\",\"item\":{\"type\":\"agentMessage\",\"text\":\"Other workspace.\"}}}\n",
            "{\"method\":\"turn/completed\",\"params\":{\"threadId\":\"thread-1\",\"turn\":{\"id\":\"turn-1\",\"status\":\"completed\"}}}\n",
            "{\"id\":3,\"result\":{\"turn\":{\"id\":\"turn-1\"}}}\n",
            "{\"method\":\"thread/closed\",\"params\":{\"threadId\":\"thread-1\"}}\n",
            "{\"id\":5,\"result\":{}}\n",
        ));
        let mut session = None;
        let mut updates = Vec::new();
        let mut undelivered = Vec::new();
        let text = run_connection(
            &connection,
            "test-project",
            request(),
            &AtomicBool::new(false),
            &mut session,
            &mut |update| updates.push(describe(&update)),
            true,
            &mut undelivered,
        )
        .unwrap();
        assert!(undelivered.is_empty());
        assert_eq!(session.as_deref(), Some("thread-1"));
        assert_eq!(text, "The introduction is ready.");
        assert_eq!(updates, ["thread-1", "Thinking…"]);
        assert_eq!(
            methods(requests),
            [
                "initialize",
                "initialized",
                "thread/start",
                "turn/start",
                "deny"
            ]
        );
    }

    #[test]
    fn a_warm_connection_runs_a_second_turn_without_reinitializing() {
        let (connection, requests) = fixture(concat!(
            "{\"id\":1,\"result\":{}}\n",
            "{\"id\":2,\"result\":{\"thread\":{\"id\":\"thread-1\"}}}\n",
            "{\"id\":3,\"result\":{\"turn\":{\"id\":\"turn-1\"}}}\n",
            "{\"method\":\"turn/started\",\"params\":{\"threadId\":\"thread-1\",\"turn\":{\"id\":\"turn-1\"}}}\n",
            "{\"method\":\"item/completed\",\"params\":{\"threadId\":\"thread-1\",\"item\":{\"type\":\"agentMessage\",\"text\":\"First.\"}}}\n",
            "{\"method\":\"turn/completed\",\"params\":{\"threadId\":\"thread-1\",\"turn\":{\"id\":\"turn-1\",\"status\":\"completed\"}}}\n",
            "{\"id\":4,\"result\":{}}\n",
            "{\"method\":\"thread/closed\",\"params\":{\"threadId\":\"thread-1\"}}\n",
            "{\"id\":5,\"result\":{\"thread\":{\"id\":\"thread-1\"}}}\n",
            "{\"id\":6,\"result\":{\"turn\":{\"id\":\"turn-2\"}}}\n",
            "{\"method\":\"turn/started\",\"params\":{\"threadId\":\"thread-1\",\"turn\":{\"id\":\"turn-2\"}}}\n",
            "{\"method\":\"item/completed\",\"params\":{\"threadId\":\"thread-1\",\"item\":{\"type\":\"agentMessage\",\"text\":\"Second.\"}}}\n",
            "{\"method\":\"turn/completed\",\"params\":{\"threadId\":\"thread-1\",\"turn\":{\"id\":\"turn-2\",\"status\":\"completed\"}}}\n",
        ));
        let cancel = AtomicBool::new(false);
        let mut session = None;
        let mut undelivered = Vec::new();
        let first = run_connection(
            &connection,
            "test-project",
            request(),
            &cancel,
            &mut session,
            &mut |_| {},
            true,
            &mut undelivered,
        )
        .unwrap();
        assert_eq!(first, "First.");
        // Warm sessions unsubscribe after each turn so the next resume
        // applies fresh configuration (rotated MCP token, model, ...).
        unsubscribe_thread(&connection, "thread-1", &cancel).unwrap();
        let mut resumed = request();
        resumed.session_id = Some("thread-1");
        let second = run_connection(
            &connection,
            "test-project",
            resumed,
            &cancel,
            &mut session,
            &mut |_| {},
            false,
            &mut undelivered,
        )
        .unwrap();
        assert_eq!(second, "Second.");
        assert_eq!(session.as_deref(), Some("thread-1"));
        assert_eq!(
            methods(requests),
            [
                "initialize",
                "initialized",
                "thread/start",
                "turn/start",
                "thread/unsubscribe",
                "thread/resume",
                "turn/start",
            ]
        );
    }

    #[test]
    #[ignore = "requires an installed, authenticated Codex CLI and live model tool calls"]
    fn warm_codex_applies_rotated_tool_credentials_on_one_process() {
        use crate::{
            assistant_launch::discover_codex_cli,
            assistant_protocol::{CodexThreadOptions, ToolConnection},
            assistant_tools::{AssistantToolServer, AssistantTools},
            conversation::ConversationId,
            create_project,
        };
        let cli = discover_codex_cli().unwrap();
        let root = tempfile::tempdir().unwrap();
        let project = create_project(root.path(), "Paper").unwrap();
        let workspace = root.path().join(&project.id);
        let server = AssistantToolServer::start().unwrap();
        let make_tools = || {
            AssistantTools::new(
                root.path().to_owned(),
                project.clone(),
                ConversationId::default(),
                std::sync::Arc::new(AtomicBool::new(false)),
            )
        };
        let mut warm = CodexWarmSession::spawn(cli.app_server_command(&workspace)).unwrap();
        let cancel = AtomicBool::new(false);
        let prompt = "Use the project_list tool from the refract MCP server and reply with the exact JSON it returns, with no other text.";
        let run = |warm: &mut CodexWarmSession, session_id: Option<&str>, token: &str| {
            warm.run_turn(
                CodexTurnRequest {
                    account_connection: false,
                    session_id,
                    prompt,
                    images: &[],
                    options: CodexThreadOptions {
                        tools: Some(ToolConnection {
                            url: server.url(),
                            token,
                        }),
                        ..Default::default()
                    },
                    steer_rx: None,
                },
                &cancel,
                |_| {},
            )
        };
        let first_token = server.begin_turn(make_tools()).unwrap();
        let first = run(&mut warm, None, &first_token).unwrap();
        assert!(
            first.text.contains("main.tex"),
            "first turn tool reply: {first:?}"
        );
        assert!(
            warm.handle.is_some(),
            "warm process must survive a successful turn"
        );
        server.end_turn();
        let second_token = server.begin_turn(make_tools()).unwrap();
        assert_ne!(first_token, second_token);
        let second = run(&mut warm, Some(&first.session_id), &second_token).unwrap();
        assert!(
            warm.handle.is_some(),
            "warm process must be reused for the second turn"
        );
        assert!(
            second.text.contains("main.tex"),
            "second turn must use the rotated credential, not the first turn's: {second:?}"
        );
        server.finish();
    }

    #[test]
    fn interrupts_an_active_turn_and_keeps_its_session() {
        let (connection, requests) = fixture(concat!(
            "{\"id\":1,\"result\":{}}\n",
            "{\"id\":2,\"result\":{\"thread\":{\"id\":\"thread-1\"}}}\n",
            "{\"method\":\"turn/started\",\"params\":{\"threadId\":\"thread-1\",\"turn\":{\"id\":\"turn-1\"}}}\n",
            "{\"id\":3,\"result\":{\"turn\":{\"id\":\"turn-1\"}}}\n",
            "{\"id\":4,\"result\":{}}\n",
            "{\"method\":\"turn/completed\",\"params\":{\"threadId\":\"thread-1\",\"turn\":{\"id\":\"turn-1\",\"status\":\"interrupted\"}}}\n",
            "{\"id\":5,\"result\":{\"status\":\"notLoaded\"}}\n",
        ));
        let cancel = AtomicBool::new(false);
        let mut session = None;
        let mut undelivered = Vec::new();
        let error = run_connection(
            &connection,
            "test-project",
            request(),
            &cancel,
            &mut session,
            &mut |update| {
                if matches!(update, CodexUpdate::Progress("Thinking…")) {
                    cancel.store(true, Ordering::Relaxed);
                }
            },
            true,
            &mut undelivered,
        )
        .unwrap_err();
        assert_eq!(session.as_deref(), Some("thread-1"));
        assert_eq!(error.kind(), ProviderErrorKind::Cancelled);
        assert_eq!(error.message(), "Assistant operation cancelled.");
        assert!(methods(requests).contains(&"turn/interrupt".to_owned()));
    }

    fn request_values(requests: Receiver<Outgoing>) -> Vec<Value> {
        requests
            .try_iter()
            .map(|request| {
                let mut bytes = Vec::new();
                match request {
                    Outgoing::Request(request) => request.write_to(&mut bytes).unwrap(),
                    Outgoing::Denial(request) => request.deny(&mut bytes).unwrap(),
                }
                serde_json::from_slice(&bytes).unwrap()
            })
            .collect()
    }

    fn steer(id: u64, prompt: &str) -> SteerInput {
        SteerInput {
            id,
            prompt: prompt.to_owned(),
            images: Vec::new(),
        }
    }

    #[test]
    fn steer_queued_before_the_turn_starts_is_sent_once_the_turn_id_arrives() {
        let (connection, requests) = fixture(concat!(
            "{\"id\":1,\"result\":{}}\n",
            "{\"id\":2,\"result\":{\"thread\":{\"id\":\"thread-1\"}}}\n",
            "{\"method\":\"turn/started\",\"params\":{\"threadId\":\"thread-1\",\"turn\":{\"id\":\"turn-1\"}}}\n",
            "{\"id\":3,\"result\":{\"turn\":{\"id\":\"turn-1\"}}}\n",
            "{\"id\":4,\"result\":{}}\n",
            "{\"method\":\"item/completed\",\"params\":{\"threadId\":\"thread-1\",\"item\":{\"type\":\"agentMessage\",\"text\":\"Done.\"}}}\n",
            "{\"method\":\"turn/completed\",\"params\":{\"threadId\":\"thread-1\",\"turn\":{\"id\":\"turn-1\",\"status\":\"completed\"}}}\n",
        ));
        let (steer_tx, steer_rx) = mpsc::channel();
        steer_tx.send(steer(7, "Focus on the abstract")).unwrap();
        let mut session = None;
        let mut updates = Vec::new();
        let mut undelivered = Vec::new();
        let text = run_connection(
            &connection,
            "test-project",
            steered_request("Improve the introduction", &steer_rx),
            &AtomicBool::new(false),
            &mut session,
            &mut |update| updates.push(describe(&update)),
            true,
            &mut undelivered,
        )
        .unwrap();
        assert_eq!(text, "Done.");
        assert!(undelivered.is_empty());
        let updates: Vec<_> = updates.into_iter().filter(|u| u != "drain").collect();
        assert_eq!(updates, ["thread-1", "Thinking…", "steer-ack-7"]);
        let sent = request_values(requests);
        let steer_request = sent
            .iter()
            .find(|request| request["method"] == "turn/steer")
            .expect("turn/steer sent");
        assert_eq!(steer_request["params"]["threadId"], "thread-1");
        assert_eq!(steer_request["params"]["expectedTurnId"], "turn-1");
        assert_eq!(
            steer_request["params"]["input"][0]["text"],
            "Focus on the abstract"
        );
    }

    #[test]
    fn multiple_steers_are_serialized_while_notifications_continue() {
        let (connection, requests) = fixture(concat!(
            "{\"id\":1,\"result\":{}}\n",
            "{\"id\":2,\"result\":{\"thread\":{\"id\":\"thread-1\"}}}\n",
            "{\"id\":3,\"result\":{\"turn\":{\"id\":\"turn-1\"}}}\n",
            "{\"method\":\"turn/started\",\"params\":{\"threadId\":\"thread-1\",\"turn\":{\"id\":\"turn-1\"}}}\n",
            "{\"id\":4,\"result\":{}}\n",
            "{\"method\":\"item/started\",\"params\":{\"threadId\":\"thread-1\",\"item\":{\"id\":\"item-1\",\"type\":\"commandExecution\"}}}\n",
            "{\"id\":5,\"result\":{}}\n",
            "{\"method\":\"item/completed\",\"params\":{\"threadId\":\"thread-1\",\"item\":{\"type\":\"agentMessage\",\"text\":\"Both applied.\"}}}\n",
            "{\"method\":\"turn/completed\",\"params\":{\"threadId\":\"thread-1\",\"turn\":{\"id\":\"turn-1\",\"status\":\"completed\"}}}\n",
        ));
        let (steer_tx, steer_rx) = mpsc::channel();
        steer_tx.send(steer(7, "First steer")).unwrap();
        steer_tx.send(steer(8, "Second steer")).unwrap();
        let mut session = None;
        let mut updates = Vec::new();
        let mut undelivered = Vec::new();
        let text = run_connection(
            &connection,
            "test-project",
            steered_request("Improve the introduction", &steer_rx),
            &AtomicBool::new(false),
            &mut session,
            &mut |update| updates.push(describe(&update)),
            true,
            &mut undelivered,
        )
        .unwrap();
        assert_eq!(text, "Both applied.");
        assert!(undelivered.is_empty());
        let updates: Vec<_> = updates.into_iter().filter(|u| u != "drain").collect();
        assert_eq!(
            updates,
            [
                "thread-1",
                "Thinking…",
                "steer-ack-7",
                "Running a command…",
                "steer-ack-8"
            ]
        );
        let sent = request_values(requests);
        let prompts: Vec<_> = sent
            .iter()
            .filter(|request| request["method"] == "turn/steer")
            .map(|request| request["params"]["input"][0]["text"].as_str().unwrap())
            .collect();
        assert_eq!(prompts, ["First steer", "Second steer"]);
    }

    #[test]
    fn stale_steer_is_returned_undelivered_without_failing_the_turn() {
        let (connection, requests) = fixture(concat!(
            "{\"id\":1,\"result\":{}}\n",
            "{\"id\":2,\"result\":{\"thread\":{\"id\":\"thread-1\"}}}\n",
            "{\"id\":3,\"result\":{\"turn\":{\"id\":\"turn-1\"}}}\n",
            "{\"method\":\"turn/started\",\"params\":{\"threadId\":\"thread-1\",\"turn\":{\"id\":\"turn-1\"}}}\n",
            "{\"id\":4,\"error\":{\"code\":-32601,\"message\":\"Method not found\"}}\n",
            "{\"method\":\"item/completed\",\"params\":{\"threadId\":\"thread-1\",\"item\":{\"type\":\"agentMessage\",\"text\":\"Still done.\"}}}\n",
            "{\"method\":\"turn/completed\",\"params\":{\"threadId\":\"thread-1\",\"turn\":{\"id\":\"turn-1\",\"status\":\"completed\"}}}\n",
        ));
        let (steer_tx, steer_rx) = mpsc::channel();
        steer_tx.send(steer(7, "Too late steer")).unwrap();
        steer_tx.send(steer(8, "Queued behind it")).unwrap();
        let mut session = None;
        let mut updates = Vec::new();
        let mut undelivered = Vec::new();
        let text = run_connection(
            &connection,
            "test-project",
            steered_request("Improve the introduction", &steer_rx),
            &AtomicBool::new(false),
            &mut session,
            &mut |update| updates.push(describe(&update)),
            true,
            &mut undelivered,
        )
        .unwrap();
        assert_eq!(text, "Still done.");
        assert_eq!(
            undelivered.iter().map(|steer| steer.id).collect::<Vec<_>>(),
            [7, 8]
        );
        assert!(!updates.iter().any(|u| u.starts_with("steer-ack")));
        // Only one turn/steer attempt: the unsupported method is not retried.
        assert_eq!(
            methods(requests)
                .into_iter()
                .filter(|method| method == "turn/steer")
                .count(),
            1
        );
    }

    #[test]
    fn steer_racing_turn_completion_is_returned_undelivered() {
        let (connection, _requests) = fixture(concat!(
            "{\"id\":1,\"result\":{}}\n",
            "{\"id\":2,\"result\":{\"thread\":{\"id\":\"thread-1\"}}}\n",
            "{\"id\":3,\"result\":{\"turn\":{\"id\":\"turn-1\"}}}\n",
            "{\"method\":\"turn/started\",\"params\":{\"threadId\":\"thread-1\",\"turn\":{\"id\":\"turn-1\"}}}\n",
            "{\"method\":\"item/completed\",\"params\":{\"threadId\":\"thread-1\",\"item\":{\"type\":\"agentMessage\",\"text\":\"Done.\"}}}\n",
            "{\"method\":\"turn/completed\",\"params\":{\"threadId\":\"thread-1\",\"turn\":{\"id\":\"turn-1\",\"status\":\"completed\"}}}\n",
            "{\"id\":4,\"result\":{}}\n",
        ));
        let (steer_tx, steer_rx) = mpsc::channel();
        steer_tx.send(steer(7, "Racing steer")).unwrap();
        let mut session = None;
        let mut updates = Vec::new();
        let mut undelivered = Vec::new();
        let text = run_connection(
            &connection,
            "test-project",
            steered_request("Improve the introduction", &steer_rx),
            &AtomicBool::new(false),
            &mut session,
            &mut |update| updates.push(describe(&update)),
            true,
            &mut undelivered,
        )
        .unwrap();
        assert_eq!(text, "Done.");
        assert_eq!(
            undelivered.iter().map(|steer| steer.id).collect::<Vec<_>>(),
            [7]
        );
        assert!(!updates.iter().any(|u| u.starts_with("steer-ack")));
    }

    #[test]
    fn cancellation_while_a_steer_is_pending_returns_it_undelivered() {
        let (connection, requests) = fixture(concat!(
            "{\"id\":1,\"result\":{}}\n",
            "{\"id\":2,\"result\":{\"thread\":{\"id\":\"thread-1\"}}}\n",
            "{\"method\":\"turn/started\",\"params\":{\"threadId\":\"thread-1\",\"turn\":{\"id\":\"turn-1\"}}}\n",
            "{\"id\":3,\"result\":{\"turn\":{\"id\":\"turn-1\"}}}\n",
            "{\"id\":4,\"result\":{}}\n",
            "{\"method\":\"turn/completed\",\"params\":{\"threadId\":\"thread-1\",\"turn\":{\"id\":\"turn-1\",\"status\":\"interrupted\"}}}\n",
        ));
        let (steer_tx, steer_rx) = mpsc::channel();
        steer_tx.send(steer(7, "Pending steer")).unwrap();
        let cancel = AtomicBool::new(false);
        let mut session = None;
        let mut undelivered = Vec::new();
        let error = run_connection(
            &connection,
            "test-project",
            steered_request("Improve the introduction", &steer_rx),
            &cancel,
            &mut session,
            &mut |update| {
                if matches!(update, CodexUpdate::Progress("Thinking…")) {
                    cancel.store(true, Ordering::Relaxed);
                }
            },
            true,
            &mut undelivered,
        )
        .unwrap_err();
        assert_eq!(error.kind(), ProviderErrorKind::Cancelled);
        assert_eq!(
            undelivered.iter().map(|steer| steer.id).collect::<Vec<_>>(),
            [7]
        );
        let sent = methods(requests);
        assert!(sent.contains(&"turn/interrupt".to_owned()));
        assert!(!sent.contains(&"turn/steer".to_owned()));
    }

    #[test]
    fn cancelled_cold_turn_carries_undelivered_steers_on_the_error() {
        // A stand-in app-server speaking just enough protocol: it
        // answers initialize/thread/turn-start (started notification
        // first, so cancellation lands before any steer dispatch) and
        // replies to the interrupt with an interrupted completion.
        #[cfg(windows)]
        let script = r#"
            while (($line = [Console]::In.ReadLine()) -ne $null) {
              if ($line -notmatch '"id":(\d+)') { continue }
              $id = $Matches[1]
              if ($line -match 'turn/interrupt') {
                [Console]::Out.WriteLine('{"id":' + $id + ',"result":{}}')
                [Console]::Out.WriteLine('{"method":"turn/completed","params":{"threadId":"thread-1","turn":{"id":"turn-1","status":"interrupted"}}}')
              } elseif ($line -match 'turn/steer') {
                [Console]::Out.WriteLine('{"id":' + $id + ',"result":{}}')
              } elseif ($line -match 'turn/start') {
                [Console]::Out.WriteLine('{"method":"turn/started","params":{"threadId":"thread-1","turn":{"id":"turn-1"}}}')
                [Console]::Out.WriteLine('{"id":' + $id + ',"result":{"turn":{"id":"turn-1"}}}')
              } elseif ($line -match 'thread/start') {
                [Console]::Out.WriteLine('{"id":' + $id + ',"result":{"thread":{"id":"thread-1"}}}')
              } elseif ($line -match 'initialize') {
                [Console]::Out.WriteLine('{"id":' + $id + ',"result":{}}')
              }
              [Console]::Out.Flush()
            }
        "#;
        #[cfg(windows)]
        let mut command = {
            let mut command = Command::new("powershell");
            command.args(["-NoProfile", "-NonInteractive", "-Command", script]);
            command
        };
        #[cfg(unix)]
        let mut command = {
            let mut command = Command::new("sh");
            command.args([
                "-c",
                r#"
                while IFS= read -r line; do
                  id=$(printf %s "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
                  [ -n "$id" ] || continue
                  case "$line" in
                    *turn/interrupt*) printf '{"id":%s,"result":{}}\n' "$id"; printf '{"method":"turn/completed","params":{"threadId":"thread-1","turn":{"id":"turn-1","status":"interrupted"}}}\n' ;;
                    *turn/steer*) printf '{"id":%s,"result":{}}\n' "$id" ;;
                    *turn/start*) printf '{"method":"turn/started","params":{"threadId":"thread-1","turn":{"id":"turn-1"}}}\n'; printf '{"id":%s,"result":{"turn":{"id":"turn-1"}}}\n' "$id" ;;
                    *thread/start*) printf '{"id":%s,"result":{"thread":{"id":"thread-1"}}}\n' "$id" ;;
                    *initialize*) printf '{"id":%s,"result":{}}\n' "$id" ;;
                  esac
                done
                "#,
            ]);
            command
        };
        let workspace = tempfile::tempdir().unwrap();
        command.current_dir(workspace.path());
        let (steer_tx, steer_rx) = mpsc::channel();
        steer_tx.send(steer(7, "Pending steer")).unwrap();
        let cancel = AtomicBool::new(false);
        let error = run_codex(
            command,
            steered_request("Improve the introduction", &steer_rx),
            &cancel,
            |update| {
                if matches!(update, CodexUpdate::Progress("Thinking…")) {
                    cancel.store(true, Ordering::Relaxed);
                }
            },
        )
        .unwrap_err();
        assert_eq!(error.kind(), ProviderErrorKind::Cancelled);
        assert_eq!(error.session_id(), Some("thread-1"));
        assert_eq!(
            error
                .undelivered_steers()
                .iter()
                .map(|steer| steer.id)
                .collect::<Vec<_>>(),
            [7],
            "a steer the runtime consumed but never delivered must survive the error"
        );
    }

    #[test]
    fn unanswered_steer_times_out_and_is_returned_without_stalling_the_turn() {
        // The server stays silent on `turn/steer` past the 50 ms steer
        // deadline and only acknowledges it late (after the deadline,
        // before completion): the in-flight steer must time out on its
        // deadline, come back as undelivered, the late ack must be
        // ignored, and the turn itself must still complete.
        let (events, incoming) = mpsc::sync_channel(16);
        let (outgoing, requests) = mpsc::sync_channel(16);
        let connection = Connection {
            incoming,
            outgoing,
            next_id: AtomicU64::new(1),
        };
        let seen_methods = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let feeder_seen = seen_methods.clone();
        let feeder = thread::spawn(move || {
            let send = |wire: &str| {
                let mut messages = CodexMessages::new(wire.as_bytes());
                while let Ok(Some(message)) = messages.read_next() {
                    // The receiver may already be gone if the run ended.
                    if events.send(Incoming::Message(message)).is_err() {
                        return;
                    }
                }
            };
            send("{\"id\":1,\"result\":{}}\n");
            send("{\"id\":2,\"result\":{\"thread\":{\"id\":\"thread-1\"}}}\n");
            send("{\"id\":3,\"result\":{\"turn\":{\"id\":\"turn-1\"}}}\n");
            send(
                "{\"method\":\"turn/started\",\"params\":{\"threadId\":\"thread-1\",\"turn\":{\"id\":\"turn-1\"}}}\n",
            );
            // Synchronize on the actual `turn/steer` request, then hold
            // the late ack and completion well past the 50 ms steer
            // deadline so only the timeout path can return the steer.
            let record =
                |outgoing: &Outgoing, seen: &std::sync::Arc<std::sync::Mutex<Vec<String>>>| {
                    let mut bytes = Vec::new();
                    let method = match outgoing {
                        Outgoing::Request(request) => {
                            request.write_to(&mut bytes).ok();
                            serde_json::from_slice::<Value>(&bytes)
                                .map(|value| value["method"].as_str().unwrap_or("?").to_owned())
                                .unwrap_or_default()
                        }
                        Outgoing::Denial(request) => {
                            request.deny(&mut bytes).ok();
                            "deny".to_owned()
                        }
                    };
                    seen.lock().unwrap().push(method.clone());
                    method
                };
            let wait_deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < wait_deadline {
                if let Ok(outgoing) = requests.recv_timeout(Duration::from_millis(10))
                    && record(&outgoing, &feeder_seen) == "turn/steer"
                {
                    break;
                }
            }
            thread::sleep(Duration::from_millis(200));
            send("{\"id\":4,\"result\":{}}\n");
            send(
                "{\"method\":\"item/completed\",\"params\":{\"threadId\":\"thread-1\",\"item\":{\"type\":\"agentMessage\",\"text\":\"Done anyway.\"}}}\n",
            );
            send(
                "{\"method\":\"turn/completed\",\"params\":{\"threadId\":\"thread-1\",\"turn\":{\"id\":\"turn-1\",\"status\":\"completed\"}}}\n",
            );
            while let Ok(outgoing) = requests.try_recv() {
                record(&outgoing, &feeder_seen);
            }
        });
        let (steer_tx, steer_rx) = mpsc::channel();
        steer_tx.send(steer(7, "Ignored steer")).unwrap();
        let mut session = None;
        let mut updates = Vec::new();
        let mut undelivered = Vec::new();
        let text = run_connection_with_deadline(
            &connection,
            "test-project",
            steered_request("Improve the introduction", &steer_rx),
            &AtomicBool::new(false),
            &mut session,
            &mut |update| updates.push(describe(&update)),
            TurnDeadline::default(),
            true,
            &mut undelivered,
            Duration::from_millis(50),
        )
        .unwrap();
        feeder.join().unwrap();
        assert_eq!(text, "Done anyway.");
        assert_eq!(
            undelivered.iter().map(|steer| steer.id).collect::<Vec<_>>(),
            [7],
            "the expired steer comes back undelivered despite the late ack"
        );
        assert!(
            !updates.iter().any(|u| u.starts_with("steer-ack")),
            "no acknowledgement is recorded for a timed-out steer: {updates:?}"
        );
        assert!(
            seen_methods
                .lock()
                .unwrap()
                .iter()
                .any(|m| m == "turn/steer"),
            "the steer was dispatched before timing out"
        );
    }

    #[test]
    fn a_handled_server_request_counts_as_activity_and_is_denied() {
        let (connection, requests) =
            fixture("{\"id\":\"approval\",\"method\":\"item/requestApproval\"}\n");
        let (active, message) = connection.poll(None).unwrap();
        assert!(active);
        assert!(message.is_none());
        assert_eq!(methods(requests), ["deny"]);
    }

    #[test]
    fn turn_deadline_expires_on_total_or_idle_and_resets_on_activity() {
        let now = Instant::now();
        let mut by_idle = TurnDeadline::new(Duration::from_secs(3600), Duration::from_millis(50));
        by_idle.last_activity = now - Duration::from_millis(100);
        assert!(by_idle.expired(now));
        let mut by_total = TurnDeadline::new(Duration::from_millis(50), Duration::from_secs(3600));
        by_total.started = now - Duration::from_millis(100);
        assert!(by_total.expired(now));
        let mut fresh = TurnDeadline::new(Duration::from_secs(3600), Duration::from_secs(600));
        assert!(!fresh.expired(Instant::now()));
        fresh.last_activity = Instant::now() - Duration::from_secs(601);
        fresh.observe();
        assert!(!fresh.expired(Instant::now()));
    }

    #[test]
    fn a_hung_turn_times_out_and_keeps_its_session() {
        let (events, incoming) = mpsc::sync_channel(16);
        let (outgoing, requests) = mpsc::sync_channel(16);
        let connection = Connection {
            incoming,
            outgoing,
            next_id: AtomicU64::new(1),
        };
        // Keep the sender alive so the channel stays open and silent, like a
        // hung CLI that acknowledged the turn and then produced nothing.
        let _held_open = &events;
        for wire in [
            "{\"id\":1,\"result\":{}}\n",
            "{\"id\":2,\"result\":{\"thread\":{\"id\":\"thread-1\"}}}\n",
            "{\"method\":\"turn/started\",\"params\":{\"threadId\":\"thread-1\",\"turn\":{\"id\":\"turn-1\"}}}\n",
            "{\"id\":3,\"result\":{\"turn\":{\"id\":\"turn-1\"}}}\n",
        ] {
            let mut messages = CodexMessages::new(wire.as_bytes());
            while let Some(message) = messages.read_next().unwrap() {
                events.send(Incoming::Message(message)).unwrap();
            }
        }
        let mut session = None;
        let mut undelivered = Vec::new();
        let start = Instant::now();
        let error = run_connection_with_deadline(
            &connection,
            "test-project",
            request(),
            &AtomicBool::new(false),
            &mut session,
            &mut |_| {},
            TurnDeadline::new(Duration::from_secs(30), Duration::from_millis(150)),
            true,
            &mut undelivered,
            RPC_TIMEOUT,
        )
        .unwrap_err();
        assert_eq!(error.kind(), ProviderErrorKind::Timeout);
        assert_eq!(error.message(), "Codex turn timed out");
        assert_eq!(session.as_deref(), Some("thread-1"));
        assert!(start.elapsed() < Duration::from_secs(10));
        assert!(methods(requests).contains(&"turn/start".to_owned()));
    }

    #[test]
    fn pre_cancelled_run_does_not_start_the_provider() {
        let mut request = request();
        request.session_id = Some("saved-session");
        let error = run_codex(
            Command::new("missing-test-assistant"),
            request,
            &AtomicBool::new(true),
            |_| panic!("no provider updates expected"),
        )
        .unwrap_err();
        assert_eq!(error.session_id(), Some("saved-session"));
        assert_eq!(error.kind(), ProviderErrorKind::Cancelled);
        assert_eq!(error.message(), "Assistant operation cancelled.");
    }

    #[test]
    fn spawn_failure_is_a_typed_spawn_error() {
        let mut command = Command::new("missing-test-assistant");
        command.current_dir(std::env::temp_dir());
        let error = run_codex(command, request(), &AtomicBool::new(false), |_| {}).unwrap_err();
        assert_eq!(error.kind(), ProviderErrorKind::Spawn);
        assert_eq!(error.message(), "Could not start Codex app server");
        assert_eq!(error.io_kind(), Some(io::ErrorKind::NotFound));
        assert_eq!(error.session_id(), None);
    }

    #[test]
    fn a_failed_process_reports_its_exit_status_and_a_redacted_stderr_tail() {
        #[cfg(windows)]
        let mut command = Command::new("powershell");
        #[cfg(windows)]
        command.args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "[Console]::Error.WriteLine('Bearer fixture-secret-token'); exit 3",
        ]);
        #[cfg(unix)]
        let mut command = Command::new("sh");
        #[cfg(unix)]
        command.args(["-c", "echo 'Bearer fixture-secret-token' >&2; exit 3"]);
        command.current_dir(std::env::temp_dir());
        let error = run_codex(command, request(), &AtomicBool::new(false), |_| {}).unwrap_err();
        assert_eq!(error.kind(), ProviderErrorKind::Protocol);
        assert_eq!(error.exit_code(), Some(3));
        let diagnostics = error.diagnostics().expect("failure carries diagnostics");
        assert!(diagnostics.contains("exit code 3"), "{diagnostics}");
        assert!(diagnostics.contains("[redacted]"), "{diagnostics}");
        assert!(!diagnostics.contains("fixture-secret-token"));
        assert!(!error.message().contains("fixture-secret-token"));
        assert!(!error.history_message().contains("fixture-secret-token"));
    }

    #[test]
    fn connection_send_waits_for_headroom_and_distinguishes_cancel_from_disconnect() {
        let (events, incoming) = mpsc::sync_channel(4);
        let (outgoing, requests) = mpsc::sync_channel(2);
        let connection = Connection {
            incoming,
            outgoing,
            next_id: AtomicU64::new(1),
        };
        let mut messages = CodexMessages::new(
            concat!(
                "{\"id\":\"req-1\",\"method\":\"item/requestApproval\"}\n",
                "{\"id\":\"req-2\",\"method\":\"item/requestApproval\"}\n",
                "{\"id\":\"req-3\",\"method\":\"item/requestApproval\"}\n",
            )
            .as_bytes(),
        );
        while let Some(message) = messages.read_next().unwrap() {
            events.send(Incoming::Message(message)).unwrap();
        }
        let drainer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            requests.into_iter().take(3).collect::<Vec<_>>()
        });
        let cancel = AtomicBool::new(false);
        for _ in 0..3 {
            let (active, message) = connection.poll_with_cancel(None, Some(&cancel)).unwrap();
            assert!(active);
            assert!(message.is_none());
        }
        assert_eq!(drainer.join().unwrap().len(), 3);

        // Full + cancel returns Cancelled immediately.
        let (_, incoming) = mpsc::sync_channel(1);
        let (outgoing, _requests) = mpsc::sync_channel(1);
        let connection = Connection {
            incoming,
            outgoing,
            next_id: AtomicU64::new(1),
        };
        connection
            .request_with_cancel(CodexRequest::initialized(), &AtomicBool::new(false))
            .unwrap();
        let error = connection
            .request_with_cancel(CodexRequest::initialized(), &AtomicBool::new(true))
            .unwrap_err();
        assert_eq!(error.kind(), ProviderErrorKind::Cancelled);

        // Full + timeout returns Timeout (distinct from Disconnected).
        let error = connection
            .send_with_timeout(
                Outgoing::Request(CodexRequest::initialized()),
                Duration::from_millis(10),
                None,
            )
            .unwrap_err();
        assert_eq!(error.kind(), ProviderErrorKind::Timeout);

        // ServerRequest denial respects the poll deadline rather than waiting RPC_TIMEOUT.
        let (events, incoming) = mpsc::sync_channel(1);
        let (outgoing, _requests) = mpsc::sync_channel(1);
        let connection = Connection {
            incoming,
            outgoing,
            next_id: AtomicU64::new(1),
        };
        connection.request(CodexRequest::initialized()).unwrap();
        let mut messages = CodexMessages::new(
            "{\"id\":\"req-full\",\"method\":\"item/requestApproval\"}\n".as_bytes(),
        );
        events
            .send(Incoming::Message(messages.read_next().unwrap().unwrap()))
            .unwrap();
        let started = Instant::now();
        let error = connection
            .poll_with_cancel(Some(started + Duration::from_millis(20)), None)
            .unwrap_err();
        assert_eq!(error.kind(), ProviderErrorKind::Timeout);
        assert!(started.elapsed() < Duration::from_secs(2));

        // Disconnected returns "Codex app-server input is unavailable".
        let (_, incoming) = mpsc::sync_channel(1);
        let (outgoing, requests) = mpsc::sync_channel(1);
        drop(requests);
        let connection = Connection {
            incoming,
            outgoing,
            next_id: AtomicU64::new(1),
        };
        let error = connection.request(CodexRequest::initialized()).unwrap_err();
        assert_eq!(error.kind(), ProviderErrorKind::Other);
        assert_eq!(error.message(), "Codex app-server input is unavailable");
    }

    #[test]
    fn a_failed_process_redacts_bare_tool_token_in_rpc_error_and_stderr() {
        use crate::assistant_protocol::ToolConnection;

        #[cfg(windows)]
        let mut command = {
            let mut command = Command::new("powershell");
            command.args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "[Console]::Error.WriteLine('stderr bare-mcp-token-123'); [Console]::In.ReadLine() | Out-Null; [Console]::Out.WriteLine('{\"id\":1,\"error\":{\"code\":-32000,\"message\":\"rejected bare-mcp-token-123 and Bearer rpc-secret-456\"}}'); [Console]::Out.Flush(); exit 2",
            ]);
            command
        };
        #[cfg(unix)]
        let mut command = {
            let mut command = Command::new("sh");
            command.args([
                "-c",
                "echo 'stderr bare-mcp-token-123' >&2; IFS= read -r _line; printf '%s\\n' '{\"id\":1,\"error\":{\"code\":-32000,\"message\":\"rejected bare-mcp-token-123 and Bearer rpc-secret-456\"}}'; exit 2",
            ]);
            command
        };
        command.current_dir(std::env::temp_dir());
        let mut req = request();
        req.options.tools = Some(ToolConnection {
            url: "http://127.0.0.1:1/mcp",
            token: "bare-mcp-token-123",
        });
        let error = run_codex(command, req, &AtomicBool::new(false), |_| {}).unwrap_err();
        assert_eq!(error.kind(), ProviderErrorKind::Protocol);
        assert!(!error.message().contains("bare-mcp-token-123"));
        assert!(!error.message().contains("rpc-secret-456"));
        assert!(
            error.message().contains("[redacted]"),
            "{}",
            error.message()
        );
        let diagnostics = error.diagnostics().expect("failure carries diagnostics");
        assert!(!diagnostics.contains("bare-mcp-token-123"));
        assert!(diagnostics.contains("[redacted]"), "{diagnostics}");
    }
}
