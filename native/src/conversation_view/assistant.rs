use super::{
    ConversationPane, Library, Palette, WriteLane, chat_button_base,
    models::{CHECKING_MODELS, ModelSelection},
};
use gpui::{App, Context, FocusHandle, TestSupportExt as _, Window, div, prelude::*, px, rgb, svg};
use gpui_component::{Sizable, button::Button, tooltip::Tooltip};
use refract_native::{
    Project, ProjectEntry,
    assistant_launch::{
        AntigravityCli, CodexCli, OpenCodeCli, discover_antigravity_cli, discover_codex_cli,
        discover_opencode_cli,
    },
    assistant_preferences::AssistantConnection,
    assistant_protocol::ToolConnection,
    assistant_runtime::{
        AssistantProvider, CodexUpdate, CodexWarmSession, TurnRequest, WarmAssistantPool,
        antigravity::PermissionRequest,
    },
    assistant_tools::{AssistantToolServer, AssistantTools, claims_successful_build},
    codex_connection::CodexMode,
    conversation::{
        Attachment, Conversation, ConversationDraft, ConversationId, Message, Provider, StartTurn,
        begin_conversation_turn,
    },
    project_tree,
    provider_error::{ProviderError, ProviderErrorKind, append_provider_diagnostic},
    versions::{Version, list_versions, snapshot_project},
};
use std::{
    io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

#[derive(Clone)]
pub(super) enum InstalledProvider {
    Codex(CodexCli),
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    CodexAccount(Arc<refract_native::codex_account::CodexAccount>),
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    CodexAccount,
    OpenCode(OpenCodeCli),
    Antigravity(AntigravityCli),
}

// Built once per turn and consumed immediately; boxing the Codex variant
// would churn every provider call site for a 224-byte transient.
#[allow(clippy::large_enum_variant)]
pub(super) enum PreparedProvider<'a> {
    Codex(&'a CodexCli),
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    Account(refract_native::codex_account::CodexConnection),
    OpenCode(&'a OpenCodeCli),
    Antigravity(&'a AntigravityCli),
}

impl PreparedProvider<'_> {
    pub(super) fn runtime(&self) -> &dyn AssistantProvider {
        match self {
            Self::Codex(cli) => *cli,
            #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
            Self::Account(connection) => connection,
            Self::OpenCode(cli) => *cli,
            Self::Antigravity(cli) => *cli,
        }
    }
}

impl InstalledProvider {
    pub(super) fn kind(&self) -> Provider {
        match self {
            Self::Codex(_) => Provider::Codex,
            #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
            Self::CodexAccount(_) => Provider::Codex,
            #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
            Self::CodexAccount => Provider::Codex,
            Self::OpenCode(_) => Provider::OpenCode,
            Self::Antigravity(_) => Provider::Antigravity,
        }
    }

    pub(super) fn mode(&self) -> AssistantConnection {
        match self {
            Self::Codex(_) => AssistantConnection::CodexCli,
            #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
            Self::CodexAccount(_) => AssistantConnection::CodexAccount,
            #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
            Self::CodexAccount => AssistantConnection::CodexAccount,
            Self::OpenCode(_) => AssistantConnection::OpenCode,
            Self::Antigravity(_) => AssistantConnection::Antigravity,
        }
    }

    pub(super) fn available_for_new_chat(&self) -> bool {
        match self {
            #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
            Self::CodexAccount(account) => account
                .status()
                .is_ok_and(|status| status.installed && status.signed_in),
            #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
            Self::CodexAccount => false,
            Self::Codex(_) | Self::OpenCode(_) | Self::Antigravity(_) => true,
        }
    }

    pub(super) fn prepare(
        &self,
        cancel: &AtomicBool,
    ) -> Result<PreparedProvider<'_>, ProviderError> {
        #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
        let _ = cancel;
        match self {
            Self::Codex(cli) => Ok(PreparedProvider::Codex(cli)),
            #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
            Self::CodexAccount(account) => account
                .connection(cancel)
                .map(PreparedProvider::Account)
                .map_err(ProviderError::from_setup_io),
            #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
            Self::CodexAccount => Err(ProviderError::auth_required(
                refract_native::managed_codex::UNSUPPORTED_PLATFORM,
            )),
            Self::OpenCode(cli) => Ok(PreparedProvider::OpenCode(cli)),
            Self::Antigravity(cli) => Ok(PreparedProvider::Antigravity(cli)),
        }
    }
}

pub(super) fn installed_providers(
    profile: &Path,
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))] account: Arc<
        refract_native::codex_account::CodexAccount,
    >,
) -> Vec<InstalledProvider> {
    let mut providers = Vec::new();
    match CodexMode::load(profile) {
        CodexMode::Account => {
            #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
            providers.push(InstalledProvider::CodexAccount(account));
            #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
            providers.push(InstalledProvider::CodexAccount);
        }
        CodexMode::Cli => {
            if let Ok(cli) = discover_codex_cli() {
                providers.push(InstalledProvider::Codex(cli));
            }
        }
    }
    if let Ok(cli) = discover_opencode_cli() {
        let opencode = InstalledProvider::OpenCode(cli);
        if providers
            .first()
            .is_some_and(|provider| !provider.available_for_new_chat())
        {
            providers.insert(0, opencode);
        } else {
            providers.push(opencode);
        }
    }
    if let Ok(cli) = discover_antigravity_cli() {
        providers.push(InstalledProvider::Antigravity(cli));
    }
    providers
}

pub(super) struct RunningTurn {
    cancel: Arc<AtomicBool>,
    progress: &'static str,
    stop_focus: FocusHandle,
    permission: Option<PermissionRequest>,
    pub(super) pending: Option<PendingPrompt>,
    /// Turn start on the background executor's clock; drives the status
    /// pill's breathing dots deterministically (never wall-clock elapsed).
    started_at: Instant,
}

#[derive(Clone)]
pub(super) struct PendingPrompt {
    text: String,
    attachments: Vec<Attachment>,
}

