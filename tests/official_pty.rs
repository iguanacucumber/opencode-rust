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
//! std-only WebSocket client in the round-9 section below.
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
    try_http_request_with_header(method, port, path, body, None)
}

fn try_http_request_with_header(
    method: &str,
    port: u16,
    path: &str,
    body: Option<&str>,
    extra_header: Option<&str>,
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
    if let Some(header) = extra_header {
        request.push_str(header);
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    request.push_str(payload);

    stream.write_all(request.as_bytes())?;
    let raw = read_response(&mut stream)?;
    parse_response(&raw)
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
    assert_contains(&body, "\"branch\":{}", "vcs_info branch shape");
    assert_contains(&body, "\"location\"", "vcs_info location wrapper");
    assert_contains(&body, &format!("\"directory\":\"{dir}\""), "vcs_info directory");

    let (status, body) = http_get(server.port, "/api/vcs/status");
    assert_eq!(status, 200, "GET /api/vcs/status body: {body}");
    assert_contains(&body, "\"files\":[]", "vcs_status files shape");

    let (status, body) = http_get(server.port, "/api/vcs/branch");
    assert_eq!(status, 200, "GET /api/vcs/branch body: {body}");
    assert_contains(&body, "\"data\":[]", "vcs_branches empty list shape");
}

/// Upstream `vcs.test.ts:13-63` POSTs `/api/vcs/init` expecting 204, a real
/// `.git`, and a refreshed location. The local route is the `accept_empty`
/// stub (200, `data: {}`), so only the post-init reads are shape-checked:
/// status/branch still answer with their stub shapes.
#[test]
fn vcs_init_then_status_and_branch_shapes() {
    let server = start_server();

    let (status, body) = http_post(server.port, "/api/vcs/init", "{}");
    assert_eq!(status, 200, "POST /api/vcs/init (stub) body: {body}");
    assert_contains(&body, "\"data\":{}", "vcs_init stub shape");

    let (status, body) = http_get(server.port, "/api/vcs/status");
    assert_eq!(status, 200, "GET /api/vcs/status after init body: {body}");
    assert_contains(&body, "\"files\":[]", "vcs_status after init");

    let (status, body) = http_get(server.port, "/api/vcs/branch");
    assert_eq!(status, 200, "GET /api/vcs/branch after init body: {body}");
    assert_contains(&body, "\"data\":[]", "vcs_branches after init");
}

// --- /api/worktree (worktree.test.ts) ---

/// Upstream `worktree.test.ts` lists saved inventory keyed by `projectID`
/// (unknown project -> 404 at line 37-38, legacy location param -> 400).
/// The local stub ignores query params and always answers an empty located
/// list; refresh is a 204 stub. Real discovery/removal is not ported here.
#[test]
fn worktree_list_shape() {
    let server = start_server();

    let (status, body) = http_get(server.port, "/api/worktree");
    assert_eq!(status, 200, "GET /api/worktree body: {body}");
    assert_contains(&body, "\"data\":[]", "worktree list shape");
    assert_contains(&body, "\"location\"", "worktree list wrapper");

    let (status, body) = http_post(server.port, "/api/worktree/refresh", "{}");
    assert_eq!(status, 204, "POST /api/worktree/refresh body: {body}");

    let (status, body) = http_get(server.port, "/api/worktree");
    assert_eq!(status, 200, "GET /api/worktree after refresh body: {body}");
    assert_contains(&body, "\"data\":[]", "worktree list after refresh");
}

// --- /api/pty CRUD shape stubs (pty-transport.test.ts, fetch.test.ts) ---

/// `routes_misc` synthesizes PTY shapes without storing processes:
/// create -> `status: "running"`, `pid: 0`, echoing title/command/args/cwd;
/// get/update -> `status: "exited"`; delete -> 204; connect-token ->
/// `{"ticket": "ticket_...", "expires_in": 300}`. Upstream drives a real
/// `/bin/sh` over a websocket (see ignored transport cases below).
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
    assert_contains(&body, "\"pid\":0", "pty create pid stub");

    let path = format!("/api/pty/{id}");
    let (status, body) = http_get(server.port, &path);
    assert_eq!(status, 200, "GET {path} body: {body}");
    assert_contains(&body, &format!("\"id\":\"{id}\""), "pty get id");
    assert_contains(&body, "\"status\":\"exited\"", "pty get status stub");

    let (status, body) = http_put(server.port, &path, "{\"title\":\"renamed\"}");
    assert_eq!(status, 200, "PUT {path} body: {body}");
    assert_contains(&body, "\"title\":\"renamed\"", "pty update title");
    assert_contains(&body, "\"status\":\"exited\"", "pty update status stub");

    let token_path = format!("/api/pty/{id}/connect-token");
    let (status, body) = http_post(server.port, &token_path, "{}");
    assert_eq!(status, 200, "POST {token_path} body: {body}");
    let ticket = extract_field(&body, "ticket");
    assert!(ticket.starts_with("ticket_"), "ticket prefix: {ticket}");
    assert_contains(&body, "\"expires_in\":300", "pty connect-token expiry");

    let (status, body) = http_delete(server.port, &path);
    assert_eq!(status, 204, "DELETE {path} body: {body}");
}

