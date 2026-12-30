//! Std-only parity tests for the PTY / shell / VCS / worktree HTTP surface.
//!
//! Upstream sources read for this port (packages/server/test/):
//! `pty-socket.test.ts`, `pty-socket.property.test.ts`, `pty-transport.test.ts`,
//! `persistent-pty.test.ts`, `persistent-pty-handoff.test.ts`,
//! `shell-machine-cwd.test.ts`, `worktree.test.ts`, `vcs.test.ts`,
//! `process.test.ts` (auth/CORS context only, no case ported here),
//! `fetch.test.ts` (PTY ticket checks only), `fetch-option.test.ts`
//! (embedder-fetch context only, no case ported here).
//!
//! Active tests assert the shapes actually synthesized by
//! `src/routes_misc.rs` (pty/shell/vcs/worktree stubs): the upstream cases
//! often expect a real git repo, a live websocket, or ticket lifecycle
//! enforcement that the stubs do not implement yet. Those divergences are
//! called out inline and the advanced cases that need a websocket /
//! handoff daemon are `#[ignore]`d below, citing the upstream file and
//! case; the basic connect + echo round-trip is active via the minimal
//! std-only WebSocket client in the round-9 section below. Round 11 flips
//! the externally observable cases (ordered input/client-close detach,
//! queued output through the close frame, ticket consume/replay/delete,
//! text+binary+resize transport with fresh-spawn reconnect, and the
//! persistent-pty read/rename/resize/cwd/two-terminal HTTP surface) to
//! real bodies asserting the verified local equivalents, with upstream
//! divergences (no replay/cursor frame, no 4404, record-only resize)
//! flagged inline. The remaining `#[ignore]`d cases are structural:
//! internal socket fault-injection/property harnesses, location-reload
//! 1012, restart persistence, and daemon/CodeMode handoff internals.
//!
//! Port 14218 is reserved for this binary (see conformance.rs: 14199).

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PORT: u16 = 14218;
const HOST: &str = "127.0.0.1";

/// Serializes tests in this binary: every test binds the same fixed `PORT`.
static SERIAL: Mutex<()> = Mutex::new(());

struct Server {
    child: Child,
    port: u16,
    directory: PathBuf,
    db_path: PathBuf,
    keep_db: bool,
    // Released only after `child` has been killed and reaped by `Drop`.
    _serial: MutexGuard<'static, ()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if self.keep_db {
            return;
        }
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
    let directory = std::env::temp_dir().join(format!("opencode-rust-official-pty-{suffix}"));
    std::fs::create_dir_all(&directory).expect("create temp directory for official-pty server");
    let db_path = std::env::temp_dir().join(format!("opencode-rust-official-pty-{suffix}.db"));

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
        keep_db: false,
        _serial: serial,
    };
    server.wait_until_ready();
    server
}

fn start_server_with_test_seams() -> Server {
    let serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let suffix = unique_suffix();
    let directory = std::env::temp_dir().join(format!("opencode-rust-official-pty-{suffix}"));
    std::fs::create_dir_all(&directory).expect("create temp directory for official-pty server");
    let db_path = std::env::temp_dir().join(format!("opencode-rust-official-pty-{suffix}.db"));

    let child = Command::new(env!("CARGO_BIN_EXE_opencode-rust"))
        .env("OPENCODE_RUST_PORT", PORT.to_string())
        .env("OPENCODE_RUST_HOST", HOST)
        .env("OPENCODE_RUST_DB", &db_path)
        .env("OPENCODE_RUST_DIRECTORY", &directory)
        .env("OPENCODE_RUST_TEST_SEAMS", "1")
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
        keep_db: false,
        _serial: serial,
    };
    server.wait_until_ready();
    server
}

fn start_server_with_db(directory: PathBuf, db_path: PathBuf) -> Server {
    let serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    std::fs::create_dir_all(&directory).expect("create temp directory for official-pty server");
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
        keep_db: true,
        _serial: serial,
    };
    server.wait_until_ready();
    server
}

/// Spawn variant setting both handoff-simulation envs on the child:
/// `OPENCODE_RUST_HANDOFF_PREPARE_DELAY_MS` = simulated prepare latency,
/// `OPENCODE_RUST_HANDOFF_TIMEOUT_MS` = cap (`None` removes it = uncapped,
/// the upstream `timeout: null` leg). Explicit remove guards against a
/// stray inherited value from the test-runner environment.
fn start_server_with_handoff_env(delay_ms: &str, timeout_ms: Option<&str>) -> Server {
    let serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let suffix = unique_suffix();
    let directory = std::env::temp_dir().join(format!("opencode-rust-official-pty-{suffix}"));
    std::fs::create_dir_all(&directory).expect("create temp directory for official-pty server");
    let db_path = std::env::temp_dir().join(format!("opencode-rust-official-pty-{suffix}.db"));

    let mut command = Command::new(env!("CARGO_BIN_EXE_opencode-rust"));
    command
        .env("OPENCODE_RUST_PORT", PORT.to_string())
        .env("OPENCODE_RUST_HOST", HOST)
        .env("OPENCODE_RUST_DB", &db_path)
        .env("OPENCODE_RUST_DIRECTORY", &directory)
        .env("OPENCODE_RUST_HANDOFF_PREPARE_DELAY_MS", delay_ms)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    match timeout_ms {
        Some(cap) => {
            command.env("OPENCODE_RUST_HANDOFF_TIMEOUT_MS", cap);
        }
        None => {
            command.env_remove("OPENCODE_RUST_HANDOFF_TIMEOUT_MS");
        }
    }
    let child = command.spawn().expect("spawn opencode-rust binary");

    let mut server = Server {
        child,
        port: PORT,
        directory,
        db_path,
        keep_db: false,
        _serial: serial,
    };
    server.wait_until_ready();
    server
}

fn extract_pty_id(body: &str) -> String {
    extract_field(body, "id")
}

