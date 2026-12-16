//! Google Drive OAuth for the desktop app.
//!
//! This is the installed-app flow: a loopback redirect on `127.0.0.1`, PKCE
//! with S256, and exactly one scope (`drive.appdata`). The refresh token is
//! kept by the platform credential facility in [`storage`], isolated from the
//! Codex account storage under `profile/codex-account`.
//!
//! Credentials are read from `REFRACT_GOOGLE_CLIENT_ID` and
//! `REFRACT_GOOGLE_CLIENT_SECRET` at runtime, with a compile-time
//! `option_env!` fallback for packaged builds. No client credentials are
//! embedded in source.

use crate::http_client::https_builder;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    io::Read,
    net::{Ipv4Addr, TcpListener},
    path::Path,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use url::{Url, form_urlencoded};
use zed_reqwest::{blocking::Client, redirect};
use zeroize::{Zeroize, Zeroizing};

mod loopback;
mod storage;

const AUTHORIZE: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN: &str = "https://oauth2.googleapis.com/token";
const SCOPE: &str = "https://www.googleapis.com/auth/drive.appdata";
const CLIENT_ID_ENV: &str = "REFRACT_GOOGLE_CLIENT_ID";
const CLIENT_SECRET_ENV: &str = "REFRACT_GOOGLE_CLIENT_SECRET";
const NETWORK_TIMEOUT: Duration = Duration::from_secs(20);
const FLOW_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const MAX_HTTP_BODY: u64 = 64 * 1024;
/// Renew this long before the access token expires so callers never hand a
/// token to an upload that expires in flight.
const REFRESH_SKEW_MS: u64 = 60_000;

const NOT_CONFIGURED: &str = "Google Drive is not configured. Set REFRACT_GOOGLE_CLIENT_ID and REFRACT_GOOGLE_CLIENT_SECRET.";
const SIGN_IN_FAILED: &str = "Could not sign in to Google Drive. Try again.";
const EXCHANGE_FAILED: &str = "Google could not complete Google Drive sign-in.";
const NOT_CONNECTED: &str = "Google Drive is not connected. Connect it in Settings.";
const REFRESH_FAILED: &str = "Could not refresh Google Drive access.";
const RECONNECT: &str = "Google Drive access expired. Reconnect in Settings.";
const STORAGE_READ: &str = "Could not read the Google Drive sign-in securely.";
const STORAGE_WRITE: &str = "Could not save the Google Drive sign-in securely.";

/// Connect Google Drive for this profile.
///
/// Blocks until Google redirects to the loopback listener, the exchange
/// finishes, and the refresh token is stored. `open` is called with the
/// authorization URL and is responsible for opening the browser. Existing
/// Drive credentials are replaced on success.
pub fn connect(profile: &Path, open: impl FnOnce(String) + Send) -> Result<(), String> {
    let (client_id, client_secret) = credentials()?;
    let challenge = Challenge::new()?;
    let listener =
        TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|_| SIGN_IN_FAILED.to_owned())?;
    listener
        .set_nonblocking(true)
        .map_err(|_| SIGN_IN_FAILED.to_owned())?;
    let host = listener
        .local_addr()
        .map_err(|_| SIGN_IN_FAILED.to_owned())?
        .to_string();
    let redirect = format!("http://{host}");
    open(challenge.authorize_url(&client_id, &redirect)?.to_string());
    let callback = match loopback::wait_for_code(
        &listener,
        &host,
        &challenge.state,
        Instant::now() + FLOW_TIMEOUT,
    ) {
        Ok(callback) => callback,
        Err(loopback::Error::Timeout) => {
            return Err("Google Drive sign-in timed out. Try again.".to_owned());
        }
        Err(loopback::Error::Failed) => return Err(SIGN_IN_FAILED.to_owned()),
    };
    drop(listener);
    if let Some(error) = callback.error.as_deref() {
        return Err(if error == "access_denied" {
            "Google Drive connection was cancelled.".to_owned()
        } else {
            SIGN_IN_FAILED.to_owned()
        });
    }
    let code = Zeroizing::new(
        callback
            .code
            .filter(|code| !code.is_empty())
            .ok_or_else(|| SIGN_IN_FAILED.to_owned())?,
    );
    let client = client()?;
    let reply = token_reply(
        &client,
        &[
            ("grant_type", "authorization_code"),
            ("client_id", client_id.as_str()),
            ("client_secret", client_secret.as_str()),
            ("code", code.as_str()),
            ("code_verifier", challenge.verifier.as_str()),
            ("redirect_uri", redirect.as_str()),
        ],
    )
    .map_err(|_| EXCHANGE_FAILED.to_owned())?;
    if !reply.success {
        return Err(
            if matches!(reply.response.error.as_deref(), Some("invalid_client")) {
                NOT_CONFIGURED.to_owned()
            } else {
                EXCHANGE_FAILED.to_owned()
            },
        );
    }
    let record = match TokenRecord::new(&reply.response, None, now_ms()) {
        Ok(record) => record,
        Err(()) => return Err(EXCHANGE_FAILED.to_owned()),
    };
    let bytes = record.serialize()?;
    // Do not hold the lock while the user is in the browser; only serialize
    // the final store against a concurrent refresh.
    let saved = {
        let _lock = storage::lock(profile).map_err(|_| STORAGE_WRITE.to_owned())?;
        storage::save(profile, bytes.as_slice())
    };
    if saved.is_err() {
        return Err(STORAGE_WRITE.to_owned());
    }
    Ok(())
}

