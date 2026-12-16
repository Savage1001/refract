//! Blocking Google Drive v3 transport for desktop cloud sync.
//!
//! Files live in the hidden `appDataFolder` space, so the transport only needs
//! the `drive.appdata` scope. It is deliberately narrow: list, download,
//! create and delete files, plus read the storage quota. There is no update
//! path, so every create is immutable: it allocates a new file id and never
//! touches an existing file.
//!
//! Safety rules enforced here:
//!
//! * HTTPS only, no implicit redirects. A media redirect is re-issued by hand,
//!   and only after its URL is verified to be HTTPS on a Google-owned host, so
//!   the access token is never sent to an arbitrary location.
//! * Every request has a connect timeout and a total timeout.
//! * Uploads and downloads are capped at [`MAX_TRANSFER_BYTES`] (128 MiB) and
//!   JSON responses at [`MAX_JSON_BYTES`].
//! * Errors use status codes rather than server-provided text, so credentials
//!   and request URLs never appear in them.

use super::{Item, Remote};
use crate::http_client::https_builder;
use chrono::DateTime;
use serde::Deserialize;
use std::{
    collections::HashSet,
    fmt,
    io::{self, Read},
    time::Duration,
};
use zed_reqwest::{
    StatusCode,
    blocking::{Client, Response},
    header::{CONTENT_TYPE, LOCATION},
    redirect::Policy,
};
use zeroize::Zeroizing;

const API: &str = "https://www.googleapis.com/drive/v3";
const UPLOAD_API: &str = "https://www.googleapis.com/upload/drive/v3";
const APP_DATA_FOLDER: &str = "appDataFolder";
const LIST_FIELDS: &str = "nextPageToken,files(id,name,createdTime)";
const PAGE_SIZE: usize = 1000;
const MAX_PAGES: usize = 200;
const MAX_FILES: usize = 100_000;
const MAX_TRANSFER_BYTES: u64 = 128 * 1024 * 1024;
const MAX_JSON_BYTES: u64 = 1024 * 1024;
const MAX_TOKEN_BYTES: usize = 4096;
const MAX_NAME_BYTES: usize = 1024;
const MAX_ID_BYTES: usize = 256;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const METADATA_TIMEOUT: Duration = Duration::from_secs(60);
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const USER_AGENT: &str = "Refract";

/// Blocking Google Drive v3 client bound to one OAuth access token.
pub struct GoogleDrive {
    client: Client,
    transfer: Client,
    token: Zeroizing<String>,
}

impl GoogleDrive {
    /// Builds a client for `token`, which must be a usable bearer token.
    pub fn new(token: &str) -> Result<Self, String> {
        let token = token.trim();
        validate_token(token)?;
        Ok(Self {
            client: client(METADATA_TIMEOUT)?,
            transfer: client(TRANSFER_TIMEOUT)?,
            token: Zeroizing::new(token.to_owned()),
        })
    }
}

impl Remote for GoogleDrive {
    fn list(&self) -> Result<Vec<Item>, String> {
        collect_pages(|page_token| self.list_page(page_token))
    }

    fn download(&self, id: &str) -> Result<Vec<u8>, String> {
        validate_id(id)?;
        let url = format!("{API}/files/{id}?alt=media");
        let mut response = self
            .transfer
            .get(&url)
            .bearer_auth(self.token.as_str())
            .send()
            .map_err(|error| self.transport_error("download the file", &error))?;
        // Media downloads may redirect to a content host. Follow exactly one
        // hop, only to a Google HTTPS host, and never forward the bearer token.
        if response.status().is_redirection() {
            let target = response
                .headers()
                .get(LOCATION)
                .and_then(|value| value.to_str().ok())
                .and_then(media_url)
                .ok_or_else(|| "Google Drive returned an unsafe download redirect.".to_string())?;
            response = self
                .transfer
                .get(target)
                .send()
                .map_err(|error| self.transport_error("download the file", &error))?;
        }
        let response = self.checked("download the file", response)?;
        if response
            .content_length()
            .is_some_and(|length| length > MAX_TRANSFER_BYTES)
        {
            return Err("The Google Drive file is larger than the supported limit.".to_string());
        }
        read_body(response, MAX_TRANSFER_BYTES, "file")
    }

