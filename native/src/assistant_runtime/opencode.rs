use super::{CANCEL_POLL, REPLY_LIMIT, TurnDeadline, cancelled};
use crate::{
    assistant_launch::OpenCodeCli,
    assistant_protocol::{OpenCodeEvent, OpenCodeEventKind, OpenCodeEvents, ToolConnection},
    process_output::CapturedOutput,
    provider_error::{ProviderError, ProviderErrorKind, diagnostics_text},
    tex::process::ManagedProcess,
};
use serde_json::{Map, Value, json};
use std::{
    collections::HashMap,
    env,
    ffi::{OsStr, OsString},
    io::{self, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    sync::{
        Mutex, OnceLock,
        atomic::AtomicBool,
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

pub use super::CodexUpdate as OpenCodeUpdate;

#[cfg(feature = "desktop")]
pub mod catalog;

const HELP_TIMEOUT: Duration = Duration::from_secs(10);
const PREPARE_TIMEOUT: Duration = Duration::from_secs(20);
const HELP_LIMIT: usize = 64_000;
const STDERR_LIMIT: usize = 12_000;
const CONFIG_ENV: &str = "OPENCODE_CONFIG_CONTENT";

pub struct OpenCodeTurnRequest<'a> {
    pub title_only: bool,
    pub cwd: &'a Path,
    pub session_id: Option<&'a str>,
    pub prompt: &'a str,
    pub images: &'a [PathBuf],
    pub model: Option<&'a str>,
    pub variant: Option<&'a str>,
    pub tools: Option<ToolConnection<'a>>,
}

#[derive(Debug)]
pub struct OpenCodeTurnReply {
    pub session_id: Option<String>,
    pub text: String,
}

/// Run one turn with the installed OpenCode CLI. Call on a worker thread.
pub fn run_opencode(
    cli: &OpenCodeCli,
    request: OpenCodeTurnRequest<'_>,
    cancel: &AtomicBool,
    mut update: impl FnMut(OpenCodeUpdate<'_>),
) -> Result<OpenCodeTurnReply, ProviderError> {
    let mut turn = TurnOutput {
        session_id: request
            .session_id
            .filter(|id| !id.is_empty())
            .map(str::to_owned),
        ..TurnOutput::default()
    };
    let result = run(cli, &request, cancel, &mut turn, &mut update);
    match result {
        Ok(()) => Ok(OpenCodeTurnReply {
            session_id: turn.session_id,
            text: turn.text,
        }),
        Err(error) => {
            let token = request.tools.as_ref().map_or("", |tools| tools.token);
            let secrets: [&str; 1] = [token];
            let message = crate::provider_error::redact_secrets(error.message(), &secrets);
            let diagnostics = error
                .diagnostics()
                .map(|diagnostics| crate::provider_error::redact_secrets(diagnostics, &secrets));
            let mut redacted = ProviderError::new(error.kind(), message)
                .with_session(turn.session_id)
                .with_diagnostics(diagnostics)
                .with_exit_code(error.exit_code());
            if let Some(io_kind) = error.io_kind() {
                redacted = redacted.with_io_kind(io_kind);
            }
            Err(redacted)
        }
    }
}

fn run(
    cli: &OpenCodeCli,
    request: &OpenCodeTurnRequest<'_>,
    cancel: &AtomicBool,
    turn: &mut TurnOutput,
    update: &mut impl FnMut(OpenCodeUpdate<'_>),
) -> Result<(), ProviderError> {
    check_cancelled(cancel)?;
    if !request.cwd.is_absolute() {
        return Err(ProviderError::other(
            "OpenCode requires an absolute project directory",
        ));
    }
    let standalone = request.tools.is_some() && supports_standalone(cli, cancel)?;
    let mut command = cli
        .run_command(
            request.cwd,
            turn.session_id.as_deref(),
            request.images,
            request.model,
            request.variant,
            standalone,
        )
        .map_err(ProviderError::from_io)?;
    if request.title_only {
        command.env(CONFIG_ENV, r#"{"permission":{"*":"deny"},"mcp":{}}"#);
    } else if let Some(tools) = &request.tools {
        let inherited = match env::var(CONFIG_ENV) {
            Ok(value) => value,
            Err(env::VarError::NotPresent) => String::new(),
            Err(env::VarError::NotUnicode(_)) => {
                return Err(ProviderError::other("Invalid OpenCode CLI configuration"));
            }
        };
        command.env(CONFIG_ENV, tools_config(&inherited, tools, standalone)?);
    }
    if let (true, Some(session_id)) = (standalone, turn.session_id.as_deref()) {
        prepare_session(cli, request.cwd, session_id, cancel)?;
    }
    check_cancelled(cancel)?;
    let result = execute_turn(command, request.prompt, cancel, turn, update);
    check_cancelled(cancel)?;
    let (status, stderr) = result?;
    turn.check_result(status, &stderr, request.tools.as_ref())
}

type StandaloneCacheKey = (OsString, SystemTime, u64);

fn standalone_cache_key(program: OsString) -> Option<StandaloneCacheKey> {
    let program = resolve_program(program)?;
    let metadata = std::fs::metadata(&program).ok()?;
    Some((
        program.into_os_string(),
        metadata.modified().ok()?,
        metadata.len(),
    ))
}

/// Resolve a bare command name the way `Command` does: search `PATH`, and on
/// Windows try each `PATHEXT` extension. A program that already has a parent
/// directory is returned unchanged.
fn resolve_program(program: OsString) -> Option<PathBuf> {
    resolve_program_in(
        program,
        env::var_os("PATH").as_deref(),
        env::var_os("PATHEXT").as_deref(),
    )
}

fn resolve_program_in(
    program: OsString,
    path: Option<&OsStr>,
    pathext: Option<&OsStr>,
) -> Option<PathBuf> {
    let program = PathBuf::from(program);
    if program
        .parent()
        .is_some_and(|parent| !parent.as_os_str().is_empty())
    {
        return Some(program);
    }
    #[cfg(windows)]
    let names = program_names(&program, pathext);
    #[cfg(not(windows))]
    let names = {
        let _ = pathext;
        vec![program.as_os_str().to_os_string()]
    };
    for directory in env::split_paths(path?) {
        for name in &names {
            let candidate = directory.join(name);
            if is_program(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(unix)]
fn is_program(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;

    std::fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_program(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
}

#[cfg(windows)]
fn program_names(program: &Path, pathext: Option<&OsStr>) -> Vec<OsString> {
    let bare = program.as_os_str().to_os_string();
    if program.extension().is_some() {
        return vec![bare];
    }
    let extensions: Vec<_> = pathext
        .into_iter()
        .flat_map(|pathext| env::split_paths(pathext))
        .filter(|extension| !extension.as_os_str().is_empty())
        .map(|extension| extension.into_os_string())
        .collect();
    let extensions = if extensions.is_empty() {
        vec![OsString::from(".exe")]
    } else {
        extensions
    };
    let mut names: Vec<OsString> = extensions
        .into_iter()
        .map(|extension| {
            let mut name = bare.clone();
            name.push(extension);
            name
        })
        .collect();
    // The bare name is a last resort: npm installs an extensionless POSIX shim
    // next to the real .cmd/.exe launcher, and the shim cannot run on Windows.
    names.push(bare);
    names
}

fn supports_standalone(cli: &OpenCodeCli, cancel: &AtomicBool) -> Result<bool, ProviderError> {
    static CACHE: OnceLock<Mutex<HashMap<StandaloneCacheKey, bool>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut help = cli.run_help_command();
    let key = standalone_cache_key(help.get_program().to_owned());
    if let Some(key) = &key
        && let Some(supported) = cache.lock().ok().and_then(|cache| cache.get(key).copied())
    {
        return Ok(supported);
    }
    help.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let inspected = (|| -> io::Result<bool> {
        let process = ManagedProcess::spawn(help)?;
        thread::scope(move |scope| {
            let mut process = process;
            let stdout = process
                .child
                .stdout
                .take()
                .ok_or_else(|| io::Error::other("Missing OpenCode output"))?;
            let output = thread::Builder::new().spawn_scoped(scope, move || {
                CapturedOutput::read(stdout, HELP_LIMIT).map(|output| output.bytes)
            })?;
            let status = process.wait_bounded(HELP_TIMEOUT, cancel)?;
            let output = output
                .join()
                .map_err(|_| io::Error::other("OpenCode output reader failed"))??;
            if !status.success() {
                return Err(io::Error::other("OpenCode's help command failed"));
            }
            Ok(String::from_utf8_lossy(&output).contains("--standalone"))
        })
    })();
    check_cancelled(cancel)?;
    let supported = inspected
        .map_err(|_| ProviderError::other("Could not inspect OpenCode CLI capabilities"))?;
    if let Some(key) = key
        && let Ok(mut cache) = cache.lock()
    {
        cache.insert(key, supported);
    }
    Ok(supported)
}

fn prepare_session(
    cli: &OpenCodeCli,
    cwd: &Path,
    session_id: &str,
    cancel: &AtomicBool,
) -> Result<(), ProviderError> {
    let prepared = (|| -> io::Result<ExitStatus> {
        let mut command = cli.prepare_session_command(cwd, session_id)?;
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        ManagedProcess::spawn(command)?.wait_bounded(PREPARE_TIMEOUT, cancel)
    })();
    check_cancelled(cancel)?;
    if prepared.is_ok_and(|status| status.success()) {
        Ok(())
    } else {
        Err(ProviderError::other(
            "Could not prepare the OpenCode session for resumption. Retry or start a new chat.",
        ))
    }
}

fn tools_config(
    inherited: &str,
    tools: &ToolConnection<'_>,
    standalone: bool,
) -> Result<String, ProviderError> {
    let invalid = |_| ProviderError::other("Invalid OpenCode CLI configuration");
    let mut config: Map<String, Value> = if inherited.is_empty() {
        Map::new()
    } else {
        serde_json::from_str(inherited).map_err(invalid)?
    };
    let mut mcp = take_object(config.remove("mcp"));
    let mut server = json!({
        "type": "remote",
        "url": tools.url,
        "headers": { "Authorization": format!("Bearer {}", tools.token) },
        "oauth": false,
    });
    if standalone {
        server["codemode"] = json!(false);
        let mut servers = take_object(mcp.remove("servers"));
        mcp.retain(|name, value| {
            let is_legacy_server = matches!(
                value.get("type").and_then(Value::as_str),
                Some("local" | "remote")
            );
            if is_legacy_server {
                servers.insert(name.clone(), value.take());
            }
            !is_legacy_server
        });
        servers.insert("refract".into(), server);
        mcp.insert("servers".into(), Value::Object(servers));
    } else {
        mcp.insert("refract".into(), server);
    }
    config.insert("mcp".into(), Value::Object(mcp));
    serde_json::to_string(&config).map_err(invalid)
}

fn take_object(value: Option<Value>) -> Map<String, Value> {
    match value {
        Some(Value::Object(object)) => object,
        _ => Map::new(),
    }
}

fn execute_turn(
    mut command: Command,
    prompt: &str,
    cancel: &AtomicBool,
    turn: &mut TurnOutput,
    update: &mut impl FnMut(OpenCodeUpdate<'_>),
) -> Result<(ExitStatus, Vec<u8>), ProviderError> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    check_cancelled(cancel)?;
    let process = ManagedProcess::spawn(command).map_err(|error| {
        if cancelled(cancel) {
            ProviderError::cancelled()
        } else {
            ProviderError::new(ProviderErrorKind::Spawn, "Could not start OpenCode")
                .with_io_kind(error.kind())
        }
    })?;
    thread::scope(move |scope| {
        // Drop the process before joining readers. An interrupted turn can leave
        // any of its three pipes blocked until the process tree is stopped.
        let mut process = process;
        let mut stdin = process
            .child
            .stdin
            .take()
            .ok_or_else(|| ProviderError::other("OpenCode input pipe is unavailable"))?;
        let stdout = process
            .child
            .stdout
            .take()
            .ok_or_else(|| ProviderError::other("OpenCode output pipe is unavailable"))?;
        let stderr = process
            .child
            .stderr
            .take()
            .ok_or_else(|| ProviderError::other("OpenCode error pipe is unavailable"))?;
        let (messages, incoming) = mpsc::sync_channel(2);
        thread::Builder::new()
            .spawn_scoped(scope, move || {
                // Exit status and provider events determine whether the turn succeeded.
                let _ = stdin.write_all(prompt.as_bytes());
            })
            .map_err(|_| ProviderError::other("Could not start the OpenCode input writer"))?;
        thread::Builder::new()
            .spawn_scoped(scope, move || read_events(stdout, messages))
            .map_err(|_| ProviderError::other("Could not start the OpenCode output reader"))?;
        let diagnostics = thread::Builder::new()
            .spawn_scoped(scope, move || {
                CapturedOutput::read(stderr, STDERR_LIMIT).map(|output| output.bytes)
            })
            .map_err(|_| ProviderError::other("Could not start the OpenCode error reader"))?;
        let turn_result = await_turn(&mut process, incoming, cancel, turn, update);
        if turn_result.is_err() {
            // Stop the child so the stderr pipe closes, then keep the tail
            // for diagnostics instead of dropping it on the error path.
            process.stop();
        }
        let stderr = diagnostics
            .join()
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();
        match turn_result {
            Ok(status) => Ok((status, stderr)),
            Err(mut error) => {
                if error.diagnostics().is_none() {
                    let diagnostics = diagnostics_text(None, &stderr, &[]);
                    if !diagnostics.is_empty() {
                        error = error.with_diagnostics(Some(diagnostics));
                    }
                }
                Err(error)
            }
        }
    })
}

enum Output {
    Event(OpenCodeEvent),
    End { oversized: bool },
    Unreadable,
}

fn read_events(input: impl Read, messages: SyncSender<Output>) {
    let mut events = OpenCodeEvents::new(BufReader::new(input));
    loop {
        match events.read_next() {
            Ok(Some(event)) => {
                if messages.send(Output::Event(event)).is_err() {
                    return;
                }
            }
            Ok(None) => {
                let _ = messages.send(Output::End {
                    oversized: events.had_oversized_event(),
                });
                return;
            }
            Err(_) => {
                let _ = messages.send(Output::Unreadable);
                return;
            }
        }
    }
}

const TURN_TIMED_OUT: &str = "OpenCode turn timed out";

fn await_turn(
    process: &mut ManagedProcess,
    incoming: Receiver<Output>,
    cancel: &AtomicBool,
    turn: &mut TurnOutput,
    update: &mut impl FnMut(OpenCodeUpdate<'_>),
) -> Result<ExitStatus, ProviderError> {
    await_turn_with_deadline(
        process,
        incoming,
        cancel,
        turn,
        update,
        TurnDeadline::default(),
    )
}

fn await_turn_with_deadline(
    process: &mut ManagedProcess,
    incoming: Receiver<Output>,
    cancel: &AtomicBool,
    turn: &mut TurnOutput,
    update: &mut impl FnMut(OpenCodeUpdate<'_>),
    mut deadline: TurnDeadline,
) -> Result<ExitStatus, ProviderError> {
    let mut status = None;
    let mut drained = false;
    let mut stopping = false;
    let mut timed_out = false;
    loop {
        if !stopping && !timed_out && cancelled(cancel) {
            stopping = true;
            // Read any already buffered session event after stopping the child.
            process.stop();
        }
        if !stopping && !timed_out && deadline.expired(Instant::now()) {
            timed_out = true;
            process.stop();
        }
        if !stopping && !timed_out && status.is_none() {
            status = process.try_finish().map_err(|error| {
                ProviderError::new(
                    ProviderErrorKind::Other,
                    "Could not read the OpenCode process status",
                )
                .with_io_kind(error.kind())
            })?;
        }
        if drained {
            if stopping {
                return Err(ProviderError::cancelled());
            }
            if timed_out {
                return Err(ProviderError::timeout(TURN_TIMED_OUT));
            }
            if let Some(status) = status {
                return Ok(status);
            }
            thread::sleep(CANCEL_POLL);
            continue;
        }
        match incoming.recv_timeout(CANCEL_POLL) {
            Ok(Output::Event(event)) if stopping || timed_out => {
                deadline.observe();
                turn.observe_session(event.session_id.as_deref(), update);
            }
            Ok(Output::Event(event)) => {
                deadline.observe();
                turn.observe(event, update)?;
            }
            Ok(Output::End { oversized }) => {
                deadline.observe();
                turn.oversized = oversized;
                drained = true;
            }
            Ok(Output::Unreadable) | Err(RecvTimeoutError::Disconnected) => {
                return Err(if stopping {
                    ProviderError::cancelled()
                } else if timed_out {
                    ProviderError::timeout(TURN_TIMED_OUT)
                } else {
                    ProviderError::other("Could not read OpenCode output")
                });
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

#[derive(Default)]
struct TurnOutput {
    session_id: Option<String>,
    text: String,
    error: Option<String>,
    oversized: bool,
}

impl TurnOutput {
    fn observe(
        &mut self,
        event: OpenCodeEvent,
        update: &mut impl FnMut(OpenCodeUpdate<'_>),
    ) -> Result<(), ProviderError> {
        self.observe_session(event.session_id.as_deref(), update);
        if let Some(progress) = event.progress() {
            update(OpenCodeUpdate::Progress(progress));
        }
        match event.kind {
            OpenCodeEventKind::Text(text) => {
                if self.text.len() + text.len() > REPLY_LIMIT {
                    return Err(ProviderError::protocol(
                        "OpenCode response exceeds the chat history limit",
                    ));
                }
                self.text.push_str(&text);
            }
            OpenCodeEventKind::Error(error) => self.error = Some(error),
            _ => {}
        }
        Ok(())
    }

    fn observe_session(
        &mut self,
        session_id: Option<&str>,
        update: &mut impl FnMut(OpenCodeUpdate<'_>),
    ) {
        if let Some(id) = session_id
            && self.session_id.as_deref() != Some(id)
        {
            self.session_id = Some(id.to_owned());
            update(OpenCodeUpdate::Session(id));
        }
    }

    fn check_result(
        &mut self,
        status: ExitStatus,
        stderr: &[u8],
        tools: Option<&ToolConnection<'_>>,
    ) -> Result<(), ProviderError> {
        if let Some(error) = self.error.take() {
            return Err(ProviderError::protocol(error));
        }
        if !status.success() {
            // The user-facing (and history-persisted) message stays generic;
            // the bounded stderr tail belongs in diagnostics only.
            let message = status.code().map_or_else(
                || "OpenCode stopped unexpectedly".to_owned(),
                |code| format!("OpenCode exited with code {code}"),
            );
            let secrets: Vec<&str> = tools
                .filter(|tools| !tools.token.is_empty())
                .map(|tools| tools.token)
                .into_iter()
                .collect();
            let diagnostics = diagnostics_text(Some(&status), stderr, &secrets);
            return Err(ProviderError::protocol(message)
                .with_exit_code(status.code())
                .with_diagnostics(Some(diagnostics)));
        }
        if self.oversized || self.text.is_empty() {
            let message = if self.oversized {
                "OpenCode returned an oversized event"
            } else {
                "OpenCode returned no response"
            };
            let mut error = ProviderError::protocol(message);
            if !String::from_utf8_lossy(stderr).trim().is_empty() {
                let secrets: Vec<&str> = tools
                    .filter(|tools| !tools.token.is_empty())
                    .map(|tools| tools.token)
                    .into_iter()
                    .collect();
                let diagnostics = diagnostics_text(Some(&status), stderr, &secrets);
                error = error
                    .with_exit_code(status.code())
                    .with_diagnostics(Some(diagnostics));
            }
            return Err(error);
        }
        Ok(())
    }
}

fn check_cancelled(cancel: &AtomicBool) -> Result<(), ProviderError> {
    if cancelled(cancel) {
        Err(ProviderError::cancelled())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standalone_cache_key_resolves_a_command_from_path() {
        #[cfg(windows)]
        let program = OsString::from("cmd");
        #[cfg(unix)]
        let program = OsString::from("sh");
        let (resolved, modified, length) =
            standalone_cache_key(program).expect("a command on PATH has a cache key");
        assert!(Path::new(&resolved).is_absolute(), "{resolved:?}");
        assert!(modified != SystemTime::UNIX_EPOCH);
        assert!(length > 0);
    }

    #[cfg(unix)]
    #[test]
    fn resolve_program_skips_a_non_executable_file() {
        use std::{fs, os::unix::fs::PermissionsExt};

        let shim_dir = tempfile::tempdir().unwrap();
        let install_dir = tempfile::tempdir().unwrap();
        let shim = shim_dir.path().join("opencode");
        fs::write(&shim, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o644)).unwrap();
        let binary = install_dir.path().join("opencode");
        fs::write(&binary, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
        let path = env::join_paths([shim_dir.path(), install_dir.path()]).unwrap();

        let resolved = resolve_program_in(OsString::from("opencode"), Some(path.as_os_str()), None);
        assert_eq!(resolved.as_deref(), Some(binary.as_path()));

        fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
        let resolved = resolve_program_in(OsString::from("opencode"), Some(path.as_os_str()), None);
        assert_eq!(resolved.as_deref(), Some(shim.as_path()));
    }

    #[cfg(windows)]
    #[test]
    fn resolve_program_prefers_pathext_launchers_over_a_bare_shim() {
        use std::fs;

        let directory = tempfile::tempdir().unwrap();
        let path = env::join_paths([directory.path()]).unwrap();
        let pathext = OsStr::new(".COM;.EXE;.BAT;.CMD");
        let shim = directory.path().join("opencode");
        fs::write(&shim, "shim").unwrap();
        let launcher = directory.path().join("opencode.cmd");
        fs::write(&launcher, "@echo off").unwrap();

        let resolve = || {
            resolve_program_in(
                OsString::from("opencode"),
                Some(path.as_os_str()),
                Some(pathext),
            )
        };
        assert_eq!(
            fs::canonicalize(resolve().unwrap()).unwrap(),
            fs::canonicalize(&launcher).unwrap()
        );

        fs::remove_file(&launcher).unwrap();
        assert_eq!(resolve().as_deref(), Some(shim.as_path()));
    }

    #[test]
    fn rejects_partial_text_after_an_oversized_event() {
        #[cfg(unix)]
        use std::os::unix::process::ExitStatusExt;
        #[cfg(windows)]
        use std::os::windows::process::ExitStatusExt;

        let mut turn = TurnOutput {
            text: "some retained text".into(),
            oversized: true,
            ..TurnOutput::default()
        };
        let error = turn
            .check_result(ExitStatus::from_raw(0), b"", None)
            .unwrap_err();
        assert_eq!(error.message(), "OpenCode returned an oversized event");
    }

    #[test]
    fn preserves_inherited_configuration_in_both_provider_modes() {
        let config = r#"{"model":"existing","mcp":{"timeout":{"execution":90000},"servers":{"current":{"type":"remote","url":"https://example.com"}},"legacy":{"type":"local","command":["example"]}}}"#;
        let tools = ToolConnection {
            url: "http://127.0.0.1:3000/mcp",
            token: "fixture-token",
        };
        let v1: Value =
            serde_json::from_str(&tools_config(config, &tools, false).unwrap()).unwrap();
        assert_eq!(v1["mcp"]["legacy"]["command"][0], "example");
        assert_eq!(
            v1["mcp"]["refract"]["headers"]["Authorization"],
            "Bearer fixture-token"
        );
        let v2: Value = serde_json::from_str(&tools_config(config, &tools, true).unwrap()).unwrap();
        assert_eq!(v2["model"], "existing");
        assert_eq!(v2["mcp"]["timeout"]["execution"], 90000);
        assert_eq!(v2["mcp"]["servers"]["legacy"]["command"][0], "example");
        assert_eq!(
            v2["mcp"]["servers"]["current"]["url"],
            "https://example.com"
        );
        assert_eq!(v2["mcp"]["servers"]["refract"]["codemode"], false);
        assert!(v2["mcp"].get("legacy").is_none());
        assert!(tools_config("broken", &tools, true).is_err());
        let secrets = [tools.token];
        assert_eq!(
            crate::provider_error::redact_secrets(
                "Provider error: fixture-token Bearer other-secret",
                &secrets
            ),
            "Provider error: [redacted] Bearer [redacted]"
        );
    }

    #[test]
    fn accumulates_text_in_order_and_only_reports_new_session_ids() {
        let wire = concat!(
            "{\"sessionID\":\"session-1\",\"type\":\"step_start\"}\n",
            "{\"sessionID\":\"session-1\",\"type\":\"text\",\"part\":{\"text\":\"The figure\"}}\n",
            "{\"type\":\"tool_use\"}\n",
            "{\"type\":\"text\",\"part\":{\"text\":\" is ready.\"}}\n",
        );
        let mut events = OpenCodeEvents::new(wire.as_bytes());
        let mut turn = TurnOutput::default();
        let mut updates = Vec::new();
        while let Some(event) = events.read_next().unwrap() {
            turn.observe(event, &mut |update| {
                updates.push(match update {
                    OpenCodeUpdate::Session(id) => id.to_owned(),
                    OpenCodeUpdate::Progress(progress) => progress.to_owned(),
                    OpenCodeUpdate::SteerAcknowledged(_) | OpenCodeUpdate::SteerDrain => {
                        unreachable!("OpenCode is process-per-turn and never steers live")
                    }
                    #[cfg(feature = "desktop")]
                    OpenCodeUpdate::Permission(_) => {
                        unreachable!("OpenCode does not request ACP permissions")
                    }
                });
            })
            .unwrap();
        }
        assert_eq!(turn.text, "The figure is ready.");
        assert_eq!(turn.session_id.as_deref(), Some("session-1"));
        assert_eq!(updates, ["session-1", "Thinking…", "Using a tool…"]);
    }

    #[test]
    fn a_hung_turn_times_out_and_stops_the_process() {
        #[cfg(windows)]
        let mut command = Command::new("powershell");
        #[cfg(windows)]
        command.args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Start-Sleep -Seconds 30",
        ]);
        #[cfg(unix)]
        let mut command = Command::new("sh");
        #[cfg(unix)]
        command.args(["-c", "sleep 30"]);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut process = ManagedProcess::spawn(command).unwrap();
        let (messages, incoming) = mpsc::sync_channel(2);
        // Mirror execute_turn: a reader thread reports EOF once the killed
        // process tree closes the pipe, which is what await_turn drains on.
        let stdout = process.child.stdout.take().unwrap();
        thread::spawn(move || read_events(stdout, messages));
        let mut turn = TurnOutput {
            session_id: Some("session-1".into()),
            ..TurnOutput::default()
        };
        let start = Instant::now();
        let error = await_turn_with_deadline(
            &mut process,
            incoming,
            &AtomicBool::new(false),
            &mut turn,
            &mut |_| {},
            TurnDeadline::new(Duration::from_secs(30), Duration::from_millis(150)),
        )
        .unwrap_err();
        assert_eq!(error.kind(), ProviderErrorKind::Timeout);
        assert_eq!(error.message(), TURN_TIMED_OUT);
        assert_eq!(turn.session_id.as_deref(), Some("session-1"));
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn nonzero_exit_keeps_raw_stderr_out_of_the_user_message() {
        #[cfg(windows)]
        let mut command = Command::new("cmd");
        #[cfg(windows)]
        command.args(["/C", "exit 3"]);
        #[cfg(unix)]
        let mut command = Command::new("sh");
        #[cfg(unix)]
        command.args(["-c", "exit 3"]);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut process = ManagedProcess::spawn(command).unwrap();
        let status = process
            .wait_bounded(Duration::from_secs(10), &AtomicBool::new(false))
            .unwrap();
        assert_eq!(status.code(), Some(3));

        let tools = ToolConnection {
            url: "http://127.0.0.1:3000/mcp",
            token: "fixture-token",
        };
        let mut turn = TurnOutput::default();
        let error = turn
            .check_result(
                status,
                b"provider exploded fixture-token Bearer abc123\n",
                Some(&tools),
            )
            .unwrap_err();
        assert_eq!(error.kind(), ProviderErrorKind::Protocol);
        assert_eq!(error.message(), "OpenCode exited with code 3");
        assert_eq!(error.history_message(), "OpenCode exited with code 3");
        assert_eq!(error.exit_code(), Some(3));
        let diagnostics = error.diagnostics().expect("failure carries diagnostics");
        assert!(diagnostics.contains("exit code 3"), "{diagnostics}");
        assert!(diagnostics.contains("provider exploded"), "{diagnostics}");
        assert!(!diagnostics.contains("fixture-token"));
        assert!(!diagnostics.contains("abc123"));
        assert!(!error.message().contains("provider exploded"));
    }

    #[test]
    fn cancelled_turn_returns_cancelled_on_disconnect_and_unreadable() {
        #[cfg(windows)]
        let mut command = Command::new("powershell");
        #[cfg(windows)]
        command.args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Start-Sleep -Seconds 30",
        ]);
        #[cfg(unix)]
        let mut command = Command::new("sh");
        #[cfg(unix)]
        command.args(["-c", "sleep 30"]);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut process = ManagedProcess::spawn(command).unwrap();
        let (messages, incoming) = mpsc::sync_channel(2);
        drop(messages);
        let error = await_turn_with_deadline(
            &mut process,
            incoming,
            &AtomicBool::new(true),
            &mut TurnOutput::default(),
            &mut |_| {},
            TurnDeadline::default(),
        )
        .unwrap_err();
        assert_eq!(error.kind(), ProviderErrorKind::Cancelled);

        #[cfg(windows)]
        let mut command = Command::new("powershell");
        #[cfg(windows)]
        command.args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Start-Sleep -Seconds 30",
        ]);
        #[cfg(unix)]
        let mut command = Command::new("sh");
        #[cfg(unix)]
        command.args(["-c", "sleep 30"]);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut process = ManagedProcess::spawn(command).unwrap();
        let (messages, incoming) = mpsc::sync_channel(2);
        messages.send(Output::Unreadable).unwrap();
        let error = await_turn_with_deadline(
            &mut process,
            incoming,
            &AtomicBool::new(true),
            &mut TurnOutput::default(),
            &mut |_| {},
            TurnDeadline::default(),
        )
        .unwrap_err();
        assert_eq!(error.kind(), ProviderErrorKind::Cancelled);
    }
}