impl RunningTurn {
    pub(super) fn pending_permission(&self) -> Option<&PermissionRequest> {
        self.permission
            .as_ref()
            .filter(|_| !self.cancel.load(Ordering::Acquire))
    }

    pub(super) fn pending_message(&self) -> Option<Message> {
        self.pending.clone().map(PendingPrompt::into_message)
    }

    fn status(&self) -> &'static str {
        if self.cancel.load(Ordering::Acquire) {
            "Stopping…"
        } else {
            self.progress
        }
    }
}

/// Breathing-wave opacities for the status pill's three dots plus the
/// label pulse, parameterized purely by elapsed executor time so tests
/// can advance the deterministic clock. Reduced motion (and the idle
/// state, where the pill is not painted) keeps everything static.
fn status_pulse(elapsed_secs: f32, animate: bool) -> ([f32; 3], f32) {
    if !animate {
        return ([0.75; 3], 1.);
    }
    let dots = [0, 1, 2].map(|index| {
        let t = elapsed_secs * 1.6 + index as f32 * 0.45;
        0.35 + 0.65 * (0.5 + 0.5 * t.sin())
    });
    (dots, 0.8 + 0.2 * (elapsed_secs * 1.6).sin())
}

impl PendingPrompt {
    fn into_message(self) -> Message {
        Message::User {
            text: self.text,
            attachments: Some(self.attachments),
        }
    }

    pub(super) fn prepend_to(self, draft: &mut ConversationDraft) {
        draft.text = if draft.text.is_empty() {
            self.text
        } else {
            format!("{}\n\n{}", self.text, draft.text)
        };
        let mut attachments = self.attachments;
        attachments.append(&mut draft.attachments);
        draft.attachments = attachments;
    }
}

fn check_turn_cancellation(cancel: &AtomicBool) -> io::Result<()> {
    if cancel.load(Ordering::Acquire) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "Message stopped before sending.",
        ));
    }
    Ok(())
}

enum TurnNotice {
    Saved,
    Progress(&'static str),
    Permission(PermissionRequest),
    ReloadAntigravityModels,
}

struct TurnWork {
    projects: PathBuf,
    project: Project,
    id: ConversationId,
    provider: InstalledProvider,
    model_selection: ModelSelection,
    prompt: PendingPrompt,
    pool: Arc<WarmAssistantPool<CodexWarmSession>>,
    tool_server: Arc<AssistantToolServer>,
}

struct CompletedTurn {
    history: io::Result<Conversation>,
    /// Reply text kept so it can still be shown when saving history fails.
    reply_text: Option<String>,
    tree: io::Result<Vec<ProjectEntry>>,
    versions: io::Result<Vec<Version>>,
    checkpoint_error: Option<io::Error>,
    project: Project,
}

fn run_turn(
    work: TurnWork,
    cancel: &Arc<AtomicBool>,
    notices: async_channel::Sender<TurnNotice>,
) -> io::Result<CompletedTurn> {
    check_turn_cancellation(cancel)?;
    let prepared = work
        .provider
        .prepare(cancel)
        .map_err(ProviderError::into_io_error)?;
    check_turn_cancellation(cancel)?;
    let runtime = prepared.runtime();
    let account_key = runtime.account_key();
    snapshot_project(&work.projects, &work.project)?;
    check_turn_cancellation(cancel)?;
    let tools = AssistantTools::new(
        work.projects.clone(),
        work.project.clone(),
        work.id.clone(),
        cancel.clone(),
    );
    let engine_instructions = tools.engine_instructions();
    let instructions = tools.instructions();
    let successful_build = tools.build_status();
    // Install this turn on the warm tool server with a fresh token. The
    // server stays bound for the next turn, but `end_turn` below clears
    // the credential and tools whatever path the turn takes, so requests
    // between turns are rejected.
    let token = work.tool_server.begin_turn(tools)?;
    let result = run_turn_active(
        &work,
        runtime,
        account_key,
        &engine_instructions,
        &instructions,
        &successful_build,
        &token,
        cancel,
        notices,
    );
    let project = work
        .tool_server
        .end_turn()
        .unwrap_or_else(|| work.project.clone());
    let finished = result?;
    // The tool credential was revoked by `end_turn` above, before these
    // final reads: no late tool call can modify the project mid-scan.
    let tree = project_tree(&work.projects, &project);
    let versions = snapshot_project(&work.projects, &project)
        .and_then(|_| list_versions(&work.projects, &project));
    Ok(CompletedTurn {
        history: finished.history,
        reply_text: finished.reply_text,
        tree,
        versions,
        checkpoint_error: finished.checkpoint_error,
        project,
    })
}

/// The provider-facing part of a turn, before the tool turn is ended and
/// the project tree/versions are collected (see `run_turn`).
struct FinishedTurn {
    history: io::Result<Conversation>,
    reply_text: Option<String>,
    checkpoint_error: Option<io::Error>,
}

#[allow(clippy::too_many_arguments)]
fn run_turn_active(
    work: &TurnWork,
    runtime: &dyn AssistantProvider,
    account_key: Option<&str>,
    engine_instructions: &str,
    instructions: &str,
    successful_build: &Arc<AtomicBool>,
    token: &str,
    cancel: &Arc<AtomicBool>,
    notices: async_channel::Sender<TurnNotice>,
) -> io::Result<FinishedTurn> {
    check_turn_cancellation(cancel)?;
    let (mut turn, context) = begin_conversation_turn(
        &work.projects,
        &work.project,
        &work.id,
        StartTurn {
            provider: work.provider.kind(),
            prompt: &work.prompt.text,
            attachments: &work.prompt.attachments,
            codex_account: account_key,
            build_instructions: Some(instructions),
        },
    )?;
    let _ = notices.try_send(TurnNotice::Saved);
    let profile = work.projects.parent().map(Path::to_path_buf);
    let provider_name = work.provider.kind().as_str();
    let mut checkpoint_error = None;
    let mut checkpointed_session: Option<String> = None;
    let mut update = |update: CodexUpdate<'_>| match update {
        CodexUpdate::Session(session) => {
            checkpointed_session = Some(session.to_owned());
            checkpoint_error = turn.checkpoint_session(session).err();
        }
        CodexUpdate::Progress(progress) => {
            let _ = notices.try_send(TurnNotice::Progress(progress));
        }
        CodexUpdate::Permission(request) => {
            let _ = notices.send_blocking(TurnNotice::Permission(request));
        }
    };
    let mut execute = |prompt: &str, session_id: Option<&str>, images: &[PathBuf]| match runtime
        .run_turn_warm(
            &work.pool,
            TurnRequest {
                cwd: &context.workspace,
                session_id,
                prompt,
                images,
                model: Some(work.model_selection.model.as_str()),
                effort: work.model_selection.effort.as_deref(),
                fast_mode: work.model_selection.fast_mode,
                developer_instructions: Some(engine_instructions),
                tools: Some(ToolConnection {
                    url: work.tool_server.url(),
                    token,
                }),
                title_only: false,
            },
            cancel,
            &mut update,
        ) {
        Ok(reply) => (Ok(reply.text), reply.session_id),
        Err(error) => {
            if error.diagnostics().is_some()
                && let Some(profile) = &profile
            {
                let _ = append_provider_diagnostic(profile, provider_name, &error);
            }
            let session = error.session_id().map(str::to_owned);
            (Err(error), session)
        }
    };
    let (mut result, mut session) = execute(
        &context.prompt,
        context.session_id.as_deref(),
        &context.images,
    );
    let unverified_claim = |result: &Result<String, ProviderError>| {
        !successful_build.load(Ordering::Acquire)
            && result.as_deref().is_ok_and(claims_successful_build)
    };
    if work.provider.mode() == AssistantConnection::CodexCli
        && !cancel.load(Ordering::Acquire)
        && unverified_claim(&result)
    {
        if let Some(reference) = session.as_deref() {
            let (corrected, updated_session) = execute(
                "Refract recorded no successful build for this turn. If the user requested compilation, call the Refract build tool and report its actual result. Otherwise correct the claim without building.",
                Some(reference),
                &[],
            );
            result = corrected;
            if updated_session.is_some() {
                session = updated_session;
            }
        }
        if unverified_claim(&result) {
            result = Ok("I couldn’t verify a successful Refract build for this turn.".into());
        }
    }
    if work.provider.kind() == Provider::Antigravity
        && result.as_ref().is_err_and(ProviderError::is_auth_required)
    {
        let _ = notices.send_blocking(TurnNotice::ReloadAntigravityModels);
    }
    if result
        .as_ref()
        .is_err_and(|error| error.kind() == ProviderErrorKind::SessionMissing)
    {
        turn.clear_session();
        session = None;
    }
    // Only the history-safe message is persisted; diagnostics were logged
    // above and never reach the chat file.
    let reply_text = result.as_ref().ok().cloned();
    let history_message = result.as_ref().map_err(|error| error.history_message());
    let history = turn.finish(
        history_message
            .as_ref()
            .map(|text| text.as_str())
            .map_err(String::as_str),
        session.as_deref(),
    );
    // A checkpoint failure is superseded when finish() saved the same
    // session; otherwise it is reported alongside any history failure.
    let checkpoint_error = checkpoint_error
        .filter(|_| history.is_err() || session.as_deref() != checkpointed_session.as_deref());
    Ok(FinishedTurn {
        history,
        reply_text,
        checkpoint_error,
    })
}