    fn create(&self, name: &str, data: &[u8]) -> Result<String, String> {
        validate_name(name)?;
        check_transfer_size(data.len() as u64)?;
        let boundary = format!("refract-{}", uuid::Uuid::new_v4().simple());
        let metadata = serde_json::json!({ "name": name, "parents": [APP_DATA_FOLDER] });
        let body = multipart_body(&boundary, &metadata, data)?;
        let response = self
            .transfer
            .post(format!("{UPLOAD_API}/files?uploadType=multipart&fields=id"))
            .header(
                CONTENT_TYPE,
                format!("multipart/related; boundary={boundary}"),
            )
            .bearer_auth(self.token.as_str())
            .header("Accept", "application/json")
            .body(body)
            .send()
            .map_err(|error| self.transport_error("upload a file", &error))?;
        let response = self.checked("upload a file", response)?;
        let body = read_body(response, MAX_JSON_BYTES, "upload response")?;
        parse_created_id(&body)
    }

    fn delete(&self, id: &str) -> Result<(), String> {
        validate_id(id)?;
        let response = self
            .client
            .delete(format!("{API}/files/{id}"))
            .bearer_auth(self.token.as_str())
            .send()
            .map_err(|error| self.transport_error("delete the file", &error))?;
        self.checked("delete the file", response)?;
        Ok(())
    }

    fn quota(&self) -> Result<(u64, Option<u64>), String> {
        let response = self
            .client
            .get(format!("{API}/about?fields=storageQuota"))
            .bearer_auth(self.token.as_str())
            .header("Accept", "application/json")
            .send()
            .map_err(|error| self.transport_error("read the storage quota", &error))?;
        let response = self.checked("read the storage quota", response)?;
        let body = read_body(response, MAX_JSON_BYTES, "quota response")?;
        parse_quota(&body)
    }
}

impl fmt::Debug for GoogleDrive {
    fn fmt(&self, display: &mut fmt::Formatter<'_>) -> fmt::Result {
        display
            .debug_struct("GoogleDrive")
            .field("token", &"[redacted]")
            .finish()
    }
}

impl GoogleDrive {
    fn list_page(&self, page_token: Option<&str>) -> Result<ListPage, String> {
        let response = self
            .client
            .get(list_url(page_token))
            .bearer_auth(self.token.as_str())
            .header("Accept", "application/json")
            .send()
            .map_err(|error| self.transport_error("list files", &error))?;
        let response = self.checked("list files", response)?;
        let body = read_body(response, MAX_JSON_BYTES, "file list")?;
        parse_list_page(&body)
    }

    fn checked(&self, what: &str, response: Response) -> Result<Response, String> {
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        Err(self.failure(status, what))
    }

    fn transport_error(&self, what: &str, error: &zed_reqwest::Error) -> String {
        if error.is_timeout() {
            format!("Google Drive took too long to {what}.")
        } else if error.is_connect() {
            format!("Could not reach Google Drive to {what}.")
        } else {
            format!("Google Drive could not {what}.")
        }
    }

    /// Builds a credential-free failure message from the HTTP status.
    fn failure(&self, status: StatusCode, what: &str) -> String {
        match status {
            StatusCode::UNAUTHORIZED => {
                "Google Drive sign-in has expired. Sign in again.".to_string()
            }
            StatusCode::FORBIDDEN => format!("Google Drive will not allow this account to {what}."),
            StatusCode::NOT_FOUND => "Google Drive could not find the requested file.".to_string(),
            StatusCode::TOO_MANY_REQUESTS => {
                "Google Drive is rate limiting requests. Try again shortly.".to_string()
            }
            status if status.is_server_error() => {
                "Google Drive is unavailable right now. Try again shortly.".to_string()
            }
            status => format!("Google Drive could not {what} (HTTP {}).", status.as_u16()),
        }
    }
}