impl Server {
    fn wait_until_ready(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => panic!("opencode-rust exited early with {status} before becoming ready"),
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

fn http_request(method: &str, port: u16, path: &str, body: Option<&str>) -> (u16, String) {
    try_http_request(method, port, path, body).unwrap_or_else(|err| panic!("{method} {path} failed: {err}"))
}

fn http_get(port: u16, path: &str) -> (u16, String) {
    http_request("GET", port, path, None)
}

fn http_post(port: u16, path: &str, body: &str) -> (u16, String) {
    http_request("POST", port, path, Some(body))
}

fn http_post_with_header(port: u16, path: &str, body: &str, header: &str) -> (u16, String) {
    try_http_request_with_header("POST", port, path, Some(body), Some(header)).unwrap_or_else(|err| panic!("POST {path} failed: {err}"))
}

fn http_get_with_header(port: u16, path: &str, header: &str) -> (u16, String) {
    try_http_request_with_header("GET", port, path, None, Some(header)).unwrap_or_else(|err| panic!("GET {path} failed: {err}"))
}

fn http_put(port: u16, path: &str, body: &str) -> (u16, String) {
    http_request("PUT", port, path, Some(body))
}

fn http_delete(port: u16, path: &str) -> (u16, String) {
    http_request("DELETE", port, path, None)
}

fn try_http_request(method: &str, port: u16, path: &str, body: Option<&str>) -> std::io::Result<(u16, String)> {
    try_http_request_with_headers(method, port, path, body, &[])
}

fn try_http_request_with_header(
    method: &str,
    port: u16,
    path: &str,
    body: Option<&str>,
    extra_header: Option<&str>,
) -> std::io::Result<(u16, String)> {
    let headers: Vec<&str> = extra_header.into_iter().collect();
    try_http_request_with_headers(method, port, path, body, &headers)
}

fn try_http_request_with_headers(
    method: &str,
    port: u16,
    path: &str,
    body: Option<&str>,
    extra_headers: &[&str],
) -> std::io::Result<(u16, String)> {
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
    for header in extra_headers {
        request.push_str(header);
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    request.push_str(payload);

    stream.write_all(request.as_bytes())?;
    let raw = read_response(&mut stream)?;
    parse_response(&raw)
}

fn http_request_with_headers(port: u16, method: &str, path: &str, body: Option<&str>, headers: &[&str]) -> (u16, String) {
    try_http_request_with_headers(method, port, path, body, headers).unwrap_or_else(|err| panic!("{method} {path} failed: {err}"))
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

fn extract_field(body: &str, field: &str) -> String {
    let marker = format!("\"{field}\":\"");
    let start = body
        .find(&marker)
        .unwrap_or_else(|| panic!("expected a {field:?} field in body: {body}"))
        + marker.len();
    let rest = &body[start..];
    let end = rest
        .find('"')
        .unwrap_or_else(|| panic!("unterminated {field:?} field in body: {body}"));
    let value = &rest[..end];
    assert!(!value.is_empty(), "{field} must not be empty: {body}");
    value.to_string()
}

// --- /api/vcs (vcs.test.ts) ---

/// Upstream `vcs.test.ts` serves `data.provider` / real branches once a repo
/// exists. On a plain non-git tempdir the local stub reports
/// `{"location": {...}, "data": {"branch": {}}}` (routes_misc `vcs_info`).
#[test]
fn vcs_shape_on_non_git_tempdir() {
    let server = start_server();
    assert!(
        !server.directory.join(".git").exists(),
        "fixture directory must be a non-git tempdir"
    );
    let dir = server.directory.display().to_string();

    let (status, body) = http_get(server.port, "/api/vcs");
    assert_eq!(status, 200, "GET /api/vcs body: {body}");
    assert_contains(&body, "\"branch\":{}", "vcs_info empty branch map on non-git");
    assert_contains(&body, "\"location\"", "vcs_info location wrapper");
    assert_contains(&body, &format!("\"directory\":\"{dir}\""), "vcs_info directory");

    let (status, body) = http_get(server.port, "/api/vcs/status");
    assert_eq!(status, 200, "GET /api/vcs/status body: {body}");
    assert_contains(&body, "\"data\":[]", "vcs_status empty array shape");

    let (status, body) = http_get(server.port, "/api/vcs/branch");
    assert_eq!(status, 200, "GET /api/vcs/branch body: {body}");
    assert_contains(&body, "\"data\":[]", "vcs_branches empty list shape");
}

/// Upstream `vcs.test.ts:13-63` POSTs `/api/vcs/init` expecting 204, a real
/// `.git`, and a refreshed location. The route now runs real `git init`:
/// 204 + `.git` created; status/branch still answer stub shapes.
#[test]
fn vcs_init_then_status_and_branch_shapes() {
    let server = start_server();

    let (status, body) = http_post(server.port, "/api/vcs/init", "{}");
    assert_eq!(status, 204, "POST /api/vcs/init body: {body}");
    assert!(server.directory.join(".git").exists(), "git init created .git");
    let (status, body) = http_get(server.port, "/api/vcs");
    assert_eq!(status, 200, "GET /api/vcs after init body: {body}");
    assert_contains(&body, "\"provider\":\"git\"", "vcs_info provider git after init");

    let (status, body) = http_get(server.port, "/api/vcs/status");
    assert_eq!(status, 200, "GET /api/vcs/status after init body: {body}");
    assert_contains(&body, "\"data\":[]", "vcs_status after init");

    let (status, body) = http_get(server.port, "/api/vcs/branch");
    assert_eq!(status, 200, "GET /api/vcs/branch after init body: {body}");
    assert_contains(&body, "\"data\":[]", "vcs_branches after init");
}

/// Round 52: Rust-owned per-instance handoff decisions through the
/// env-gated `pty_handoff` seam (`persistent-pty-handoff.test.ts`):
/// leader/follower/cached roles, cap matrix (explicit/null/default by
/// prepare result), failure reset, shutdown reset.
#[test]
fn pty_handoff_seam_decisions() {
    let server = start_server_with_test_seams();
    let call = |body: &str| http_post(server.port, "/__rust_shim/pty_handoff", body);

    let (status, _) = call(r#"{"id":"ho_1","op":"make","timeoutKind":"default"}"#);
    assert_eq!(status, 200, "make default status");
    let (status, _body) = call(r#"{"id":"ho_1","op":"begin"}"#);
    assert_eq!(status, 200, "begin status");
    assert_contains(&_body, "\"role\":\"leader\"", "first begin is leader");
    let (_, body) = call(r#"{"id":"ho_1","op":"begin"}"#);
    assert_contains(&body, "\"role\":\"follower\"", "second begin joins flight");
    let (_, body) = call(r#"{"id":"ho_1","op":"prepared","prepareResult":true}"#);
    assert_contains(&body, "\"capMs\":1000", "default cap when scripts prepared");
    assert_contains(&body, "process daemon handoff preparation timed out", "timeout message");
    let (_, body) = call(r#"{"id":"ho_1","op":"prepared","prepareResult":false}"#);
    assert_contains(&body, "\"capMs\":null", "uncapped when no scripts prepared");
    let (_, body) = call(r#"{"id":"ho_1","op":"prepared","prepareResult":null}"#);
    assert_contains(&body, "\"capMs\":null", "uncapped when prepare void");
    let (_, body) = call(r#"{"id":"ho_1","op":"complete","outcome":"failure"}"#);
    assert_contains(&body, "\"inFlight\":false", "failure clears flight");
    let (_, body) = call(r#"{"id":"ho_1","op":"begin"}"#);
    assert_contains(&body, "\"role\":\"leader\"", "retry after failure leads again");
    let (_, body) = call(r#"{"id":"ho_1","op":"complete","outcome":"success"}"#);
    assert_contains(&body, "\"cached\":true", "success caches");
    let (_, body) = call(r#"{"id":"ho_1","op":"begin"}"#);
    assert_contains(&body, "\"role\":\"cached\"", "begin after success is cached");
    let (_, body) = call(r#"{"id":"ho_1","op":"shutdown"}"#);
    assert_contains(&body, "\"cached\":false", "shutdown resets cache");
    let (_, body) = call(r#"{"id":"ho_1","op":"begin"}"#);
    assert_contains(&body, "\"role\":\"leader\"", "begin after shutdown leads again");

    let (status, _) = call(r#"{"id":"ho_2","op":"make","timeoutKind":"explicit","timeoutMs":10}"#);
    assert_eq!(status, 200, "make explicit status");
    let (_, body) = call(r#"{"id":"ho_2","op":"prepared","prepareResult":false}"#);
    assert_contains(&body, "\"capMs\":10", "explicit cap wins over prepare result");

    let (status, _) = call(r#"{"id":"ho_3","op":"make","timeoutKind":"null"}"#);
    assert_eq!(status, 200, "make null status");
    let (_, body) = call(r#"{"id":"ho_3","op":"prepared","prepareResult":true}"#);
    assert_contains(&body, "\"capMs\":null", "null kind uncapped even with scripts");

    let (status, _) = call(r#"{"id":"ho_missing","op":"begin"}"#);
    assert_eq!(status, 404, "unknown instance 404");
    let (status, _) = call(r#"{"op":"begin"}"#);
    assert_eq!(status, 400, "missing id 400");
}

/// Round 48: Rust-owned SdkPlugins VCS provider outcomes through the
/// env-gated `vcs_override` seam (`vcs.test.ts` fake legs): registered
/// provider without init -> Rust 501 (consume-once, then native 400),
/// base() success -> bare `{data}`, base() failure -> 503, malformed
/// seam -> 400.
#[test]
fn vcs_override_seam_init_501_and_base_shapes() {
    let server = start_server_with_test_seams();

    let (status, body) = http_post(
        server.port,
        "/__rust_shim/vcs_override",
        r#"{"mode":"init","providerID":"hg","registered":true,"hasInit":false}"#,
    );
    assert_eq!(status, 204, "vcs init seam body: {body}");
    let (status, body) = http_post(server.port, "/api/vcs/init?provider=hg", "{}");
    assert_eq!(status, 501, "vcs init unsupported body: {body}");
    assert_contains(&body, "\"VcsInitNotSupportedError\"", "init 501 tag");
    assert_contains(&body, "\"providerID\":\"hg\"", "init 501 providerID");

    // Consumed once: native validation answers now.
    let (status, body) = http_post(server.port, "/api/vcs/init?provider=hg", "{}");
    assert_eq!(status, 400, "vcs init native body: {body}");
    assert_contains(&body, "InvalidRequestError", "init native tag");

    let (status, body) = http_post(
        server.port,
        "/__rust_shim/vcs_override",
        r#"{"mode":"base","ok":true,"data":{"commit":"deadbeef"}}"#,
    );
    assert_eq!(status, 204, "vcs base seam body: {body}");
    let (status, body) = http_get(server.port, "/api/vcs/base");
    assert_eq!(status, 200, "vcs base body: {body}");
    assert_contains(&body, "\"data\":{\"commit\":\"deadbeef\"}", "base bare data");
    assert!(!body.contains("\"location\""), "base bare (no location): {body}");

    let (status, body) = http_post(server.port, "/__rust_shim/vcs_override", r#"{"mode":"base","ok":false}"#);
    assert_eq!(status, 204, "vcs base failure seam body: {body}");
    let (status, body) = http_get(server.port, "/api/vcs/base");
    assert_eq!(status, 503, "vcs base failure body: {body}");
    assert_contains(&body, "ServiceUnavailableError", "base failure tag");
    assert_contains(&body, "\"service\":\"vcs\"", "base failure service");

    let (status, body) = http_post(server.port, "/__rust_shim/vcs_override", r#"{"mode":"base"}"#);
    assert_eq!(status, 400, "vcs malformed seam body: {body}");
}

// --- /api/worktree (worktree.test.ts) ---

/// Upstream `worktree.test.ts` lists saved inventory keyed by `projectID`
/// as a bare array (unknown project -> 404, legacy location param -> 400).
/// No-param list answers bare `[]`; refresh without projectID is a 204.
#[test]
fn worktree_list_shape() {
    let server = start_server();

    let (status, body) = http_get(server.port, "/api/worktree");
    assert_eq!(status, 400, "GET /api/worktree missing projectID body: {body}");
    assert_contains(&body, "\"kind\":\"Query\"", "worktree list missing projectID kind");

    let (status, body) = http_post(server.port, "/api/worktree/refresh", "{}");
    assert_eq!(status, 400, "POST /api/worktree/refresh missing projectID body: {body}");
    assert_contains(&body, "\"kind\":\"Payload\"", "worktree refresh missing projectID kind");

    let (status, created) = http_post(server.port, "/api/session", "{}");
    assert_eq!(status, 200, "session create body: {created}");
    let project_id = extract_field(&created, "projectID");

    let (status, body) = http_get(server.port, &format!("/api/worktree?projectID={project_id}"));
    assert_eq!(status, 200, "GET /api/worktree body: {body}");
    assert_eq!(body.trim(), "[]", "worktree list bare array shape");

    let refresh_body = format!("{{\"projectID\":\"{project_id}\"}}");
    let (status, body) = http_post(server.port, "/api/worktree/refresh", &refresh_body);
    assert_eq!(status, 204, "POST /api/worktree/refresh body: {body}");
}

// --- /api/pty CRUD (pty-transport.test.ts, fetch.test.ts) ---

/// Real hub-backed ordinary CRUD: create spawns `/bin/sh` with a real
/// pid, get/update report the live running Info, connect-token mints a
/// scoped ticket behind the `x-opencode-ticket: 1` guard, delete kills
/// and removes the session.
#[test]
fn pty_crud_shape_stubs() {
    let server = start_server();
    let dir = server.directory.display().to_string();

    let (status, body) = http_get(server.port, "/api/pty");
    assert_eq!(status, 200, "GET /api/pty body: {body}");
    assert_contains(&body, "\"data\":[]", "pty list shape");

    let create = format!("{{\"command\":\"/bin/sh\",\"args\":[\"-c\",\"sleep 30\"],\"cwd\":\"{dir}\",\"title\":\"term\"}}");
    let (status, body) = http_post(server.port, "/api/pty", &create);
    assert_eq!(status, 200, "POST /api/pty body: {body}");
    let id = extract_field(&body, "id");
    assert!(id.starts_with("pty_"), "pty id prefix: {id}");
    assert_contains(&body, "\"command\":\"/bin/sh\"", "pty create command");
    assert_contains(&body, "\"args\":[\"-c\",\"sleep 30\"]", "pty create args");
    assert_contains(&body, &format!("\"cwd\":\"{dir}\""), "pty create cwd");
    assert_contains(&body, "\"title\":\"term\"", "pty create title");
    assert_contains(&body, "\"status\":\"running\"", "pty create status");
    let pid = extract_u64_field(&body, "pid");
    assert!(pid > 0, "pty create real pid: {body}");

    let path = format!("/api/pty/{id}");
    let (status, body) = http_get(server.port, &path);
    assert_eq!(status, 200, "GET {path} body: {body}");
    assert_contains(&body, &format!("\"id\":\"{id}\""), "pty get id");
    assert_contains(&body, "\"status\":\"running\"", "pty get live status");
    assert_contains(&body, &format!("\"pid\":{pid}"), "pty get real pid");

    let (status, body) = http_put(server.port, &path, "{\"title\":\"renamed\"}");
    assert_eq!(status, 200, "PUT {path} body: {body}");
    assert_contains(&body, "\"title\":\"renamed\"", "pty update title");
    assert_contains(&body, "\"status\":\"running\"", "pty update live status");

    let token_path = format!("/api/pty/{id}/connect-token");
    let (status, body) = http_post_with_header(server.port, &token_path, "{}", "x-opencode-ticket: 1");
    assert_eq!(status, 200, "POST {token_path} body: {body}");
    let ticket = extract_field(&body, "ticket");
    assert!(ticket.starts_with("ticket_"), "ticket prefix: {ticket}");
    assert_contains(&body, "\"expires_in\":300", "pty connect-token expiry");

    let (status, body) = http_delete(server.port, &path);
    assert_eq!(status, 204, "DELETE {path} body: {body}");
    let (status, _body) = http_get(server.port, &path);
    assert_eq!(status, 404, "GET {path} after delete");
}

// --- /api/pty HTTP surface, granular (round 4, hub-backed) ---

/// Create echoes command/args/cwd/title under a located `data` wrapper,
/// with a fresh `pty_...` id, a real child pid, and `status: "running"`
/// (pty-transport.test.ts:36 create; fetch.test.ts POST /api/pty ->
/// `{data: {id}}`).
#[test]
fn pty_create_shape_fields_echo_command_cwd_args_title() {
    let server = start_server();
    let dir = server.directory.display().to_string();

    let create = format!("{{\"command\":\"/bin/sh\",\"args\":[\"-c\",\"sleep 30\"],\"cwd\":\"{dir}\",\"title\":\"term\"}}");
    let (status, body) = http_post(server.port, "/api/pty", &create);
    assert_eq!(status, 200, "POST /api/pty body: {body}");
    let id = extract_field(&body, "id");
    assert!(id.starts_with("pty_"), "pty id prefix: {id}");
    assert_contains(&body, "\"data\":{", "pty create located data wrapper");
    assert_contains(
        &body,
        &format!("\"location\":{{\"directory\":\"{dir}\"}}"),
        "pty create location wrapper",
    );
    assert_contains(&body, "\"command\":\"/bin/sh\"", "pty create command echo");
    assert_contains(&body, "\"args\":[\"-c\",\"sleep 30\"]", "pty create args echo");
    assert_contains(&body, &format!("\"cwd\":\"{dir}\""), "pty create cwd echo");
    assert_contains(&body, "\"title\":\"term\"", "pty create title echo");
    assert_contains(&body, "\"status\":\"running\"", "pty create status");
    let pid = extract_u64_field(&body, "pid");
    assert!(pid > 0, "pty create pid is the real child pid: {body}");

    let (status, _body) = http_delete(server.port, &format!("/api/pty/{id}"));
    assert_eq!(status, 204, "cleanup DELETE /api/pty/{id}");
}

/// Defaults: an empty create body resolves the default shell, title
/// `Terminal <last4>`, `args: []`, and the server directory as cwd
/// (upstream core `Pty.create`), and successive creates mint distinct
/// ids.
#[test]
fn pty_create_defaults_and_distinct_ids() {
    let server = start_server();
    let dir = server.directory.display().to_string();

    let (status, body) = http_post(server.port, "/api/pty", "{}");
    assert_eq!(status, 200, "POST /api/pty defaults body: {body}");
    let first = extract_field(&body, "id");
    assert!(first.starts_with("pty_"), "pty default id prefix: {first}");
    assert_contains(&body, "\"title\":\"Terminal ", "pty create default title");
    assert_contains(&body, "\"args\":[]", "pty create default args");
    assert_contains(&body, &format!("\"cwd\":\"{dir}\""), "pty create default cwd is server directory");
    assert_contains(&body, "\"status\":\"running\"", "pty create default status");
    assert!(extract_u64_field(&body, "pid") > 0, "pty create default real pid: {body}");
    let command = extract_field(&body, "command");
    assert!(!command.is_empty(), "pty create default command resolved: {body}");

    let (status, body) = http_post(server.port, "/api/pty", "{}");
    assert_eq!(status, 200, "POST /api/pty second body: {body}");
    let second = extract_field(&body, "id");
    assert_ne!(first, second, "successive pty creates must mint distinct ids");
    let _ = http_delete(server.port, &format!("/api/pty/{first}"));
    let _ = http_delete(server.port, &format!("/api/pty/{second}"));
}

/// List returns live hub entries (not a constant `[]`), including exited
/// sessions retained until removal.
#[test]
fn pty_list_contains_created_hub_entry() {
    let server = start_server();
    let dir = server.directory.display().to_string();

    let (status, body) = http_get(server.port, "/api/pty");
    assert_eq!(status, 200, "GET /api/pty before create body: {body}");
    assert_contains(&body, "\"data\":[]", "pty list before create");

    let create = format!("{{\"command\":\"/bin/sh\",\"args\":[\"-c\",\"sleep 30\"],\"cwd\":\"{dir}\",\"title\":\"listed\"}}");
    let (status, body) = http_post(server.port, "/api/pty", &create);
    assert_eq!(status, 200, "POST /api/pty body: {body}");
    let id = extract_field(&body, "id");
    assert!(id.starts_with("pty_"), "pty id prefix: {id}");

    let (status, body) = http_get(server.port, "/api/pty");
    assert_eq!(status, 200, "GET /api/pty after create body: {body}");
    assert_contains(&body, "\"location\"", "pty list location wrapper");
    assert_contains(&body, &format!("\"id\":\"{id}\""), "pty list contains created id");
    assert_contains(&body, "\"title\":\"listed\"", "pty list carries created title");
    assert_contains(&body, "\"status\":\"running\"", "pty list carries live status");

    let (status, _body) = http_delete(server.port, &format!("/api/pty/{id}"));
    assert_eq!(status, 204, "cleanup DELETE /api/pty/{id}");
    let (status, body) = http_get(server.port, "/api/pty");
    assert_eq!(status, 200, "GET /api/pty after delete body: {body}");
    assert!(!body.contains(&id), "deleted pty leaves the list: {body}");
}

/// Connect-token shape: located `{ticket: "ticket_...", expires_in: 300}`
/// behind the `x-opencode-ticket: 1` mint guard (fetch.test.ts POST
/// /api/pty/{id}/connect-token -> `{data: {ticket}}`;
/// pty-transport.test.ts:50 consumes `token.data.ticket`).
#[test]
fn pty_connect_token_shape() {
    let server = start_server();
    let dir = server.directory.display().to_string();

    let create = format!("{{\"command\":\"/bin/sh\",\"cwd\":\"{dir}\"}}");
    let (status, body) = http_post(server.port, "/api/pty", &create);
    assert_eq!(status, 200, "POST /api/pty body: {body}");
    let id = extract_field(&body, "id");

    let token_path = format!("/api/pty/{id}/connect-token");
    let (status, body) = http_post_with_header(server.port, &token_path, "{}", "x-opencode-ticket: 1");
    assert_eq!(status, 200, "POST {token_path} body: {body}");
    let ticket = extract_field(&body, "ticket");
    assert!(ticket.starts_with("ticket_"), "ticket prefix: {ticket}");
    assert_contains(&body, "\"expires_in\":300", "pty connect-token expires_in");
    assert_contains(&body, "\"location\"", "pty connect-token location wrapper");

    let (status, body) = http_post_with_header(server.port, &token_path, "{}", "x-opencode-ticket: 1");
    assert_eq!(status, 200, "POST {token_path} again body: {body}");
    let second = extract_field(&body, "ticket");
    assert_ne!(ticket, second, "successive connect-tokens must differ");
    let _ = http_delete(server.port, &format!("/api/pty/{id}"));
}

/// Connect-token guards (`handlers/pty.ts`): missing/wrong
/// `x-opencode-ticket` header or disallowed Origin -> 403 `ForbiddenError`
/// `"Invalid PTY connect token request"`; valid header with missing id ->
/// 404 `PtyNotFoundError`; same-host Origin passes.
#[test]
fn pty_connect_token_guards_header_origin_and_missing_id() {
    let server = start_server();
    let dir = server.directory.display().to_string();
    let id = create_ordinary_pty(server.port, &dir);
    let token_path = format!("/api/pty/{id}/connect-token");

    for headers in [
        vec![],
        vec!["x-opencode-ticket: 0"],
        vec!["x-opencode-ticket: 1", "Origin: https://evil.example"],
        vec!["x-opencode-ticket: 1", "Origin: https://untrusted.invalid"],
    ] {
        let (status, body) = http_request_with_headers(server.port, "POST", &token_path, Some("{}"), &headers);
        assert_eq!(status, 403, "POST {token_path} headers {headers:?} body: {body}");
        assert_contains(&body, "\"_tag\":\"ForbiddenError\"", "connect-token guard _tag");
        assert_contains(
            &body,
            "\"message\":\"Invalid PTY connect token request\"",
            "connect-token guard upstream message",
        );
        assert!(!body.contains("\"ticket\""), "guard must not mint a ticket: {body}");
    }

    let same_host = format!("Origin: http://{HOST}:{}", server.port);
    let headers = ["x-opencode-ticket: 1", same_host.as_str()];
    let (status, body) = http_request_with_headers(server.port, "POST", &token_path, Some("{}"), &headers);
    assert_eq!(status, 200, "same-host origin passes guard body: {body}");
    assert!(extract_field(&body, "ticket").starts_with("ticket_"));

    let missing = "/api/pty/pty_missing/connect-token";
    let (status, body) = http_post_with_header(server.port, missing, "{}", "x-opencode-ticket: 1");
    assert_eq!(status, 404, "POST {missing} with guard header body: {body}");
    assert_contains(&body, "\"_tag\":\"PtyNotFoundError\"", "missing id token _tag");
    assert_contains(&body, "\"ptyID\":\"pty_missing\"", "missing id token ptyID");
    assert_contains(
        &body,
        "\"message\":\"PTY session not found: pty_missing\"",
        "missing id token message",
    );

    let (status, body) = http_post(server.port, missing, "{}");
    assert_eq!(status, 403, "POST {missing} without guard header body: {body}");
    assert_contains(&body, "\"_tag\":\"ForbiddenError\"", "missing id without header _tag");

    let _ = http_delete(server.port, &format!("/api/pty/{id}"));
}

/// Create threads env/cwd/title to the real child; an exited session
/// stays observable with its exit code until removed; unknown ids 404.
#[test]
fn pty_create_env_cwd_and_exit_status_lifecycle() {
    let server = start_server();
    let dir = server.directory.display().to_string();
    let marker = server.directory.join("env-marker.txt");
    let script = format!("printf '%s' \"$PTY_ENV_MARKER\" > {}; exec sleep 30", marker.display());
    let create = serde_json::json!({
        "command": "/bin/sh",
        "args": ["-c", script],
        "cwd": dir,
        "env": {"PTY_ENV_MARKER": "env-ok"},
        "title": "env-term"
    })
    .to_string();
    let (status, body) = http_post(server.port, "/api/pty", &create);
    assert_eq!(status, 200, "POST /api/pty env body: {body}");
    let id = extract_field(&body, "id");
    assert_contains(&body, "\"title\":\"env-term\"", "env create title");
    assert_contains(&body, "\"command\":\"/bin/sh\"", "env create command");
    assert_contains(&body, &format!("\"cwd\":\"{dir}\""), "env create cwd");

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if std::fs::read_to_string(&marker).ok().as_deref() == Some("env-ok") {
            break;
        }
        assert!(Instant::now() < deadline, "child never observed env PTY_ENV_MARKER=env-ok");
        std::thread::sleep(Duration::from_millis(25));
    }
    let path = format!("/api/pty/{id}");
    let (status, _body) = http_delete(server.port, &path);
    assert_eq!(status, 204, "DELETE {path} env session");

    let create = format!("{{\"command\":\"/bin/sh\",\"args\":[\"-c\",\"exit 7\"],\"cwd\":\"{dir}\",\"title\":\"exit-term\"}}");
    let (status, body) = http_post(server.port, "/api/pty", &create);
    assert_eq!(status, 200, "POST /api/pty exit body: {body}");
    let exited_id = extract_field(&body, "id");
    let path = format!("/api/pty/{exited_id}");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (status, body) = http_get(server.port, &path);
        assert_eq!(status, 200, "GET {path} polling exit body: {body}");
        if body.contains("\"status\":\"exited\"") {
            assert_contains(&body, "\"exitCode\":7", "exited session carries exitCode");
            break;
        }
        assert!(Instant::now() < deadline, "session never exited: {body}");
        std::thread::sleep(Duration::from_millis(25));
    }
    let (status, body) = http_get(server.port, "/api/pty");
    assert_eq!(status, 200, "GET /api/pty with exited session body: {body}");
    assert_contains(&body, &format!("\"id\":\"{exited_id}\""), "exited session retained in list");
    assert_contains(&body, "\"exitCode\":7", "exited session list carries exitCode");
    let (status, _body) = http_delete(server.port, &path);
    assert_eq!(status, 204, "DELETE {path} exited session");
    let (status, body) = http_get(server.port, &path);
    assert_eq!(status, 404, "GET {path} after deleting exited session body: {body}");
}

/// Tickets are single-use and bound to ptyID+directory: a wrong directory
/// or wrong PTY is 403 without burning the ticket; replay is 403; a
/// valid-bound ticket for a deleted session reaches the 404 pre-upgrade.
#[test]
fn pty_connect_ticket_is_bound_to_pty_and_directory() {
    let server = start_server();
    let dir = server.directory.display().to_string();
    let id = create_ordinary_pty(server.port, &dir);
    let other = create_ordinary_pty(server.port, &dir);
    let dir_q = format!("location%5Bdirectory%5D={dir}");
    let token_path = format!("/api/pty/{id}/connect-token?{dir_q}");

    let (status, body) = http_post_with_header(server.port, &token_path, "{}", "x-opencode-ticket: 1");
    assert_eq!(status, 200, "mint scoped ticket body: {body}");
    let ticket = extract_field(&body, "ticket");

    // Wrong location directory -> 403, ticket not consumed.
    let wrong_dir = format!("/api/pty/{id}/connect?ticket={ticket}&location%5Bdirectory%5D=/tmp");
    let (status, body) = http_get(server.port, &wrong_dir);
    assert_eq!(status, 403, "wrong-directory ticket body: {body}");

    // Wrong PTY id -> 403, ticket not consumed.
    let wrong_pty = format!("/api/pty/{other}/connect?ticket={ticket}&{dir_q}");
    let (status, body) = http_get(server.port, &wrong_pty);
    assert_eq!(status, 403, "wrong-pty ticket body: {body}");

    // Disallowed Origin with a valid ticket -> 403 before consuming.
    let path = format!("/api/pty/{id}/connect?ticket={ticket}&{dir_q}");
    let (status, body) = http_request_with_headers(server.port, "GET", &path, None, &["Origin: https://evil.example"]);
    assert_eq!(status, 403, "wrong-origin connect body: {body}");

    // Correct binding still upgrades 101.
    let (stream, status_line) = ws_connect(server.port, &path, &[]);
    assert!(status_line.contains("101"), "scoped ticket connects: {status_line}");
    drop(stream);

    // Replay of the consumed ticket -> 403.
    let (status, body) = http_get(server.port, &path);
    assert_eq!(status, 403, "replayed scoped ticket body: {body}");

    // Valid-bound ticket after delete -> 404 PtyNotFoundError.
    let deleted_ticket = mint_ordinary_connect_ticket(server.port, &other);
    let delete_path = format!("/api/pty/{other}");
    let (status, _body) = http_delete(server.port, &delete_path);
    assert_eq!(status, 204, "DELETE {delete_path}");
    let path = format!("/api/pty/{other}/connect?ticket={deleted_ticket}");
    let (status, body) = http_get(server.port, &path);
    assert_eq!(status, 404, "valid ticket after delete body: {body}");
    assert_contains(&body, "\"_tag\":\"PtyNotFoundError\"", "connect-after-delete _tag");
    assert_contains(&body, &format!("\"ptyID\":\"{other}\""), "connect-after-delete ptyID");

    let _ = http_delete(server.port, &format!("/api/pty/{id}"));
}

// --- Ordinary PTY connect ticket gate (round 8, active) ---
//
// Expected-red until `pty_connect` lands in `src/routes_misc.rs`
// (subagent1, mirroring `persistent_connect`): today there is no
// `/api/pty/{ptyID}/connect` route, so the 403 pins below fail with 404
// from the router, while the {403,404} and !=403 pins pass vacuously.
//
// Spec (`docs/spec/openapi.json` `pty.connect`): GET `.../connect` is a
// WebSocket (`x-websocket: true`) with query `ticket` (single-use, from
// `pty.connect.token`) and `cursor`; responses 400/401/403/404. Ordering
// per docs/r7-remaining-routes.md §3.7 + fetch.test.ts:275: the ticket is
// consumed atomically *before* existence/upgrade — invalid/absent/replay
// -> 403, a ticket validly bound to the id but since deleted -> 404
// pre-upgrade. Round-8 pin: an absent ticket is 403 (not the 401
// credential fallback the spec also lists); flip deliberately if the
// implementation chooses the fallback instead.
//
// Helper capabilities: `try_http_request_with_header` already sends one
// extra header line, so headers were always possible; the named
// `http_get_with_header` wrapper above mirrors `http_post_with_header`.
// The connect ticket itself is presented as the `?ticket=` query param
// (the spec transport, and what `persistent_connect` reads) — the
// `x-opencode-ticket` header carries the mint guard value `1`, not the
// ticket, so no header-as-ticket acceptance is asserted. The plain HTTP
// helper sends no `Sec-WebSocket-*` upgrade headers and
// `parse_response` expects a framed HTTP reply, so a real 101 upgrade
// cannot be asserted with it: a ticket that passes the gate must
// surface as != 403 (likely a 400 or 426 upgrade rejection, or 404
// when existence is checked pre-upgrade against an id the hub does not
// hold). The real 101 upgrade is asserted by the round-9
// `ws_connect` tests below.

fn create_ordinary_pty(port: u16, dir: &str) -> String {
    let create = format!("{{\"command\":\"/bin/sh\",\"args\":[\"-c\",\"sleep 30\"],\"cwd\":\"{dir}\",\"title\":\"term\"}}");
    let (status, body) = http_post(port, "/api/pty", &create);
    assert_eq!(status, 200, "POST /api/pty body: {body}");
    let id = extract_field(&body, "id");
    assert!(id.starts_with("pty_"), "pty id prefix: {id}");
    id
}

/// Mints via `POST /api/pty/{id}/connect-token`, sending the spec's
/// `x-opencode-ticket: 1` mint-guard header (required by a faithful
/// guard, ignored by the current stub) so the mint passes either way.
fn mint_ordinary_connect_ticket(port: u16, id: &str) -> String {
    let token_path = format!("/api/pty/{id}/connect-token");
    let (status, body) = http_post_with_header(port, &token_path, "{}", "x-opencode-ticket: 1");
    assert_eq!(status, 200, "POST {token_path} body: {body}");
    let ticket = extract_field(&body, "ticket");
    assert!(ticket.starts_with("ticket_"), "connect ticket prefix: {ticket}");
    assert_contains(&body, "\"expires_in\":", "connect-token expires_in");
    ticket
}

/// GET connect with no ticket anywhere -> 403, before any upgrade.
#[test]
fn pty_connect_without_ticket_is_403() {
    let server = start_server();
    let dir = server.directory.display().to_string();
    let id = create_ordinary_pty(server.port, &dir);

    let path = format!("/api/pty/{id}/connect");
    let (status, body) = http_get(server.port, &path);
    assert_eq!(status, 403, "GET {path} without ticket body: {body}");
}

/// GET connect with a bogus ticket -> 403. The header-form variant is
/// also bogus under every reading (query-only impls see no ticket;
/// header-ticket impls see an invalid ticket), so it pins 403 too.
#[test]
fn pty_connect_with_bogus_ticket_is_403() {
    let server = start_server();
    let dir = server.directory.display().to_string();
    let id = create_ordinary_pty(server.port, &dir);

    let path = format!("/api/pty/{id}/connect?ticket=bogus");
    let (status, body) = http_get(server.port, &path);
    assert_eq!(status, 403, "GET {path} body: {body}");

    let path = format!("/api/pty/{id}/connect");
    let (status, body) = http_get_with_header(server.port, &path, "x-opencode-ticket: ticket_bogus");
    assert_eq!(status, 403, "GET {path} with bogus ticket header body: {body}");
}

/// Unknown PTY + valid-shaped (`ticket_...`) ticket -> 403 or 404.
/// Documented choice: ticket-first ordering (r7 §3.7) gives 403 here —
/// the fabricated ticket was never minted, and a ticket minted for a
/// different PTY is rejected on binding mismatch — while an
/// existence-first implementation gives 404. Both are pinned as the
/// accepted set; 404 is the expected answer only for a ticket validly
/// bound to that same (since-deleted) id, which neither fixture is.
#[test]
fn pty_connect_unknown_pty_with_valid_shaped_ticket_is_403_or_404() {
    let server = start_server();
    let dir = server.directory.display().to_string();

    let path = "/api/pty/pty_doesnotexist/connect?ticket=ticket_bogusshape";
    let (status, body) = http_get(server.port, path);
    assert!(
        status == 403 || status == 404,
        "GET {path}: expected 403 (ticket-first) or 404 (existence-first), got {status}, body: {body}"
    );

    let id = create_ordinary_pty(server.port, &dir);
    let ticket = mint_ordinary_connect_ticket(server.port, &id);
    let path = format!("/api/pty/pty_doesnotexist/connect?ticket={ticket}");
    let (status, body) = http_get(server.port, &path);
    assert!(
        status == 403 || status == 404,
        "GET {path} (ticket bound to {id}): expected 403 (ticket-first) or 404 (existence-first), got {status}, body: {body}"
    );
}

/// Minted ticket -> the ticket gate passes: status is NOT 403. A 101
/// upgrade cannot be asserted with this std helper (no WS handshake
/// headers; see section note), so the post-gate outcome is the
/// upgrade/existence rejection documentation allows: 400/426 from the
/// `WebSocketUpgrade` extractor, or 404 if existence is checked
/// pre-upgrade against a hub that does not hold the stub-created id.
#[test]
fn pty_connect_with_minted_ticket_passes_ticket_gate() {
    let server = start_server();
    let dir = server.directory.display().to_string();
    let id = create_ordinary_pty(server.port, &dir);
    let ticket = mint_ordinary_connect_ticket(server.port, &id);

    let path = format!("/api/pty/{id}/connect?ticket={ticket}");
    let (status, body) = http_get(server.port, &path);
    assert_ne!(
        status, 403,
        "GET {path} with minted ticket must pass the ticket gate (expected != 403; likely 400/404/426 from the non-upgrade helper), got {status}, body: {body}"
    );
}

/// Delete-then-get. DELETE is a bare 204. Upstream, a gone terminal's
/// get errors: pty-transport.test.ts:176 expects the client get to
/// reject once the terminal is killed, and workerd.test.ts:340 pins
/// `Pty.NotFoundError` for an unknown id (a still-registered exited
/// terminal GETs 200 "exited"; a deleted or never-created id 404s with
/// the bare upstream `PtyNotFoundErrorEncoded` body).
#[test]
fn pty_delete_then_get_404_and_unknown_404() {
    let server = start_server();
    let dir = server.directory.display().to_string();

    let create = format!("{{\"command\":\"/bin/sh\",\"args\":[\"-c\",\"sleep 30\"],\"cwd\":\"{dir}\"}}");
    let (status, body) = http_post(server.port, "/api/pty", &create);
    assert_eq!(status, 200, "POST /api/pty body: {body}");
    let id = extract_field(&body, "id");

    let path = format!("/api/pty/{id}");
    let (status, body) = http_delete(server.port, &path);
    assert_eq!(status, 204, "DELETE {path} body: {body}");

    let (status, body) = http_get(server.port, &path);
    assert_eq!(status, 404, "GET {path} after delete body: {body}");
    assert_contains(&body, "\"_tag\":\"PtyNotFoundError\"", "pty get after delete _tag");
    assert_contains(&body, &format!("\"ptyID\":\"{id}\""), "pty get after delete ptyID");
    assert_contains(
        &body,
        &format!("\"message\":\"PTY session not found: {id}\""),
        "pty get after delete message",
    );

    let missing = "/api/pty/pty_doesnotexist";
    let (status, body) = http_get(server.port, missing);
    assert_eq!(status, 404, "GET {missing} body: {body}");
    assert_contains(&body, "\"_tag\":\"PtyNotFoundError\"", "pty get unknown _tag");
    assert_contains(&body, "\"ptyID\":\"pty_doesnotexist\"", "pty get unknown ptyID");

    let (status, body) = http_delete(server.port, missing);
    assert_eq!(status, 404, "DELETE {missing} body: {body}");
    assert_contains(&body, "\"_tag\":\"PtyNotFoundError\"", "pty delete unknown _tag");

    let (status, body) = http_put(server.port, missing, "{\"title\":\"x\"}");
    assert_eq!(status, 404, "PUT {missing} body: {body}");
    assert_contains(&body, "\"_tag\":\"PtyNotFoundError\"", "pty update unknown _tag");
}

// --- /api/experimental/persistent-pty control plane (round 6, active) ---
//
// Expected-red until the routes_misc implementation lands. Spec shapes
// verified via python against docs/spec/openapi.json:
//
// * `PersistentPty.Info` required: id, title, command, args, cwd, status,
//   pid, sessionID, userTitle, foregroundProcess, size, output
//   (`size.{cols,rows}` and `output.{head,tail}` themselves required;
//   `exitCode` optional). `id` is `Pty.ID` (`^pty`), `sessionID` is
//   `Session.ID` (`^ses`), `status` is `running|exited`.
// * `PersistentPty.CreateInput` required: args, title, env; optional
//   command, cwd, size.{cols,rows} (`additionalProperties: false`).
// * `PersistentPty.UpdateInput`: all optional — attachmentID, size,
//   `title: string | null` (null clears the user title).
// * `PersistentPty.Snapshot` required: info (Info), text, checkpoint
//   (base64 string), cursor.{x,y}.
// * `PtyTicket.ConnectToken` required: ticket, expires_in (> 0).
// * `PtyNotFoundErrorEncoded` required: _tag (`PtyNotFoundError`),
//   ptyID, message — the 404 body for get/update/remove/snapshot/
//   connect-token on an unknown (or deleted) id.
//
// Path note: the round-6 brief puts create/list on the collection
// `POST|GET /api/experimental/persistent-pty`, while openapi.json defines
// `experimental.persistentPty.{create,list}` under
// `/api/experimental/session/{sessionID}/terminal`. The create helper
// below tries the brief path first and falls back to the spec path, so
// the lifecycle assertions (identical `/{ptyID}` routes in both) track
// whichever route subagent1 lands; the list assertion uses the matching
// collection path.

const PERSISTENT_PTY_COLLECTION: &str = "/api/experimental/persistent-pty";
const PERSISTENT_PTY_SESSION_ID: &str = "ses_round6ptytest";

fn persistent_pty_spec_collection() -> String {
    format!("/api/experimental/session/{PERSISTENT_PTY_SESSION_ID}/terminal")
}

fn assert_persistent_pty_info_required_fields(body: &str, context: &str) {
    for field in [
        "\"id\":",
        "\"title\":",
        "\"command\":",
        "\"args\":",
        "\"cwd\":",
        "\"status\":",
        "\"pid\":",
        "\"sessionID\":",
        "\"userTitle\":",
        "\"foregroundProcess\":",
        "\"size\":",
        "\"output\":",
        "\"cols\":",
        "\"rows\":",
        "\"head\":",
        "\"tail\":",
    ] {
        assert_contains(body, field, &format!("{context}: PersistentPty.Info required field {field}"));
    }
}

/// `PersistentPty.CreateInput`: required args/title/env plus
/// command/cwd/size. Also carries `sessionID` for the no-session
/// collection route (the spec session route takes it from the path
/// instead and ignores the body field); without it that route would
/// report an empty `sessionID`, which `Session.ID` (`^ses`) forbids.
fn persistent_pty_create_body(dir: &str) -> String {
    format!(
        "{{\"command\":\"/bin/sh\",\"args\":[\"-c\",\"sleep 30\"],\"cwd\":\"{dir}\",\"sessionID\":\"{PERSISTENT_PTY_SESSION_ID}\",\"title\":\"term\",\"env\":{{}},\"size\":{{\"cols\":80,\"rows\":24}}}}"
    )
}

/// Creates one persistent PTY; returns (id, create body, list path).
/// Tries the brief collection path first, then the openapi.json session
/// terminal path (see section note above).
fn create_persistent_pty(port: u16, dir: &str) -> (String, String, String) {
    let payload = persistent_pty_create_body(dir);
    let (status, body) = http_post(port, PERSISTENT_PTY_COLLECTION, &payload);
    if status == 200 {
        let id = extract_field(&body, "id");
        assert!(id.starts_with("pty_"), "persistent pty id prefix: {id}");
        return (id, body, PERSISTENT_PTY_COLLECTION.to_string());
    }

    let spec_path = persistent_pty_spec_collection();
    let (spec_status, spec_body) = http_post(port, &spec_path, &payload);
    assert_eq!(
        spec_status, 200,
        "POST {PERSISTENT_PTY_COLLECTION} (status {status}, body: {body}); \
         fallback POST {spec_path} (status {spec_status}, body: {spec_body})"
    );
    let id = extract_field(&spec_body, "id");
    assert!(id.starts_with("pty_"), "persistent pty id prefix: {id}");
    (id, spec_body, spec_path)
}

/// POST create -> 200 `{data: Info}` with a `pty_...` id, the full
/// `PersistentPty.Info` required-field set, and command/args/cwd/title
/// echoed from the `CreateInput` body.
#[test]
fn persistent_pty_create_returns_info_required_fields() {
    let server = start_server();
    let dir = server.directory.display().to_string();

    let (id, body, _list_path) = create_persistent_pty(server.port, &dir);
    assert_contains(&body, "\"data\":{", "persistent pty create data wrapper");
    assert_contains(&body, &format!("\"id\":\"{id}\""), "persistent pty create id");
    assert_persistent_pty_info_required_fields(&body, "persistent pty create");
    assert_contains(&body, "\"command\":\"/bin/sh\"", "persistent pty create command echo");
    assert_contains(&body, "\"args\":[\"-c\",\"sleep 30\"]", "persistent pty create args echo");
    assert_contains(&body, &format!("\"cwd\":\"{dir}\""), "persistent pty create cwd echo");
    assert_contains(&body, "\"title\":\"term\"", "persistent pty create title echo");
    assert!(
        body.contains("\"status\":\"running\"") || body.contains("\"status\":\"exited\""),
        "persistent pty create status enum (running|exited): {body}"
    );
    let session_id = extract_field(&body, "sessionID");
    assert!(
        session_id.starts_with("ses"),
        "persistent pty sessionID prefix (^ses): {session_id}"
    );
}

/// GET list contains the created terminal, and GET /{id} returns the
/// same `PersistentPty.Info` by id.
#[test]
fn persistent_pty_list_contains_created_and_get_by_id() {
    let server = start_server();
    let dir = server.directory.display().to_string();
    let (id, _body, list_path) = create_persistent_pty(server.port, &dir);

    let (status, body) = http_get(server.port, &list_path);
    assert_eq!(status, 200, "GET {list_path} body: {body}");
    assert_contains(&body, &format!("\"id\":\"{id}\""), "persistent pty list contains created id");
    assert_contains(&body, "\"sessionID\":", "persistent pty list entry sessionID (Info)");

    let path = format!("{PERSISTENT_PTY_COLLECTION}/{id}");
    let (status, body) = http_get(server.port, &path);
    assert_eq!(status, 200, "GET {path} body: {body}");
    assert_contains(&body, "\"data\":{", "persistent pty get data wrapper");
    assert_contains(&body, &format!("\"id\":\"{id}\""), "persistent pty get id");
    assert_persistent_pty_info_required_fields(&body, "persistent pty get");
    assert_contains(&body, &format!("\"cwd\":\"{dir}\""), "persistent pty get cwd");
}

/// GET /{id}/snapshot -> 200 `{data: Snapshot}`: `PersistentPty.Snapshot`
/// required keys info/text/checkpoint/cursor, cursor.{x,y}, and
/// `info` is the created terminal's Info. Text/checkpoint values are
/// not pinned (a stub may snapshot an empty screen), only the keys.
#[test]
fn persistent_pty_snapshot_has_info_text_checkpoint_cursor() {
    let server = start_server();
    let dir = server.directory.display().to_string();
    let (id, _body, _list_path) = create_persistent_pty(server.port, &dir);

    let path = format!("{PERSISTENT_PTY_COLLECTION}/{id}/snapshot");
    let (status, body) = http_get(server.port, &path);
    assert_eq!(status, 200, "GET {path} body: {body}");
    assert_contains(&body, "\"data\":{", "persistent pty snapshot data wrapper");
    assert_contains(&body, "\"info\":{", "persistent pty snapshot info key");
    assert_contains(&body, &format!("\"id\":\"{id}\""), "persistent pty snapshot info id");
    assert_contains(&body, "\"text\":", "persistent pty snapshot text key");
    assert_contains(&body, "\"checkpoint\":", "persistent pty snapshot checkpoint key");
    assert_contains(&body, "\"cursor\":{", "persistent pty snapshot cursor key");
    assert_contains(&body, "\"x\":", "persistent pty snapshot cursor.x");
    assert_contains(&body, "\"y\":", "persistent pty snapshot cursor.y");
}

/// PUT /{id} with `PersistentPty.UpdateInput{title}` renames: the
/// response is the updated Info, and a subsequent GET shows the rename.
/// Accept the new value under either `title` (effective title) or
/// `userTitle` (the user-set title a rename writes upstream).
#[test]
fn persistent_pty_update_title_renames() {
    let server = start_server();
    let dir = server.directory.display().to_string();
    let (id, _body, _list_path) = create_persistent_pty(server.port, &dir);

    let path = format!("{PERSISTENT_PTY_COLLECTION}/{id}");
    let (status, body) = http_put(server.port, &path, "{\"title\":\"renamed\"}");
    assert_eq!(status, 200, "PUT {path} body: {body}");
    assert_contains(&body, "\"data\":{", "persistent pty update data wrapper");
    assert_contains(&body, &format!("\"id\":\"{id}\""), "persistent pty update id");
    assert!(
        body.contains("\"title\":\"renamed\"") || body.contains("\"userTitle\":\"renamed\""),
        "persistent pty update title/userTitle renamed: {body}"
    );

    let (status, body) = http_get(server.port, &path);
    assert_eq!(status, 200, "GET {path} after rename body: {body}");
    assert!(
        body.contains("\"title\":\"renamed\"") || body.contains("\"userTitle\":\"renamed\""),
        "persistent pty get after rename shows renamed title: {body}"
    );
}

/// POST /{id}/connect-token -> 200 `{data: PtyTicket.ConnectToken}`
/// ({ticket, expires_in}). Sends the spec's `x-opencode-ticket: 1`
/// header (required upstream; ignored by a plain stub, enforced by a
/// faithful guard). Expiry value is not pinned by the spec, only > 0
/// presence of the key plus a `ticket_...` ticket.
#[test]
fn persistent_pty_connect_token_mints_ticket() {
    let server = start_server();
    let dir = server.directory.display().to_string();
    let (id, _body, _list_path) = create_persistent_pty(server.port, &dir);

    let path = format!("{PERSISTENT_PTY_COLLECTION}/{id}/connect-token");
    let (status, body) = http_post_with_header(server.port, &path, "{}", "x-opencode-ticket: 1");
    assert_eq!(status, 200, "POST {path} body: {body}");
    assert_contains(&body, "\"data\":{", "persistent pty connect-token data wrapper");
    let ticket = extract_field(&body, "ticket");
    assert!(ticket.starts_with("ticket_"), "persistent pty ticket prefix: {ticket}");
    assert_contains(&body, "\"expires_in\":", "persistent pty connect-token expires_in");
}

/// DELETE /{id} -> 204, then GET /{id} -> 404 with the bare
/// `PtyNotFoundErrorEncoded` body ({_tag, ptyID, message}). An
/// unknown, never-created id answers the same 404 shape.
#[test]
fn persistent_pty_delete_then_get_404() {
    let server = start_server();
    let dir = server.directory.display().to_string();
    let (id, _body, _list_path) = create_persistent_pty(server.port, &dir);

    let path = format!("{PERSISTENT_PTY_COLLECTION}/{id}");
    let (status, body) = http_delete(server.port, &path);
    assert_eq!(status, 204, "DELETE {path} body: {body}");

    let (status, body) = http_get(server.port, &path);
    assert_eq!(status, 404, "GET {path} after delete body: {body}");
    assert_contains(&body, "\"_tag\":\"PtyNotFoundError\"", "persistent pty get-deleted _tag");
    assert_contains(&body, &format!("\"ptyID\":\"{id}\""), "persistent pty get-deleted ptyID");
    assert_contains(&body, "\"message\":", "persistent pty get-deleted message");

    let missing = format!("{PERSISTENT_PTY_COLLECTION}/pty_doesnotexist");
    let (status, body) = http_get(server.port, &missing);
    assert_eq!(status, 404, "GET {missing} body: {body}");
    assert_contains(&body, "\"_tag\":\"PtyNotFoundError\"", "persistent pty get-unknown _tag");
    assert_contains(&body, "\"ptyID\":\"pty_doesnotexist\"", "persistent pty get-unknown ptyID");
}

// --- persistent-pty shutdown / handoff / terminal.read / snapshot-title (round 7, active) ---
//
// Verified impl in `src/routes_misc.rs`:
// * `persistent_shutdown` -> 204, drains `PERSISTENT_PTYS` + clears
//   current map; spec-matrix also records 204. 200 tolerated as stub
//   variant per brief, other statuses rejected strictly.
// * `persistent_handoff` -> 200 `{"handoff":null,"data":{"handoff":null},
//   ...signal-state fields}` (both bare and data-wrapped spellings
//   carried, plus additive `handoffInFlight`/`savedScripts`/`handoffRuns`/
//   `handoffDiscards` also present in Info); asserting the
//   `"handoff":null` needle accepts either wrapper but not a non-null
//   handoff object.
// * `persistent_read` -> 200 `{"data": <ReadResult|null>}`; null when
//   the session has no current (connected) terminal. A fresh session id
//   never created/connected here therefore reads `data: null`; a
//   `data: {...}` object is tolerated in case a variant synthesizes one.
// * `persistent_info` sets `title` to `userTitle` when set, and
//   `persistent_snapshot` embeds that Info under `data.info`, so a PUT
//   rename must surface as `snapshot.info.title`.

/// POST /api/experimental/persistent-pty/shutdown -> 204 (spec/impl)
/// or 200 (tolerated), then the list that contained the created
/// terminal is empty.
#[test]
fn persistent_pty_shutdown_then_list_empty() {
    let server = start_server();
    let dir = server.directory.display().to_string();
    let (id, _body, list_path) = create_persistent_pty(server.port, &dir);

    let (status, body) = http_get(server.port, &list_path);
    assert_eq!(status, 200, "GET {list_path} before shutdown body: {body}");
    assert_contains(
        &body,
        &format!("\"id\":\"{id}\""),
        "persistent pty list before shutdown contains created id",
    );

    let shutdown_path = format!("{PERSISTENT_PTY_COLLECTION}/shutdown");
    let (status, body) = http_post(server.port, &shutdown_path, "{}");
    assert!(
        status == 204 || status == 200,
        "POST {shutdown_path} status: expected 204 or 200, got {status}, body: {body}"
    );

    let (status, body) = http_get(server.port, &list_path);
    assert_eq!(status, 200, "GET {list_path} after shutdown body: {body}");
    assert!(
        !body.contains(&id),
        "persistent pty list after shutdown must not contain shut-down id {id}: {body}"
    );
    assert!(
        body.contains("\"data\":[]") || body.trim() == "[]",
        "persistent pty list after shutdown is empty (data:[] or bare []): {body}"
    );
}

/// POST /api/experimental/persistent-pty/handoff -> 200 with
/// `"handoff":null`. Tolerant on wrapper: bare `{handoff:null}`,
/// `{data:{handoff:null}}`, or both carried all pass; status strict.
#[test]
fn persistent_pty_handoff_returns_null_handoff() {
    let server = start_server();

    let handoff_path = format!("{PERSISTENT_PTY_COLLECTION}/handoff");
    let (status, body) = http_post(server.port, &handoff_path, "{}");
    assert_eq!(status, 200, "POST {handoff_path} body: {body}");
    assert_contains(&body, "\"handoff\":null", "persistent pty handoff null (bare or data-wrapped)");
}

/// GET /api/experimental/session/{sessionID}/terminal/read for a fresh
/// session (never created or connected, so no current terminal) ->
/// 200 `{data:null}`; `{data:{...}}` (or bare `null`) also tolerated.
/// Status is strict.
#[test]
fn persistent_terminal_read_fresh_session_returns_null_or_object() {
    let server = start_server();

    let path = "/api/experimental/session/ses_round7freshread/terminal/read";
    let (status, body) = http_get(server.port, path);
    assert_eq!(status, 200, "GET {path} body: {body}");
    assert!(
        body.contains("\"data\":null") || body.contains("\"data\":{") || body.trim() == "null",
        "persistent terminal read for fresh session is data:null or data object: {body}"
    );
}

/// Snapshot after create+update: PUT `title` rename is reflected at
/// `info.title` in GET /{id}/snapshot. The title needle is asserted in
/// the substring starting at `"info":{`, so it is `info.title` (the
/// snapshot `data` object has no sibling `title`).
#[test]
fn persistent_pty_snapshot_after_update_reflects_title_in_info_title() {
    let server = start_server();
    let dir = server.directory.display().to_string();
    let (id, _body, _list_path) = create_persistent_pty(server.port, &dir);

    let path = format!("{PERSISTENT_PTY_COLLECTION}/{id}");
    let (status, body) = http_put(server.port, &path, "{\"title\":\"snapshot-renamed\"}");
    assert_eq!(status, 200, "PUT {path} body: {body}");

    let snapshot_path = format!("{path}/snapshot");
    let (status, body) = http_get(server.port, &snapshot_path);
    assert_eq!(status, 200, "GET {snapshot_path} body: {body}");
    assert_contains(&body, &format!("\"id\":\"{id}\""), "persistent pty snapshot-after-update info id");
    let info_pos = body
        .find("\"info\":{")
        .unwrap_or_else(|| panic!("persistent pty snapshot info object: {body}"));
    assert_contains(
        &body[info_pos..],
        "\"title\":\"snapshot-renamed\"",
        "persistent pty snapshot info.title after update",
    );
}

// --- /api/shell routes (shell-machine-cwd.test.ts) ---

/// Upstream `shell-machine-cwd.test.ts:40-54` creates a shell in a plain
/// local cwd, polls `/api/shell/{id}` until it leaves "running", then reads
/// output containing "hi"; an unknown-machine cwd (`nope:/tmp`) gets a 503
/// `ServiceUnavailableError` (line 56-63). The local stub never spawns:
/// create echoes command/cwd with `status: "running"`, get reports
/// "exited" with the server directory, output is always empty. Only the
/// route shapes are asserted here.
#[test]
fn shell_routes_shapes() {
    let server = start_server();
    let dir = server.directory.display().to_string();

    let (status, body) = http_get(server.port, "/api/config/shell");
    assert_eq!(status, 200, "GET /api/config/shell body: {body}");
    assert_contains(&body, "\"name\":\"bash\"", "config shell bash entry");
    assert_contains(&body, "\"path\":\"/bin/bash\"", "config shell bash path");

    let (status, body) = http_get(server.port, "/api/shell");
    assert_eq!(status, 200, "GET /api/shell body: {body}");
    assert_contains(&body, "\"data\":[]", "shell list shape");

    let create = format!("{{\"command\":\"echo hi\",\"cwd\":\"{dir}\"}}");
    let (status, body) = http_post(server.port, "/api/shell", &create);
    assert_eq!(status, 200, "POST /api/shell body: {body}");
    let id = extract_field(&body, "id");
    assert!(id.starts_with("sh_"), "shell id prefix: {id}");
    assert_contains(&body, "\"status\":\"running\"", "shell create status");
    assert_contains(&body, "\"command\":\"echo hi\"", "shell create command");
    assert_contains(&body, &format!("\"cwd\":\"{dir}\""), "shell create cwd");
    assert_contains(&body, "\"shell\":\"/bin/bash\"", "shell create shell field");

    let path = format!("/api/shell/{id}");
    let (status, body) = http_get(server.port, &path);
    assert_eq!(status, 200, "GET {path} body: {body}");
    assert_contains(&body, &format!("\"id\":\"{id}\""), "shell get id");
    // real spawn is async: poll until exited
    let mut body = body;
    for _ in 0..30 {
        if body.contains("\"status\":\"exited\"") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        let (_, b) = http_get(server.port, &path);
        body = b;
    }
    assert_contains(&body, "\"status\":\"exited\"", "shell get status");
    assert_contains(&body, &format!("\"cwd\":\"{dir}\""), "shell get cwd stub");

    let output_path = format!("/api/shell/{id}/output");
    let (status, body) = http_get(server.port, &output_path);
    assert_eq!(status, 200, "GET {output_path} body: {body}");
    assert_contains(&body, "hi", "shell output contains command output");
    assert_contains(&body, "\"truncated\":false", "shell output truncated flag");

    let (status, body) = http_delete(server.port, &path);
    assert_eq!(status, 204, "DELETE {path} body: {body}");
}

// --- Minimal WebSocket client + ordinary PTY connect/echo (round 9, active) ---
//
// Std-only WS client over `TcpStream` for `/api/pty/{id}/connect`
// (`pty_ws::ws_handler` spawns a fresh child per connection from the
// hub handle's cmd/cwd and forwards text/binary frames to its stdin,
// stdout/stderr chunks back as text/binary frames). Round 9 activated
// the basic upgrade and echo round-trip; round 11 additionally flips
// the externally observable advanced cases below to real bodies,
// leaving only the structural internal-harness cases `#[ignore]`d.

/// Fixed `Sec-WebSocket-Key` (RFC 6455 example nonce) and masking key:
/// deterministic, so frames are reproducible and no RNG is needed.
const WS_KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";
const WS_MASK: [u8; 4] = [0x37, 0xfa, 0x21, 0x3d];

/// HTTP Upgrade handshake for `path` (e.g.
/// `/api/pty/{id}/connect?ticket=...`): sends `Upgrade: websocket`,
/// `Connection: Upgrade`, the fixed `Sec-WebSocket-Key`, and
/// `Sec-WebSocket-Version: 13`, plus any extra `headers` lines (each
/// without trailing CRLF). Reads byte-by-byte until `\r\n\r\n` — never
/// past the terminator, so a server frame sent immediately after the
/// 101 stays in the socket buffer for [`ws_recv_frame`]. Asserts the
/// status is 101 (panic carries the full response headers) and
/// returns `(stream, status_line)`.
pub fn ws_connect(port: u16, path: &str, headers: &[&str]) -> (TcpStream, String) {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream =
        TcpStream::connect_timeout(&addr, Duration::from_secs(5)).unwrap_or_else(|err| panic!("ws connect to {addr} failed: {err}"));
    stream.set_read_timeout(Some(Duration::from_secs(5))).expect("ws set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("ws set write timeout");

    let mut request = format!(
        "GET {path} HTTP/1.1\r\nHost: {HOST}:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {WS_KEY}\r\nSec-WebSocket-Version: 13\r\n"
    );
    for header in headers {
        request.push_str(header);
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    stream
        .write_all(request.as_bytes())
        .unwrap_or_else(|err| panic!("ws handshake write for {path} failed: {err}"));

    let mut raw: Vec<u8> = Vec::new();
    let mut byte = [0u8; 1];
    while !raw.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte) {
            Ok(0) => panic!(
                "ws handshake for {path}: EOF before end of headers, got: {}",
                String::from_utf8_lossy(&raw)
            ),
            Ok(_) => raw.push(byte[0]),
            Err(err) => panic!(
                "ws handshake for {path} read failed: {err}; headers so far: {}",
                String::from_utf8_lossy(&raw)
            ),
        }
        assert!(
            raw.len() <= 64 * 1024,
            "ws handshake for {path}: headers exceed 64KiB: {}",
            String::from_utf8_lossy(&raw)
        );
    }
    let headers_text = String::from_utf8_lossy(&raw).into_owned();
    let status_line = headers_text.lines().next().unwrap_or("").to_string();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|token| token.parse().ok())
        .unwrap_or_else(|| panic!("ws handshake for {path}: malformed status line {status_line:?}; headers: {headers_text}"));
    assert_eq!(
        status, 101,
        "ws handshake for {path}: expected 101 upgrade, got {status_line:?}; headers: {headers_text}"
    );
    (stream, status_line)
}

/// Sends one masked frame whose first byte is `first_byte` (FIN +
/// opcode) with `payload` XOR-masked under the fixed [`WS_MASK`].
/// Payload length uses 7-bit / 16-bit / 64-bit form as needed.
fn ws_send_frame(stream: &mut TcpStream, first_byte: u8, payload: &[u8]) {
    let mut frame = Vec::with_capacity(payload.len() + 14);
    frame.push(first_byte);
    let len = payload.len();
    if len < 126 {
        frame.push(0x80 | len as u8);
    } else if len <= u16::MAX as usize {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        frame.push(0x80 | 127);
        frame.extend_from_slice(&(len as u64).to_be_bytes());
    }
    frame.extend_from_slice(&WS_MASK);
    frame.extend(payload.iter().enumerate().map(|(i, byte)| byte ^ WS_MASK[i % 4]));
    stream
        .write_all(&frame)
        .unwrap_or_else(|err| panic!("ws send text frame failed: {err}"));
    stream.flush().expect("ws flush text frame");
}

/// Sends one masked text frame (FIN + opcode 1, fixed [`WS_MASK`]).
pub fn ws_send_text(stream: &mut TcpStream, text: &str) {
    ws_send_frame(stream, 0x81, text.as_bytes());
}

/// Sends one masked binary frame (FIN + opcode 2): the ws handler
/// forwards its bytes verbatim to the child's stdin.
pub fn ws_send_binary(stream: &mut TcpStream, bytes: &[u8]) {
    ws_send_frame(stream, 0x82, bytes);
}

/// Sends one masked close frame (FIN + opcode 8, status 1000): the
/// ws handler ends the loop, attempts its own close frame, and kills
/// the per-connection child.
pub fn ws_send_close(stream: &mut TcpStream) {
    ws_send_frame(stream, 0x88, &[0x03, 0xe8]);
}

/// Receives one server frame within `timeout` (applied per read):
/// `(opcode, payload lossy)`, or `None` on EOF/timeout/truncated
/// frame. Handles 7-bit, 16-bit (126), and 64-bit (127) payload
/// lengths; server frames are unmasked, but a masked frame is unmasked
/// tolerantly. Reads are exact-size, so no bytes of the next frame are
/// consumed.
pub fn ws_recv_frame(stream: &mut TcpStream, timeout: Duration) -> Option<(u8, String)> {
    stream.set_read_timeout(Some(timeout)).ok()?;
    let mut head = [0u8; 2];
    stream.read_exact(&mut head).ok()?;
    let opcode = head[0] & 0x0f;
    let masked = head[1] & 0x80 != 0;
    let len = match head[1] & 0x7f {
        126 => {
            let mut ext = [0u8; 2];
            stream.read_exact(&mut ext).ok()?;
            u16::from_be_bytes(ext) as u64
        }
        127 => {
            let mut ext = [0u8; 8];
            stream.read_exact(&mut ext).ok()?;
            u64::from_be_bytes(ext)
        }
        low => low as u64,
    };
    if len > 16 * 1024 * 1024 {
        return None;
    }
    let mut mask = [0u8; 4];
    if masked {
        stream.read_exact(&mut mask).ok()?;
    }
    let mut payload = vec![0u8; len as usize];
    stream.read_exact(&mut payload).ok()?;
    if masked {
        for (i, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[i % 4];
        }
    }
    Some((opcode, String::from_utf8_lossy(&payload).into_owned()))
}

/// Accumulates frame payloads until `needle` appears in them, a close
/// frame arrives, or `timeout` elapses; returns everything received.
/// On the real-PTY (`script`) path typed input is echoed by the line
/// discipline, so `needle` may first appear in that echo — callers
/// asserting produced output use needles the echo cannot contain
/// contiguously (computed or marker-only forms).
pub fn ws_recv_until(stream: &mut TcpStream, needle: &str, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    let mut received = String::new();
    while Instant::now() < deadline {
        match ws_recv_frame(stream, deadline - Instant::now()) {
            Some((8, _)) => break,
            Some((_, payload)) => {
                received.push_str(&payload);
                if received.contains(needle) {
                    break;
                }
            }
            None => break,
        }
    }
    received
}

/// Ordinary PTY whose command reads stdin commands: `/bin/sh` with no
/// args (the ws handler's per-connection spawn inherits no tty, so the
/// shell executes piped lines). `create_ordinary_pty`'s
/// `sh -c "sleep 30"` would swallow input and never echo output.
fn create_interactive_ordinary_pty(port: u16, dir: &str) -> String {
    let create = format!("{{\"command\":\"/bin/sh\",\"args\":[],\"cwd\":\"{dir}\",\"title\":\"term-ws\"}}");
    let (status, body) = http_post(port, "/api/pty", &create);
    assert_eq!(status, 200, "POST /api/pty (interactive) body: {body}");
    let id = extract_field(&body, "id");
    assert!(id.starts_with("pty_"), "interactive pty id prefix: {id}");
    id
}

/// Creates an ordinary hub-backed PTY running `/bin/sh -c script`.
fn create_ordinary_script_pty(port: u16, dir: &str, script: &str, title: &str) -> String {
    let body = serde_json::json!({
        "command": "/bin/sh",
        "args": ["-c", script],
        "cwd": dir,
        "title": title,
    })
    .to_string();
    let (status, resp) = http_post(port, "/api/pty", &body);
    assert_eq!(status, 200, "POST /api/pty script body: {resp}");
    let id = extract_field(&resp, "id");
    assert!(id.starts_with("pty_"), "script pty id prefix: {id}");
    id
}

/// Reads ordinary PTY frames until the binary cursor meta frame
/// (`0x00` + `{"cursor":N}`), returning accumulated raw output and the
/// absolute cursor. Panics on close or timeout before the meta frame.
fn ws_read_until_cursor(stream: &mut TcpStream, timeout: Duration) -> (String, u64) {
    let deadline = Instant::now() + timeout;
    let mut output = String::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "timed out waiting for ordinary PTY cursor frame");
        let Some((opcode, payload)) = ws_recv_frame_bytes(stream, remaining) else {
            panic!("EOF waiting for ordinary PTY cursor frame; output so far: {output:?}");
        };
        match opcode {
            8 => panic!("close before ordinary PTY cursor frame; output: {output:?}"),
            1 => output.push_str(&String::from_utf8_lossy(&payload)),
            2 => {
                if payload.first() == Some(&0) {
                    let value: serde_json::Value = serde_json::from_slice(&payload[1..]).expect("cursor meta frame is JSON");
                    let cursor = value
                        .get("cursor")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or_else(|| panic!("cursor meta frame: {}", String::from_utf8_lossy(&payload[1..])));
                    return (output, cursor);
                }
                output.push_str(&String::from_utf8_lossy(&payload));
            }
            _ => {}
        }
    }
}

/// Waits for a server close frame, discarding any output frames before it.
fn ws_wait_close(stream: &mut TcpStream, timeout: Duration) -> (u16, String) {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "timed out waiting for close frame");
        let Some((opcode, payload)) = ws_recv_frame_bytes(stream, remaining) else {
            panic!("EOF before close frame");
        };
        if opcode == 8 {
            let code = payload
                .get(0..2)
                .map(|bytes| u16::from_be_bytes([bytes[0], bytes[1]]))
                .unwrap_or(1005);
            let reason = String::from_utf8_lossy(payload.get(2..).unwrap_or(&[])).into_owned();
            return (code, reason);
        }
    }
}

/// Waits until the server echoes a close frame or ends the TCP stream.
fn ws_wait_close_or_eof(stream: &mut TcpStream, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match ws_recv_frame_bytes(stream, remaining.max(Duration::from_millis(1))) {
            Some((8, _)) | None => return true,
            Some(_) => {}
        }
    }
    false
}

/// Create ordinary PTY, mint a ticket (`x-opencode-ticket: 1` mint
/// guard via `mint_ordinary_connect_ticket`), then WS-connect with
/// `?ticket=` -> 101 upgrade (upstream pty-transport.test.ts connect;
/// fetch.test.ts:275 ticket consumption, at the transport level).
#[test]
fn pty_ws_connect_with_minted_ticket_upgrades_101() {
    let server = start_server();
    let dir = server.directory.display().to_string();
    let id = create_ordinary_pty(server.port, &dir);
    let ticket = mint_ordinary_connect_ticket(server.port, &id);

    let path = format!("/api/pty/{id}/connect?ticket={ticket}");
    let (_stream, status_line) = ws_connect(server.port, &path, &[]);
    assert!(status_line.contains("101"), "ws connect status line is 101: {status_line}");
    // Dropping the stream closes the socket; the handler kills its child.
}

/// Interactive ordinary PTY: send `echo hello-ws\n` as a masked text
/// frame and receive frames until the accumulated payload contains
/// `hello-ws` (5s deadline). Upstream pty-transport.test.ts text input.
#[test]
fn pty_ws_send_echo_hello_ws_receives_output() {
    let server = start_server();
    let dir = server.directory.display().to_string();
    let id = create_interactive_ordinary_pty(server.port, &dir);
    let ticket = mint_ordinary_connect_ticket(server.port, &id);

    let path = format!("/api/pty/{id}/connect?ticket={ticket}");
    let (mut stream, status_line) = ws_connect(server.port, &path, &[]);
    assert!(status_line.contains("101"), "ws connect status line is 101: {status_line}");

    ws_send_text(&mut stream, "echo hello-ws\n");

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut received = String::new();
    while Instant::now() < deadline {
        let remaining = deadline - Instant::now();
        match ws_recv_frame(&mut stream, remaining) {
            Some((8, _)) => break, // close frame: output ended
            Some((_, payload)) => {
                received.push_str(&payload);
                if received.contains("hello-ws") {
                    break;
                }
            }
            None => break,
        }
    }
    assert!(
        received.contains("hello-ws"),
        "ws echo: expected accumulated output to contain \"hello-ws\" within 5s, got: {received:?}"
    );
}

// --- WebSocket PTY transport: hub attach (pty-socket / pty-transport) ---

/// Upstream: pty-socket.test.ts:46 — input delivered in order, detach on
/// client close (1000). The hub child survives the client disconnect;
/// a reconnect attaches to the same process and its exported shell
/// state is still present (replay carries earlier output too).
#[test]
fn pty_socket_delivers_input_in_order_and_detaches_on_client_close() {
    let server = start_server();
    let dir = server.directory.display().to_string();
    let id = create_interactive_ordinary_pty(server.port, &dir);
    let ticket = mint_ordinary_connect_ticket(server.port, &id);
    let path = format!("/api/pty/{id}/connect?ticket={ticket}");
    let (mut stream, _) = ws_connect(server.port, &path, &[]);

    ws_send_text(&mut stream, "echo first-mark\n");
    ws_send_text(&mut stream, "echo second-mark\n");
    let received = ws_recv_until(&mut stream, "second-mark", Duration::from_secs(5));
    let first = received
        .find("first-mark")
        .unwrap_or_else(|| panic!("ordered delivery: first-mark missing: {received:?}"));
    let second = received
        .find("second-mark")
        .unwrap_or_else(|| panic!("ordered delivery: second-mark missing: {received:?}"));
    assert!(
        first < second,
        "input delivered in order (first@{first} < second@{second}): {received:?}"
    );

    // Export state, then detach with a clean client close (1000).
    ws_send_text(&mut stream, "export PTY_ORDER_VAR=order-var\n");
    let _ = ws_recv_until(&mut stream, "PTY_ORDER_VAR=order-var", Duration::from_secs(5));
    ws_send_close(&mut stream);
    assert!(
        ws_wait_close_or_eof(&mut stream, Duration::from_secs(5)),
        "server ends the connection after client close (1000)"
    );
    drop(stream);

    // The hub child survives disconnect: a reconnect attaches to the
    // same shell whose exported state is still present.
    let ticket = mint_ordinary_connect_ticket(server.port, &id);
    let path = format!("/api/pty/{id}/connect?ticket={ticket}");
    let (mut stream, _) = ws_connect(server.port, &path, &[]);
    ws_send_text(&mut stream, "echo \"var:${PTY_ORDER_VAR:-gone}\"\n");
    let received = ws_recv_until(&mut stream, "var:order-var", Duration::from_secs(5));
    assert!(
        received.contains("var:order-var") && !received.contains("var:gone"),
        "reconnect attaches to the surviving hub shell with exported state: {received:?}"
    );
}

/// Upstream: pty-socket.test.ts:58 — queued output written through the
/// close frame, nothing after close, then detach. The hub child drains
/// both queued lines before the exit close frame; both lines arrive in
/// order before opcode 8, and no frame follows the close.
#[test]
fn pty_socket_writes_queued_output_through_close_frame_and_detaches() {
    let server = start_server();
    let dir = server.directory.display().to_string();
    let id = create_interactive_ordinary_pty(server.port, &dir);
    let ticket = mint_ordinary_connect_ticket(server.port, &id);
    let path = format!("/api/pty/{id}/connect?ticket={ticket}");
    let (mut stream, _) = ws_connect(server.port, &path, &[]);

    ws_send_text(&mut stream, "echo queued-one; echo queued-two; exit\n");
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut received = String::new();
    let mut at_close: Option<String> = None;
    while Instant::now() < deadline {
        match ws_recv_frame(&mut stream, deadline - Instant::now()) {
            Some((8, _)) => {
                at_close = Some(received.clone());
                break;
            }
            Some((_, payload)) => received.push_str(&payload),
            None => break,
        }
    }
    let through_close = at_close.unwrap_or_else(|| panic!("expected a close frame after queued output: {received:?}"));
    let one = through_close
        .find("queued-one")
        .unwrap_or_else(|| panic!("queued-one written before close frame: {through_close:?}"));
    let two = through_close
        .find("queued-two")
        .unwrap_or_else(|| panic!("queued-two written before close frame: {through_close:?}"));
    assert!(one < two, "queued output in order before close: {through_close:?}");
    assert!(
        ws_recv_frame(&mut stream, Duration::from_millis(500)).is_none(),
        "nothing is sent after the close frame (detach complete)"
    );
}

/// Upstream: pty-socket.test.ts:70 — socket failure still detaches the
/// subscriber. Hub-backed ordinary connect: dropping the client socket
/// without a close frame detaches only that attachment; the hub child
/// survives and a reconnect attaches to the same process with its
/// exported state and replay intact.
#[test]
fn pty_socket_abrupt_drop_detaches_and_preserves_hub_child() {
    let server = start_server();
    let dir = server.directory.display().to_string();
    let id = create_interactive_ordinary_pty(server.port, &dir);
    let ticket = mint_ordinary_connect_ticket(server.port, &id);
    let path = format!("/api/pty/{id}/connect?ticket={ticket}");
    let (mut stream, _) = ws_connect(server.port, &path, &[]);

    ws_send_text(&mut stream, "export PTY_OUTBOX_VAR=outbox-var\n");
    let _ = ws_recv_until(&mut stream, "PTY_OUTBOX_VAR=outbox-var", Duration::from_secs(5));
    let get_path = format!("/api/pty/{id}");
    let (_, before) = http_get(server.port, &get_path);
    let pid = extract_u64_field(&before, "pid");

    // Socket failure: drop without a close frame.
    drop(stream);
    std::thread::sleep(Duration::from_millis(150));
    let (status, body) = http_get(server.port, "/api/info");
    assert_eq!(status, 200, "server HTTP responsive after socket drop: {body}");

    let (status, body) = http_get(server.port, &get_path);
    assert_eq!(status, 200, "GET {get_path} after abrupt drop body: {body}");
    assert_contains(&body, "\"status\":\"running\"", "hub child survives abrupt socket drop");
    assert_contains(&body, &format!("\"pid\":{pid}"), "same hub child pid after detach");

    // Reconnect attaches to the same shell, exporting state preserved.
    let ticket = mint_ordinary_connect_ticket(server.port, &id);
    let path = format!("/api/pty/{id}/connect?ticket={ticket}");
    let (mut stream, _) = ws_connect(server.port, &path, &[]);
    let (replay, _cursor) = ws_read_until_cursor(&mut stream, Duration::from_secs(5));
    assert!(
        replay.contains("PTY_OUTBOX_VAR=outbox-var"),
        "reconnect replays earlier output: {replay:?}"
    );
    ws_send_text(&mut stream, "echo \"var:${PTY_OUTBOX_VAR:-gone}\"\n");
    let received = ws_recv_until(&mut stream, "var:outbox-var", Duration::from_secs(5));
    assert!(
        received.contains("var:outbox-var") && !received.contains("var:gone"),
        "reconnect after abrupt drop attaches to surviving hub shell: {received:?}"
    );
    let _ = http_delete(server.port, &get_path);
}

/// R57 blocked-drain leg (upstream pty-socket.test.ts:70): while the
/// output drain is blocked on an unread flood, a client Close still
/// detaches and the connection terminates — upstream `raceFirst`
/// interrupts the blocked drain instead of waiting for its send to
/// complete (with a slow-but-connected client the former loop's
/// Close noticing waited on every blocked chunk). Previously
/// excluded as flaky (official_pty_socket.rs header); strict
/// server-side detach-timing proof rides the attached-phase
/// promotion leg (ordinary attach has no subscriber observable).
#[test]
fn pty_socket_blocked_drain_interrupted_by_client_close() {
    let server = start_server();
    let dir = server.directory.display().to_string();
    let id = create_interactive_ordinary_pty(server.port, &dir);
    let ticket = mint_ordinary_connect_ticket(server.port, &id);
    let path = format!("/api/pty/{id}/connect?ticket={ticket}");
    let (mut stream, _) = ws_connect(server.port, &path, &[]);

    // Unbounded flood; do not read, so the server drain blocks once
    // socket buffers fill.
    ws_send_text(&mut stream, "yes r57-flood-marker\n");
    std::thread::sleep(Duration::from_secs(3));

    // Close while the drain is blocked: the input side must win the
    // race and the connection must terminate promptly even though
    // the flood itself never ends.
    ws_send_close(&mut stream);
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut terminated = false;
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match ws_recv_frame(&mut stream, remaining) {
            Some((8, _)) => {
                terminated = true;
                break;
            }
            Some((_, _)) => {}
            None => {
                // `remaining` was the full budget: an early None is
                // EOF/error (peer gone); a None at the deadline is
                // just the timeout.
                terminated = Instant::now() < deadline;
                break;
            }
        }
    }
    assert!(
        terminated,
        "blocked drain interrupted by client close: connection terminates within 5s while flood is still unread"
    );
    drop(stream);

    // Hub child survives the interrupted detach; a fresh attach
    // reaches the same shell (flood output still streaming into the
    // ring; the echo marker must appear among it).
    let ticket = mint_ordinary_connect_ticket(server.port, &id);
    let path = format!("/api/pty/{id}/connect?ticket={ticket}");
    let (mut stream, _) = ws_connect(server.port, &path, &[]);
    // Stop the infinite flood first so a slow CI runner cannot starve the
    // shell/input marker behind unbounded `yes` output.
    ws_send_text(&mut stream, "\u{3}");
    std::thread::sleep(Duration::from_millis(100));
    ws_send_text(&mut stream, "echo r57-alive\n");
    let received = ws_recv_until(&mut stream, "r57-alive", Duration::from_secs(10));
    assert!(
        received.contains("r57-alive"),
        "fresh attach after blocked-drain detach reaches surviving shell ({} bytes received)",
        received.len()
    );
    let get_path = format!("/api/pty/{id}");
    let _ = http_delete(server.port, &get_path);
}

/// Upstream: pty-socket.test.ts:80 — interrupting the run detaches.
/// Modelled as abrupt transport loss mid-session: the handler detaches
/// only the socket, leaving the hub child running for a reconnect.
#[test]
fn pty_socket_detaches_when_interrupted() {
    let server = start_server();
    let dir = server.directory.display().to_string();
    let id = create_interactive_ordinary_pty(server.port, &dir);
    let ticket = mint_ordinary_connect_ticket(server.port, &id);
    let path = format!("/api/pty/{id}/connect?ticket={ticket}");
    let (mut stream, _) = ws_connect(server.port, &path, &[]);

    ws_send_text(&mut stream, "export PTY_INTERRUPT_VAR=interrupt-var\n");
    let received = ws_recv_until(&mut stream, "PTY_INTERRUPT_VAR=interrupt-var", Duration::from_secs(5));
    assert!(
        received.contains("PTY_INTERRUPT_VAR=interrupt-var"),
        "interrupt fixture: exported state written before hard close: {received:?}"
    );

    // Interrupt = hard transport loss: no close frame, just drop.
    drop(stream);
    std::thread::sleep(Duration::from_millis(150));

    let get_path = format!("/api/pty/{id}");
    let (status, body) = http_get(server.port, &get_path);
    assert_eq!(status, 200, "GET {get_path} after interrupt body: {body}");
    assert_contains(&body, "\"status\":\"running\"", "hub child survives transport interrupt");

    // A new connection to the same PTY attaches to the same shell
    // with the old exported state preserved.
    let ticket = mint_ordinary_connect_ticket(server.port, &id);
    let path = format!("/api/pty/{id}/connect?ticket={ticket}");
    let (mut stream, _) = ws_connect(server.port, &path, &[]);
    ws_send_text(&mut stream, "echo \"var:${PTY_INTERRUPT_VAR:-gone}\"\n");
    let received = ws_recv_until(&mut stream, "var:interrupt-var", Duration::from_secs(5));
    assert!(
        received.contains("var:interrupt-var") && !received.contains("var:gone"),
        "reconnect after interrupt attaches to surviving hub shell: {received:?}"
    );
    let _ = http_delete(server.port, &get_path);
}

/// Upstream: pty-socket.property.test.ts:234 — 300 fast-check runs:
/// ordering preserved, detach exactly once, inbound serialized after
/// onOpen and before detach, clean close succeeds / failures die /
/// interrupt honored. Round-15 wire body: one deterministic seeded
/// LCG run stands in for the generated schedules (48 pipelined sends
/// mixing text and binary frames with record-only resize frames).
/// All input is sent before detach, so every produced marker must
/// appear — strictly in send order, and in a form the echoed input
/// cannot contain (the marker is the already-evaluated `$((v))`
/// output) — then shell exit must yield exactly one server close
/// frame followed by EOF: detach exactly once (a clean client close
/// surfaces as bare EOF on this stack; see the termination note in
/// the body). The failure and
/// interrupt slices of the upstream property are the two flipped
/// tests above; the internal onOpen callback has no wire counterpart.
#[test]
fn pty_socket_property_ordering_detach_once_and_termination() {
    let server = start_server();
    let dir = server.directory.display().to_string();
    let id = create_interactive_ordinary_pty(server.port, &dir);
    let ticket = mint_ordinary_connect_ticket(server.port, &id);
    let path = format!("/api/pty/{id}/connect?ticket={ticket}");
    let (mut stream, _) = ws_connect(server.port, &path, &[]);

    // Deterministic pseudo-random schedule (Numerical Recipes LCG:
    // same seed, same sequence on every run — no RNG needed).
    let mut lcg: u64 = 0x2545_F491_4F6C_DD1D;
    let mut advance = move || {
        lcg = lcg.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((lcg >> 33) as u32) % 1_000_000
    };

    let mut expected: Vec<String> = Vec::new();
    for i in 0..48u32 {
        let v = advance();
        if v % 5 == 4 {
            // Record-only resize frame: interleaved, produces no output.
            ws_send_text(&mut stream, &format!("{{\"cols\":{},\"rows\":30}}", 100 + i));
        }
        // Marker is the evaluated form: the sent line contains
        // `pv{i}-$((v))`, never the contiguous needle `pv{i}-{v}`.
        let line = format!("echo pv{i}-$(({v}))\n");
        if v % 3 == 0 {
            ws_send_binary(&mut stream, line.as_bytes());
        } else {
            ws_send_text(&mut stream, &line);
        }
        expected.push(format!("pv{i}-{v}"));
    }

    // Inbound serialized before detach: every send above must be
    // answered, in order, with nothing lost to the pipelining.
    let last = expected.last().expect("property schedule is non-empty").clone();
    let received = ws_recv_until(&mut stream, &last, Duration::from_secs(10));
    let mut prev: Option<usize> = None;
    for needle in &expected {
        let pos = received
            .find(needle)
            .unwrap_or_else(|| panic!("property: output {needle:?} missing (lost/reordered send): {received:?}"));
        if let Some(prev) = prev {
            assert!(
                prev < pos,
                "property: output {needle:?} out of order ({prev} !< {pos}): {received:?}"
            );
        }
        prev = Some(pos);
    }

    // Termination / detach-once: quitting the shell yields exactly
    // one server close frame, then EOF (nothing after detach). A
    // clean client close (1000) is NOT used here: on this stack it
    // surfaces as a bare EOF with no server close frame
    // (tungstenite consumes the close and the handler's own close
    // send is suppressed; covered by the client-close test above),
    // so the upstream detach-exactly-once count is only observable
    // as a single close frame on the child-exit termination path.
    ws_send_text(&mut stream, "exit\n");
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut closes = 0usize;
    let mut saw_eof = false;
    while Instant::now() < deadline {
        match ws_recv_frame(&mut stream, deadline - Instant::now()) {
            Some((8, _)) => closes += 1,
            Some(_) => {}
            None => {
                // EOF/reset returns at once; a read timeout would land
                // on the deadline instead — only the former is detach.
                saw_eof = Instant::now() < deadline;
                break;
            }
        }
    }
    assert_eq!(closes, 1, "property: exactly one server close frame (detach once)");
    assert!(saw_eof, "property: connection ends (EOF) after the single close frame");
    drop(stream);
}

/// Upstream: pty-transport.test.ts:13 — replay, text and binary input,
/// resize via `pty.update`, reconnect replay ending in a cursor frame,
/// quit -> close 1000, status "exited", reconnect to exited -> 4404
/// "session exited" with no frames. Hub-backed ordinary connect attaches
/// to the existing child: output is retained and replayed on reconnect,
/// the cursor meta frame carries the replay end offset, HTTP resize
/// reaches the running child through `PtyHandle::set_size`, and quit
/// ends the process for good (exited session stays until delete).
#[test]
fn pty_transport_preserves_replay_text_binary_resize_reconnect_and_exit() {
    let server = start_server();
    let dir = server.directory.display().to_string();
    let script = "stty -echo; printf 'ready\\n'; while IFS= read -r line; do case \"$line\" in size) stty size;; quit) exit 0;; *) printf 'reply:%s\\n' \"$line\";; esac; done";
    let id = create_ordinary_script_pty(server.port, &dir, script, "transport");

    let ticket = mint_ordinary_connect_ticket(server.port, &id);
    let path = format!("/api/pty/{id}/connect?ticket={ticket}");
    let (mut first, _) = ws_connect(server.port, &path, &[]);
    let (mut initial, _cursor) = ws_read_until_cursor(&mut first, Duration::from_secs(5));
    if !initial.contains("ready") {
        initial.push_str(&ws_recv_until(&mut first, "ready", Duration::from_secs(5)));
    }
    assert!(initial.contains("ready"), "ready output observed: {initial:?}");

    // Text input.
    ws_send_text(&mut first, "text-input\n");
    let received = ws_recv_until(&mut first, "reply:text-input", Duration::from_secs(5));
    assert!(received.contains("reply:text-input"), "text input reaches the shell: {received:?}");

    // Binary input (valid UTF-8) is forwarded to stdin and executes.
    ws_send_binary(&mut first, b"binary-input\n");
    let received = ws_recv_until(&mut first, "reply:binary-input", Duration::from_secs(5));
    assert!(
        received.contains("reply:binary-input"),
        "binary input reaches the shell: {received:?}"
    );

    // Resize via HTTP pty.update: applies for real to the running child.
    let put_path = format!("/api/pty/{id}");
    let (status, body) = http_put(
        server.port,
        &put_path,
        "{\"title\":\"transport-renamed\",\"size\":{\"cols\":93,\"rows\":31}}",
    );
    assert_eq!(status, 200, "PUT {put_path} body: {body}");
    assert_contains(&body, "\"title\":\"transport-renamed\"", "update title response");
    ws_send_text(&mut first, "size\n");
    let received = ws_recv_until(&mut first, "31 93", Duration::from_secs(5));
    assert!(received.contains("31 93"), "post-update winsize observed by child: {received:?}");

    // Close the first socket cleanly.
    ws_send_close(&mut first);
    assert!(
        ws_wait_close_or_eof(&mut first, Duration::from_secs(5)),
        "server ends first connection after client close"
    );
    drop(first);

    // Reconnect replays earlier output and ends the replay with a cursor
    // meta frame; live output continues on the same process.
    let ticket = mint_ordinary_connect_ticket(server.port, &id);
    let path = format!("/api/pty/{id}/connect?ticket={ticket}");
    let (mut second, _) = ws_connect(server.port, &path, &[]);
    let (replay, reconnect_cursor) = ws_read_until_cursor(&mut second, Duration::from_secs(5));
    assert!(
        replay.contains("reply:text-input") && replay.contains("reply:binary-input") && replay.contains("31 93"),
        "reconnect replay contains earlier output: {replay:?}"
    );
    assert!(reconnect_cursor > 0, "cursor meta frame carries replay end offset");
    ws_send_text(&mut second, "reconnected\n");
    let received = ws_recv_until(&mut second, "reply:reconnected", Duration::from_secs(5));
    assert!(
        received.contains("reply:reconnected"),
        "reconnected live output arrives: {received:?}"
    );

    // Quit: the shell exits and the handler closes with 1000.
    ws_send_text(&mut second, "quit\n");
    let (code, reason) = ws_wait_close(&mut second, Duration::from_secs(5));
    assert_eq!(code, 1000, "quit -> close 1000");
    assert!(reason.is_empty(), "normal exit close has empty reason: {reason:?}");
    drop(second);

    // Status and exit code after quit.
    let path = format!("/api/pty/{id}");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (status, body) = http_get(server.port, &path);
        assert_eq!(status, 200, "GET {path} after quit body: {body}");
        if body.contains("\"status\":\"exited\"") {
            assert_contains(&body, "\"exitCode\":0", "exited session exitCode");
            assert_contains(&body, "\"title\":\"transport-renamed\"", "renamed title persisted");
            break;
        }
        assert!(Instant::now() < deadline, "pty status never exited after quit: {body}");
        std::thread::sleep(Duration::from_millis(25));
    }

    // Reconnect to the exited session: upgrade then close 4404
    // "session exited" with no output frames.
    let ticket = mint_ordinary_connect_ticket(server.port, &id);
    let path = format!("/api/pty/{id}/connect?ticket={ticket}");
    let (mut exited, status_line) = ws_connect(server.port, &path, &[]);
    assert!(status_line.contains("101"), "exited session still upgrades: {status_line}");
    let Some((opcode, payload)) = ws_recv_frame_bytes(&mut exited, Duration::from_secs(5)) else {
        panic!("expected close frame for exited session");
    };
    assert_eq!(opcode, 8, "first frame for exited session is a close frame");
    let close_code = u16::from_be_bytes([payload[0], payload[1]]);
    assert_eq!(close_code, 4404, "exited session closes 4404");
    assert_eq!(String::from_utf8_lossy(&payload[2..]), "session exited");
    drop(exited);

    let delete_path = format!("/api/pty/{id}");
    let (status, _body) = http_delete(server.port, &delete_path);
    assert_eq!(status, 204, "cleanup DELETE {delete_path}");
}

/// Cursor replay semantics: omitted replays retained output, `-1` tails
/// from the current end, and an absolute offset replays only bytes
/// produced after that offset.
#[test]
fn pty_connect_cursor_and_tail_replay_offsets() {
    let server = start_server();
    let dir = server.directory.display().to_string();
    let script = "stty -echo; while IFS= read -r line; do printf 'reply:%s\\n' \"$line\"; done";
    let id = create_ordinary_script_pty(server.port, &dir, script, "cursor-replay");

    let ticket = mint_ordinary_connect_ticket(server.port, &id);
    let path = format!("/api/pty/{id}/connect?ticket={ticket}");
    let (mut first, _) = ws_connect(server.port, &path, &[]);
    let _ = ws_read_until_cursor(&mut first, Duration::from_secs(5));
    ws_send_text(&mut first, "alpha\n");
    let received = ws_recv_until(&mut first, "reply:alpha", Duration::from_secs(5));
    assert!(received.contains("reply:alpha"), "alpha reply: {received:?}");
    ws_send_close(&mut first);
    let _ = ws_wait_close_or_eof(&mut first, Duration::from_secs(5));
    drop(first);

    // cursor=-1 starts at the current end: no replay text, cursor > 0.
    let ticket = mint_ordinary_connect_ticket(server.port, &id);
    let path = format!("/api/pty/{id}/connect?ticket={ticket}&cursor=-1");
    let (mut second, _) = ws_connect(server.port, &path, &[]);
    let (replay, before_beta) = ws_read_until_cursor(&mut second, Duration::from_secs(5));
    assert!(replay.is_empty(), "cursor=-1 tails from current end with no replay: {replay:?}");
    assert!(before_beta > 0, "tail cursor reflects prior output: {before_beta}");
    ws_send_text(&mut second, "beta\n");
    let received = ws_recv_until(&mut second, "reply:beta", Duration::from_secs(5));
    assert!(received.contains("reply:beta"), "beta reply: {received:?}");
    ws_send_close(&mut second);
    let _ = ws_wait_close_or_eof(&mut second, Duration::from_secs(5));
    drop(second);

    // Replaying from the pre-beta offset yields only beta output.
    let ticket = mint_ordinary_connect_ticket(server.port, &id);
    let path = format!("/api/pty/{id}/connect?ticket={ticket}&cursor={before_beta}");
    let (mut third, _) = ws_connect(server.port, &path, &[]);
    let (replay, after_beta) = ws_read_until_cursor(&mut third, Duration::from_secs(5));
    assert!(
        replay.contains("reply:beta"),
        "offset replay contains output produced after cursor: {replay:?}"
    );
    assert!(
        !replay.contains("reply:alpha"),
        "offset replay excludes output before cursor: {replay:?}"
    );
    assert!(after_beta > before_beta, "cursor advanced past beta output");
    ws_send_close(&mut third);
    let _ = ws_wait_close_or_eof(&mut third, Duration::from_secs(5));
    drop(third);

    let (status, _body) = http_delete(server.port, &format!("/api/pty/{id}"));
    assert_eq!(status, 204, "cleanup DELETE cursor session");
}

/// Ordinary `pty.update` validation: title must be a string, size must
/// be positive integer cols/rows; valid updates apply to the live child.
#[test]
fn pty_update_validates_payload_and_updates_title() {
    let server = start_server();
    let dir = server.directory.display().to_string();
    let id = create_ordinary_pty(server.port, &dir);
    let path = format!("/api/pty/{id}");

    for body in [
        "{\"size\":{\"cols\":0,\"rows\":10}}",
        "{\"size\":{\"cols\":10,\"rows\":0}}",
        "{\"size\":null}",
        "{\"title\":123}",
    ] {
        let (status, resp) = http_put(server.port, &path, body);
        assert_eq!(status, 400, "PUT {path} invalid {body} body: {resp}");
        assert_contains(&resp, "\"_tag\":\"InvalidRequestError\"", "invalid update _tag");
    }

    let (status, body) = http_put(server.port, &path, "{\"title\":\"updated-title\"}");
    assert_eq!(status, 200, "PUT {path} title body: {body}");
    assert_contains(&body, "\"title\":\"updated-title\"", "update title applied");
    let (status, body) = http_get(server.port, &path);
    assert_eq!(status, 200, "GET {path} after update body: {body}");
    assert_contains(&body, "\"title\":\"updated-title\"", "updated title visible via get");

    let (status, _body) = http_delete(server.port, &path);
    assert_eq!(status, 204, "cleanup DELETE {path}");
}

/// Upstream: pty-transport.test.ts:131 — location reload closes the socket
/// with 1012, and the shell dies with the old location. Round-17 real body:
/// `POST /api/location/reload` drives the live-socket registry
/// (`close_all_pty_sockets(PTY_CLOSE_LOCATION_RELOAD)`), the handler sends
/// the 1012 close frame, then exits and kills its child. Divergences: the
/// ordinary `/api/pty` read/status routes are stubs (`pid: 0`, always
/// "exited"), so upstream's pid-death and terminal-gone assertions are not
/// wire-visible; the socket ending after the close frame is the observable
/// proof the handler (and its shell) shut down.
#[test]
fn pty_transport_closes_1012_when_location_reloads() {
    fn recv_close_code(stream: &mut TcpStream, timeout: Duration) -> Option<u16> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            stream.set_read_timeout(Some(deadline - Instant::now())).ok()?;
            let mut head = [0u8; 2];
            stream.read_exact(&mut head).ok()?;
            let opcode = head[0] & 0x0f;
            let masked = head[1] & 0x80 != 0;
            let len = match head[1] & 0x7f {
                126 => {
                    let mut ext = [0u8; 2];
                    stream.read_exact(&mut ext).ok()?;
                    u16::from_be_bytes(ext) as u64
                }
                127 => {
                    let mut ext = [0u8; 8];
                    stream.read_exact(&mut ext).ok()?;
                    u64::from_be_bytes(ext)
                }
                low => low as u64,
            };
            let mut mask = [0u8; 4];
            if masked {
                stream.read_exact(&mut mask).ok()?;
            }
            let mut payload = vec![0u8; len as usize];
            stream.read_exact(&mut payload).ok()?;
            if masked {
                for (i, byte) in payload.iter_mut().enumerate() {
                    *byte ^= mask[i % 4];
                }
            }
            if opcode == 8 {
                return Some(u16::from_be_bytes([*payload.first()?, *payload.get(1)?]));
            }
        }
        None
    }

    let server = start_server();
    let dir = server.directory.display().to_string();
    let id = create_interactive_ordinary_pty(server.port, &dir);
    let ticket = mint_ordinary_connect_ticket(server.port, &id);
    let path = format!("/api/pty/{id}/connect?ticket={ticket}");
    let (mut stream, status_line) = ws_connect(server.port, &path, &[]);
    assert!(status_line.contains("101"), "ws connect status line is 101: {status_line}");

    // Round-trip proves the handler is registered in the live-socket
    // registry before the reload races it.
    ws_send_text(&mut stream, "echo reload-marker\n");
    let received = ws_recv_until(&mut stream, "reload-marker", Duration::from_secs(5));
    assert!(received.contains("reload-marker"), "shell alive before reload: {received:?}");

    let (status, body) = http_post(server.port, "/api/location/reload", "{}");
    assert_eq!(status, 204, "POST /api/location/reload body: {body}");

    let code = recv_close_code(&mut stream, Duration::from_secs(5));
    assert_eq!(code, Some(1012), "location reload closes the PTY socket with 1012");
    let after = ws_recv_frame(&mut stream, Duration::from_secs(5));
    assert!(
        after.is_none(),
        "socket ends after the 1012 close (handler exits, shell killed): {after:?}"
    );
}

/// Upstream: fetch.test.ts:275 — PTY ticket guard: invalid ticket -> 403,
/// issued ticket consumed by connect (404 after delete), replay -> 403.
/// Round 11 real body: gate ordering is ticket-first (see the round-8
/// section note) — a valid-bound ticket consumed after its PTY was
/// deleted surfaces 404 pre-upgrade, while invalid/replayed/wrong-PTY
/// tickets are 403. A wrong-PTY attempt is rejected but does not burn
/// the ticket (`TicketStore` documented choice), proven by the
/// rightful PTY then passing the gate (!= 403 on a plain-HTTP probe,
/// which cannot complete the upgrade).
#[test]
fn fetch_pty_ticket_checks_and_consumption() {
    let server = start_server();
    let dir = server.directory.display().to_string();
    let id = create_ordinary_pty(server.port, &dir);

    // Invalid ticket -> 403.
    let path = format!("/api/pty/{id}/connect?ticket=ticket_bogusvalue");
    let (status, body) = http_get(server.port, &path);
    assert_eq!(status, 403, "GET {path} with bogus ticket body: {body}");

    // Issued ticket connects (101) and is thereby consumed.
    let ticket = mint_ordinary_connect_ticket(server.port, &id);
    let path = format!("/api/pty/{id}/connect?ticket={ticket}");
    let (_stream, _) = ws_connect(server.port, &path, &[]);
    // Dropping the stream closes the socket; the handler kills its child.

    // Replay of the consumed ticket -> 403.
    let (status, body) = http_get(server.port, &path);
    assert_eq!(status, 403, "GET {path} replayed ticket body: {body}");

    // Wrong-PTY ticket -> 403, and not consumed: the rightful PTY
    // still passes the ticket gate afterwards.
    let other = create_ordinary_pty(server.port, &dir);
    let other_ticket = mint_ordinary_connect_ticket(server.port, &other);
    let wrong_path = format!("/api/pty/{id}/connect?ticket={other_ticket}");
    let (status, body) = http_get(server.port, &wrong_path);
    assert_eq!(status, 403, "GET {wrong_path} ticket bound to {other} body: {body}");
    let right_path = format!("/api/pty/{other}/connect?ticket={other_ticket}");
    let (status, body) = http_get(server.port, &right_path);
    assert_ne!(
        status, 403,
        "GET {right_path} after wrong-PTY attempt must pass the gate (!= 403), got {status}, body: {body}"
    );

    // Consumed by connect, then 404 after delete: mint for a third
    // PTY, delete it, and the still-valid bound ticket passes the
    // gate only to hit the missing terminal -> 404 pre-upgrade.
    let third = create_ordinary_pty(server.port, &dir);
    let third_ticket = mint_ordinary_connect_ticket(server.port, &third);
    let delete_path = format!("/api/pty/{third}");
    let (status, body) = http_delete(server.port, &delete_path);
    assert_eq!(status, 204, "DELETE {delete_path} body: {body}");
    let path = format!("/api/pty/{third}/connect?ticket={third_ticket}");
    let (status, body) = http_get(server.port, &path);
    assert_eq!(status, 404, "GET {path} valid-bound ticket after delete body: {body}");
    assert_contains(&body, "\"_tag\":\"PtyNotFoundError\"", "connect-after-delete _tag");
    assert_contains(&body, &format!("\"ptyID\":\"{third}\""), "connect-after-delete ptyID");
}

// --- Persistent PTY: flipped + structural (persistent-pty / persistent-pty-handoff) ---

/// Mints a persistent connect ticket via
/// `POST …/persistent-pty/{id}/connect-token` with the spec's
/// `x-opencode-ticket: 1` guard header (enforced by
/// `persistent_connect_token`: header plus origin check).
fn mint_persistent_connect_ticket(port: u16, id: &str) -> String {
    let path = format!("{PERSISTENT_PTY_COLLECTION}/{id}/connect-token");
    let (status, body) = http_post_with_header(port, &path, "{}", "x-opencode-ticket: 1");
    assert_eq!(status, 200, "POST {path} body: {body}");
    let ticket = extract_field(&body, "ticket");
    assert!(ticket.starts_with("ticket_"), "persistent connect ticket prefix: {ticket}");
    ticket
}

/// Upstream: persistent-pty.test.ts:24 — latest controlled terminal read
/// with optional line counts, invalid `lines` -> 400. Round 11 real
/// body: a non-observer `persistent_connect` marks the terminal as its
/// session's current (`PERSISTENT_CURRENT`), which is what
/// `terminal/read` reports; connecting a second terminal for the same
/// session makes it the latest. `lines` is validated (1..=65535,
/// integer) before the read; the returned object carries `ptyID`/`cwd`
/// (screen text is the uncaptured hub ring, hence empty — see the
/// round-6 section note).
#[test]
fn persistent_pty_reads_latest_controlled_terminal_with_line_counts() {
    let server = start_server();
    let dir = server.directory.display().to_string();
    let (id, _body, _list_path) = create_persistent_pty(server.port, &dir);
    let read_path = format!("/api/experimental/session/{PERSISTENT_PTY_SESSION_ID}/terminal/read");

    // No controlled terminal yet for this session -> data:null.
    let (status, body) = http_get(server.port, &read_path);
    assert_eq!(status, 200, "GET {read_path} before connect body: {body}");
    assert_contains(&body, "\"data\":null", "terminal read before connect is null");

    // Invalid `lines` values are rejected before any read.
    for raw in ["0", "65536", "abc", "1.5", "-1"] {
        let path = format!("{read_path}?lines={raw}");
        let (status, body) = http_get(server.port, &path);
        assert_eq!(status, 400, "GET {path} invalid lines body: {body}");
    }

    // Connect (non-observer) -> this terminal becomes the latest read.
    // Wait for the `attached` frame: selection is recorded before it is
    // sent, so this is the deterministic sync point (the 101 alone races
    // the handler task on loaded CI runners).
    let ticket = mint_persistent_connect_ticket(server.port, &id);
    let path = format!("{PERSISTENT_PTY_COLLECTION}/{id}/connect?ticket={ticket}");
    let (mut stream, _) = ws_connect(server.port, &path, &[]);
    let _ = ws_recv_until(&mut stream, "attached", Duration::from_secs(5));
    let (status, body) = http_get(server.port, &read_path);
    assert_eq!(status, 200, "GET {read_path} after connect body: {body}");
    assert_contains(&body, &format!("\"ptyID\":\"{id}\""), "terminal read ptyID after connect");
    assert_contains(&body, &format!("\"cwd\":\"{dir}\""), "terminal read cwd after connect");

    // Valid line counts at both bounds read the same latest terminal.
    for raw in ["1", "65535"] {
        let path = format!("{read_path}?lines={raw}");
        let (status, body) = http_get(server.port, &path);
        assert_eq!(status, 200, "GET {path} body: {body}");
        assert_contains(&body, &format!("\"ptyID\":\"{id}\""), "terminal read ptyID with lines");
    }

    // A second terminal connected for the same session becomes latest.
    let (second, _body, _list_path) = create_persistent_pty(server.port, &dir);
    let ticket = mint_persistent_connect_ticket(server.port, &second);
    let path = format!("{PERSISTENT_PTY_COLLECTION}/{second}/connect?ticket={ticket}");
    let (mut stream, _) = ws_connect(server.port, &path, &[]);
    let _ = ws_recv_until(&mut stream, "attached", Duration::from_secs(5));
    let (status, body) = http_get(server.port, &read_path);
    assert_eq!(status, 200, "GET {read_path} after second connect body: {body}");
    assert_contains(&body, &format!("\"ptyID\":\"{second}\""), "terminal read latest ptyID");
}

/// Upstream: persistent-pty.test.ts:140 — rename/resize independently,
/// shell-set title, clearing title falls back, unknown id -> 404.
/// Round 11 real body over `persistent_update`: title and size patches
/// apply independently (each leaves the other untouched, visible via
/// GET and snapshot `info`); `title: null` clears `userTitle` so the
/// effective title falls back to the create title; malformed size /
/// non-string title -> 400; unknown id -> 404 `PtyNotFoundError`.
/// Divergence: a shell-set title (OSC/title-from-output upstream) is
/// not captured — hub children spawn with null output — so only the
/// API-set title paths are asserted.
#[test]
fn persistent_pty_renames_and_resizes_independently() {
    let server = start_server();
    let dir = server.directory.display().to_string();
    let (id, _body, _list_path) = create_persistent_pty(server.port, &dir);
    let path = format!("{PERSISTENT_PTY_COLLECTION}/{id}");

    // Rename only: size stays at the create size (80x24).
    let (status, body) = http_put(server.port, &path, "{\"title\":\"renamed-A\"}");
    assert_eq!(status, 200, "PUT {path} rename body: {body}");
    assert_contains(&body, "\"title\":\"renamed-A\"", "rename sets effective title");
    assert_contains(&body, "\"userTitle\":\"renamed-A\"", "rename sets userTitle");
    assert_contains(&body, "\"cols\":80", "rename leaves cols unchanged");
    assert_contains(&body, "\"rows\":24", "rename leaves rows unchanged");

    // Resize only: the rename survives.
    let (status, body) = http_put(server.port, &path, "{\"size\":{\"cols\":120,\"rows\":40}}");
    assert_eq!(status, 200, "PUT {path} resize body: {body}");
    assert_contains(&body, "\"title\":\"renamed-A\"", "resize leaves title unchanged");
    assert_contains(&body, "\"cols\":120", "resize sets cols");
    assert_contains(&body, "\"rows\":40", "resize sets rows");

    // Clear the user title: effective title falls back to create title.
    let (status, body) = http_put(server.port, &path, "{\"title\":null}");
    assert_eq!(status, 200, "PUT {path} clear title body: {body}");
    assert_contains(&body, "\"userTitle\":null", "clearing title nulls userTitle");
    assert_contains(&body, "\"title\":\"term\"", "clearing title falls back to create title");
    assert_contains(&body, "\"cols\":120", "clearing title leaves size unchanged");

    // Resize again without a title: fallback title persists.
    let (status, body) = http_put(server.port, &path, "{\"size\":{\"cols\":90,\"rows\":30}}");
    assert_eq!(status, 200, "PUT {path} second resize body: {body}");
    assert_contains(&body, "\"title\":\"term\"", "second resize leaves fallback title");
    assert_contains(&body, "\"cols\":90", "second resize cols");

    // Malformed patches -> 400.
    let (status, body) = http_put(server.port, &path, "{\"size\":{\"cols\":0,\"rows\":10}}");
    assert_eq!(status, 400, "PUT {path} zero-col size body: {body}");
    let (status, body) = http_put(server.port, &path, "{\"title\":123}");
    assert_eq!(status, 400, "PUT {path} non-string title body: {body}");

    // Unknown id -> 404 PtyNotFoundError.
    let missing = format!("{PERSISTENT_PTY_COLLECTION}/pty_doesnotexist");
    let (status, body) = http_put(server.port, &missing, "{\"title\":\"x\",\"size\":{\"cols\":10,\"rows\":10}}");
    assert_eq!(status, 404, "PUT {missing} body: {body}");
    assert_contains(&body, "\"_tag\":\"PtyNotFoundError\"", "update-unknown _tag");
    assert_contains(&body, "\"ptyID\":\"pty_doesnotexist\"", "update-unknown ptyID");

    // Final state is reflected by GET and by snapshot.info.
    let (status, body) = http_get(server.port, &path);
    assert_eq!(status, 200, "GET {path} final body: {body}");
    assert_contains(&body, "\"title\":\"term\"", "final GET title");
    assert_contains(&body, "\"cols\":90", "final GET cols");
    let snapshot_path = format!("{path}/snapshot");
    let (status, body) = http_get(server.port, &snapshot_path);
    assert_eq!(status, 200, "GET {snapshot_path} body: {body}");
    let info_pos = body.find("\"info\":{").unwrap_or_else(|| panic!("snapshot info object: {body}"));
    assert_contains(&body[info_pos..], "\"cols\":90", "snapshot info cols after resize");
    assert_contains(&body[info_pos..], "\"title\":\"term\"", "snapshot info title after clear");
}

/// Upstream: persistent-pty.test.ts:215 — rename without a feature check
/// against a fake daemon, unknown terminal -> 404. Round 11 real body:
/// upstream's fake-daemon feature gate is an internal harness seam;
/// over HTTP the equivalent is that a plain PUT rename needs no
/// feature header/flag and no daemon (there is none — `persistent_handoff`
/// is a null stub), while an unknown terminal is hidden everywhere:
/// GET and PUT both 404 `PtyNotFoundError`, it never appears in the
/// list, and the real terminal's rename is unaffected.
#[test]
fn persistent_pty_renames_without_feature_check_and_hides_unknown() {
    let server = start_server();
    let dir = server.directory.display().to_string();
    let (id, _body, list_path) = create_persistent_pty(server.port, &dir);

    // Plain rename: no special header, feature flag, or daemon call.
    let path = format!("{PERSISTENT_PTY_COLLECTION}/{id}");
    let (status, body) = http_put(server.port, &path, "{\"title\":\"no-feature-rename\"}");
    assert_eq!(status, 200, "PUT {path} plain rename body: {body}");
    assert_contains(&body, "\"userTitle\":\"no-feature-rename\"", "plain rename userTitle");

    // Unknown terminal is hidden: GET/PUT 404, absent from the list.
    let missing = format!("{PERSISTENT_PTY_COLLECTION}/pty_doesnotexist");
    let (status, body) = http_get(server.port, &missing);
    assert_eq!(status, 404, "GET {missing} body: {body}");
    assert_contains(&body, "\"_tag\":\"PtyNotFoundError\"", "get-unknown _tag");
    assert_contains(&body, "\"ptyID\":\"pty_doesnotexist\"", "get-unknown ptyID");
    let (status, body) = http_put(server.port, &missing, "{\"title\":\"ghost\"}");
    assert_eq!(status, 404, "PUT {missing} body: {body}");
    assert_contains(&body, "\"_tag\":\"PtyNotFoundError\"", "put-unknown _tag");

    let (status, body) = http_get(server.port, &list_path);
    assert_eq!(status, 200, "GET {list_path} body: {body}");
    assert!(
        !body.contains("pty_doesnotexist"),
        "unknown terminal never appears in the list: {body}"
    );
    assert_contains(&body, &format!("\"id\":\"{id}\""), "list still contains the real terminal");

    // The hidden-terminal attempts did not disturb the real rename.
    let (status, body) = http_get(server.port, &path);
    assert_eq!(status, 200, "GET {path} after unknown attempts body: {body}");
    assert_contains(&body, "\"title\":\"no-feature-rename\"", "real terminal rename intact");
}

/// Upstream: persistent-pty.test.ts:269 — missing / non-directory cwd is
/// rejected without starting a shell. Round 11 real body:
/// `persistent_create_impl` validates `cwd is_dir` before any spawn,
/// answering 400 `InvalidRequestError` (`kind: invalid_cwd`,
/// `field: cwd`); the persistent list is byte-identical afterwards
/// (nothing was started or registered), and a valid cwd still creates.
#[test]
fn persistent_pty_rejects_missing_or_non_directory_cwd() {
    let server = start_server();
    let dir = server.directory.display().to_string();

    let (status, before) = http_get(server.port, PERSISTENT_PTY_COLLECTION);
    assert_eq!(status, 200, "GET {PERSISTENT_PTY_COLLECTION} before body: {before}");

    let missing = format!("{dir}/no-such-dir-xyz");
    let cases: Vec<String> = vec![
        format!(
            "{{\"command\":\"/bin/sh\",\"args\":[],\"cwd\":\"{missing}\",\"sessionID\":\"{PERSISTENT_PTY_SESSION_ID}\",\"title\":\"term\",\"env\":{{}}}}"
        ),
        "{\"command\":\"/bin/sh\",\"args\":[],\"cwd\":\"no-such-relative-dir-xyz\",\"title\":\"term\",\"env\":{}}".to_string(),
    ];
    for payload in &cases {
        let (status, body) = http_post(server.port, PERSISTENT_PTY_COLLECTION, payload);
        assert_eq!(status, 400, "POST {PERSISTENT_PTY_COLLECTION} bad cwd {payload} body: {body}");
        assert_contains(&body, "\"_tag\":\"InvalidRequestError\"", "bad-cwd _tag");
        assert_contains(&body, "\"kind\":\"invalid_cwd\"", "bad-cwd kind");
        assert_contains(&body, "\"field\":\"cwd\"", "bad-cwd field");
        assert_contains(&body, "cwd is not a directory", "bad-cwd message");
    }

    // A regular file as cwd is likewise not a directory.
    let file_cwd = std::env::temp_dir().join(format!("opencode-rust-official-pty-file-cwd-{}", unique_suffix()));
    std::fs::write(&file_cwd, b"x").expect("write file-cwd fixture");
    let payload = format!(
        "{{\"command\":\"/bin/sh\",\"args\":[],\"cwd\":\"{}\",\"title\":\"term\",\"env\":{{}}}}",
        file_cwd.display()
    );
    let (status, body) = http_post(server.port, PERSISTENT_PTY_COLLECTION, &payload);
    let _ = std::fs::remove_file(&file_cwd);
    assert_eq!(status, 400, "POST {PERSISTENT_PTY_COLLECTION} file cwd body: {body}");
    assert_contains(&body, "\"kind\":\"invalid_cwd\"", "file-cwd kind");

    // Nothing was started or registered by the rejected creates.
    let (status, after) = http_get(server.port, PERSISTENT_PTY_COLLECTION);
    assert_eq!(status, 200, "GET {PERSISTENT_PTY_COLLECTION} after body: {after}");
    assert_eq!(after, before, "persistent list unchanged by rejected creates");

    // Control: a valid directory cwd still creates normally.
    let (id, _body, _list_path) = create_persistent_pty(server.port, &dir);
    assert!(id.starts_with("pty_"), "valid cwd create id prefix: {id}");
}

/// Upstream: persistent-pty.test.ts:318 — two persistent terminals for one
/// session through the client API. Round 11 real body via the spec
/// session route (`POST /api/experimental/session/{sessionID}/terminal`,
/// session taken from the path): both terminals are created with
/// distinct ids, listed under that session, individually GET-able,
/// and deleting one leaves the other listed and readable.
#[test]
fn persistent_pty_creates_two_terminals_for_one_session() {
    let server = start_server();
    let dir = server.directory.display().to_string();
    let session = "ses_round11twoterm";
    let collection = format!("/api/experimental/session/{session}/terminal");
    let payload = persistent_pty_create_body(&dir);

    let mut ids: Vec<String> = Vec::new();
    for _ in 0..2 {
        let (status, body) = http_post(server.port, &collection, &payload);
        assert_eq!(status, 200, "POST {collection} body: {body}");
        let id = extract_field(&body, "id");
        assert!(id.starts_with("pty_"), "persistent pty id prefix: {id}");
        assert_contains(
            &body,
            &format!("\"sessionID\":\"{session}\""),
            "created terminal carries the path sessionID",
        );
        ids.push(id);
    }
    assert_ne!(ids[0], ids[1], "two terminals for one session have distinct ids");

    // Session list contains both; each is GET-able by id.
    let (status, body) = http_get(server.port, &collection);
    assert_eq!(status, 200, "GET {collection} body: {body}");
    for id in &ids {
        assert_contains(&body, &format!("\"id\":\"{id}\""), "session list contains created id");
    }
    for id in &ids {
        let path = format!("{PERSISTENT_PTY_COLLECTION}/{id}");
        let (status, body) = http_get(server.port, &path);
        assert_eq!(status, 200, "GET {path} body: {body}");
        assert_contains(&body, &format!("\"sessionID\":\"{session}\""), "get-by-id sessionID");
    }

    // Deleting the first leaves the second listed and readable.
    let first_path = format!("{PERSISTENT_PTY_COLLECTION}/{}", ids[0]);
    let (status, body) = http_delete(server.port, &first_path);
    assert_eq!(status, 204, "DELETE {first_path} body: {body}");
    let (status, body) = http_get(server.port, &collection);
    assert_eq!(status, 200, "GET {collection} after delete body: {body}");
    assert!(!body.contains(&ids[0]), "deleted terminal leaves the session list: {body}");
    assert_contains(&body, &format!("\"id\":\"{}\"", ids[1]), "surviving terminal remains listed");
    let second_path = format!("{PERSISTENT_PTY_COLLECTION}/{}", ids[1]);
    let (status, body) = http_get(server.port, &second_path);
    assert_eq!(status, 200, "GET {second_path} after sibling delete body: {body}");
}

/// Upstream: persistent-pty.test.ts:490 — servers sharing a database are
/// isolated; terminals survive only through explicit restart handoff.
/// Structural: registrations live in the in-process `PERSISTENT_PTYS`
/// static (nothing is persisted to the shared DB) and `persistent_handoff`
/// is a null stub with no daemon, so there is no restart-preservation
/// mechanism — positive or negative — to exercise across servers.
#[test]
fn persistent_pty_isolates_servers_and_preserves_only_via_explicit_handoff_active() {
    let suffix = unique_suffix();
    let directory = std::env::temp_dir().join(format!("opencode-rust-official-pty-{suffix}"));
    let db_path = std::env::temp_dir().join(format!("opencode-rust-official-pty-{suffix}.db"));
    let id = {
        let s1 = start_server_with_db(directory.clone(), db_path.clone());
        let (status, body) = http_post(s1.port, "/api/experimental/persistent-pty", "{}");
        assert_eq!(status, 200, "create persistent pty body: {body}");
        let id = extract_pty_id(&body);
        let (status, list) = http_get(s1.port, "/api/experimental/persistent-pty");
        assert_eq!(status, 200, "list body: {list}");
        assert!(list.contains(&id), "own list contains id: {list}");
        id
    };
    // Second server over the same DB: isolated until explicit handoff.
    let s2 = start_server_with_db(directory.clone(), db_path.clone());
    let (status, list) = http_get(s2.port, "/api/experimental/persistent-pty");
    assert_eq!(status, 200, "second list body: {list}");
    assert!(!list.contains(&id), "second server isolated before handoff: {list}");
    let (status, _body) = http_post(s2.port, "/api/experimental/persistent-pty/handoff", "{}");
    assert_eq!(status, 200, "handoff body: {_body}");
    let (status, list) = http_get(s2.port, "/api/experimental/persistent-pty");
    assert!(list.contains(&id), "after handoff second server sees pty: {list}");
}

#[test]
fn persistent_pty_boots_fresh_when_handed_off_registration_gone_active() {
    let suffix = unique_suffix();
    let directory = std::env::temp_dir().join(format!("opencode-rust-official-pty-{suffix}"));
    let db_path = std::env::temp_dir().join(format!("opencode-rust-official-pty-{suffix}.db"));
    let id = {
        let s1 = start_server_with_db(directory.clone(), db_path.clone());
        let (status, body) = http_post(s1.port, "/api/experimental/persistent-pty", "{}");
        assert_eq!(status, 200, "create body: {body}");
        extract_pty_id(&body)
    };
    {
        let s2 = start_server_with_db(directory.clone(), db_path.clone());
        let (status, _b) = http_post(s2.port, "/api/experimental/persistent-pty/handoff", "{}");
        assert_eq!(status, 200, "handoff body: {_b}");
        let (status, list) = http_get(s2.port, "/api/experimental/persistent-pty");
        assert!(list.contains(&id), "imported after handoff: {list}");
        let (status, _b) = http_request("DELETE", s2.port, &format!("/api/experimental/persistent-pty/{id}"), None);
        assert_eq!(status, 204, "delete body: {_b}");
    }
    // Registration row deleted: a fresh boot + handoff transfers nothing.
    let s3 = start_server_with_db(directory, db_path);
    let (status, _b) = http_post(s3.port, "/api/experimental/persistent-pty/handoff", "{}");
    assert_eq!(status, 200, "handoff2 body: {_b}");
    let (status, list) = http_get(s3.port, "/api/experimental/persistent-pty");
    assert_eq!(status, 200, "list3 body: {list}");
    assert!(!list.contains(&id), "boots fresh, gone registration not resurrected: {list}");
}

#[test]
fn handoff_marks_in_flight_and_runs_hook_when_no_daemon_answers() {
    let server = start_server();
    let dir = server.directory.display().to_string();
    let (id, _body, _list_path) = create_persistent_pty(server.port, &dir);
    let path = format!("{PERSISTENT_PTY_COLLECTION}/{id}");

    let (status, body) = http_get(server.port, &path);
    assert_eq!(status, 200, "GET {path} before handoff body: {body}");
    assert_contains(&body, "\"handoffInFlight\":false", "signal inactive before handoff");

    let handoff_path = format!("{PERSISTENT_PTY_COLLECTION}/handoff");
    let (status, body) = http_post(server.port, &handoff_path, "{}");
    assert_eq!(status, 200, "POST {handoff_path} (no daemon) body: {body}");
    assert_contains(&body, "\"handoff\":null", "no-daemon handoff answers null");
    assert_contains(&body, "\"handoffInFlight\":true", "handoff response signal active");
    assert_contains(&body, "\"in_flight\":true", "handoff response in_flight alias");
    assert_contains(&body, "\"savedScripts\":[]", "no Code Mode scripts saved here");
    assert_contains(&body, "\"handoffRuns\":1", "first actual handoff run");

    let (status, body) = http_get(server.port, &path);
    assert_eq!(status, 200, "GET {path} after handoff body: {body}");
    assert_contains(&body, "\"handoffInFlight\":true", "info signal active after handoff");

    let snapshot_path = format!("{path}/snapshot");
    let (status, body) = http_get(server.port, &snapshot_path);
    assert_eq!(status, 200, "GET {snapshot_path} body: {body}");
    let info_pos = body.find("\"info\":{").unwrap_or_else(|| panic!("snapshot info object: {body}"));
    assert_contains(&body[info_pos..], "\"handoffInFlight\":true", "snapshot.info signal active");
}

/// Upstream: persistent-pty-handoff.test.ts:45 — daemon failure clears the
/// signal and a retry may succeed. Round-13 adapted body: with no daemon
/// there is no failure to inject (upstream's no-daemon path is the
/// `{handoff: null}` success above), so the clear is exercised through
/// shutdown — upstream's failure path and `endpoint.shutdown` run the
/// same `reset`. Assertions map to upstream's: signal active after run 1,
/// cleared by reset (visible on a fresh terminal's Info), then a retry
/// re-runs (`handoffRuns` 1 -> 2, upstream `calls == 2`) and the signal
/// is active again. Divergence: the first-call daemon failure itself,
/// and a non-null handoff object on retry, are not producible here.
#[test]
fn handoff_clears_signal_and_allows_retry_on_daemon_failure() {
    let server = start_server();
    let dir = server.directory.display().to_string();
    let (_id, _body, _list_path) = create_persistent_pty(server.port, &dir);
    let handoff_path = format!("{PERSISTENT_PTY_COLLECTION}/handoff");

    let (status, body) = http_post(server.port, &handoff_path, "{}");
    assert_eq!(status, 200, "POST {handoff_path} first body: {body}");
    assert_contains(&body, "\"handoffInFlight\":true", "signal active after first handoff");
    assert_contains(&body, "\"handoffRuns\":1", "first run counted");

    let shutdown_path = format!("{PERSISTENT_PTY_COLLECTION}/shutdown");
    let (status, body) = http_post(server.port, &shutdown_path, "{}");
    assert_eq!(status, 204, "POST {shutdown_path} (reset) body: {body}");

    let (second_id, _body, _list_path) = create_persistent_pty(server.port, &dir);
    let second_path = format!("{PERSISTENT_PTY_COLLECTION}/{second_id}");
    let (status, body) = http_get(server.port, &second_path);
    assert_eq!(status, 200, "GET {second_path} after reset body: {body}");
    assert_contains(&body, "\"handoffInFlight\":false", "signal cleared by reset");
    assert_contains(&body, "\"handoffDiscards\":1", "reset discard step ran once");

    let (status, body) = http_post(server.port, &handoff_path, "{}");
    assert_eq!(status, 200, "POST {handoff_path} retry body: {body}");
    assert_contains(&body, "\"handoff\":null", "retry answers (null: still no daemon)");
    assert_contains(&body, "\"handoffRuns\":2", "retry re-ran the handoff");
    assert_contains(&body, "\"handoffInFlight\":true", "signal active after retry");
}

/// Upstream: persistent-pty-handoff.test.ts:63 — signal cleared before the
/// scripts saved by a failed handoff are discarded. Round-13 adapted
/// body: the ordering itself (signal already false while discard runs)
/// is code-level in `handoff_reset_locked` and not wire-provable, and
/// no daemon failure can be injected here; what is wire-visible is the
/// reset end-state — `savedScripts` listed empty in Info and
/// snapshot.info, signal cleared, and the discard step counted exactly
/// once. Shutdown drives the same upstream `reset` the failure path
/// uses. Divergence: upstream's `["prepare", "discard"]` order log and
/// `activeWhileDiscarding == [false]` are internal-harness assertions.
#[test]
fn handoff_clears_signal_before_discarding_failed_scripts() {
    let server = start_server();
    let dir = server.directory.display().to_string();
    let (id, _body, _list_path) = create_persistent_pty(server.port, &dir);
    let path = format!("{PERSISTENT_PTY_COLLECTION}/{id}");
    let handoff_path = format!("{PERSISTENT_PTY_COLLECTION}/handoff");

    let (status, body) = http_post(server.port, &handoff_path, "{}");
    assert_eq!(status, 200, "POST {handoff_path} body: {body}");
    assert_contains(&body, "\"handoffInFlight\":true", "signal active before reset");
    assert_contains(&body, "\"savedScripts\":[]", "saved scripts list (empty: no Code Mode store)");
    assert_contains(&body, "\"handoffDiscards\":0", "no discard before reset");

    let snapshot_path = format!("{path}/snapshot");
    let (status, body) = http_get(server.port, &snapshot_path);
    assert_eq!(status, 200, "GET {snapshot_path} before reset body: {body}");
    let info_pos = body.find("\"info\":{").unwrap_or_else(|| panic!("snapshot info object: {body}"));
    assert_contains(&body[info_pos..], "\"savedScripts\":[]", "snapshot.info saved scripts list");
    assert_contains(&body[info_pos..], "\"handoffDiscards\":0", "snapshot.info discards before reset");

    let shutdown_path = format!("{PERSISTENT_PTY_COLLECTION}/shutdown");
    let (status, body) = http_post(server.port, &shutdown_path, "{}");
    assert_eq!(status, 204, "POST {shutdown_path} (reset) body: {body}");

    let (second_id, _body, _list_path) = create_persistent_pty(server.port, &dir);
    let second_path = format!("{PERSISTENT_PTY_COLLECTION}/{second_id}");
    let (status, body) = http_get(server.port, &second_path);
    assert_eq!(status, 200, "GET {second_path} after reset body: {body}");
    assert_contains(&body, "\"handoffInFlight\":false", "signal cleared by reset");
    assert_contains(&body, "\"savedScripts\":[]", "saved scripts discarded/empty after reset");
    assert_contains(&body, "\"handoffDiscards\":1", "discard step ran exactly once");
}

/// Upstream: persistent-pty-handoff.test.ts:90 — scripts saved by a
/// successful handoff are kept. Round-13 adapted body: the no-daemon
/// POST is a successful handoff upstream (`{handoff: null}`), so no
/// discard runs — wire-visible as `handoffDiscards: 0` and the signal
/// staying active in the response, Info, and snapshot.info.
/// Divergence: this server has no Code Mode saved-script store, so
/// there are no scripts to keep (`savedScripts` is honestly empty);
/// upstream's non-null handoff object is not fabricated.
#[test]
fn handoff_keeps_scripts_saved_by_successful_handoff() {
    let server = start_server();
    let dir = server.directory.display().to_string();
    let (id, _body, _list_path) = create_persistent_pty(server.port, &dir);
    let path = format!("{PERSISTENT_PTY_COLLECTION}/{id}");
    let handoff_path = format!("{PERSISTENT_PTY_COLLECTION}/handoff");

    let (status, body) = http_post(server.port, &handoff_path, "{}");
    assert_eq!(status, 200, "POST {handoff_path} body: {body}");
    assert_contains(&body, "\"handoff\":null", "successful (no-daemon) handoff result");
    assert_contains(&body, "\"handoffInFlight\":true", "signal active after success");
    assert_contains(&body, "\"handoffDiscards\":0", "nothing discarded on success");
    assert_contains(&body, "\"savedScripts\":[]", "saved scripts list kept (empty here)");

    let (status, body) = http_get(server.port, &path);
    assert_eq!(status, 200, "GET {path} after success body: {body}");
    assert_contains(&body, "\"handoffDiscards\":0", "info discards still zero after success");
    assert_contains(&body, "\"handoffInFlight\":true", "info signal still active");

    let snapshot_path = format!("{path}/snapshot");
    let (status, body) = http_get(server.port, &snapshot_path);
    assert_eq!(status, 200, "GET {snapshot_path} body: {body}");
    let info_pos = body.find("\"info\":{").unwrap_or_else(|| panic!("snapshot info object: {body}"));
    assert_contains(&body[info_pos..], "\"handoffDiscards\":0", "snapshot.info discards kept at zero");
    assert_contains(&body[info_pos..], "\"savedScripts\":[]", "snapshot.info saved scripts kept");
}

/// Upstream: persistent-pty-handoff.test.ts:105 — explicit timeout caps a
/// hanging daemon handoff and clears the signal. Adapted body: the
/// simulated prepare delay (`OPENCODE_RUST_HANDOFF_PREPARE_DELAY_MS`)
/// stands in for the hanging daemon and the env timeout is the explicit
/// cap. Upstream pins the rejection message ("process daemon handoff
/// preparation timed out", factory persistent-pty-handoff.ts:60) and
/// the cleared signal in-process; the HTTP status is
/// not pinned upstream, so the spec's 503 `ServiceUnavailableError`
/// shape for this op is asserted here.
#[test]
fn handoff_caps_slow_daemon_and_clears_signal_on_timeout() {
    let server = start_server_with_handoff_env("5000", Some("100"));
    let dir = server.directory.display().to_string();
    let (id, _body, _list_path) = create_persistent_pty(server.port, &dir);
    let handoff_path = format!("{PERSISTENT_PTY_COLLECTION}/handoff");

    let started = Instant::now();
    let (status, body) = http_post(server.port, &handoff_path, "{}");
    let elapsed = started.elapsed();
    assert_eq!(status, 503, "POST {handoff_path} (capped) body: {body}");
    assert_contains(&body, "\"_tag\":\"ServiceUnavailableError\"", "timeout error _tag");
    assert_contains(
        &body,
        "\"message\":\"process daemon handoff preparation timed out\"",
        "timeout error message (upstream :105, factory :60)",
    );
    assert!(
        !body.contains("\"message\":\"handoff preparation timed out\""),
        "timeout message must be the upstream exact string, not the shortened form: {body}"
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "explicit cap must cut the 5s simulated hang short, elapsed {elapsed:?}, body: {body}"
    );

    let path = format!("{PERSISTENT_PTY_COLLECTION}/{id}");
    let (status, body) = http_get(server.port, &path);
    assert_eq!(status, 200, "GET {path} after timeout body: {body}");
    assert_contains(&body, "\"handoffInFlight\":false", "signal cleared on timeout");
    assert_contains(&body, "\"handoffDiscards\":1", "failure-path reset discarded once");
    assert_contains(&body, "\"handoffRuns\":1", "capped run counted once");
    assert_contains(&body, "\"savedScripts\":[]", "saved scripts empty after reset");
}

/// Upstream: persistent-pty-handoff.test.ts:120 — `timeout: null` leaves a
/// slow daemon handoff uncapped when no Code Mode budget applies.
/// Adapted body: absent `OPENCODE_RUST_HANDOFF_TIMEOUT_MS` is the
/// `timeout: null` leg, so the simulated slow prepare runs to
/// completion — success after the full delay, signal active, nothing
/// discarded.
#[test]
fn handoff_leaves_slow_daemon_uncapped_without_code_mode_budget() {
    let server = start_server_with_handoff_env("800", None);
    let dir = server.directory.display().to_string();
    let (id, _body, _list_path) = create_persistent_pty(server.port, &dir);
    let handoff_path = format!("{PERSISTENT_PTY_COLLECTION}/handoff");

    let started = Instant::now();
    let (status, body) = http_post(server.port, &handoff_path, "{}");
    let elapsed = started.elapsed();
    assert_eq!(status, 200, "POST {handoff_path} (uncapped) body: {body}");
    assert_contains(&body, "\"handoff\":null", "uncapped slow handoff completes (no daemon)");
    assert_contains(&body, "\"handoffInFlight\":true", "signal active after uncapped success");
    assert_contains(&body, "\"handoffDiscards\":0", "nothing discarded on uncapped success");
    assert!(
        elapsed >= Duration::from_millis(700),
        "uncapped handoff must wait out the 800ms simulated hang, elapsed {elapsed:?}, body: {body}"
    );

    let path = format!("{PERSISTENT_PTY_COLLECTION}/{id}");
    let (status, body) = http_get(server.port, &path);
    assert_eq!(status, 200, "GET {path} after uncapped handoff body: {body}");
    assert_contains(&body, "\"handoffInFlight\":true", "info signal still active");
    assert_contains(&body, "\"handoffDiscards\":0", "info discards still zero");
}

/// Upstream: persistent-pty-handoff.test.ts:138 — no prepared scripts means
/// no cap, even past the default budget. Adapted body: this server has
/// no Code Mode store, so `savedScripts` is always empty (the
/// no-scripts leg), and the absent env timeout means no cap is applied
/// by default — the slow prepare completes uncapped. Divergence: the
/// upstream default-budget-vs-no-scripts distinction collapses here,
/// since no default cap exists without a scripts signal (the default
/// cap with scripts, :157, stays ignored).
#[test]
fn handoff_leaves_slow_daemon_uncapped_when_no_scripts_prepared() {
    let server = start_server_with_handoff_env("800", None);
    let dir = server.directory.display().to_string();
    let (id, _body, _list_path) = create_persistent_pty(server.port, &dir);
    let handoff_path = format!("{PERSISTENT_PTY_COLLECTION}/handoff");

    let started = Instant::now();
    let (status, body) = http_post(server.port, &handoff_path, "{}");
    let elapsed = started.elapsed();
    assert_eq!(status, 200, "POST {handoff_path} (no scripts, uncapped) body: {body}");
    assert_contains(&body, "\"handoff\":null", "no-scripts slow handoff completes uncapped");
    assert_contains(&body, "\"savedScripts\":[]", "no scripts prepared (no Code Mode store)");
    assert_contains(&body, "\"handoffInFlight\":true", "signal active after uncapped success");
    assert_contains(&body, "\"handoffDiscards\":0", "nothing discarded on uncapped success");
    assert!(
        elapsed >= Duration::from_millis(700),
        "no-scripts handoff must not be capped by any default budget, elapsed {elapsed:?}, body: {body}"
    );

    let path = format!("{PERSISTENT_PTY_COLLECTION}/{id}");
    let (status, body) = http_get(server.port, &path);
    assert_eq!(status, 200, "GET {path} after no-scripts handoff body: {body}");
    assert_contains(&body, "\"handoffInFlight\":true", "info signal still active");
    assert_contains(&body, "\"savedScripts\":[]", "info saved scripts still empty");
}

/// Upstream: persistent-pty-handoff.test.ts:157 — the default cap applies
/// once Code Mode prepared scripts. Round-17 real body: `prepare` is
/// simulated with `OPENCODE_RUST_HANDOFF_PREPARED_SCRIPTS=1` (nonzero =
/// scripts saved) and the hanging daemon with a 5 s prepare delay; with no
/// explicit `OPENCODE_RUST_HANDOFF_TIMEOUT_MS`, the handler applies
/// upstream's 1 s `PTY_TIMEOUT` default, so the run fails 503 with the
/// pinned message and clears the signal via the failure-path reset.
#[test]
fn handoff_caps_by_default_when_code_mode_prepared_scripts() {
    let serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let suffix = unique_suffix();
    let directory = std::env::temp_dir().join(format!("opencode-rust-official-pty-{suffix}"));
    std::fs::create_dir_all(&directory).expect("create temp directory for official-pty server");
    let db_path = std::env::temp_dir().join(format!("opencode-rust-official-pty-{suffix}.db"));
    let child = Command::new(env!("CARGO_BIN_EXE_opencode-rust"))
        .env("OPENCODE_RUST_PORT", PORT.to_string())
        .env("OPENCODE_RUST_HOST", HOST)
        .env("OPENCODE_RUST_DB", &db_path)
        .env("OPENCODE_RUST_DIRECTORY", &directory)
        .env("OPENCODE_RUST_HANDOFF_PREPARE_DELAY_MS", "5000")
        .env("OPENCODE_RUST_HANDOFF_PREPARED_SCRIPTS", "1")
        .env_remove("OPENCODE_RUST_HANDOFF_TIMEOUT_MS")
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
        keep_db: false,
        _serial: serial,
    };
    server.wait_until_ready();
    let dir = server.directory.display().to_string();
    let (id, _body, _list_path) = create_persistent_pty(server.port, &dir);
    let handoff_path = format!("{PERSISTENT_PTY_COLLECTION}/handoff");

    let started = Instant::now();
    let (status, body) = http_post(server.port, &handoff_path, "{}");
    let elapsed = started.elapsed();
    assert_eq!(status, 503, "POST {handoff_path} (default cap) body: {body}");
    assert_contains(&body, "\"_tag\":\"ServiceUnavailableError\"", "default-cap timeout error _tag");
    assert_contains(
        &body,
        "\"message\":\"process daemon handoff preparation timed out\"",
        "default-cap timeout message (upstream :157, factory :60)",
    );
    assert!(
        !body.contains("\"message\":\"handoff preparation timed out\""),
        "timeout message must be the upstream exact string, not the shortened form: {body}"
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "1s default cap must cut the 5s simulated hang short, elapsed {elapsed:?}, body: {body}"
    );

    let path = format!("{PERSISTENT_PTY_COLLECTION}/{id}");
    let (status, body) = http_get(server.port, &path);
    assert_eq!(status, 200, "GET {path} after default-cap timeout body: {body}");
    assert_contains(&body, "\"handoffInFlight\":false", "signal cleared on default-cap timeout");
    assert_contains(&body, "\"handoffDiscards\":1", "failure-path reset discarded once");
    assert_contains(&body, "\"handoffRuns\":1", "default-capped run counted once");
    assert_contains(&body, "\"savedScripts\":[]", "saved scripts empty after reset");
}

/// Upstream: persistent-pty-handoff.test.ts:170 — concurrent requests are
/// single-flighted (daemon called once). Round-13 adapted body: the
/// completed run is cached (`cachedInvalidateWithTTL`), so a second POST
/// returns the same `{handoff: null}` without re-running — wire-visible
/// as `handoffRuns` staying 1 across two requests (upstream `calls == 1`)
/// with the signal active. Divergence: this leg is serial (post-completion
/// cache); genuinely concurrent in-flight joining is driven by
/// `handoff_single_flights_truly_concurrent_requests` below, and the
/// daemon-call count maps to the local run counter.
#[test]
fn handoff_single_flights_concurrent_requests() {
    let server = start_server();
    let dir = server.directory.display().to_string();
    let (id, _body, _list_path) = create_persistent_pty(server.port, &dir);
    let handoff_path = format!("{PERSISTENT_PTY_COLLECTION}/handoff");

    let (status, body) = http_post(server.port, &handoff_path, "{}");
    assert_eq!(status, 200, "POST {handoff_path} first body: {body}");
    assert_contains(&body, "\"handoff\":null", "first handoff result");
    assert_contains(&body, "\"handoffRuns\":1", "first request ran once");

    let (status, body) = http_post(server.port, &handoff_path, "{}");
    assert_eq!(status, 200, "POST {handoff_path} second body: {body}");
    assert_contains(&body, "\"handoff\":null", "second handoff shares the result");
    assert_contains(&body, "\"handoffRuns\":1", "second request served from cache, not re-run");
    assert_contains(&body, "\"handoffInFlight\":true", "signal active");

    let path = format!("{PERSISTENT_PTY_COLLECTION}/{id}");
    let (status, body) = http_get(server.port, &path);
    assert_eq!(status, 200, "GET {path} body: {body}");
    assert_contains(&body, "\"handoffRuns\":1", "info run counter still one");
}

/// Upstream: persistent-pty-handoff.test.ts:170 — concurrent requests are
/// single-flighted (`Deferred`-gated daemon, `calls == 1`). Round-32 real
/// body: both POSTs are genuinely in flight at once against a 1.5 s
/// simulated prepare (no cap), so the second caller must join the first
/// run and wait for its outcome — wire-visible as both elapsed times
/// covering the full delay (the old mark-cached-before-run shape answered
/// the follower instantly), both bodies sharing `handoffRuns: 1`, and
/// the signal active. Divergence: daemon-call count maps to the local
/// run counter; upstream's non-null handoff object is not fabricated.
#[test]
fn handoff_single_flights_truly_concurrent_requests() {
    let server = start_server_with_handoff_env("1500", None);
    let dir = server.directory.display().to_string();
    let (id, _body, _list_path) = create_persistent_pty(server.port, &dir);
    let handoff_path = format!("{PERSISTENT_PTY_COLLECTION}/handoff");

    let port = server.port;
    let first_path = handoff_path.clone();
    let first = std::thread::spawn(move || {
        let started = Instant::now();
        let (status, body) = http_post(port, &first_path, "{}");
        (started.elapsed(), status, body)
    });
    let second_path = handoff_path.clone();
    let second = std::thread::spawn(move || {
        let started = Instant::now();
        let (status, body) = http_post(port, &second_path, "{}");
        (started.elapsed(), status, body)
    });
    let (elapsed1, status1, body1) = first.join().expect("first concurrent handoff thread");
    let (elapsed2, status2, body2) = second.join().expect("second concurrent handoff thread");

    assert_eq!(status1, 200, "first concurrent POST {handoff_path} body: {body1}");
    assert_eq!(status2, 200, "second concurrent POST {handoff_path} body: {body2}");
    for (elapsed, body) in [(&elapsed1, &body1), (&elapsed2, &body2)] {
        assert_contains(body, "\"handoff\":null", "concurrent handoff result shared");
        assert_contains(body, "\"handoffRuns\":1", "one shared run for both concurrent callers");
        assert_contains(body, "\"handoffInFlight\":true", "signal active after shared run");
        assert!(
            *elapsed >= Duration::from_millis(1200) && *elapsed < Duration::from_secs(5),
            "concurrent caller must wait out the in-flight run, elapsed {elapsed:?}, body: {body}"
        );
    }

    let path = format!("{PERSISTENT_PTY_COLLECTION}/{id}");
    let (status, body) = http_get(server.port, &path);
    assert_eq!(status, 200, "GET {path} body: {body}");
    assert_contains(&body, "\"handoffRuns\":1", "info run counter still one after concurrent run");
}

/// Upstream: persistent-pty-handoff.test.ts:105/157 + :170 — a timed-out
/// shared run fails every concurrent caller with the upstream exact
/// message, and the failure-path reset runs once. Round-32 real body:
/// two genuinely concurrent POSTs against a 5 s simulated prepare capped
/// at 1.5 s; the follower joins the in-flight run instead of receiving
/// the old premature cached success, so both answer 503 after the cap
/// with `"process daemon handoff preparation timed out"` (factory :60),
/// `handoffRuns` stays 1, and exactly one discard/reset is counted.
#[test]
fn handoff_concurrent_callers_share_timeout_and_upstream_message() {
    let server = start_server_with_handoff_env("5000", Some("1500"));
    let dir = server.directory.display().to_string();
    let (id, _body, _list_path) = create_persistent_pty(server.port, &dir);
    let handoff_path = format!("{PERSISTENT_PTY_COLLECTION}/handoff");

    let port = server.port;
    let first_path = handoff_path.clone();
    let first = std::thread::spawn(move || {
        let started = Instant::now();
        let (status, body) = http_post(port, &first_path, "{}");
        (started.elapsed(), status, body)
    });
    let second_path = handoff_path.clone();
    let second = std::thread::spawn(move || {
        let started = Instant::now();
        let (status, body) = http_post(port, &second_path, "{}");
        (started.elapsed(), status, body)
    });
    let (elapsed1, status1, body1) = first.join().expect("first concurrent handoff thread");
    let (elapsed2, status2, body2) = second.join().expect("second concurrent handoff thread");

    assert_eq!(status1, 503, "first concurrent POST {handoff_path} (capped) body: {body1}");
    assert_eq!(status2, 503, "second concurrent POST {handoff_path} (capped) body: {body2}");
    for (elapsed, body) in [(&elapsed1, &body1), (&elapsed2, &body2)] {
        assert_contains(&body, "\"_tag\":\"ServiceUnavailableError\"", "shared timeout error _tag");
        assert_contains(
            body,
            "\"message\":\"process daemon handoff preparation timed out\"",
            "shared timeout message (upstream factory :60)",
        );
        assert!(
            !body.contains("\"message\":\"handoff preparation timed out\""),
            "timeout message must be the upstream exact string, not the shortened form: {body}"
        );
        assert!(
            *elapsed >= Duration::from_millis(1200) && *elapsed < Duration::from_secs(5),
            "concurrent caller must wait for the capped shared run, elapsed {elapsed:?}, body: {body}"
        );
    }

    let path = format!("{PERSISTENT_PTY_COLLECTION}/{id}");
    let (status, body) = http_get(server.port, &path);
    assert_eq!(status, 200, "GET {path} after shared timeout body: {body}");
    assert_contains(
        &body,
        "\"handoffInFlight\":false",
        "signal cleared by the single failure-path reset",
    );
    assert_contains(&body, "\"handoffRuns\":1", "capped shared run counted once");
    assert_contains(&body, "\"handoffDiscards\":1", "failure-path reset discarded exactly once");
}

/// Upstream: persistent-pty-handoff.test.ts:197 — shutdown clears the
/// signal before cancelling scripts a handoff saved (client fallback).
/// Round-13 adapted body: POST shutdown runs the upstream reset first
/// (clear signal, discard saved scripts, invalidate cache), then drains
/// the terminals. Wire-visible end-state: list empty after shutdown, and
/// a fresh terminal's Info shows the signal cleared, `savedScripts`
/// empty, and exactly one discard step. Divergence: the
/// clear-before-cancel ordering is code-level in `handoff_reset_locked`
/// (not wire-provable), and no Code Mode scripts exist here to cancel —
/// upstream's `activeWhileDiscarding == [false]` is internal-only.
#[test]
fn handoff_shutdown_clears_signal_before_cancelling_saved_scripts() {
    let server = start_server();
    let dir = server.directory.display().to_string();
    let (_id, _body, list_path) = create_persistent_pty(server.port, &dir);
    let handoff_path = format!("{PERSISTENT_PTY_COLLECTION}/handoff");

    let (status, body) = http_post(server.port, &handoff_path, "{}");
    assert_eq!(status, 200, "POST {handoff_path} body: {body}");
    assert_contains(&body, "\"handoffInFlight\":true", "signal active before shutdown");
    assert_contains(&body, "\"handoffDiscards\":0", "no discard before shutdown");

    let shutdown_path = format!("{PERSISTENT_PTY_COLLECTION}/shutdown");
    let (status, body) = http_post(server.port, &shutdown_path, "{}");
    assert_eq!(status, 204, "POST {shutdown_path} body: {body}");

    let (status, body) = http_get(server.port, &list_path);
    assert_eq!(status, 200, "GET {list_path} after shutdown body: {body}");
    assert_contains(&body, "\"data\":[]", "terminals drained by shutdown");

    let (second_id, _body, _list_path) = create_persistent_pty(server.port, &dir);
    let second_path = format!("{PERSISTENT_PTY_COLLECTION}/{second_id}");
    let (status, body) = http_get(server.port, &second_path);
    assert_eq!(status, 200, "GET {second_path} after shutdown body: {body}");
    assert_contains(&body, "\"handoffInFlight\":false", "signal cleared by shutdown reset");
    assert_contains(&body, "\"savedScripts\":[]", "saved scripts discarded/empty");
    assert_contains(&body, "\"handoffDiscards\":1", "cancel/discard step ran once");
}

/// Upstream: persistent-pty-handoff.test.ts:213 — shutdown clears the
/// signal; a later request prepares a fresh handoff. Round-13 real body:
/// handoff -> signal active (`handoffRuns: 1`); shutdown -> 204 and the
/// signal reads cleared on a fresh terminal's Info; a later handoff POST
/// prepares a fresh run (`handoffRuns: 2`, upstream `calls == 2`),
/// answers `{handoff: null}` (no daemon here), and the signal is active
/// again. Divergence: only the non-null handoff object a real daemon
/// would return is not producible.
#[test]
fn handoff_shutdown_clears_signal_and_later_request_prepares_new() {
    let server = start_server();
    let dir = server.directory.display().to_string();
    let (_id, _body, _list_path) = create_persistent_pty(server.port, &dir);
    let handoff_path = format!("{PERSISTENT_PTY_COLLECTION}/handoff");

    let (status, body) = http_post(server.port, &handoff_path, "{}");
    assert_eq!(status, 200, "POST {handoff_path} first body: {body}");
    assert_contains(&body, "\"handoff\":null", "first handoff result (no daemon)");
    assert_contains(&body, "\"handoffRuns\":1", "first run prepared");
    assert_contains(&body, "\"handoffInFlight\":true", "signal active after first handoff");

    let shutdown_path = format!("{PERSISTENT_PTY_COLLECTION}/shutdown");
    let (status, body) = http_post(server.port, &shutdown_path, "{}");
    assert_eq!(status, 204, "POST {shutdown_path} body: {body}");

    let (second_id, _body, _list_path) = create_persistent_pty(server.port, &dir);
    let second_path = format!("{PERSISTENT_PTY_COLLECTION}/{second_id}");
    let (status, body) = http_get(server.port, &second_path);
    assert_eq!(status, 200, "GET {second_path} after shutdown body: {body}");
    assert_contains(&body, "\"handoffInFlight\":false", "signal cleared by shutdown");

    let (status, body) = http_post(server.port, &handoff_path, "{}");
    assert_eq!(status, 200, "POST {handoff_path} after shutdown body: {body}");
    assert_contains(&body, "\"handoff\":null", "fresh handoff result (no daemon)");
    assert_contains(&body, "\"handoffRuns\":2", "fresh handoff re-ran");
    assert_contains(&body, "\"handoffInFlight\":true", "signal active again");

    let (status, body) = http_get(server.port, &second_path);
    assert_eq!(status, 200, "GET {second_path} after fresh handoff body: {body}");
    assert_contains(&body, "\"handoffInFlight\":true", "info signal active after fresh handoff");
    assert_contains(&body, "\"handoffRuns\":2", "info run counter after fresh handoff");
}

// --- browser tunnel pre-upgrade ticket gate (round 23-15) ---
//
// Upstream (`handlers/experimental/browser-tunnel.ts:152-217`): the
// handler refuses before upgrading — origin `403`, non-WS `400`,
// `?ticket=` `403`, missing/trimmed-empty ticket header `403`
// (`:166-169`), bad session/connection/protocol `403` (`:179-181`),
// and gateway `consumeTicket` miss `403` (`:191-193`; the protocol
// endpoint declares only `ForbiddenError`). The auth middleware
// (`middleware/authorization.ts:148,154`) bypasses password auth only
// for a WS upgrade carrying a trimmed non-empty ticket header
// (`hasBrowserTunnelUpgrade`, `protocol/.../browser-tunnel.ts:17-27`);
// a ticket-less, credential-less attempt gets its `401
// UnauthorizedError` there instead. Rust has no browser plugin host
// or ticket issuer, so every presented ticket is a consume-miss.
// Assertions below pin the Rust gate (`tunnel_ws::browser_tunnel_gate`):
// missing/empty ticket without credentials -> `401` (middleware shape;
// with a password set, `main.rs` already answers the same `401`
// pre-handler), missing ticket with credentials -> upstream handler
// `403`, fake ticket -> upstream consume-miss `403` (there is no
// upstream `503` path for this route). No case upgrades `101`.

/// Raw WS upgrade attempt: full handshake headers plus `extra_headers`,
/// reads the (refusal) HTTP response by `Content-Length` and returns
/// `(status, body)`. Unlike `ws_connect`, any status is returned.
fn ws_upgrade_attempt(port: u16, path: &str, extra_headers: &[&str]) -> (u16, String) {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .unwrap_or_else(|err| panic!("ws attempt connect to {addr} failed: {err}"));
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .expect("ws attempt read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("ws attempt write timeout");

    let mut request = format!(
        "GET {path} HTTP/1.1\r\nHost: {HOST}:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {WS_KEY}\r\nSec-WebSocket-Version: 13\r\n"
    );
    for header in extra_headers {
        request.push_str(header);
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    stream
        .write_all(request.as_bytes())
        .unwrap_or_else(|err| panic!("ws attempt write for {path} failed: {err}"));

    let mut raw: Vec<u8> = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        if let Some((header_end, sep_len)) = find_header_end(&raw) {
            let headers = String::from_utf8_lossy(&raw[..header_end]).into_owned();
            let body_len = raw.len() - (header_end + sep_len);
            match content_length(&headers) {
                Some(len) if body_len >= len => break,
                Some(_) => {}
                None if body_len > 0 => break,
                None => {}
            }
        }
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) && !raw.is_empty() => break,
            Err(err) => panic!("ws attempt for {path} read failed: {err}; got: {}", String::from_utf8_lossy(&raw)),
        }
    }
    parse_response(&raw).unwrap_or_else(|err| panic!("ws attempt for {path}: {err}; got: {}", String::from_utf8_lossy(&raw)))
}

#[test]
fn browser_tunnel_ws_without_ticket_is_401() {
    let server = start_server();
    let (status, body) = ws_upgrade_attempt(server.port, "/api/experimental/browser/tunnel", &[]);
    assert_eq!(status, 401, "browser tunnel upgrade without ticket body: {body}");
    assert_contains(&body, "\"_tag\":\"UnauthorizedError\"", "browser tunnel no-ticket _tag");
    assert_contains(&body, "\"message\":\"Authentication required\"", "browser tunnel no-ticket message");
}

#[test]
fn browser_tunnel_ws_with_empty_ticket_is_401() {
    let server = start_server();
    for header in ["x-opencode-browser-ticket:", "x-opencode-browser-ticket:   "] {
        let (status, body) = ws_upgrade_attempt(server.port, "/api/experimental/browser/tunnel", &[header]);
        assert_eq!(
            status, 401,
            "browser tunnel upgrade with empty ticket header {header:?} body: {body}"
        );
        assert_contains(&body, "\"_tag\":\"UnauthorizedError\"", "browser tunnel empty-ticket _tag");
    }
}

#[test]
fn browser_tunnel_ws_with_fake_ticket_is_403() {
    let server = start_server();
    let (status, body) = ws_upgrade_attempt(
        server.port,
        "/api/experimental/browser/tunnel",
        &["x-opencode-browser-ticket: fake-ticket-not-issued"],
    );
    assert_eq!(status, 403, "browser tunnel upgrade with fake ticket body: {body}");
    assert_contains(&body, "\"_tag\":\"ForbiddenError\"", "browser tunnel fake-ticket _tag");
}

#[test]
fn browser_tunnel_ws_without_ticket_but_credentialed_is_403() {
    // Upstream handler leg (browser-tunnel.ts:166-169): a caller who
    // presents credentials reaches the handler, where a missing
    // ticket is 403, not the middleware 401.
    let server = start_server();
    let (status, body) = ws_upgrade_attempt(
        server.port,
        "/api/experimental/browser/tunnel",
        &["Authorization: Basic b3BlbmNvZGU6eA=="],
    );
    assert_eq!(status, 403, "browser tunnel upgrade without ticket but credentialed body: {body}");
    assert_contains(&body, "\"_tag\":\"ForbiddenError\"", "browser tunnel credentialed _tag");
}

// --- browser tunnel RPC (round 36-2): ticket/grant/legacy relays ---
//
// Upstream `Browser.Definition` (`plugin-browser/src/rpc.ts:750-781`,
// id `experimental.browser`): `tunnel.ticket{sessionID,connectionID,
// protocol:1}` -> `{ticket,expiresIn,protocol:1,path}` (:724-729,761-765);
// `tunnel.grant{…,target,ports?}` -> void (:766-770, egress-policy
// grant `egress-policy.ts:195-219`); legacy `tunnel.open/read/write/
// close` (:771-778 over `tunnel.ts:31-197` direct TCP per attachment).
// Rust-alone slice: `tunnel.ticket` registers the attachment (see
// `rpc_call` docs in routes_misc.rs) and emits `attached` there.

fn browser_rpc(port: u16, method: &str, input_json: &str) -> (u16, String) {
    http_post(
        port,
        &format!("/api/rpc/experimental.browser/{method}"),
        &format!("{{\"input\":{input_json}}}"),
    )
}

fn browser_ticket(port: u16, session_id: &str, connection_id: &str) -> String {
    let (status, body) = browser_rpc(
        port,
        "tunnel.ticket",
        &format!("{{\"sessionID\":\"{session_id}\",\"connectionID\":\"{connection_id}\",\"protocol\":1}}"),
    );
    assert_eq!(status, 200, "tunnel.ticket body: {body}");
    assert_contains(&body, "\"expiresIn\":30", "ticket expiresIn (30s TTL)");
    assert_contains(&body, "\"protocol\":1", "ticket protocol");
    assert_contains(&body, "\"path\":\"/api/experimental/browser/tunnel\"", "ticket path");
    extract_field(&body, "ticket")
}

/// Raw-bytes variant of `ws_recv_frame` (StreamWire payloads and
/// close codes are not valid lossy UTF-8).
fn ws_recv_frame_bytes(stream: &mut TcpStream, timeout: Duration) -> Option<(u8, Vec<u8>)> {
    stream.set_read_timeout(Some(timeout)).ok()?;
    let mut head = [0u8; 2];
    stream.read_exact(&mut head).ok()?;
    let opcode = head[0] & 0x0f;
    let masked = head[1] & 0x80 != 0;
    let len = match head[1] & 0x7f {
        126 => {
            let mut ext = [0u8; 2];
            stream.read_exact(&mut ext).ok()?;
            u16::from_be_bytes(ext) as u64
        }
        127 => {
            let mut ext = [0u8; 8];
            stream.read_exact(&mut ext).ok()?;
            u64::from_be_bytes(ext)
        }
        low => low as u64,
    };
    if len > 16 * 1024 * 1024 {
        return None;
    }
    let mut mask = [0u8; 4];
    if masked {
        stream.read_exact(&mut mask).ok()?;
    }
    let mut payload = vec![0u8; len as usize];
    stream.read_exact(&mut payload).ok()?;
    if masked {
        for (i, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[i % 4];
        }
    }
    Some((opcode, payload))
}

/// `StreamWire` frame (`stream-wire.ts:37-47,115-131`): 10-byte
/// header `[version=1, type, streamID u32 BE, len u32 BE]`.
fn mux_frame(frame_type: u8, stream_id: u32, payload: &[u8]) -> Vec<u8> {
    let mut frame = vec![1u8, frame_type];
    frame.extend_from_slice(&stream_id.to_be_bytes());
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(payload);
    frame
}

fn mux_open_frame(stream_id: u32, host: &str, port: u16, initial_window: u32) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&port.to_be_bytes());
    payload.extend_from_slice(&initial_window.to_be_bytes());
    payload.extend_from_slice(host.as_bytes());
    mux_frame(1, stream_id, &payload) // OPEN=1
}

/// Local TCP echo server (upstream test's `Bun.listen` echo,
/// `browser-tunnel.test.ts:54-67`): echoes bytes until EOF.
fn spawn_tcp_echo_server() -> u16 {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("echo listener");
    let port = listener.local_addr().expect("echo addr").port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut conn) = stream else { continue };
            std::thread::spawn(move || {
                let mut buf = [0u8; 8192];
                loop {
                    match conn.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if conn.write_all(&buf[..n]).is_err() {
                                break;
                            }
                        }
                    }
                }
            });
        }
    });
    port
}

#[test]
fn browser_rpc_ticket_upgrades_and_echoes_over_egress_mux() {
    let server = start_server();
    let (session_id, connection_id) = ("ses_rpc_ticket", "conn_rpc_ticket");
    let ticket = browser_ticket(server.port, session_id, connection_id);
    let echo_port = spawn_tcp_echo_server();
    let dir = server.directory.display().to_string();
    let path = format!("/api/experimental/browser/tunnel?location[directory]={dir}");
    let headers = [
        format!("x-opencode-browser-ticket: {ticket}"),
        format!("x-opencode-browser-session: {session_id}"),
        format!("x-opencode-browser-connection: {connection_id}"),
        "x-opencode-browser-protocol: 1".to_owned(),
    ];
    let header_refs: Vec<&str> = headers.iter().map(String::as_str).collect();
    let (mut ws, _status_line) = ws_connect(server.port, &path, &header_refs);

    // OPEN{1, 127.0.0.1:echo, 4096} -> OPENED{1} (test :189-197).
    ws_send_binary(&mut ws, &mux_open_frame(1, "127.0.0.1", echo_port, 4096));
    let (opcode, payload) = ws_recv_frame_bytes(&mut ws, Duration::from_secs(5)).expect("OPENED frame");
    assert_eq!(opcode, 2, "binary frame opcode");
    assert_eq!(payload[1], 2, "OPENED frame type");
    assert_eq!(u32::from_be_bytes(payload[2..6].try_into().unwrap()), 1, "OPENED streamID");

    // DATA[120] -> echo DATA[120] (test :198-199); a WINDOW_UPDATE
    // credit frame may arrive first.
    ws_send_binary(&mut ws, &mux_frame(3, 1, &[120])); // DATA=3
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (opcode, payload) = ws_recv_frame_bytes(&mut ws, Duration::from_secs(5)).expect("DATA echo frame");
        assert_eq!(opcode, 2, "binary frame opcode");
        if payload[1] == 3 {
            assert_eq!(u32::from_be_bytes(payload[2..6].try_into().unwrap()), 1, "DATA streamID");
            assert_eq!(&payload[10..], &[120], "echoed DATA payload");
            break;
        }
        assert!(Instant::now() < deadline, "no DATA echo before deadline");
    }
    ws_send_close(&mut ws);
}

#[test]
fn browser_rpc_second_ticket_mints_and_second_upgrade_supersedes_first_4001() {
    let server = start_server();
    let (session_id, connection_id) = ("ses_rpc_replace", "conn_rpc_replace");
    let first_ticket = browser_ticket(server.port, session_id, connection_id);
    let dir = server.directory.display().to_string();
    let path = format!("/api/experimental/browser/tunnel?location[directory]={dir}");
    let ticket_headers = |ticket: &str| {
        vec![
            format!("x-opencode-browser-ticket: {ticket}"),
            format!("x-opencode-browser-session: {session_id}"),
            format!("x-opencode-browser-connection: {connection_id}"),
            "x-opencode-browser-protocol: 1".to_owned(),
        ]
    };
    let headers = ticket_headers(&first_ticket);
    let header_refs: Vec<&str> = headers.iter().map(String::as_str).collect();
    let (mut ws, _status_line) = ws_connect(server.port, &path, &header_refs);
    // Sync point: PING->PONG proves the first socket's handler has
    // claimed the live-mux slot (attach_mux runs before the frame
    // loop), so the second upgrade deterministically supersedes it.
    ws_send_binary(&mut ws, &mux_frame(7, 0, &[9u8; 8]));
    let pong_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (_opcode, payload) = ws_recv_frame_bytes(&mut ws, Duration::from_secs(5)).expect("first mux PONG");
        if payload.get(1) == Some(&8) {
            break;
        }
        assert!(Instant::now() < pong_deadline, "first mux never answered PING");
    }

