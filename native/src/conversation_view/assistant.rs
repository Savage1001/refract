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
        AssistantProvider, CodexUpdate, CodexWarmSession, SteerInput, TurnRequest,
        WarmAssistantPool, antigravity::PermissionRequest,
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
    cell::RefCell,
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, Sender},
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
    /// UI → worker steer queue. The worker persists each steer into the
    /// conversation record before delivering it to the provider.
    pub(super) steer_tx: Sender<QueuedSteer>,
    /// Every steer submitted during this turn, in submission order.
    /// Unpersisted entries render optimistically after the pending
    /// prompt; persisted ones render from history with an index back to
    /// their entry here for the acknowledgement marker.
    pub(super) steers: Vec<ActiveSteer>,
    pub(super) next_steer_id: u64,
}

/// A steer handed from the UI thread to the turn worker.
pub(super) struct QueuedSteer {
    pub(super) id: u64,
    pub(super) prompt: PendingPrompt,
}

/// UI-side bookkeeping for one submitted steer.
pub(super) struct ActiveSteer {
    pub(super) id: u64,
    pub(super) prompt: PendingPrompt,
    /// True once the worker persisted the steer (`TurnNotice::SteerSaved`)
    /// and it joined `pane.history.messages`.
    pub(super) persisted: bool,
    /// True once the provider accepted it (`TurnNotice::SteerAcknowledged`)
    /// or it began executing as a chained follow-up.
    pub(super) acknowledged: bool,
    /// True once preparation/persistence failed (`TurnNotice::SteerFailed`):
    /// the steer renders no bubble and completion recovers it into the
    /// draft in submission order with the other unpersisted steers.
    pub(super) failed: bool,
    /// Index into `pane.history.messages` once persisted.
    pub(super) message_index: Option<usize>,
}

#[derive(Clone)]
pub(super) struct PendingPrompt {
    text: String,
    attachments: Vec<Attachment>,
}

impl RunningTurn {
    pub(super) fn new(
        cancel: Arc<AtomicBool>,
        progress: &'static str,
        stop_focus: FocusHandle,
        pending: Option<PendingPrompt>,
        started_at: Instant,
        steer_tx: Sender<QueuedSteer>,
    ) -> Self {
        Self {
            cancel,
            progress,
            stop_focus,
            permission: None,
            pending,
            started_at,
            steer_tx,
            steers: Vec::new(),
            next_steer_id: 1,
        }
    }

    pub(super) fn is_stopping(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }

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

#[cfg(all(test, feature = "ui-tests"))]
impl ConversationPane {
    pub(crate) fn set_running_turn_for_test(&mut self, running: bool, cx: &mut Context<Self>) {
        self.running = running.then(|| {
            RunningTurn::new(
                Arc::new(AtomicBool::new(false)),
                "Running",
                cx.focus_handle(),
                None,
                cx.background_executor().now(),
                std::sync::mpsc::channel().0,
            )
        });
        cx.notify();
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
        self.into_message_with(false)
    }

    pub(super) fn into_steered_message(self) -> Message {
        self.into_message_with(true)
    }

    fn into_message_with(self, steered: bool) -> Message {
        Message::User {
            text: self.text,
            attachments: Some(self.attachments),
            steered,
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
    EngineChanged(Box<Project>),
    Saved,
    Progress(&'static str),
    Permission(PermissionRequest),
    ReloadAntigravityModels,
    /// A steer was persisted into the conversation record by the worker.
    SteerSaved(u64),
    /// The provider accepted a steer, or a chained follow-up began.
    SteerAcknowledged(u64),
    /// A steer could not be prepared or persisted; the UI returns it to
    /// the composer with this message as the pane error.
    SteerFailed(u64, String),
    /// An assistant reply produced before a chained follow-up; render it
    /// now instead of waiting for the whole turn to finish.
    IntermediateReply(String),
    /// Saving the conversation record failed mid-turn (shown as the
    /// pane error; the final finish reports the same failure again).
    PersistError(String),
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
    steer_rx: Receiver<QueuedSteer>,
}

struct CompletedTurn {
    history: io::Result<Conversation>,
    /// Reply text kept so it can still be shown when saving history fails.
    reply_text: Option<String>,
    tree: io::Result<Vec<ProjectEntry>>,
    versions: io::Result<Vec<Version>>,
    checkpoint_error: Option<io::Error>,
    project: Project,
    /// Steers the provider never took (the turn failed, was cancelled,
    /// or ended before delivery). With deferred persistence they were
    /// never recorded, so completion simply puts them back in the
    /// composer draft instead of dropping them.
    undelivered_steer_ids: Vec<u64>,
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
    let engine_notices = notices.clone();
    let tools = AssistantTools::new(
        work.projects.clone(),
        work.project.clone(),
        work.id.clone(),
        cancel.clone(),
    )
    .with_engine_change_handler(move |project| {
        let _ = engine_notices.try_send(TurnNotice::EngineChanged(Box::new(project)));
    });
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
        undelivered_steer_ids: finished.undelivered_steer_ids,
    })
}

/// The provider-facing part of a turn, before the tool turn is ended and
/// the project tree/versions are collected (see `run_turn`).
struct FinishedTurn {
    history: io::Result<Conversation>,
    reply_text: Option<String>,
    checkpoint_error: Option<io::Error>,
    undelivered_steer_ids: Vec<u64>,
}

/// Worker-thread owner of the conversation record for one turn. The
/// provider update callback reaches it through `Rc<RefCell>` so the same
/// thread can also persist steers and intermediate replies between
/// provider calls without extracting the turn from the closure.
struct TurnSink<'a> {
    turn: refract_native::conversation::ConversationTurn,
    steer_rx: &'a Receiver<QueuedSteer>,
    provider_steer_tx: Sender<SteerInput>,
    notices: async_channel::Sender<TurnNotice>,
    cancel: Arc<AtomicBool>,
    checkpoint_error: Option<io::Error>,
    checkpointed_session: Option<String>,
    /// Prepared steers not yet written to the record, keyed by steer
    /// id. A steer is persisted only once the provider acknowledges it
    /// or it is chained after the intermediate reply (see
    /// `ConversationTurn::prepare_steer`), so undelivered steers never
    /// appear in history and causal order stays intact.
    pending_persist: HashMap<u64, PendingPrompt>,
    last_progress: Option<&'static str>,
}

impl TurnSink<'_> {
    fn handle(&mut self, update: CodexUpdate<'_>) {
        match update {
            CodexUpdate::Session(session) => {
                self.checkpointed_session = Some(session.to_owned());
                self.checkpoint_error = self.turn.checkpoint_session(session).err();
            }
            CodexUpdate::Progress(progress) => {
                // The notice channel is unbounded, so progress stays
                // lossy by coalescing repeats instead of blocking.
                if self.last_progress != Some(progress) {
                    self.last_progress = Some(progress);
                    let _ = self.notices.try_send(TurnNotice::Progress(progress));
                }
            }
            CodexUpdate::Permission(request) => {
                let _ = self.notices.send_blocking(TurnNotice::Permission(request));
            }
            CodexUpdate::SteerAcknowledged(id) => {
                // Persist now that delivery is confirmed, then tell the
                // UI. A persistence failure fails the steer back into
                // composer recovery instead of acknowledging it.
                if self.persist_steers(&[id]).contains(&id) {
                    let _ = self
                        .notices
                        .send_blocking(TurnNotice::SteerAcknowledged(id));
                }
            }
            CodexUpdate::SteerDrain => {
                for input in self.drain_ui_steers() {
                    let _ = self.provider_steer_tx.send(input);
                }
            }
        }
    }

