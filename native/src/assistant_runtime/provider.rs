use super::{
    CodexTurnRequest, CodexUpdate, ProviderError,
    codex_catalog::discover_codex_models,
    opencode::{OpenCodeTurnRequest, catalog::discover_opencode_models, run_opencode},
    run_codex,
};
use crate::{
    assistant_launch::{CodexCli, OpenCodeCli},
    assistant_protocol::{CodexThreadOptions, ToolConnection},
};
use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::AtomicBool,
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
}

pub struct TurnReply {
    pub session_id: Option<String>,
    pub text: String,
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

    fn discover_models(
        &self,
        workspace: &Path,
        cancel: &AtomicBool,
    ) -> Result<Vec<CatalogModel>, CatalogError>;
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
                tools: request.tools,
                title_only: request.title_only,
            },
        },
        cancel,
        update,
    )
    .map(|reply| TurnReply {
        session_id: Some(reply.session_id),
        text: reply.text,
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
