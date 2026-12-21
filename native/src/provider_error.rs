use std::{
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::Path,
    process::ExitStatus,
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

/// Bounded redacted stderr tail attached to provider failures.
pub(crate) const DIAGNOSTICS_LIMIT: usize = 12 * 1024;
const MAX_LOG_BYTES: u64 = 256 * 1024;
const MAX_ENTRY_DIAGNOSTICS: usize = 8 * 1024;
const MAX_ENTRY_MESSAGE: usize = 8 * 1024;
const MAX_ENTRY_SESSION: usize = 256;
const LOG_FILE: &str = "provider-diagnostics.log";
static LOG_WRITE: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProviderErrorKind {
    Cancelled,
    /// The provider needs setup before it can be used (missing runtime,
    /// sign-in, ended session, unsupported platform). This is the typed
    /// replacement for matching human-readable setup messages.
    AuthRequired,
    SessionMissing,
    Timeout,
    Protocol,
    Spawn,
    Other,
}

impl ProviderErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cancelled => "cancelled",
            Self::AuthRequired => "auth_required",
            Self::SessionMissing => "session_missing",
            Self::Timeout => "timeout",
            Self::Protocol => "protocol",
            Self::Spawn => "spawn",
            Self::Other => "other",
        }
    }
}

/// Typed provider failure. `message` is the only part shown to users or
/// persisted into chat history; `diagnostics` carries a bounded, redacted
/// stderr tail plus exit status for the diagnostics log.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProviderError {
    kind: ProviderErrorKind,
    message: String,
    session_id: Option<String>,
    diagnostics: Option<String>,
    exit_code: Option<i32>,
    io_kind: Option<io::ErrorKind>,
    /// Steers already persisted by the caller but not delivered into
    /// the failed turn. Carried on the error (like `session_id`) so the
    /// caller can recover them into the draft instead of losing them.
    undelivered_steers: Vec<crate::assistant_runtime::SteerInput>,
}

impl ProviderError {
    pub fn new(kind: ProviderErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            session_id: None,
            diagnostics: None,
            exit_code: None,
            io_kind: None,
            undelivered_steers: Vec::new(),
        }
    }

    pub fn cancelled() -> Self {
        Self::new(
            ProviderErrorKind::Cancelled,
            "Assistant operation cancelled.",
        )
    }

    pub fn auth_required(message: impl Into<String>) -> Self {
        Self::new(ProviderErrorKind::AuthRequired, message)
    }

    pub fn timeout(message: impl Into<String>) -> Self {
        Self::new(ProviderErrorKind::Timeout, message)
    }

    pub fn protocol(message: impl Into<String>) -> Self {
        Self::new(ProviderErrorKind::Protocol, message)
    }

    pub fn spawn(message: impl Into<String>) -> Self {
        Self::new(ProviderErrorKind::Spawn, message)
    }

    pub fn other(message: impl Into<String>) -> Self {
        Self::new(ProviderErrorKind::Other, message)
    }

    /// Map an `io` error, preserving its kind as classification where the
    /// mapping is unambiguous.
    pub fn from_io(error: io::Error) -> Self {
        let kind = match error.kind() {
            io::ErrorKind::Interrupted => ProviderErrorKind::Cancelled,
            io::ErrorKind::TimedOut => ProviderErrorKind::Timeout,
            _ => ProviderErrorKind::Other,
        };
        Self::new(kind, error.to_string()).with_io_kind(error.kind())
    }

    /// Map an `io` error from provider setup (account connection, runtime
    /// command construction). Permission, missing-runtime, and unsupported
    /// failures are setup problems and become [`Self::auth_required`]
    /// signals regardless of their message text.
    pub fn from_setup_io(error: io::Error) -> Self {
        let kind = match error.kind() {
            io::ErrorKind::PermissionDenied
            | io::ErrorKind::NotFound
            | io::ErrorKind::Unsupported => ProviderErrorKind::AuthRequired,
            io::ErrorKind::Interrupted => ProviderErrorKind::Cancelled,
            io::ErrorKind::TimedOut => ProviderErrorKind::Timeout,
            _ => ProviderErrorKind::Other,
        };
        Self::new(kind, error.to_string()).with_io_kind(error.kind())
    }

    pub(crate) fn with_io_kind(mut self, io_kind: io::ErrorKind) -> Self {
        self.io_kind = Some(io_kind);
        self
    }

    pub fn with_session(mut self, session_id: Option<String>) -> Self {
        self.session_id = session_id;
        self
    }

    pub fn with_undelivered_steers(
        mut self,
        undelivered_steers: Vec<crate::assistant_runtime::SteerInput>,
    ) -> Self {
        self.undelivered_steers = undelivered_steers;
        self
    }

    pub fn undelivered_steers(&self) -> &[crate::assistant_runtime::SteerInput] {
        &self.undelivered_steers
    }

    pub fn with_diagnostics(mut self, diagnostics: Option<String>) -> Self {
        self.diagnostics = diagnostics;
        self
    }

    pub fn with_exit_code(mut self, exit_code: Option<i32>) -> Self {
        self.exit_code = exit_code;
        self
    }

    pub fn kind(&self) -> ProviderErrorKind {
        self.kind
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    pub fn diagnostics(&self) -> Option<&str> {
        self.diagnostics.as_deref()
    }

    pub fn exit_code(&self) -> Option<i32> {
        self.exit_code
    }

    pub fn io_kind(&self) -> Option<io::ErrorKind> {
        self.io_kind
    }

    pub fn is_cancelled(&self) -> bool {
        self.kind == ProviderErrorKind::Cancelled
    }

    pub fn is_auth_required(&self) -> bool {
        self.kind == ProviderErrorKind::AuthRequired
    }

    /// Text safe to persist into chat history. Diagnostics are never
    /// included, so raw provider stderr cannot reach the history file.
    pub fn history_message(&self) -> String {
        self.message.clone()
    }

    /// Convert back to an `io` error at boundaries that still speak `io`
    /// (turn/title preparation). Session and diagnostics are dropped there.
    pub fn into_io_error(self) -> io::Error {
        let kind = self.io_kind.unwrap_or(match self.kind {
            ProviderErrorKind::Cancelled => io::ErrorKind::Interrupted,
            ProviderErrorKind::AuthRequired => io::ErrorKind::PermissionDenied,
            ProviderErrorKind::SessionMissing => io::ErrorKind::NotFound,
            ProviderErrorKind::Timeout => io::ErrorKind::TimedOut,
            ProviderErrorKind::Protocol | ProviderErrorKind::Spawn | ProviderErrorKind::Other => {
                io::ErrorKind::Other
            }
        });
        io::Error::new(kind, self.message)
    }
}

