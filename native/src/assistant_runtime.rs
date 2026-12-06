use crate::{
    assistant_protocol::{
        CodexEvent, CodexEventKind, CodexItemKind, CodexMessage, CodexMessages, CodexRequest,
        CodexResult, CodexServerRequest, CodexThreadOptions,
    },
    tex::process::{ProcessTree, configure_process},
};

pub mod codex_catalog;
pub mod opencode;
use std::{
    fmt,
    io::{self, BufReader, Write},
    path::PathBuf,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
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
const OUTGOING_LIMIT: usize = 8 * 1024 * 1024;
const CANCELLED: &str = "Assistant operation cancelled.";

const INITIALIZE_REQUEST: u64 = 1;
const THREAD_REQUEST: u64 = 2;
const TURN_REQUEST: u64 = 3;
const INTERRUPT_REQUEST: u64 = 4;
const UNSUBSCRIBE_REQUEST: u64 = 5;

pub struct CodexTurnRequest<'a> {
    pub account_connection: bool,
    pub session_id: Option<&'a str>,
    pub prompt: &'a str,
    pub images: &'a [PathBuf],
    pub options: CodexThreadOptions<'a>,
}

pub enum CodexUpdate<'a> {
    Session(&'a str),
    Progress(&'static str),
}

#[derive(Debug)]
pub struct CodexTurnReply {
    pub session_id: String,
    pub text: String,
}

#[derive(Debug)]
pub struct CodexRunError {
    pub session_id: Option<String>,
    pub message: String,
}

impl fmt::Display for CodexRunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CodexRunError {}

/// Run one turn with a configured Codex app-server command. Call on a worker
/// thread. The command must use the project as its working directory.
pub fn run_codex(
    command: Command,
    request: CodexTurnRequest<'_>,
    cancel: &AtomicBool,
    mut update: impl FnMut(CodexUpdate<'_>),
) -> Result<CodexTurnReply, CodexRunError> {
    let mut session_id = request.session_id.map(str::to_owned);
    let result = with_connection(command, cancel, |connection, cwd| {
        run_connection(
            connection,
            cwd,
            request,
            cancel,
            &mut session_id,
            &mut update,
        )
    });
    match result {
        Ok(text) => Ok(CodexTurnReply {
            session_id: session_id.expect("completed Codex turns have a session"),
            text,
        }),
        Err(message) => Err(CodexRunError {
            session_id,
            message,
        }),
    }
}

fn with_connection<T>(
    mut command: Command,
    cancel: &AtomicBool,
    run: impl FnOnce(&Connection, &str) -> Result<T, String>,
) -> Result<T, String> {
    if cancelled(cancel) {
        return Err(CANCELLED.into());
    }
    let cwd = command
        .get_current_dir()
        .filter(|path| path.is_absolute())
        .and_then(protocol_path)
        .ok_or("Codex requires an absolute UTF-8 project directory")?
        .to_owned();
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        // Stderr can include request data and credentials from the provider.
        .stderr(Stdio::null());
    configure_process(&mut command);
    let mut child = command
        .spawn()
        .map_err(|_| "Could not start Codex app server")?;
    let tree = match ProcessTree::attach(&child) {
        Ok(tree) => tree,
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Could not manage the Codex app-server process".into());
        }
    };
    let process = AssistantProcess { child, tree };
    thread::scope(move |scope| {
        // The process must be stopped before the scope tries to join workers
        // that may still be waiting on its pipes.
        let mut process = process;
        let stdin = process
            .child
            .stdin
            .take()
            .ok_or("Codex input pipe is unavailable")?;
        let stdout = process
            .child
            .stdout
            .take()
            .ok_or("Codex output pipe is unavailable")?;
        let (events, incoming) = mpsc::sync_channel(2);
        let (outgoing, requests) = mpsc::sync_channel(2);
        let reader_events = events.clone();
        thread::Builder::new()
            .name("refract-codex-output".into())
            .spawn_scoped(scope, move || read_pipe(stdout, reader_events))
            .map_err(|_| "Could not start the Codex output reader")?;
        thread::Builder::new()
            .name("refract-codex-input".into())
            .spawn_scoped(scope, move || write_pipe(stdin, requests, events))
            .map_err(|_| "Could not start the Codex input writer")?;
        let connection = Connection { incoming, outgoing };
        run(&connection, &cwd)
    })
}

struct AssistantProcess {
    child: Child,
    tree: ProcessTree,
}

impl Drop for AssistantProcess {
    fn drop(&mut self) {
        self.tree.stop(&mut self.child);
        let _ = self.child.wait();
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
}

impl Connection {
    fn send(&self, message: Outgoing) -> Result<(), String> {
        self.outgoing
            .try_send(message)
            .map_err(|_| "Codex app-server input is unavailable".into())
    }

    fn request(&self, request: CodexRequest) -> Result<(), String> {
        self.send(Outgoing::Request(request))
    }

    /// Poll once. The bool reports any provider activity, including a server
    /// request that was denied here and therefore surfaces as no message, so
    /// turn idle deadlines are not tripped by ongoing protocol exchanges.
    fn poll(&self, deadline: Option<Instant>) -> Result<(bool, Option<CodexMessage>), String> {
        let wait = deadline.map_or(CANCEL_POLL, |deadline| {
            CANCEL_POLL.min(deadline.saturating_duration_since(Instant::now()))
        });
        match self.incoming.recv_timeout(wait) {
            Ok(Incoming::Message(CodexMessage::ServerRequest(request))) => {
                self.send(Outgoing::Denial(request))?;
                Ok((true, None))
            }
            Ok(Incoming::Message(message)) => Ok((true, Some(message))),
            Ok(Incoming::Invalid(error)) => Err(error),
            Err(RecvTimeoutError::Timeout) => Ok((false, None)),
            Ok(Incoming::Closed) | Err(RecvTimeoutError::Disconnected) => {
                Err("Codex app server stopped".into())
            }
        }
    }

    fn reply(
        &self,
        request_id: u64,
        method: &str,
        cancel: &AtomicBool,
    ) -> Result<CodexResult, String> {
        let deadline = Instant::now() + RPC_TIMEOUT;
        while Instant::now() < deadline {
            if cancelled(cancel) {
                return Err(CANCELLED.into());
            }
            if let Some(CodexMessage::Reply { id, result }) = self.poll(Some(deadline))?.1
                && id == request_id
            {
                return result.map_err(|error| error.message);
            }
        }
        Err(format!("Codex {method} timed out"))
    }
}

fn run_connection(
    connection: &Connection,
    cwd: &str,
    request: CodexTurnRequest<'_>,
    cancel: &AtomicBool,
    session_id: &mut Option<String>,
    update: &mut impl FnMut(CodexUpdate<'_>),
) -> Result<String, String> {
    run_connection_with_deadline(
        connection,
        cwd,
        request,
        cancel,
        session_id,
        update,
        TurnDeadline::default(),
    )
}

fn run_connection_with_deadline(
    connection: &Connection,
    cwd: &str,
    request: CodexTurnRequest<'_>,
    cancel: &AtomicBool,
    session_id: &mut Option<String>,
    update: &mut impl FnMut(CodexUpdate<'_>),
    deadline: TurnDeadline,
) -> Result<String, String> {
    let images = request
        .images
        .iter()
        .map(|path| {
            protocol_path(path)
                .map(str::to_owned)
                .ok_or("Codex requires UTF-8 attachment paths")
        })
        .collect::<Result<Vec<_>, _>>()?;
    connection.request(CodexRequest::initialize(
        INITIALIZE_REQUEST,
        request.account_connection,
    ))?;
    connection.reply(INITIALIZE_REQUEST, "initialize", cancel)?;
    connection.request(CodexRequest::initialized())?;
    connection.request(CodexRequest::thread(
        THREAD_REQUEST,
        cwd,
        request.session_id,
        &request.options,
        request.account_connection,
    ))?;
    let thread = connection
        .reply(THREAD_REQUEST, "thread", cancel)?
        .thread
        .map(|thread| thread.id)
        .filter(|id| !id.is_empty())
        .ok_or("Codex returned no thread ID")?;
    *session_id = Some(thread.clone());
    update(CodexUpdate::Session(&thread));
    if cancelled(cancel) {
        unsubscribe(connection, &thread);
        return Err(CANCELLED.into());
    }

    connection.request(CodexRequest::start_turn(
        TURN_REQUEST,
        cwd,
        &thread,
        request.prompt,
        &images,
        request.options.reasoning_effort,
    ))?;
    let mut turn = TurnState::default();
    let result = run_turn_with_deadline(connection, &thread, &mut turn, cancel, update, deadline);
    if turn.outcome.is_some() {
        unsubscribe(connection, &thread);
    }
    result
}

#[derive(Default)]
struct TurnState {
    id: Option<String>,
    text: String,
    outcome: Option<Result<(), String>>,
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
                    self.text = text;
                }
            }
            CodexEventKind::TurnCompleted(turn) => {
                if let Some(turn) = turn {
                    if self.id.as_ref().is_some_and(|id| id != &turn.id) {
                        return;
                    }
                    self.outcome = Some(turn.outcome().map_err(str::to_owned));
                } else {
                    self.outcome = Some(Err("Codex turn failed".into()));
                }
            }
            _ => {}
        }
    }
}