    // Upstream `tunnel.ticket` only mints for the live attachment
    // (`connection.ts:357-410`) — r37: no re-registration. A
    // second upgrade supersedes the first mux, closing it 4001
    // "superseded" (`connection.ts:379-383`); attachment-level
    // replacement (4002) is driven by `attach`, covered below.
    let second_ticket = browser_ticket(server.port, session_id, connection_id);
    assert_ne!(second_ticket, first_ticket, "each mint is a fresh ticket");
    let headers = ticket_headers(&second_ticket);
    let header_refs: Vec<&str> = headers.iter().map(String::as_str).collect();
    let (_ws2, _status_line) = ws_connect(server.port, &path, &header_refs);
    let deadline = Instant::now() + Duration::from_secs(5);
    let close_code = loop {
        let (opcode, payload) = ws_recv_frame_bytes(&mut ws, Duration::from_secs(5)).expect("supersede close frame");
        if opcode == 8 {
            break if payload.len() >= 2 {
                u16::from_be_bytes([payload[0], payload[1]])
            } else {
                1005
            };
        }
        assert!(Instant::now() < deadline, "first socket never closed 4001");
    };
    assert_eq!(close_code, 4001, "superseded close code (CLOSE_ATTACHMENT_CLOSED)");
}

#[test]
fn browser_rpc_ticket_emits_attached_control_event() {
    let server = start_server();
    // Subscribe to SSE first (raw chunked stream; substring scan).
    let addr = SocketAddr::from(([127, 0, 0, 1], server.port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).expect("sse connect");
    stream.set_read_timeout(Some(Duration::from_secs(5))).expect("sse timeout");
    stream
        .write_all(format!("GET /api/event HTTP/1.1\r\nHost: {HOST}:{}\r\n\r\n", server.port).as_bytes())
        .expect("sse request");
    let mut received = String::new();
    let mut buf = [0u8; 4096];
    let deadline = Instant::now() + Duration::from_secs(5);
    while !received.contains("server.connected") && Instant::now() < deadline {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => received.push_str(&String::from_utf8_lossy(&buf[..n])),
        }
    }
    assert_contains(&received, "server.connected", "sse seed before ticket RPC");

    let _ticket = browser_ticket(server.port, "ses_rpc_attached", "conn_rpc_attached");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !received.contains("rpc.experimental.browser.control") && Instant::now() < deadline {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => received.push_str(&String::from_utf8_lossy(&buf[..n])),
        }
    }
    assert_contains(&received, "\"type\":\"attached\"", "attached control type");
    assert_contains(&received, "\"connectionID\":\"conn_rpc_attached\"", "attached connectionID");
    assert_contains(
        &received,
        "\"capabilities\":[\"tunnel.ws.v1\"]",
        "attached capabilities (stream enabled)",
    );
    // TS `V2Event.rpc` decode requires top-level
    // `location:{directory}` (r41 R1); the ticket-fallback binding
    // falls back to the server directory.
    assert_contains(
        &received,
        &format!("\"location\":{{\"directory\":\"{}\"}}", server.directory.display()),
        "attached control envelope location.directory",
    );
}