impl fmt::Display for ProviderError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ProviderError {}

/// Replace known secrets and `Bearer` credentials in diagnostics text.
pub fn redact_secrets(text: &str, secrets: &[&str]) -> String {
    let mut redacted = text.to_owned();
    for secret in secrets {
        if !secret.is_empty() {
            redacted = redacted.replace(secret, "[redacted]");
        }
    }
    redact_bearer_tokens(&redacted)
}

fn redact_bearer_tokens(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut result = String::with_capacity(text.len());
    let mut cursor = 0;
    let mut index = 0;
    while index + 6 <= bytes.len() {
        if bytes[index..index + 6].eq_ignore_ascii_case(b"bearer")
            && text[..index]
                .chars()
                .next_back()
                .is_none_or(|ch| !ch.is_alphanumeric() && ch != '_')
        {
            let mut token_start = index + 6;
            if token_start < bytes.len() && matches!(bytes[token_start], b' ' | b'\t') {
                while token_start < bytes.len() && matches!(bytes[token_start], b' ' | b'\t') {
                    token_start += 1;
                }
                let mut token_end = token_start;
                while token_end < bytes.len()
                    && !bytes[token_end].is_ascii_whitespace()
                    && !matches!(bytes[token_end], b'"' | b'\'' | b',' | b';')
                {
                    token_end += 1;
                }
                if token_end > token_start {
                    result.push_str(&text[cursor..token_start]);
                    result.push_str("[redacted]");
                    cursor = token_end;
                    index = token_end;
                    continue;
                }
            }
        }
        index += text[index..].chars().next().map_or(1, char::len_utf8);
    }
    result.push_str(&text[cursor..]);
    result
}

pub(crate) fn bounded_tail_text(bytes: &[u8], limit: usize) -> String {
    let tail = if bytes.len() > limit {
        &bytes[bytes.len() - limit..]
    } else {
        bytes
    };
    String::from_utf8_lossy(tail).trim().to_owned()
}

fn exit_label(status: &ExitStatus) -> String {
    match status.code() {
        Some(code) => format!("exit code {code}"),
        None => format!("{status}"),
    }
}

