//! Loopback redirect listener for the Google OAuth desktop flow.

use std::{
    collections::HashMap,
    io::{self, Read, Write},
    net::{TcpListener, TcpStream},
    thread,
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;
use url::form_urlencoded;
use zeroize::Zeroizing;

const CALLBACK_PATH: &str = "/";
const MAX_CALLBACK: usize = 8192;
const POLL: Duration = Duration::from_millis(100);

pub(super) enum Error {
    Timeout,
    Failed,
}

pub(super) struct Callback {
    pub(super) code: Option<String>,
    pub(super) error: Option<String>,
}

/// Wait for the browser to hit the loopback listener with the matching OAuth
/// state. Unrelated requests (favicon, invalid state) get a small error page
/// and the listener keeps waiting until the deadline.
pub(super) fn wait_for_code(
    listener: &TcpListener,
    host: &str,
    state: &str,
    deadline: Instant,
) -> Result<Callback, Error> {
    loop {
        if Instant::now() >= deadline {
            return Err(Error::Timeout);
        }
        match listener.accept() {
            Ok((mut stream, peer)) if peer.ip().is_loopback() => {
                stream
                    .set_read_timeout(Some(POLL))
                    .map_err(|_| Error::Failed)?;
                stream
                    .set_write_timeout(Some(POLL))
                    .map_err(|_| Error::Failed)?;
                let until = deadline.min(Instant::now() + Duration::from_secs(3));
                let Some(request) = read_request(&mut stream, until) else {
                    respond(
                        &mut stream,
                        "400 Bad Request",
                        "Invalid Google Drive callback.",
                    );
                    continue;
                };
                let Some(parameters) = parse_callback(&request[..], host, state) else {
                    respond(
                        &mut stream,
                        "400 Bad Request",
                        "Invalid Google Drive callback.",
                    );
                    continue;
                };
                let text = if parameters.contains_key("error") {
                    "Google Drive connection was cancelled."
                } else {
                    "Return to Refract to finish connecting Google Drive."
                };
                respond(&mut stream, "200 OK", text);
                return Ok(Callback {
                    code: parameters.get("code").cloned(),
                    error: parameters.get("error").cloned(),
                });
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => thread::sleep(POLL),
            Err(_) => return Err(Error::Failed),
        }
    }
}

fn read_request(stream: &mut TcpStream, deadline: Instant) -> Option<Zeroizing<Vec<u8>>> {
    let mut bytes = Zeroizing::new(Vec::new());
    let mut buffer = [0_u8; 1024];
    while bytes.len() < MAX_CALLBACK && Instant::now() < deadline {
        match stream.read(&mut buffer) {
            Ok(0) => return None,
            Ok(count) => {
                bytes.extend_from_slice(&buffer[..count]);
                if bytes.windows(4).any(|window| window == b"\r\n\r\n") {
                    return Some(bytes);
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Err(_) => return None,
        }
    }
    None
}

fn parse_callback(bytes: &[u8], host: &str, state: &str) -> Option<HashMap<String, String>> {
    let mut headers = [httparse::EMPTY_HEADER; 48];
    let mut request = httparse::Request::new(&mut headers);
    if !request.parse(bytes).ok()?.is_complete() || request.method != Some("GET") {
        return None;
    }
    let mut hosts = request
        .headers
        .iter()
        .filter(|header| header.name.eq_ignore_ascii_case("Host"));
    if hosts.next()?.value != host.as_bytes() || hosts.next().is_some() {
        return None;
    }
    let (path, query) = request.path?.split_once('?')?;
    if path != CALLBACK_PATH {
        return None;
    }
    let mut parameters = HashMap::new();
    for (name, value) in form_urlencoded::parse(query.as_bytes()) {
        if matches!(name.as_ref(), "state" | "code" | "error")
            && parameters
                .insert(name.into_owned(), value.into_owned())
                .is_some()
        {
            return None;
        }
    }
    let callback_state = parameters.remove("state")?;
    bool::from(callback_state.as_bytes().ct_eq(state.as_bytes())).then_some(parameters)
}

fn respond(stream: &mut TcpStream, status: &str, text: &str) {
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nCache-Control: no-store\r\nContent-Type: text/plain; charset=utf-8\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'none'\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
        text.len()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(target: &str, host: &str) -> String {
        format!("GET {target} HTTP/1.1\r\nHost: {host}\r\n\r\n")
    }

    #[test]
    fn only_accepts_matching_loopback_callbacks() {
        let host = "127.0.0.1:12345";
        let valid = request("/?state=expected&code=synthetic-code", host);
        assert_eq!(
            parse_callback(valid.as_bytes(), host, "expected").unwrap()["code"],
            "synthetic-code"
        );
        for (target, header) in [
            ("/?state=wrong&code=synthetic-code", host),
            ("/?state=expected&state=expected", host),
            ("/?state=expected&code=one&code=two", host),
            ("/favicon.ico", host),
            ("/?state=expected", "localhost:12345"),
        ] {
            assert!(
                parse_callback(request(target, header).as_bytes(), host, "expected").is_none(),
                "{target} {header}"
            );
        }
        let error = request("/?state=expected&error=access_denied", host);
        assert_eq!(
            parse_callback(error.as_bytes(), host, "expected").unwrap()["error"],
            "access_denied"
        );
    }

    #[test]
    fn ignores_unrelated_callback_parameters_and_rejects_other_methods() {
        let host = "127.0.0.1:12345";
        let callback = request(
            "/?state=expected&code=synthetic-code&scope=ignored&authuser=0",
            host,
        );
        let parsed = parse_callback(callback.as_bytes(), host, "expected").unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed["code"], "synthetic-code");
        let post =
            "POST /?state=expected&code=synthetic-code HTTP/1.1\r\nHost: 127.0.0.1:12345\r\n\r\n";
        assert!(parse_callback(post.as_bytes(), host, "expected").is_none());
    }
}