/// Return a currently valid access token, refreshing it when it is near
/// expiry. The returned value is zeroized on drop.
pub fn token(profile: &Path) -> Result<Zeroizing<String>, String> {
    let mut record = load_record(profile)?;
    let now = now_ms();
    if !record.needs_refresh(now) {
        return Ok(Zeroizing::new(std::mem::take(&mut record.access_token)));
    }
    drop(record);
    // Single-flight renewal: another caller (or process) may refresh between
    // the unlocked read above and this lock.
    let _lock = storage::lock(profile).map_err(|_| STORAGE_WRITE.to_owned())?;
    let mut record = load_record(profile)?;
    let now = now_ms();
    if !record.needs_refresh(now) {
        return Ok(Zeroizing::new(std::mem::take(&mut record.access_token)));
    }
    let (client_id, client_secret) = credentials()?;
    let client = client()?;
    let reply = token_reply(
        &client,
        &[
            ("grant_type", "refresh_token"),
            ("client_id", client_id.as_str()),
            ("client_secret", client_secret.as_str()),
            ("refresh_token", record.refresh_token.as_str()),
        ],
    )
    .map_err(|_| REFRESH_FAILED.to_owned())?;
    if !reply.success {
        let message = refresh_failure(reply.response.error.as_deref());
        if matches!(reply.response.error.as_deref(), Some("invalid_grant")) {
            // The grant is gone; keep a broken record from failing forever.
            let _ = storage::delete(profile);
        }
        return Err(message.to_owned());
    }
    let mut renewed = TokenRecord::new(&reply.response, Some(&record), now)
        .map_err(|_| REFRESH_FAILED.to_owned())?;
    let bytes = renewed.serialize()?;
    storage::save(profile, bytes.as_slice()).map_err(|_| STORAGE_WRITE.to_owned())?;
    Ok(Zeroizing::new(std::mem::take(&mut renewed.access_token)))
}

/// Forget this profile's Drive credentials without revoking the Google grant,
/// which could also disconnect other installations.
pub fn disconnect(profile: &Path) -> Result<(), String> {
    let _lock = storage::lock(profile).map_err(|_| STORAGE_WRITE.to_owned())?;
    storage::delete(profile).map_err(|_| STORAGE_WRITE.to_owned())
}

/// Whether this profile has a readable Drive sign-in with a refresh token.
pub fn connected(profile: &Path) -> bool {
    storage::load(profile)
        .ok()
        .flatten()
        .and_then(|bytes| TokenRecord::deserialize(&bytes).ok())
        .is_some()
}