impl ConversationPane {
    fn cancel_turn(&mut self, cx: &mut Context<Self>) {
        let Some(assistant) = &self.running else {
            return;
        };
        let first_stop = !assistant.cancel.swap(true, Ordering::AcqRel);
        // Invalidate on every explicit stop while the turn is tracked, not
        // just the first flag flip: cancellation during preparation may
        // never reach the pool, checking back in can race the flag, and
        // `end_turn` sets the same flag during finalization — a stop then
        // must still tear a just-checked-in process down.
        if let Some(owner) = &self.owner {
            let _ = owner.update(cx, |library, _| library.invalidate_warm_process());
        }
        if first_stop {
            cx.notify();
        }
    }
}

impl Library {
    pub(crate) fn cancel_project_turn(&mut self, cx: &mut Context<Self>) {
        if let Some(selection) = &self.selection {
            let running = selection.conversation.update(cx, |pane, cx| {
                if let Some(turn) = &pane.running {
                    turn.cancel.store(true, Ordering::Release);
                    cx.notify();
                    true
                } else {
                    false
                }
            });
            if running {
                self.invalidate_warm_process();
            }
        }
    }

    /// Tear the warm provider process down immediately (provider/mode
    /// change, account sign-out/in, Stop). The tool server stays bound;
    /// its per-turn credential is already revoked between turns.
    pub(crate) fn invalidate_warm_process(&self) {
        self.warm_pool.invalidate();
    }

    /// Tear the warm assistant process and its tool server down
    /// immediately: no session crosses a project boundary, and a session
    /// still checked out by a running turn is discarded on its check-in.
    pub(crate) fn discard_warm_assistant(&mut self) {
        self.invalidate_warm_process();
        if let Some(server) = self.warm_tool_server.take() {
            server.discard();
        }
    }

