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
        Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard, TryLockError,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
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
    operation: RwLock<()>,
    renewal: Mutex<()>,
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
            operation: RwLock::new(()),
            renewal: Mutex::new(()),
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
        // Shared with other connections but exclusive with interactive
        // setup: concurrent tabs/turns refreshing models on this shared
        // account must not fail just because another caller is loading it,
        // while sign-in/out still cannot interleave with the load, renew
        // and save below (or slip past its `active` guard in `sign_out`).
        let _operation = self.connection_operation()?;
        let executable = managed_codex::executable(&self.directory).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "Set up the Codex runtime under Codex connection in Refract Settings.",
            )
        })?;
        let mut data = load_session_data(&self.profile)?;
        if session_needs_renewal(data.session.as_ref().expect("checked session")) {
            data = self.renew_session(cancel)?;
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

    /// Renew the session only under the single-flight renewal lock,
    /// re-reading the account file after acquiring it: a concurrent
    /// connection may have just renewed (rotating the refresh token), and
    /// renewing again from the stale copy could be rejected as a replayed
    /// grant and clear the session.
    fn renew_session(&self, cancel: &AtomicBool) -> io::Result<AccountData> {
        let _renewal = self.renewal_operation(cancel)?;
        let mut data = load_session_data(&self.profile)?;
        if !session_needs_renewal(data.session.as_ref().expect("checked session")) {
            return Ok(data);
        }
        let previous = data.session.as_ref().expect("checked session");
        match oauth::renew(previous, cancel) {
            Ok(session) => {
                data.session = Some(session);
                data.save(&self.profile).map_err(storage_error)?;
                Ok(data)
            }
            Err(error @ oauth::Error::SignInRequired(_)) => {
                data.session = None;
                data.save(&self.profile).map_err(storage_error)?;
                Err(auth_error(error))
            }
            Err(error) => Err(auth_error(error)),
        }
    }

    fn setup_operation(&self) -> io::Result<RwLockWriteGuard<'_, ()>> {
        self.operation.try_write().map_err(operation_error)
    }

    fn connection_operation(&self) -> io::Result<RwLockReadGuard<'_, ()>> {
        self.operation.try_read().map_err(operation_error)
    }

    /// Wait for an in-flight renewal without blocking past cancellation:
    /// poll the single-flight lock so a cancelled caller unwinds promptly
    /// instead of waiting out the other caller's network renewal.
    fn renewal_operation(&self, cancel: &AtomicBool) -> io::Result<MutexGuard<'_, ()>> {
        loop {
            match self.renewal.try_lock() {
                Ok(guard) => return Ok(guard),
                Err(TryLockError::Poisoned(_)) => return Err(restart_setup_error()),
                Err(TryLockError::WouldBlock) => {
                    if cancel.load(Ordering::Relaxed) {
                        return Err(auth_error(oauth::Error::Cancelled));
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }
}

fn operation_error<T>(error: TryLockError<T>) -> io::Error {
    match error {
        TryLockError::WouldBlock => io::Error::new(
            io::ErrorKind::WouldBlock,
            "Codex setup is already in progress.",
        ),
        TryLockError::Poisoned(_) => restart_setup_error(),
    }
}

fn restart_setup_error() -> io::Error {
    io::Error::other("Restart Refract to finish Codex setup.")
}

fn load_session_data(profile: &Path) -> io::Result<AccountData> {
    AccountData::load(profile)
        .map_err(storage_error)?
        .filter(|data| data.session.is_some())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Sign in with ChatGPT in Refract Settings.",
            )
        })
}

fn session_needs_renewal(session: &Session) -> bool {
    let current = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64);
    session.expires_at.saturating_sub(current) <= 120_000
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
    fn concurrent_connections_share_access_while_setup_fails_fast() {
        use super::CodexAccount;
        use std::{
            io,
            path::PathBuf,
            sync::{Arc, mpsc},
        };

        // Lock helpers only: no account files are read or written.
        let account = Arc::new(CodexAccount::new(PathBuf::from("profile")));
        // One tab is inside `connection()`; another tab's model refresh or
        // turn on the shared account must still get in immediately.
        let connection = account.connection_operation().unwrap();
        let (send, recv) = mpsc::channel();
        let contender = Arc::clone(&account);
        let thread = std::thread::spawn(move || {
            send.send(
                contender
                    .connection_operation()
                    .map(|_| ())
                    .map_err(|error| error.kind()),
            )
            .unwrap();
            send.send(
                contender
                    .setup_operation()
                    .map(|_| ())
                    .map_err(|error| error.kind()),
            )
            .unwrap();
        });
        assert_eq!(recv.recv().unwrap(), Ok(()));
        assert_eq!(recv.recv().unwrap(), Err(io::ErrorKind::WouldBlock));
        thread.join().unwrap();
        drop(connection);

        // While interactive setup holds the lock, both setup and
        // connections keep failing fast instead of queueing.
        let _setup = account.setup_operation().unwrap();
        let (send, recv) = mpsc::channel();
        let contender = Arc::clone(&account);
        let thread = std::thread::spawn(move || {
            send.send(
                contender
                    .connection_operation()
                    .map(|_| ())
                    .map_err(|error| error.kind()),
            )
            .unwrap();
            send.send(
                contender
                    .setup_operation()
                    .map(|_| ())
                    .map_err(|error| error.kind()),
            )
            .unwrap();
        });
        assert_eq!(recv.recv().unwrap(), Err(io::ErrorKind::WouldBlock));
        assert_eq!(recv.recv().unwrap(), Err(io::ErrorKind::WouldBlock));
        thread.join().unwrap();
    }

    #[test]
    fn renewal_wait_unwinds_on_cancel_then_acquires_once_released() {
        use super::CodexAccount;
        use std::{
            io,
            path::PathBuf,
            sync::{
                Arc,
                atomic::{AtomicBool, Ordering},
                mpsc,
            },
        };

        let account = Arc::new(CodexAccount::new(PathBuf::from("profile")));
        let never = AtomicBool::new(false);
        let holder = account.renewal_operation(&never).unwrap();

        let cancel = Arc::new(AtomicBool::new(false));
        let (send, recv) = mpsc::channel();
        let waiter = Arc::clone(&account);
        let waiter_cancel = Arc::clone(&cancel);
        let thread = std::thread::spawn(move || {
            send.send(
                waiter
                    .renewal_operation(&waiter_cancel)
                    .map(|_| ())
                    .map_err(|error| error.kind()),
            )
            .unwrap();
        });
        cancel.store(true, Ordering::Release);
        assert_eq!(recv.recv().unwrap(), Err(io::ErrorKind::Interrupted));
        thread.join().unwrap();

        drop(holder);
        assert!(account.renewal_operation(&never).is_ok());
    }

    #[test]
    fn session_renewal_threshold_is_unchanged() {
        use super::{Registration, Session, session_needs_renewal};

        let session = |expires_at| Session {
            registration: Registration {
                client_id: "client".into(),
                subject: "subject".into(),
                email: None,
            },
            access_token: "access".into(),
            refresh_token: "refresh".into(),
            expires_at,
        };
        assert!(!session_needs_renewal(&session(u64::MAX)));
        assert!(session_needs_renewal(&session(0)));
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
        // The token digest is zero-padded lowercase hex (the digest of
        // "abc" contains 01, 03, 00 and 05 bytes), matching the rendering
        // used before the sha2 0.11 bump.
        let abc = warm_discriminator_for("account-1", executable, "abc");
        assert!(abc.ends_with(":ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"));
    }
}
