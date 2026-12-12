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
pub const SUCCESS_HTML: &str = "<!doctype html>\n<html lang=\"en\"><head><meta charset=\"utf-8\"><title>Authentication complete</title></head><body><h1>Authentication complete</h1><p>You may close this window and return to the application.</p></body></html>\n";

/// Upper bound on the request head read from the browser before
/// parsing (request line plus headers; the body of a `GET` redirect
/// is empty).
const MAX_REQUEST_HEAD_BYTES: usize = 65_536;

/// Parsed OAuth callback: the redirect's query parameters and path.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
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

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|window| window == needle)
}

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
fn strip_absolute_form(target: &str) -> &str {
    let Some(rest) = target.strip_prefix("http://").or_else(|| target.strip_prefix("https://")) else {
        return target;
    };
    match rest.find('/') {
        Some(idx) => &rest[idx..],
        None => "/",
    }
}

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

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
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
}