// --- /api/pty HTTP surface, granular (round 4) ---
//
// Granted cases split out of `pty_crud_shape_stubs` above. Upstream
// shapes are cited inline; where the stateless stubs in `routes_misc.rs`
// diverge from upstream the verified stub shape is asserted and the
// divergence flagged — flip those assertions when the hub wiring in
// docs/r4-pty-notes.md (item 2) lands. WS frame behaviour stays in the
// ignored cases below.

/// Create echoes command/args/cwd/title under a located `data` wrapper,
/// with a fresh `pty_...` id and `status: "running"`
/// (pty-transport.test.ts:36 create; fetch.test.ts POST /api/pty ->
/// `{data: {id}}`). `pid: 0` is the stub: the HTTP plane spawns nothing.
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
    assert_contains(&body, "\"pid\":0", "pty create pid stub");
}

/// Defaults: an empty create body echoes `title: "pty"`, `command: ""`,
/// `args: []`, and the server directory as cwd (routes_misc `pty_create`
/// fallbacks), and successive creates mint distinct ids.
#[test]
fn pty_create_defaults_and_distinct_ids() {
    let server = start_server();
    let dir = server.directory.display().to_string();

    let (status, body) = http_post(server.port, "/api/pty", "{}");
    assert_eq!(status, 200, "POST /api/pty defaults body: {body}");
    let first = extract_field(&body, "id");
    assert!(first.starts_with("pty_"), "pty default id prefix: {first}");
    assert_contains(&body, "\"title\":\"pty\"", "pty create default title");
    assert_contains(&body, "\"command\":\"\"", "pty create default command");
    assert_contains(&body, "\"args\":[]", "pty create default args");
    assert_contains(&body, &format!("\"cwd\":\"{dir}\""), "pty create default cwd is server directory");
    assert_contains(&body, "\"status\":\"running\"", "pty create default status");

    let (status, body) = http_post(server.port, "/api/pty", "{}");
    assert_eq!(status, 200, "POST /api/pty second body: {body}");
    let second = extract_field(&body, "id");
    assert_ne!(first, second, "successive pty creates must mint distinct ids");
}

/// List after create. Upstream lists live terminals, so the created id
/// should appear here; the local `list_pty` stub is stateless and always
/// answers `data: []` (divergence flagged — flip to contains-created
/// when hub-backed listing lands).
#[test]
fn pty_list_shape_after_create_stub_retains_nothing() {
    let server = start_server();
    let dir = server.directory.display().to_string();

    let (status, body) = http_get(server.port, "/api/pty");
    assert_eq!(status, 200, "GET /api/pty before create body: {body}");
    assert_contains(&body, "\"data\":[]", "pty list before create");

    let create = format!("{{\"command\":\"/bin/sh\",\"args\":[\"-c\",\"sleep 30\"],\"cwd\":\"{dir}\"}}");
    let (status, body) = http_post(server.port, "/api/pty", &create);
    assert_eq!(status, 200, "POST /api/pty body: {body}");
    let id = extract_field(&body, "id");
    assert!(id.starts_with("pty_"), "pty id prefix: {id}");

    let (status, body) = http_get(server.port, "/api/pty");
    assert_eq!(status, 200, "GET /api/pty after create body: {body}");
    assert_contains(&body, "\"location\"", "pty list location wrapper");
    assert_contains(
        &body,
        "\"data\":[]",
        "pty list stub after create (upstream would contain the created id)",
    );
}

