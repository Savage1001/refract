use super::{
    CodexTurnRequest, CodexUpdate, ProviderError, SteerInput, WarmAssistantPool, WarmKey,
    codex_catalog::discover_codex_models,
    opencode::{OpenCodeTurnRequest, catalog::discover_opencode_models, run_opencode},
    run_codex,
    warm::with_warm_session,
};
use crate::{
    assistant_launch::{CodexCli, OpenCodeCli},
    assistant_protocol::{CodexThreadOptions, ToolConnection},
};
use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::{atomic::AtomicBool, mpsc::Receiver},
};

pub struct TurnRequest<'a> {
    pub cwd: &'a Path,
    pub session_id: Option<&'a str>,
    pub prompt: &'a str,
    pub images: &'a [PathBuf],
    pub model: Option<&'a str>,
    pub effort: Option<&'a str>,
    pub fast_mode: Option<bool>,
    pub developer_instructions: Option<&'a str>,
    pub tools: Option<ToolConnection<'a>>,
    pub title_only: bool,
    /// Prepared steers submitted while this turn runs. Codex delivers
    /// them live via `turn/steer` when supported; process-per-turn
    /// providers leave them queued and the caller chains any leftovers
    /// (see [`TurnReply::undelivered_steers`]) as a follow-up turn.
    pub steer_rx: Option<&'a Receiver<SteerInput>>,
}

pub struct TurnReply {
    pub session_id: Option<String>,
    pub text: String,
    /// Steers not delivered into this turn. They remain persisted in
    /// history; the caller runs them next on the same session.
    pub undelivered_steers: Vec<SteerInput>,
}

pub struct CatalogModel {
    pub id: String,
    pub canonical_id: String,
    pub display_name: String,
    pub description: String,
    pub efforts: Vec<String>,
    pub effort_labels: Vec<(String, String)>,
    pub default_effort: Option<String>,
    pub is_default: bool,
}

pub enum CatalogError {
    Connection(ProviderError),
    Catalog(ProviderError),
}

impl CatalogError {
    pub fn message(&self) -> &str {
        match self {
            Self::Connection(error) | Self::Catalog(error) => error.message(),
        }
    }

    pub fn is_auth_required(&self) -> bool {
        matches!(self, Self::Connection(error) if error.is_auth_required())
    }
}

pub trait AssistantProvider {
    fn account_key(&self) -> Option<&str> {
        None
    }

    fn run_turn(
        &self,
        request: TurnRequest<'_>,
        cancel: &AtomicBool,
        update: &mut dyn FnMut(CodexUpdate<'_>),
    ) -> Result<TurnReply, ProviderError>;

    /// Run a conversational turn, reusing a warm provider process from
    /// `pool` when one matches this provider and project. The default
    /// tears any warm process down (provider/mode change) and runs cold;
    /// only the long-lived Codex app-server overrides this, because the
    /// OpenCode and Antigravity CLIs are process-per-turn by design and
    /// their per-turn tool credentials are baked into the spawned process.
    fn run_turn_warm(
        &self,
        pool: &WarmAssistantPool<super::CodexWarmSession>,
        request: TurnRequest<'_>,
        cancel: &AtomicBool,
        update: &mut dyn FnMut(CodexUpdate<'_>),
    ) -> Result<TurnReply, ProviderError> {
        pool.invalidate();
        self.run_turn(request, cancel, update)
    }

    fn discover_models(
        &self,
        workspace: &Path,
        cancel: &AtomicBool,
    ) -> Result<Vec<CatalogModel>, CatalogError>;
}

fn codex_turn_request<'a>(
    account_connection: bool,
    request: &TurnRequest<'a>,
) -> CodexTurnRequest<'a> {
    CodexTurnRequest {
        account_connection,
        session_id: request.session_id,
        prompt: request.prompt,
        images: request.images,
        options: CodexThreadOptions {
            model: request.model,
            reasoning_effort: request.effort,
            fast_mode: request.fast_mode,
            developer_instructions: request.developer_instructions,
            tools: request.tools.as_ref().map(|tools| ToolConnection {
                url: tools.url,
                token: tools.token,
            }),
            title_only: request.title_only,
        },
        steer_rx: request.steer_rx,
    }
}

