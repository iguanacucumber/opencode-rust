//! Std-only HTTP conformance tests for the `opencode-rust` binary.
//!
//! This crate has no library target, so these integration tests spawn the
//! compiled binary (`CARGO_BIN_EXE_opencode-rust`) and speak HTTP/1.1 over
//! raw `TcpStream`s. No external crates are used.

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PORT: u16 = 14199;
const HOST: &str = "127.0.0.1";

/// Serializes tests in this binary. Cargo runs integration tests on several
/// threads, but every test binds the same fixed `PORT`; holding this lock for
/// a server's whole lifetime keeps the servers strictly sequential.
static SERIAL: Mutex<()> = Mutex::new(());

/// A spawned server process. Killing it in `Drop` also runs on test panic.
struct Server {
    child: Child,
    port: u16,
    directory: PathBuf,
    db_path: PathBuf,
    // Released only after `child` has been killed and reaped by `Drop`.
    _serial: MutexGuard<'static, ()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        for suffix in ["", "-wal", "-shm"] {
            let path = PathBuf::from(format!("{}{}", self.db_path.display(), suffix));
            let _ = std::fs::remove_file(path);
        }
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

fn unique_suffix() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("{}-{nanos}-{counter}", std::process::id())
}

fn start_server() -> Server {
    let serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let suffix = unique_suffix();
    let directory = std::env::temp_dir().join(format!("opencode-rust-conformance-{suffix}"));
    std::fs::create_dir_all(&directory).expect("create temp directory for conformance server");
    let db_path = std::env::temp_dir().join(format!("opencode-rust-conformance-{suffix}.db"));

    let child = Command::new(env!("CARGO_BIN_EXE_opencode-rust"))
        .env("OPENCODE_RUST_PORT", PORT.to_string())
        .env("OPENCODE_RUST_HOST", HOST)
        .env("OPENCODE_RUST_DB", &db_path)
        .env("OPENCODE_RUST_DIRECTORY", &directory)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn opencode-rust binary");

    let mut server = Server {
        child,
        port: PORT,
        directory,
        db_path,
        _serial: serial,
    };
    server.wait_until_ready();
    server
}

impl Server {
    fn wait_until_ready(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    panic!("opencode-rust exited early with {status} before becoming ready")
                }
                Ok(None) => {}
                Err(err) => panic!("failed to poll opencode-rust child process: {err}"),
            }
            if let Ok((status, _)) = try_http_request("GET", self.port, "/api/info", None) {
                if status == 200 {
                    return;
                }
            }
            if Instant::now() >= deadline {
                panic!("opencode-rust did not answer GET /api/info within 5s");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Performs one HTTP request, returning `(status, body)`.
fn http_request(method: &str, port: u16, path: &str, body: Option<&str>) -> (u16, String) {
    try_http_request(method, port, path, body).unwrap_or_else(|err| panic!("{method} {path} failed: {err}"))
}

fn http_get(port: u16, path: &str) -> (u16, String) {
    http_request("GET", port, path, None)
}

fn http_post_status_body(port: u16, path: &str, body: &str) -> (u16, String) {
    http_request("POST", port, path, Some(body))
}

fn http_delete(port: u16, path: &str) -> (u16, String) {
    http_request("DELETE", port, path, None)
}

fn try_http_request(method: &str, port: u16, path: &str, body: Option<&str>) -> std::io::Result<(u16, String)> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;

    let payload = body.unwrap_or("");
    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: {HOST}:{port}\r\nAccept: application/json\r\nConnection: close\r\n");
    if body.is_some() {
        request.push_str("Content-Type: application/json\r\n");
        request.push_str(&format!("Content-Length: {}\r\n", payload.len()));
    }
    request.push_str("\r\n");
    request.push_str(payload);

    stream.write_all(request.as_bytes())?;
    let raw = read_response(&mut stream)?;
    parse_response(&raw)
}

/// Reads until the response is complete (by headers), EOF, or read timeout.
fn read_response(stream: &mut TcpStream) -> std::io::Result<Vec<u8>> {
    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        if response_complete(&raw) {
            break;
        }
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) && !raw.is_empty() => {
                break;
            }
            Err(err) => return Err(err),
        }
    }
    Ok(raw)
}

fn find_header_end(raw: &[u8]) -> Option<(usize, usize)> {
    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
        return Some((pos, 4));
    }
    raw.windows(2).position(|w| w == b"\n\n").map(|pos| (pos, 2))
}

fn header_value(headers: &str, name: &str) -> Option<String> {
    headers.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        if key.trim().eq_ignore_ascii_case(name) {
            Some(value.trim().to_string())
        } else {
            None
        }
    })
}

fn is_chunked(headers: &str) -> bool {
    header_value(headers, "transfer-encoding").is_some_and(|value| value.to_ascii_lowercase().contains("chunked"))
}

fn content_length(headers: &str) -> Option<usize> {
    header_value(headers, "content-length")?.parse().ok()
}

fn response_complete(raw: &[u8]) -> bool {
    let Some((header_end, sep_len)) = find_header_end(raw) else {
        return false;
    };
    let headers = String::from_utf8_lossy(&raw[..header_end]);
    let body = &raw[header_end + sep_len..];
    if is_chunked(&headers) {
        return decode_chunked(body).is_some();
    }
    match content_length(&headers) {
        Some(len) => body.len() >= len,
        None => false,
    }
}