#[test]
fn browser_rpc_legacy_open_read_write_close_roundtrip() {
    let server = start_server();
    let (session_id, connection_id) = ("ses_rpc_legacy", "conn_rpc_legacy");
    let echo_port = spawn_tcp_echo_server();
    let target = format!("{{\"host\":\"127.0.0.1\",\"port\":{echo_port}}}");

    // No attachment yet: upstream liveAttachment failure shape
    // (connection.ts:257 declared `unavailable` with data {}).
    let (status, body) = browser_rpc(
        server.port,
        "tunnel.open",
        &format!("{{\"sessionID\":\"{session_id}\",\"connectionID\":\"{connection_id}\",\"target\":{target}}}"),
    );
    assert_eq!(status, 400, "legacy open without attachment body: {body}");
    assert_contains(&body, "\"_tag\":\"RpcError\"", "no-attachment _tag");
    assert_contains(&body, "\"type\":\"unavailable\"", "no-attachment type");
    assert_contains(&body, "Browser attachment is unavailable", "no-attachment message");
    assert_contains(&body, "\"data\":{}", "no-attachment declared data");

    // Invalid input: missing attachment fields (core rpc.ts:117-119).
    let (status, body) = browser_rpc(server.port, "tunnel.ticket", "{}");
    assert_eq!(status, 400, "ticket invalid input body: {body}");
    assert_contains(&body, "\"type\":\"rpc.invalid_input\"", "ticket invalid_input type");

    // Register via ticket, then grant (void output omitted -> {}).
    let _ticket = browser_ticket(server.port, session_id, connection_id);
    let (status, body) = browser_rpc(
        server.port,
        "tunnel.grant",
        &format!("{{\"sessionID\":\"{session_id}\",\"connectionID\":\"{connection_id}\",\"target\":{target}}}"),
    );
    assert_eq!(status, 200, "tunnel.grant body: {body}");
    assert_eq!(body.trim(), "{}", "grant void output is bare {{}}");

    // Protected management port cannot be granted (egress-policy.ts:212-214).
    let (status, body) = browser_rpc(
        server.port,
        "tunnel.grant",
        &format!(
            "{{\"sessionID\":\"{session_id}\",\"connectionID\":\"{connection_id}\",\"target\":{{\"host\":\"127.0.0.1\",\"port\":22}}}}"
        ),
    );
    assert_eq!(status, 400, "grant protected port body: {body}");
    assert_contains(&body, "\"type\":\"unavailable\"", "grant protected type");
    assert_contains(&body, "Cannot grant protected management port 22.", "grant protected message");

    // Legacy roundtrip (upstream test 2 shape, :241-246).
    let (status, body) = browser_rpc(
        server.port,
        "tunnel.open",
        &format!("{{\"sessionID\":\"{session_id}\",\"connectionID\":\"{connection_id}\",\"target\":{target}}}"),
    );
    assert_eq!(status, 200, "tunnel.open body: {body}");
    let tunnel_id = extract_field(&body, "output");
    let tunnel = format!("{{\"sessionID\":\"{session_id}\",\"connectionID\":\"{connection_id}\",\"tunnelID\":\"{tunnel_id}\"");
    let (status, body) = browser_rpc(server.port, "tunnel.write", &format!("{tunnel},\"data\":\"eA==\"}}"));
    assert_eq!(status, 200, "tunnel.write body: {body}");
    let (status, body) = browser_rpc(server.port, "tunnel.read", &format!("{tunnel}}}"));
    assert_eq!(status, 200, "tunnel.read body: {body}");
    assert_contains(&body, "\"data\":\"eA==\"", "legacy read echoes x base64");
    assert_contains(&body, "\"eof\":false", "legacy read not eof");

    // Policy-checked legacy open: management port blocked (test 1 :201-209 shape).
    let (status, body) = browser_rpc(
        server.port,
        "tunnel.open",
        &format!(
            "{{\"sessionID\":\"{session_id}\",\"connectionID\":\"{connection_id}\",\"target\":{{\"host\":\"127.0.0.1\",\"port\":22}}}}"
        ),
    );
    assert_eq!(status, 400, "legacy open protected port body: {body}");
    assert_contains(&body, "\"type\":\"unavailable\"", "legacy protected type");
    assert_contains(&body, "blocked", "legacy protected message contains blocked");

    // Own listen port is reserved at boot (r41 R3): legacy open to
    // the server's own port hits the protected-local-port denial.
    let own_target = format!("{{\"host\":\"127.0.0.1\",\"port\":{}}}", server.port);
    let (status, body) = browser_rpc(
        server.port,
        "tunnel.open",
        &format!("{{\"sessionID\":\"{session_id}\",\"connectionID\":\"{connection_id}\",\"target\":{own_target}}}"),
    );
    assert_eq!(status, 400, "legacy open own listen port body: {body}");
    assert_contains(&body, "\"type\":\"unavailable\"", "legacy own-port type");
    assert_contains(&body, "blocked", "legacy own-port message contains blocked");
    assert_contains(&body, "protected local port", "legacy own-port protected local port message");

    let (status, body) = browser_rpc(server.port, "tunnel.close", &format!("{tunnel}}}"));
    assert_eq!(status, 200, "tunnel.close body: {body}");
    let (status, body) = browser_rpc(server.port, "tunnel.read", &format!("{tunnel}}}"));
    assert_eq!(status, 400, "read after close body: {body}");
    assert_contains(&body, "Browser tunnel is closed or unknown.", "read after close message");

    // Unknown method on the known id is rpc.method_not_found
    // (upstream dispatch id-miss precedes method-miss; fixed r47
    // phase-0). `attach` itself is implemented since r37, below.
    let (status, body) = browser_rpc(
        server.port,
        "bogus.method",
        &format!("{{\"sessionID\":\"{session_id}\",\"connectionID\":\"{connection_id}\",\"version\":4}}"),
    );
    assert_eq!(status, 400, "unknown method body: {body}");
    assert_contains(&body, "\"type\":\"rpc.method_not_found\"", "unknown method type");
    assert_contains(
        &body,
        "\"message\":\"Unknown RPC method: experimental.browser.bogus.method\"",
        "unknown method message",
    );
}