struct ListPage {
    items: Vec<Item>,
    next: Option<String>,
}

#[derive(Deserialize)]
struct FileList {
    #[serde(rename = "nextPageToken")]
    next_page_token: Option<String>,
    #[serde(default)]
    files: Vec<RemoteFile>,
}

#[derive(Deserialize)]
struct RemoteFile {
    #[serde(default)]
    id: String,
    name: Option<String>,
    #[serde(rename = "createdTime")]
    created_time: Option<String>,
}

#[derive(Deserialize)]
struct CreatedFile {
    id: Option<String>,
}

#[derive(Deserialize)]
struct About {
    #[serde(rename = "storageQuota")]
    storage_quota: Option<StorageQuota>,
}

#[derive(Deserialize)]
struct StorageQuota {
    usage: Option<QuotaValue>,
    limit: Option<QuotaValue>,
}

/// Drive reports 64-bit quotas as decimal strings, but accept plain numbers.
#[derive(Deserialize)]
#[serde(untagged)]
enum QuotaValue {
    Text(String),
    Number(u64),
}

impl QuotaValue {
    fn parse(&self) -> Result<u64, String> {
        let value = match self {
            Self::Text(text) => text.trim().parse().ok(),
            Self::Number(value) => Some(*value),
        };
        value.ok_or_else(|| "Google Drive returned an invalid storage quota.".to_string())
    }
}

fn client(timeout: Duration) -> Result<Client, String> {
    https_builder(CONNECT_TIMEOUT, timeout)
        .redirect(Policy::none())
        .user_agent(USER_AGENT)
        .build()
        .map_err(|_| "Could not prepare the Google Drive connection.".to_string())
}

fn validate_token(token: &str) -> Result<(), String> {
    if token.is_empty()
        || token.len() > MAX_TOKEN_BYTES
        || !token.bytes().all(|byte| byte.is_ascii_graphic())
    {
        return Err("The Google Drive access token is not valid.".to_string());
    }
    Ok(())
}

fn validate_id(id: &str) -> Result<(), String> {
    // ".", ".." and "a..b" would be normalised away by a URL parser, so the
    // id must not be all dots and must not contain a parent segment.
    let valid = !id.is_empty()
        && id.len() <= MAX_ID_BYTES
        && !id.contains("..")
        && !id.bytes().all(|byte| byte == b'.')
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
    if valid {
        Ok(())
    } else {
        Err("The Google Drive file id is not valid.".to_string())
    }
}

fn validate_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err("A Google Drive file needs a name.".to_string());
    }
    if name.len() > MAX_NAME_BYTES {
        return Err("The Google Drive file name is too long.".to_string());
    }
    if name.chars().any(char::is_control) {
        return Err("The Google Drive file name has unsupported characters.".to_string());
    }
    Ok(())
}

fn check_transfer_size(length: u64) -> Result<(), String> {
    if length > MAX_TRANSFER_BYTES {
        return Err(format!(
            "Google Drive transfers are limited to {} MiB.",
            MAX_TRANSFER_BYTES / (1024 * 1024)
        ));
    }
    Ok(())
}

fn collect_pages(
    mut fetch: impl FnMut(Option<&str>) -> Result<ListPage, String>,
) -> Result<Vec<Item>, String> {
    let mut items: Vec<Item> = Vec::new();
    let mut ids = HashSet::new();
    let mut tokens = HashSet::new();
    let mut token: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let page = fetch(token.as_deref())?;
        for item in page.items {
            if ids.insert(item.id.clone()) {
                if items.len() == MAX_FILES {
                    return Err("Google Drive has too many files to list.".to_string());
                }
                items.push(item);
            }
        }
        match page.next {
            Some(next) => {
                if !tokens.insert(next.clone()) {
                    return Err("Google Drive repeated a file list page.".to_string());
                }
                token = Some(next);
            }
            None => return Ok(items),
        }
    }
    Err("Google Drive has too many files to list.".to_string())
}

