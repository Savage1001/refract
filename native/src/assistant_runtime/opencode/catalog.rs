use super::{CANCEL_POLL, ManagedProcess, check_cancelled};
use crate::{
    assistant_launch::OpenCodeCli,
    assistant_preferences::{valid_model_id, valid_opencode_variant},
    provider_error::{ProviderError, ProviderErrorKind},
};
use serde_json::Value;
use std::{
    collections::HashSet,
    fmt::Write as _,
    io::{self, BufRead, BufReader, Read},
    net::{Ipv4Addr, SocketAddrV4},
    path::Path,
    process::Stdio,
    sync::{
        atomic::AtomicBool,
        mpsc::{self, RecvTimeoutError},
    },
    thread,
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

const STARTUP_LIMIT: usize = 16 * 1024;
const MAX_CATALOG_BYTES: u64 = 4 * 1024 * 1024;
const MAX_MODELS: usize = 2000;
const TIMEOUT: Duration = Duration::from_secs(20);
const PLUGIN_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OpenCodeCatalogModel {
    pub id: String,
    pub name: String,
    pub variants: Vec<String>,
}

pub fn discover_opencode_models(
    cli: &OpenCodeCli,
    workspace: &Path,
    cancel: &AtomicBool,
) -> Result<Vec<OpenCodeCatalogModel>, ProviderError> {
    check_cancelled(cancel)?;
    let mut secret = Zeroizing::new([0_u8; 32]);
    getrandom::fill(&mut *secret)
        .map_err(|_| ProviderError::other("Could not authenticate OpenCode model discovery"))?;
    let mut password = String::with_capacity(64);
    for byte in secret.iter() {
        write!(password, "{byte:02x}").expect("string writes succeed");
    }
    let password = Zeroizing::new(password);
    let mut command = cli
        .catalog_server_command(Some(workspace), &password)
        .map_err(|error| {
            ProviderError::new(
                ProviderErrorKind::Other,
                "Could not configure OpenCode model discovery",
            )
            .with_io_kind(error.kind())
        })?;
    command
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let process = ManagedProcess::spawn(command, cancel).map_err(|error| {
        ProviderError::new(
            ProviderErrorKind::Spawn,
            "Could not start OpenCode model discovery",
        )
        .with_io_kind(error.kind())
    })?;
    thread::scope(move |scope| {
        let mut process = process;
        let output = process
            .child
            .stdout
            .take()
            .ok_or_else(|| ProviderError::other("Missing OpenCode catalog server output"))?;
        let (ready, address) = mpsc::sync_channel(1);
        thread::Builder::new()
            .spawn_scoped(scope, move || {
                let mut output = BufReader::new(output);
                let address = read_address(&mut output);
                let _ = ready.send(address);
                let _ = io::copy(&mut output, &mut io::sink());
            })
            .map_err(|_| ProviderError::other("Could not read OpenCode model discovery"))?;
        let deadline = Instant::now() + TIMEOUT;
        let result = loop {
            check_cancelled(cancel)?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break Err(ProviderError::timeout("OpenCode model discovery timed out"));
            }
            match address.recv_timeout(remaining.min(CANCEL_POLL)) {
                Ok(Ok(address)) => {
                    break request_catalog(address, &password, workspace, deadline, cancel);
                }
                Ok(Err(error)) => break Err(ProviderError::protocol(error)),
                Err(RecvTimeoutError::Disconnected) => {
                    break Err(ProviderError::protocol(
                        "OpenCode model discovery stopped unexpectedly",
                    ));
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
        };
        drop(process);
        check_cancelled(cancel)?;
        result
    })
}

fn read_address(input: &mut impl BufRead) -> Result<SocketAddrV4, &'static str> {
    let mut bounded = input.take(STARTUP_LIMIT as u64);
    let mut line = String::new();
    while bounded
        .read_line(&mut line)
        .map_err(|_| "Invalid OpenCode server response")?
        != 0
    {
        if let Some(port) = parse_listening_port(&line) {
            return Ok(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port));
        }
        line.clear();
    }
    Err("OpenCode model discovery stopped before reporting its loopback address")
}

fn parse_listening_port(line: &str) -> Option<u16> {
    let (_, address) = line.split_once("server listening on http://127.0.0.1:")?;
    let port_end = address
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(address.len());
    let tail = &address[port_end..];
    if !matches!(tail.trim(), "" | "/") {
        return None;
    }
    address[..port_end]
        .parse::<u16>()
        .ok()
        .filter(|port| *port != 0)
}

fn request_catalog(
    address: SocketAddrV4,
    password: &str,
    workspace: &Path,
    deadline: Instant,
    cancel: &AtomicBool,
) -> Result<Vec<OpenCodeCatalogModel>, ProviderError> {
    let directory = workspace
        .to_str()
        .ok_or_else(|| ProviderError::other("OpenCode requires a Unicode project path"))?;
    let client = zed_reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(zed_reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(3))
        .build()
        .map_err(|_| ProviderError::other("Could not start the OpenCode catalog client"))?;
    let get = |path, deadline: Instant| {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ProviderError::timeout("OpenCode model discovery timed out"));
        }
        let mut url = url::Url::parse(&format!("http://{address}{path}"))
            .expect("loopback address and static API path form a URL");
        url.query_pairs_mut()
            .append_pair("location[directory]", directory);
        let response = client
            .get(url)
            .basic_auth("opencode", Some(password))
            .timeout(remaining)
            .send()
            .map_err(|_| ProviderError::other("Could not load OpenCode model catalog"))?;
        read_response(response)
    };

    // Like the OpenCode CLI, give the project's plugins time to activate before
    // querying the catalog. A cold location can return a successful empty list.
    let plugin_deadline = (Instant::now() + PLUGIN_TIMEOUT).min(deadline);
    while Instant::now() < plugin_deadline {
        check_cancelled(cancel)?;
        match get("/api/plugin", plugin_deadline) {
            Ok(plugins) if plugins["data"].as_array().is_some_and(Vec::is_empty) => {
                thread::sleep(Duration::from_millis(25));
            }
            _ => break,
        }
    }

    check_cancelled(cancel)?;
    let catalog = get("/api/model", deadline)?;
    parse_models(&catalog).map_err(ProviderError::protocol)
}