fn load_record(profile: &Path) -> Result<TokenRecord, String> {
    let Some(bytes) = storage::load(profile).map_err(|_| STORAGE_READ.to_owned())? else {
        return Err(NOT_CONNECTED.to_owned());
    };
    TokenRecord::deserialize(&bytes)
}

fn client() -> Result<Client, String> {
    client_with(NETWORK_TIMEOUT)
}

fn client_with(timeout: Duration) -> Result<Client, String> {
    https_builder(timeout, timeout)
        .redirect(redirect::Policy::none())
        .build()
        .map_err(|_| SIGN_IN_FAILED.to_owned())
}

struct TokenReply {
    success: bool,
    response: TokenResponse,
}

fn token_reply(client: &Client, fields: &[(&str, &str)]) -> Result<TokenReply, ()> {
    let body = Zeroizing::new(
        form_urlencoded::Serializer::new(String::new())
            .extend_pairs(fields.iter().copied())
            .finish(),
    );
    let response = client
        .post(TOKEN)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Accept", "application/json")
        .header("User-Agent", "Refract")
        .body(body.as_str().to_owned())
        .send()
        .map_err(|_| ())?;
    let success = response.status().is_success();
    let mut bytes = Zeroizing::new(Vec::new());
    response
        .take(MAX_HTTP_BODY + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ())?;
    if bytes.len() as u64 > MAX_HTTP_BODY {
        return Err(());
    }
    let response: TokenResponse = serde_json::from_slice(&bytes).map_err(|_| ())?;
    Ok(TokenReply { success, response })
}

#[derive(Default, Deserialize)]
struct TokenResponse {
    access_token: Option<String>,
    expires_in: Option<f64>,
    refresh_token: Option<String>,
    scope: Option<String>,
    token_type: Option<String>,
    error: Option<String>,
}

impl Drop for TokenResponse {
    fn drop(&mut self) {
        self.access_token.zeroize();
        self.refresh_token.zeroize();
    }
}

#[derive(Deserialize, Serialize)]
struct TokenRecord {
    refresh_token: String,
    access_token: String,
    expires_at: u64,
    scope: String,
}

impl Drop for TokenRecord {
    fn drop(&mut self) {
        self.refresh_token.zeroize();
        self.access_token.zeroize();
    }
}

impl TokenRecord {
    fn new(response: &TokenResponse, previous: Option<&Self>, now: u64) -> Result<Self, ()> {
        if !response
            .token_type
            .as_deref()
            .is_some_and(|kind| kind.eq_ignore_ascii_case("bearer"))
        {
            return Err(());
        }
        let access_token = response
            .access_token
            .as_deref()
            .filter(|value| !value.is_empty())
            .ok_or(())?;
        let refresh_token = response
            .refresh_token
            .as_deref()
            .filter(|value| !value.is_empty())
            .or_else(|| previous.map(|record| record.refresh_token.as_str()))
            .ok_or(())?;
        let expires_in = response
            .expires_in
            .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
            .ok_or(())?;
        let expires_at = now.checked_add((expires_in * 1000.0) as u64).ok_or(())?;
        let scope = response
            .scope
            .as_deref()
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .or_else(|| previous.map(|record| record.scope.clone()))
            .ok_or(())?;
        if !has_scope(&scope, SCOPE) {
            return Err(());
        }
        Ok(Self {
            refresh_token: refresh_token.to_owned(),
            access_token: access_token.to_owned(),
            expires_at,
            scope,
        })
    }

    fn needs_refresh(&self, now: u64) -> bool {
        self.expires_at.saturating_sub(now) <= REFRESH_SKEW_MS
    }

    fn serialize(&self) -> Result<Zeroizing<Vec<u8>>, String> {
        serde_json::to_vec(self)
            .map(Zeroizing::new)
            .map_err(|_| STORAGE_WRITE.to_owned())
    }

    fn deserialize(bytes: &[u8]) -> Result<Self, String> {
        let record: Self = serde_json::from_slice(bytes).map_err(|_| STORAGE_READ.to_owned())?;
        if record.refresh_token.is_empty()
            || record.access_token.is_empty()
            || !has_scope(&record.scope, SCOPE)
        {
            return Err(STORAGE_READ.to_owned());
        }
        Ok(record)
    }
}