fn list_url(page_token: Option<&str>) -> String {
    let mut url = format!(
        "{API}/files?spaces={APP_DATA_FOLDER}&pageSize={PAGE_SIZE}&fields={}&q={}",
        encode_query(LIST_FIELDS),
        encode_query("trashed = false")
    );
    if let Some(token) = page_token {
        url.push_str("&pageToken=");
        url.push_str(&encode_query(token));
    }
    url
}

fn encode_query(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(value.len());
    for &byte in value.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push('%');
            encoded.push(char::from(HEX[usize::from(byte >> 4)]));
            encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    encoded
}

fn parse_list_page(body: &[u8]) -> Result<ListPage, String> {
    let page: FileList = serde_json::from_slice(body)
        .map_err(|_| "Google Drive returned an unreadable file list.".to_string())?;
    let items = page
        .files
        .into_iter()
        .filter(|file| !file.id.is_empty())
        .map(|file| Item {
            id: file.id,
            name: file.name.unwrap_or_default(),
            created: created_seconds(file.created_time.as_deref()),
        })
        .collect();
    Ok(ListPage {
        items,
        next: page.next_page_token.filter(|token| !token.is_empty()),
    })
}

fn created_seconds(created_time: Option<&str>) -> i64 {
    created_time
        .and_then(|value| DateTime::parse_from_rfc3339(value.trim()).ok())
        .map_or(0, |created| created.timestamp())
}

fn parse_created_id(body: &[u8]) -> Result<String, String> {
    let created: CreatedFile = serde_json::from_slice(body)
        .map_err(|_| "Google Drive returned an unreadable upload response.".to_string())?;
    let id = created
        .id
        .ok_or_else(|| "Google Drive did not return an id for the uploaded file.".to_string())?;
    validate_id(&id).map_err(|_| "Google Drive returned an invalid file id.".to_string())?;
    Ok(id)
}

fn parse_quota(body: &[u8]) -> Result<(u64, Option<u64>), String> {
    let about: About = serde_json::from_slice(body)
        .map_err(|_| "Google Drive returned an unreadable quota response.".to_string())?;
    let quota = about
        .storage_quota
        .ok_or_else(|| "Google Drive did not report a storage quota.".to_string())?;
    let usage = match quota.usage.as_ref() {
        None => 0,
        Some(value) => value.parse()?,
    };
    let limit = match quota.limit.as_ref() {
        None => None,
        Some(value) => Some(value.parse()?),
    };
    Ok((usage, limit))
}

fn read_body(source: impl Read, limit: u64, what: &str) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    source
        .take(limit + 1)
        .read_to_end(&mut body)
        .map_err(|error| match error.kind() {
            io::ErrorKind::TimedOut => format!("Google Drive {what} took too long to arrive."),
            _ => format!("Google Drive {what} could not be read."),
        })?;
    if body.len() as u64 > limit {
        return Err(format!(
            "Google Drive {what} is larger than the supported limit."
        ));
    }
    Ok(body)
}

fn multipart_body(
    boundary: &str,
    metadata: &serde_json::Value,
    data: &[u8],
) -> Result<Vec<u8>, String> {
    let metadata = serde_json::to_vec(metadata)
        .map_err(|_| "Could not encode the Google Drive file metadata.".to_string())?;
    let header = format!("--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n");
    let media = format!("\r\n--{boundary}\r\nContent-Type: application/octet-stream\r\n\r\n");
    let footer = format!("\r\n--{boundary}--\r\n");
    let total = header.len() + metadata.len() + media.len() + data.len() + footer.len();
    let mut body = Vec::new();
    body.try_reserve_exact(total)
        .map_err(|_| "Not enough memory to upload the file.".to_string())?;
    body.extend_from_slice(header.as_bytes());
    body.extend_from_slice(&metadata);
    body.extend_from_slice(media.as_bytes());
    body.extend_from_slice(data);
    body.extend_from_slice(footer.as_bytes());
    Ok(body)
}

