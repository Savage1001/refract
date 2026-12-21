use super::{
    AssistantProvider, CANCEL_POLL, CatalogError, CatalogModel, CodexUpdate, ProviderError,
    ProviderErrorKind, RPC_TIMEOUT, TurnDeadline, TurnReply, TurnRequest, cancelled, protocol_path,
};
use crate::{
    assistant_launch::AntigravityCli,
    assistant_preferences::valid_model_id,
    assistant_protocol::{Frame, ToolConnection, read_frame},
    tex::process::ManagedProcess,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    cell::Cell,
    collections::HashMap,
    io::{BufReader, Read, Write},
    path::Path,
    process::{Command, Stdio},
    sync::{
        atomic::AtomicBool,
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};

const FRAME_LIMIT: usize = 64 * 1024 * 1024;
const IMAGE_BYTES_LIMIT: usize = 32 * 1024 * 1024;
const GOOGLE_SIGN_IN: &str = "oauth-personal";
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(300);
const PERMISSION_TIMEOUT: Duration = Duration::from_secs(300);
const PERMISSION_TEXT_LIMIT: usize = 16 * 1024;

pub struct PermissionRequest {
    pub id: uuid::Uuid,
    pub description: String,
    answer: SyncSender<bool>,
}

impl PermissionRequest {
    pub fn new(description: String) -> (Self, Receiver<bool>) {
        let (answer, response) = mpsc::sync_channel(1);
        (
            Self {
                id: uuid::Uuid::new_v4(),
                description,
                answer,
            },
            response,
        )
    }

    pub fn respond(self, allow: bool) {
        let _ = self.answer.try_send(allow);
    }
}

impl AntigravityCli {
    pub fn is_signed_in(&self, cwd: &Path, cancel: &AtomicBool) -> Result<bool, ProviderError> {
        with_agent(self.acp_command(cwd, false), cancel, |agent, cwd| {
            agent.initialize(cancel)?;
            match agent.session("session/new", cwd, None, None, cancel) {
                Ok(session) => session_id(&session).map(|_| true),
                Err(error) if error.is_auth_required() => Ok(false),
                Err(error) => Err(error),
            }
        })
    }

    pub fn sign_out(&self, cwd: &Path, cancel: &AtomicBool) -> Result<(), ProviderError> {
        with_agent(self.acp_command(cwd, false), cancel, |agent, _| {
            agent.logout(cancel)
        })
    }

    pub fn sign_in_with_google(
        &self,
        cwd: &Path,
        cancel: &AtomicBool,
    ) -> Result<(), ProviderError> {
        with_agent(self.acp_command(cwd, false), cancel, |agent, _| {
            let init = agent.initialize(cancel)?;
            let mut methods = init["authMethods"].as_array().into_iter().flatten();
            if !methods.any(|method| {
                method["id"] == GOOGLE_SIGN_IN
                    && matches!(method["type"].as_str(), None | Some("agent"))
            }) {
                return Err(ProviderError::other(
                    "Update the official Antigravity CLI to sign in with Google from Refract.",
                ));
            }
            agent.call(
                "authenticate",
                json!({"methodId": GOOGLE_SIGN_IN}),
                cancel,
                SIGN_IN_TIMEOUT,
            )?;
            Ok(())
        })
    }
}

impl AssistantProvider for AntigravityCli {
    fn discover_models(
        &self,
        workspace: &Path,
        cancel: &AtomicBool,
    ) -> Result<Vec<CatalogModel>, CatalogError> {
        with_agent(self.acp_command(workspace, false), cancel, |agent, cwd| {
            agent.initialize(cancel)?;
            let session = agent.session("session/new", cwd, None, None, cancel)?;
            let id = session_id(&session)?;
            let config = config_options(&session)?;
            let models = config.select("model").ok_or_else(|| {
                ProviderError::protocol("Antigravity did not advertise any model choices.")
            })?;
            models
                .choices()
                .filter(|model| valid_model_id(&model.value))
                .map(|model| {
                    let changed;
                    // ACP can expose different thinking levels for different models.
                    let selected = if models.current_value == model.value {
                        &config
                    } else {
                        changed = agent.set_config(id, models, &model.value, cancel)?;
                        &changed
                    };
                    let thinking = selected.select("thought_level");
                    let (efforts, effort_labels) = thinking
                        .into_iter()
                        .flat_map(ConfigOption::choices)
                        .filter(|choice| valid_model_id(&choice.value))
                        .map(|choice| {
                            (
                                choice.value.clone(),
                                (choice.value.clone(), choice.name.clone()),
                            )
                        })
                        .unzip();
                    Ok(CatalogModel {
                        id: model.value.clone(),
                        canonical_id: model.value.clone(),
                        display_name: model.name.clone(),
                        description: model.description.clone().unwrap_or_default(),
                        efforts,
                        effort_labels,
                        default_effort: thinking.map(|choice| choice.current_value.clone()),
                        is_default: models.current_value == model.value,
                    })
                })
                .collect()
        })
        .map_err(|error| {
            if error.is_auth_required() {
                CatalogError::Connection(error)
            } else {
                CatalogError::Catalog(error)
            }
        })
    }

    fn run_turn(
        &self,
        request: TurnRequest<'_>,
        cancel: &AtomicBool,
        update: &mut dyn FnMut(CodexUpdate<'_>),
    ) -> Result<TurnReply, ProviderError> {
        let command = self.acp_command(request.cwd, !request.title_only);
        with_agent(command, cancel, |agent, cwd| {
            run_turn(agent, cwd, request, cancel, update)
        })
    }
}

fn run_turn(
    agent: &Agent,
    cwd: &str,
    request: TurnRequest<'_>,
    cancel: &AtomicBool,
    update: &mut dyn FnMut(CodexUpdate<'_>),
) -> Result<TurnReply, ProviderError> {
    let init = agent.initialize(cancel)?;
    let capabilities = &init["agentCapabilities"];
    if request.tools.is_some() && capabilities["mcpCapabilities"]["http"] != true {
        return Err(ProviderError::protocol(
            "Update Antigravity CLI to connect Refract's project tools.",
        ));
    }
    if !request.images.is_empty() && capabilities["promptCapabilities"]["image"] != true {
        return Err(ProviderError::other(
            "This Antigravity CLI cannot receive images.",
        ));
    }
    let prompt = prompt_content(&request)?;
    let (id, state) = if let Some(id) = request.session_id {
        if capabilities["loadSession"] != true {
            return Err(
                ProviderError::protocol("This Antigravity CLI cannot restore sessions.")
                    .with_session(Some(id.to_owned())),
            );
        }
        let state = agent
            .session("session/load", cwd, Some(id), request.tools, cancel)
            .map_err(|error| error.with_session(Some(id.to_owned())))?;
        (id.to_owned(), state)
    } else {
        let state = agent.session("session/new", cwd, None, request.tools, cancel)?;
        (session_id(&state)?.to_owned(), state)
    };
    update(CodexUpdate::Session(&id));
    let result = (|| {
        let mut config = config_options(&state)?;
        if let Some(model) = request.model {
            config = agent.select(&id, config, "model", model, cancel)?;
        }
        if let Some(effort) = request.effort {
            agent.select(&id, config, "thought_level", effort, cancel)?;
        }
        agent.prompt(&id, prompt, request.title_only, cancel, update)
    })();
    result
        .map(|text| TurnReply {
            session_id: Some(id.clone()),
            text,
            // ACP session/prompt is process-per-turn here: queued steers
            // stay in the caller's channel for chaining after this turn.
            undelivered_steers: Vec::new(),
        })
        .map_err(|error| error.with_session(Some(id)))
}

fn prompt_content(request: &TurnRequest<'_>) -> Result<Vec<Value>, ProviderError> {
    let mut prompt = vec![json!({"type": "text", "text": request.prompt})];
    let mut remaining = IMAGE_BYTES_LIMIT;
    for path in request.images {
        let mime = match path
            .extension()
            .and_then(|value| value.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("png") => "image/png",
            Some("jpg" | "jpeg") => "image/jpeg",
            Some("webp") => "image/webp",
            _ => {
                return Err(ProviderError::other(
                    "Unsupported Antigravity image format.",
                ));
            }
        };
        let mut bytes = Vec::new();
        crate::open_local_file(request.cwd, path)
            .and_then(|file| file.take(remaining as u64 + 1).read_to_end(&mut bytes))
            .map_err(|_| ProviderError::other("Could not read an Antigravity image attachment."))?;
        remaining = remaining.checked_sub(bytes.len()).ok_or_else(|| {
            ProviderError::other("Antigravity image attachments exceed 32 MiB in total.")
        })?;
        prompt.push(json!({"type": "image", "mimeType": mime, "data": STANDARD.encode(bytes)}));
    }
    Ok(prompt)
}

struct Agent {
    requests: SyncSender<Value>,
    replies: Receiver<Result<Value, ProviderError>>,
    next_id: Cell<u64>,
}

fn with_agent<T>(
    mut command: Command,
    cancel: &AtomicBool,
    run: impl FnOnce(&Agent, &str) -> Result<T, ProviderError>,
) -> Result<T, ProviderError> {
    if cancelled(cancel) {
        return Err(ProviderError::cancelled());
    }
    let cwd = command
        .get_current_dir()
        .filter(|path| path.is_absolute())
        .and_then(protocol_path)
        .ok_or_else(|| ProviderError::other("Antigravity needs an absolute UTF-8 project path."))?
        .to_owned();
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut process = ManagedProcess::spawn(command).map_err(|error| {
        ProviderError::spawn("Could not start Antigravity CLI. Check the official installation.")
            .with_io_kind(error.kind())
    })?;
    let mut stdin = process.child.stdin.take().ok_or_else(wire_error)?;
    let stdout = process.child.stdout.take().ok_or_else(wire_error)?;
    thread::scope(move |scope| {
        let mut process = process;
        let (requests, outgoing) = mpsc::sync_channel::<Value>(16);
        let (incoming, replies) = mpsc::sync_channel(2);
        let write_failed = incoming.clone();
        scope.spawn(move || {
            for message in outgoing {
                let mut line = match serde_json::to_vec(&message) {
                    Ok(line) if line.len() <= FRAME_LIMIT => line,
                    _ => break,
                };
                line.push(b'\n');
                if stdin.write_all(&line).and_then(|()| stdin.flush()).is_err() {
                    break;
                }
            }
            let _ = write_failed.send(Err(wire_error()));
        });
        scope.spawn(move || {
            let mut stdout = BufReader::new(stdout);
            let mut frame = Vec::new();
            while let Ok(Frame::Line) = read_frame(&mut stdout, &mut frame, FRAME_LIMIT) {
                let message = serde_json::from_slice(&frame).map_err(|_| wire_error());
                let invalid = message.is_err();
                if incoming.send(message).is_err() || invalid {
                    return;
                }
            }
            let _ = incoming.send(Err(wire_error()));
        });
        let agent = Agent {
            requests,
            replies,
            next_id: Cell::new(1),
        };
        let result = run(&agent, &cwd);
        drop(agent);
        process.stop();
        result
    })
}

fn wire_error() -> ProviderError {
    ProviderError::protocol("The Antigravity CLI connection closed or sent an invalid ACP message.")
}

fn rpc_error(error: &Value) -> ProviderError {
    match error["code"].as_i64() {
        Some(-32000) => {
            ProviderError::auth_required("Sign in to Antigravity with your Google account.")
        }
        Some(-32002) => ProviderError::new(
            ProviderErrorKind::SessionMissing,
            "Antigravity could not find the saved session. Send again to continue with Refract’s saved conversation.",
        ),
        Some(code) => ProviderError::protocol(format!(
            "Antigravity CLI returned ACP error {code}. See the Antigravity CLI logs for details."
        )),
        None => wire_error(),
    }
}

impl Agent {
    fn send_with_timeout(
        &self,
        message: Value,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<(), ProviderError> {
        super::send_bounded(&self.requests, message, timeout, cancel, wire_error, || {
            ProviderError::timeout("Antigravity CLI input timed out.")
        })
    }

    fn send(&self, message: Value, cancel: &AtomicBool) -> Result<(), ProviderError> {
        self.send_with_timeout(message, RPC_TIMEOUT, Some(cancel))
    }

    fn start(
        &self,
        method: &str,
        params: Value,
        cancel: &AtomicBool,
    ) -> Result<u64, ProviderError> {
        let id = self.next_id.get();
        self.next_id.set(id + 1);
        self.send(
            json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params}),
            cancel,
        )?;
        Ok(id)
    }

    fn call(
        &self,
        method: &str,
        params: Value,
        cancel: &AtomicBool,
        timeout: Duration,
    ) -> Result<Value, ProviderError> {
        if cancelled(cancel) {
            return Err(ProviderError::cancelled());
        }
        let id = self.start(method, params, cancel)?;
        self.wait(
            id,
            cancel,
            TurnDeadline::new(timeout, timeout),
            None,
            |_, _| Ok(None),
        )
    }

    fn wait(
        &self,
        id: u64,
        cancel: &AtomicBool,
        mut deadline: TurnDeadline,
        session: Option<&str>,
        mut handle: impl FnMut(&str, &Value) -> Result<Option<Value>, ProviderError>,
    ) -> Result<Value, ProviderError> {
        let mut stopping = None;
        loop {
            if cancelled(cancel) && stopping.is_none() {
                let Some(session) = session else {
                    return Err(ProviderError::cancelled());
                };
                self.send_with_timeout(
                    json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session}}),
                    super::STOP_TIMEOUT,
                    None,
                )
                .map_err(|_| ProviderError::cancelled())?;
                stopping = Some(Instant::now());
            }
            let now = Instant::now();
            if let Some(started) = stopping {
                if now.duration_since(started) >= super::STOP_TIMEOUT {
                    return Err(ProviderError::cancelled());
                }
            } else if deadline.expired(now) {
                return Err(ProviderError::timeout("Antigravity CLI timed out."));
            }
            let message = match self.replies.recv_timeout(CANCEL_POLL) {
                Ok(message) => message,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => Err(wire_error()),
            };
            let message = message.map_err(|error| {
                if stopping.is_some() {
                    ProviderError::cancelled()
                } else {
                    error
                }
            })?;
            if message["jsonrpc"] != "2.0" {
                return Err(wire_error());
            }
            if let Some(method) = message["method"].as_str() {
                deadline.observe();
                let reply = handle(method, &message["params"])?;
                if let Some(request_id) = message.get("id") {
                    let mut response = json!({"jsonrpc": "2.0", "id": request_id});
                    if let Some(reply) = reply {
                        response["result"] = reply;
                    } else if method == "session/request_permission" {
                        response["result"] = permission_outcome(None);
                    } else {
                        response["error"] =
                            json!({"code": -32601, "message": "Method not supported"});
                    }
                    self.send(response, cancel).map_err(|error| {
                        if stopping.is_some() {
                            ProviderError::cancelled()
                        } else {
                            error
                        }
                    })?;
                }
            } else if message["id"] == id {
                if stopping.is_some() {
                    return Err(ProviderError::cancelled());
                }
                if let Some(error) = message.get("error") {
                    return Err(rpc_error(error));
                }
                return message.get("result").cloned().ok_or_else(wire_error);
            }
        }
    }

    fn initialize(&self, cancel: &AtomicBool) -> Result<Value, ProviderError> {
        let result = self.call("initialize", json!({
            "protocolVersion": 1,
            "clientCapabilities": {},
            "clientInfo": {"name":"refract","title":"Refract","version":include_str!("../../../VERSION").trim()}
        }), cancel, RPC_TIMEOUT)?;
        if result["protocolVersion"] != 1 {
            return Err(ProviderError::protocol(
                "Antigravity did not negotiate ACP version 1.",
            ));
        }
        Ok(result)
    }

    fn logout(&self, cancel: &AtomicBool) -> Result<(), ProviderError> {
        let init = self.initialize(cancel)?;
        if !init["agentCapabilities"]["auth"]["logout"].is_object() {
            return Err(ProviderError::other(
                "Run /logout in the Antigravity CLI to sign out, then reopen Settings.",
            ));
        }
        self.call("logout", json!({}), cancel, RPC_TIMEOUT)?;
        Ok(())
    }

    fn session(
        &self,
        method: &str,
        cwd: &str,
        id: Option<&str>,
        tools: Option<ToolConnection<'_>>,
        cancel: &AtomicBool,
    ) -> Result<Value, ProviderError> {
        let servers: Vec<_> = tools
            .into_iter()
            .map(|tools| {
                json!({
                    "type": "http", "name": "refract", "url": tools.url,
                    "headers": [{"name":"Authorization", "value":format!("Bearer {}", tools.token)}]
                })
            })
            .collect();
        let mut params = json!({"cwd":cwd,"mcpServers":servers});
        if let Some(id) = id {
            params["sessionId"] = json!(id);
        }
        self.call(method, params, cancel, RPC_TIMEOUT)
    }

    fn set_config(
        &self,
        session: &str,
        option: &ConfigOption,
        value: &str,
        cancel: &AtomicBool,
    ) -> Result<ConfigOptions, ProviderError> {
        let state = self.call(
            "session/set_config_option",
            json!({
                "sessionId":session, "configId":option.id, "value":value,
            }),
            cancel,
            RPC_TIMEOUT,
        )?;
        let updated = config_options(&state)?;
        if !updated
            .0
            .iter()
            .any(|setting| setting.id == option.id && setting.current_value == value)
        {
            return Err(ProviderError::protocol(
                "Antigravity did not apply the requested model or thinking level.",
            ));
        }
        Ok(updated)
    }

    fn select(
        &self,
        session: &str,
        config: ConfigOptions,
        category: &str,
        selected: &str,
        cancel: &AtomicBool,
    ) -> Result<ConfigOptions, ProviderError> {
        let option = config.select(category).filter(|option| {
            option.choices().any(|choice| choice.value == selected)
        }).ok_or_else(|| ProviderError::other(
            "The selected Antigravity model or thinking level is unavailable. Refresh the models.",
        ))?;
        if option.current_value == selected {
            return Ok(config);
        }
        self.set_config(session, option, selected, cancel)
    }

    fn prompt(
        &self,
        session: &str,
        prompt: Vec<Value>,
        title_only: bool,
        cancel: &AtomicBool,
        update: &mut dyn FnMut(CodexUpdate<'_>),
    ) -> Result<String, ProviderError> {
        if cancelled(cancel) {
            return Err(ProviderError::cancelled());
        }
        let id = self.start(
            "session/prompt",
            json!({"sessionId":session,"prompt":prompt}),
            cancel,
        )?;
        let mut text = String::new();
        let mut tool_calls = HashMap::new();
        let result = self.wait(
            id,
            cancel,
            TurnDeadline::default(),
            Some(session),
            |method, params| {
                if params["sessionId"] != session {
                    return Ok(None);
                }
                match method {
                    "session/update" => {
                        let event = &params["update"];
                        match event["sessionUpdate"].as_str() {
                            Some("agent_message_chunk") if event["content"]["type"] == "text" => {
                                if let Some(chunk) = event["content"]["text"].as_str() {
                                    if text.len() + chunk.len() > super::REPLY_LIMIT {
                                        return Err(ProviderError::protocol(
                                            "Antigravity response is too large.",
                                        ));
                                    }
                                    text.push_str(chunk);
                                }
                            }
                            Some("agent_thought_chunk") => {
                                update(CodexUpdate::Progress("Thinking…"))
                            }
                            Some("tool_call" | "tool_call_update") => {
                                if let Some(id) = event["toolCallId"].as_str() {
                                    if matches!(
                                        event["status"].as_str(),
                                        Some("completed" | "failed")
                                    ) {
                                        tool_calls.remove(id);
                                    } else if id.len() <= 256
                                        && (tool_calls.len() < 256 || tool_calls.contains_key(id))
                                    {
                                        tool_calls
                                            .entry(id.to_owned())
                                            .or_insert_with(ToolDetails::default)
                                            .merge(event);
                                    }
                                }
                                update(CodexUpdate::Progress("Using tools…"));
                            }
                            _ => {}
                        }
                    }
                    "session/request_permission" if !title_only && !cancelled(cancel) => {
                        let details = params["toolCall"]["toolCallId"]
                            .as_str()
                            .and_then(|id| tool_calls.get(id))
                            .cloned()
                            .unwrap_or_default();
                        return Ok(Some(request_permission(params, details, cancel, update)));
                    }
                    _ => {}
                }
                Ok(None)
            },
        )?;
        match result["stopReason"].as_str() {
            Some("cancelled") => Err(ProviderError::cancelled()),
            Some("refusal") if text.trim().is_empty() => {
                Err(ProviderError::other("Antigravity declined the request."))
            }
            Some(_) if !text.trim().is_empty() => Ok(text),
            _ => Err(ProviderError::protocol(
                "Antigravity ended the turn without a text reply.",
            )),
        }
    }
}