fn has_scope(scope: &str, wanted: &str) -> bool {
    scope.split_whitespace().any(|value| value == wanted)
}

/// Map a failed refresh response to a fixed message. Only the OAuth error
/// code is inspected; descriptions and response bodies never reach the UI.
fn refresh_failure(error: Option<&str>) -> &'static str {
    match error {
        Some("invalid_grant") => RECONNECT,
        Some("invalid_client") => NOT_CONFIGURED,
        _ => REFRESH_FAILED,
    }
}

struct Challenge {
    state: String,
    verifier: Zeroizing<String>,
}

impl Challenge {
    fn new() -> Result<Self, String> {
        Ok(Self {
            state: random_value()?,
            verifier: Zeroizing::new(random_value()?),
        })
    }

    fn authorize_url(&self, client_id: &str, redirect: &str) -> Result<Url, String> {
        let mut url = Url::parse(AUTHORIZE).map_err(|_| SIGN_IN_FAILED.to_owned())?;
        let challenge = code_challenge(&self.verifier);
        url.query_pairs_mut().extend_pairs([
            ("client_id", client_id),
            ("redirect_uri", redirect),
            ("response_type", "code"),
            ("scope", SCOPE),
            ("state", self.state.as_str()),
            ("code_challenge", challenge.as_str()),
            ("code_challenge_method", "S256"),
            ("access_type", "offline"),
            ("prompt", "consent"),
        ]);
        Ok(url)
    }
}

fn random_value() -> Result<String, String> {
    let mut bytes = Zeroizing::new([0_u8; 32]);
    getrandom::fill(&mut *bytes).map_err(|_| SIGN_IN_FAILED.to_owned())?;
    Ok(URL_SAFE_NO_PAD.encode(*bytes))
}

fn code_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

fn credentials() -> Result<(String, String), String> {
    resolve_credentials(
        configured_value(
            std::env::var(CLIENT_ID_ENV),
            option_env!("REFRACT_GOOGLE_CLIENT_ID"),
        ),
        configured_value(
            std::env::var(CLIENT_SECRET_ENV),
            option_env!("REFRACT_GOOGLE_CLIENT_SECRET"),
        ),
    )
}

fn configured_value(
    runtime: std::result::Result<String, std::env::VarError>,
    build: Option<&'static str>,
) -> Option<String> {
    runtime
        .ok()
        .and_then(clean_value)
        .or_else(|| build.and_then(|value| clean_value(value.to_owned())))
}

fn clean_value(value: String) -> Option<String> {
    let value = value.trim();
    if value.is_empty() || value.len() > 512 || !value.bytes().all(|byte| byte.is_ascii_graphic()) {
        return None;
    }
    Some(value.to_owned())
}