fn run_turn_with_deadline(
    connection: &Connection,
    thread_id: &str,
    turn: &mut TurnState,
    cancel: &AtomicBool,
    update: &mut impl FnMut(CodexUpdate<'_>),
    mut deadline: TurnDeadline,
) -> Result<String, String> {
    let startup_deadline = Instant::now() + RPC_TIMEOUT;
    let mut stop_deadline = None;
    let mut started = false;
    let mut interrupt_sent = false;
    loop {
        let stopping = stop_deadline.is_some() || cancelled(cancel);
        if stopping {
            let deadline = stop_deadline.get_or_insert_with(|| Instant::now() + STOP_TIMEOUT);
            if turn.outcome.is_some() || Instant::now() >= *deadline {
                return Err(CANCELLED.into());
            }
            if !interrupt_sent && let Some(turn_id) = &turn.id {
                connection
                    .request(CodexRequest::interrupt(
                        INTERRUPT_REQUEST,
                        thread_id,
                        turn_id,
                    ))
                    .map_err(|_| CANCELLED)?;
                interrupt_sent = true;
            }
        } else if started && let Some(result) = &turn.outcome {
            result.as_ref().map_err(Clone::clone)?;
            return if turn.text.is_empty() {
                Err("Codex returned no response".into())
            } else {
                Ok(std::mem::take(&mut turn.text))
            };
        } else if !started && Instant::now() >= startup_deadline {
            return Err("Codex turn/start timed out".into());
        } else if deadline.expired(Instant::now()) {
            return Err("Codex turn timed out".into());
        }
        let poll_deadline = stop_deadline.or((!started).then_some(startup_deadline));
        let (active, message) = connection.poll(poll_deadline).map_err(|error| {
            if stopping || cancelled(cancel) {
                CANCELLED.into()
            } else {
                error
            }
        })?;
        if active {
            deadline.observe();
        }
        match message {
            Some(CodexMessage::Reply {
                id: TURN_REQUEST,
                result,
            }) => {
                let result = result.map_err(|error| {
                    if stopping {
                        CANCELLED.to_owned()
                    } else {
                        error.message
                    }
                })?;
                if let Some(started) = result.turn {
                    turn.id = Some(started.id);
                }
                started = true;
            }
            Some(CodexMessage::Reply {
                id: INTERRUPT_REQUEST,
                result: Err(_),
            }) => {
                return Err(CANCELLED.into());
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

fn unsubscribe(connection: &Connection, thread_id: &str) {
    if connection
        .request(CodexRequest::unsubscribe(UNSUBSCRIBE_REQUEST, thread_id))
        .is_err()
    {
        return;
    }
    let deadline = Instant::now() + STOP_TIMEOUT;
    let mut closed = false;
    let mut replied = false;
    while Instant::now() < deadline && !(closed && replied) {
        match connection.poll(Some(deadline)) {
            Ok((
                _,
                Some(CodexMessage::Reply {
                    id: UNSUBSCRIBE_REQUEST,
                    result: Ok(result),
                }),
            )) => {
                replied = true;
                closed |= result.status.as_deref() == Some("notLoaded");
            }
            Ok((_, Some(CodexMessage::Notification(event))))
                if event.thread_id.as_deref() == Some(thread_id) =>
            {
                closed |= matches!(event.kind, CodexEventKind::ThreadClosed);
            }
            Ok((
                _,
                Some(CodexMessage::Reply {
                    id: UNSUBSCRIBE_REQUEST,
                    result: Err(_),
                }),
            ))
            | Err(_) => return,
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
        (Connection { incoming, outgoing }, requests)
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
        let text = run_connection(
            &connection,
            "test-project",
            request(),
            &AtomicBool::new(false),
            &mut session,
            &mut |update| {
                updates.push(match update {
                    CodexUpdate::Session(id) => id.to_owned(),
                    CodexUpdate::Progress(status) => status.to_owned(),
                })
            },
        )
        .unwrap();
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
                "deny",
                "thread/unsubscribe"
            ]
        );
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
        )
        .unwrap_err();
        assert_eq!(session.as_deref(), Some("thread-1"));
        assert_eq!(error, CANCELLED);
        assert!(methods(requests).contains(&"turn/interrupt".to_owned()));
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
        let connection = Connection { incoming, outgoing };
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
        let start = Instant::now();
        let error = run_connection_with_deadline(
            &connection,
            "test-project",
            request(),
            &AtomicBool::new(false),
            &mut session,
            &mut |_| {},
            TurnDeadline::new(Duration::from_secs(30), Duration::from_millis(150)),
        )
        .unwrap_err();
        assert_eq!(error, "Codex turn timed out");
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
        assert_eq!(error.session_id.as_deref(), Some("saved-session"));
        assert_eq!(error.message, CANCELLED);
    }
}
