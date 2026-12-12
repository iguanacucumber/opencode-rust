//! Round-10 residual-fix pins (std-only, black-box HTTP): active ports of
//! upstream `packages/server/test/` cases against the `opencode-rust` binary.
//!
//! Sources (read in `/tmp/opencode/upstream`):
//! - `fs.test.ts` — "serves file reads as downloads with explicit content
//!   headers" (`:302-373`) + Range/conditional sections of
//!   "streams files with Range, conditional requests, ..." (`:81-300`).
//! - `session-diff.test.ts` — "serves turn diffs by user message with range
//!   validation" (`:19-100`), the `from=<assistant id>` case (`:90-93`).
//! - `request-site.test.ts` — "rejects API navigations and calls from other
//!   sites while other clients pass" (`:11-73`), the cross-site CORS case
//!   (`:44-50`).
//!
//! Harness copied from `tests/official_config.rs` (`spawn_server`,
//! `http_request_full`, chunked/content-length parsing), with the
//! terminating-chunk fix from `tests/official_session2.rs` and a unique
//! port (14220). The binary path is `CARGO_BIN_EXE_opencode-rust` when
//! built by Cargo, falling back to `$OPENCODE_RUST_BIN` /
//! `target/debug/opencode-rust` for a bare `rustc --test` compile-check.
//!
//! These tests are deliberately ACTIVE (not `#[ignore]`d): they pin the
//! round-10 B-residual fixes. Where the r10-1 targets have not landed in
//! the binary under test yet, a test is expected-red today — notably the
//! session-diff `field:"from"` key, which `types::invalid_request` does
//! not emit yet (see `session_diff_from_assistant_invalid_request_r10`).

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PORT: u16 = 14220;
const HOST: &str = "127.0.0.1";

static SERIAL: Mutex<()> = Mutex::new(());

struct Server {
    child: Child,
    port: u16,
    cleanup: PathBuf,
    db_path: PathBuf,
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
        let _ = std::fs::remove_dir_all(&self.cleanup);
    }
}

fn binary_path() -> PathBuf {
    if let Some(path) = option_env!("CARGO_BIN_EXE_opencode-rust") {
        return PathBuf::from(path);
    }
    std::env::var("OPENCODE_RUST_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("target/debug/opencode-rust"))
}

fn unique_suffix() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("{}-{nanos}-{counter}", std::process::id())
}

fn temp_root(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("opencode-rust-official-r10-{tag}-{}", unique_suffix()));
    std::fs::create_dir_all(&root).expect("create temp fixture root");
    root
}

fn write_file(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create fixture parent dir");
    }
    std::fs::write(path, text).expect("write fixture file");
}

fn spawn_server(serve: PathBuf, cleanup: PathBuf) -> Server {
    let serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let db_path = std::env::temp_dir().join(format!("opencode-rust-official-r10-{}.db", unique_suffix()));
    let child = Command::new(binary_path())
        .env("OPENCODE_RUST_PORT", PORT.to_string())
        .env("OPENCODE_RUST_HOST", HOST)
        .env("OPENCODE_RUST_DB", &db_path)
        .env("OPENCODE_RUST_DIRECTORY", &serve)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn opencode-rust binary");
    let mut server = Server {
        child,
        port: PORT,
        cleanup,
        db_path,
        _serial: serial,
    };
    server.wait_until_ready();
    server
}

impl Server {
    fn wait_until_ready(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => panic!("opencode-rust exited early with {status} before becoming ready"),
                Ok(None) => {}
                Err(err) => panic!("failed to poll opencode-rust child process: {err}"),
            }
            if let Ok((status, _, _)) = try_http_request("GET", self.port, "/api/info", None, &[]) {
                if status == 200 {
                    return;
                }
            }
            if Instant::now() >= deadline {
                panic!("opencode-rust did not answer GET /api/info within 10s");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Returns `(status, headers, body)`. `headers` are the raw header lines
/// (status line excluded from lookups by name matching on the first line
/// having no colon-split match for our names).
fn try_http_request(
    method: &str,
    port: u16,
    path: &str,
    body: Option<&str>,
    headers: &[(&str, &str)],
) -> std::io::Result<(u16, String, String)> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;

    let payload = body.unwrap_or("");
    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: {HOST}:{port}\r\nAccept: application/json\r\nConnection: close\r\n");
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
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

fn http_request_full(method: &str, port: u16, path: &str, headers: &[(&str, &str)], body: Option<&str>) -> (u16, String, String) {
    try_http_request(method, port, path, body, headers).unwrap_or_else(|err| panic!("{method} {path} failed: {err}"))
}

fn http_get(port: u16, path: &str) -> (u16, String, String) {
    http_request_full("GET", port, path, &[], None)
}

fn http_post(port: u16, path: &str, body: &str) -> (u16, String, String) {
    http_request_full("POST", port, path, &[], Some(body))
}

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
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) && !raw.is_empty() => break,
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
    // 204/304 carry no body even when no content-length is sent.
    let status = headers.lines().next().and_then(|line| line.split_whitespace().nth(1)).unwrap_or("");
    if matches!(status, "204" | "304") {
        return true;
    }
    let body = &raw[header_end + sep_len..];
    if is_chunked(&headers) {
        return decode_chunked(body).is_some();
    }
    match content_length(&headers) {
        Some(len) => body.len() >= len,
        None => false,
    }
}