fn resolve_credentials(
    client_id: Option<String>,
    client_secret: Option<String>,
) -> Result<(String, String), String> {
    match (
        client_id.and_then(clean_value),
        client_secret.and_then(clean_value),
    ) {
        (Some(client_id), Some(client_secret)) => Ok((client_id, client_secret)),
        _ => Err(NOT_CONFIGURED.to_owned()),
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(
        access: Option<&str>,
        refresh: Option<&str>,
        scope: Option<&str>,
        token_type: Option<&str>,
    ) -> TokenResponse {
        TokenResponse {
            access_token: access.map(str::to_owned),
            expires_in: Some(3600.0),
            refresh_token: refresh.map(str::to_owned),
            scope: scope.map(str::to_owned),
            token_type: token_type.map(str::to_owned),
            error: None,
        }
    }

    #[test]
    fn pkce_challenge_matches_the_rfc_vector() {
        assert_eq!(
            code_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn challenge_requests_only_the_appdata_scope_offline() {
        let challenge = Challenge::new().unwrap();
        assert!(challenge.state.len() >= 43);
        assert!(challenge.verifier.len() >= 43);
        let url = challenge
            .authorize_url("fixture-client", "http://127.0.0.1:1234")
            .unwrap();
        let pairs: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(pairs["client_id"], "fixture-client");
        assert_eq!(pairs["redirect_uri"], "http://127.0.0.1:1234");
        assert_eq!(pairs["response_type"], "code");
        assert_eq!(pairs["scope"], SCOPE);
        assert_eq!(pairs["access_type"], "offline");
        assert_eq!(pairs["prompt"], "consent");
        assert_eq!(pairs["code_challenge_method"], "S256");
        assert_eq!(pairs["code_challenge"], code_challenge(&challenge.verifier));
        assert!(!pairs.contains_key("client_secret"));
    }

    #[test]
    fn credentials_require_both_graphic_ascii_values() {
        assert_eq!(
            resolve_credentials(Some("client".into()), Some("secret".into())),
            Ok(("client".into(), "secret".into()))
        );
        for (id, secret) in [
            (None, Some("secret".to_owned())),
            (Some("client".to_owned()), None),
            (Some("   ".to_owned()), Some("secret".to_owned())),
            (Some("client".to_owned()), Some("sec ret".to_owned())),
            (Some("cli\nent".to_owned()), Some("secret".to_owned())),
        ] {
            assert!(resolve_credentials(id, secret).is_err());
        }
        assert_eq!(clean_value("  client  ".into()), Some("client".into()));
        assert_eq!(clean_value("cli\nent".into()), None);
        assert_eq!(clean_value("".into()), None);
    }

    #[test]
    fn token_record_requires_bearer_and_the_appdata_scope() {
        let now = 1_000_000;
        let record = TokenRecord::new(
            &response(
                Some("fixture-access"),
                Some("fixture-refresh"),
                Some(SCOPE),
                Some("Bearer"),
            ),
            None,
            now,
        )
        .unwrap();
        assert_eq!(record.access_token, "fixture-access");
        assert_eq!(record.refresh_token, "fixture-refresh");
        assert_eq!(record.expires_at, now + 3_600_000);
        assert!(!record.needs_refresh(now));
        assert!(record.needs_refresh(now + 3_600_000 - REFRESH_SKEW_MS));

        for invalid in [
            response(Some("access"), Some("refresh"), Some(SCOPE), None),
            response(
                Some("access"),
                Some("refresh"),
                Some("https://www.googleapis.com/auth/drive"),
                Some("Bearer"),
            ),
            response(Some("access"), None, Some(SCOPE), Some("Bearer")),
            response(None, Some("refresh"), Some(SCOPE), Some("Bearer")),
        ] {
            assert!(TokenRecord::new(&invalid, None, now).is_err());
        }
    }

    #[test]
    fn renewal_preserves_the_refresh_token_and_scope_when_google_omits_them() {
        let now = 1_000_000;
        let previous = TokenRecord::new(
            &response(
                Some("first-access"),
                Some("fixture-refresh"),
                Some(SCOPE),
                Some("Bearer"),
            ),
            None,
            now,
        )
        .unwrap();
        let renewed = TokenRecord::new(
            &response(Some("second-access"), None, None, Some("Bearer")),
            Some(&previous),
            now + 1,
        )
        .unwrap();
        assert_eq!(renewed.refresh_token, "fixture-refresh");
        assert_eq!(renewed.scope, SCOPE);
        assert_eq!(renewed.access_token, "second-access");
    }

    #[test]
    fn refresh_failures_map_to_fixed_messages_without_body_text() {
        assert_eq!(refresh_failure(Some("invalid_grant")), RECONNECT);
        assert_eq!(refresh_failure(Some("invalid_client")), NOT_CONFIGURED);
        assert_eq!(refresh_failure(Some("server_error")), REFRESH_FAILED);
        assert_eq!(refresh_failure(None), REFRESH_FAILED);
        for message in [
            refresh_failure(Some("invalid_grant")),
            refresh_failure(Some("invalid_client")),
            refresh_failure(Some("server_error")),
        ] {
            assert!(!message.contains("fixture-refresh"));
        }
    }
}
