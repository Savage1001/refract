use super::{AssistantTools, MAX_BYTES};
use crate::Project;
use serde_json::{Value, json};
use std::{
    fmt::Write as _,
    io::{self, BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

const MAX_HEADERS: usize = 16 * 1024;
const MAX_BODY: usize = 6 * MAX_BYTES;
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(15);
/// Consecutive non-transient accept errors before the worker gives up.
/// Transient errors retry at once; anything else (for example, running out
/// of file descriptors) backs off first so a persistent failure cannot spin
/// or silently kill tool calls for the rest of a warm session.
const MAX_ACCEPT_ERRORS: u32 = 8;
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(25);

struct ToolTurnState {
    tools: Option<AssistantTools>,
    authorization: Option<Zeroizing<String>>,
}

/// Loopback MCP tool server that stays bound across turns of one warm
/// project session. Between turns it holds no tools and no credential, so
/// every request is rejected; [`Self::begin_turn`] atomically installs the
/// next turn's tools with a freshly minted token.
pub struct AssistantToolServer {
    address: SocketAddr,
    url: String,
    state: Arc<Mutex<ToolTurnState>>,
    active_cancel: Arc<Mutex<Option<Arc<AtomicBool>>>>,
    stop: Arc<AtomicBool>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

fn lock_state(state: &Arc<Mutex<ToolTurnState>>) -> MutexGuard<'_, ToolTurnState> {
    state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AcceptAction {
    /// Give up on the listener.
    Stop,
    /// Retry at once: the error is transient and the listener is fine.
    Retry,
    /// Back off briefly and retry, unless too many errors happened in a row.
    RetryAfterDelay,
}

/// Decide what the accept loop does after an error, given how many
/// non-transient errors happened since the last successful accept.
fn accept_error_action(
    kind: io::ErrorKind,
    stopped: bool,
    consecutive_errors: u32,
) -> AcceptAction {
    if stopped {
        return AcceptAction::Stop;
    }
    match kind {
        io::ErrorKind::Interrupted
        | io::ErrorKind::WouldBlock
        | io::ErrorKind::ConnectionAborted
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::TimedOut => AcceptAction::Retry,
        _ if consecutive_errors + 1 >= MAX_ACCEPT_ERRORS => AcceptAction::Stop,
        _ => AcceptAction::RetryAfterDelay,
    }
}

impl AssistantToolServer {
    pub fn start() -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let address = listener.local_addr()?;
        let host = address.to_string();
        let url = format!("http://{host}/mcp");
        let state = Arc::new(Mutex::new(ToolTurnState {
            tools: None,
            authorization: None,
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let worker_state = state.clone();
        let worker_stop = stop.clone();
        let worker = thread::Builder::new()
            .name("refract-assistant-tools".into())
            .spawn(move || {
                let mut consecutive_errors = 0_u32;
                for stream in listener.incoming() {
                    if worker_stop.load(Ordering::Acquire) {
                        break;
                    }
                    let mut stream = match stream {
                        Ok(stream) => {
                            consecutive_errors = 0;
                            stream
                        }
                        Err(error) => {
                            let action = accept_error_action(
                                error.kind(),
                                worker_stop.load(Ordering::Acquire),
                                consecutive_errors,
                            );
                            match action {
                                AcceptAction::Stop => break,
                                AcceptAction::Retry => continue,
                                AcceptAction::RetryAfterDelay => {
                                    consecutive_errors += 1;
                                    thread::sleep(ACCEPT_RETRY_DELAY);
                                    continue;
                                }
                            }
                        }
                    };
                    if stream.set_read_timeout(Some(CONNECTION_TIMEOUT)).is_ok()
                        && stream.set_write_timeout(Some(CONNECTION_TIMEOUT)).is_ok()
                    {
                        let _ = serve(&mut stream, &host, &worker_state);
                    }
                }
            })?;
        Ok(Self {
            address,
            url,
            state,
            active_cancel: Arc::new(Mutex::new(None)),
            stop,
            worker: Mutex::new(Some(worker)),
        })
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    /// Activate one turn: install its tools and a new random capability
    /// token, replacing (and cancelling) any turn that was somehow still
    /// active. Returns the token to hand to the provider for this turn.
    pub fn begin_turn(&self, tools: AssistantTools) -> io::Result<String> {
        let token = new_token()?;
        let cancel = tools.cancel.clone();
        {
            let mut state = lock_state(&self.state);
            if let Some(previous) = state.tools.take() {
                previous.cancel.store(true, Ordering::Release);
            }
            state.authorization = Some(Zeroizing::new(format!("Bearer {token}")));
            state.tools = Some(tools);
        }
        *self
            .active_cancel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(cancel);
        Ok(token)
    }

    /// End the active turn: clear its credential and tools so requests
    /// between turns are rejected, and return the project as the turn left
    /// it (engine changes included).
    pub fn end_turn(&self) -> Option<Project> {
        // Cancel first, through the separate slot, so a tool call still in
        // flight (holding the state lock) aborts instead of blocking us.
        self.cancel_active();
        let tools = {
            let mut state = lock_state(&self.state);
            state.authorization = None;
            state.tools.take()
        };
        *self
            .active_cancel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        tools.map(|tools| tools.project)
    }

    pub fn finish(self) -> Option<Project> {
        self.close();
        self.end_turn()
    }

    /// Stop the listener and join the worker. Used when the warm session
    /// (and its project) is being torn down for good.
    pub fn close(&self) {
        self.request_stop();
        let worker = self
            .worker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(worker) = worker {
            let _ = worker.join();
        }
    }

    /// Stop accepting and cancel any active turn without joining the
    /// worker, for callers on the UI thread (project switch/close). The
    /// detached worker exits once its current connection ends.
    pub fn discard(&self) {
        self.request_stop();
        let _ = self
            .worker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
    }

    fn request_stop(&self) {
        self.stop.store(true, Ordering::Release);
        self.cancel_active();
        let _ = TcpStream::connect_timeout(&self.address, Duration::from_millis(250));
    }

    fn cancel_active(&self) {
        if let Some(cancel) = self
            .active_cancel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            cancel.store(true, Ordering::Release);
        }
    }
}

impl Drop for AssistantToolServer {
    fn drop(&mut self) {
        self.discard();
    }
}

fn new_token() -> io::Result<String> {
    let mut random = Zeroizing::new([0_u8; 32]);
    getrandom::fill(&mut *random)
        .map_err(|_| io::Error::other("Couldn’t create an assistant tool capability"))?;
    let mut token = String::with_capacity(64);
    for byte in random.iter() {
        write!(token, "{byte:02x}").expect("string writes succeed");
    }
    Ok(token)
}

fn serve(stream: &mut TcpStream, host: &str, state: &Arc<Mutex<ToolTurnState>>) -> io::Result<()> {
    let authorization = {
        let state = lock_state(state);
        state
            .authorization
            .as_ref()
            .map(|authorization| authorization.as_bytes().to_vec())
    };
    let Some(authorization) = authorization else {
        // No turn is active: the credential a warm provider process may
        // still remember is expired, whatever it presents.
        let sent = send_response(stream, "403 Forbidden", None);
        drain_request(stream);
        return sent;
    };
    let request = receive_request(&mut BufReader::new(&mut *stream), host, &authorization);
    match request {
        Ok(request) => {
            let mut state = lock_state(state);
            // Re-check the credential under the dispatch lock: the turn may
            // have ended (or rotated to a new token) while this request was
            // still being parsed, and a stale credential must never reach
            // the next turn's tools.
            let authorized = state.authorization.as_ref().is_some_and(|active| {
                bool::from(active.as_bytes().ct_eq(authorization.as_slice()))
            });
            let Some(tools) = state.tools.as_mut().filter(|_| authorized) else {
                drop(state);
                let sent = send_response(stream, "403 Forbidden", None);
                drain_request(stream);
                return sent;
            };
            match response(request, tools) {
                Some(response) => send_response(stream, "200 OK", Some(response)),
                None => send_response(stream, "202 Accepted", None),
            }
        }
        Err(failure) => {
            let sent = send_response(stream, failure.status(), None);
            drain_request(stream);
            sent
        }
    }
}

/// Briefly consume whatever request bytes remain after a rejection was
/// answered without reading the body. Closing a socket with unread bytes
/// queued resets the connection on some stacks (Windows: connection-reset
/// failing the peer's in-flight write); draining first turns the close
/// into a clean FIN after the response.
fn drain_request(stream: &mut TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
    let mut buffered = [0_u8; 2048];
    let mut drained = 0_usize;
    loop {
        match stream.read(&mut buffered) {
            Ok(0) | Err(_) => break,
            Ok(count) => {
                drained += count;
                if drained >= MAX_BODY {
                    break;
                }
            }
        }
    }
}

fn send_response(stream: &mut impl Write, status: &str, body: Option<Value>) -> io::Result<()> {
    let body = body
        .map(|value| serde_json::to_vec(&value))
        .transpose()?
        .unwrap_or_default();
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n",
        body.len()
    )?;
    if status.starts_with("405") {
        stream.write_all(b"Allow: POST\r\n")?;
    }
    stream.write_all(b"\r\n")?;
    stream.write_all(&body)?;
    stream.flush()
}

fn response(request: Value, tools: &mut AssistantTools) -> Option<Value> {
    let id = request.get("id").cloned();
    let method = request["method"].as_str();
    if request["jsonrpc"] != "2.0"
        || method.is_none()
        || id
            .as_ref()
            .is_some_and(|id| !id.is_string() && !id.is_i64() && !id.is_u64())
    {
        return Some(rpc_error(
            id.unwrap_or(Value::Null),
            -32600,
            "Invalid request",
        ));
    }
    if id.is_none() && method == Some("notifications/cancelled") {
        tools.cancel.store(true, Ordering::Release);
        return None;
    }
    let id = id?;
    let data = match method.unwrap() {
        "initialize" => {
            let proposed = request["params"]["protocolVersion"]
                .as_str()
                .unwrap_or_default();
            let version = match proposed {
                "2024-11-05" | "2025-03-26" | "2025-06-18" | "2025-11-25" => proposed,
                _ => "2025-11-25",
            };
            json!({
                "protocolVersion":version,
                "capabilities":{"tools":{"listChanged":false}},
                "serverInfo":{"name":"refract","version":"1.0.0"},
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({"tools": AssistantTools::definitions()}),
        "tools/call" => {
            let params = &request["params"];
            let Some(name) = params["name"].as_str() else {
                return Some(rpc_error(id, -32602, "Invalid tool parameters"));
            };
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            if !arguments.is_object() {
                return Some(rpc_error(id, -32602, "Invalid tool arguments"));
            }
            match tools.call(name, arguments) {
                Ok(result) => json!({"content":[{"type":"text","text":result.to_string()}]}),
                Err(error) => {
                    json!({"isError":true,"content":[{"type":"text","text":error.to_string()}]})
                }
            }
        }
        _ => return Some(rpc_error(id, -32601, "Method not found")),
    };
    Some(json!({"jsonrpc":"2.0","id":id,"result":data}))
}

fn rpc_error(id: Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

#[derive(Debug)]
enum HttpFailure {
    Invalid,
    Forbidden,
    NotFound,
    Method,
    Timeout,
    TooLarge,
    MediaType,
}

impl HttpFailure {
    fn status(&self) -> &'static str {
        match self {
            Self::Invalid => "400 Bad Request",
            Self::Forbidden => "403 Forbidden",
            Self::NotFound => "404 Not Found",
            Self::Method => "405 Method Not Allowed",
            Self::Timeout => "408 Request Timeout",
            Self::TooLarge => "413 Content Too Large",
            Self::MediaType => "415 Unsupported Media Type",
        }
    }
}

impl From<io::Error> for HttpFailure {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => Self::Timeout,
            _ => Self::Invalid,
        }
    }
}

fn receive_request(
    reader: &mut impl BufRead,
    host: &str,
    authorization: &[u8],
) -> Result<Value, HttpFailure> {
    let deadline = Instant::now() + CONNECTION_TIMEOUT;
    let mut header = Vec::new();
    while !header.ends_with(b"\r\n\r\n") {
        let remaining = MAX_HEADERS.saturating_sub(header.len());
        read_line(reader, &mut header, remaining, deadline)?;
    }
    let mut fields = [httparse::EMPTY_HEADER; 48];
    let mut request = httparse::Request::new(&mut fields);
    if !request
        .parse(&header)
        .map_err(|_| HttpFailure::Invalid)?
        .is_complete()
    {
        return Err(HttpFailure::Invalid);
    }
    if single_header(request.headers, "origin")?.is_some()
        || single_header(request.headers, "host")? != Some(host.as_bytes())
        || !single_header(request.headers, "authorization")?
            .is_some_and(|provided| bool::from(provided.ct_eq(authorization)))
    {
        return Err(HttpFailure::Forbidden);
    }
    if request.path != Some("/mcp") {
        return Err(HttpFailure::NotFound);
    }
    if request.method != Some("POST") {
        return Err(HttpFailure::Method);
    }
    let media_type = single_header(request.headers, "content-type")?
        .and_then(|value| std::str::from_utf8(value).ok())
        .and_then(|value| value.split(';').next())
        .map(str::trim);
    if !media_type.is_some_and(|value| value.eq_ignore_ascii_case("application/json")) {
        return Err(HttpFailure::MediaType);
    }
    let content_length = single_header(request.headers, "content-length")?;
    let transfer_encoding = single_header(request.headers, "transfer-encoding")?;
    let body = match (content_length, transfer_encoding) {
        (Some(length), None) => {
            let length = std::str::from_utf8(length)
                .ok()
                .and_then(|length| length.parse().ok())
                .ok_or(HttpFailure::Invalid)?;
            let mut body = Vec::new();
            read_body(reader, &mut body, length, deadline)?;
            body
        }
        (None, Some(encoding)) if encoding.eq_ignore_ascii_case(b"chunked") => {
            read_chunks(reader, deadline)?
        }
        _ => return Err(HttpFailure::Invalid),
    };
    serde_json::from_slice(&body).map_err(|_| HttpFailure::Invalid)
}

fn single_header<'a>(
    headers: &[httparse::Header<'a>],
    name: &str,
) -> Result<Option<&'a [u8]>, HttpFailure> {
    let mut headers = headers
        .iter()
        .filter(|header| header.name.eq_ignore_ascii_case(name));
    let value = headers.next().map(|header| header.value);
    if headers.next().is_some() {
        return Err(HttpFailure::Invalid);
    }
    Ok(value)
}

fn read_line(
    reader: &mut impl BufRead,
    output: &mut Vec<u8>,
    limit: usize,
    deadline: Instant,
) -> Result<(), HttpFailure> {
    let start = output.len();
    loop {
        if Instant::now() >= deadline {
            return Err(HttpFailure::Timeout);
        }
        let bytes = reader.fill_buf()?;
        if bytes.is_empty() {
            return Err(HttpFailure::Invalid);
        }
        let end = bytes
            .iter()
            .position(|byte| *byte == b'\n')
            .map(|index| index + 1);
        let count = end.unwrap_or(bytes.len());
        if output.len() - start + count > limit {
            return Err(HttpFailure::TooLarge);
        }
        output.extend_from_slice(&bytes[..count]);
        reader.consume(count);
        if end.is_some() {
            return Ok(());
        }
    }
}

fn read_body(
    reader: &mut impl Read,
    output: &mut Vec<u8>,
    mut count: usize,
    deadline: Instant,
) -> Result<(), HttpFailure> {
    if count > MAX_BODY.saturating_sub(output.len()) {
        return Err(HttpFailure::TooLarge);
    }
    let mut buffer = [0; 8192];
    while count > 0 {
        if Instant::now() >= deadline {
            return Err(HttpFailure::Timeout);
        }
        let max = count.min(buffer.len());
        let read = reader.read(&mut buffer[..max])?;
        if read == 0 {
            return Err(HttpFailure::Invalid);
        }
        output.extend_from_slice(&buffer[..read]);
        count -= read;
    }
    Ok(())
}

fn read_chunks(reader: &mut impl BufRead, deadline: Instant) -> Result<Vec<u8>, HttpFailure> {
    let mut body = Vec::new();
    let mut line = Vec::new();
    loop {
        line.clear();
        read_line(reader, &mut line, 1024, deadline)?;
        let count = line
            .strip_suffix(b"\r\n")
            .and_then(|line| line.split(|byte| *byte == b';').next())
            .and_then(|count| std::str::from_utf8(count).ok())
            .and_then(|count| usize::from_str_radix(count, 16).ok())
            .ok_or(HttpFailure::Invalid)?;
        if count == 0 {
            let mut trailer = Vec::new();
            read_line(reader, &mut trailer, MAX_HEADERS, deadline)?;
            while trailer != b"\r\n" && !trailer.ends_with(b"\r\n\r\n") {
                let remaining = MAX_HEADERS.saturating_sub(trailer.len());
                read_line(reader, &mut trailer, remaining, deadline)?;
            }
            return Ok(body);
        }
        read_body(reader, &mut body, count, deadline)?;
        let mut ending = [0; 2];
        reader.read_exact(&mut ending)?;
        if ending != *b"\r\n" {
            return Err(HttpFailure::Invalid);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{conversation::ConversationId, create_project};
    use std::io::Cursor;

    const HOST: &str = "127.0.0.1:41234";
    const AUTHORIZATION: &str = "Bearer fixture-capability";

    fn request(headers: &str, body: &str) -> Cursor<Vec<u8>> {
        Cursor::new(format!(
            "POST /mcp HTTP/1.1\r\nHost: {HOST}\r\nAuthorization: {AUTHORIZATION}\r\nContent-Type: application/json\r\n{headers}\r\n{body}"
        ).into_bytes())
    }

    #[test]
    fn accepts_bounded_json_with_fixed_or_chunked_body() {
        let body = r#"{"jsonrpc":"2.0","method":"ping","id":1}"#;
        let size = format!("Content-Length: {}\r\n", body.len());
        let expected: Value = serde_json::from_str(body).unwrap();
        assert_eq!(
            receive_request(&mut request(&size, body), HOST, AUTHORIZATION.as_bytes()).unwrap(),
            expected
        );
        let chunks = format!("{:x}\r\n{body}\r\n0\r\n\r\n", body.len());
        assert_eq!(
            receive_request(
                &mut request("Transfer-Encoding: chunked\r\n", &chunks),
                HOST,
                AUTHORIZATION.as_bytes()
            )
            .unwrap(),
            expected
        );
    }

    #[test]
    fn rejects_cross_origin_invalid_authority_ambiguous_or_oversized_requests() {
        assert!(matches!(
            receive_request(
                &mut request("Content-Length: 2\r\nOrigin: https://example.org\r\n", "{}"),
                HOST,
                AUTHORIZATION.as_bytes()
            ),
            Err(HttpFailure::Forbidden)
        ));
        assert!(matches!(
            receive_request(
                &mut request("Content-Length: 2\r\n", "{}"),
                "localhost:41234",
                AUTHORIZATION.as_bytes()
            ),
            Err(HttpFailure::Forbidden)
        ));
        assert!(matches!(
            receive_request(
                &mut request("Content-Length: 2\r\n", "{}"),
                HOST,
                b"Bearer different-capability"
            ),
            Err(HttpFailure::Forbidden)
        ));
        assert!(matches!(
            receive_request(
                &mut request("Content-Length: 2\r\nTransfer-Encoding: chunked\r\n", "{}"),
                HOST,
                AUTHORIZATION.as_bytes()
            ),
            Err(HttpFailure::Invalid)
        ));
        let length = format!("Content-Length: {}\r\n", MAX_BODY + 1);
        assert!(matches!(
            receive_request(&mut request(&length, ""), HOST, AUTHORIZATION.as_bytes()),
            Err(HttpFailure::TooLarge)
        ));
    }

    #[test]
    fn accepts_and_echoes_unsigned_64_bit_request_ids() {
        let root = tempfile::tempdir().unwrap();
        let project = create_project(root.path(), "Paper").unwrap();
        let mut tools = AssistantTools::new(
            root.path().to_owned(),
            project,
            ConversationId::default(),
            Arc::new(AtomicBool::new(false)),
        );
        let id = i64::MAX as u64 + 1;
        let reply = response(json!({"jsonrpc":"2.0","method":"ping","id":id}), &mut tools)
            .expect("an unsigned 64-bit id is a valid request");
        assert_eq!(reply["id"].as_u64(), Some(id));
        assert_eq!(reply["result"], json!({}));
    }

    #[test]
    fn cancelled_notification_stops_the_active_turn() {
        let root = tempfile::tempdir().unwrap();
        let project = create_project(root.path(), "Paper").unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let mut tools = AssistantTools::new(
            root.path().to_owned(),
            project,
            ConversationId::default(),
            cancel.clone(),
        );
        // A notification has no id, so the server answers 202 Accepted.
        assert!(
            response(
                json!({
                    "jsonrpc":"2.0",
                    "method":"notifications/cancelled",
                    "params":{"requestId":1,"reason":"user stopped the turn"}
                }),
                &mut tools
            )
            .is_none()
        );
        assert!(cancel.load(Ordering::Acquire));
    }

    #[test]
    fn retries_transient_accept_errors_and_stops_after_persistent_ones() {
        for kind in [
            io::ErrorKind::Interrupted,
            io::ErrorKind::WouldBlock,
            io::ErrorKind::ConnectionAborted,
            io::ErrorKind::ConnectionReset,
            io::ErrorKind::TimedOut,
        ] {
            assert_eq!(accept_error_action(kind, false, 0), AcceptAction::Retry);
            // A transient error never counts toward the give-up threshold.
            assert_eq!(
                accept_error_action(kind, false, MAX_ACCEPT_ERRORS),
                AcceptAction::Retry
            );
        }
        assert_eq!(
            accept_error_action(io::ErrorKind::Other, true, 0),
            AcceptAction::Stop
        );
        for errors in 0..MAX_ACCEPT_ERRORS - 1 {
            assert_eq!(
                accept_error_action(io::ErrorKind::Other, false, errors),
                AcceptAction::RetryAfterDelay
            );
        }
        assert_eq!(
            accept_error_action(io::ErrorKind::Other, false, MAX_ACCEPT_ERRORS - 1),
            AcceptAction::Stop
        );
    }

    #[test]
    fn serves_only_registered_tools_for_the_selected_project() {
        let root = tempfile::tempdir().unwrap();
        let project = create_project(root.path(), "Paper").unwrap();
        let mut tools = AssistantTools::new(
            root.path().to_owned(),
            project,
            ConversationId::default(),
            Arc::new(AtomicBool::new(false)),
        );
        let init = response(
            json!({
                "jsonrpc":"2.0","method":"initialize","id":"init",
                "params":{"protocolVersion":"2025-03-26"}
            }),
            &mut tools,
        )
        .unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
        assert!(
            response(
                json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
                &mut tools
            )
            .is_none()
        );
        let list = response(
            json!({"jsonrpc":"2.0","method":"tools/list","id":1}),
            &mut tools,
        )
        .unwrap();
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 9);
        let args = json!({"name":"project_list"});
        let call = response(
            json!({"jsonrpc":"2.0","method":"tools/call","params":args,"id":2}),
            &mut tools,
        )
        .unwrap();
        let content: Value =
            serde_json::from_str(call["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(content["files"], json!(["main.tex"]));
    }

    #[test]
    fn rejects_requests_without_an_active_turn() {
        let root = tempfile::tempdir().unwrap();
        let project = create_project(root.path(), "Paper").unwrap();
        let server = AssistantToolServer::start().unwrap();
        {
            let state = lock_state(&server.state);
            assert!(state.tools.is_none());
            assert!(state.authorization.is_none());
        }
        let tools = AssistantTools::new(
            root.path().to_owned(),
            project.clone(),
            ConversationId::default(),
            Arc::new(AtomicBool::new(false)),
        );
        let first_token = server.begin_turn(tools).unwrap();
        {
            let state = lock_state(&server.state);
            assert_eq!(
                state.authorization.as_ref().map(|auth| auth.as_str()),
                Some(format!("Bearer {first_token}").as_str())
            );
        }
        assert_eq!(server.end_turn().unwrap().id, project.id);
        {
            let state = lock_state(&server.state);
            assert!(state.tools.is_none());
            assert!(state.authorization.is_none());
        }
        let tools = AssistantTools::new(
            root.path().to_owned(),
            project,
            ConversationId::default(),
            Arc::new(AtomicBool::new(false)),
        );
        let second_token = server.begin_turn(tools).unwrap();
        assert_ne!(first_token, second_token);
        let state = lock_state(&server.state);
        assert_eq!(
            state.authorization.as_ref().map(|auth| auth.as_str()),
            Some(format!("Bearer {second_token}").as_str())
        );
    }

    #[test]
    #[ignore = "opens a loopback listener for CI"]
    fn serves_an_authenticated_turn_and_releases_its_listener() {
        let root = tempfile::tempdir().unwrap();
        let project = create_project(root.path(), "Paper").unwrap();
        let make_tools = || {
            AssistantTools::new(
                root.path().to_owned(),
                project.clone(),
                ConversationId::default(),
                Arc::new(AtomicBool::new(false)),
            )
        };
        let server = AssistantToolServer::start().unwrap();
        assert!(server.address.ip().is_loopback());
        let call = |token: &str| -> String {
            let body = r#"{"jsonrpc":"2.0","method":"tools/call","id":1,"params":{"name":"project_list"}}"#;
            let mut client = TcpStream::connect(server.address).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            write!(
                client,
                "POST /mcp HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                server.address,
                token,
                body.len(),
                body,
            )
            .unwrap();
            let mut reply = String::new();
            // A rejection closes with unread request bytes; keep whatever
            // arrived instead of failing on the reset.
            let _ = client.read_to_string(&mut reply);
            reply
        };

        // No turn is active yet: even a well-formed request is rejected.
        assert!(call("stale-token").starts_with("HTTP/1.1 403"));

        let first_token = server.begin_turn(make_tools()).unwrap();
        let reply = call(&first_token);
        assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
        let (_, reply) = reply.split_once("\r\n\r\n").unwrap();
        let result: Value = serde_json::from_str(reply).unwrap();
        assert_eq!(
            result["result"]["content"][0]["text"],
            r#"{"files":["main.tex"]}"#
        );
        assert!(call("wrong-token").starts_with("HTTP/1.1 403"));

        // Between turns the previous credential is expired.
        assert_eq!(server.end_turn().unwrap().id, project.id);
        assert!(call(&first_token).starts_with("HTTP/1.1 403"));

        // The next turn rotates the token; the old one stays rejected.
        let second_token = server.begin_turn(make_tools()).unwrap();
        assert_ne!(first_token, second_token);
        assert!(call(&first_token).starts_with("HTTP/1.1 403"));
        assert!(call(&second_token).starts_with("HTTP/1.1 200"));

        let address = server.address;
        assert_eq!(server.finish().unwrap().id, project.id);
        assert!(TcpStream::connect_timeout(&address, Duration::from_millis(250)).is_err());
    }
}