fn parse_response(raw: &[u8]) -> std::io::Result<(u16, String, String)> {
    let invalid = || std::io::Error::new(ErrorKind::InvalidData, "malformed HTTP response");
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
    Ok((status, headers, String::from_utf8_lossy(&decoded).into_owned()))
}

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

/// The `data` object of a create-session response, as raw JSON text
/// (copied from `tests/official_session2.rs`).
fn data_object(body: &str) -> String {
    let start = body
        .find("\"data\":")
        .unwrap_or_else(|| panic!("expected \"data\" envelope in body: {body}"));
    let obj_start = body[start..]
        .find('{')
        .unwrap_or_else(|| panic!("expected data object in body: {body}"))
        + start;
    assert!(body.len() >= 2 && body.ends_with("}}"), "expected {{...}} envelope: {body}");
    body[obj_start..body.len() - 1].to_string()
}

fn with_new_id(info: &str, old_id: &str, new_id: &str) -> String {
    let from = format!("\"id\":\"{old_id}\"");
    let to = format!("\"id\":\"{new_id}\"");
    assert!(info.contains(&from), "info object lacks old id: {info}");
    info.replacen(&from, &to, 1)
}

fn fake_id(prefix: &str) -> String {
    format!("{prefix}_{}", unique_suffix().replace('-', "_"))
}

fn create_session(port: u16, body: &str) -> (String, String) {
    let (status, _, resp) = http_post(port, "/api/session", body);
    assert_eq!(status, 200, "POST /api/session body: {resp}");
    let id = extract_id(&resp);
    (id, resp)
}

/// Upstream `fs.test.ts` download headers (Test 3, `:321-329`) + the
/// full-GET validator set (`:118-131`): the read route is
/// `GET /api/fs/read/{*path}` (`src/routes_misc.rs`, `fs_read`/`serve_file`).
/// Range `bytes=0-4` -> 206 partial; `If-None-Match` with the captured
/// etag -> 304 (upstream also probes `*` at `:364`). Both are supported by
/// `serve_file` today, so this test is active with no `#[ignore]`.
#[test]
fn fs_read_download_headers_range_and_conditional_r10() {
    let root = temp_root("fsdl");
    write_file(&root.join("clip.mp4"), "0123456789");
    let server = spawn_server(root.clone(), root);

    // Full GET: download disposition + mapped content-type + weak etag.
    let (status, headers, body) = http_request_full("GET", server.port, "/api/fs/read/clip.mp4", &[], None);
    assert_eq!(status, 200, "full GET body: {body}");
    assert_eq!(
        header_value(&headers, "content-disposition").as_deref(),
        Some("attachment; filename=\"clip.mp4\"; filename*=UTF-8''clip.mp4"),
        "full GET headers: {headers}"
    );
    assert_eq!(
        header_value(&headers, "content-type").as_deref(),
        Some("video/mp4"),
        "full GET headers: {headers}"
    );
    assert_eq!(
        header_value(&headers, "content-security-policy").as_deref(),
        Some("default-src 'none'; img-src 'self'; media-src 'self'; sandbox"),
        "full GET headers: {headers}"
    );
    assert_eq!(
        header_value(&headers, "x-content-type-options").as_deref(),
        Some("nosniff"),
        "full GET headers: {headers}"
    );
    assert_eq!(
        header_value(&headers, "accept-ranges").as_deref(),
        Some("bytes"),
        "full GET headers: {headers}"
    );
    assert_eq!(
        header_value(&headers, "content-length").as_deref(),
        Some("10"),
        "full GET headers: {headers}"
    );
    let etag = header_value(&headers, "etag").expect("full GET must send etag");
    // Upstream regex: ^W/"[0-9a-f]+-[0-9a-f]+"$ (fs.test.ts:129).
    let inner = etag
        .strip_prefix("W/\"")
        .and_then(|v| v.strip_suffix('"'))
        .unwrap_or_else(|| panic!("etag must be weak-quoted W/\"<size>-<mtime>\": {etag}"));
    let (size_hex, mtime_hex) = inner.split_once('-').unwrap_or_else(|| panic!("etag must contain '-': {etag}"));
    assert_eq!(size_hex, "a", "etag size must be hex(10): {etag}");
    assert!(
        !mtime_hex.is_empty() && mtime_hex.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
        "etag mtime must be lowercase hex: {etag}"
    );
    assert_eq!(body, "0123456789");

    // Satisfiable range: 206 partial, same validators + download headers.
    let (status, headers, body) = http_request_full("GET", server.port, "/api/fs/read/clip.mp4", &[("Range", "bytes=0-4")], None);
    assert_eq!(status, 206, "Range bytes=0-4 body: {body}");
    assert_eq!(
        header_value(&headers, "content-range").as_deref(),
        Some("bytes 0-4/10"),
        "Range headers: {headers}"
    );
    assert_eq!(
        header_value(&headers, "content-length").as_deref(),
        Some("5"),
        "Range headers: {headers}"
    );
    assert_eq!(
        header_value(&headers, "content-type").as_deref(),
        Some("video/mp4"),
        "Range headers: {headers}"
    );
    assert_eq!(
        header_value(&headers, "content-disposition").as_deref(),
        Some("attachment; filename=\"clip.mp4\"; filename*=UTF-8''clip.mp4"),
        "Range headers: {headers}"
    );
    assert_eq!(header_value(&headers, "etag"), Some(etag.clone()), "Range headers: {headers}");
    assert_eq!(body, "01234", "Range bytes=0-4");

    // Conditional: captured etag (and upstream's `*`) -> 304, empty body,
    // etag + download headers still present (fs.test.ts:358-366).
    for inm in [etag.as_str(), "*"] {
        let (status, headers, body) = http_request_full("GET", server.port, "/api/fs/read/clip.mp4", &[("If-None-Match", inm)], None);
        assert_eq!(status, 304, "If-None-Match {inm} body: {body}");
        assert_eq!(
            header_value(&headers, "etag"),
            Some(etag.clone()),
            "If-None-Match {inm} headers: {headers}"
        );
        assert_eq!(
            header_value(&headers, "content-disposition").as_deref(),
            Some("attachment; filename=\"clip.mp4\"; filename*=UTF-8''clip.mp4"),
            "If-None-Match {inm} headers: {headers}"
        );
        assert_eq!(body, "", "If-None-Match {inm}");
    }
}