fn codex_turn(
    command: Command,
    account_connection: bool,
    request: TurnRequest<'_>,
    cancel: &AtomicBool,
    update: &mut dyn FnMut(CodexUpdate<'_>),
) -> Result<TurnReply, ProviderError> {
    run_codex(
        command,
        codex_turn_request(account_connection, &request),
        cancel,
        update,
    )
    .map(|reply| TurnReply {
        session_id: Some(reply.session_id),
        text: reply.text,
        undelivered_steers: reply.undelivered_steers,
    })
}

#[allow(clippy::too_many_arguments)]
fn warm_codex_turn(
    pool: &WarmAssistantPool<super::CodexWarmSession>,
    key: WarmKey,
    spawn: impl FnOnce() -> Result<super::CodexWarmSession, ProviderError>,
    account_connection: bool,
    request: TurnRequest<'_>,
    cancel: &AtomicBool,
    update: &mut dyn FnMut(CodexUpdate<'_>),
) -> Result<TurnReply, ProviderError> {
    with_warm_session(
        pool,
        &key,
        spawn,
        |session| {
            session.run_turn(
                codex_turn_request(account_connection, &request),
                cancel,
                update,
            )
        },
        cancel,
    )
    .map(|reply| TurnReply {
        session_id: Some(reply.session_id),
        text: reply.text,
        undelivered_steers: reply.undelivered_steers,
    })
}

fn codex_models(
    command: Command,
    account_connection: bool,
    cancel: &AtomicBool,
) -> Result<Vec<CatalogModel>, CatalogError> {
    discover_codex_models(command, account_connection, cancel)
        .map_err(CatalogError::Catalog)
        .map(|models| {
            models
                .into_iter()
                .map(|model| CatalogModel {
                    id: model.id,
                    canonical_id: model.model,
                    display_name: model.display_name,
                    description: model.description,
                    efforts: model
                        .supported_reasoning_efforts
                        .into_iter()
                        .map(|effort| effort.effort)
                        .collect(),
                    effort_labels: Vec::new(),
                    default_effort: model.default_reasoning_effort,
                    is_default: model.is_default,
                })
                .collect()
        })
}

impl AssistantProvider for CodexCli {
    fn run_turn(
        &self,
        request: TurnRequest<'_>,
        cancel: &AtomicBool,
        update: &mut dyn FnMut(CodexUpdate<'_>),
    ) -> Result<TurnReply, ProviderError> {
        codex_turn(
            self.app_server_command(request.cwd),
            false,
            request,
            cancel,
            update,
        )
    }

    fn run_turn_warm(
        &self,
        pool: &WarmAssistantPool<super::CodexWarmSession>,
        request: TurnRequest<'_>,
        cancel: &AtomicBool,
        update: &mut dyn FnMut(CodexUpdate<'_>),
    ) -> Result<TurnReply, ProviderError> {
        let cwd = request.cwd.to_path_buf();
        warm_codex_turn(
            pool,
            WarmKey::new(request.cwd, self.warm_discriminator()),
            || super::CodexWarmSession::spawn(self.app_server_command(&cwd)),
            false,
            request,
            cancel,
            update,
        )
    }

    fn discover_models(
        &self,
        workspace: &Path,
        cancel: &AtomicBool,
    ) -> Result<Vec<CatalogModel>, CatalogError> {
        codex_models(self.app_server_command(workspace), false, cancel)
    }
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
impl AssistantProvider for crate::codex_account::CodexConnection {
    fn account_key(&self) -> Option<&str> {
        Some(self.account_key())
    }

    fn run_turn(
        &self,
        request: TurnRequest<'_>,
        cancel: &AtomicBool,
        update: &mut dyn FnMut(CodexUpdate<'_>),
    ) -> Result<TurnReply, ProviderError> {
        let command = self
            .app_server_command(request.cwd)
            .map_err(ProviderError::from_setup_io)?;
        codex_turn(command, true, request, cancel, update)
    }

    fn run_turn_warm(
        &self,
        pool: &WarmAssistantPool<super::CodexWarmSession>,
        request: TurnRequest<'_>,
        cancel: &AtomicBool,
        update: &mut dyn FnMut(CodexUpdate<'_>),
    ) -> Result<TurnReply, ProviderError> {
        let cwd = request.cwd.to_path_buf();
        warm_codex_turn(
            pool,
            WarmKey::new(request.cwd, self.warm_discriminator()),
            || {
                let command = self
                    .app_server_command(&cwd)
                    .map_err(ProviderError::from_setup_io)?;
                super::CodexWarmSession::spawn(command)
            },
            true,
            request,
            cancel,
            update,
        )
    }

    fn discover_models(
        &self,
        workspace: &Path,
        cancel: &AtomicBool,
    ) -> Result<Vec<CatalogModel>, CatalogError> {
        let command = self
            .app_server_command(workspace)
            .map_err(|error| CatalogError::Connection(ProviderError::from_setup_io(error)))?;
        codex_models(command, true, cancel)
    }
}

impl AssistantProvider for OpenCodeCli {
    fn run_turn(
        &self,
        request: TurnRequest<'_>,
        cancel: &AtomicBool,
        update: &mut dyn FnMut(CodexUpdate<'_>),
    ) -> Result<TurnReply, ProviderError> {
        run_opencode(
            self,
            OpenCodeTurnRequest {
                cwd: request.cwd,
                session_id: request.session_id,
                prompt: request.prompt,
                images: request.images,
                model: request.model,
                variant: request.effort,
                tools: request.tools,
                title_only: request.title_only,
            },
            cancel,
            update,
        )
        .map(|reply| TurnReply {
            session_id: reply.session_id,
            text: reply.text,
            // OpenCode is process-per-turn: queued steers stay in the
            // caller's channel for chaining after this turn.
            undelivered_steers: Vec::new(),
        })
    }

    fn discover_models(
        &self,
        workspace: &Path,
        cancel: &AtomicBool,
    ) -> Result<Vec<CatalogModel>, CatalogError> {
        discover_opencode_models(self, workspace, cancel)
            .map_err(CatalogError::Catalog)
            .map(|models| {
                models
                    .into_iter()
                    .map(|model| CatalogModel {
                        canonical_id: model.id.clone(),
                        id: model.id,
                        display_name: model.name,
                        description: String::new(),
                        efforts: model.variants,
                        effort_labels: Vec::new(),
                        default_effort: None,
                        is_default: false,
                    })
                    .collect()
            })
    }
}
