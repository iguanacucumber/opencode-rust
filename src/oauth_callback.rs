//! Local one-shot OAuth callback listener.
//!
//! Binds `127.0.0.1:<port>`, accepts a single HTTP `GET` (the browser
//! redirect from the provider), parses the `code` / `state` / `error`
//! query parameters, answers with a small `200 text/html`
//! "Authentication complete" page, and resolves the returned receiver
//! with the parsed [`CallbackQuery`].
//!
//! Typical use:
//!
//! ```text
//! let (rx, handle) = oauth_callback::start_callback_server(3456).await?;
//! let url = oauth_callback::callback_url(3456, "/callback");
//! // register `url` as the OAuth redirect_uri and open it in a browser...
//! let query = tokio::time::timeout(Duration::from_secs(120), rx).await?;
//! ```
//!
//! Timeout / shutdown is the caller's job: wrap the receiver in a
//! timeout and, on expiry, drop the receiver (the spawned listener
//! task watches for that via `Sender::closed()` and exits, freeing
//! the port) and/or call `handle.abort()`. Dropping the
//! [`JoinHandle`](tokio::task::JoinHandle) alone does not abort the
//! task; abort it or drop the receiver.
//!
//! [`CallbackQuery::path`] is the request path without the query
//! string (e.g. `/callback`). Query keys and values are
//! percent-decoded, with `+` treated as a space; when a parameter is
//! repeated, the first occurrence wins.

use std::io;
use std::net::Ipv4Addr;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

/// Body of the page served to the browser after the callback.
#[allow(dead_code)]
pub const SUCCESS_HTML: &str = "<!doctype html>\n<html lang=\"en\"><head><meta charset=\"utf-8\"><title>Authentication complete</title></head><body><h1>Authentication complete</h1><p>You may close this window and return to the application.</p></body></html>\n";

/// Upper bound on the request head read from the browser before
/// parsing (request line plus headers; the body of a `GET` redirect
/// is empty).
#[allow(dead_code)]
const MAX_REQUEST_HEAD_BYTES: usize = 65_536;

/// Parsed OAuth callback: the redirect's query parameters and path.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[allow(dead_code)]
pub struct CallbackQuery {
    /// `code` query parameter, percent-decoded.
    pub code: Option<String>,
    /// `state` query parameter, percent-decoded.
    pub state: Option<String>,
    /// `error` query parameter, percent-decoded.
    pub error: Option<String>,
    /// Request path without the query string (e.g. `/callback`);
    /// empty when the request line could not be parsed.
    pub path: String,
}

/// Loopback redirect URI for a callback listener on `port`:
/// `http://127.0.0.1:<port><path>`. A missing leading `/` in `path`
/// is added, and an empty `path` becomes `/`.
#[must_use]
#[allow(dead_code)]
pub fn callback_url(port: u16, path: &str) -> String {
    let path = if path.is_empty() {
        "/".to_owned()
    } else if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("/{path}")
    };
    format!("http://127.0.0.1:{port}{path}")
}

/// Bind `127.0.0.1:port` and spawn the one-shot listener. The
/// receiver resolves with the [`CallbackQuery`] from the first
/// accepted connection; the task then ends (freeing the port).
/// Dropping the receiver before any connection arrives cancels the
/// task and frees the port too; `handle.abort()` also ends it.
#[allow(dead_code)]
pub async fn start_callback_server(port: u16) -> io::Result<(oneshot::Receiver<CallbackQuery>, JoinHandle<()>)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
    Ok(start_callback_server_on(listener))
}

/// Spawn the one-shot listener on an already-bound `listener` (for
/// an ephemeral port, bind `127.0.0.1:0` yourself, read
/// `listener.local_addr()`, then hand it over). Same
/// receiver/handle and shutdown semantics as
/// [`start_callback_server`].
#[must_use]
#[allow(dead_code)]
pub fn start_callback_server_on(listener: TcpListener) -> (oneshot::Receiver<CallbackQuery>, JoinHandle<()>) {
    let (mut tx, rx) = oneshot::channel();
    let handle = tokio::spawn(async move {
        tokio::select! {
            biased;
            // Caller dropped the receiver (e.g. after a timeout):
            // exit now, dropping the listener and freeing the port.
            _ = tx.closed() => {}
            result = serve_once(listener) => {
                if let Ok(query) = result {
                    let _ = tx.send(query);
                }
            }
        }
    });
    (rx, handle)
}