/// Connect-token shape: located `{ticket: "ticket_...", expires_in: 300}`
/// (fetch.test.ts POST /api/pty/{id}/connect-token -> `{data: {ticket}}`;
/// pty-transport.test.ts:50 consumes `token.data.ticket`). The stub mints
/// without storing, so no consumption is asserted here — that needs the
/// WS connect route (ignored cases below). Successive mints differ.
#[test]
fn pty_connect_token_shape() {
    let server = start_server();
    let dir = server.directory.display().to_string();

    let create = format!("{{\"command\":\"/bin/sh\",\"cwd\":\"{dir}\"}}");
    let (status, body) = http_post(server.port, "/api/pty", &create);
    assert_eq!(status, 200, "POST /api/pty body: {body}");
    let id = extract_field(&body, "id");

    let token_path = format!("/api/pty/{id}/connect-token");
    let (status, body) = http_post(server.port, &token_path, "{}");
    assert_eq!(status, 200, "POST {token_path} body: {body}");
    let ticket = extract_field(&body, "ticket");
    assert!(ticket.starts_with("ticket_"), "ticket prefix: {ticket}");
    assert_contains(&body, "\"expires_in\":300", "pty connect-token expires_in");
    assert_contains(&body, "\"location\"", "pty connect-token location wrapper");

    let (status, body) = http_post(server.port, &token_path, "{}");
    assert_eq!(status, 200, "POST {token_path} again body: {body}");
    let second = extract_field(&body, "ticket");
    assert_ne!(ticket, second, "successive connect-tokens must differ");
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
/// terminal instead GETs 200 "exited", pty-transport.test.ts:114). The
/// stub `pty_get` synthesizes 200 "exited" for any id — deleted or
/// never-created alike — so that verified shape is asserted here and
/// the 404 divergence flagged.
#[test]
fn pty_delete_then_get_stub_shape() {
    let server = start_server();
    let dir = server.directory.display().to_string();

    let create = format!("{{\"command\":\"/bin/sh\",\"cwd\":\"{dir}\"}}");
    let (status, body) = http_post(server.port, "/api/pty", &create);
    assert_eq!(status, 200, "POST /api/pty body: {body}");
    let id = extract_field(&body, "id");

    let path = format!("/api/pty/{id}");
    let (status, body) = http_delete(server.port, &path);
    assert_eq!(status, 204, "DELETE {path} body: {body}");

    let (status, body) = http_get(server.port, &path);
    assert_eq!(status, 200, "GET {path} after delete (stub) body: {body}");
    assert_contains(&body, &format!("\"id\":\"{id}\""), "pty get after delete id echo");
    assert_contains(&body, "\"status\":\"exited\"", "pty get after delete status stub");

    let missing = "/api/pty/pty_doesnotexist";
    let (status, body) = http_get(server.port, missing);
    assert_eq!(status, 200, "GET {missing} (stub) body: {body}");
    assert_contains(&body, "\"id\":\"pty_doesnotexist\"", "pty get unknown id echo");
    assert_contains(&body, "\"status\":\"exited\"", "pty get unknown status stub");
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
// * `persistent_handoff` -> 200 `{"handoff":null,"data":{"handoff":null}}`
//   (both bare and data-wrapped spellings carried); asserting the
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
    assert_contains(&body, "\"id\":\"bash\"", "config shell bash entry");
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
// stdout/stderr chunks back as text/binary frames). The advanced
// pty-socket / pty-transport cases stay `#[ignore]`d below; only the
// basic upgrade and echo round-trip are active here.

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

/// Sends one masked text frame (FIN + opcode 1, fixed [`WS_MASK`]):
/// payload length in 7-bit / 16-bit / 64-bit form, payload XOR-masked.
pub fn ws_send_text(stream: &mut TcpStream, text: &str) {
    let payload = text.as_bytes();
    let mut frame = Vec::with_capacity(payload.len() + 14);
    frame.push(0x81);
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

// --- WebSocket PTY transport: pending (pty-socket / pty-transport) ---

/// Upstream: pty-socket.test.ts:46 — input delivered in order, detach on
/// client close (1000).
#[test]
#[ignore = "pending: websocket pty transport"]
fn pty_socket_delivers_input_in_order_and_detaches_on_client_close() {
    panic!("pending: websocket pty transport (pty-socket.test.ts:46)");
}

/// Upstream: pty-socket.test.ts:58 — queued output written through the
/// close frame, nothing after close, then detach.
#[test]
#[ignore = "pending: websocket pty transport"]
fn pty_socket_writes_queued_output_through_close_frame_and_detaches() {
    panic!("pending: websocket pty transport (pty-socket.test.ts:58)");
}

/// Upstream: pty-socket.test.ts:70 — socket read failure while the outbox
/// drain is blocked still detaches (run dies).
#[test]
#[ignore = "pending: websocket pty transport"]
fn pty_socket_detaches_when_socket_fails_while_outbox_drain_blocked() {
    panic!("pending: websocket pty transport (pty-socket.test.ts:70)");
}

/// Upstream: pty-socket.test.ts:80 — interrupting the run detaches.
#[test]
#[ignore = "pending: websocket pty transport"]
fn pty_socket_detaches_when_interrupted() {
    panic!("pending: websocket pty transport (pty-socket.test.ts:80)");
}

/// Upstream: pty-socket.property.test.ts:234 — 300 fast-check runs:
/// ordering preserved, detach exactly once, inbound serialized after
/// onOpen and before detach, clean close succeeds / failures die /
/// interrupt honored.
#[test]
#[ignore = "pending: websocket pty transport"]
fn pty_socket_property_ordering_detach_once_and_termination() {
    panic!("pending: websocket pty transport (pty-socket.property.test.ts:234)");
}

/// Upstream: pty-transport.test.ts:13 — replay, text and binary input,
/// resize via `pty.update`, reconnect replay ending in a cursor frame,
/// quit -> close 1000, status "exited", reconnect to exited -> 4404
/// "session exited" with no frames.
#[test]
#[ignore = "pending: websocket pty transport"]
fn pty_transport_preserves_replay_text_binary_resize_reconnect_and_exit() {
    panic!("pending: websocket pty transport (pty-transport.test.ts:13)");
}

/// Upstream: pty-transport.test.ts:131 — location reload closes the socket
/// with 1012, the shell dies, and the terminal is gone.
#[test]
#[ignore = "pending: websocket pty transport"]
fn pty_transport_closes_1012_when_location_reloads() {
    panic!("pending: websocket pty transport (pty-transport.test.ts:131)");
}

/// Upstream: fetch.test.ts:275 — PTY ticket guard: invalid ticket -> 403,
/// issued ticket consumed by connect (404 after delete), replay -> 403.
#[test]
#[ignore = "pending: websocket pty transport"]
fn fetch_pty_ticket_checks_and_consumption() {
    panic!("pending: websocket pty transport (fetch.test.ts:275)");
}

// --- Persistent PTY: pending (persistent-pty / persistent-pty-handoff) ---

/// Upstream: persistent-pty.test.ts:24 — latest controlled terminal read
/// with optional line counts, invalid `lines` -> 400.
#[test]
#[ignore = "pending: websocket pty transport"]
fn persistent_pty_reads_latest_controlled_terminal_with_line_counts() {
    panic!("pending: websocket pty transport (persistent-pty.test.ts:24)");
}

/// Upstream: persistent-pty.test.ts:140 — rename/resize independently,
/// shell-set title, clearing title falls back, unknown id -> 404.
#[test]
#[ignore = "pending: websocket pty transport"]
fn persistent_pty_renames_and_resizes_independently() {
    panic!("pending: websocket pty transport (persistent-pty.test.ts:140)");
}

/// Upstream: persistent-pty.test.ts:215 — rename without a feature check
/// against a fake daemon, unknown terminal -> 404.
#[test]
#[ignore = "pending: websocket pty transport"]
fn persistent_pty_renames_without_feature_check_and_hides_unknown() {
    panic!("pending: websocket pty transport (persistent-pty.test.ts:215)");
}

/// Upstream: persistent-pty.test.ts:269 — missing / non-directory cwd is
/// rejected without starting a shell.
#[test]
#[ignore = "pending: websocket pty transport"]
fn persistent_pty_rejects_missing_or_non_directory_cwd() {
    panic!("pending: websocket pty transport (persistent-pty.test.ts:269)");
}

/// Upstream: persistent-pty.test.ts:318 — two persistent terminals for one
/// session through the client API.
#[test]
#[ignore = "pending: websocket pty transport"]
fn persistent_pty_creates_two_terminals_for_one_session() {
    panic!("pending: websocket pty transport (persistent-pty.test.ts:318)");
}

/// Upstream: persistent-pty.test.ts:490 — servers sharing a database are
/// isolated; terminals survive only through explicit restart handoff.
#[test]
#[ignore = "pending: websocket pty transport"]
fn persistent_pty_isolates_servers_and_preserves_only_via_explicit_handoff() {
    panic!("pending: websocket pty transport (persistent-pty.test.ts:490)");
}

/// Upstream: persistent-pty.test.ts:571 — restart boots fresh when the
/// handed-off registration is gone.
#[test]
#[ignore = "pending: websocket pty transport"]
fn persistent_pty_boots_fresh_when_handed_off_registration_gone() {
    panic!("pending: websocket pty transport (persistent-pty.test.ts:571)");
}

/// Upstream: persistent-pty-handoff.test.ts:27 — handoff marked in flight,
/// Code Mode prepare hook runs before the daemon call even when no daemon
/// answers (`{ handoff: null }`).
#[test]
#[ignore = "pending: websocket pty transport"]
fn handoff_marks_in_flight_and_runs_hook_when_no_daemon_answers() {
    panic!("pending: websocket pty transport (persistent-pty-handoff.test.ts:27)");
}

/// Upstream: persistent-pty-handoff.test.ts:45 — daemon failure clears the
/// signal and a retry may succeed.
#[test]
#[ignore = "pending: websocket pty transport"]
fn handoff_clears_signal_and_allows_retry_on_daemon_failure() {
    panic!("pending: websocket pty transport (persistent-pty-handoff.test.ts:45)");
}

/// Upstream: persistent-pty-handoff.test.ts:63 — signal cleared before the
/// scripts saved by a failed handoff are discarded.
#[test]
#[ignore = "pending: websocket pty transport"]
fn handoff_clears_signal_before_discarding_failed_scripts() {
    panic!("pending: websocket pty transport (persistent-pty-handoff.test.ts:63)");
}

/// Upstream: persistent-pty-handoff.test.ts:90 — scripts saved by a
/// successful handoff are kept.
#[test]
#[ignore = "pending: websocket pty transport"]
fn handoff_keeps_scripts_saved_by_successful_handoff() {
    panic!("pending: websocket pty transport (persistent-pty-handoff.test.ts:90)");
}

/// Upstream: persistent-pty-handoff.test.ts:105 — explicit timeout caps a
/// hanging daemon handoff and clears the signal.
#[test]
#[ignore = "pending: websocket pty transport"]
fn handoff_caps_slow_daemon_and_clears_signal_on_timeout() {
    panic!("pending: websocket pty transport (persistent-pty-handoff.test.ts:105)");
}

/// Upstream: persistent-pty-handoff.test.ts:120 — `timeout: null` leaves a
/// slow daemon handoff uncapped when no Code Mode budget applies.
#[test]
#[ignore = "pending: websocket pty transport"]
fn handoff_leaves_slow_daemon_uncapped_without_code_mode_budget() {
    panic!("pending: websocket pty transport (persistent-pty-handoff.test.ts:120)");
}

/// Upstream: persistent-pty-handoff.test.ts:138 — no prepared scripts means
/// no cap, even past the default budget.
#[test]
#[ignore = "pending: websocket pty transport"]
fn handoff_leaves_slow_daemon_uncapped_when_no_scripts_prepared() {
    panic!("pending: websocket pty transport (persistent-pty-handoff.test.ts:138)");
}

/// Upstream: persistent-pty-handoff.test.ts:157 — default cap applies once
/// Code Mode prepared scripts.
#[test]
#[ignore = "pending: websocket pty transport"]
fn handoff_caps_by_default_when_code_mode_prepared_scripts() {
    panic!("pending: websocket pty transport (persistent-pty-handoff.test.ts:157)");
}

/// Upstream: persistent-pty-handoff.test.ts:170 — concurrent requests are
/// single-flighted (daemon called once).
#[test]
#[ignore = "pending: websocket pty transport"]
fn handoff_single_flights_concurrent_requests() {
    panic!("pending: websocket pty transport (persistent-pty-handoff.test.ts:170)");
}

/// Upstream: persistent-pty-handoff.test.ts:197 — shutdown clears the
/// signal before cancelling scripts a handoff saved (client fallback).
#[test]
#[ignore = "pending: websocket pty transport"]
fn handoff_shutdown_clears_signal_before_cancelling_saved_scripts() {
    panic!("pending: websocket pty transport (persistent-pty-handoff.test.ts:197)");
}

/// Upstream: persistent-pty-handoff.test.ts:213 — shutdown clears the
/// signal; a later request prepares a fresh handoff.
#[test]
#[ignore = "pending: websocket pty transport"]
fn handoff_shutdown_clears_signal_and_later_request_prepares_new() {
    panic!("pending: websocket pty transport (persistent-pty-handoff.test.ts:213)");
}