/// Upstream `session-diff.test.ts:90-93`: `?from=<assistant message id>`
/// -> `{status: 400, body: {_tag: "InvalidRequestError", field: "from"}}`.
/// Upstream seeds the assistant step via `SessionExecution`/`Bus`
/// internals; the black-box equivalent used here (proven in
/// `tests/official_session2.rs`) seeds user+assistant messages through
/// `POST /api/experimental/session/import`.
/// Expected-red until the r10 handler lands `field:"from"` on the 400:
/// `session_diff` (`src/main.rs`) currently replies via
/// `types::invalid_request`, which emits only `{_tag, message}`.
#[test]
fn session_diff_from_assistant_invalid_request_r10() {
    let root = temp_root("diff");
    let server = spawn_server(root.clone(), root);
    let port = server.port;

    let (_created_id, created) = create_session(port, "{\"title\":\"diff range validation\"}");
    let info = with_new_id(&data_object(&created), &extract_id(&created), &fake_id("ses"));
    let session_id = extract_id(&format!("\"id\":\"{}\"", extract_id(&info)));
    let messages = r#"[
      {"id":"msg_r10_user","type":"user","text":"prompt","time":{"created":300}},
      {"id":"msg_r10_assistant","type":"assistant","agent":"build","model":{"providerID":"test","id":"test"},"content":[{"type":"text","text":"First answer"}],"finish":"stop","time":{"created":400,"completed":500}}
    ]"#;
    let payload = format!("{{\"info\":{info},\"messages\":{messages}}}");
    let (status, _, body) = http_post(port, "/api/experimental/session/import", &payload);
    assert_eq!(status, 200, "POST import (seed assistant) body: {body}");

    let (status, _, body) = http_get(port, &format!("/api/session/{session_id}/diff?from=msg_r10_assistant"));
    assert_eq!(status, 400, "GET diff?from=<assistant> body: {body}");
    assert_contains(&body, "\"_tag\":\"InvalidRequestError\"", "diff from=assistant tag");
    assert_contains(&body, "\"field\":\"from\"", "diff from=assistant field");
}

/// Upstream `request-site.test.ts:44-50`: a cross-site CORS call
/// (`Sec-Fetch-Site: cross-site`, `Sec-Fetch-Mode: cors`) whose Origin is
/// not an allowed origin is rejected with 403 before the handler runs.
/// Here the target is the prompt route
/// (`POST /api/session/{sessionID}/prompt`); the rejection happens in the
/// CORS/request-site middleware (`src/main.rs`), so the body never runs.
#[test]
fn request_site_cross_site_prompt_post_403_r10() {
    let root = temp_root("reqsite");
    let server = spawn_server(root.clone(), root);
    let port = server.port;

    let (session_id, _) = create_session(port, "{}");
    let path = format!("/api/session/{session_id}/prompt");
    let (status, _, body) = http_request_full(
        "POST",
        port,
        &path,
        &[
            ("Sec-Fetch-Site", "cross-site"),
            ("Sec-Fetch-Mode", "cors"),
            ("Origin", "https://evil.example.com"),
        ],
        Some("{\"text\":\"hello\"}"),
    );
    assert_eq!(status, 403, "POST prompt cross-site body: {body}");
    assert_contains(&body, "\"_tag\":\"ForbiddenError\"", "request-site tag");
    assert_contains(&body, "Cross-site requests to the API are not allowed", "request-site message");
}