fn read_response(response: zed_reqwest::blocking::Response) -> Result<Value, ProviderError> {
    if !response.status().is_success() {
        return Err(ProviderError::protocol(
            "Could not load OpenCode model catalog",
        ));
    }
    let mut bytes = Vec::new();
    response
        .take(MAX_CATALOG_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| {
            ProviderError::new(
                ProviderErrorKind::Other,
                "Could not read OpenCode model catalog",
            )
            .with_io_kind(error.kind())
        })?;
    if bytes.len() as u64 > MAX_CATALOG_BYTES {
        return Err(ProviderError::protocol(
            "OpenCode model catalog is too large",
        ));
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| ProviderError::protocol("Invalid OpenCode model catalog"))
}

fn parse_models(catalog: &Value) -> Result<Vec<OpenCodeCatalogModel>, &'static str> {
    let data = catalog["data"]
        .as_array()
        .ok_or("Invalid OpenCode model catalog")?;
    if data.len() > MAX_MODELS {
        return Err("OpenCode model catalog is too large");
    }
    let mut ids = HashSet::new();
    let mut models = Vec::new();
    for item in data {
        let (Some(provider), Some(model), Some(variants)) = (
            item["providerID"].as_str(),
            item["id"].as_str(),
            item["variants"].as_array(),
        ) else {
            continue;
        };
        if provider.is_empty()
            || provider.contains(['/', '#'])
            || provider.chars().any(char::is_whitespace)
            || model.is_empty()
            || model.contains('#')
            || model.chars().any(char::is_whitespace)
        {
            continue;
        }
        let id = format!("{provider}/{model}");
        if id.starts_with('-') || !valid_model_id(&id) || !ids.insert(id.clone()) {
            continue;
        }
        let name = item["name"]
            .as_str()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(model);
        let mut seen = HashSet::new();
        let variants = variants
            .iter()
            .filter_map(|variant| variant["id"].as_str())
            .filter(|candidate| valid_opencode_variant(candidate) && seen.insert(*candidate))
            .map(str::to_owned)
            .collect();
        models.push(OpenCodeCatalogModel {
            id,
            name: name.into(),
            variants,
        });
    }
    Ok(models)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Cursor;

    #[test]
    fn accepts_only_an_ephemeral_ipv4_loopback_endpoint() {
        let output = b"ready\nserver listening on http://127.0.0.1:41097\n";
        let address = read_address(&mut Cursor::new(output)).unwrap();
        assert_eq!(address, SocketAddrV4::new(Ipv4Addr::LOCALHOST, 41097));
        assert!(parse_listening_port("server listening on http://example.org:41097").is_none());
        assert!(
            parse_listening_port("server listening on http://127.0.0.1:41097@example.org")
                .is_none()
        );
        assert!(parse_listening_port("server listening on http://127.0.0.1:0").is_none());
    }

    #[test]
    fn waits_for_project_plugins_before_fetching_models() {
        use std::{io::Write, net::TcpListener};

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let std::net::SocketAddr::V4(address) = listener.local_addr().unwrap() else {
            unreachable!("bound to IPv4 loopback");
        };
        let server = thread::spawn(move || {
            for (path, body) in [
                ("plugin", r#"{"data":[]}"#),
                ("plugin", r#"{"data":[{"id":"provider"}]}"#),
                (
                    "model",
                    r#"{"data":[{"providerID":"local","id":"model","variants":[{"id":"high"}]}]}"#,
                ),
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut request = BufReader::new(&mut stream);
                let mut line = String::new();
                request.read_line(&mut line).unwrap();
                assert_eq!(
                    line.trim_end(),
                    format!("GET /api/{path}?location%5Bdirectory%5D=Project+%26+notes HTTP/1.1"),
                );
                while line != "\r\n" {
                    line.clear();
                    assert_ne!(request.read_line(&mut line).unwrap(), 0);
                }
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len(),
                )
                .unwrap();
            }
        });
        let models = request_catalog(
            address,
            "test",
            Path::new("Project & notes"),
            Instant::now() + TIMEOUT,
            &AtomicBool::new(false),
        )
        .unwrap();
        server.join().unwrap();
        assert_eq!(models[0].id, "local/model");
        assert_eq!(models[0].variants, ["high"]);
    }

    #[test]
    fn handles_provider_models_and_deduplicates_valid_variants() {
        let models = parse_models(&json!({"data":[
            {"providerID":"local","id":"family/model","name":" Research ","variants":[{"id":"low"},{"id":"low"},{"id":"invalid#variant"},{"id":"high"}]},
            {"providerID":"invalid/provider","id":"name","variants":[]},
            {"providerID":"local","id":"second","variants":[]}
        ]})).unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(
            models[0],
            OpenCodeCatalogModel {
                id: "local/family/model".into(),
                name: "Research".into(),
                variants: vec!["low".into(), "high".into()]
            }
        );
        assert_eq!(models[1].name, "second");
    }
}