/// Accept exactly one connection on `listener`, read its request
/// head, respond `200 text/html` with [`SUCCESS_HTML`], and return
/// the parsed [`CallbackQuery`]. A non-`GET` request line or an
/// unparseable one yields a default (empty) query, but the
/// connection is still answered and consumed.
#[allow(dead_code)]
pub async fn serve_once(listener: TcpListener) -> io::Result<CallbackQuery> {
    let (mut stream, _peer_addr) = listener.accept().await?;
    let request_head = read_request_head(&mut stream).await?;
    let query = parse_request_head(&request_head);

    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        SUCCESS_HTML.len(),
        SUCCESS_HTML
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.flush().await;
    let _ = stream.shutdown().await;
    Ok(query)
}

#[allow(dead_code)]
async fn read_request_head(stream: &mut TcpStream) -> io::Result<String> {
    let mut buf: Vec<u8> = Vec::with_capacity(4096);
    let mut chunk = [0u8; 1024];
    loop {
        if buf.len() >= MAX_REQUEST_HEAD_BYTES || contains_subslice(&buf, b"\r\n\r\n") || contains_subslice(&buf, b"\n\n") {
            break;
        }
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

#[allow(dead_code)]
fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|window| window == needle)
}

#[allow(dead_code)]
fn parse_request_head(head: &str) -> CallbackQuery {
    let mut parts = head.lines().next().unwrap_or_default().split_whitespace();
    let method = parts.next().unwrap_or_default();
    let Some(target) = parts.next() else {
        return CallbackQuery::default();
    };
    if method != "GET" {
        return CallbackQuery::default();
    }
    parse_target(target)
}

#[allow(dead_code)]
fn parse_target(target: &str) -> CallbackQuery {
    // Fragments are never sent by browsers, but strip one if present.
    let target = target.split('#').next().unwrap_or_default();
    let target = strip_absolute_form(target);
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, query),
        None => (target, ""),
    };

    let mut out = CallbackQuery {
        path: path.to_owned(),
        ..CallbackQuery::default()
    };
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = match pair.split_once('=') {
            Some((key, value)) => (key, value),
            None => (pair, ""),
        };
        let key = percent_decode(key, true);
        let value = percent_decode(value, true);
        match key.as_str() {
            "code" if out.code.is_none() => out.code = Some(value),
            "state" if out.state.is_none() => out.state = Some(value),
            "error" if out.error.is_none() => out.error = Some(value),
            _ => {}
        }
    }
    out
}

/// Accept an absolute-form target (`http://host[:port]/path?...`, as
/// sent to a proxy) by dropping the scheme and authority.
#[allow(dead_code)]
fn strip_absolute_form(target: &str) -> &str {
    let Some(rest) = target.strip_prefix("http://").or_else(|| target.strip_prefix("https://")) else {
        return target;
    };
    match rest.find('/') {
        Some(idx) => &rest[idx..],
        None => "/",
    }
}