fn session_id(session: &Value) -> Result<&str, ProviderError> {
    session["sessionId"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or_else(wire_error)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConfigOption {
    id: String,
    category: Option<String>,
    current_value: String,
    options: Vec<ChoiceOrGroup>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ChoiceOrGroup {
    Choice(Choice),
    Group { options: Vec<Choice> },
}

#[derive(Deserialize)]
struct Choice {
    value: String,
    name: String,
    description: Option<String>,
}

impl ConfigOption {
    fn choices(&self) -> impl Iterator<Item = &Choice> {
        self.options.iter().flat_map(|entry| match entry {
            ChoiceOrGroup::Choice(choice) => std::slice::from_ref(choice),
            ChoiceOrGroup::Group { options } => options.as_slice(),
        })
    }
}

struct ConfigOptions(Vec<ConfigOption>);

impl ConfigOptions {
    fn select(&self, category: &str) -> Option<&ConfigOption> {
        self.0
            .iter()
            .find(|option| option.category.as_deref() == Some(category))
    }
}

fn config_options(result: &Value) -> Result<ConfigOptions, ProviderError> {
    let options = result["configOptions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|option| option["type"] == "select")
        .map(|option| serde_json::from_value(option.clone()).map_err(|_| wire_error()))
        .collect::<Result<_, _>>()?;
    Ok(ConfigOptions(options))
}

fn permission_outcome(option_id: Option<&str>) -> Value {
    match option_id {
        Some(id) => json!({"outcome":{"outcome":"selected","optionId":id}}),
        None => json!({"outcome":{"outcome":"cancelled"}}),
    }
}

#[derive(Clone, Default)]
struct ToolDetails {
    title: Option<String>,
    kind: Option<String>,
    input: Option<String>,
    locations: Option<String>,
    content: Option<Result<String, ()>>,
}

impl ToolDetails {
    fn merge(&mut self, update: &Value) {
        // One extra character marks details that cannot be shown completely.
        let limit = |text: &str| {
            text.chars()
                .take(PERMISSION_TEXT_LIMIT + 1)
                .collect::<String>()
        };
        if let Some(title) = update["title"].as_str() {
            self.title = Some(limit(title));
        }
        if let Some(kind) = update["kind"].as_str() {
            self.kind = Some(limit(kind));
        }
        if let Some(input) = update.get("rawInput").filter(|value| !value.is_null()) {
            self.input = Some(limit(&input.to_string()));
        }
        if let Some(locations) = update.get("locations").filter(|value| !value.is_null()) {
            self.locations = Some(limit(&locations.to_string()));
        }
        if let Some(content) = update.get("content").filter(|value| !value.is_null()) {
            self.content = Some(approval_content(content).ok_or(()));
        }
    }

    fn description(self) -> Option<String> {
        let title = self.title.filter(|title| !title.trim().is_empty())?;
        let content = self.content.transpose().ok()?;
        let description = [Some(title), self.kind, self.input, self.locations, content]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join("\n");
        (description.chars().count() <= PERMISSION_TEXT_LIMIT).then_some(description)
    }
}

fn approval_content(content: &Value) -> Option<String> {
    let mut output = String::new();
    for item in content.as_array()? {
        match (item["type"].as_str(), item["content"]["type"].as_str()) {
            (Some("diff"), _) => {
                let path = item["path"].as_str()?;
                let old = item["oldText"].as_str().unwrap_or_default();
                let new = item["newText"].as_str()?;
                if output.len() + path.len() + old.len() + new.len() > PERMISSION_TEXT_LIMIT {
                    return None;
                }
                output.push_str(&format!("\n{path}\nOriginal\n{old}\nProposed\n{new}\n"));
            }
            (Some("content"), Some("text")) => {
                let text = item["content"]["text"].as_str()?;
                if output.len() + text.len() > PERMISSION_TEXT_LIMIT {
                    return None;
                }
                output.push_str(text);
                output.push('\n');
            }
            _ => return None,
        }
    }
    Some(output)
}

fn request_permission(
    params: &Value,
    mut details: ToolDetails,
    cancel: &AtomicBool,
    update: &mut dyn FnMut(CodexUpdate<'_>),
) -> Value {
    details.merge(&params["toolCall"]);
    let options = params["options"].as_array().into_iter().flatten();
    let option = |kind: &str| {
        options
            .clone()
            .find(|option| option["kind"] == kind)
            .and_then(|option| option["optionId"].as_str())
    };
    let deny = option("reject_once");
    let Some(allow) = option("allow_once") else {
        return permission_outcome(deny);
    };
    let Some(description) = details.description() else {
        return permission_outcome(deny);
    };
    let (request, response) = PermissionRequest::new(description);
    update(CodexUpdate::Permission(request));
    let started = Instant::now();
    while !cancelled(cancel) && started.elapsed() < PERMISSION_TIMEOUT {
        match response.recv_timeout(CANCEL_POLL) {
            Ok(true) if !cancelled(cancel) => return permission_outcome(Some(allow)),
            Ok(true) => break,
            Ok(false) | Err(RecvTimeoutError::Disconnected) => return permission_outcome(deny),
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
    permission_outcome(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signs_out_only_when_the_cli_advertises_logout() {
        for supported in [false, true] {
            let (requests, outgoing) = mpsc::sync_channel(2);
            let (incoming, replies) = mpsc::sync_channel(2);
            let capabilities = if supported {
                json!({"auth": {"logout": {}}})
            } else {
                json!({})
            };
            incoming
                .send(Ok(json!({
                    "jsonrpc": "2.0", "id": 1,
                    "result": {"protocolVersion": 1, "agentCapabilities": capabilities}
                })))
                .unwrap();
            if supported {
                incoming
                    .send(Ok(json!({"jsonrpc": "2.0", "id": 2, "result": {}})))
                    .unwrap();
            }
            let agent = Agent {
                requests,
                replies,
                next_id: Cell::new(1),
            };

            assert_eq!(agent.logout(&AtomicBool::new(false)).is_ok(), supported);
            assert_eq!(outgoing.try_recv().unwrap()["method"], "initialize");
            if supported {
                assert_eq!(outgoing.try_recv().unwrap()["method"], "logout");
            }
            assert!(outgoing.try_recv().is_err());
        }
    }

    #[test]
    fn resumes_without_replaying_history_and_uses_the_advertised_permission_option() {
        let init = json!({
            "protocolVersion": 1,
            "agentCapabilities": {"loadSession": true, "mcpCapabilities": {"http": true}}
        });
        let loaded = json!({"configOptions":[
            {"id":"agent-model","category":"model","type":"select","currentValue":"default",
             "options":[{"group":"google","name":"Google","options":[
                {"value":"default","name":"Default"},{"value":"selected","name":"Selected"}
             ]}]}
        ]});
        let mut configured = loaded.clone();
        configured["configOptions"][0]["currentValue"] = json!("selected");
        configured["configOptions"]
            .as_array_mut()
            .unwrap()
            .push(json!({
                "id":"thinking","category":"thought_level","type":"select","currentValue":"low",
                "options":[{"value":"low","name":"Low"},{"value":"high","name":"High"}]
            }));
        let mut thinking_set = configured.clone();
        thinking_set["configOptions"][1]["currentValue"] = json!("high");
        let reply = |id, result| json!({"jsonrpc":"2.0","id":id,"result":result});
        let chunk = |text| {
            json!({
                "jsonrpc":"2.0","method":"session/update","params":{"sessionId":"saved-session",
                "update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":text}}}
            })
        };
        let messages = [
            reply(1, init),
            chunk("Old history"),
            reply(2, loaded),
            reply(3, configured),
            reply(4, thinking_set),
            json!({
                "jsonrpc":"2.0","method":"session/update","params":{"sessionId":"saved-session",
                    "update":{"sessionUpdate":"tool_call","toolCallId":"edit-1","title":"Edit project notes","kind":"edit"}}
            }),
            json!({
                "jsonrpc":"2.0","method":"session/update","params":{"sessionId":"saved-session",
                    "update":{"sessionUpdate":"tool_call_update","toolCallId":"edit-1","content":[
                        {"type":"diff","path":"/project/notes.tex","oldText":"Original text","newText":"Revised text"}
                    ]}}
            }),
            json!({
                "jsonrpc":"2.0","id":"permission-1","method":"session/request_permission",
                "params":{"sessionId":"saved-session","toolCall":{"toolCallId":"edit-1"},
                    "options":[{"optionId":"edit-once","kind":"allow_once"}]}
            }),
            chunk("Current "),
            chunk("response."),
            reply(5, json!({"stopReason":"end_turn"})),
        ];
        let (requests, outgoing) = mpsc::sync_channel(8);
        let (incoming, replies) = mpsc::sync_channel(messages.len());
        for message in messages {
            incoming.send(Ok(message)).unwrap();
        }
        let agent = Agent {
            requests,
            replies,
            next_id: Cell::new(1),
        };
        let cwd = std::env::current_dir().unwrap();
        let mut session = None;
        let reply = run_turn(
            &agent,
            protocol_path(&cwd).unwrap(),
            TurnRequest {
                cwd: &cwd,
                session_id: Some("saved-session"),
                prompt: "Continue",
                images: &[],
                model: Some("selected"),
                effort: Some("high"),
                fast_mode: None,
                developer_instructions: None,
                tools: Some(ToolConnection {
                    url: "http://127.0.0.1:1/mcp",
                    token: "fixture",
                }),
                title_only: false,
                steer_rx: None,
            },
            &AtomicBool::new(false),
            &mut |event| match event {
                CodexUpdate::Session(id) => session = Some(id.to_owned()),
                CodexUpdate::Progress(_) => {}
                CodexUpdate::SteerAcknowledged(_) | CodexUpdate::SteerDrain => {}
                CodexUpdate::Permission(request) => {
                    assert!(request.description.contains("/project/notes.tex"));
                    assert!(request.description.contains("Original text"));
                    assert!(request.description.contains("Revised text"));
                    request.respond(true);
                }
            },
        )
        .unwrap();
        assert_eq!(reply.session_id, session);
        assert_eq!(reply.text, "Current response.");
        let sent: Vec<_> = outgoing.try_iter().collect();
        assert_eq!(sent[1]["method"], "session/load");
        assert_eq!(sent[1]["params"]["sessionId"], "saved-session");
        assert_eq!(
            sent[1]["params"]["mcpServers"][0]["headers"][0]["value"],
            "Bearer fixture"
        );
        assert_eq!(sent[2]["params"]["configId"], "agent-model");
        assert_eq!(sent[2]["params"]["value"], "selected");
        assert_eq!(sent[3]["params"]["configId"], "thinking");
        assert_eq!(sent[3]["params"]["value"], "high");
        assert_eq!(sent[4]["method"], "session/prompt");
        assert_eq!(sent[5]["id"], "permission-1");
        assert_eq!(sent[5]["result"], permission_outcome(Some("edit-once")));
    }

    #[test]
    fn title_prompt_returns_text_without_granting_tool_permissions() {
        let messages = [
            json!({
                "jsonrpc": "2.0", "id": "permission", "method": "session/request_permission",
                "params": {
                    "sessionId": "title-session", "toolCall": {"title": "Run a command"},
                    "options": [{"optionId": "allow", "kind": "allow_once"}]
                }
            }),
            json!({
                "jsonrpc": "2.0", "method": "session/update",
                "params": {"sessionId": "title-session", "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "Review project notes"}
                }}
            }),
            json!({"jsonrpc": "2.0", "id": 1, "result": {"stopReason": "end_turn"}}),
        ];
        let (requests, outgoing) = mpsc::sync_channel(2);
        let (incoming, replies) = mpsc::sync_channel(messages.len());
        for message in messages {
            incoming.send(Ok(message)).unwrap();
        }
        let agent = Agent {
            requests,
            replies,
            next_id: Cell::new(1),
        };

        let title = agent
            .prompt(
                "title-session",
                vec![json!({"type": "text", "text": "Generate a title"})],
                true,
                &AtomicBool::new(false),
                &mut |_| panic!("title generation should not ask for permission"),
            )
            .unwrap();
        assert_eq!(title, "Review project notes");
        assert_eq!(outgoing.try_recv().unwrap()["method"], "session/prompt");
        assert_eq!(
            outgoing.try_recv().unwrap()["result"],
            permission_outcome(None)
        );
    }

    #[test]
    fn closed_permission_ui_does_not_grant_the_request() {
        let params = json!({"toolCall":{"title":"Run a command"},"options":[
            {"optionId":"yes","kind":"allow_once"},
            {"optionId":"no","kind":"reject_once"},
        ]});
        let answer = request_permission(
            &params,
            ToolDetails::default(),
            &AtomicBool::new(false),
            &mut |_| {},
        );
        assert_eq!(answer, permission_outcome(Some("no")));
    }

    #[test]
    fn send_waits_for_headroom_and_distinguishes_cancel_from_disconnect() {
        let (requests, outgoing) = mpsc::sync_channel(2);
        let (_, replies) = mpsc::sync_channel(1);
        let agent = Agent {
            requests,
            replies,
            next_id: Cell::new(1),
        };
        let drainer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            outgoing.into_iter().take(3).collect::<Vec<_>>()
        });
        let cancel = AtomicBool::new(false);
        for index in 1..=3 {
            agent
                .send(json!({"jsonrpc": "2.0", "id": index}), &cancel)
                .unwrap();
        }
        assert_eq!(drainer.join().unwrap().len(), 3);

        // Full + cancel returns Cancelled immediately rather than wire_error().
        let (requests, _outgoing) = mpsc::sync_channel(1);
        let (_, replies) = mpsc::sync_channel(1);
        let agent = Agent {
            requests,
            replies,
            next_id: Cell::new(1),
        };
        agent
            .send(json!({"id": 1}), &AtomicBool::new(false))
            .unwrap();
        let error = agent
            .send(json!({"id": 2}), &AtomicBool::new(true))
            .unwrap_err();
        assert_eq!(error.kind(), ProviderErrorKind::Cancelled);

        // Disconnected returns wire_error().
        let (requests, outgoing) = mpsc::sync_channel(1);
        drop(outgoing);
        let (_, replies) = mpsc::sync_channel(1);
        let agent = Agent {
            requests,
            replies,
            next_id: Cell::new(1),
        };
        let error = agent
            .send(json!({"id": 1}), &AtomicBool::new(false))
            .unwrap_err();
        assert_eq!(error.kind(), ProviderErrorKind::Protocol);
        assert_eq!(error.message(), wire_error().message());
    }

    #[test]
    fn image_attachment_extensions_match_any_case() {
        let folder = tempfile::tempdir().unwrap();
        let prompt_for = |name: &str| {
            let path = folder.path().join(name);
            std::fs::write(&path, b"image").unwrap();
            prompt_content(&TurnRequest {
                cwd: folder.path(),
                session_id: None,
                prompt: "Describe this image",
                images: &[path],
                model: None,
                effort: None,
                fast_mode: None,
                developer_instructions: None,
                tools: None,
                title_only: false,
                steer_rx: None,
            })
        };
        for (name, mime) in [
            ("Figure.PNG", "image/png"),
            ("IMG_001.JPG", "image/jpeg"),
            ("Photo.JPEG", "image/jpeg"),
            ("Scan.WEBP", "image/webp"),
        ] {
            let prompt = prompt_for(name).unwrap();
            assert_eq!(prompt[1]["type"], "image", "{name}");
            assert_eq!(prompt[1]["mimeType"], mime, "{name}");
        }
        for name in ["Sketch.BMP", "Notes.TXT"] {
            let error = prompt_for(name).unwrap_err();
            assert_eq!(
                error.message(),
                "Unsupported Antigravity image format.",
                "{name}"
            );
        }
    }

    #[test]
    #[ignore = "requires REFRACT_TEST_AGY pointing to the official CLI"]
    fn official_cli_requests_authentication_in_an_isolated_profile() {
        let cli = std::env::var_os("REFRACT_TEST_AGY").unwrap();
        let profile = tempfile::tempdir().unwrap();
        let mut command = Command::new(cli);
        command
            .current_dir(profile.path())
            .args(["acp", "--process-per-session"]);
        for variable in [
            "HOME",
            "USERPROFILE",
            "APPDATA",
            "LOCALAPPDATA",
            "XDG_CONFIG_HOME",
        ] {
            command.env(variable, profile.path());
        }
        for variable in ["GEMINI_API_KEY", "GOOGLE_API_KEY", "AGY_ADC_AUTH"] {
            command.env_remove(variable);
        }
        let result = with_agent(command, &AtomicBool::new(false), |agent, cwd| {
            let cancel = AtomicBool::new(false);
            let init = agent.initialize(&cancel)?;
            assert!(
                init["authMethods"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|method| method["id"] == GOOGLE_SIGN_IN)
            );
            agent.session("session/new", cwd, None, None, &cancel)
        });
        assert!(result.unwrap_err().is_auth_required());
    }
}