/// Build bounded, redacted diagnostics from an exit status and stderr tail.
pub(crate) fn diagnostics_text(
    status: Option<&ExitStatus>,
    stderr: &[u8],
    secrets: &[&str],
) -> String {
    let mut diagnostics = String::new();
    if let Some(status) = status {
        diagnostics.push_str(&format!("exit status: {}\n", exit_label(status)));
    }
    let tail = bounded_tail_text(stderr, DIAGNOSTICS_LIMIT);
    if !tail.is_empty() {
        diagnostics.push_str("stderr tail:\n");
        diagnostics.push_str(&redact_secrets(&tail, secrets));
    }
    diagnostics.trim().to_owned()
}

/// Append one failure entry to the bounded diagnostics log under the
/// profile directory. The log rotates to `provider-diagnostics.log.1`
/// before it would grow past the cap.
pub fn append_provider_diagnostic(
    profile: &Path,
    provider: &str,
    error: &ProviderError,
) -> io::Result<()> {
    append_provider_diagnostic_with_limit(profile, provider, error, MAX_LOG_BYTES)
}

fn append_provider_diagnostic_with_limit(
    profile: &Path,
    provider: &str,
    error: &ProviderError,
    max_bytes: u64,
) -> io::Result<()> {
    let entry = format_entry(provider, error);
    let _write = LOG_WRITE
        .lock()
        .map_err(|_| io::Error::other("Diagnostics log is unavailable"))?;
    fs::create_dir_all(profile)?;
    let path = profile.join(LOG_FILE);
    match fs::symlink_metadata(&path) {
        Ok(metadata) if crate::project_management::is_link(&metadata) || !metadata.is_file() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Unsafe provider diagnostics log",
            ));
        }
        Ok(metadata) if metadata.len().saturating_add(entry.len() as u64) > max_bytes => {
            rotate_log(&path)?;
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let mut file = open_log(&path)?;
    file.write_all(entry.as_bytes())?;
    file.sync_all()
}

fn open_log(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).create(true).append(true);
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Provider diagnostics log is not private",
            ));
        }
    }
    if !metadata.is_file()
        || crate::project_management::is_link(&metadata)
        || !crate::project_management::has_one_link(&file)?
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Unsafe provider diagnostics log",
        ));
    }
    Ok(file)
}