/// Accept only HTTPS download redirects on Google hosts. Redirect requests
/// never carry the access token, even when the host is accepted here.
fn media_url(location: &str) -> Option<String> {
    if location
        .chars()
        .any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    let url = url::Url::parse(location).ok()?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
    {
        return None;
    }
    let host = url.host_str()?.trim_end_matches('.');
    let google = host == "googleapis.com"
        || host.ends_with(".googleapis.com")
        || host.ends_with(".googleusercontent.com");
    google.then(|| url.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_drive() -> GoogleDrive {
        GoogleDrive::new("ya29.test-token").expect("valid test token")
    }

    #[test]
    fn file_pages_parse_ids_names_and_utc_seconds() {
        let page = parse_list_page(
            br#"{
                "nextPageToken": "next",
                "files": [
                    {"id": "a1", "name": "one.refract", "createdTime": "2024-03-04T05:06:07.000Z"},
                    {"id": "b2", "name": "two.refract", "createdTime": "2024-03-04T07:06:07+02:00"},
                    {"id": "c3", "createdTime": "not a time"},
                    {"id": "d4", "name": "four"}
                ]
            }"#,
        )
        .expect("well formed page");

        assert_eq!(page.next.as_deref(), Some("next"));
        assert_eq!(page.items.len(), 4);
        assert_eq!(page.items[0].id, "a1");
        assert_eq!(page.items[0].name, "one.refract");
        assert_eq!(page.items[0].created, 1_709_528_767);
        assert_eq!(page.items[1].created, 1_709_528_767);
        assert_eq!(page.items[2].created, 0);
        assert_eq!(page.items[2].name, "");
        assert_eq!(page.items[3].created, 0);
    }

    #[test]
    fn file_pages_without_a_next_token_end_the_list() {
        let page = parse_list_page(br#"{"files":[]}"#).expect("empty page");
        assert!(page.items.is_empty());
        assert!(page.next.is_none());

        let page = parse_list_page(br#"{"nextPageToken":"","files":[]}"#).expect("empty token");
        assert!(page.next.is_none());
    }

    #[test]
    fn entries_without_an_id_are_never_listed() {
        let page = parse_list_page(
            br#"{"files":[{"id":"","name":"ghost"},{"id":"real","name":"real.refract"}]}"#,
        )
        .expect("page");
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].id, "real");
    }

    #[test]
    fn malformed_file_lists_are_rejected() {
        assert!(parse_list_page(b"<!doctype html>").is_err());
    }

    #[test]
    fn every_page_is_followed_once_and_duplicates_collapse() {
        let mut requested = Vec::new();
        let items = collect_pages(|token| -> Result<ListPage, String> {
            requested.push(token.map(str::to_string));
            match token {
                None => parse_list_page(
                    br#"{"nextPageToken":"two","files":[{"id":"a","name":"a"},{"id":"b","name":"b"}]}"#,
                ),
                Some("two") => parse_list_page(
                    br#"{"nextPageToken":"three","files":[{"id":"b","name":"b"}]}"#,
                ),
                Some("three") => parse_list_page(br#"{"files":[{"id":"c","name":"c"}]}"#),
                Some(other) => Err(format!("unexpected page token {other}")),
            }
        })
        .expect("pagination succeeds");

        assert_eq!(
            requested,
            [None, Some("two".to_string()), Some("three".to_string())]
        );
        let ids: Vec<_> = items.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, ["a", "b", "c"]);
    }

    #[test]
    fn a_repeated_page_token_fails_instead_of_looping() {
        let error = collect_pages(|_| -> Result<ListPage, String> {
            Ok(ListPage {
                items: Vec::new(),
                next: Some("again".to_string()),
            })
        })
        .expect_err("repeating token must fail");
        assert!(error.contains("repeated"), "{error}");
    }

    #[test]
    fn pagination_is_bounded() {
        let mut pages = 0;
        let error = collect_pages(|_| -> Result<ListPage, String> {
            pages += 1;
            Ok(ListPage {
                items: Vec::new(),
                next: Some(format!("page-{pages}")),
            })
        })
        .expect_err("endless pages must fail");
        assert_eq!(pages, MAX_PAGES);
        assert!(error.contains("too many files"), "{error}");
    }

    #[test]
    fn too_many_files_are_refused() {
        let mut items: Vec<Item> = (0..=MAX_FILES)
            .map(|index| Item {
                id: format!("f{index}"),
                name: String::new(),
                created: 0,
            })
            .collect();
        let error = collect_pages(move |_| {
            Ok(ListPage {
                items: std::mem::take(&mut items),
                next: None,
            })
        })
        .expect_err("file cap must apply");
        assert!(error.contains("too many files"), "{error}");
    }

    #[test]
    fn quota_parses_usage_and_optional_limit() {
        assert_eq!(
            parse_quota(br#"{"storageQuota":{"limit":"16106127360","usage":"12345"}}"#),
            Ok((12_345, Some(16_106_127_360)))
        );
        assert_eq!(
            parse_quota(br#"{"storageQuota":{"usage":"0"}}"#),
            Ok((0, None))
        );
        assert_eq!(
            parse_quota(br#"{"storageQuota":{"usage":42,"limit":100}}"#),
            Ok((42, Some(100)))
        );
        assert!(parse_quota(br#"{"storageQuota":{"usage":"lots"}}"#).is_err());
        assert!(parse_quota(br#"{"storageQuota":{"usage":"1","limit":"lots"}}"#).is_err());
        assert!(parse_quota(br#"{"storageQuota":{"limit":"1"}}"#).is_ok());
        assert!(parse_quota(b"{}").is_err());
        assert!(parse_quota(b"nonsense").is_err());
    }

    #[test]
    fn tokens_are_validated_without_echoing_them() {
        assert!(GoogleDrive::new("").is_err());
        assert!(GoogleDrive::new("   ").is_err());
        assert!(GoogleDrive::new("ya29.a token").is_err());
        assert!(GoogleDrive::new("ya29.a\r\nX-Injected: 1").is_err());
        assert!(GoogleDrive::new("y\u{e9}29").is_err());
        assert!(GoogleDrive::new(&"a".repeat(MAX_TOKEN_BYTES + 1)).is_err());
        assert!(GoogleDrive::new(&"a".repeat(MAX_TOKEN_BYTES)).is_ok());
        assert!(GoogleDrive::new("  ya29.valid-token_1  ").is_ok());
    }

    #[test]
    fn failures_are_credential_free_and_useful() {
        let drive = test_drive();
        assert!(!format!("{drive:?}").contains("ya29.test-token"));
        assert!(
            drive
                .failure(StatusCode::UNAUTHORIZED, "list files")
                .contains("sign-in")
        );
        assert!(
            drive
                .failure(StatusCode::FORBIDDEN, "upload a file")
                .contains("upload a file")
        );
        assert!(
            drive
                .failure(StatusCode::TOO_MANY_REQUESTS, "list files")
                .contains("rate limiting")
        );
        assert!(
            drive
                .failure(StatusCode::INTERNAL_SERVER_ERROR, "list files")
                .contains("unavailable")
        );
    }

    #[test]
    fn file_ids_reject_query_and_path_injection() {
        assert!(validate_id("1AbC_-x.yz").is_ok());
        for id in [
            "",
            "..",
            "...",
            "a..b",
            "../etc",
            "a/b",
            "a?alt=media",
            "a&fields=name",
            "a b",
            "a\nb",
            "a%2Fb",
        ] {
            assert!(validate_id(id).is_err(), "{id:?}");
        }
        assert!(validate_id(&"a".repeat(MAX_ID_BYTES + 1)).is_err());
    }

    #[test]
    fn names_must_be_safe_to_upload() {
        assert!(validate_name("backup.refract").is_ok());
        assert!(validate_name("").is_err());
        assert!(validate_name("   ").is_err());
        assert!(validate_name("bad\nname").is_err());
        assert!(validate_name(&"n".repeat(MAX_NAME_BYTES + 1)).is_err());
    }

    #[test]
    fn transfers_are_capped_at_128_mib() {
        assert_eq!(MAX_TRANSFER_BYTES, 128 * 1024 * 1024);
        assert!(check_transfer_size(0).is_ok());
        assert!(check_transfer_size(MAX_TRANSFER_BYTES).is_ok());
        assert!(check_transfer_size(MAX_TRANSFER_BYTES + 1).is_err());
    }

    #[test]
    fn body_reads_enforce_the_exact_limit() {
        assert_eq!(read_body(&b"abc"[..], 3, "test").unwrap(), b"abc");
        assert!(read_body(&b"abcd"[..], 3, "test").is_err());
    }

    #[test]
    fn multipart_uploads_are_well_formed() {
        let metadata = serde_json::json!({"name": "notes.refract", "parents": [APP_DATA_FOLDER]});
        let body = multipart_body("boundary-123", &metadata, b"\x00payload\xff").expect("body");
        let text = String::from_utf8_lossy(&body);
        assert!(text.starts_with(
            "--boundary-123\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{"
        ));
        assert!(text.contains("\"name\":\"notes.refract\""));
        assert!(text.contains("\"parents\":[\"appDataFolder\"]"));
        assert!(
            text.contains("\r\n--boundary-123\r\nContent-Type: application/octet-stream\r\n\r\n")
        );
        assert!(text.ends_with("\r\n--boundary-123--\r\n"));
        // The payload bytes survive untouched between the part headers.
        let marker = b"Content-Type: application/octet-stream\r\n\r\n";
        let start = body
            .windows(marker.len())
            .position(|window| window == &marker[..])
            .expect("media part")
            + marker.len();
        assert_eq!(&body[start..start + 9], &b"\x00payload\xff"[..]);
    }

    #[test]
    fn media_redirects_must_stay_on_https_google_hosts() {
        for safe in [
            "https://www.googleapis.com/download/drive/v3/files/x?alt=media",
            "https://drive.googleusercontent.com/download/x",
            "https://content.googleusercontent.com/download/x",
            "https://WWW.GOOGLEAPIS.COM/download/x",
            "https://www.googleapis.com:443/download/x",
        ] {
            assert!(media_url(safe).is_some(), "{safe}");
        }
        for unsafe_url in [
            "http://www.googleapis.com/download/x",
            "https://evil.example.com/x",
            "https://www.googleapis.com.evil.example/x",
            "https://evilgoogleapis.com/x",
            "https://user@localhost/x",
            "https://www.googleapis.com:8443/x",
            "https://www.googleapis.com /x",
            "https://www.googleapis.com/\nX-Injected: 1",
            "/relative/path",
            "//www.googleapis.com/x",
        ] {
            assert!(media_url(unsafe_url).is_none(), "{unsafe_url}");
        }
    }

    #[test]
    fn list_urls_target_the_app_data_folder_and_encode_page_tokens() {
        let url = list_url(None);
        assert!(
            url.starts_with("https://www.googleapis.com/drive/v3/files?"),
            "{url}"
        );
        assert!(url.contains("spaces=appDataFolder"), "{url}");
        assert!(url.contains("pageSize=1000"), "{url}");
        assert!(url.contains("q=trashed%20%3D%20false"), "{url}");
        assert!(!url.contains("pageToken"), "{url}");

        let url = list_url(Some("a b/c=d"));
        assert!(url.contains("pageToken=a%20b%2Fc%3Dd"), "{url}");
        assert_eq!(encode_query("~ok-_.1"), "~ok-_.1");
        assert_eq!(encode_query("é"), "%C3%A9");
    }

    #[test]
    fn uploads_report_the_created_id() {
        assert_eq!(parse_created_id(br#"{"id":"1AbC"}"#).expect("id"), "1AbC");
        assert!(parse_created_id(br#"{}"#).is_err());
        assert!(parse_created_id(br#"{"id":"../bad"}"#).is_err());
        assert!(parse_created_id(b"not json").is_err());
    }
}
