use crate::{
    codex_connection::{AccountWorkspace, CodexMode},
    managed_codex::{self, RuntimeProgress},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    io,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex, MutexGuard, TryLockError,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};
use zeroize::Zeroize;

pub mod oauth;
// Compiled on Unix for production use; on Windows it is compiled only for
// tests so the fake-backend migration proofs run there too (RF-046).
#[cfg(any(unix, test))]
mod key_wrap;
#[cfg_attr(unix, path = "codex_account/unix_storage.rs")]
mod storage;

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Registration {
    pub(crate) client_id: String,
    pub(crate) subject: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) email: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Session {
    #[serde(flatten)]
    pub(crate) registration: Registration,
    pub(crate) access_token: String,
    pub(crate) refresh_token: String,
    pub(crate) expires_at: u64,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.access_token.zeroize();
        self.refresh_token.zeroize();
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountData {
    pub(crate) host_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) registration: Option<Registration>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) session: Option<Session>,
}

impl AccountData {
    pub fn load(profile: &Path) -> io::Result<Option<Self>> {
        storage::load(profile)
    }

    pub fn save(&self, profile: &Path) -> io::Result<()> {
        storage::save(profile, self)
    }
}

pub struct CodexAccount {
    profile: PathBuf,
    directory: PathBuf,
    operation: Mutex<()>,
    active: AtomicUsize,
}

pub struct AccountStatus {
    pub mode: CodexMode,
    pub installed: bool,
    pub signed_in: bool,
    pub email: Option<String>,
    pub has_registration: bool,
    pub remembered: Option<String>,
}

pub struct CodexConnection {
    account: Arc<CodexAccount>,
    workspace: AccountWorkspace,
    executable: PathBuf,
    session: Session,
}

impl Drop for CodexConnection {
    fn drop(&mut self) {
        self.account.active.fetch_sub(1, Ordering::AcqRel);
    }
}

impl CodexAccount {
    pub fn new(profile: PathBuf) -> Self {
        Self {
            directory: profile.join("codex-account"),
            profile,
            operation: Mutex::new(()),
            active: AtomicUsize::new(0),
        }
    }

    pub fn mode(&self) -> CodexMode {
        CodexMode::load(&self.profile)
    }

    pub fn status(&self) -> io::Result<AccountStatus> {
        let data = AccountData::load(&self.profile)?;
        let session = data.as_ref().and_then(|data| data.session.as_ref());
        let registration = data.as_ref().and_then(|data| data.registration.as_ref());
        Ok(AccountStatus {
            mode: self.mode(),
            installed: managed_codex::executable(&self.directory).is_some(),
            signed_in: session.is_some(),
            email: session.and_then(|session| session.registration.email.clone()),
            has_registration: registration.is_some(),
            remembered: registration.and_then(|registration| registration.email.clone()),
        })
    }

    pub fn select(&self, mode: CodexMode) -> io::Result<()> {
        let _operation = self.setup_operation()?;
        mode.save(&self.profile)
    }

    pub fn sign_in(
        &self,
        new_registration: bool,
        open_browser: impl FnOnce(&str) -> io::Result<()>,
        cancel: &AtomicBool,
        progress: impl FnMut(RuntimeProgress),
    ) -> io::Result<()> {
        let _operation = self.setup_operation()?;
        if self.mode() != CodexMode::Account {
            return Err(io::Error::other(
                "Select ChatGPT account in Refract Settings first.",
            ));
        }
        let runtime_missing = managed_codex::executable(&self.directory).is_none();
        if runtime_missing {
            managed_codex::install(&self.directory, cancel, progress)?;
        }
        let mut data = match AccountData::load(&self.profile)? {
            Some(data) => data,
            None => {
                let data = AccountData {
                    host_id: format!("urn:uuid:{}", uuid::Uuid::new_v4()),
                    registration: None,
                    session: None,
                };
                data.save(&self.profile)?;
                data
            }
        };
        if data.session.is_some() {
            if runtime_missing && !new_registration {
                return Ok(());
            }
            return Err(io::Error::other(
                "Sign out before connecting another account.",
            ));
        }
        let registration = data.registration.as_ref().filter(|_| !new_registration);
        let session = oauth::authorize(&data.host_id, registration, open_browser, cancel)
            .map_err(auth_error)?;
        if cancel.load(Ordering::Relaxed) {
            return Err(auth_error(oauth::Error::Cancelled));
        }
        data.registration = Some(session.registration.clone());
        data.session = Some(session);
        data.save(&self.profile)
    }

    pub fn sign_out(&self, cancel: &AtomicBool) -> io::Result<bool> {
        let _operation = self.setup_operation()?;
        if self.active.load(Ordering::Acquire) != 0 {
            return Err(io::Error::other(
                "Wait for the Codex response before signing out.",
            ));
        }
        let Some(mut data) = AccountData::load(&self.profile)? else {
            return Ok(true);
        };
        let Some(session) = data.session.take() else {
            return Ok(true);
        };
        let revoked = oauth::revoke(&session, cancel);
        data.save(&self.profile)?;
        Ok(revoked)
    }