#[allow(dead_code)]
fn percent_decode(input: &str, plus_as_space: bool) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => match (hex_value(bytes[i + 1]), hex_value(bytes[i + 2])) {
                (Some(high), Some(low)) => {
                    out.push((high << 4) | low);
                    i += 3;
                }
                _ => {
                    out.push(b'%');
                    i += 1;
                }
            },
            b'+' if plus_as_space => {
                out.push(b' ');
                i += 1;
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[allow(dead_code)]
fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

use std::time::Duration;

/// Upstream OpenAI (`chatgpt-browser`) callback ports, in fallback
/// order: `packages/core/src/plugin/provider/openai.ts:22-23`
/// (`callbackPort` 1455, `callbackFallbackPort` 1457), asserted by
/// `fetch.test.ts:446-487`.
#[allow(dead_code)]
pub const OPENAI_CALLBACK_PORTS: [u16; 2] = [1455, 1457];

/// Upstream OpenAI callback path (`openai.ts:75,107`):
/// `/auth/callback` (any other path is `404` upstream).
#[allow(dead_code)]
pub const OPENAI_CALLBACK_PATH: &str = "/auth/callback";

/// Upstream OpenAI OAuth client id (`openai.ts:20`).
#[allow(dead_code)]
pub const OPENAI_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";

/// Upstream OpenAI authorize endpoint (`openai.ts:21,414`):
/// `{issuer}/oauth/authorize` with issuer `https://auth.openai.com`.
#[allow(dead_code)]
pub const OPENAI_AUTHORIZE_BASE: &str = "https://auth.openai.com/oauth/authorize";

/// Upstream OpenAI browser-flow scope (`openai.ts:418`).
#[allow(dead_code)]
pub const OPENAI_SCOPE: &str = "openid profile email offline_access";

/// Loopback OAuth `redirect_uri` for `port`/`path`.
///
/// Thin reuse of [`callback_url`] (same normalization:
/// `http://127.0.0.1:<port><path>`). Providers that require a
/// literal `localhost` host (see [`openai_redirect_uri`]) must not
/// use this helper for their `redirect_uri`.
#[must_use]
#[allow(dead_code)]
pub fn oauth_redirect_uri(port: u16, path: &str) -> String {
    callback_url(port, path)
}

/// OpenAI (`chatgpt-browser`) `redirect_uri`:
/// `http://localhost:<port>/auth/callback`.
///
/// Unlike [`oauth_redirect_uri`], the host is the literal
/// `localhost`, matching upstream (`openai.ts:107`) and the exact
/// assertion in `fetch.test.ts:455` (port 1455) / `:468` (port
/// 1457). Use this for OpenAI authorize URLs; the listener itself
/// still binds `127.0.0.1` (see [`start_callback_server`]).
#[must_use]
#[allow(dead_code)]
pub fn openai_redirect_uri(port: u16) -> String {
    format!("http://localhost:{port}{OPENAI_CALLBACK_PATH}")
}

/// Extract `(code, state)` from a parsed callback.
///
/// Error precedence (mirrors upstream `openai.ts:79-92`, which
/// checks the provider `error` before `code`/`state`):
/// a non-empty `error` yields `Err("OAuth callback error: <error>")`
/// even when `code` is present (upstream prefers
/// `error_description`, which [`CallbackQuery`] does not capture).
/// Missing or empty `code` yields
/// `Err("Missing authorization code")`; missing or empty `state`
/// yields `Err("Missing OAuth state")`. An empty `error` is
/// ignored. Callers must still compare `state` against the value
/// they generated — this helper only checks presence.
#[allow(dead_code)]
pub fn parse_callback_query(query: &CallbackQuery) -> Result<(String, String), String> {
    if let Some(error) = query.error.as_deref().filter(|error| !error.is_empty()) {
        return Err(format!("OAuth callback error: {error}"));
    }
    let code = query
        .code
        .as_deref()
        .filter(|code| !code.is_empty())
        .ok_or_else(|| "Missing authorization code".to_owned())?;
    let state = query
        .state
        .as_deref()
        .filter(|state| !state.is_empty())
        .ok_or_else(|| "Missing OAuth state".to_owned())?;
    Ok((code.to_owned(), state.to_owned()))
}

/// Build an OAuth authorize URL:
/// `{base}?response_type=code&client_id=…&redirect_uri=…&scope=…&state=…`
/// (parameters in that order). If `base` already contains a query,
/// parameters are appended with `&`; a trailing `?`/`&` on `base`
/// is reused as-is. Keys and values are percent-encoded (see
/// `percent_encode`). For the full upstream OpenAI parameter set
/// (PKCE and extras), use [`openai_authorize_url`].
#[must_use]
#[allow(dead_code)]
pub fn authorize_url(base: &str, client_id: &str, redirect_uri: &str, state: &str, scope: &str) -> String {
    build_query_url(
        base,
        &[
            ("response_type", "code"),
            ("client_id", client_id),
            ("redirect_uri", redirect_uri),
            ("scope", scope),
            ("state", state),
        ],
    )
}

/// Build an authorize URL from an explicit ordered parameter list using
/// the same RFC 3986 encoding and base-query handling as
/// [`authorize_url`].
#[must_use]
#[allow(dead_code)]
pub fn authorize_url_with_params(base: &str, params: &[(&str, &str)]) -> String {
    build_query_url(base, params)
}

/// Build the upstream OpenAI (`chatgpt-browser`) authorize URL
/// (`openai.ts:413-426`, `authorizeURL`): parameters in upstream
/// insertion order — `response_type=code`, `client_id`, `redirect_uri`,
/// `scope`, `code_challenge`, `code_challenge_method=S256`,
/// `id_token_add_organizations=true`,
/// `codex_cli_simplified_flow=true`, `state`, `originator=opencode` —
/// on [`OPENAI_AUTHORIZE_BASE`]. Percent-encoding matches
/// [`authorize_url`] (RFC 3986 unreserved set, space as `%20`;
/// decoded parameters are identical to upstream's
/// `URLSearchParams`, which encodes space as `+`).
#[must_use]
#[allow(dead_code)]
pub fn openai_authorize_url(redirect_uri: &str, code_challenge: &str, state: &str) -> String {
    build_query_url(
        OPENAI_AUTHORIZE_BASE,
        &[
            ("response_type", "code"),
            ("client_id", OPENAI_CLIENT_ID),
            ("redirect_uri", redirect_uri),
            ("scope", OPENAI_SCOPE),
            ("code_challenge", code_challenge),
            ("code_challenge_method", "S256"),
            ("id_token_add_organizations", "true"),
            ("codex_cli_simplified_flow", "true"),
            ("state", state),
            ("originator", "opencode"),
        ],
    )
}

/// Spawn a loopback callback listener that keeps listening until a `GET`
/// reaches `expected_path` with a matching `state` and a non-empty
/// `code`. Requests to other paths get `404` and are ignored (matching
/// upstream `openai.ts:73-104`); a provider `error`, state mismatch, or
/// missing code gets `400` and resolves with `Err(message)`. A valid
/// callback gets `200` + [`SUCCESS_HTML`] and resolves with the parsed
/// [`CallbackQuery`]. Dropping the receiver (or aborting the returned
/// handle) closes the listener and frees the port.
#[must_use]
#[allow(dead_code)]
pub fn start_validated_callback_server_on(
    listener: TcpListener,
    expected_path: String,
    expected_state: String,
) -> (oneshot::Receiver<Result<CallbackQuery, String>>, JoinHandle<()>) {
    let (mut tx, rx) = oneshot::channel();
    let handle = tokio::spawn(async move {
        tokio::select! {
            biased;
            _ = tx.closed() => {}
            result = serve_until_valid_callback(listener, &expected_path, &expected_state) => {
                let _ = tx.send(result);
            }
        }
    });
    (rx, handle)
}

#[allow(dead_code)]
async fn serve_until_valid_callback(listener: TcpListener, expected_path: &str, expected_state: &str) -> Result<CallbackQuery, String> {
    loop {
        let (mut stream, _peer_addr) = listener
            .accept()
            .await
            .map_err(|error| format!("OAuth callback listener failed: {error}"))?;
        let head = match tokio::time::timeout(Duration::from_secs(5), read_request_head(&mut stream)).await {
            Ok(Ok(head)) => head,
            _ => {
                write_callback_response(&mut stream, 400, "text/plain; charset=utf-8", "Bad Request").await;
                continue;
            }
        };
        let query = parse_request_head(&head);
        if query.path != expected_path {
            write_callback_response(&mut stream, 404, "text/plain; charset=utf-8", "Not Found").await;
            continue;
        }
        if let Some(error) = query.error.as_deref().filter(|error| !error.is_empty()) {
            let message = format!("OAuth callback error: {error}");
            write_callback_response(&mut stream, 400, "text/html; charset=utf-8", "Authentication failed").await;
            return Err(message);
        }
        if query.state.as_deref() != Some(expected_state) {
            write_callback_response(&mut stream, 400, "text/html; charset=utf-8", "Authentication failed").await;
            return Err("Invalid OAuth state".to_owned());
        }
        if query.code.as_deref().filter(|code| !code.is_empty()).is_none() {
            write_callback_response(&mut stream, 400, "text/html; charset=utf-8", "Authentication failed").await;
            return Err("Missing authorization code".to_owned());
        }
        write_callback_response(&mut stream, 200, "text/html; charset=utf-8", SUCCESS_HTML).await;
        return Ok(query);
    }
}

#[allow(dead_code)]
async fn write_callback_response(stream: &mut TcpStream, status: u16, content_type: &str, body: &str) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        _ => "Error",
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.flush().await;
    let _ = stream.shutdown().await;
}