fn parse_response(raw: &[u8]) -> std::io::Result<(u16, String)> {
    let invalid = || {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "malformed HTTP response (no header terminator or status)",
        )
    };
    let (header_end, sep_len) = find_header_end(raw).ok_or_else(invalid)?;
    let headers = String::from_utf8_lossy(&raw[..header_end]).into_owned();
    let status: u16 = headers
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|token| token.parse().ok())
        .ok_or_else(invalid)?;

    let body = &raw[header_end + sep_len..];
    let decoded: Vec<u8> = if is_chunked(&headers) {
        decode_chunked(body).unwrap_or_else(|| body.to_vec())
    } else if let Some(len) = content_length(&headers) {
        body[..body.len().min(len)].to_vec()
    } else {
        body.to_vec()
    };
    Ok((status, String::from_utf8_lossy(&decoded).into_owned()))
}

/// Decodes a chunked body; `None` while the terminating chunk is incomplete.
fn decode_chunked(body: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    loop {
        let line_end = body[pos..].iter().position(|&b| b == b'\n')? + pos;
        let line = String::from_utf8_lossy(&body[pos..line_end]);
        let size_str = line.trim().split(';').next()?.trim();
        let size = usize::from_str_radix(size_str, 16).ok()?;
        pos = line_end + 1;
        if size == 0 {
            return Some(out);
        }
        let end = pos.checked_add(size)?;
        if body.len() < end {
            return None;
        }
        out.extend_from_slice(&body[pos..end]);
        pos = end;
        if body[pos..].starts_with(b"\r\n") {
            pos += 2;
        } else if body[pos..].starts_with(b"\n") {
            pos += 1;
        } else {
            return None;
        }
    }
}

fn assert_contains(body: &str, needle: &str, context: &str) {
    assert!(body.contains(needle), "{context}: expected {needle:?} in body: {body}");
}

fn extract_id(body: &str) -> String {
    let marker = "\"id\":\"";
    let start = body
        .find(marker)
        .unwrap_or_else(|| panic!("expected an \"id\" field in body: {body}"))
        + marker.len();
    let rest = &body[start..];
    let end = rest
        .find('"')
        .unwrap_or_else(|| panic!("unterminated \"id\" field in body: {body}"));
    let id = &rest[..end];
    assert!(!id.is_empty(), "session id must not be empty: {body}");
    id.to_string()
}

#[test]
fn info_shape() {
    let server = start_server();
    let (status, body) = http_get(server.port, "/api/info");
    assert_eq!(status, 200, "GET /api/info body: {body}");
    assert_contains(&body, "\"version\"", "info_shape");
    assert_contains(&body, "\"pid\"", "info_shape");
    assert_contains(&body, "\"urls\"", "info_shape");
}

#[test]
fn location_shape() {
    let server = start_server();
    let (status, body) = http_get(server.port, "/api/location");
    assert_eq!(status, 200, "GET /api/location body: {body}");
    assert_contains(&body, "\"directory\"", "location_shape");
    assert_contains(&body, "\"project\"", "location_shape");
    assert_contains(&body, &server.directory.display().to_string(), "location_shape directory value");
}

#[test]
fn model_lists_go_and_openrouter() {
    let server = start_server();
    let (status, body) = http_get(server.port, "/api/model");
    assert_eq!(status, 200, "GET /api/model body: {body}");
    assert_contains(&body, "\"providerID\":\"opencode-go\"", "model list");
    assert_contains(&body, "\"providerID\":\"openrouter\"", "model list");
}

#[test]
fn provider_list() {
    let server = start_server();
    let (status, body) = http_get(server.port, "/api/provider");
    assert_eq!(status, 200, "GET /api/provider body: {body}");
    assert_contains(&body, "opencode-go", "provider_list");
    assert_contains(&body, "openrouter", "provider_list");
    assert_contains(&body, "OpenCode Go", "provider_list");
    assert_contains(&body, "OpenRouter", "provider_list");
}

#[test]
fn session_create_get_delete() {
    let server = start_server();
    let port = server.port;

    let (status, body) = http_post_status_body(port, "/api/session", "{}");
    assert_eq!(status, 200, "POST /api/session body: {body}");
    assert_contains(&body, "\"data\"", "session create wrapper");
    let id = extract_id(&body);
    let session_path = format!("/api/session/{id}");

    let (status, body) = http_get(port, &session_path);
    assert_eq!(status, 200, "GET {session_path} body: {body}");
    assert_contains(&body, "\"data\"", "session get wrapper");
    assert_contains(&body, &id, "session get");

    let (status, body) = http_delete(port, &session_path);
    assert_eq!(status, 204, "DELETE {session_path} body: {body}");

    let (status, _body) = http_get(port, &session_path);
    assert_eq!(status, 404, "GET {session_path} after delete must be 404");
}

#[test]
fn unknown_route_html() {
    let server = start_server();
    let (status, body) = http_get(server.port, "/nope");
    assert_eq!(status, 200, "GET /nope body: {body}");
    let snippet: String = body.chars().take(120).collect();
    assert!(
        body.starts_with("<!doctype"),
        "GET /nope body must start with <!doctype, got: {snippet}"
    );
}

#[test]
fn config_is_array() {
    let server = start_server();
    let (status, body) = http_get(server.port, "/api/config");
    assert_eq!(status, 200, "GET /api/config body: {body}");
    assert!(
        body.trim_start().starts_with('['),
        "GET /api/config body must be a JSON array, got: {body}"
    );
}