// --- browser plugin list + attach/state/command/result (round 37-1) ---
//
// Upstream: the builtin list always carries `opencode.browser`
// (`internal.ts:270`; both browser-tunnel tests poll for its id,
// `browser-tunnel.test.ts:95-100`) with `Plugin.Info` shape
// `{id, source:{type:"builtin"}, features:{server:true},
// state:{status:"active"}}` (`schema/plugin.ts:51-56`,
// `core/plugin.ts:306-313` slotInfo default). `attach`
// (`rpc.ts:753-755`, `connection.ts:268-327`) parks until
// closed/replaced and emits the `attached` control after the
// permission sync (Rust has no sync to wait on — emission at
// registration, documented divergence in `rpc_call`); a following
// `tunnel.ticket` only mints (`connection.ts:357-410`). `state`
// publishes browser state (`rpc.ts:758`), `command` fetches the
// parked `Command` (`rpc.ts:759`), `result` settles it
// (`rpc.ts:760`); the Rust-alone parking input is an optional
// `command` payload simulating the internal `request.started` spill.

#[test]
fn browser_plugin_list_contains_opencode_browser() {
    let server = start_server();
    let (status, body) = http_get(server.port, "/api/plugin");
    assert_eq!(status, 200, "GET /api/plugin body: {body}");
    assert_contains(&body, "\"id\":\"opencode.browser\"", "plugin list browser id");
    assert_contains(&body, "\"source\":{\"type\":\"builtin\"}", "plugin list browser source");
    assert_contains(
        &body,
        "\"features\":{\"server\":true}",
        "plugin list browser features (slotInfo default)",
    );
    assert_contains(&body, "\"state\":{\"status\":\"active\"}", "plugin list browser state");
    assert_contains(
        &body,
        &server.directory.display().to_string(),
        "plugin list location.directory value",
    );
}