/// Bind `127.0.0.1:port`, wait up to `timeout` for the single
/// browser callback, and return its [`CallbackQuery`]. On timeout
/// the receiver is dropped (which ends the listener task and frees
/// the port) and `Err("timed out waiting for OAuth callback after …")`
/// is returned. Bind failures are returned as
/// `Err("failed to bind OAuth callback port <port>: <io error>")`.
#[allow(dead_code)]
pub async fn wait_for_callback(port: u16, timeout: Duration) -> Result<CallbackQuery, String> {
    let (rx, handle) = start_callback_server(port)
        .await
        .map_err(|error| format!("failed to bind OAuth callback port {port}: {error}"))?;
    wait_for_callback_receiver(rx, handle, timeout).await
}

/// Like [`wait_for_callback`], but on an already-bound `listener`
/// (for an ephemeral `127.0.0.1:0` bind whose port the caller read
/// first, or a port obtained through caller-controlled
/// bind/retry/fallback logic).
#[allow(dead_code)]
pub async fn wait_for_callback_on(listener: TcpListener, timeout: Duration) -> Result<CallbackQuery, String> {
    let (rx, handle) = start_callback_server_on(listener);
    wait_for_callback_receiver(rx, handle, timeout).await
}

#[allow(dead_code)]
async fn wait_for_callback_receiver(
    rx: oneshot::Receiver<CallbackQuery>,
    handle: JoinHandle<()>,
    timeout: Duration,
) -> Result<CallbackQuery, String> {
    match tokio::time::timeout(timeout, rx).await {
        Ok(Ok(query)) => {
            let _ = handle.await;
            Ok(query)
        }
        Ok(Err(_closed)) => {
            // Sender was dropped without sending: the listener task
            // is ending on its own; abort only guards against a hang.
            handle.abort();
            let _ = handle.await;
            Err("OAuth callback listener closed before receiving a callback".to_owned())
        }
        Err(_elapsed) => {
            // The timeout dropped the future and thus the receiver.
            // Dropping the receiver makes the task exit via
            // `Sender::closed()`; abort guarantees the port is freed
            // promptly even if the task is mid-request.
            handle.abort();
            let _ = handle.await;
            Err(format!("timed out waiting for OAuth callback after {timeout:?}"))
        }
    }
}