    pub fn connection(self: &Arc<Self>, cancel: &AtomicBool) -> io::Result<CodexConnection> {
        let _operation = self.setup_operation()?;
        let executable = managed_codex::executable(&self.directory).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "Set up the Codex runtime under Codex connection in Refract Settings.",
            )
        })?;
        let mut data = AccountData::load(&self.profile)
            .map_err(storage_error)?
            .filter(|data| data.session.is_some())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "Sign in with ChatGPT in Refract Settings.",
                )
            })?;
        let previous = data.session.as_ref().expect("checked session");
        let current = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_millis() as u64);
        if previous.expires_at.saturating_sub(current) <= 120_000 {
            match oauth::renew(previous, cancel) {
                Ok(session) => {
                    data.session = Some(session);
                    data.save(&self.profile).map_err(storage_error)?;
                }
                Err(error @ oauth::Error::SignInRequired(_)) => {
                    data.session = None;
                    data.save(&self.profile).map_err(storage_error)?;
                    return Err(auth_error(error));
                }
                Err(error) => return Err(auth_error(error)),
            }
        }
        let session = data.session.take().expect("checked account connection");
        let workspace = AccountWorkspace::prepare(&self.profile, &session.registration.client_id)
            .map_err(storage_error)?;
        self.active.fetch_add(1, Ordering::AcqRel);
        Ok(CodexConnection {
            account: self.clone(),
            workspace,
            executable,
            session,
        })
    }

    fn setup_operation(&self) -> io::Result<MutexGuard<'_, ()>> {
        match self.operation.try_lock() {
            Ok(guard) => Ok(guard),
            Err(TryLockError::WouldBlock) => Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "Codex setup is already in progress.",
            )),
            Err(TryLockError::Poisoned(_)) => {
                Err(io::Error::other("Restart Refract to finish Codex setup."))
            }
        }
    }
}

impl CodexConnection {
    pub fn account_key(&self) -> &str {
        self.workspace.key()
    }

    /// Stable identity of the process this connection would spawn, for
    /// warm-session keys. The access token is baked into the process
    /// environment at spawn and renewed near expiry by
    /// `CodexAccount::connection`, so the identity must change with it —
    /// by SHA-256 digest only, never the raw token.
    pub fn warm_discriminator(&self) -> String {
        warm_discriminator_for(
            self.account_key(),
            &self.executable,
            &self.session.access_token,
        )
    }

    pub fn app_server_command(&self, workspace: &Path) -> io::Result<Command> {
        self.workspace
            .app_server_command(&self.executable, workspace, &self.session.access_token)
    }
}

fn warm_discriminator_for(account_key: &str, executable: &Path, access_token: &str) -> String {
    format!(
        "codex-account:{account_key}:{}:{}",
        executable.display(),
        Sha256::digest(access_token.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    )
}

/// Storage/workspace failures inside `connection()` are not sign-in
/// problems, whatever kind the underlying filesystem error had; keep them
/// out of the typed AuthRequired setup classification.
fn storage_error(error: io::Error) -> io::Error {
    io::Error::other(error)
}

fn auth_error(error: oauth::Error) -> io::Error {
    let kind = match error {
        oauth::Error::Cancelled => io::ErrorKind::Interrupted,
        oauth::Error::SignInRequired(_) => io::ErrorKind::PermissionDenied,
        oauth::Error::Failed(_) => io::ErrorKind::Other,
    };
    io::Error::new(kind, error)
}

#[cfg(test)]
mod tests {
    use super::warm_discriminator_for;
    use std::path::Path;

    #[test]
    #[cfg(all(
        feature = "codex-account",
        any(windows, target_os = "macos", target_os = "linux"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    fn cancelled_sign_in_stops_runtime_setup_before_opening_the_browser() {
        use super::{CodexAccount, CodexMode};
        use std::{io, sync::atomic::AtomicBool};

        let profile = tempfile::tempdir().unwrap();
        let account = CodexAccount::new(profile.path().to_path_buf());
        account.select(CodexMode::Account).unwrap();
        assert!(!account.status().unwrap().installed);

        let error = account
            .sign_in(
                false,
                |_| panic!("cancelled setup opened the browser"),
                &AtomicBool::new(true),
                |_| panic!("cancelled setup started downloading"),
            )
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert!(!account.status().unwrap().signed_in);
    }

    #[test]
    fn warm_discriminator_rotates_with_the_access_token_without_leaking_it() {
        let executable = Path::new("runtime/codex");
        let first = warm_discriminator_for("account-1", executable, "token-one");
        assert_eq!(
            first,
            warm_discriminator_for("account-1", executable, "token-one")
        );
        let renewed = warm_discriminator_for("account-1", executable, "token-two");
        assert_ne!(first, renewed);
        assert_ne!(
            first,
            warm_discriminator_for("account-2", executable, "token-one")
        );
        assert_ne!(
            first,
            warm_discriminator_for("account-1", Path::new("runtime/codex-v2"), "token-one")
        );
        assert!(!first.contains("token-one"));
        assert!(first.starts_with("codex-account:account-1:"));
    }
}