    /// Prepare every queued steer (validating attachments, folding
    /// text previews into the prompt) without recording it yet, and
    /// return the prepared inputs in submission order. The originals
    /// are kept in `pending_persist` for recording at delivery time.
    /// A steer that fails preparation is reported with `SteerFailed`
    /// for composer recovery; steers still queued at cancellation are
    /// left untouched in the channel for the UI draft recovery.
    fn drain_ui_steers(&mut self) -> Vec<SteerInput> {
        let mut inputs = Vec::new();
        while !self.cancel.load(Ordering::Acquire) {
            let Ok(queued) = self.steer_rx.try_recv() else {
                break;
            };
            match self
                .turn
                .prepare_steer(&queued.prompt.text, &queued.prompt.attachments)
            {
                Ok((prompt, images)) => {
                    self.pending_persist
                        .insert(queued.id, queued.prompt.clone());
                    inputs.push(SteerInput {
                        id: queued.id,
                        prompt,
                        images,
                    });
                }
                Err(error) => {
                    let _ = self.notices.send_blocking(TurnNotice::SteerFailed(
                        queued.id,
                        format!("Couldn’t prepare a steered message. {error}"),
                    ));
                }
            }
        }
        inputs
    }

    /// Record the given prepared steers, emitting `SteerSaved` per
    /// success and `SteerFailed` per failure. Returns the ids that
    /// were persisted.
    fn persist_steers(&mut self, ids: &[u64]) -> Vec<u64> {
        let mut saved = Vec::new();
        for &id in ids {
            let Some(prompt) = self.pending_persist.remove(&id) else {
                continue;
            };
            match self.turn.append_steer(&prompt.text, &prompt.attachments) {
                Ok(_) => {
                    let _ = self.notices.send_blocking(TurnNotice::SteerSaved(id));
                    saved.push(id);
                }
                Err(error) => {
                    let _ = self.notices.send_blocking(TurnNotice::SteerFailed(
                        id,
                        format!("Couldn’t save a steered message. {error}"),
                    ));
                }
            }
        }
        saved
    }
}

fn drain_steer_channel(rx: &Receiver<SteerInput>) -> Vec<SteerInput> {
    let mut inputs = Vec::new();
    while let Ok(input) = rx.try_recv() {
        inputs.push(input);
    }
    inputs
}

struct ProviderOutcome {
    result: Result<String, ProviderError>,
    session_id: Option<String>,
    undelivered_steers: Vec<SteerInput>,
}