    pub(super) fn send_assistant_turn(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy(WriteLane::PROJECT_IDLE) || self.has_pending_navigation() {
            return;
        }
        let has_edits = self.has_unsaved_changes(&super::super::Navigation::Projects, cx);
        let Some(selection) = &self.selection else {
            return;
        };
        let pane_entity = selection.conversation.clone();
        let pane = pane_entity.read(cx);
        let Some(provider) = pane.selected_provider().cloned() else {
            return;
        };
        let Some(input) = pane
            .composer
            .as_ref()
            .map(|composer| composer.input.clone())
        else {
            return;
        };
        let Some(model_selection) = pane
            .models
            .get(&provider.kind())
            .and_then(|picker| picker.read(cx).selection())
        else {
            return;
        };
        let prompt = input.read(cx).value().to_string();
        if prompt.trim().is_empty() || pane.load_task.is_some() {
            return;
        }
        let projects = self.projects_dir.clone();
        let project = selection.project.clone();
        let id = pane.active.clone();
        if has_edits {
            self.save_active_file(window, cx);
            pane_entity.update(cx, |pane, cx| {
                pane.error = Some("Save pending source changes before sending.".into());
                cx.notify();
            });
            cx.notify();
            return;
        }
        let sequence = self.project_open_sequence;
        // Lazily bind the one tool server for this project's warm session;
        // it stays bound across turns and is discarded on project switch.
        let tool_server = match &self.warm_tool_server {
            Some(server) => server.clone(),
            None => match AssistantToolServer::start() {
                Ok(server) => {
                    let server = Arc::new(server);
                    self.warm_tool_server = Some(server.clone());
                    server
                }
                Err(error) => {
                    pane_entity.update(cx, |pane, cx| {
                        pane.error = Some(format!("Couldn’t start assistant tools. {error}"));
                        cx.notify();
                    });
                    cx.notify();
                    return;
                }
            },
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let (notify, events) = async_channel::bounded(8);
        let background_cancel = cancel.clone();
        let prompt_text = prompt.clone();
        let pending = pane_entity.update(cx, |pane, cx| {
            let Some(composer) = &mut pane.composer else {
                return None;
            };
            let pending = PendingPrompt {
                text: prompt_text,
                attachments: std::mem::take(&mut composer.attachments),
            };
            composer.sync_attachment_focus(cx);
            pane.error = None;
            pane.announcement = None;
            if let Some(history) = &pane.history {
                pane.prompt_anchor
                    .set(Some((history.messages.len(), false)));
                pane.arriving_message.set(
                    (!cx.reduce_motion())
                        .then(|| (history.messages.len(), cx.background_executor().now())),
                );
            }
            pane.running = Some(RunningTurn {
                cancel: cancel.clone(),
                progress: "Preparing…",
                stop_focus: cx.focus_handle(),
                permission: None,
                pending: Some(pending.clone()),
                started_at: cx.background_executor().now(),
            });
            composer
                .input
                .update(cx, |input, cx| input.set_value("", window, cx));
            composer.focus(window, cx);
            composer.dirty = true;
            cx.notify();
            Some(pending)
        });
        let Some(pending) = pending else {
            return;
        };
        let work = TurnWork {
            projects,
            project,
            id,
            provider,
            model_selection,
            prompt: pending.clone(),
            pool: self.warm_pool.clone(),
            tool_server,
        };
        self.flush_chat_draft(cx);
        let run = cx
            .background_executor()
            .spawn(async move { run_turn(work, &background_cancel, notify) });
        self.entry_write_task = Some(cx.spawn_in(window, async move |library, cx| {
            while let Ok(notice) = events.recv().await {
                let _ = library.update_in(cx, |library, _, cx| {
                    if library.project_open_sequence != sequence {
                        return;
                    }
                    let Some(selection) = &library.selection else {
                        return;
                    };
                    let pane_entity = selection.conversation.clone();
                    // Streaming notices land on the pane entity only: the
                    // Library (and its whole window render) is not notified.
                    match notice {
                        TurnNotice::Saved => {
                            let saved = pane_entity.update(cx, |pane, cx| {
                                if let Some(sent) =
                                    pane.running.as_mut().and_then(|turn| turn.pending.take())
                                {
                                    if let Some(history) = &mut pane.history {
                                        history.messages.push(sent.into_message());
                                    }
                                    if let Some(composer) = &mut pane.composer {
                                        composer.dirty = true;
                                    }
                                    cx.notify();
                                    true
                                } else {
                                    false
                                }
                            });
                            if saved {
                                library.flush_chat_draft(cx);
                                if pane_entity.read(cx).sidebar_open {
                                    library.refresh_conversation_list(cx);
                                }
                            }
                        }
                        TurnNotice::Progress(progress) => {
                            pane_entity.update(cx, |pane, cx| {
                                if let Some(running) = &mut pane.running {
                                    running.progress = progress;
                                    running.permission = None;
                                }
                                cx.notify();
                            });
                        }
                        TurnNotice::Permission(request) => {
                            pane_entity.update(cx, |pane, cx| {
                                if let Some(running) = &mut pane.running {
                                    running.permission = Some(request);
                                }
                                cx.notify();
                            });
                        }
                        TurnNotice::ReloadAntigravityModels => {
                            if let Some(picker) = pane_entity
                                .read(cx)
                                .models
                                .get(&Provider::Antigravity)
                                .cloned()
                            {
                                picker.update(cx, |picker, cx| picker.load(cx));
                            }
                        }
                    }
                });
            }
            let result = run.await;
            let _ = library.update_in(cx, |library, window, cx| {
                library.entry_write_task = None;
                if library.project_open_sequence == sequence {
                    library.complete_assistant_turn(result, window, cx);
                }
                library.start_next_save(window, cx);
                if library.snapshot_timer.is_none() {
                    library.start_snapshot(window, cx);
                }
                library.resume_navigation(window, cx);
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn complete_assistant_turn(
        &mut self,
        result: io::Result<CompletedTurn>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(selection) = &mut self.selection else {
            return;
        };
        let pane_entity = selection.conversation.clone();
        let mut running = pane_entity.update(cx, |pane, cx| {
            let running = pane.running.take();
            if running
                .as_ref()
                .is_some_and(|turn| turn.stop_focus.is_focused(window))
                && let Some(composer) = &pane.composer
            {
                composer.focus(window, cx);
            }
            cx.notify();
            running
        });
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                pane_entity.update(cx, |pane, cx| {
                    let pending = running.as_mut().and_then(|turn| turn.pending.take());
                    let stopped = pending.is_some()
                        && running
                            .as_ref()
                            .is_some_and(|turn| turn.cancel.load(Ordering::Acquire));
                    if pending.is_some() {
                        pane.prompt_anchor.set(None);
                        pane.arriving_message.set(None);
                    }
                    if stopped {
                        pane.announcement = Some(
                            "Message stopped before sending. The composer contains your recovered draft.",
                        );
                    }
                    if let Some(pending) = pending
                        && let Some(composer) = &mut pane.composer
                    {
                        let mut draft = composer.draft(pane.provider, cx);
                        pending.prepend_to(&mut draft);
                        composer
                            .input
                            .update(cx, |input, cx| input.set_value(draft.text, window, cx));
                        composer.attachments = draft.attachments;
                        composer.sync_attachment_focus(cx);
                        composer.dirty = true;
                    }
                    pane.error = Some(if stopped {
                        "Message stopped before sending.".into()
                    } else {
                        format!("Couldn’t send message. {error}")
                    });
                    cx.notify();
                });
                self.flush_chat_draft(cx);
                return;
            }
        };
        let CompletedTurn {
            history: new_history,
            reply_text,
            tree,
            versions,
            checkpoint_error,
            project,
        } = result;
        let (title_id, refresh_chats) = pane_entity.update(cx, |pane, cx| {
            let mut title_needed = false;
            let mut save_errors: Vec<String> = Vec::new();
            match new_history {
                Ok(history) => {
                    let reply = history.messages.len().checked_sub(1).filter(|&last| {
                        pane.history
                            .as_ref()
                            .is_none_or(|current| last >= current.messages.len())
                            && matches!(
                                history.messages[last],
                                Message::Assistant { .. } | Message::Error { .. }
                            )
                    });
                    if matches!(history.messages.last(), Some(Message::Assistant { .. })) {
                        pane.announcement = Some("Assistant response ready.");
                        title_needed = history.title.as_deref().is_none_or(str::is_empty);
                    }
                    pane.show_history(history);
                    if !cx.reduce_motion() {
                        pane.arriving_message
                            .set(reply.map(|index| (index, cx.background_executor().now())));
                    }
                }
                Err(error) => {
                    save_errors.push(format!("Couldn’t save the conversation. {error}"));
                    // Keep the reply visible even though history did not save.
                    if let Some(text) = &reply_text
                        && let Some(history) = &mut pane.history
                    {
                        history
                            .messages
                            .push(Message::Assistant { text: text.clone() });
                    }
                }
            }
            if let Some(error) = checkpoint_error {
                save_errors.push(format!("Couldn’t save the assistant session. {error}"));
            }
            if !save_errors.is_empty() {
                pane.error = Some(save_errors.join(" "));
            }
            let title_id = title_needed.then(|| pane.active.clone());
            let refresh_chats = pane.sidebar_open;
            cx.notify();
            (title_id, refresh_chats)
        });
        selection.set_tree(tree, cx);
        selection.versions = Some(versions);
        selection.project = project;
        selection.build.invalidate(cx);
        for tab in &mut selection.tabs {
            tab.editor = None;
        }
        let file = selection.file.clone();
        if let Some(file) = file {
            self.open_file(file, window, cx);
        }
        if refresh_chats {
            self.refresh_conversation_list(cx);
        }
        if let Some(id) = title_id {
            self.generate_chat_title(id, true, window, cx);
        }
        self.refresh_file_thumbnails(window, cx);
    }
}

impl ConversationPane {
    pub(super) fn assistant_controls(
        &self,
        can_send: bool,
        palette: Palette,
        cx: &Context<Self>,
        write_busy: bool,
    ) -> impl IntoElement {
        let provider = self.selected_provider();
        let actions = div()
            .flex()
            .items_center()
            .gap(px(6.))
            .child(self.model_picker_button(palette, cx));
        if let Some(running) = &self.running {
            let stopping = running.cancel.load(Ordering::Acquire);
            actions.child(
                chat_button_base("stop-chat", palette, cx, |pane, _, cx| pane.cancel_turn(cx))
                    .aria_label(if stopping { "Stopping…" } else { "Stop" })
                    .track_focus(&running.stop_focus)
                    .bg(rgb(palette.error))
                    .when(!stopping, |button| {
                        button.hover(move |style| style.bg(rgb(palette.error).opacity(0.85)))
                    })
                    .size(px(28.))
                    .rounded(px(8.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .when(stopping, |button| button.cursor_default().opacity(0.5))
                    .tooltip(move |window, cx| {
                        Tooltip::new(if stopping {
                            "Stopping…"
                        } else {
                            "Stop response"
                        })
                        .build(window, cx)
                    })
                    .child(div().size(px(10.)).rounded(px(2.)).bg(gpui::white())),
            )
        } else {
            let model_issue =
                provider.and_then(|provider| match self.models.get(&provider.kind()) {
                    Some(picker) => picker.read(cx).send_issue(),
                    None => Some(CHECKING_MODELS),
                });
            let enabled = can_send
                && provider.is_some()
                && self.load_task.is_none()
                && model_issue.is_none()
                && !write_busy;
            actions.child(
                chat_button_base("send", palette, cx, move |pane, window, cx| {
                    if enabled && let Some(owner) = pane.owner.clone() {
                        window.defer(cx, move |window, app| {
                            let _ = owner
                                .update(app, |library, cx| library.send_assistant_turn(window, cx));
                        });
                    }
                })
                .aria_label("Send")
                .bg(rgb(if enabled {
                    palette.accent
                } else {
                    palette.selection
                }))
                .when(enabled, |button| {
                    button.hover(move |style| style.bg(rgb(palette.accent_hover)))
                })
                .size(px(28.))
                .rounded(px(8.))
                .flex()
                .items_center()
                .justify_center()
                .tab_stop(enabled)
                .when(!enabled, |button| button.cursor_default())
                .tooltip(move |window, cx| {
                    Tooltip::new(model_issue.unwrap_or("Send")).build(window, cx)
                })
                .child(
                    svg()
                        .path("refract/send.svg")
                        .size(px(16.))
                        .text_color(if enabled {
                            gpui::white()
                        } else {
                            rgb(palette.muted).into()
                        }),
                ),
            )
        }
    }
}

impl ConversationPane {
    pub(super) fn assistant_permission(
        &self,
        palette: Palette,
        cx: &Context<Self>,
    ) -> Option<impl IntoElement> {
        let request = self
            .running
            .as_ref()
            .and_then(RunningTurn::pending_permission)?;
        let request_id = request.id;
        Some(
            div()
                .id("antigravity-permission")
                .debug_selector(|| "antigravity-permission".into())
                .test_support()
                .w_full()
                .min_h(px(54.))
                .flex()
                .flex_col()
                .flex_shrink_1()
                .rounded(px(6.))
                .border_1()
                .border_color(rgb(palette.border))
                .mx(px(16.))
                .mb(px(8.))
                .p_1()
                .child(
                    div()
                        .id("antigravity-permission-details")
                        .min_h(px(16.))
                        .max_h(px(100.))
                        .flex_shrink_1()
                        .overflow_y_scroll()
                        .text_color(rgb(palette.text))
                        .child(request.description.clone()),
                )
                .child(
                    div()
                        .id("antigravity-permission-actions")
                        .debug_selector(|| "antigravity-permission-actions".into())
                        .test_support()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .truncate()
                                .child("Antigravity requests permission"),
                        )
                        .children(
                            [
                                ("deny-antigravity-action", "Deny", false),
                                ("allow-antigravity-action", "Allow once", true),
                            ]
                            .map(|(id, label, allow)| {
                                Button::new(id).small().outline().label(label).on_click(
                                    cx.listener(move |pane, _, _, cx| {
                                        if let Some(request) = pane
                                            .running
                                            .as_mut()
                                            .filter(|turn| !turn.cancel.load(Ordering::Acquire))
                                            .filter(|turn| {
                                                turn.permission
                                                    .as_ref()
                                                    .is_some_and(|pending| pending.id == request_id)
                                            })
                                            .and_then(|turn| turn.permission.take())
                                        {
                                            request.respond(allow);
                                            cx.notify();
                                        }
                                    }),
                                )
                            }),
                        ),
                ),
        )
    }

    pub(super) fn assistant_status(
        &self,
        palette: Palette,
        window: Option<&Window>,
        cx: &App,
    ) -> impl IntoElement {
        let progress = self.running.as_ref().map(RunningTurn::status);
        // Compact rim-lit pill with three pulsing dots; the dots and the
        // label breathe on a shared phase while the turn runs. Frames are
        // only requested while a turn is actually running — the idle
        // state renders just the 1px live region and must never spin a
        // redraw loop. Reduced motion keeps the dots static.
        let animate = self.running.is_some() && !cx.reduce_motion();
        if animate
            && let Some(window) = window
            && window.is_visible()
        {
            window.request_animation_frame();
        }
        let elapsed = self.running.as_ref().map_or(0., |turn| {
            cx.background_executor()
                .now()
                .saturating_duration_since(turn.started_at)
                .as_secs_f32()
        });
        let (dots, label_opacity) = status_pulse(elapsed, animate);
        div()
            .id("assistant-status")
            .role(gpui::Role::Status)
            .when_some(progress.or(self.announcement), |status, label| {
                status.aria_label(label)
            })
            .a11y_synthetic_children(|tree| {
                tree.parent_node().set_live(gpui::accesskit::Live::Polite);
            })
            .when_some(progress, |status, text| {
                status
                    .debug_selector(|| "inline-assistant-status".into())
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(8.))
                    .rounded_full()
                    .border_1()
                    .border_color(rgb(palette.sheet_rim))
                    .bg(rgb(palette.capsule_bg))
                    .px(px(12.))
                    .py(px(6.))
                    .children(dots.iter().map(|opacity| {
                        div()
                            .flex_none()
                            .size(px(5.))
                            .rounded_full()
                            .bg(rgb(palette.focus))
                            .opacity(*opacity)
                    }))
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(rgb(palette.muted))
                            .opacity(label_opacity)
                            .child(text),
                    )
            })
            .when(progress.is_none(), |status| {
                status.absolute().left_0().bottom_0().size(px(1.))
            })
            .test_support()
    }
}

#[cfg(all(test, feature = "ui-tests"))]
mod tests {
    use super::*;
    use crate::{Root, initialize_app};
    use gpui::{Focusable, TestAppContext, VisualTestContext};
    use refract_native::{conversation::load_conversation_draft, create_project};

    #[test]
    fn status_pulse_breathes_with_elapsed_and_stays_static_when_disabled() {
        let (dots0, label0) = status_pulse(0., true);
        let (dots1, label1) = status_pulse(0.35, true);
        assert_ne!(dots0, dots1, "dots must move as executor time advances");
        assert_ne!(label0, label1, "label pulse must move with the dots");
        assert!(
            dots1.iter().any(|dot| (dot - dots1[0]).abs() > 0.05),
            "dots breathe as a staggered wave, got {dots1:?}"
        );
        assert_eq!(status_pulse(1.25, false), ([0.75; 3], 1.));
    }

    #[gpui::test]
    fn idle_status_never_requests_frames_but_running_status_does(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        cx.update(initialize_app);
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects.clone(), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        let library = library.unwrap();
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.open_project(project.clone(), window, cx)
            });
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.run_until_parked();
        let pane = cx.update(|_, app| {
            library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .conversation
                .clone()
        });
        let renders = |cx: &mut VisualTestContext| cx.update(|_, app| pane.read(app).render_count);

        // Idle: the 1px live region must not spin a redraw loop. Settle
        // once, then prove advancing the executor clock renders nothing.
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(5));
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.run_until_parked();
        let idle_renders = renders(cx);
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(5));
        cx.run_until_parked();
        // A self-sustaining frame loop would render hundreds of times in
        // 5s (and never park); allow only slack for unrelated one-shot
        // timers that happen to fire in the window.
        assert!(
            renders(cx) <= idle_renders + 2,
            "idle assistant_status must not request animation frames: {} -> {}",
            idle_renders,
            renders(cx)
        );

        // Running: frames are requested while the turn breathes.
        let cancel = Arc::new(AtomicBool::new(false));
        cx.update(|_window, app| {
            library.update(app, |view, cx| {
                let pane_entity = view.selection.as_mut().unwrap().conversation.clone();
                let stop_focus = cx.focus_handle();
                pane_entity.update(cx, |pane, cx| {
                    pane.running = Some(RunningTurn {
                        cancel: cancel.clone(),
                        progress: "Preparing…",
                        stop_focus,
                        permission: None,
                        pending: Some(PendingPrompt {
                            text: "Hi".into(),
                            attachments: Vec::new(),
                        }),
                        started_at: cx.background_executor().now(),
                    });
                    cx.notify();
                });
            });
        });
        cx.refresh().unwrap();
        cx.run_until_parked();
        let running_renders = renders(cx);
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(300));
        cx.update(|window, app| window.simulate_next_frame(app));
        cx.refresh().unwrap();
        assert!(
            renders(cx) > running_renders,
            "running assistant_status must keep requesting frames"
        );