/// Create a real session (attach validates existence/location,
/// `connection.ts:270-274`) and return its id.
fn browser_create_session(port: u16) -> String {
    let (status, body) = http_post(port, "/api/session", "{}");
    assert_eq!(status, 200, "session create body: {body}");
    extract_field(&body, "id")
}

/// POST `payload` without waiting for the response head: the
/// parked `attach` RPC answers only on close/replacement. The
/// thread reads until the response completes (or gives up at 30s).
fn browser_rpc_background(port: u16, path: &str, payload: &str) -> std::thread::JoinHandle<(u16, String)> {
    let path = path.to_owned();
    let payload = payload.to_owned();
    std::thread::spawn(move || {
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_secs(5)) else {
            return (0, String::new());
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let request = format!(
            "POST {path} HTTP/1.1\r\nHost: {HOST}:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            payload.len()
        );
        if stream.write_all(request.as_bytes()).is_err() {
            return (0, String::new());
        }
        let mut raw: Vec<u8> = Vec::new();
        let mut buf = [0u8; 4096];
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if response_complete(&raw) {
                break;
            }
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => raw.extend_from_slice(&buf[..n]),
                Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    if Instant::now() >= deadline {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        parse_response(&raw).unwrap_or_else(|_| (0, String::from_utf8_lossy(&raw).into_owned()))
    })
}

/// Read SSE chunks into `received` until `needle` appears.
fn browser_sse_until(stream: &mut TcpStream, received: &mut String, needle: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut buf = [0u8; 4096];
    while !received.contains(needle) && Instant::now() < deadline {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => received.push_str(&String::from_utf8_lossy(&buf[..n])),
        }
    }
    assert_contains(received, needle, "browser SSE needle");
}