#[allow(clippy::too_many_arguments)]
fn execute_provider(
    runtime: &dyn AssistantProvider,
    work: &TurnWork,
    workspace: &Path,
    engine_instructions: &str,
    token: &str,
    cancel: &Arc<AtomicBool>,
    update: &mut dyn FnMut(CodexUpdate<'_>),
    steer_rx: Option<&Receiver<SteerInput>>,
    prompt: &str,
    session_id: Option<&str>,
    images: &[PathBuf],
    profile: Option<&Path>,
    provider_name: &str,
) -> ProviderOutcome {
    match runtime.run_turn_warm(
        &work.pool,
        TurnRequest {
            cwd: workspace,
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
            steer_rx,
        },
        cancel,
        update,
    ) {
        Ok(reply) => ProviderOutcome {
            result: Ok(reply.text),
            session_id: reply.session_id,
            undelivered_steers: reply.undelivered_steers,
        },
        Err(error) => {
            if error.diagnostics().is_some()
                && let Some(profile) = profile
            {
                let _ = append_provider_diagnostic(profile, provider_name, &error);
            }
            let session_id = error.session_id().map(str::to_owned);
            // Persisted steers the runtime already consumed but could
            // not deliver ride on the error; process-per-turn providers
            // never consume the channel, so theirs stays empty here and
            // the caller drains the channel itself.
            let undelivered_steers = error.undelivered_steers().to_vec();
            ProviderOutcome {
                result: Err(error),
                session_id,
                undelivered_steers,
            }
        }
    }
}

/// Post-turn handling shared by the initial turn and every chained
/// steer follow-up: an Antigravity auth failure refreshes the model
/// list, and a missing provider session is cleared so the next turn
/// starts fresh instead of reusing the stale id.
fn apply_result_handling(
    result: &Result<String, ProviderError>,
    provider_kind: Provider,
    notices: &async_channel::Sender<TurnNotice>,
    sink: &Rc<RefCell<TurnSink<'_>>>,
    session: &mut Option<String>,
) {
    if provider_kind == Provider::Antigravity
        && result.as_ref().is_err_and(ProviderError::is_auth_required)
    {
        let _ = notices.send_blocking(TurnNotice::ReloadAntigravityModels);
    }
    if result
        .as_ref()
        .is_err_and(|error| error.kind() == ProviderErrorKind::SessionMissing)
    {
        sink.borrow_mut().turn.clear_session();
        *session = None;
    }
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
    let (turn, context) = begin_conversation_turn(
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
    let _ = notices.send_blocking(TurnNotice::Saved);
    let profile = work.projects.parent().map(Path::to_path_buf);
    let provider_name = work.provider.kind().as_str();
    let (provider_steer_tx, provider_steer_rx) = std::sync::mpsc::channel::<SteerInput>();
    let sink = Rc::new(RefCell::new(TurnSink {
        turn,
        steer_rx: &work.steer_rx,
        provider_steer_tx,
        notices: notices.clone(),
        cancel: cancel.clone(),
        checkpoint_error: None,
        checkpointed_session: None,
        pending_persist: HashMap::new(),
        last_progress: None,
    }));
    let mut update = {
        let sink = sink.clone();
        move |update: CodexUpdate<'_>| sink.borrow_mut().handle(update)
    };
    // Steers submitted while the turn was being prepared stay queued:
    // the Codex runtime drains them once the turn has started, and
    // process-per-turn providers leave them for the chaining loop
    // below. Nothing is recorded before delivery (see `TurnSink`).
    let mut outcome = execute_provider(
        runtime,
        work,
        &context.workspace,
        engine_instructions,
        token,
        cancel,
        &mut update,
        Some(&provider_steer_rx),
        &context.prompt,
        context.session_id.as_deref(),
        &context.images,
        profile.as_deref(),
        provider_name,
    );
    let mut result = outcome.result;
    let mut session = outcome.session_id.take();
    let mut pending_steers = outcome.undelivered_steers;
    let unverified_claim = |result: &Result<String, ProviderError>| {
        !successful_build.load(Ordering::Acquire)
            && result.as_deref().is_ok_and(claims_successful_build)
    };
    if work.provider.mode() == AssistantConnection::CodexCli
        && !cancel.load(Ordering::Acquire)
        && unverified_claim(&result)
    {
        if let Some(reference) = session.as_deref() {
            let corrected = execute_provider(
                runtime,
                work,
                &context.workspace,
                engine_instructions,
                token,
                cancel,
                &mut update,
                // Internal correction turn: queued user steers stay
                // untouched for the chaining loop below.
                None,
                "Refract recorded no successful build for this turn. If the user requested compilation, call the Refract build tool and report its actual result. Otherwise correct the claim without building.",
                Some(reference),
                &[],
                profile.as_deref(),
                provider_name,
            );
            result = corrected.result;
            if corrected.session_id.is_some() {
                session = corrected.session_id;
            }
            pending_steers.extend(corrected.undelivered_steers);
        }
        if unverified_claim(&result) {
            result = Ok("I couldn’t verify a successful Refract build for this turn.".into());
        }
    }
    apply_result_handling(&result, work.provider.kind(), &notices, &sink, &mut session);
    // Lossless fallback for steers the provider could not take live
    // (process-per-turn providers, unsupported/stale `turn/steer`, or a
    // steer racing turn completion): chain them immediately on the same
    // session and tool credential, in order.
    loop {
        // Collect queued steers without recording them yet: the
        // intermediate reply they follow must land in the record (and
        // on screen) first, or causal history inverts.
        let prepared = sink.borrow_mut().drain_ui_steers();
        pending_steers.extend(prepared);
        pending_steers.extend(drain_steer_channel(&provider_steer_rx));
        if result.is_err() || cancel.load(Ordering::Acquire) || pending_steers.is_empty() {
            break;
        }
        let mut intermediate_recorded = false;
        if let Ok(text) = &result
            && !text.trim().is_empty()
        {
            match sink
                .borrow_mut()
                .turn
                .append_assistant_reply(text, session.as_deref())
            {
                Ok(()) => {
                    intermediate_recorded = true;
                    let _ = notices.send_blocking(TurnNotice::IntermediateReply(text.clone()));
                }
                Err(error) => {
                    let _ = notices.send_blocking(TurnNotice::PersistError(format!(
                        "Couldn’t save the conversation. {error}"
                    )));
                }
            }
        }
        // Now record the steers being chained, after the reply above,
        // and acknowledge the ones that saved. Steers that failed to
        // save were already failed back into draft recovery, so they
        // must not also ride along in the follow-up prompt.
        let chained_ids: Vec<u64> = pending_steers.iter().map(|steer| steer.id).collect();
        let saved = sink.borrow_mut().persist_steers(&chained_ids);
        for &id in &saved {
            let _ = notices.send_blocking(TurnNotice::SteerAcknowledged(id));
        }
        pending_steers.retain(|steer| saved.contains(&steer.id));
        if pending_steers.is_empty() {
            // Nothing left to chain: undo the intermediate record so
            // `finish()` writes that reply exactly once.
            if intermediate_recorded {
                sink.borrow_mut().turn.pop_last_message();
            }
            break;
        }
        let prompt = pending_steers
            .iter()
            .map(|steer| steer.prompt.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        let images: Vec<PathBuf> = pending_steers
            .iter()
            .flat_map(|steer| steer.images.iter().cloned())
            .collect();
        pending_steers.clear();
        let chained = execute_provider(
            runtime,
            work,
            &context.workspace,
            engine_instructions,
            token,
            cancel,
            &mut update,
            Some(&provider_steer_rx),
            &prompt,
            session.as_deref(),
            &images,
            profile.as_deref(),
            provider_name,
        );
        result = chained.result;
        if chained.session_id.is_some() {
            session = chained.session_id;
        }
        let mut chained_undelivered = chained.undelivered_steers;
        // Chained follow-ups get the same handling as the initial turn:
        // auth refresh, missing-session cleanup, and the unverified
        // build-claim correction.
        apply_result_handling(&result, work.provider.kind(), &notices, &sink, &mut session);
        if work.provider.mode() == AssistantConnection::CodexCli
            && !cancel.load(Ordering::Acquire)
            && unverified_claim(&result)
        {
            if let Some(reference) = session.as_deref() {
                let corrected = execute_provider(
                    runtime,
                    work,
                    &context.workspace,
                    engine_instructions,
                    token,
                    cancel,
                    &mut update,
                    None,
                    "Refract recorded no successful build for this turn. If the user requested compilation, call the Refract build tool and report its actual result. Otherwise correct the claim without building.",
                    Some(reference),
                    &[],
                    profile.as_deref(),
                    provider_name,
                );
                result = corrected.result;
                if corrected.session_id.is_some() {
                    session = corrected.session_id;
                }
                chained_undelivered.extend(corrected.undelivered_steers);
                apply_result_handling(&result, work.provider.kind(), &notices, &sink, &mut session);
            }
            if unverified_claim(&result) {
                result = Ok("I couldn’t verify a successful Refract build for this turn.".into());
            }
        }
        pending_steers = chained_undelivered;
    }
    // Anything still pending was prepared but never delivered (the
    // turn failed or was cancelled first) and was never recorded:
    // report it so completion can recover those steers into the
    // composer draft with no phantom history copy.
    let undelivered_steer_ids: Vec<u64> = pending_steers.iter().map(|steer| steer.id).collect();
    drop(update);
    let sink = match Rc::try_unwrap(sink) {
        Ok(sink) => sink,
        Err(_) => panic!("the provider update closure was dropped"),
    };
    let TurnSink {
        turn,
        checkpoint_error,
        checkpointed_session,
        ..
    } = sink.into_inner();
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
        undelivered_steer_ids,
    })
}

impl ConversationPane {
    fn cancel_turn(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
            self.sync_composer_placeholder(window, cx);
        }
        if first_stop {
            cx.notify();
        }
    }

    /// Primary running-turn button: steer when the composer has text,
    /// stop otherwise. Stopping is a no-op (the button is disabled).
    fn running_primary_action(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(running) = &self.running else {
            return;
        };
        if running.cancel.load(Ordering::Acquire) {
            return;
        }
        let can_steer = self
            .composer
            .as_ref()
            .is_some_and(|composer| !composer.input.read(cx).value().trim().is_empty());
        if can_steer {
            if let Some(owner) = self.owner.clone() {
                window.defer(cx, move |window, app| {
                    let _ =
                        owner.update(app, |library, cx| library.send_assistant_turn(window, cx));
                });
            }
        } else {
            self.cancel_turn(window, cx);
        }
    }
}