#[allow(dead_code)]
fn build_query_url(base: &str, params: &[(&str, &str)]) -> String {
    if params.is_empty() {
        return base.to_owned();
    }
    let separator = if base.ends_with('?') || base.ends_with('&') {
        ""
    } else if base.contains('?') {
        "&"
    } else {
        "?"
    };
    let query = params
        .iter()
        .map(|(key, value)| format!("{}={}", percent_encode(key), percent_encode(value)))
        .collect::<Vec<_>>()
        .join("&");
    format!("{base}{separator}{query}")
}

#[allow(dead_code)]
const HEX_DIGITS: &[u8; 16] = b"0123456789ABCDEF";

/// Percent-encode per RFC 3986: unreserved bytes
/// (`A-Z a-z 0-9 - _ . ~`) pass through; every other byte becomes
/// `%XX` (uppercase hex), so space is `%20`, never `+`.
#[allow(dead_code)]
fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for &byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(byte as char),
            _ => {
                out.push('%');
                out.push(HEX_DIGITS[(byte >> 4) as usize] as char);
                out.push(HEX_DIGITS[(byte & 0x0f) as usize] as char);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;
    use std::time::Duration;

    async fn exchange(addr: SocketAddr, request: &str) -> String {
        let mut client = TcpStream::connect(addr).await.expect("connect to callback listener");
        client.write_all(request.as_bytes()).await.expect("write request");
        let mut response = String::new();
        client.read_to_string(&mut response).await.expect("read response");
        response
    }

    async fn bound_ephemeral() -> (TcpListener, SocketAddr) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind ephemeral port");
        let addr = listener.local_addr().expect("ephemeral addr");
        (listener, addr)
    }

    #[test]
    fn callback_url_normalizes_path() {
        assert_eq!(callback_url(8080, "/callback"), "http://127.0.0.1:8080/callback");
        assert_eq!(callback_url(8080, "callback"), "http://127.0.0.1:8080/callback");
        assert_eq!(callback_url(8080, ""), "http://127.0.0.1:8080/");
        assert_eq!(callback_url(0, "/cb?code=x"), "http://127.0.0.1:0/cb?code=x");
    }

    #[test]
    fn parse_target_decoding_first_wins_and_malformed() {
        let query = parse_target("/cb?code=a+b%26c&code=second&error=&state=%zz%2");
        assert_eq!(query.path, "/cb");
        assert_eq!(query.code.as_deref(), Some("a b&c"));
        assert_eq!(query.error.as_deref(), Some(""));
        assert_eq!(query.state.as_deref(), Some("%zz%2"));

        let bare = parse_target("/only-path");
        assert_eq!(bare.path, "/only-path");
        assert_eq!(bare.code, None);
        assert_eq!(bare.state, None);
        assert_eq!(bare.error, None);

        let absolute = parse_target("http://127.0.0.1:9999/cb?code=x#frag");
        assert_eq!(absolute.path, "/cb");
        assert_eq!(absolute.code.as_deref(), Some("x"));
    }

    #[tokio::test]
    async fn serve_once_parses_code_state_path_and_responds_200() {
        let (listener, addr) = bound_ephemeral().await;
        let server = tokio::spawn(serve_once(listener));

        let response = exchange(
            addr,
            "GET /callback?code=abc%20def&state=xyz%2F123&ignored=1 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
        )
        .await;

        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "response: {response:?}");
        assert!(response.contains("Content-Type: text/html"), "response: {response:?}");
        assert!(response.contains("Authentication complete"), "response: {response:?}");

        let query = server.await.expect("serve_once task").expect("serve_once");
        assert_eq!(
            query,
            CallbackQuery {
                code: Some("abc def".to_owned()),
                state: Some("xyz/123".to_owned()),
                error: None,
                path: "/callback".to_owned(),
            }
        );
    }

    #[tokio::test]
    async fn serve_once_parses_error_and_still_responds_200() {
        let (listener, addr) = bound_ephemeral().await;
        let server = tokio::spawn(serve_once(listener));

        let response = exchange(addr, "GET /cb?error=access_denied&state=s+1 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").await;
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "response: {response:?}");

        let query = server.await.expect("serve_once task").expect("serve_once");
        assert_eq!(query.code, None);
        assert_eq!(query.error.as_deref(), Some("access_denied"));
        assert_eq!(query.state.as_deref(), Some("s 1"));
        assert_eq!(query.path, "/cb");
    }

    #[tokio::test]
    async fn start_callback_server_on_resolves_receiver_and_task_ends() {
        let (listener, addr) = bound_ephemeral().await;
        let (rx, handle) = start_callback_server_on(listener);

        let response = exchange(
            addr,
            "GET /oauth/callback?code=code123&state=st HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
        )
        .await;
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "response: {response:?}");

        let query = rx.await.expect("callback receiver");
        assert_eq!(query.code.as_deref(), Some("code123"));
        assert_eq!(query.state.as_deref(), Some("st"));
        assert_eq!(query.path, "/oauth/callback");

        handle.await.expect("listener task");
    }

    #[tokio::test]
    async fn dropping_receiver_ends_listener_task() {
        let (listener, _addr) = bound_ephemeral().await;
        let (rx, handle) = start_callback_server_on(listener);
        drop(rx);
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("listener task should end once the receiver is dropped")
            .expect("listener task");
    }

    #[tokio::test]
    async fn start_callback_server_binds_port_zero_and_aborts() {
        let (_rx, handle) = start_callback_server(0).await.expect("bind port 0");
        handle.abort();
    }

    fn callback_query(code: Option<&str>, state: Option<&str>, error: Option<&str>) -> CallbackQuery {
        CallbackQuery {
            code: code.map(str::to_owned),
            state: state.map(str::to_owned),
            error: error.map(str::to_owned),
            path: OPENAI_CALLBACK_PATH.to_owned(),
        }
    }

    #[test]
    fn oauth_redirect_uri_reuses_callback_url_and_openai_constants_match_upstream() {
        assert_eq!(oauth_redirect_uri(1455, "/auth/callback"), "http://127.0.0.1:1455/auth/callback");
        assert_eq!(oauth_redirect_uri(8080, "cb"), callback_url(8080, "cb"));
        assert_eq!(oauth_redirect_uri(8080, ""), callback_url(8080, ""));

        // Upstream openai.ts:22-23,75,107; fetch.test.ts:455,468.
        assert_eq!(OPENAI_CALLBACK_PORTS, [1455, 1457]);
        assert_eq!(OPENAI_CALLBACK_PATH, "/auth/callback");
        assert_eq!(openai_redirect_uri(1455), "http://localhost:1455/auth/callback");
        assert_eq!(openai_redirect_uri(1457), "http://localhost:1457/auth/callback");
    }

    #[test]
    fn parse_callback_query_returns_code_and_state() {
        let query = callback_query(Some("code123"), Some("state456"), None);
        assert_eq!(parse_callback_query(&query), Ok(("code123".to_owned(), "state456".to_owned())));

        // An empty error parameter is not an error.
        let query = callback_query(Some("code123"), Some("state456"), Some(""));
        assert_eq!(parse_callback_query(&query), Ok(("code123".to_owned(), "state456".to_owned())));
    }

    #[test]
    fn parse_callback_query_error_wins_and_missing_values_fail() {
        let query = callback_query(Some("code123"), Some("state456"), Some("access_denied"));
        assert_eq!(parse_callback_query(&query), Err("OAuth callback error: access_denied".to_owned()));

        for query in [
            callback_query(None, Some("state456"), None),
            callback_query(Some(""), Some("state456"), None),
        ] {
            assert_eq!(parse_callback_query(&query), Err("Missing authorization code".to_owned()));
        }

        for query in [
            callback_query(Some("code123"), None, None),
            callback_query(Some("code123"), Some(""), None),
        ] {
            assert_eq!(parse_callback_query(&query), Err("Missing OAuth state".to_owned()));
        }
    }

    #[test]
    fn authorize_url_percent_encodes_values() {
        let url = authorize_url(
            "https://auth.example.com/oauth/authorize",
            "client id&x",
            "http://127.0.0.1:1455/auth/callback?next=/a b",
            "state+/&=",
            "openid profile",
        );
        assert_eq!(
            url,
            "https://auth.example.com/oauth/authorize?response_type=code&client_id=client%20id%26x&redirect_uri=http%3A%2F%2F127.0.0.1%3A1455%2Fauth%2Fcallback%3Fnext%3D%2Fa%20b&scope=openid%20profile&state=state%2B%2F%26%3D"
        );

        // RFC 3986 unreserved bytes pass through untouched.
        let url = authorize_url("https://auth.example.com/oauth/authorize", "AZaz09-_.~", "r", "AZaz09-_.~", "s");
        assert!(url.contains("client_id=AZaz09-_.~"), "url: {url}");
        assert!(url.ends_with("state=AZaz09-_.~"), "url: {url}");

        // A base that already has a query is extended with `&`.
        let url = authorize_url("https://auth.example.com/oauth/authorize?existing=1", "c", "r", "s", "openid");
        assert!(
            url.starts_with("https://auth.example.com/oauth/authorize?existing=1&response_type=code&"),
            "url: {url}"
        );
    }

    #[test]
    fn openai_authorize_url_matches_upstream_params() {
        // Upstream openai.ts:413-426 insertion order and constants.
        let url = openai_authorize_url("http://localhost:1455/auth/callback", "challenge-_.~", "state123");
        assert_eq!(
            url,
            "https://auth.openai.com/oauth/authorize?response_type=code&client_id=app_EMoamEEZ73f0CkXaXp7hrann&redirect_uri=http%3A%2F%2Flocalhost%3A1455%2Fauth%2Fcallback&scope=openid%20profile%20email%20offline_access&code_challenge=challenge-_.~&code_challenge_method=S256&id_token_add_organizations=true&codex_cli_simplified_flow=true&state=state123&originator=opencode"
        );
    }

    #[tokio::test]
    async fn wait_for_callback_on_timeout_drops_receiver_and_frees_port() {
        let (listener, addr) = bound_ephemeral().await;
        let error = wait_for_callback_on(listener, Duration::from_millis(50))
            .await
            .expect_err("callback wait should time out");
        assert!(error.contains("timed out"), "error: {error}");

        // Dropping the receiver on timeout ends the listener task,
        // freeing the (ephemeral) port for a fresh bind. Poll briefly:
        // under load the listener task may not have dropped the socket yet.
        let mut rebound = None;
        for _ in 0..400 {
            if let Ok(listener) = TcpListener::bind(addr).await {
                rebound = Some(listener);
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let _rebound = rebound.expect("port freed after timeout drop");
    }

    #[tokio::test]
    async fn wait_for_callback_times_out_and_frees_port() {
        // The port-based wait rebinds by number, so a just-dropped
        // ephemeral port can be reassigned to another binder (the
        // parallel suites bind port 0 heavily) before the wait claims
        // it; retry with a fresh ephemeral port on that collision.
        // Any other error fails immediately below.
        for _attempt in 0..10 {
            let (listener, addr) = bound_ephemeral().await;
            drop(listener);

            let error = match wait_for_callback(addr.port(), Duration::from_millis(50)).await {
                Ok(_) => panic!("callback wait should time out"),
                Err(error) => error,
            };
            if error.contains("Address already in use") {
                continue;
            }
            assert!(error.contains("timed out"), "error: {error}");

            let mut rebound = None;
            for _ in 0..400 {
                if let Ok(listener) = TcpListener::bind(addr).await {
                    rebound = Some(listener);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            let _rebound = rebound.expect("port freed after timeout drop");
            return;
        }
        panic!("callback wait never bound a freed ephemeral port in 10 attempts");
    }

    #[tokio::test]
    async fn wait_for_callback_on_resolves_with_parsed_query() {
        let (listener, addr) = bound_ephemeral().await;
        let waiting = tokio::spawn(wait_for_callback_on(listener, Duration::from_secs(5)));

        let response = exchange(
            addr,
            "GET /auth/callback?code=code123&state=state456 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
        )
        .await;
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "response: {response:?}");

        let query = waiting.await.expect("wait task").expect("callback query");
        assert_eq!(query.path, "/auth/callback");
        assert_eq!(parse_callback_query(&query), Ok(("code123".to_owned(), "state456".to_owned())));
    }
}