#[test]
fn browser_rpc_attach_ticket_ws_command_result_and_replacement() {
    let server = start_server();
    let dir = server.directory.display().to_string();
    let session_id = browser_create_session(server.port);
    let connection_id = "conn_attach_1";

    // SSE first (upstream `attachBrowser` subscribes before
    // attach, browser-tunnel.test.ts:109-121).
    let addr = SocketAddr::from(([127, 0, 0, 1], server.port));
    let mut sse = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).expect("sse connect");
    sse.set_read_timeout(Some(Duration::from_secs(5))).expect("sse timeout");
    sse.write_all(format!("GET /api/event HTTP/1.1\r\nHost: {HOST}:{}\r\n\r\n", server.port).as_bytes())
        .expect("sse request");
    let mut received = String::new();
    browser_sse_until(&mut sse, &mut received, "server.connected");

    // Park a command before any attachment registers (bounded
    // pre-attach queue; delivered at attach registration).
    let (status, body) = browser_rpc(
        server.port,
        "command",
        &format!(
            "{{\"sessionID\":\"{session_id}\",\"connectionID\":\"{connection_id}\",\"requestID\":\"req-early\",\
             \"command\":{{\"action\":{{\"type\":\"tabs.list\"}},\"files\":[]}}}}"
        ),
    );
    assert_eq!(status, 200, "park command pre-attach body: {body}");
    assert_eq!(body.trim(), "{}", "park command ack is bare {{}}");

    // Attach parks in the background; `attached` control +
    // capabilities arrive at registration (test :122-137).
    let attach_path = format!("/api/rpc/experimental.browser/attach?location[directory]={dir}");
    let attach_payload = format!("{{\"input\":{{\"sessionID\":\"{session_id}\",\"connectionID\":\"{connection_id}\",\"version\":4}}}}");
    let first_attach = browser_rpc_background(server.port, &attach_path, &attach_payload);
    browser_sse_until(&mut sse, &mut received, "\"type\":\"attached\"");
    assert_contains(&received, &format!("\"connectionID\":\"{connection_id}\""), "attached connectionID");
    assert_contains(
        &received,
        "\"capabilities\":[\"tunnel.ws.v1\"]",
        "attached capabilities (stream enabled default)",
    );
    // `V2Event.rpc` requires envelope `location:{directory}` (r41
    // R1): the attach binding's location is the query directory.
    assert_contains(
        &received,
        &format!("\"location\":{{\"directory\":\"{dir}\"}}"),
        "attached control envelope location.directory (attach)",
    );
    // The pre-attach command is delivered (control emitted) on attach.
    browser_sse_until(&mut sse, &mut received, "\"type\":\"command\"");
    assert_contains(&received, "\"requestID\":\"req-early\"", "command control requestID");
    // The command frame may share a read with the attached frame, so
    // isolate it by offset: from its `data:` SSE line start to the
    // envelope `type` marker following `data.type:"command"`
    // (top-level `location` sorts between `data` and `type`).
    let command_type_at = received
        .rfind("\"type\":\"command\"")
        .expect("command control frame present in SSE buffer");
    let command_frame_start = received[..command_type_at]
        .rfind("data:")
        .expect("command control SSE data line present");
    let command_frame_end = received[command_type_at..]
        .find("\"type\":\"rpc.experimental.browser.control\"")
        .expect("command control envelope type present")
        + command_type_at;
    assert_contains(
        &received[command_frame_start..command_frame_end],
        &format!("\"location\":{{\"directory\":\"{dir}\"}}"),
        "command control envelope location.directory",
    );

    // state publish: attached pair accepted, unknown pair unavailable.
    let (status, body) = browser_rpc(
        server.port,
        "state",
        &format!(
            "{{\"sessionID\":\"{session_id}\",\"connectionID\":\"{connection_id}\",\
             \"state\":{{\"tabs\":[],\"focusedTabID\":null}}}}"
        ),
    );
    assert_eq!(status, 200, "state publish body: {body}");
    let (status, body) = browser_rpc(
        server.port,
        "state",
        &format!(
            "{{\"sessionID\":\"{session_id}\",\"connectionID\":\"nope\",\
             \"state\":{{\"tabs\":[],\"focusedTabID\":null}}}}"
        ),
    );
    assert_eq!(status, 400, "state unknown attachment body: {body}");
    assert_contains(&body, "\"message\":\"Browser is unavailable.\"", "state unavailable message");

    // command fetch returns the parked Command (peek).
    let (status, body) = browser_rpc(
        server.port,
        "command",
        &format!("{{\"sessionID\":\"{session_id}\",\"connectionID\":\"{connection_id}\",\"requestID\":\"req-early\"}}"),
    );
    assert_eq!(status, 200, "command fetch body: {body}");
    assert_contains(&body, "\"tabs.list\"", "fetched command action type");

    // result settles: pending drops, re-fetch is unavailable.
    let (status, body) = browser_rpc(
        server.port,
        "result",
        &format!(
            "{{\"sessionID\":\"{session_id}\",\"connectionID\":\"{connection_id}\",\"requestID\":\"req-early\",\
             \"outcome\":{{\"type\":\"success\",\"result\":{{\"value\":{{\"tabs\":[]}},\"files\":[]}}}}}}"
        ),
    );
    assert_eq!(status, 200, "result settle body: {body}");
    let (status, body) = browser_rpc(
        server.port,
        "command",
        &format!("{{\"sessionID\":\"{session_id}\",\"connectionID\":\"{connection_id}\",\"requestID\":\"req-early\"}}"),
    );
    assert_eq!(status, 400, "command fetch after settle body: {body}");
    assert_contains(
        &body,
        "\"message\":\"Browser request is no longer available.\"",
        "settled command unavailable message",
    );

    // ticket mints for the attached pair and upgrades over WS to an
    // OPENED echo exchange (test :139-199 shape, condensed).
    let ticket = browser_ticket(server.port, &session_id, connection_id);
    let echo_port = spawn_tcp_echo_server();
    let path = format!("/api/experimental/browser/tunnel?location[directory]={dir}");
    let headers = [
        format!("x-opencode-browser-ticket: {ticket}"),
        format!("x-opencode-browser-session: {session_id}"),
        format!("x-opencode-browser-connection: {connection_id}"),
        "x-opencode-browser-protocol: 1".to_owned(),
    ];
    let header_refs: Vec<&str> = headers.iter().map(String::as_str).collect();
    let (mut ws, _status_line) = ws_connect(server.port, &path, &header_refs);
    ws_send_binary(&mut ws, &mux_open_frame(1, "127.0.0.1", echo_port, 4096));
    let (opcode, payload) = ws_recv_frame_bytes(&mut ws, Duration::from_secs(5)).expect("OPENED frame");
    assert_eq!(opcode, 2, "binary opcode");
    assert_eq!(payload[1], 2, "OPENED frame type");
    assert_eq!(u32::from_be_bytes(payload[2..6].try_into().unwrap()), 1, "OPENED streamID");

    // Replacement attach (new connectionID, same session) closes
    // the first socket 4002 + resolves the first attach
    // "replaced" (test :211-216).
    let replacement_payload = format!("{{\"input\":{{\"sessionID\":\"{session_id}\",\"connectionID\":\"replacement\",\"version\":4}}}}");
    let _replacement_attach = browser_rpc_background(server.port, &attach_path, &replacement_payload);
    let deadline = Instant::now() + Duration::from_secs(10);
    let close_code = loop {
        let (opcode, payload) = ws_recv_frame_bytes(&mut ws, Duration::from_secs(5)).expect("replacement close frame");
        if opcode == 8 {
            break if payload.len() >= 2 {
                u16::from_be_bytes([payload[0], payload[1]])
            } else {
                1005
            };
        }
        assert!(Instant::now() < deadline, "first socket never closed 4002");
    };
    assert_eq!(close_code, 4002, "replacement close code (CLOSE_ATTACHMENT_REPLACED)");
    let (status, body) = first_attach.join().expect("first attach thread");
    assert_eq!(status, 200, "first attach resolved body: {body}");
    assert_contains(&body, "\"output\":\"replaced\"", "first attach outcome replaced");
    // The replacement attach stays parked (its thread detaches;
    // the server child is reaped at test end).
}

// --- Persistent PTY pre-attach output capture (round 23-14) ---
//
// Upstream (`persistent-pty.test.ts` `waitForText`, :718-732): output
// produced after create — before any WebSocket attach — is retained by
// the daemon's per-terminal replay ring (2 MiB `REPLAY_CAPACITY`,
// `packages/process-daemon/src/service.rs:28`) and is visible via
// `GET …/persistent-pty/{id}/snapshot` (`text` contains the output,
// `info.output.tail > 0`; pinned at :405-415 for the two-terminal case).
// The Rust hub now captures hub-child stdout/stderr into the same
// bounded ring from spawn (`pty_ws::PtyHandle` output APIs), and
// `PersistentPtyHub::snapshot` bridges to that live ring.

/// Parses the integer after `"<field>":` following the first
/// `"output":{` in a snapshot body (spec `output.tail`).
fn snapshot_output_tail(body: &str) -> u64 {
    let output_pos = body
        .find("\"output\":{")
        .unwrap_or_else(|| panic!("snapshot output object: {body}"));
    let tail_pos = body[output_pos..]
        .find("\"tail\":")
        .unwrap_or_else(|| panic!("snapshot output.tail: {body}"))
        + output_pos
        + "\"tail\":".len();
    let digits: String = body[tail_pos..].chars().take_while(|ch| ch.is_ascii_digit()).collect();
    digits.parse().expect("output.tail is a u64")
}

/// Creates a persistent terminal running `script` (a `/bin/sh -c`
/// payload) via the spec session-terminal collection path and returns
/// its id. No connect-token is minted and no socket is attached.
fn create_persistent_pty_with_script(port: u16, dir: &str, script: &str, title: &str) -> String {
    let create = format!(
        "{{\"command\":\"/bin/sh\",\"args\":[\"-c\",\"{script}\"],\"cwd\":\"{dir}\",\"sessionID\":\"{PERSISTENT_PTY_SESSION_ID}\",\"title\":\"{title}\",\"env\":{{}},\"size\":{{\"cols\":80,\"rows\":24}}}}"
    );
    let path = persistent_pty_spec_collection();
    let (status, body) = http_post(port, &path, &create);
    assert_eq!(status, 200, "POST {path} body: {body}");
    let id = extract_field(&body, "id");
    assert!(id.starts_with("pty_persistent_"), "persistent id prefix: {id}");
    id
}

/// Polls `GET …/persistent-pty/{id}/snapshot` until its `text` contains
/// `needle` (upstream `waitForText` semantics, bounded at 5 s).
fn wait_for_snapshot_text(port: u16, id: &str, needle: &str) -> String {
    let path = format!("{PERSISTENT_PTY_COLLECTION}/{id}/snapshot");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (status, body) = http_get(port, &path);
        assert_eq!(status, 200, "GET {path} body: {body}");
        if body.contains(needle) {
            return body;
        }
        assert!(Instant::now() < deadline, "snapshot text never contained {needle:?}: {body}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Upstream: persistent-pty.test.ts:74 / :402-415 — a terminal created
/// with `printf …; exec cat` has its pre-attach output in the snapshot
/// (`waitForText`) with `info.output.tail > 0`, with no socket ever
/// attached. Round 23-14: the hub captures detached output from spawn,
/// so snapshot text/offsets are populated before any attach.
#[test]
fn persistent_pty_pre_attach_output_in_snapshot_without_attach() {
    let server = start_server();
    let dir = server.directory.display().to_string();
    let id = create_persistent_pty_with_script(server.port, &dir, "printf hello-from-pty; exec cat", "pre-attach");

    // No connect-token mint, no WS attach: snapshot alone must carry
    // the output produced while detached.
    let body = wait_for_snapshot_text(server.port, &id, "hello-from-pty");
    assert_contains(&body, "\"text\":", "pre-attach snapshot text key");
    assert_contains(&body, "hello-from-pty", "pre-attach snapshot text contains detached output");
    let tail = snapshot_output_tail(&body);
    assert!(tail > 0, "pre-attach snapshot output.tail > 0 (upstream :415), got {tail}: {body}");

    // GET Info for the still-running detached terminal resolves by id.
    let path = format!("{PERSISTENT_PTY_COLLECTION}/{id}");
    let (status, body) = http_get(server.port, &path);
    assert_eq!(status, 200, "GET {path} body: {body}");
    assert_contains(&body, &format!("\"id\":\"{id}\""), "pre-attach get id");
    assert_contains(&body, "\"status\":\"running\"", "pre-attach get status (cat alive, detached)");

    let (status, body) = http_delete(server.port, &path);
    assert_eq!(status, 204, "DELETE {path} body: {body}");
}

/// Upstream: persistent-pty.test.ts:824-829 — a (re)attach replays
/// output produced before that attach (`replay.output` contains
/// `from-first` etc.), then live output streams to the same process.
/// Round 23-14 distinguishing body: the command stamps a run counter
/// file and prints `hello-from-pty-<n>` before `exec cat`, so a fresh
/// re-spawn on attach would print `-2` and bump the counter, while a
/// true replay prints the original `-1` and leaves the counter at 1.
/// Requires the route layer to wire `persistent_connect` to
/// `pty_ws::ws_handler_attached` (replay from cursor, then live; the
/// hub child survives disconnect) — until that wiring lands this test
/// is the red pin for it: today's `persistent_connect` still spawns a
/// fresh child via `ws_handler`, which re-runs the command (`-2`).
#[test]
fn persistent_pty_attach_replays_pre_attach_output_without_rerunning() {
    let server = start_server();
    let dir = server.directory.display().to_string();
    let counter = server.directory.join("count.txt");
    let _ = std::fs::remove_file(&counter);
    let script = "c=$(cat count.txt 2>/dev/null || echo 0); c=$((c+1)); printf %s $c > count.txt; printf hello-from-pty-%s $c; exec cat";
    let id = create_persistent_pty_with_script(server.port, &dir, script, "attach-replay");

    // Pre-attach output is in the snapshot (run #1).
    let body = wait_for_snapshot_text(server.port, &id, "hello-from-pty-1");
    assert!(snapshot_output_tail(&body) > 0, "pre-attach tail > 0: {body}");

    // Attach (ticket-gated, upstream openTerminalSocket): replay must
    // deliver the original run's output.
    let ticket = mint_persistent_connect_ticket(server.port, &id);
    let path = format!("{PERSISTENT_PTY_COLLECTION}/{id}/connect?ticket={ticket}");
    let (mut stream, _) = ws_connect(server.port, &path, &[]);
    let received = ws_recv_until(&mut stream, "hello-from-pty-1", Duration::from_secs(5));
    assert!(
        received.contains("hello-from-pty-1"),
        "attach replay delivers pre-attach output hello-from-pty-1: {received:?}"
    );
    assert!(
        !received.contains("hello-from-pty-2"),
        "attach must not re-run the command (no hello-from-pty-2): {received:?}"
    );
    let count = std::fs::read_to_string(&counter).expect("counter file written by run #1");
    assert_eq!(count.trim(), "1", "command ran exactly once; attach replayed instead of re-running");

    // Live output after replay reaches the same attached socket (the
    // still-running `cat` echoes the typed line).
    ws_send_text(&mut stream, "echo post-attach-marker\n");
    let received = ws_recv_until(&mut stream, "post-attach-marker", Duration::from_secs(5));
    assert!(received.contains("post-attach-marker"), "live output after replay: {received:?}");
    ws_send_close(&mut stream);
    drop(stream);

    // Detach does not kill the persistent terminal: it still snapshots.
    let body = wait_for_snapshot_text(server.port, &id, "hello-from-pty-1");
    assert_contains(&body, "hello-from-pty-1", "snapshot still resolves after detach (child survived)");

    let path = format!("{PERSISTENT_PTY_COLLECTION}/{id}");
    let (status, body) = http_delete(server.port, &path);
    assert_eq!(status, 204, "DELETE {path} body: {body}");
}

// --- Persistent daemon layout (round 24-3) ---
//
// Upstream (`packages/process-daemon/src/daemon.rs|unix.rs`,
// `packages/core/src/persistent-pty/daemon.ts`, server
// `persistent-pty.test.ts`): ONE daemon directory `<pty.root>/<uuid36>`
// holding `service.json` `{instance_id, pid, protocol: 9, socket,
// token, features}`; the daemon is started lazily (the root does not
// exist before the first successful create, :334-339/:383-387), and
// `POST …/persistent-pty/handoff` before that answers exactly
// `{handoff: null}` (:335-337) — after a create it answers the bare
// prepared `{handoff: {directory, instanceID, ticket, expiresAt}}`
// (handlers/persistent-pty.ts:65). Rust forwards `pty.root` as
// `OPENCODE_RUST_PTY_ROOT` (shim-owned plumbing; see
// `docs/r24-pty-daemon.md`). In that mode Info/snapshot are
// schema-exact (no local handoff-signal extras); legacy mode keeps
// the extras the round-13 handoff tests above assert.

/// Spawn variant with `OPENCODE_RUST_PTY_ROOT` set (and any inherited
/// handoff envs removed, so the fresh-daemon path is deterministic).
fn start_server_with_pty_root(pty_root: &std::path::Path) -> Server {
    let serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let suffix = unique_suffix();
    let directory = std::env::temp_dir().join(format!("opencode-rust-official-pty-{suffix}"));
    std::fs::create_dir_all(&directory).expect("create temp directory for official-pty server");
    let db_path = std::env::temp_dir().join(format!("opencode-rust-official-pty-{suffix}.db"));
    let child = Command::new(env!("CARGO_BIN_EXE_opencode-rust"))
        .env("OPENCODE_RUST_PORT", PORT.to_string())
        .env("OPENCODE_RUST_HOST", HOST)
        .env("OPENCODE_RUST_DB", &db_path)
        .env("OPENCODE_RUST_DIRECTORY", &directory)
        .env("OPENCODE_RUST_PTY_ROOT", pty_root)
        .env_remove("OPENCODE_RUST_PTY_HANDOFF_DIRECTORY")
        .env_remove("OPENCODE_RUST_PTY_HANDOFF_INSTANCE_ID")
        .env_remove("OPENCODE_RUST_PTY_HANDOFF_TICKET")
        .env_remove("OPENCODE_RUST_PTY_HANDOFF_EXPIRES_AT")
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
        keep_db: false,
        _serial: serial,
    };
    server.wait_until_ready();
    server
}

/// Integer value of `"<field>":<digits>` (first occurrence).
fn extract_u64_field(body: &str, field: &str) -> u64 {
    let needle = format!("\"{field}\":");
    let pos = body.find(&needle).unwrap_or_else(|| panic!("field {field} in: {body}")) + needle.len();
    let rest = body[pos..].trim_start();
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().unwrap_or_else(|_| panic!("numeric field {field} in: {body}"))
}

/// String value of `"<field>": "<value>"` tolerating the pretty
/// spacing in `service.json` (upstream writes it pretty-printed).
fn extract_string_field_spaced(body: &str, field: &str) -> String {
    let needle = format!("\"{field}\":");
    let pos = body.find(&needle).unwrap_or_else(|| panic!("field {field} in: {body}")) + needle.len();
    let rest = body[pos..]
        .trim_start()
        .strip_prefix('"')
        .unwrap_or_else(|| panic!("string field {field} in: {body}"));
    rest.split('"').next().expect("string field value").to_owned()
}

fn write_unix_frame(stream: &mut std::os::unix::net::UnixStream, payload: &str) {
    stream
        .write_all(&(payload.len() as u32).to_be_bytes())
        .expect("write daemon frame header");
    stream.write_all(payload.as_bytes()).expect("write daemon frame body");
    stream.flush().expect("flush daemon frame");
}

fn read_unix_frame(stream: &mut std::os::unix::net::UnixStream) -> String {
    let mut header = [0u8; 4];
    stream.read_exact(&mut header).expect("read daemon frame header");
    let len = u32::from_be_bytes(header) as usize;
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).expect("read daemon frame body");
    String::from_utf8(payload).expect("daemon frame is utf8 json")
}