        // Reduced motion: static dots, no frame requests.
        cx.update(|_, app| app.set_reduce_motion(true));
        cx.refresh().unwrap();
        cx.run_until_parked();
        let reduced_renders = renders(cx);
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(300));
        cx.run_until_parked();
        assert!(
            renders(cx) <= reduced_renders + 2,
            "reduced-motion status must not request animation frames: {} -> {}",
            reduced_renders,
            renders(cx)
        );
    }

    #[gpui::test]
    fn new_chat_shortcut_and_sidebar_respect_the_running_turn(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        std::fs::write(
            projects.join(&project.id).join(".refract-chat.json"),
            include_bytes!("../../../test/fixtures/parity-conversation.json"),
        )
        .unwrap();
        cx.update(initialize_app);
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects.clone(), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        let library = library.unwrap();
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.open_project(project.clone(), window, cx)
            });
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        let toggle = cx.debug_bounds("pane-agent").unwrap().center();
        cx.simulate_click(toggle, gpui::Modifiers::none());
        cx.simulate_keystrokes("ctrl-shift-o");
        cx.run_until_parked();
        cx.update(|_, app| {
            let selection = library.read(app).selection.as_ref().unwrap();
            assert_eq!(
                selection.conversation.read(app).active,
                ConversationId::default()
            );
        });
        cx.simulate_click(toggle, gpui::Modifiers::none());
        cx.refresh().unwrap();
        let pane = cx.update(|window, app| {
            let pane = library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .conversation
                .clone();
            pane.update(app, |pane, cx| {
                pane.composer.as_ref().unwrap().focus(window, cx)
            });
            pane
        });
        cx.simulate_keystrokes("ctrl-shift-o");
        cx.run_until_parked();
        let active = cx.update(|_, app| pane.read(app).active.clone());
        assert_ne!(active, ConversationId::default());
        cx.refresh().unwrap();
        let chats = cx.debug_bounds("chats-tab").unwrap().center();
        cx.simulate_click(chats, gpui::Modifiers::none());
        cx.run_until_parked();
        cx.update(|window, app| {
            app.set_reduce_motion(true);
            library.update(app, |view, _| {
                view.entry_write_task = Some(gpui::Task::ready(()))
            });
            pane.update(app, |pane, cx| {
                pane.running = Some(RunningTurn {
                    cancel: Arc::new(AtomicBool::new(false)),
                    progress: "Preparing",
                    stop_focus: cx.focus_handle(),
                    permission: None,
                    pending: None,
                    started_at: cx.background_executor().now(),
                });
                pane.composer.as_ref().unwrap().focus(window, cx);
                cx.notify();
            });
        });
        for target in [None, Some("new-chat"), Some("open-chat/default")] {
            cx.refresh().unwrap();
            if let Some(target) = target {
                let button = cx.debug_bounds(target).unwrap().center();
                cx.simulate_click(button, gpui::Modifiers::none());
            } else {
                cx.simulate_keystrokes("ctrl-shift-o");
            }
            cx.run_until_parked();
            cx.refresh().unwrap();
            cx.update(|_, app| {
                assert_eq!(pane.read(app).active, active);
                assert!(pane.read(app).pending_changes.is_empty());
                assert_eq!(library.read(app).toasts.len(), 1);
            });
            let close = cx
                .debug_bounds("dismiss-toast/Wait for the agent to finish before switching chats.")
                .unwrap()
                .center();
            if target == Some("new-chat") {
                cx.executor()
                    .advance_clock(std::time::Duration::from_secs(7));
            } else {
                cx.simulate_click(close, gpui::Modifiers::none());
            }
            cx.run_until_parked();
            cx.update(|_, app| assert!(library.read(app).toasts.is_empty()));
        }
    }

    #[gpui::test]
    fn keyboard_stop_recovers_the_draft_and_keeps_stop_visible_during_antigravity_permission(
        cx: &mut TestAppContext,
    ) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        cx.update(initialize_app);
        let mut library = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|cx| Library::new(projects.clone(), window, cx));
            library = Some(view.clone());
            Root::new(view, window, cx)
        });
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        let library = library.unwrap();
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.open_project(project.clone(), window, cx)
            });
        });
        cx.run_until_parked();
        cx.refresh().unwrap();
        assert_eq!(
            cx.debug_bounds("conversation").unwrap().size.height,
            px(280.)
        );
        let assert_status = |cx: &mut VisualTestContext, text: &str| {
            cx.refresh().unwrap();
            cx.update(|window, _| {
                let nodes = gpui::base::test_support::snapshots(window);
                assert!(
                    nodes.iter().any(|node| {
                        node.role() == Some(gpui::Role::Status) && node.label() == Some(text)
                    }),
                    "missing assistant status {text:?}: {nodes:?}"
                );
            });
        };

        let cancel = Arc::new(AtomicBool::new(false));
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                let pane_entity = view.selection.as_mut().unwrap().conversation.clone();
                let stop_focus = cx.focus_handle();
                pane_entity.update(cx, |pane, cx| {
                    pane.running = Some(RunningTurn {
                        cancel: cancel.clone(),
                        progress: "Preparing…",
                        stop_focus,
                        permission: None,
                        pending: Some(PendingPrompt {
                            text: "First prompt".into(),
                            attachments: Vec::new(),
                        }),
                        started_at: cx.background_executor().now(),
                    });
                    pane.composer.as_ref().unwrap().focus(window, cx);
                });
                cx.notify();
            });
        });
        assert_status(cx, "Preparing…");
        let prompt = cx.debug_bounds("pending-assistant-prompt").unwrap();
        let status = cx.debug_bounds("inline-assistant-status").unwrap();
        assert!(status.top() >= prompt.bottom());
        assert!(status.bottom() < cx.debug_bounds("chat-input").unwrap().top());
        assert_eq!(
            cx.debug_bounds("conversation").unwrap().size.height,
            px(380.)
        );

        let (permission, _response) = PermissionRequest::new("Proposed edit\n".repeat(60));
        let mut screenshot = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(1, 1)
            .write_to(&mut screenshot, image::ImageFormat::Png)
            .unwrap();
        let screenshot = refract_native::conversation::attach_conversation_image(
            &projects,
            &project,
            screenshot.get_ref(),
        )
        .unwrap();
        cx.simulate_resize(gpui::size(px(1440.), px(650.)));
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.workspace_layout.resize(
                    refract_native::workspace_layout::Divider::Chat,
                    190.,
                    650.,
                );
                let pane_entity = view.selection.as_mut().unwrap().conversation.clone();
                pane_entity.update(cx, |pane, cx| {
                    pane.running.as_mut().unwrap().permission = Some(permission);
                    let composer = pane.composer.as_mut().unwrap();
                    composer.attachments.push(screenshot);
                    composer.sync_attachment_focus(cx);
                    composer.input.update(cx, |input, cx| {
                        input.set_value(
                            "A multiline draft\nSecond line\nThird line\nFourth line\nFifth line",
                            window,
                            cx,
                        );
                    });
                });
                cx.notify();
            });
        });
        cx.refresh().unwrap();
        let chat = cx.debug_bounds("conversation").unwrap();
        let permission = cx.debug_bounds("antigravity-permission").unwrap();
        let actions = cx.debug_bounds("antigravity-permission-actions").unwrap();
        let stop = cx.debug_bounds("stop-chat").unwrap();
        assert_eq!(chat.size.height, px(190.));
        assert!(actions.bottom() <= permission.bottom());
        assert!(permission.bottom() <= stop.top());
        assert!(stop.bottom() <= chat.bottom());

        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.workspace_layout.resize(
                    refract_native::workspace_layout::Divider::Chat,
                    380.,
                    900.,
                );
                let pane_entity = view.selection.as_mut().unwrap().conversation.clone();
                pane_entity.update(cx, |pane, cx| {
                    pane.running.as_mut().unwrap().permission = None;
                    let composer = pane.composer.as_mut().unwrap();
                    composer.attachments.clear();
                    composer.sync_attachment_focus(cx);
                    composer
                        .input
                        .update(cx, |input, cx| input.set_value("", window, cx));
                    composer.focus(window, cx);
                });
                cx.notify();
            });
        });
        cx.simulate_input("Second draft");
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                assert!(view.flush_chat_draft(cx));
                let pane = view.selection.as_ref().unwrap().conversation.read(cx);
                assert_eq!(
                    pane.composer
                        .as_ref()
                        .unwrap()
                        .input
                        .read(cx)
                        .value()
                        .as_ref(),
                    "Second draft"
                );
                let stop_focus = pane.running.as_ref().unwrap().stop_focus.clone();
                window.focus(&stop_focus, cx);
            });
        });
        let draft =
            load_conversation_draft(&projects, &project, &ConversationId::default()).unwrap();
        assert_eq!(draft.text, "First prompt\n\nSecond draft");
        cx.simulate_keystrokes("enter");
        assert!(cancel.load(Ordering::Acquire));
        assert_status(cx, "Stopping…");
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.complete_assistant_turn(
                    Err(check_turn_cancellation(&cancel).unwrap_err()),
                    window,
                    cx,
                );
                let pane = view.selection.as_ref().unwrap().conversation.read(cx);
                let input = pane.composer.as_ref().unwrap().input.read(cx);
                assert_eq!(input.value().as_ref(), "First prompt\n\nSecond draft");
                assert_eq!(
                    pane.error.as_deref(),
                    Some("Message stopped before sending.")
                );
                assert!(input.focus_handle(cx).is_focused(window));
            });
        });
        assert_status(
            cx,
            "Message stopped before sending. The composer contains your recovered draft.",
        );
        assert!(cx.debug_bounds("pending-assistant-prompt").is_none());

        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.complete_assistant_turn(
                    Ok(CompletedTurn {
                        history: Ok(Conversation {
                            messages: vec![Message::Assistant {
                                text: "The abstract explains the result.".into(),
                            }],
                            ..Default::default()
                        }),
                        reply_text: None,
                        tree: Ok(project_tree(&projects, &project).unwrap()),
                        versions: Ok(Vec::new()),
                        checkpoint_error: None,
                        project,
                    }),
                    window,
                    cx,
                );
                cx.notify();
            });
        });
        cx.run_until_parked();
        assert_status(cx, "Assistant response ready.");
    }
}