impl Library {
    pub(crate) fn cancel_project_turn(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(selection) = &self.selection {
            let running = selection.conversation.update(cx, |pane, cx| {
                if let Some(turn) = &pane.running {
                    turn.cancel.store(true, Ordering::Release);
                    pane.sync_composer_placeholder(window, cx);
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

    /// Submit the composer contents as a live steer into the running
    /// turn. The steer renders optimistically (waiting marker) until
    /// the worker persists it; the now-empty composer morphs the
    /// primary button back to Stop.
    pub(super) fn steer_assistant_turn(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.has_pending_navigation() {
            return;
        }
        let Some(selection) = &self.selection else {
            return;
        };
        let pane_entity = selection.conversation.clone();
        let pane = pane_entity.read(cx);
        let Some(running) = &pane.running else {
            return;
        };
        if running.cancel.load(Ordering::Acquire) || pane.load_task.is_some() {
            return;
        }
        let Some(input) = pane
            .composer
            .as_ref()
            .map(|composer| composer.input.clone())
        else {
            return;
        };
        let prompt = input.read(cx).value().to_string();
        if prompt.trim().is_empty() {
            return;
        }
        pane_entity.update(cx, |pane, cx| {
            let Some(composer) = &mut pane.composer else {
                return;
            };
            let Some(running) = &mut pane.running else {
                return;
            };
            if running.cancel.load(Ordering::Acquire) {
                return;
            }
            let id = running.next_steer_id;
            running.next_steer_id += 1;
            let prompt = PendingPrompt {
                text: prompt.clone(),
                attachments: std::mem::take(&mut composer.attachments),
            };
            composer.sync_attachment_focus(cx);
            running.steers.push(ActiveSteer {
                id,
                prompt: prompt.clone(),
                persisted: false,
                acknowledged: false,
                failed: false,
                message_index: None,
            });
            let _ = running.steer_tx.send(QueuedSteer { id, prompt });
            if let Some(history) = &pane.history {
                let pending_count = usize::from(running.pending.is_some());
                let unpersisted = running
                    .steers
                    .iter()
                    .filter(|steer| !steer.persisted && !steer.failed)
                    .count()
                    .saturating_sub(1);
                let index = history.messages.len() + pending_count + unpersisted;
                pane.prompt_anchor.set(Some((index, false)));
                pane.arriving_message
                    .set((!cx.reduce_motion()).then(|| (index, cx.background_executor().now())));
            }
            composer
                .input
                .update(cx, |input, cx| input.set_value("", window, cx));
            composer.focus(window, cx);
            composer.dirty = true;
            pane.sync_composer_placeholder(window, cx);
            cx.notify();
        });
        self.flush_chat_draft(cx);
        cx.notify();
    }

    pub(super) fn send_assistant_turn(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Enter/click while a turn is running steers that turn instead of
        // starting a new one. The running turn itself holds the entry
        // write task, so this branch must precede the idle-busy guard.
        if self
            .selection
            .as_ref()
            .is_some_and(|selection| selection.conversation.read(cx).running.is_some())
        {
            self.steer_assistant_turn(window, cx);
            return;
        }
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
        let (steer_tx, steer_rx) = std::sync::mpsc::channel::<QueuedSteer>();
        // Unbounded: state-changing notices use blocking sends and must
        // never deadlock the worker behind a full queue. Progress is
        // coalesced in `TurnSink` instead of relying on backpressure.
        let (notify, events) = async_channel::unbounded();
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
            pane.running = Some(RunningTurn::new(
                cancel.clone(),
                "Preparing…",
                cx.focus_handle(),
                Some(pending.clone()),
                cx.background_executor().now(),
                steer_tx,
            ));
            composer
                .input
                .update(cx, |input, cx| input.set_value("", window, cx));
            composer.focus(window, cx);
            composer.dirty = true;
            pane.sync_composer_placeholder(window, cx);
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
            steer_rx,
        };
        self.flush_chat_draft(cx);
        let run = cx
            .background_executor()
            .spawn(async move { run_turn(work, &background_cancel, notify) });
        self.entry_write_task = Some(cx.spawn_in(window, async move |library, cx| {
            while let Ok(notice) = events.recv().await {
                let _ = library.update_in(cx, |library, window, cx| {
                    if library.project_open_sequence != sequence {
                        return;
                    }
                    let Some(selection) = &library.selection else {
                        return;
                    };
                    let pane_entity = selection.conversation.clone();
                    // Chat streaming only needs to notify the pane.
                    match notice {
                        TurnNotice::EngineChanged(project) => {
                            library.apply_assistant_engine_change(*project, window, cx);
                        }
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
                        TurnNotice::SteerSaved(id) => {
                            let saved = pane_entity.update(cx, |pane, cx| {
                                let Some(running) = &mut pane.running else {
                                    return false;
                                };
                                let Some(steer) = running
                                    .steers
                                    .iter_mut()
                                    .find(|steer| steer.id == id && !steer.persisted)
                                else {
                                    return false;
                                };
                                steer.persisted = true;
                                if let Some(history) = &mut pane.history {
                                    steer.message_index = Some(history.messages.len());
                                    history
                                        .messages
                                        .push(steer.prompt.clone().into_steered_message());
                                }
                                if let Some(composer) = &mut pane.composer {
                                    composer.dirty = true;
                                }
                                cx.notify();
                                true
                            });
                            if saved {
                                library.flush_chat_draft(cx);
                                if pane_entity.read(cx).sidebar_open {
                                    library.refresh_conversation_list(cx);
                                }
                            }
                        }
                        TurnNotice::SteerAcknowledged(id) => {
                            pane_entity.update(cx, |pane, cx| {
                                if let Some(steer) = pane.running.as_mut().and_then(|turn| {
                                    turn.steers.iter_mut().find(|steer| steer.id == id)
                                }) {
                                    steer.acknowledged = true;
                                }
                                cx.notify();
                            });
                        }
                        TurnNotice::IntermediateReply(text) => {
                            pane_entity.update(cx, |pane, cx| {
                                if let Some(history) = &mut pane.history {
                                    history.messages.push(Message::Assistant { text });
                                }
                                cx.notify();
                            });
                        }
                        TurnNotice::SteerFailed(id, message) => {
                            // Keep the steer in submission order with
                            // the other unpersisted steers: completion
                            // recovery prepends the whole batch in
                            // order (prepending each failure here
                            // would reverse consecutive failures), and
                            // the draft flush already carries it for
                            // crash safety. The bubble hides via the
                            // `failed` flag in the list filters.
                            pane_entity.update(cx, |pane, cx| {
                                if let Some(steer) = pane.running.as_mut().and_then(|turn| {
                                    turn.steers.iter_mut().find(|steer| steer.id == id)
                                }) {
                                    steer.failed = true;
                                }
                                pane.error = Some(message);
                                cx.notify();
                            });
                        }
                        TurnNotice::PersistError(message) => {
                            pane_entity.update(cx, |pane, cx| {
                                pane.error = Some(message);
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
                library.resume_after_write(window, cx);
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
            pane.sync_composer_placeholder(window, cx);
            cx.notify();
            running
        });
        // Steers the worker never persisted (cancelled or failed before
        // persistence) return to the composer draft below, in order.
        // Persisted-but-undelivered steers join them on the Ok path
        // below, where the worker's undelivered ids are available; the
        // Err path ends before the worker persisted anything.
        let recovered_steers: Vec<PendingPrompt> = running.as_ref().map_or_else(Vec::new, |turn| {
            turn.steers
                .iter()
                .filter(|steer| !steer.persisted)
                .map(|steer| steer.prompt.clone())
                .collect()
        });
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                pane_entity.update(cx, |pane, cx| {
                    let pending = running.as_mut().and_then(|turn| turn.pending.take());
                    let stopped = (pending.is_some() || !recovered_steers.is_empty())
                        && running
                            .as_ref()
                            .is_some_and(|turn| turn.cancel.load(Ordering::Acquire));
                    if pending.is_some() || !recovered_steers.is_empty() {
                        pane.prompt_anchor.set(None);
                        pane.arriving_message.set(None);
                    }
                    if stopped {
                        pane.announcement = Some(
                            "Message stopped before sending. The composer contains your recovered draft.",
                        );
                    }
                    if (pending.is_some() || !recovered_steers.is_empty())
                        && let Some(composer) = &mut pane.composer
                    {
                        let mut draft = composer.draft(pane.provider, cx);
                        for steer in recovered_steers.iter().rev() {
                            steer.clone().prepend_to(&mut draft);
                        }
                        if let Some(pending) = pending {
                            pending.prepend_to(&mut draft);
                        }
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
            undelivered_steer_ids,
        } = result;
        // Recovery set for a completed turn: unpersisted steers plus
        // persisted steers the provider never took, in submission order.
        let recovered_steers: Vec<PendingPrompt> = running.as_ref().map_or_else(Vec::new, |turn| {
            turn.steers
                .iter()
                .filter(|steer| !steer.persisted || undelivered_steer_ids.contains(&steer.id))
                .map(|steer| steer.prompt.clone())
                .collect()
        });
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
                    // Keep the reply visible even though history did not
                    // save — unless it is already on screen as an
                    // intermediate reply from a chained turn.
                    if let Some(text) = &reply_text
                        && let Some(history) = &mut pane.history
                        && !matches!(
                            history.messages.last(),
                            Some(Message::Assistant { text: shown }) if shown == text
                        )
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
            if !recovered_steers.is_empty()
                && let Some(composer) = &mut pane.composer
            {
                // A steered turn that ended (e.g. by Stop) before the
                // worker persisted these steers: put them back in front
                // of whatever is currently typed, in order.
                let mut draft = composer.draft(pane.provider, cx);
                for steer in recovered_steers.iter().rev() {
                    steer.clone().prepend_to(&mut draft);
                }
                composer
                    .input
                    .update(cx, |input, cx| input.set_value(draft.text, window, cx));
                composer.attachments = draft.attachments;
                composer.sync_attachment_focus(cx);
                composer.dirty = true;
                if running
                    .as_ref()
                    .is_some_and(|turn| turn.cancel.load(Ordering::Acquire))
                {
                    pane.announcement = Some(
                        "Message stopped before sending. The composer contains your recovered draft.",
                    );
                }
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
        if !recovered_steers.is_empty() {
            // Recovered steers are already in the composer; save the
            // draft now instead of waiting for the debounce timer.
            self.flush_chat_draft(cx);
        }
        self.refresh_file_thumbnails(window, cx);
    }
}

impl ConversationPane {
    pub(super) fn assistant_controls(
        &self,
        can_send: bool,
        palette: Palette,
        window: &Window,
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
            // The single primary button morphs Stop ↔ Steer as the
            // composer fills: red square while empty, accent send icon
            // once there is text to steer with. `morph_mix` rides the
            // shared layout ease on the executor clock (like the focus
            // rim), snapping under reduced motion and requesting no
            // frames once settled.
            let steer_target = !stopping && can_send;
            let mix =
                self.composer
                    .as_ref()
                    .map_or(if steer_target { 1. } else { 0. }, |composer| {
                        let mut mix = composer.morph_mix.get();
                        if composer.morph_active.get() != steer_target {
                            composer.morph_active.set(steer_target);
                            composer.morph_from.set(mix);
                            if cx.reduce_motion() {
                                composer.morph_start.set(None);
                                mix = if steer_target { 1. } else { 0. };
                                composer.morph_mix.set(mix);
                            } else {
                                composer
                                    .morph_start
                                    .set(Some(cx.background_executor().now()));
                            }
                        }
                        if let Some(start) = composer.morph_start.get() {
                            let target = if steer_target { 1. } else { 0. };
                            if cx.reduce_motion() {
                                composer.morph_start.set(None);
                                mix = target;
                            } else if let Some(progress) = crate::workspace_motion::layout_progress(
                                start,
                                cx.background_executor().now(),
                            ) {
                                if window.is_visible() {
                                    window.request_animation_frame();
                                }
                                let from = composer.morph_from.get();
                                mix = from + (target - from) * progress;
                            } else {
                                composer.morph_start.set(None);
                                mix = target;
                            }
                            composer.morph_mix.set(mix);
                        }
                        mix
                    });
            let background = crate::palette::mix_color(palette.error, palette.accent, mix);
            actions.child(
                chat_button_base("stop-chat", palette, cx, |pane, window, cx| {
                    pane.running_primary_action(window, cx)
                })
                .aria_label(if stopping {
                    "Stopping…"
                } else if steer_target {
                    "Steer agent"
                } else {
                    "Stop"
                })
                .track_focus(&running.stop_focus)
                .bg(rgb(background))
                .when(steer_target, |button| {
                    button.hover(move |style| style.bg(rgb(palette.accent_hover)))
                })
                .when(!steer_target && !stopping, |button| {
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
                    } else if steer_target {
                        "Steer agent"
                    } else {
                        "Stop response"
                    })
                    .build(window, cx)
                })
                .child(
                    div()
                        .relative()
                        .flex_none()
                        .size(px(28.))
                        .child(
                            div()
                                .absolute()
                                .inset_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .opacity(1. - mix)
                                .child(
                                    div()
                                        .size(px(10. - 4. * mix))
                                        .rounded(px(2.))
                                        .bg(gpui::white()),
                                ),
                        )
                        .child(
                            div()
                                .absolute()
                                .inset_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .opacity(mix)
                                .child(
                                    svg()
                                        .path("refract/send.svg")
                                        .size(px(10. + 6. * mix))
                                        .text_color(gpui::white()),
                                ),
                        ),
                ),
            )
        } else {
            // Idle renders the plain Send button; reset the morph so the
            // next running turn starts from Stop.
            if let Some(composer) = &self.composer {
                composer.morph_active.set(false);
                composer.morph_mix.set(0.);
                composer.morph_from.set(0.);
                composer.morph_start.set(None);
            }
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
    use crate::initialize_app;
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
        let (library, cx) = crate::test_support::mount_library(cx, projects.clone());
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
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
                    pane.running = Some(RunningTurn::new(
                        cancel.clone(),
                        "Preparing…",
                        stop_focus,
                        Some(PendingPrompt {
                            text: "Hi".into(),
                            attachments: Vec::new(),
                        }),
                        cx.background_executor().now(),
                        std::sync::mpsc::channel().0,
                    ));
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
        let (library, cx) = crate::test_support::mount_library(cx, projects.clone());
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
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
                pane.running = Some(RunningTurn::new(
                    Arc::new(AtomicBool::new(false)),
                    "Preparing",
                    cx.focus_handle(),
                    None,
                    cx.background_executor().now(),
                    std::sync::mpsc::channel().0,
                ));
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
        let (library, cx) = crate::test_support::mount_library(cx, projects.clone());
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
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
                    pane.running = Some(RunningTurn::new(
                        cancel.clone(),
                        "Preparing…",
                        stop_focus,
                        Some(PendingPrompt {
                            text: "First prompt".into(),
                            attachments: Vec::new(),
                        }),
                        cx.background_executor().now(),
                        std::sync::mpsc::channel().0,
                    ));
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
                let (stop_focus, input_entity) = {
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
                    (
                        pane.running.as_ref().unwrap().stop_focus.clone(),
                        pane.composer.as_ref().unwrap().input.clone(),
                    )
                };
                // With text in the composer the primary button is Steer;
                // clearing it morphs the button back to Stop.
                input_entity.update(cx, |input, cx| input.set_value("", window, cx));
                window.focus(&stop_focus, cx);
            });
        });
        let draft =
            load_conversation_draft(&projects, &project, &ConversationId::default()).unwrap();
        assert_eq!(draft.text, "First prompt\n\nSecond draft");
        cx.refresh().unwrap();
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
                assert_eq!(input.value().as_ref(), "First prompt");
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
                        undelivered_steer_ids: Vec::new(),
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

    fn mount_running_pane<'a>(
        cx: &'a mut TestAppContext,
        projects: &Path,
        project: &Project,
        pending: Option<PendingPrompt>,
    ) -> (
        gpui::Entity<Library>,
        gpui::Entity<ConversationPane>,
        Arc<AtomicBool>,
        &'a mut VisualTestContext,
    ) {
        cx.update(initialize_app);
        let (library, cx) = crate::test_support::mount_library(cx, projects.to_path_buf());
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        cx.update(|window, app| {
            library.update(app, |view, cx| {
                view.open_project(project.clone(), window, cx)
            });
        });
        cx.run_until_parked();
        let cancel = Arc::new(AtomicBool::new(false));
        let pane = cx.update(|window, app| {
            let pane_entity = library
                .read(app)
                .selection
                .as_ref()
                .unwrap()
                .conversation
                .clone();
            pane_entity.update(app, |pane, cx| {
                pane.running = Some(RunningTurn::new(
                    cancel.clone(),
                    "Preparing…",
                    cx.focus_handle(),
                    pending,
                    cx.background_executor().now(),
                    std::sync::mpsc::channel().0,
                ));
                pane.composer.as_ref().unwrap().focus(window, cx);
                pane.sync_composer_placeholder(window, cx);
                cx.notify();
            });
            pane_entity
        });
        cx.refresh().unwrap();
        (library, pane, cancel, cx)
    }

    #[gpui::test]
    fn morphs_stop_to_steer_and_enter_queues_a_steer_with_a_waiting_marker(
        cx: &mut TestAppContext,
    ) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        let (_library, pane, _cancel, cx) = mount_running_pane(
            cx,
            &projects,
            &project,
            Some(PendingPrompt {
                text: "First prompt".into(),
                attachments: Vec::new(),
            }),
        );

        // Running + empty composer: Stop, no morph in flight.
        assert!(cx.debug_bounds("stop-chat").is_some());
        let morph = |cx: &mut VisualTestContext| {
            cx.update(|_, app| {
                let composer = pane.read(app).composer.as_ref().unwrap();
                (
                    composer.morph_mix.get(),
                    composer.morph_start.get().is_some(),
                    composer.morph_active.get(),
                )
            })
        };
        assert_eq!(morph(cx), (0., false, false));

        // Typing morphs toward Steer over the layout duration.
        cx.simulate_input("Steer the agent");
        cx.refresh().unwrap();
        assert!(morph(cx).2, "composer text targets Steer mode");
        let (mix, animating, _) = morph(cx);
        assert!(
            animating || mix > 0.,
            "morph must start after typing: {mix}"
        );
        cx.executor()
            .advance_clock(crate::workspace_motion::LAYOUT_DURATION / 2);
        cx.update(|window, app| window.simulate_next_frame(app));
        cx.refresh().unwrap();
        let (mix, _, _) = morph(cx);
        assert!(mix > 0.05 && mix < 0.95, "mid-morph mix, got {mix}");
        cx.executor()
            .advance_clock(crate::workspace_motion::LAYOUT_DURATION);
        cx.update(|window, app| window.simulate_next_frame(app));
        cx.refresh().unwrap();
        assert_eq!(morph(cx), (1., false, true), "morph settles at Steer");

        // Enter steers: composer clears, the steer queues waiting, and
        // the button morphs back toward Stop.
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.refresh().unwrap();
        cx.update(|_, app| {
            let pane = pane.read(app);
            let running = pane.running.as_ref().unwrap();
            assert_eq!(running.steers.len(), 1);
            assert_eq!(running.steers[0].prompt.text, "Steer the agent");
            assert!(!running.steers[0].persisted);
            assert!(!running.steers[0].acknowledged);
            assert_eq!(
                pane.composer
                    .as_ref()
                    .unwrap()
                    .input
                    .read(app)
                    .value()
                    .as_ref(),
                ""
            );
        });
        assert!(!morph(cx).2, "empty composer targets Stop again");
        cx.refresh().unwrap();
        let marker = cx
            .debug_bounds("steer-marker")
            .expect("waiting steer marker renders above the steered bubble");
        let bubble = cx
            .debug_bounds("chat-message-1")
            .expect("steer message item");
        assert!(
            marker.top() < bubble.bottom(),
            "marker sits above its bubble"
        );

        // Acknowledged: the marker remains, now in its read state.
        cx.update(|_, app| {
            pane.update(app, |pane, cx| {
                pane.running.as_mut().unwrap().steers[0].acknowledged = true;
                cx.notify();
            });
        });
        cx.refresh().unwrap();
        assert!(cx.debug_bounds("steer-marker").is_some());
    }

    #[gpui::test]
    fn morph_snaps_immediately_under_reduced_motion(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        cx.update(|app| app.set_reduce_motion(true));
        let (_library, pane, _cancel, cx) = mount_running_pane(cx, &projects, &project, None);
        cx.simulate_input("Steer now");
        cx.refresh().unwrap();
        cx.update(|_, app| {
            let composer = pane.read(app).composer.as_ref().unwrap();
            assert_eq!(composer.morph_mix.get(), 1.);
            assert!(composer.morph_start.get().is_none());
        });
        cx.update(|window, app| {
            let input_entity = pane.read(app).composer.as_ref().unwrap().input.clone();
            input_entity.update(app, |input, cx| input.set_value("", window, cx));
        });
        cx.refresh().unwrap();
        cx.update(|_, app| {
            let composer = pane.read(app).composer.as_ref().unwrap();
            assert_eq!(composer.morph_mix.get(), 0.);
            assert!(composer.morph_start.get().is_none());
            assert!(!composer.morph_active.get());
        });
    }

    #[gpui::test]
    fn stopping_recovers_unpersisted_steers_into_the_draft_in_order(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        let (library, pane, cancel, cx) = mount_running_pane(
            cx,
            &projects,
            &project,
            Some(PendingPrompt {
                text: "First prompt".into(),
                attachments: Vec::new(),
            }),
        );
        cx.simulate_input("Current draft");
        cx.update(|window, app| {
            pane.update(app, |pane, cx| {
                let running = pane.running.as_mut().unwrap();
                running.steers.push(ActiveSteer {
                    id: 1,
                    prompt: PendingPrompt {
                        text: "Steered fix".into(),
                        attachments: Vec::new(),
                    },
                    persisted: false,
                    acknowledged: false,
                    failed: false,
                    message_index: None,
                });
                running.next_steer_id = 2;
                cx.notify();
            });
            cancel.store(true, Ordering::Release);
            library.update(app, |view, cx| {
                view.complete_assistant_turn(
                    Err(check_turn_cancellation(&cancel).unwrap_err()),
                    window,
                    cx,
                );
                let pane = view.selection.as_ref().unwrap().conversation.read(cx);
                let input = pane.composer.as_ref().unwrap().input.read(cx);
                assert_eq!(
                    input.value().as_ref(),
                    "First prompt\n\nSteered fix\n\nCurrent draft"
                );
                assert_eq!(
                    pane.error.as_deref(),
                    Some("Message stopped before sending.")
                );
            });
        });
        cx.run_until_parked();
        let draft =
            load_conversation_draft(&projects, &project, &ConversationId::default()).unwrap();
        assert_eq!(draft.text, "First prompt\n\nSteered fix\n\nCurrent draft");
    }

    struct FailingSteerProvider;

    impl AssistantProvider for FailingSteerProvider {
        fn run_turn(
            &self,
            _request: TurnRequest<'_>,
            _cancel: &AtomicBool,
            _update: &mut dyn FnMut(CodexUpdate<'_>),
        ) -> Result<refract_native::assistant_runtime::TurnReply, ProviderError> {
            unreachable!("execute_provider goes through run_turn_warm")
        }

        fn run_turn_warm(
            &self,
            _pool: &WarmAssistantPool<CodexWarmSession>,
            _request: TurnRequest<'_>,
            _cancel: &AtomicBool,
            _update: &mut dyn FnMut(CodexUpdate<'_>),
        ) -> Result<refract_native::assistant_runtime::TurnReply, ProviderError> {
            Err(
                ProviderError::cancelled().with_undelivered_steers(vec![SteerInput {
                    id: 9,
                    prompt: "never delivered".into(),
                    images: Vec::new(),
                }]),
            )
        }

        fn discover_models(
            &self,
            _workspace: &Path,
            _cancel: &AtomicBool,
        ) -> Result<
            Vec<refract_native::assistant_runtime::CatalogModel>,
            refract_native::assistant_runtime::CatalogError,
        > {
            unreachable!()
        }
    }

    #[gpui::test]
    fn worker_collects_undelivered_steers_from_a_failed_provider_turn(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        let (library, _pane, _cancel, cx) = mount_running_pane(cx, &projects, &project, None);
        let provider = cx.update(|_, app| {
            library.update(app, |view, _| {
                #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
                {
                    InstalledProvider::CodexAccount(view.settings.account.service())
                }
                #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
                {
                    InstalledProvider::CodexAccount
                }
            })
        });
        let (_steer_tx, steer_rx) = std::sync::mpsc::channel();
        let work = TurnWork {
            projects: projects.clone(),
            project: project.clone(),
            id: ConversationId::default(),
            provider,
            model_selection: ModelSelection {
                model: "test-model".into(),
                effort: None,
                fast_mode: None,
            },
            prompt: PendingPrompt {
                text: "First prompt".into(),
                attachments: Vec::new(),
            },
            pool: Arc::new(WarmAssistantPool::default()),
            tool_server: Arc::new(AssistantToolServer::start().unwrap()),
            steer_rx,
        };
        let (notices, _notices_rx) = async_channel::bounded(8);
        let finished = run_turn_active(
            &work,
            &FailingSteerProvider,
            None,
            "engine instructions",
            "instructions",
            &Arc::new(AtomicBool::new(false)),
            "test-token",
            &Arc::new(AtomicBool::new(false)),
            notices,
        )
        .unwrap();
        assert_eq!(finished.undelivered_steer_ids, [9]);
        let history = finished.history.unwrap();
        assert!(matches!(
            history.messages.last(),
            Some(Message::Error { text }) if text == "Assistant operation cancelled."
        ));
    }

    #[gpui::test]
    fn undelivered_steer_recovers_without_a_history_copy_and_flushes_the_draft(
        cx: &mut TestAppContext,
    ) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        let (library, pane, _cancel, cx) = mount_running_pane(cx, &projects, &project, None);
        cx.simulate_input("Typed draft");
        cx.update(|window, app| {
            pane.update(app, |pane, cx| {
                let running = pane.running.as_mut().unwrap();
                running.steers.push(ActiveSteer {
                    id: 1,
                    prompt: PendingPrompt {
                        text: "Undelivered steer".into(),
                        attachments: Vec::new(),
                    },
                    persisted: false,
                    acknowledged: false,
                    failed: false,
                    message_index: None,
                });
                running.next_steer_id = 2;
                cx.notify();
            });
            library.update(app, |view, cx| {
                view.complete_assistant_turn(
                    Ok(CompletedTurn {
                        history: Ok(Conversation {
                            messages: vec![
                                Message::User {
                                    text: "First prompt".into(),
                                    attachments: None,
                                    steered: false,
                                },
                                Message::Error {
                                    text: "Provider failed.".into(),
                                },
                            ],
                            ..Default::default()
                        }),
                        reply_text: None,
                        tree: Ok(project_tree(&projects, &project).unwrap()),
                        versions: Ok(Vec::new()),
                        checkpoint_error: None,
                        project: project.clone(),
                        undelivered_steer_ids: vec![1],
                    }),
                    window,
                    cx,
                );
                let pane = view.selection.as_ref().unwrap().conversation.read(cx);
                let input = pane.composer.as_ref().unwrap().input.read(cx);
                assert_eq!(
                    input.value().as_ref(),
                    "Undelivered steer\n\nTyped draft",
                    "a steer the provider never read must return to the draft"
                );
                assert!(
                    !pane
                        .history
                        .as_ref()
                        .unwrap()
                        .messages
                        .iter()
                        .any(|message| matches!(message, Message::User { steered: true, .. })),
                    "no phantom steered bubble may remain in history"
                );
            });
        });
        // The recovered draft is flushed synchronously on completion,
        // without waiting for the debounce timer.
        let draft =
            load_conversation_draft(&projects, &project, &ConversationId::default()).unwrap();
        assert_eq!(draft.text, "Undelivered steer\n\nTyped draft");
        cx.run_until_parked();
    }

    fn account_provider(
        cx: &mut VisualTestContext,
        library: &gpui::Entity<Library>,
    ) -> InstalledProvider {
        cx.update(|_, app| {
            library.update(app, |view, _| {
                #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
                {
                    InstalledProvider::CodexAccount(view.settings.account.service())
                }
                #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
                {
                    InstalledProvider::CodexAccount
                }
            })
        })
    }

    fn test_turn_work(
        projects: &Path,
        project: &Project,
        provider: InstalledProvider,
        steer_rx: Receiver<QueuedSteer>,
    ) -> TurnWork {
        TurnWork {
            projects: projects.to_path_buf(),
            project: project.clone(),
            id: ConversationId::default(),
            provider,
            model_selection: ModelSelection {
                model: "test-model".into(),
                effort: None,
                fast_mode: None,
            },
            prompt: PendingPrompt {
                text: "First prompt".into(),
                attachments: Vec::new(),
            },
            pool: Arc::new(WarmAssistantPool::default()),
            tool_server: Arc::new(AssistantToolServer::start().unwrap()),
            steer_rx,
        }
    }

    struct ChainProvider {
        prompts: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl AssistantProvider for ChainProvider {
        fn run_turn(
            &self,
            _request: TurnRequest<'_>,
            _cancel: &AtomicBool,
            _update: &mut dyn FnMut(CodexUpdate<'_>),
        ) -> Result<refract_native::assistant_runtime::TurnReply, ProviderError> {
            unreachable!("execute_provider goes through run_turn_warm")
        }

        fn run_turn_warm(
            &self,
            _pool: &WarmAssistantPool<CodexWarmSession>,
            request: TurnRequest<'_>,
            _cancel: &AtomicBool,
            _update: &mut dyn FnMut(CodexUpdate<'_>),
        ) -> Result<refract_native::assistant_runtime::TurnReply, ProviderError> {
            let mut prompts = self.prompts.lock().unwrap();
            prompts.push(request.prompt.to_owned());
            let text = if prompts.len() == 1 {
                "Assistant one"
            } else {
                "Assistant two"
            };
            Ok(refract_native::assistant_runtime::TurnReply {
                session_id: Some("thread-1".into()),
                text: text.into(),
                undelivered_steers: Vec::new(),
            })
        }

        fn discover_models(
            &self,
            _workspace: &Path,
            _cancel: &AtomicBool,
        ) -> Result<
            Vec<refract_native::assistant_runtime::CatalogModel>,
            refract_native::assistant_runtime::CatalogError,
        > {
            unreachable!()
        }
    }

    #[gpui::test]
    fn chained_steer_records_causal_order_and_shows_the_intermediate_reply(
        cx: &mut TestAppContext,
    ) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        let (library, _pane, _cancel, cx) = mount_running_pane(cx, &projects, &project, None);
        let provider = account_provider(cx, &library);
        let (steer_tx, steer_rx) = std::sync::mpsc::channel();
        steer_tx
            .send(QueuedSteer {
                id: 1,
                prompt: PendingPrompt {
                    text: "Steer one".into(),
                    attachments: Vec::new(),
                },
            })
            .unwrap();
        drop(steer_tx);
        let work = test_turn_work(&projects, &project, provider, steer_rx);
        let prompts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let runtime = ChainProvider {
            prompts: prompts.clone(),
        };
        let (notices, notices_rx) = async_channel::unbounded();
        let finished = run_turn_active(
            &work,
            &runtime,
            None,
            "engine instructions",
            "instructions",
            &Arc::new(AtomicBool::new(true)),
            "test-token",
            &Arc::new(AtomicBool::new(false)),
            notices,
        )
        .unwrap();
        assert!(finished.undelivered_steer_ids.is_empty());
        assert_eq!(finished.reply_text.as_deref(), Some("Assistant two"));
        {
            let prompts = prompts.lock().unwrap();
            assert_eq!(prompts.len(), 2, "initial turn plus one chained turn");
            assert!(prompts[0].contains("First prompt"));
            assert_eq!(prompts[1], "Steer one");
        }
        // Persisted causal order: the steer lands after the reply it
        // did not influence, not before it.
        let history = refract_native::conversation::load_conversation(
            &projects,
            &project,
            &ConversationId::default(),
        )
        .unwrap();
        assert_eq!(history.messages.len(), 4, "{:?}", history.messages.len());
        assert!(matches!(
            &history.messages[0],
            Message::User { text, steered: false, .. } if text == "First prompt"
        ));
        assert!(matches!(
            &history.messages[1],
            Message::Assistant { text } if text == "Assistant one"
        ));
        assert!(matches!(
            &history.messages[2],
            Message::User { text, steered: true, .. } if text == "Steer one"
        ));
        assert!(matches!(
            &history.messages[3],
            Message::Assistant { text } if text == "Assistant two"
        ));
        // The intermediate reply is announced before the steer is
        // recorded/acknowledged for chaining.
        let mut drained = Vec::new();
        while let Ok(notice) = notices_rx.try_recv() {
            drained.push(notice);
        }
        let described: Vec<String> = drained
            .into_iter()
            .map(|notice| match notice {
                TurnNotice::Saved => "saved".to_owned(),
                TurnNotice::IntermediateReply(text) => format!("intermediate:{text}"),
                TurnNotice::SteerSaved(id) => format!("steer-saved:{id}"),
                TurnNotice::SteerAcknowledged(id) => format!("steer-ack:{id}"),
                _ => "other".to_owned(),
            })
            .collect();
        let position = |needle: &str| {
            described
                .iter()
                .position(|entry| entry == needle)
                .unwrap_or_else(|| panic!("{needle} missing from {described:?}"))
        };
        assert!(
            position("intermediate:Assistant one") < position("steer-saved:1"),
            "intermediate reply must be recorded and shown first: {described:?}"
        );
        assert!(position("steer-saved:1") < position("steer-ack:1"));
    }

    struct RecordingProvider {
        seen: Arc<std::sync::Mutex<Vec<bool>>>,
    }

    impl AssistantProvider for RecordingProvider {
        fn run_turn(
            &self,
            _request: TurnRequest<'_>,
            _cancel: &AtomicBool,
            _update: &mut dyn FnMut(CodexUpdate<'_>),
        ) -> Result<refract_native::assistant_runtime::TurnReply, ProviderError> {
            unreachable!("execute_provider goes through run_turn_warm")
        }

        fn run_turn_warm(
            &self,
            _pool: &WarmAssistantPool<CodexWarmSession>,
            request: TurnRequest<'_>,
            _cancel: &AtomicBool,
            _update: &mut dyn FnMut(CodexUpdate<'_>),
        ) -> Result<refract_native::assistant_runtime::TurnReply, ProviderError> {
            self.seen.lock().unwrap().push(request.steer_rx.is_none());
            Ok(refract_native::assistant_runtime::TurnReply {
                session_id: Some("session-1".into()),
                text: "ok".into(),
                undelivered_steers: Vec::new(),
            })
        }

        fn discover_models(
            &self,
            _workspace: &Path,
            _cancel: &AtomicBool,
        ) -> Result<
            Vec<refract_native::assistant_runtime::CatalogModel>,
            refract_native::assistant_runtime::CatalogError,
        > {
            unreachable!()
        }
    }

    #[gpui::test]
    fn build_claim_correction_receives_no_steer_channel(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        let (library, _pane, _cancel, cx) = mount_running_pane(cx, &projects, &project, None);
        let provider = account_provider(cx, &library);
        let (_steer_tx, steer_rx) = std::sync::mpsc::channel();
        let work = test_turn_work(&projects, &project, provider, steer_rx);
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let runtime = RecordingProvider { seen: seen.clone() };
        let (_provider_tx, provider_rx) = std::sync::mpsc::channel::<SteerInput>();
        let cancel = Arc::new(AtomicBool::new(false));
        let workspace = projects.clone();
        // User-facing turns may consume steers; the internal build-claim
        // correction passes `None` (its call sites) so queued user
        // steers stay untouched for the chaining loop.
        let _ = execute_provider(
            &runtime,
            &work,
            &workspace,
            "engine",
            "token",
            &cancel,
            &mut |_| {},
            Some(&provider_rx),
            "user prompt",
            None,
            &[],
            None,
            "test",
        );
        let _ = execute_provider(
            &runtime,
            &work,
            &workspace,
            "engine",
            "token",
            &cancel,
            &mut |_| {},
            None,
            "correction prompt",
            Some("session-1"),
            &[],
            None,
            "test",
        );
        assert_eq!(*seen.lock().unwrap(), [false, true]);
    }

    struct BurstProvider;

    impl AssistantProvider for BurstProvider {
        fn run_turn(
            &self,
            _request: TurnRequest<'_>,
            _cancel: &AtomicBool,
            _update: &mut dyn FnMut(CodexUpdate<'_>),
        ) -> Result<refract_native::assistant_runtime::TurnReply, ProviderError> {
            unreachable!("execute_provider goes through run_turn_warm")
        }

        fn run_turn_warm(
            &self,
            _pool: &WarmAssistantPool<CodexWarmSession>,
            _request: TurnRequest<'_>,
            _cancel: &AtomicBool,
            update: &mut dyn FnMut(CodexUpdate<'_>),
        ) -> Result<refract_native::assistant_runtime::TurnReply, ProviderError> {
            for _ in 0..24 {
                let (request, _response) = PermissionRequest::new("burst".to_owned());
                update(CodexUpdate::Permission(request));
            }
            Err(ProviderError::cancelled())
        }

        fn discover_models(
            &self,
            _workspace: &Path,
            _cancel: &AtomicBool,
        ) -> Result<
            Vec<refract_native::assistant_runtime::CatalogModel>,
            refract_native::assistant_runtime::CatalogError,
        > {
            unreachable!()
        }
    }

    #[gpui::test]
    fn notice_burst_without_draining_does_not_deadlock_the_worker(cx: &mut TestAppContext) {
        #[cfg(windows)]
        let _guard = crate::pdf_view::pdf_worker_test_lock();
        let profile = tempfile::tempdir().unwrap();
        let projects = profile.path().join("projects");
        let project = create_project(&projects, "Paper").unwrap();
        let (library, _pane, _cancel, cx) = mount_running_pane(cx, &projects, &project, None);
        let provider = account_provider(cx, &library);
        let (_steer_tx, steer_rx) = std::sync::mpsc::channel();
        let work = test_turn_work(&projects, &project, provider, steer_rx);
        let (notices, notices_rx) = async_channel::unbounded();
        // The receiver is deliberately not drained while the worker
        // runs: with the old bounded(8) + blocking sends this would
        // deadlock; completion itself is the assertion.
        let finished = run_turn_active(
            &work,
            &BurstProvider,
            None,
            "engine instructions",
            "instructions",
            &Arc::new(AtomicBool::new(false)),
            "test-token",
            &Arc::new(AtomicBool::new(false)),
            notices,
        )
        .unwrap();
        assert!(finished.undelivered_steer_ids.is_empty());
        let mut permissions = 0;
        while let Ok(notice) = notices_rx.try_recv() {
            if matches!(notice, TurnNotice::Permission(_)) {
                permissions += 1;
            }
        }
        assert_eq!(permissions, 24);
    }
}