/// Keep the head of a log field, on a char boundary, so one entry can
/// never grow the log file past its cap by itself.
fn bound_head(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

fn rotate_log(path: &Path) -> io::Result<()> {
    let backup = path.with_extension("log.1");
    let _ = fs::remove_file(&backup);
    fs::rename(path, backup)
}

fn format_entry(provider: &str, error: &ProviderError) -> String {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs());
    let provider: String = provider.chars().filter(|c| !c.is_control()).collect();
    let session = error.session_id().map_or_else(String::new, |session| {
        let session: String = session
            .chars()
            .map(|c| if c.is_control() { '-' } else { c })
            .collect();
        bound_head(&session, MAX_ENTRY_SESSION)
    });
    let exit = error
        .exit_code()
        .map_or_else(|| "-".to_owned(), |code| code.to_string());
    let message = bound_head(&redact_secrets(error.message(), &[]), MAX_ENTRY_MESSAGE);
    let mut entry = format!(
        "[{timestamp}] provider={provider} kind={} exit={exit} session={session}\n{message}\n",
        error.kind().as_str(),
    );
    if let Some(diagnostics) = error.diagnostics() {
        let bounded = if diagnostics.len() > MAX_ENTRY_DIAGNOSTICS {
            bounded_tail_text(diagnostics.as_bytes(), MAX_ENTRY_DIAGNOSTICS)
        } else {
            diagnostics.to_owned()
        };
        entry.push_str(&redact_secrets(bounded.trim(), &[]));
        entry.push('\n');
    }
    entry.push_str("---\n");
    entry
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn maps_io_kinds_without_trusting_message_text() {
        let auth = ProviderError::from_setup_io(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Completely reworded setup problem",
        ));
        assert_eq!(auth.kind(), ProviderErrorKind::AuthRequired);
        assert!(auth.is_auth_required());
        assert_eq!(auth.io_kind(), Some(io::ErrorKind::PermissionDenied));

        let missing = ProviderError::from_setup_io(io::Error::new(
            io::ErrorKind::NotFound,
            "Download the Codex runtime in Refract Settings.",
        ));
        assert_eq!(missing.kind(), ProviderErrorKind::AuthRequired);

        let cancelled = ProviderError::from_io(io::Error::new(io::ErrorKind::Interrupted, "stop"));
        assert_eq!(cancelled.kind(), ProviderErrorKind::Cancelled);
        assert!(cancelled.is_cancelled());

        let timed_out = ProviderError::from_io(io::Error::new(io::ErrorKind::TimedOut, "slow"));
        assert_eq!(timed_out.kind(), ProviderErrorKind::Timeout);

        let generic = ProviderError::from_io(io::Error::new(io::ErrorKind::InvalidData, "odd"));
        assert_eq!(generic.kind(), ProviderErrorKind::Other);
        assert_eq!(generic.message(), "odd");

        let io_error = ProviderError::auth_required("Sign in again").into_io_error();
        assert_eq!(io_error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(io_error.to_string(), "Sign in again");
    }

    #[test]
    fn redacts_exact_secrets_and_bearer_tokens() {
        let secrets = ["fixture-token", ""];
        assert_eq!(
            redact_secrets("failed with fixture-token and ok", &secrets),
            "failed with [redacted] and ok"
        );
        assert_eq!(
            redact_secrets("Authorization: Bearer abc123 failed", &[]),
            "Authorization: Bearer [redacted] failed"
        );
        assert_eq!(
            redact_secrets("plain bears herring", &[]),
            "plain bears herring"
        );
        assert_eq!(
            redact_secrets("error \u{00e9} Bearer token", &[]),
            "error \u{00e9} Bearer [redacted]"
        );
        assert_eq!(
            redact_secrets("mybearer secret foo_bearer secret", &[]),
            "mybearer secret foo_bearer secret"
        );
        assert_eq!(
            redact_secrets("\"Bearer secret-val\"", &[]),
            "\"Bearer [redacted]\""
        );
    }

    #[test]
    fn diagnostics_keep_exit_status_and_redact_the_tail() {
        let stderr = b"first line\nBearer secret-token-value exploded\n";
        let diagnostics = diagnostics_text(None, stderr, &["secret-token-value"]);
        assert!(diagnostics.contains("stderr tail:"));
        assert!(diagnostics.contains("exploded"));
        assert!(!diagnostics.contains("secret-token-value"));
        assert!(diagnostics.contains("[redacted]"));
    }

    #[test]
    fn history_message_never_includes_diagnostics() {
        let error = ProviderError::protocol("OpenCode exited with code 3")
            .with_diagnostics(Some("stderr tail:\nraw provider output".to_string()))
            .with_exit_code(Some(3));
        assert_eq!(error.history_message(), "OpenCode exited with code 3");
        assert_eq!(error.exit_code(), Some(3));
    }

    #[test]
    fn appends_bounded_diagnostics_and_rotates() {
        let profile = tempfile::tempdir().unwrap();
        let error = ProviderError::protocol("OpenCode exited with code 3")
            .with_diagnostics(Some("stderr tail:\nBearer abc123 exploded".to_string()))
            .with_exit_code(Some(3))
            .with_session(Some("session-1".into()));
        append_provider_diagnostic_with_limit(profile.path(), "opencode", &error, 512).unwrap();
        let log = profile.path().join(LOG_FILE);
        let contents = fs::read_to_string(&log).unwrap();
        assert!(contents.contains("provider=opencode kind=protocol exit=3"));
        assert!(contents.contains("session=session-1"));
        assert!(contents.contains("exploded"));
        assert!(!contents.contains("abc123"));

        for index in 0..8 {
            let error = ProviderError::other(format!("failure {index}"))
                .with_diagnostics(Some("tail".into()));
            append_provider_diagnostic_with_limit(profile.path(), "codex", &error, 512).unwrap();
        }
        assert!(profile.path().join("provider-diagnostics.log.1").is_file());
        assert!(fs::metadata(&log).unwrap().len() <= 512 + 256);
    }

    #[test]
    fn refuses_to_append_to_a_hard_link() {
        let profile = tempfile::tempdir().unwrap();
        let unrelated = profile.path().join("unrelated");
        fs::write(&unrelated, "original").unwrap();
        fs::hard_link(&unrelated, profile.path().join(LOG_FILE)).unwrap();
        let error = ProviderError::other("failure");
        assert!(append_provider_diagnostic(profile.path(), "codex", &error).is_err());
        assert_eq!(fs::read_to_string(unrelated).unwrap(), "original");
    }
}