/// Upstream persistent-pty.test.ts:334-339 + :383-387 + :335, and the
/// daemon `discover()` hello (core daemon.ts:243-268): with
/// `OPENCODE_RUST_PTY_ROOT` set, a handoff POST before any create is
/// exactly `{handoff:null}` and creates nothing; the first create
/// writes exactly one `<root>/<uuid36>/service.json` whose `pid` is
/// the *detached daemon* pid (R25-2: a separate `__pty-daemon`
/// process, != server pid), and the socket at its `socket` path
/// answers the protocol-9 `ping`/`own`/`prepare_handoff` hello.
/// Info/snapshot in this mode carry no local handoff extras
/// (schema-exact); after the create, handoff answers the bare
/// prepared object. Shutdown removes `service.json` (upstream :566
/// analogue) and the daemon process exits.
#[test]
fn persistent_pty_root_writes_service_json_with_daemon_pid_and_exact_shapes() {
    let suffix = unique_suffix();
    let pty_root = std::env::temp_dir().join(format!("opencode-rust-pty-root-{suffix}"));
    let _ = std::fs::remove_dir_all(&pty_root);
    assert!(!pty_root.exists(), "pty root starts absent (upstream :334)");
    let server = start_server_with_pty_root(&pty_root);
    let server_pid = server.child.id();
    let dir = server.directory.display().to_string();

    // Handoff before any create: exact body, still no root (:335-339).
    let handoff_path = format!("{PERSISTENT_PTY_COLLECTION}/handoff");
    let (status, body) = http_post(server.port, &handoff_path, "{}");
    assert_eq!(status, 200, "POST {handoff_path} body: {body}");
    assert_eq!(body.trim(), "{\"handoff\":null}", "exact handoff-null body (upstream :335)");
    assert!(!pty_root.exists(), "handoff must not start the daemon / create root");

    let id = create_persistent_pty_with_script(server.port, &dir, "printf daemon-layout; exec cat", "layout");
    let _snap = wait_for_snapshot_text(server.port, &id, "daemon-layout");

    // Layout: exactly one uuid36 directory with service.json (:383-387).
    let entries: Vec<std::path::PathBuf> = std::fs::read_dir(&pty_root)
        .expect("pty root exists after create")
        .map(|e| e.expect("root entry").path())
        .collect();
    assert_eq!(entries.len(), 1, "exactly one daemon directory: {entries:?}");
    let daemon_dir = entries[0].clone();
    let dir_name = daemon_dir.file_name().expect("daemon dir name").to_string_lossy().into_owned();
    assert_eq!(dir_name.len(), 36, "daemon dir name is uuid36: {dir_name}");
    assert!(
        dir_name.chars().all(|c| c.is_ascii_hexdigit() || c == '-'),
        "daemon dir name charset [0-9a-f-]: {dir_name}"
    );
    let service = std::fs::read_to_string(daemon_dir.join("service.json")).expect("service.json exists in daemon dir (upstream :387)");
    let daemon_pid = extract_u64_field(&service, "pid") as u32;
    assert_ne!(
        daemon_pid, server_pid,
        "service.json pid is the detached daemon pid, not the server pid"
    );
    assert!(daemon_pid > 0, "daemon pid positive: {daemon_pid}");
    assert!(pid_alive(daemon_pid), "daemon pid {daemon_pid} is alive");
    assert_eq!(extract_u64_field(&service, "protocol"), 9, "service.json protocol 9");
    assert_contains(&service, "\"features\": []", "service.json features []");
    let instance_id = extract_string_field_spaced(&service, "instance_id");
    assert_eq!(instance_id.len(), 32, "instance_id is 32 hex chars: {instance_id}");
    let socket_path = PathBuf::from(extract_string_field_spaced(&service, "socket"));
    let token = extract_string_field_spaced(&service, "token");
    assert!(socket_path.exists(), "daemon socket bound at {}: {service}", socket_path.display());

    // Info / snapshot are schema-exact in root mode (no local extras).
    let info_path = format!("{PERSISTENT_PTY_COLLECTION}/{id}");
    let (status, body) = http_get(server.port, &info_path);
    assert_eq!(status, 200, "GET {info_path} body: {body}");
    assert_persistent_pty_info_required_fields(&body, "persistent pty root-mode get");
    for extra in [
        "\"handoffInFlight\"",
        "\"handoffRuns\"",
        "\"handoffDiscards\"",
        "\"savedScripts\"",
        "\"in_flight\"",
    ] {
        assert!(!body.contains(extra), "root-mode Info has no local extra {extra}: {body}");
    }
    let snap_path = format!("{info_path}/snapshot");
    let (status, body) = http_get(server.port, &snap_path);
    assert_eq!(status, 200, "GET {snap_path} body: {body}");
    assert!(!body.contains("\"handoffRuns\""), "root-mode snapshot.info has no extras: {body}");

    // Protocol-9 minimum hello over the unix socket (daemon.ts
    // discover/claim/handoff): ping -> pong, own -> owned,
    // prepare_handoff -> handoff ticket.
    {
        use std::os::unix::net::UnixStream;
        let mut stream = UnixStream::connect(&socket_path).expect("connect daemon socket");
        stream.set_read_timeout(Some(Duration::from_secs(5))).expect("socket read timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .expect("socket write timeout");
        write_unix_frame(&mut stream, &format!("{{\"token\":\"{token}\",\"request\":{{\"op\":\"ping\"}}}}"));
        let pong = read_unix_frame(&mut stream);
        assert_contains(&pong, "\"type\":\"pong\"", "daemon ping pong");
        assert_eq!(extract_u64_field(&pong, "pid") as u32, daemon_pid, "pong pid == daemon pid");
        assert_eq!(extract_u64_field(&pong, "protocol"), 9, "pong protocol");
        assert_contains(&pong, &format!("\"instance_id\":\"{instance_id}\""), "pong instance_id");
        drop(stream);

        // Owner claim is a fresh connection (upstream openOwner), kept
        // open for prepare_handoff afterwards.
        let mut stream = UnixStream::connect(&socket_path).expect("connect daemon socket for own");
        stream.set_read_timeout(Some(Duration::from_secs(5))).expect("socket read timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .expect("socket write timeout");
        write_unix_frame(
            &mut stream,
            &format!("{{\"token\":\"{token}\",\"request\":{{\"op\":\"own\",\"instance_id\":\"{instance_id}\",\"ticket\":null}}}}"),
        );
        let owned = read_unix_frame(&mut stream);
        assert_contains(&owned, "\"type\":\"owned\"", "daemon own owned");
        write_unix_frame(
            &mut stream,
            &format!("{{\"token\":\"{token}\",\"request\":{{\"op\":\"prepare_handoff\"}}}}"),
        );
        let handoff_resp = read_unix_frame(&mut stream);
        assert_contains(&handoff_resp, "\"type\":\"handoff\"", "owner prepare_handoff");
        assert!(!extract_field(&handoff_resp, "ticket").is_empty(), "handoff ticket: {handoff_resp}");
        assert!(extract_u64_field(&handoff_resp, "expires_at") > 0, "handoff expiry: {handoff_resp}");
    }

    // HTTP handoff after create: bare prepared object, no data wrapper
    // or extras (handlers/persistent-pty.ts returns `{handoff}`).
    let (status, body) = http_post(server.port, &handoff_path, "{}");
    assert_eq!(status, 200, "POST {handoff_path} after create body: {body}");
    assert_contains(&body, "\"handoff\":{", "prepared handoff object (bare, not data-wrapped)");
    assert_contains(
        &body,
        &format!("\"directory\":\"{}\"", daemon_dir.display()),
        "handoff directory is the daemon dir",
    );
    assert_contains(&body, &format!("\"instanceID\":\"{instance_id}\""), "handoff instanceID");
    assert_contains(&body, "\"ticket\":\"", "handoff ticket");
    assert_contains(&body, "\"expiresAt\":", "handoff expiresAt");
    assert!(!body.contains("\"data\""), "no data wrapper in exact handoff: {body}");
    assert!(!body.contains("\"handoffRuns\""), "no extras in exact handoff: {body}");

    // Shutdown stops the daemon registration (upstream :566 analogue:
    // after the replacement closes, service.json is gone).
    let shutdown_path = format!("{PERSISTENT_PTY_COLLECTION}/shutdown");
    let (status, body) = http_post(server.port, &shutdown_path, "{}");
    assert_eq!(status, 204, "POST {shutdown_path} body: {body}");
    assert!(!daemon_dir.join("service.json").exists(), "service.json removed by shutdown");
    // The detached daemon process exits on shutdown (bounded poll;
    // zombie-aware: the live server never reaps it).
    wait_pid_dead(daemon_pid, "daemon after shutdown");

    let _ = std::fs::remove_file(&socket_path);
    let _ = std::fs::remove_dir_all(&pty_root);
}

// --- Detached PTY daemon survival (round 25-2) ---
//
// Root mode now spawns a separate `__pty-daemon` process owning the
// terminals: `service.json` pid is the daemon pid (never the server
// pid), a daemon-socket `write` reaches the terminal, the WS connect
// bridge replays/streams through the daemon `subscribe` stream, and
// the terminal + replay ring survive a server SIGKILL — a restarted
// server on the same DB/root adopts the survivor via list/snapshot.

/// Spawn variant reusing an explicit directory + DB (restart tests)
/// with `OPENCODE_RUST_PTY_ROOT` set; files are kept on Drop.
fn start_server_with_db_and_pty_root(directory: PathBuf, db_path: PathBuf, pty_root: &std::path::Path) -> Server {
    let serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    std::fs::create_dir_all(&directory).expect("create temp directory for root-mode server");
    let child = Command::new(env!("CARGO_BIN_EXE_opencode-rust"))
        .env("OPENCODE_RUST_PORT", PORT.to_string())
        .env("OPENCODE_RUST_HOST", HOST)
        .env("OPENCODE_RUST_DB", &db_path)
        .env("OPENCODE_RUST_DIRECTORY", &directory)
        .env("OPENCODE_RUST_PTY_ROOT", pty_root)
        .env_remove("OPENCODE_RUST_PTY_HANDOFF_DIRECTORY")
        .env_remove("OPENCODE_RUST_PTY_HANDOFF_INSTANCE_ID")
        .env_remove("OPENCODE_RUST_PTY_HANDOFF_TICKET")
        .env_remove("OPENCODE_RUST_PTY_HANDOFF_EXPIRES_AT")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn opencode-rust binary (db+root variant)");
    let mut server = Server {
        child,
        port: PORT,
        directory,
        db_path,
        keep_db: true,
        _serial: serial,
    };
    server.wait_until_ready();
    server
}

/// Best-effort detached-daemon shutdown on drop, so a panicking test
/// never leaks a resident daemon (which would inherit harness fds).
struct DaemonGuard {
    socket_path: PathBuf,
    token: String,
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        use std::os::unix::net::UnixStream;
        if let Ok(mut stream) = UnixStream::connect(&self.socket_path) {
            let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
            write_unix_frame(
                &mut stream,
                &format!("{{\"token\":\"{}\",\"request\":{{\"op\":\"shutdown\"}}}}", self.token),
            );
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut header = [0u8; 4];
            let _ = stream.read_exact(&mut header);
        }
    }
}

fn daemon_socket_request(socket_path: &std::path::Path, token: &str, request: &str) -> String {
    use std::os::unix::net::UnixStream;
    let mut stream = UnixStream::connect(socket_path).expect("connect daemon socket");
    stream.set_read_timeout(Some(Duration::from_secs(5))).expect("socket read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("socket write timeout");
    write_unix_frame(&mut stream, &format!("{{\"token\":\"{token}\",\"request\":{request}}}"));
    read_unix_frame(&mut stream)
}

fn read_root_service_json(pty_root: &std::path::Path) -> (u32, PathBuf, String) {
    let entries: Vec<PathBuf> = std::fs::read_dir(pty_root)
        .expect("pty root exists")
        .map(|e| e.expect("root entry").path())
        .collect();
    assert_eq!(entries.len(), 1, "exactly one daemon directory: {entries:?}");
    let service = std::fs::read_to_string(entries[0].join("service.json")).expect("service.json");
    (
        extract_u64_field(&service, "pid") as u32,
        PathBuf::from(extract_string_field_spaced(&service, "socket")),
        extract_string_field_spaced(&service, "token"),
    )
}

fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    // A zombie still has a /proc entry until its parent reaps it
    // (the server never waits on the detached daemon), so an exited
    // daemon whose parent is the still-running server shows up here.
    // Count zombies as dead; check the stat state field after comm.
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let after_comm = stat.rsplit(')').next().unwrap_or_default();
    after_comm.split_whitespace().next() != Some("Z")
}

fn wait_pid_dead(pid: u32, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while pid_alive(pid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!pid_alive(pid), "{what} pid {pid} exited");
}

fn persistent_num(id: &str) -> u64 {
    id.strip_prefix("pty_persistent_")
        .expect("persistent id prefix")
        .parse()
        .expect("persistent numeric suffix")
}

/// Root mode: `service.json` pid is the detached daemon (via a
/// `__pty-daemon` process), ≠ server pid; a daemon-socket `write`
/// reaches the terminal; HTTP snapshot and the WS subscribe bridge
/// both observe the terminal's output and input round-trips.
#[test]
fn persistent_pty_root_daemon_pid_differs_and_socket_write_and_ws_bridge() {
    let suffix = unique_suffix();
    let pty_root = std::env::temp_dir().join(format!("opencode-rust-pty-root-{suffix}"));
    let _ = std::fs::remove_dir_all(&pty_root);
    let server = start_server_with_pty_root(&pty_root);
    let server_pid = server.child.id();
    let dir = server.directory.display().to_string();

    let id = create_persistent_pty_with_script(server.port, &dir, "printf root-daemon-ready; exec cat", "root-daemon");
    wait_for_snapshot_text(server.port, &id, "root-daemon-ready");

    let (daemon_pid, socket_path, token) = read_root_service_json(&pty_root);
    assert_ne!(daemon_pid, server_pid, "daemon pid differs from server pid");
    assert!(pid_alive(daemon_pid), "daemon pid alive: {daemon_pid}");
    let guard = DaemonGuard {
        socket_path: socket_path.clone(),
        token: token.clone(),
    };

    // Daemon-socket `write` op reaches the cat child.
    let num = persistent_num(&id);
    let resp = daemon_socket_request(
        &socket_path,
        &token,
        &format!("{{\"op\":\"write\",\"id\":{num},\"data\":\"via-daemon-socket\\n\"}}"),
    );
    assert_contains(&resp, "\"type\":\"ok\"", "daemon write ok");
    wait_for_snapshot_text(server.port, &id, "via-daemon-socket");

    // WS connect in root mode bridges the daemon subscribe stream:
    // replay first, then live input echo.
    let ticket = mint_persistent_connect_ticket(server.port, &id);
    let path = format!("{PERSISTENT_PTY_COLLECTION}/{id}/connect?ticket={ticket}");
    let (mut stream, _) = ws_connect(server.port, &path, &[]);
    let received = ws_recv_until(&mut stream, "root-daemon-ready", Duration::from_secs(5));
    assert!(
        received.contains("root-daemon-ready"),
        "ws replay via daemon subscribe: {received:?}"
    );
    ws_send_text(&mut stream, "via-ws-bridge\n");
    let received = ws_recv_until(&mut stream, "via-ws-bridge", Duration::from_secs(5));
    assert!(received.contains("via-ws-bridge"), "ws input via daemon write: {received:?}");
    ws_send_close(&mut stream);
    drop(stream);

    // Detach does not kill the daemon-owned terminal.
    wait_for_snapshot_text(server.port, &id, "via-ws-bridge");

    let path = format!("{PERSISTENT_PTY_COLLECTION}/{id}");
    let (status, body) = http_delete(server.port, &path);
    assert_eq!(status, 204, "DELETE {path} body: {body}");

    drop(guard);
    wait_pid_dead(daemon_pid, "daemon after guard shutdown");
    let _ = std::fs::remove_dir_all(&pty_root);
}

/// Server-kill survival (upstream test 6 core): a root-mode `cat`
/// terminal and its replay output survive the server's SIGKILL
/// because the detached daemon owns them; a restarted server with
/// the same DB + pty root adopts the survivor (list contains it,
/// snapshot shows pre-kill output, info pid/status unchanged-next).
#[test]
fn persistent_pty_root_terminal_survives_server_sigkill_and_readopted() {
    let suffix = unique_suffix();
    let directory = std::env::temp_dir().join(format!("opencode-rust-official-pty-{suffix}"));
    let db_path = std::env::temp_dir().join(format!("opencode-rust-official-pty-{suffix}.db"));
    let pty_root = std::env::temp_dir().join(format!("opencode-rust-pty-root-{suffix}"));
    let _ = std::fs::remove_dir_all(&pty_root);
    let _ = std::fs::remove_dir_all(&directory);

    let mut server1 = start_server_with_db_and_pty_root(directory.clone(), db_path.clone(), &pty_root);
    let server1_pid = server1.child.id();
    let dir = directory.display().to_string();
    let id = create_persistent_pty_with_script(server1.port, &dir, "printf before-kill-marker; exec cat", "survivor");
    wait_for_snapshot_text(server1.port, &id, "before-kill-marker");

    let info_path = format!("{PERSISTENT_PTY_COLLECTION}/{id}");
    let (status, body) = http_get(server1.port, &info_path);
    assert_eq!(status, 200, "GET {info_path} body: {body}");
    let terminal_pid = extract_u64_field(&body, "pid") as u32;
    assert!(
        terminal_pid > 0 && terminal_pid != server1_pid,
        "terminal pid {terminal_pid} (server {server1_pid})"
    );

    let (daemon_pid, socket_path, token) = read_root_service_json(&pty_root);
    assert_ne!(daemon_pid, server1_pid, "daemon pid differs from first server pid");
    let num = persistent_num(&id);
    let resp = daemon_socket_request(
        &socket_path,
        &token,
        &format!("{{\"op\":\"write\",\"id\":{num},\"data\":\"survived-in-ring\\n\"}}"),
    );
    assert_contains(&resp, "\"type\":\"ok\"", "pre-kill daemon write ok");
    wait_for_snapshot_text(server1.port, &id, "survived-in-ring");

    // SIGKILL the server (Child::kill is SIGKILL on unix) and reap.
    // The detached daemon and its cat child must both survive.
    server1.child.kill().expect("SIGKILL first server");
    let _ = server1.child.wait();
    drop(server1);
    assert!(pid_alive(daemon_pid), "daemon {daemon_pid} survives server SIGKILL");
    assert!(pid_alive(terminal_pid), "terminal cat {terminal_pid} survives server SIGKILL");
    // Clean up the socket guard only at the very end; keep a handle
    // so panics still shut the daemon down.
    let guard = DaemonGuard {
        socket_path: socket_path.clone(),
        token: token.clone(),
    };

    // Restarted server, same directory + DB + pty root.
    let server2 = start_server_with_db_and_pty_root(directory.clone(), db_path.clone(), &pty_root);
    assert_ne!(server2.child.id(), server1_pid, "restarted server is a new process");

    // Adoption: list contains the survivor, snapshot shows the
    // pre-kill ring output, info reports the original terminal pid.
    let list_path = persistent_pty_spec_collection();
    let (status, body) = http_get(server2.port, &list_path);
    assert_eq!(status, 200, "GET {list_path} after restart body: {body}");
    assert_contains(&body, &format!("\"id\":\"{id}\""), "restarted list adopts survivor");

    let body = wait_for_snapshot_text(server2.port, &id, "before-kill-marker");
    assert_contains(&body, "survived-in-ring", "restarted snapshot shows pre-kill ring output");

    let (status, body) = http_get(server2.port, &info_path);
    assert_eq!(status, 200, "GET {info_path} after restart body: {body}");
    assert_eq!(
        extract_u64_field(&body, "pid") as u32,
        terminal_pid,
        "adopted info pid is the survivor cat"
    );
    assert_contains(&body, "\"status\":\"running\"", "adopted terminal still running");

    // Cleanup: terminate via HTTP, shut the daemon down, reap files.
    let (status, body) = http_delete(server2.port, &info_path);
    assert_eq!(status, 204, "DELETE {info_path} body: {body}");
    drop(server2);
    drop(guard);
    wait_pid_dead(daemon_pid, "daemon after cleanup shutdown");
    wait_pid_dead(terminal_pid, "terminal after terminate");
    let _ = std::fs::remove_dir_all(&pty_root);
    let _ = std::fs::remove_dir_all(&directory);
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", db_path.display()));
    }
}

// --- Real initial winsize for sized persistent creates (R29-4) ---
//
// `docs/r29-winsize.md` §10 option b1 + `docs/r30-winsize.md`
// option d: a persistent create's cols/rows become the child's real
// initial winsize. Preferred path is a directly opened PTY pair
// (`portable-pty` master retained by the hub): the dependency's
// `pre_exec` closes inherited fds >2 before exec'ing the command,
// so no ancestor flock copy reaches the long-lived child, and
// post-spawn resize is a real ioctl (legs below). Without a master
// spawn the `script`+fd-closing-wrapper chain gives the same
// initial winsize/fd hygiene with record-only resize; without that
// chain either, the create still records its size and the child is
// a stdio pipe, so the stty leg is gated on `stty` being present in
// the *server's* PATH (inherited here).

/// Whether `program` resolves to an executable file on this test
/// process's PATH (the server inherits the same PATH).
fn path_program_present(program: &str) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let Some(path_var) = std::env::var_os("PATH") else { return false };
        std::env::split_paths(&path_var).any(|dir| {
            let candidate = dir.join(program);
            candidate.is_file() && candidate.metadata().is_ok_and(|meta| meta.permissions().mode() & 0o111 != 0)
        })
    }
    #[cfg(not(unix))]
    {
        let _ = program;
        false
    }
}

/// Symlink targets of every entry in `/proc/<pid>/fd` (Linux).
#[cfg(target_os = "linux")]
fn proc_fd_targets(pid: u32) -> Vec<String> {
    let dir = format!("/proc/{pid}/fd");
    let Ok(entries) = std::fs::read_dir(&dir) else { return Vec::new() };
    entries
        .flatten()
        .filter_map(|entry| std::fs::read_link(entry.path()).ok())
        .map(|target| target.display().to_string())
        .collect()
}

/// Direct children of `ppid` from `/proc/*/stat` (Linux).
#[cfg(target_os = "linux")]
fn proc_children(ppid: u32) -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut children = Vec::new();
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let Some(close) = stat.rfind(')') else { continue };
        let mut fields = stat[close + 1..].split_whitespace();
        let _state = fields.next();
        if fields.next().and_then(|v| v.parse::<u32>().ok()) == Some(ppid) {
            children.push(pid);
        }
    }
    children.sort_unstable();
    children
}

#[cfg(target_os = "linux")]
#[test]
fn persistent_pty_create_size_is_real_initial_winsize_and_fds_scrubbed() {
    if !path_program_present("stty") {
        return;
    }
    let server = start_server();
    let dir = server.directory.display().to_string();
    let path = persistent_pty_spec_collection();
    let create = format!(
        "{{\"command\":\"/bin/sh\",\"args\":[\"-c\",\"stty size; exec cat\"],\"cwd\":\"{dir}\",\"sessionID\":\"{PERSISTENT_PTY_SESSION_ID}\",\"title\":\"winsize\",\"env\":{{}},\"size\":{{\"cols\":123,\"rows\":37}}}}"
    );
    let (status, body) = http_post(server.port, &path, &create);
    assert_eq!(status, 200, "POST {path} sized create body: {body}");
    let id = extract_field(&body, "id");
    assert!(id.starts_with("pty_persistent_"), "persistent id prefix: {id}");
    assert_contains(&body, "\"cols\":123", "sized create records cols");
    assert_contains(&body, "\"rows\":37", "sized create records rows");

    // The child observed the real initial winsize: `stty size` inside
    // the PTY printed "<rows> <cols>" before exec'ing cat.
    wait_for_snapshot_text(server.port, &id, "37 123");

    // Fd hygiene: the direct child (the Info pid — the command
    // itself on the master path, `script` on the fallback chain)
    // nor any of its children may hold an inherited ancestor fd —
    // under the flock-wrapped test run that is the harness lock
    // copy, which would otherwise block later flock runs forever.
    // Entry counts stay at the small stdio/pty complement.
    let info_path = format!("{PERSISTENT_PTY_COLLECTION}/{id}");
    let (status, body) = http_get(server.port, &info_path);
    assert_eq!(status, 200, "GET {info_path} body: {body}");
    let child_pid = extract_u64_field(&body, "pid") as u32;
    assert!(child_pid > 0, "sized create pid is a live direct child: {body}");

    let child_fds = proc_fd_targets(child_pid);
    assert!(
        child_fds.len() <= 8,
        "direct child fd count is the small stdio/pty complement (got {}): {child_fds:?}",
        child_fds.len()
    );
    assert!(
        child_fds.iter().all(|target| !target.contains("cargo-bench.lock")),
        "direct child holds no harness flock copy: {child_fds:?}"
    );

    let children = proc_children(child_pid);
    for child_pid in &children {
        let child_fds = proc_fd_targets(*child_pid);
        assert!(
            child_fds.len() <= 6,
            "command child {child_pid} fd count is the small stdio complement (got {}): {child_fds:?}",
            child_fds.len()
        );
        assert!(
            child_fds.iter().all(|target| !target.contains("cargo-bench.lock")),
            "command child {child_pid} holds no harness flock copy: {child_fds:?}"
        );
    }

    let (status, body) = http_delete(server.port, &info_path);
    assert_eq!(status, 204, "DELETE {info_path} body: {body}");
}

// --- Real post-spawn resize (R30-4, `docs/r30-winsize.md` option d) ---
//
// Upstream `pty-transport.test.ts:98-100`: resize to {rows:31,
// cols:93}, send "size\n", expect the child to report "31 93".
// Delivery channels differ by surface in this port: the ordinary
// transport carries resize as a WS JSON frame (`parse_resize` in
// `ws_handler`; the HTTP `pty.update` route is still a shape stub
// in `routes_misc.rs`, outside this round's files), while the
// persistent surface uses HTTP `persistent_update` ->
// `PtyHub::resize` -> `PtyHandle::set_size`. Both now perform a
// real `TIOCSWINSZ` on master-backed spawns, which the loop child
// (`while read; do stty size; done`) observes directly. On fallback
// spawns (no master) resize stays record-only and these legs fail
// by design — that is the pinned divergence they exist to catch.

/// Ordinary transport leg: WS resize frame -> running child reports
/// the new winsize via `stty size` (`31 93` after 93x31).
#[test]
fn ordinary_pty_resize_frame_changes_child_winsize() {
    if !path_program_present("stty") {
        return;
    }
    let server = start_server();
    let dir = server.directory.display().to_string();
    let create = format!(
        "{{\"command\":\"/bin/sh\",\"args\":[\"-c\",\"while IFS= read -r l; do stty size; done\"],\"cwd\":\"{dir}\",\"title\":\"resize-leg\"}}"
    );
    let (status, body) = http_post(server.port, "/api/pty", &create);
    assert_eq!(status, 200, "POST /api/pty (resize leg) body: {body}");
    let id = extract_field(&body, "id");
    let ticket = mint_ordinary_connect_ticket(server.port, &id);
    let path = format!("/api/pty/{id}/connect?ticket={ticket}");
    let (mut stream, _) = ws_connect(server.port, &path, &[]);

    // Initial winsize is the ws_handler spawn size (80x24).
    ws_send_text(&mut stream, "x\n");
    let received = ws_recv_until(&mut stream, "24 80", Duration::from_secs(5));
    assert!(received.contains("24 80"), "initial winsize observed by child: {received:?}");

    // Resize frame: applied as a real ioctl, never forwarded to stdin.
    ws_send_text(&mut stream, "{\"cols\":93,\"rows\":31}");
    ws_send_text(&mut stream, "y\n");
    let received = ws_recv_until(&mut stream, "31 93", Duration::from_secs(5));
    assert!(received.contains("31 93"), "post-resize winsize observed by child: {received:?}");
    assert!(
        !received.contains("{\"cols\""),
        "resize frame was not forwarded to the shell stdin: {received:?}"
    );
    drop(stream);
}

/// Persistent leg: HTTP `persistent_update` size -> hub resize ->
/// running child reports the new winsize via `stty size` when fed
/// another line over the attached socket.
#[test]
fn persistent_pty_update_resize_changes_child_winsize() {
    if !path_program_present("stty") {
        return;
    }
    let server = start_server();
    let dir = server.directory.display().to_string();
    let id = create_persistent_pty_with_script(server.port, &dir, "while IFS= read -r l; do stty size; done", "winsize-resize");
    let ticket = mint_persistent_connect_ticket(server.port, &id);
    let path = format!("{PERSISTENT_PTY_COLLECTION}/{id}/connect?ticket={ticket}");
    let (mut stream, _) = ws_connect(server.port, &path, &[]);
    // Wait for the attach handshake before sending (early input is
    // dropped by design, R28-1).
    let received = ws_recv_until(&mut stream, "attached", Duration::from_secs(5));
    assert!(received.contains("attached"), "attach handshake received: {received:?}");

    ws_send_text(&mut stream, "x\n");
    let received = ws_recv_until(&mut stream, "24 80", Duration::from_secs(5));
    assert!(
        received.contains("24 80"),
        "initial winsize observed by persistent child: {received:?}"
    );

    let info_path = format!("{PERSISTENT_PTY_COLLECTION}/{id}");
    let (status, body) = http_put(server.port, &info_path, "{\"size\":{\"cols\":93,\"rows\":31}}");
    assert_eq!(status, 200, "PUT {info_path} resize body: {body}");
    assert_contains(&body, "\"cols\":93", "persistent resize records cols");
    assert_contains(&body, "\"rows\":31", "persistent resize records rows");

    ws_send_text(&mut stream, "y\n");
    let received = ws_recv_until(&mut stream, "31 93", Duration::from_secs(5));
    assert!(
        received.contains("31 93"),
        "post-resize winsize observed by persistent child: {received:?}"
    );
    ws_send_close(&mut stream);
    drop(stream);

    let (status, body) = http_delete(server.port, &info_path);
    assert_eq!(status, 204, "DELETE {info_path} body: {body}");
}
