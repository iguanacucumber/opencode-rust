//! Std-only port of the A-class experimental shapes already stubbed by
//! the Rust server, against upstream `packages/server/test/`.
//!
//! Classification (A/B/C for all 69 upstream server tests) and the
//! stub-vs-upstream divergences pinned here are documented in
//! `docs/official-classification.md`. The four `*_stub_shape` tests
//! below pin the earliest landed shapes; the five un-ignored ports
//! after them (env-secret gating+CRUD, automation create/run,
//! heap-dump snapshots, push device CRUD, space SSE) assert the
//! landed `src/routes_misc.rs` / `src/space.rs` / `src/main.rs`
//! event-stream behaviour end to end, with the upstream assertions
//! they deliberately exclude called out in each doc comment.
//! Remaining `#[ignore]`d tests either fail a stated first HTTP
//! assertion against the stub routes, or need TS internals (Effect
//! services, plugins, workerd, Iroh) with that first unreachable
//! assertion and the missing Rust piece cited.
//!
//! No external crates: spawn `CARGO_BIN_EXE_opencode-rust` and speak
//! HTTP/1.1 over raw `TcpStream`s, mirroring `tests/conformance.rs`.

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PORT: u16 = 14219;
const HOST: &str = "127.0.0.1";

/// Serializes tests in this binary: every test binds the same fixed
/// `PORT`, so holding this lock for a server's whole lifetime keeps the
/// servers strictly sequential.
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

fn spawn_server_child(directory: &std::path::Path, db_path: &std::path::Path, password: Option<&str>) -> Child {
    spawn_server_child_env(directory, db_path, password, &[])
}

fn spawn_server_child_env(
    directory: &std::path::Path,
    db_path: &std::path::Path,
    password: Option<&str>,
    extra_envs: &[(&str, &str)],
) -> Child {
    let mut command = Command::new(env!("CARGO_BIN_EXE_opencode-rust"));
    command
        .env("OPENCODE_RUST_PORT", PORT.to_string())
        .env("OPENCODE_RUST_HOST", HOST)
        .env("OPENCODE_RUST_DB", db_path)
        .env("OPENCODE_RUST_DIRECTORY", directory)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    match password {
        Some(password) => {
            command.env("OPENCODE_RUST_PASSWORD", password);
        }
        None => {
            command.env_remove("OPENCODE_RUST_PASSWORD");
        }
    }
    for (key, value) in extra_envs {
        command.env(key, value);
    }
    command.spawn().expect("spawn opencode-rust binary")
}

fn start_server() -> Server {
    start_server_inner(None)
}

/// Spawn variant setting `OPENCODE_RUST_PASSWORD` on the child so the
/// password gate is engaged (pattern: `official_security.rs`).
/// `wait_until_ready` accepts the resulting unauthenticated 401.
fn start_server_with_password(password: &str) -> Server {
    start_server_inner(Some(password))
}

/// R66: workerd-profile spawn (`OPENCODE_RUST_PROFILE=workerd`
/// with the upstream test version string), mirroring the spawn
/// env in `tests/workerd_profile.rs`.
fn start_server_workerd_profile() -> Server {
    start_server_inner_env(
        Some("secret"),
        &[("OPENCODE_RUST_PROFILE", "workerd"), ("OPENCODE_RUST_VERSION", "workerd-test")],
    )
}

fn start_server_inner(password: Option<&str>) -> Server {
    start_server_inner_env(password, &[])
}

fn start_server_inner_env(password: Option<&str>, extra_envs: &[(&str, &str)]) -> Server {
    let serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let suffix = unique_suffix();
    let directory = std::env::temp_dir().join(format!("opencode-rust-official-experimental-{suffix}"));
    std::fs::create_dir_all(&directory).expect("create temp directory for official-experimental server");
    let db_path = std::env::temp_dir().join(format!("opencode-rust-official-experimental-{suffix}.db"));

    let child = spawn_server_child_env(&directory, &db_path, password, extra_envs);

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

/// Spawn variant with `OPENCODE_RUST_PORT=0` (upstream options accepts
/// ephemeral port 0): stdout is piped so the caller can parse the bound
/// port from the listening log line. Returns the child plus its temp
/// paths for cleanup; caller holds `SERIAL` for the child's lifetime.
fn spawn_with_env_port0() -> (Child, PathBuf, PathBuf) {
    let suffix = unique_suffix();
    let directory = std::env::temp_dir().join(format!("opencode-rust-official-experimental-port0-{suffix}"));
    std::fs::create_dir_all(&directory).expect("create temp directory for port0 spawn");
    let db_path = std::env::temp_dir().join(format!("opencode-rust-official-experimental-port0-{suffix}.db"));
    let child = Command::new(env!("CARGO_BIN_EXE_opencode-rust"))
        .env("OPENCODE_RUST_PORT", "0")
        .env("OPENCODE_RUST_HOST", HOST)
        .env("OPENCODE_RUST_DB", &db_path)
        .env("OPENCODE_RUST_DIRECTORY", &directory)
        .env_remove("OPENCODE_RUST_PASSWORD")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn opencode-rust binary with OPENCODE_RUST_PORT=0");
    (child, directory, db_path)
}

impl Server {
    /// Restart the child on the same directory/db (same `SERIAL` guard,
    /// so no other test can take the port in between).
    fn restart(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.child = spawn_server_child(&self.directory.clone(), &self.db_path.clone(), None);
        self.wait_until_ready();
    }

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
                // 401 = password-spawned server whose auth middleware is live.
                if status == 200 || status == 401 {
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

/// `Basic` credentials matching the Rust heap shim default password
/// (`src/routes_misc.rs` `heap_authorized`: `"secret"` when no password
/// env is set), i.e. base64 of `opencode:secret`.
const AUTH: &str = "Basic b3BlbmNvZGU6c2VjcmV0";

fn http_request(method: &str, port: u16, path: &str, body: Option<&str>) -> (u16, String) {
    http_request_auth(method, port, path, body, None)
}

fn http_request_auth(method: &str, port: u16, path: &str, body: Option<&str>, auth: Option<&str>) -> (u16, String) {
    try_http_request_auth(method, port, path, body, auth).unwrap_or_else(|err| panic!("{method} {path} failed: {err}"))
}

fn try_http_request(method: &str, port: u16, path: &str, body: Option<&str>) -> std::io::Result<(u16, String)> {
    try_http_request_auth(method, port, path, body, None)
}

fn try_http_request_auth(method: &str, port: u16, path: &str, body: Option<&str>, auth: Option<&str>) -> std::io::Result<(u16, String)> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;

    let payload = body.unwrap_or("");
    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: {HOST}:{port}\r\nAccept: application/json\r\nConnection: close\r\n");
    if let Some(auth) = auth {
        request.push_str(&format!("Authorization: {auth}\r\n"));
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
        if pos > body.len() {
            return None;
        }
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

fn assert_located_empty_list(status: u16, body: &str, server: &Server, context: &str) {
    assert_eq!(status, 200, "{context} body: {body}");
    assert_contains(body, "\"location\"", context);
    assert_contains(body, &server.directory.display().to_string(), context);
    assert_contains(body, "\"data\":[]", context);
}

/// Value of the first JSON string field introduced by `marker`
/// (e.g. `"\"id\":\""`); panics when absent. Std-only substitute for
/// a JSON parser.
fn json_string_after(body: &str, marker: &str) -> String {
    let start = body
        .find(marker)
        .unwrap_or_else(|| panic!("marker {marker:?} not found in body: {body}"))
        + marker.len();
    let rest = &body[start..];
    let end = rest
        .find('"')
        .unwrap_or_else(|| panic!("unterminated string after {marker:?} in body: {body}"));
    rest[..end].to_string()
}

/// First absolute `ses_…` / `aut_…` / `sec_…` id value in `body`.
fn json_id_with_prefix(body: &str, prefix: &str) -> String {
    let marker = format!("\"id\":\"{prefix}");
    let start = body
        .find(&marker)
        .unwrap_or_else(|| panic!("id with prefix {prefix:?} not found in body: {body}"))
        + marker.len();
    let rest = &body[start..];
    let end = rest.find('"').unwrap_or_else(|| panic!("unterminated id in body: {body}"));
    format!("{prefix}{}", &rest[..end])
}

fn json_i64_after(body: &str, marker: &str) -> i64 {
    let start = body
        .find(marker)
        .unwrap_or_else(|| panic!("marker {marker:?} not found in body: {body}"))
        + marker.len();
    let text: String = body[start..].chars().take_while(|c| c.is_ascii_digit() || *c == '-').collect();
    text.parse()
        .unwrap_or_else(|_| panic!("non-numeric value after {marker:?} in body: {body}"))
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Write `<server.directory>/opencode.json` (the served directory's
/// config, re-read per request by the config-gated handlers).
fn write_dir_config(server: &Server, contents: &str) {
    std::fs::write(server.directory.join("opencode.json"), contents).expect("write server directory config");
}

/// Minimal SSE client for `GET /api/event`: handles chunked framing,
/// returns each `data:` payload, skips keep-alive comment frames.
struct SseClient {
    stream: TcpStream,
    buffer: String,
    raw: String,
    chunk_need: Option<usize>,
    status: Option<u16>,
}

impl SseClient {
    fn connect(port: u16, path: &str, auth: Option<&str>) -> SseClient {
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).expect("connect SSE stream");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("set SSE read timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .expect("set SSE write timeout");
        let mut request = format!("GET {path} HTTP/1.1\r\nHost: {HOST}:{port}\r\nAccept: text/event-stream\r\nConnection: close\r\n");
        if let Some(auth) = auth {
            request.push_str(&format!("Authorization: {auth}\r\n"));
        }
        request.push_str("\r\n");
        stream.write_all(request.as_bytes()).expect("send SSE request");
        SseClient {
            stream,
            buffer: String::new(),
            raw: String::new(),
            chunk_need: None,
            status: None,
        }
    }

    fn status(&mut self) -> u16 {
        while self.status.is_none() {
            self.fill();
        }
        self.status.unwrap_or_default()
    }

    fn fill(&mut self) {
        let mut buf = [0u8; 8192];
        let n = self.stream.read(&mut buf).expect("read SSE chunk");
        assert!(n > 0, "SSE stream closed unexpectedly (status so far: {:?})", self.status);
        let text = String::from_utf8_lossy(&buf[..n]).into_owned();
        if self.status.is_none() {
            // Headers may arrive split across reads; buffer in `raw`
            // until the header terminator, then treat the rest as body.
            self.raw.push_str(&text);
            let Some(pos) = self.raw.find("\r\n\r\n") else { return };
            let head = self.raw[..pos].to_string();
            self.status = Some(
                head.split_whitespace()
                    .nth(1)
                    .and_then(|token| token.parse().ok())
                    .expect("SSE response has a status line"),
            );
            let rest = self.raw[pos + 4..].to_string();
            self.raw = String::new();
            if head.to_ascii_lowercase().contains("chunked") {
                self.raw.push_str(&rest);
                self.pump_chunks();
            } else {
                self.buffer.push_str(&rest);
            }
            return;
        }
        // Body already started: `raw` is the chunk stream when chunked
        // was detected via the header block already consumed above.
        // We re-detect chunked only from the first fill; subsequent
        // fills append to `raw` and pump.
        self.raw.push_str(&text);
        self.pump_chunks();
    }

    fn pump_chunks(&mut self) {
        loop {
            if self.chunk_need.is_none() {
                let Some(pos) = self.raw.find("\r\n") else { return };
                let line = self.raw[..pos].trim().split(';').next().unwrap_or("").trim().to_string();
                self.raw.drain(..pos + 2);
                match usize::from_str_radix(&line, 16) {
                    Ok(0) => return,
                    Ok(size) => self.chunk_need = Some(size),
                    Err(_) => continue,
                }
            }
            let need = self.chunk_need.unwrap_or_default();
            if self.raw.len() < need + 2 {
                return;
            }
            let chunk: String = self.raw.drain(..need).collect();
            self.raw.drain(..2.min(self.raw.len()));
            self.buffer.push_str(&chunk);
            self.chunk_need = None;
        }
    }

    /// Next `data:` payload (one JSON event), skipping `: ping` frames.
    fn next_event(&mut self) -> String {
        loop {
            if self.status.is_none() {
                self.fill();
                continue;
            }
            if let Some(pos) = self.buffer.find("\n\n") {
                let frame: String = self.buffer.drain(..pos + 2).collect();
                if let Some(line) = frame.lines().find_map(|line| line.strip_prefix("data: ")) {
                    return line.trim().to_string();
                }
                continue;
            }
            self.fill();
        }
    }
}

/// Raw WebSocket-upgrade probe (upstream `upgradeStatus`): sends the
/// upgrade headers, returns the HTTP status of the first response line.
fn ws_upgrade_status(port: u16, path: &str) -> u16 {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).expect("connect ws upgrade probe");
    stream.set_read_timeout(Some(Duration::from_secs(5))).expect("set ws probe timeout");
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {HOST}:{port}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
         Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nAuthorization: {AUTH}\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).expect("send ws upgrade probe");
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                if raw.windows(2).any(|w| w == b"\r\n") {
                    break;
                }
            }
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) && !raw.is_empty() => break,
            Err(err) => panic!("ws upgrade probe read failed: {err}"),
        }
    }
    let text = String::from_utf8_lossy(&raw);
    text.split_whitespace()
        .nth(1)
        .and_then(|token| token.parse().ok())
        .unwrap_or_else(|| panic!("ws upgrade probe got no status line: {text}"))
}

/// Upstream: `env-secret.test.ts:44-92` — gated list behind
/// `experimental.env_secrets`, write-only CRUD, `EnvSecret.Summary`
/// (`{name, scope}`) values never echoing the secret.
/// Rust stub (`src/routes_misc.rs:699`, `accept_list`): ungated
/// `GET /api/experimental/secret` → `{location, data:[]}`; the extra
/// `location` envelope diverges from the spec `{data:[…]}` shape.
#[test]
fn env_secret_list_empty_stub_shape() {
    let server = start_server();
    let (status, body) = http_request("GET", server.port, "/api/experimental/secret?projectID=test-project", None);
    // gated by default (experimental.env_secrets off): 403 ForbiddenError upstream
    assert_eq!(status, 403, "env_secret gated body: {body}");
    assert_contains(&body, "\"ForbiddenError\"", "env_secret gated tag");
    assert!(
        !body.contains("sk_"),
        "env_secret_list_empty_stub_shape: no secret material may leak: {body}"
    );
}

/// Upstream: `automation.test.ts:84-98,172-189` — list by session /
/// directory / all, create/pause/resume/delete lifecycle.
/// Rust stub (`src/routes_misc.rs:693`, `accept_list`): ungated
/// `GET /api/experimental/automation` → `{location, data:[]}` on a
/// fresh server; upstream shape is `{data:[Automation.Info]}` with no
/// `location`, and 403 when `automations` is off.
#[test]
fn automation_list_empty_stub_shape() {
    let server = start_server();
    let (status, body) = http_request("GET", server.port, "/api/experimental/automation", None);
    assert_eq!(status, 200, "automation list body: {body}");
    assert_contains(&body, "\"data\":[]", "automation_list_empty_stub_shape");
}

/// Upstream: `heap-dump.test.ts:41-60` — POST `/api/debug/heap-dump`
/// is 401 without auth, 400 `InvalidRequestError` for a relative
/// `?directory=`, else 200 `{path, pid, memory}` and writes a private
/// snapshot file under the log dir.
/// Superseded by the full `heap_dump_snapshot` port below; this
/// keeps the unauthenticated-401 pin as its own minimal case.
#[test]
fn heap_dump_post_stub_shape() {
    let server = start_server();
    let (status, body) = http_request("POST", server.port, "/api/debug/heap-dump", Some(""));
    // unauthenticated -> 401 UnauthorizedError (upstream heap-dump.test.ts)
    assert_eq!(status, 401, "heap_dump unauthenticated body: {body}");
    assert_contains(&body, "\"UnauthorizedError\"", "heap_dump unauthenticated tag");
}

/// Upstream: `push-routes.test.ts:122-130` — PUT
/// `/api/experimental/push/settings` echoes `{data:{paused,until}}`
/// and the settings persist into `GET /api/experimental/push`.
/// Superseded by `push_device_crud` below, which covers the device
/// and session-bell routes and settings persistence end to end.
#[test]
fn push_settings_put_stub_shape() {
    let server = start_server();
    let (status, body) = http_request(
        "PUT",
        server.port,
        "/api/experimental/push/settings",
        Some("{\"paused\":true,\"until\":9999999999999}"),
    );
    assert_eq!(status, 200, "push_settings_put_stub_shape body: {body}");
    assert_contains(&body, "\"data\":{", "push_settings_put_stub_shape");
    assert_contains(&body, "\"paused\":true", "push_settings_put_stub_shape");
}

// ---------------------------------------------------------------------
// Ignored ports: B (WS/SSE transport) and C (TS internals) upstream
// files from docs/official-classification.md. Where an HTTP route is
// landed as a stub, the body asserts the first upstream assertion it
// currently fails (exact status/body in the panic); where the port
// needs TS internals, the body stays a panic and the doc comment
// cites that first unreachable assertion plus the missing Rust piece.
// ---------------------------------------------------------------------

/// C: plugin-backed artifacts — `artifact.test.ts:29-111` writes a
/// custom plugin (`ctx.experimental.artifact.transform`), waits
/// `pluginsLoaded`, expects local + plugin S3 providers.
/// Update (round 14): the disabled leg below now passes against the
/// existing binary — the `experimental.artifacts` gate landed
/// (`config::artifacts_enabled` in `src/config.rs`, applied by
/// `artifacts_gate_dir` in `src/routes_misc.rs`), so the
/// no-config location list is 403 `ForbiddenError`
/// (`artifact.test.ts:106-108`). The enabled local leg is likewise
/// landed in the round-13 artifact store (`src/routes_misc.rs`:
/// `.opencode/artifacts/<id>/` disk store behind
/// `artifact_list`/`artifact_create`/`artifact_get`/patch/delete/
/// view; `artifact_providers` reports the built-in `local` provider
/// only) — verified vs the binary: enabled list 200 `[]`,
/// providers `[local]`, local create/get/view 200, gate +
/// providers pure helpers unit-tested in `src/config.rs`.
/// Current status (r48): the Rust plugin host now executes plugin
/// `ctx.experimental.artifact.transform` providers and the upstream
/// `artifact.test.ts` plugin-provider + removal/PATCH-404 path is
/// exercised Rust-served via `scripts/upstream-c.sh artifact`
/// (`docs/r48-artifact-transform.md`). This black-box helper still
/// only asserts the disabled gate, matching upstream `:106-108`.
#[test]
fn artifact_disabled_list_and_providers_403() {
    let server = start_server();
    let (status, body) = http_request_auth("GET", server.port, "/api/experimental/artifacts", None, Some(AUTH));
    assert_eq!(status, 403, "disabled artifacts list body: {body}");
    assert_contains(&body, "\"_tag\":\"ForbiddenError\"", "artifacts disabled tag");
    let (status, body) = http_request_auth("GET", server.port, "/api/experimental/artifacts/providers", None, Some(AUTH));
    assert_eq!(status, 403, "disabled artifacts providers body: {body}");
}

/// A-class file, partially ported: built-in `local` provider store —
/// `artifact.test.ts:110-115,120-163,181-193,220-226` (providers list
/// carries the built-in `local` provider; create a local artifact,
/// list it, get its inlined text snapshot, serve the entry through
/// `/view/`, patch the files at the same id/url, delete then 404).
/// Upstream enables the flag through the served directory's
/// `opencode.json`; this port writes the same file (re-read per
/// request by `config::artifacts_enabled`, the pattern already used by
/// `automation_create_run`) with no `plugins` entry.
/// Deliberately excluded (still class C): the plugin-registered `s3`
/// provider legs (`:110-115,195-218`) and the
/// `Context.get(LocationServiceMap)` provider-removal leg
/// (`:231-259`) — see `artifact_plugin_provider_leg_disabled_only`. This
/// port creates the sessionless artifact shape (upstream's
/// "Standalone report" case, `:154-163`), so the session-linked
/// `sessionID` echo is not asserted. Header-level `/view` assertions
/// (`location`, `content-type`, `content-security-policy`) are
/// excluded because this raw HTTP helper returns status+body only; the
/// redirect status itself is asserted below.
#[test]
fn artifact_local_store_lifecycle() {
    let server = start_server();
    write_dir_config(&server, "{\"experimental\":{\"artifacts\":true}}");

    // Providers: the built-in local provider is the only one, default.
    let (status, body) = http_request("GET", server.port, "/api/experimental/artifacts/providers", None);
    assert_eq!(status, 200, "artifact providers body: {body}");
    assert_contains(&body, "\"data\":[{", "artifact providers data");
    assert_contains(&body, "\"id\":\"local\"", "artifact providers local id");
    assert_contains(&body, "\"name\":\"Local\"", "artifact providers local name");
    assert_contains(&body, "\"default\":true", "artifact providers local default");
    assert_eq!(
        body.matches("\"id\":\"").count(),
        1,
        "artifact providers has exactly one provider (no plugin s3): {body}"
    );

    // Create a local artifact; the view URL embeds the generated id.
    let (status, body) = http_request(
        "POST",
        server.port,
        "/api/experimental/artifacts",
        Some("{\"title\":\"hi\",\"files\":{\"index.html\":\"<h1>hi</h1>\"}}"),
    );
    assert_eq!(status, 200, "artifact create body: {body}");
    let id = json_id_with_prefix(&body, "art_");
    assert_contains(&body, "\"provider\":\"local\"", "artifact create provider");
    assert_contains(&body, "\"title\":\"hi\"", "artifact create title");
    assert_contains(&body, "\"entry\":\"index.html\"", "artifact create entry");
    assert_contains(
        &body,
        &format!("\"url\":\"/api/experimental/artifacts/{id}/view/\""),
        "artifact create view url",
    );

    // List contains the created id.
    let (status, body) = http_request("GET", server.port, "/api/experimental/artifacts", None);
    assert_eq!(status, 200, "artifact list body: {body}");
    assert_contains(&body, &format!("\"id\":\"{id}\""), "artifact list contains created id");

    // Get inlines the text snapshot from the local store.
    let (status, body) = http_request("GET", server.port, &format!("/api/experimental/artifacts/{id}"), None);
    assert_eq!(status, 200, "artifact get body: {body}");
    assert_contains(&body, "\"files\":{\"index.html\":\"<h1>hi</h1>\"}", "artifact get inlined files");

    // Bare /view redirects to /view/ so relative asset URLs resolve.
    let (status, body) = http_request("GET", server.port, &format!("/api/experimental/artifacts/{id}/view"), None);
    assert_eq!(status, 308, "artifact bare view redirect body: {body}");

    // /view/ serves the entry HTML bytes.
    let (status, body) = http_request("GET", server.port, &format!("/api/experimental/artifacts/{id}/view/"), None);
    assert_eq!(status, 200, "artifact view body: {body}");
    assert_eq!(body, "<h1>hi</h1>", "artifact view serves the entry file");

    // Patch replaces files at the same id; /view/ serves the new bytes.
    let (status, body) = http_request(
        "PATCH",
        server.port,
        &format!("/api/experimental/artifacts/{id}"),
        Some("{\"files\":{\"index.html\":\"<h1>v2</h1>\"}}"),
    );
    assert_eq!(status, 200, "artifact patch body: {body}");
    assert_contains(&body, &format!("\"id\":\"{id}\""), "artifact patch keeps the id");
    let (status, body) = http_request("GET", server.port, &format!("/api/experimental/artifacts/{id}/view/"), None);
    assert_eq!(status, 200, "artifact patched view body: {body}");
    assert_eq!(body, "<h1>v2</h1>", "artifact view serves the patched entry file");

    // Delete removes the record; get is 404 thereafter.
    let (status, body) = http_request("DELETE", server.port, &format!("/api/experimental/artifacts/{id}"), None);
    assert_eq!(status, 204, "artifact delete body: {body}");
    let (status, body) = http_request("GET", server.port, &format!("/api/experimental/artifacts/{id}"), None);
    assert_eq!(status, 404, "artifact get deleted body: {body}");
    assert_contains(&body, "\"ArtifactNotFoundError\"", "artifact get deleted tag");
}

/// Disabled-leg slice of the C-class plugin-backed artifacts port —
/// `artifact.test.ts:29-118,195-218` (writes a custom plugin,
/// `ctx.experimental.artifact.transform`, waits `pluginsLoaded`,
/// expects local + plugin `s3` providers, then creates/reads/lists
/// with `provider:"s3"`), disabled-location expectation at
/// `artifact.test.ts:106-108`.
/// Covered HERE (only): the disabled local store gate — with no
/// artifacts config the harness-spawned server has artifacts disabled,
/// so `GET /api/experimental/artifacts` answers 403 `ForbiddenError`
/// via `artifacts_gate_dir` (`src/routes_misc.rs:9624`, reached from
/// `artifact_list`). The enabled built-in `local` store has its own
/// active port (`artifact_local_store_lifecycle` above), and the
/// providers-endpoint 403 leg is in
/// `artifact_disabled_list_and_providers_403` above.
/// Current status (r48): the plugin-`s3` leg (provider registration,
/// create/get/list, transform removal, Rust PATCH-404) is Rust-served
/// and verified end to end by `scripts/upstream-c.sh artifact`; see
/// `docs/r48-artifact-transform.md` and
/// `src/plugin_host.rs` host tests. The standalone-binary helper below
/// still covers only the disabled gate because it does not write a
/// plugin package into its temp directory.
#[test]
fn artifact_plugin_provider_leg_disabled_only() {
    let server = start_server();
    let (status, body) = http_request("GET", server.port, "/api/experimental/artifacts", None);
    assert_eq!(
        status, 403,
        "artifact disabled-location list must be 403 ForbiddenError (artifact.test.ts:106-108), \
         got {status} with body {body}"
    );
    assert_contains(&body, "\"ForbiddenError\"", "artifact disabled-location list tag");
}

/// A-class file, ported: CRUD + scheduler —
/// `automation.test.ts:58-98` (create/pause/resume/delete lifecycle,
/// standalone + subagent targets, validation, directory disable,
/// permission-`ask` refusal) plus a due run. Upstream's due-run
/// cases (`:210-308`) execute a code action through `tools.opencode`
/// models and race two servers on one database for leader election;
/// this port proves the same tick/advance machinery with a due
/// `shell` automation polled to `done` (`tick_automations` on GET,
/// `src/routes_misc.rs:3042`), and a manual `POST …/run`.
/// Config gating is toggled by rewriting the served directory's
/// `opencode.json`, which `automations_enabled` (l.2329) re-reads.
#[test]
fn automation_create_run() {
    let server = start_server();
    let dir = server.directory.display().to_string();
    write_dir_config(&server, "{\"automations\":true}");

    let (status, body) = http_request("POST", server.port, "/api/session", Some("{}"));
    assert_eq!(status, 200, "automation session create body: {body}");
    let session_id = json_id_with_prefix(&body, "ses_");

    // Event triggers cannot be created over stateless HTTP.
    let (status, body) = http_request(
        "POST",
        server.port,
        "/api/experimental/automation",
        Some(&format!(
            "{{\"sessionID\":\"{session_id}\",\"name\":\"build watch\",\"trigger\":{{\"type\":\"event\",\"server\":\"ci\",\"event\":\"build.changed\"}},\"action\":{{\"type\":\"prompt\",\"prompt\":\"Check the build\"}}}}"
        )),
    );
    assert_eq!(status, 400, "automation event trigger body: {body}");
    assert_contains(&body, "\"InvalidRequestError\"", "automation event trigger tag");
    assert_contains(&body, "tool call", "automation event trigger message");

    // Create an hourly prompt automation owned by the session.
    let (status, body) = http_request(
        "POST",
        server.port,
        "/api/experimental/automation",
        Some(&format!(
            "{{\"sessionID\":\"{session_id}\",\"name\":\"build\",\"trigger\":{{\"type\":\"every\",\"every\":\"1 hour\"}},\"expires\":\"in 8 hours\",\"action\":{{\"type\":\"prompt\",\"prompt\":\"check the build\"}}}}"
        )),
    );
    assert_eq!(status, 200, "automation create body: {body}");
    let created_id = json_id_with_prefix(&body, "aut_");
    assert_contains(&body, &format!("\"sessionID\":\"{session_id}\""), "automation create sessionID");
    assert_contains(&body, &format!("\"directory\":\"{dir}\""), "automation create directory");
    assert_contains(&body, "\"name\":\"build\"", "automation create name");
    assert_contains(&body, "\"status\":\"active\"", "automation create status");
    assert_contains(&body, "\"expires\":", "automation create expires present");
    assert_contains(
        &body,
        &format!("\"to\":{{\"session\":\"{session_id}\"}}"),
        "automation create action target defaults to the session",
    );

    // List by session / directory / unfiltered all find it; relative
    // directory is a 400 InvalidRequestError.
    for path in [
        format!("/api/experimental/automation?sessionID={session_id}"),
        format!("/api/experimental/automation?directory={dir}"),
        "/api/experimental/automation".to_string(),
    ] {
        let (status, body) = http_request("GET", server.port, &path, None);
        assert_eq!(status, 200, "automation list {path} body: {body}");
        assert_contains(&body, &created_id, "automation list finds created id");
    }
    let (status, body) = http_request("GET", server.port, "/api/experimental/automation?directory=relative", None);
    assert_eq!(status, 400, "automation list relative directory body: {body}");
    assert_contains(&body, "\"InvalidRequestError\"", "automation list relative tag");

    // Get, update (PATCH), pause, resume, manual run, delete, then get is 404.
    let (status, body) = http_request("GET", server.port, &format!("/api/experimental/automation/{created_id}"), None);
    assert_eq!(status, 200, "automation get body: {body}");
    assert_contains(&body, &created_id, "automation get id");

    let (status, body) = http_request(
        "PATCH",
        server.port,
        &format!("/api/experimental/automation/{created_id}"),
        Some(r#"{"trigger":{"type":"every","every":"2 hours"},"state":{"seen":1}}"#),
    );
    assert_eq!(status, 200, "automation update body: {body}");
    assert_contains(&body, &created_id, "automation update keeps id");
    assert_contains(&body, "\"name\":\"build\"", "automation update keeps name");
    assert_contains(&body, "\"every\":\"2 hours\"", "automation update trigger");
    assert_contains(&body, "\"runCount\":0", "automation update keeps runCount");
    assert_contains(&body, "\"state\":{\"seen\":1}", "automation update state");
    assert_contains(&body, "\"expires\":", "automation update keeps omitted expires");
    let (status, body) = http_request(
        "PATCH",
        server.port,
        &format!("/api/experimental/automation/{created_id}"),
        Some(r#"{"expires":false}"#),
    );
    assert_eq!(status, 200, "automation update expire false body: {body}");
    assert!(!body.contains("\"expires\":"), "automation update false removes expires: {body}");
    let (status, body) = http_request(
        "PATCH",
        server.port,
        &format!("/api/experimental/automation/{created_id}"),
        Some(r#"{"trigger":{"type":"every","every":"soon"}}"#),
    );
    assert_eq!(status, 400, "automation update invalid trigger body: {body}");
    assert_contains(&body, "\"InvalidRequestError\"", "automation update invalid trigger tag");

    let (status, body) = http_request(
        "POST",
        server.port,
        &format!("/api/experimental/automation/{created_id}/pause"),
        Some(""),
    );
    assert_eq!(status, 200, "automation pause body: {body}");
    assert_contains(&body, "\"status\":\"paused\"", "automation pause status");

    let (status, body) = http_request(
        "POST",
        server.port,
        &format!("/api/experimental/automation/{created_id}/run"),
        Some(""),
    );
    assert_eq!(status, 400, "automation run while paused body: {body}");

    let (status, body) = http_request(
        "POST",
        server.port,
        &format!("/api/experimental/automation/{created_id}/resume"),
        Some(""),
    );
    assert_eq!(status, 200, "automation resume body: {body}");
    assert_contains(&body, "\"status\":\"active\"", "automation resume status");

    let (status, body) = http_request(
        "POST",
        server.port,
        &format!("/api/experimental/automation/{created_id}/run"),
        Some(""),
    );
    assert_eq!(status, 200, "automation manual run body: {body}");
    assert_contains(&body, "\"runCount\":1", "automation manual run count");
    assert_contains(&body, "\"lastOutcome\":\"fired\"", "automation manual run outcome");

    let (status, body) = http_request("DELETE", server.port, &format!("/api/experimental/automation/{created_id}"), None);
    assert_eq!(status, 204, "automation delete body: {body}");
    let (status, body) = http_request("GET", server.port, &format!("/api/experimental/automation/{created_id}"), None);
    assert_eq!(status, 404, "automation get deleted body: {body}");
    assert_contains(&body, "\"AutomationNotFoundError\"", "automation get deleted tag");

    // Standalone (no session): directory + explicit session target.
    let (status, body) = http_request(
        "POST",
        server.port,
        "/api/experimental/automation",
        Some(&format!(
            "{{\"name\":\"standalone\",\"directory\":\"{dir}\",\"trigger\":{{\"type\":\"every\",\"every\":\"1 hour\"}},\"action\":{{\"type\":\"prompt\",\"prompt\":\"hello\",\"to\":{{\"session\":\"{session_id}\"}}}}}}"
        )),
    );
    assert_eq!(status, 200, "automation standalone create body: {body}");
    let standalone_id = json_id_with_prefix(&body, "aut_");
    assert!(!body.contains("\"sessionID\":"), "automation standalone has no sessionID: {body}");
    assert_contains(
        &body,
        &format!("\"to\":{{\"session\":\"{session_id}\"}}"),
        "automation standalone target",
    );

    // A subagent target without a creating session is rejected; with
    // one it is accepted (then deleted).
    let (status, body) = http_request(
        "POST",
        server.port,
        "/api/experimental/automation",
        Some(&format!(
            "{{\"name\":\"orphan\",\"directory\":\"{dir}\",\"trigger\":{{\"type\":\"every\",\"every\":\"1 hour\"}},\"action\":{{\"type\":\"prompt\",\"prompt\":\"hello\",\"to\":{{\"subagent\":\"general\"}}}}}}"
        )),
    );
    assert_eq!(status, 400, "automation orphan subagent body: {body}");
    assert_contains(&body, "\"InvalidRequestError\"", "automation orphan subagent tag");
    let (status, body) = http_request(
        "POST",
        server.port,
        "/api/experimental/automation",
        Some(&format!(
            "{{\"sessionID\":\"{session_id}\",\"name\":\"triage\",\"trigger\":{{\"type\":\"every\",\"every\":\"1 hour\"}},\"action\":{{\"type\":\"prompt\",\"prompt\":\"triage\",\"to\":{{\"subagent\":\"general\"}}}}}}"
        )),
    );
    assert_eq!(status, 200, "automation triage create body: {body}");
    assert_contains(&body, "\"subagent\":\"general\"", "automation triage target");
    let triage_id = json_id_with_prefix(&body, "aut_");
    let (status, body) = http_request("DELETE", server.port, &format!("/api/experimental/automation/{triage_id}"), None);
    assert_eq!(status, 204, "automation triage delete body: {body}");

    // Validation: bad duration, missing trigger type, and a target
    // naming both a session and a subagent are all 400s.
    for (label, payload) in [
        (
            "bad every",
            format!(
                "{{\"sessionID\":\"{session_id}\",\"name\":\"bad\",\"trigger\":{{\"type\":\"every\",\"every\":\"soon\"}},\"action\":{{\"type\":\"prompt\",\"prompt\":\"ping\"}}}}"
            ),
        ),
        (
            "missing trigger type",
            format!(
                "{{\"sessionID\":\"{session_id}\",\"name\":\"x\",\"trigger\":{{\"every\":\"1 hour\"}},\"action\":{{\"type\":\"prompt\",\"prompt\":\"x\"}}}}"
            ),
        ),
        (
            "session and subagent target",
            format!(
                "{{\"sessionID\":\"{session_id}\",\"name\":\"x\",\"trigger\":{{\"type\":\"every\",\"every\":\"1 hour\"}},\"action\":{{\"type\":\"prompt\",\"prompt\":\"x\",\"to\":{{\"session\":\"{session_id}\",\"subagent\":\"general\"}}}}}}"
            ),
        ),
    ] {
        let (status, body) = http_request("POST", server.port, "/api/experimental/automation", Some(&payload));
        assert_eq!(status, 400, "automation {label} body: {body}");
        assert_contains(&body, "\"InvalidRequestError\"", "automation validation tag");
    }

    // Due run: an `at` shell automation fires on the next GET tick
    // and advances to done with runCount 1 (upstream uses a code
    // action + models total here: automation.test.ts:210-244).
    let (status, body) = http_request(
        "POST",
        server.port,
        "/api/experimental/automation",
        Some(&format!(
            "{{\"sessionID\":\"{session_id}\",\"name\":\"due\",\"trigger\":{{\"type\":\"at\",\"at\":\"in 50 millis\"}},\"action\":{{\"type\":\"shell\",\"command\":\"echo automations-due\"}}}}"
        )),
    );
    assert_eq!(status, 200, "automation due create body: {body}");
    let due_id = json_id_with_prefix(&body, "aut_");
    let deadline = Instant::now() + Duration::from_secs(10);
    let due_body = loop {
        let (status, body) = http_request("GET", server.port, &format!("/api/experimental/automation/{due_id}"), None);
        assert_eq!(status, 200, "automation due poll body: {body}");
        // Shell actions advance to done at launch; wait for the command's
        // recorded outcome as well.
        if body.contains("\"status\":\"done\"") && body.contains("\"lastOutcome\":\"fired\"") && !body.contains("\"running\":true") {
            break body;
        }
        assert!(
            Instant::now() < deadline,
            "automation due run reached done within 10s, last body: {body}"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_contains(&due_body, "\"runCount\":1", "automation due run count");
    assert_contains(&due_body, "\"lastOutcome\":\"fired\"", "automation due outcome");
    assert_contains(&due_body, "automations-due", "automation due output");

    // Disabling the owning directory hides rows from unfiltered
    // lists and forbids get/create/list-by-session with 403.
    write_dir_config(&server, "{\"automations\":false}");
    let (status, body) = http_request("GET", server.port, "/api/experimental/automation", None);
    assert_eq!(status, 200, "automation disabled unfiltered list body: {body}");
    assert!(!body.contains(&standalone_id), "automation disabled directory rows hidden: {body}");
    let (status, body) = http_request("GET", server.port, &format!("/api/experimental/automation/{standalone_id}"), None);
    assert_eq!(status, 403, "automation disabled get body: {body}");
    assert_contains(&body, "\"ForbiddenError\"", "automation disabled get tag");
    let (status, body) = http_request(
        "POST",
        server.port,
        "/api/experimental/automation",
        Some(&format!(
            "{{\"sessionID\":\"{session_id}\",\"name\":\"x\",\"trigger\":{{\"type\":\"every\",\"every\":\"1 hour\"}},\"action\":{{\"type\":\"prompt\",\"prompt\":\"ping\"}}}}"
        )),
    );
    assert_eq!(status, 403, "automation disabled create body: {body}");
    let (status, body) = http_request(
        "GET",
        server.port,
        &format!("/api/experimental/automation?sessionID={session_id}"),
        None,
    );
    assert_eq!(status, 403, "automation disabled list-by-session body: {body}");

    // A code action needing interactive approval (`execute: ask`)
    // is refused over stateless HTTP instead of hanging.
    write_dir_config(&server, "{\"permission\":{\"execute\":\"ask\"}}");
    let (status, body) = http_request(
        "POST",
        server.port,
        "/api/experimental/automation",
        Some(&format!(
            "{{\"sessionID\":\"{session_id}\",\"name\":\"blocked\",\"trigger\":{{\"type\":\"every\",\"every\":\"1 hour\"}},\"action\":{{\"type\":\"code\",\"code\":\"return\"}}}}"
        )),
    );
    assert_eq!(status, 403, "automation code ask body: {body}");
    assert_contains(&body, "\"ForbiddenError\"", "automation code ask tag");
}

/// Upstream `automation.test.ts` create/update timeout + JSON state rules and
/// code action state/done persistence through manual `runNow`.
#[test]
fn automation_timeout_state_validation_and_code_runs() {
    let server = start_server();
    write_dir_config(&server, "{\"automations\":true}");
    let (status, body) = http_request("POST", server.port, "/api/session", Some("{}"));
    assert_eq!(status, 200, "automation state session create body: {body}");
    let session_id = json_id_with_prefix(&body, "ses_");
    let post = |payload: &str| {
        let payload = payload.replace("SESSION_ID", &session_id);
        http_request("POST", server.port, "/api/experimental/automation", Some(&payload))
    };
    let patch = |id: &str, payload: &str| http_request("PATCH", server.port, &format!("/api/experimental/automation/{id}"), Some(payload));

    let (status, body) = post(
        r#"{"sessionID":"SESSION_ID","name":"prompt-timeout","trigger":{"type":"every","every":"1 hour"},"action":{"type":"prompt","prompt":"ping"},"timeout":"5 minutes"}"#,
    );
    assert_eq!(status, 400, "prompt timeout create body: {body}");
    assert_contains(&body, "timeout is only allowed for code and shell actions", "prompt timeout create");

    for (payload, expected) in [
        (
            r#"{"sessionID":"SESSION_ID","name":"bad-timeout","trigger":{"type":"every","every":"1 hour"},"action":{"type":"code","code":"return"},"timeout":"soon"}"#,
            r#"Invalid timeout: soon. Use a positive duration like \"10 minutes\", or omit for no limit."#,
        ),
        (
            r#"{"sessionID":"SESSION_ID","name":"zero-timeout","trigger":{"type":"every","every":"1 hour"},"action":{"type":"code","code":"return"},"timeout":"0 seconds"}"#,
            r#"Invalid timeout: 0 seconds. Use a positive duration like \"10 minutes\", or omit for no limit."#,
        ),
        (
            r#"{"sessionID":"SESSION_ID","name":"false-timeout","trigger":{"type":"every","every":"1 hour"},"action":{"type":"code","code":"return"},"timeout":false}"#,
            r#"Invalid timeout: false. Use a positive duration like \"10 minutes\", or omit for no limit."#,
        ),
    ] {
        let (status, body) = post(payload);
        assert_eq!(status, 400, "invalid timeout create body: {body}");
        assert_contains(&body, expected, "invalid timeout create message");
    }

    let (status, body) = post(
        r#"{"sessionID":"SESSION_ID","name":"nested-update","trigger":{"type":"every","every":"1 hour"},"action":{"type":"code","code":"return await tools.automation.update({})"}}"#,
    );
    assert_eq!(status, 400, "forbidden automation.update create body: {body}");
    assert_contains(
        &body,
        "Tool automation.update cannot be used inside an automation",
        "forbidden nested update tool",
    );

    let (status, body) = post(
        r#"{"sessionID":"SESSION_ID","name":"plain","trigger":{"type":"every","every":"1 hour"},"action":{"type":"prompt","prompt":"ping"}}"#,
    );
    assert_eq!(status, 200, "plain automation create body: {body}");
    assert!(!body.contains("\"state\""), "null default state must be omitted: {body}");
    assert!(!body.contains("\"timeout\""), "unset timeout must be omitted: {body}");
    assert!(!body.contains("\"running\""), "idle automation omits running: {body}");

    let (status, body) = post(
        r#"{"sessionID":"SESSION_ID","name":"counter","trigger":{"type":"every","every":"1 hour"},"action":{"type":"code","code":"return { state: state === null ? { count: 1 } : { count: state.count + 1 } }"},"state":{"count":5},"timeout":"5 minutes"}"#,
    );
    assert_eq!(status, 200, "stateful automation create body: {body}");
    let counter_id = json_id_with_prefix(&body, "aut_");
    assert_contains(&body, "\"timeout\":\"5 minutes\"", "create timeout field");
    assert_contains(&body, "\"state\":{\"count\":5}", "create state field");
    assert!(!body.contains("\"running\""), "created automation not running yet: {body}");

    for (runs, count) in [(1, 6), (2, 7)] {
        let (status, body) = http_request(
            "POST",
            server.port,
            &format!("/api/experimental/automation/{counter_id}/run"),
            Some(""),
        );
        assert_eq!(status, 200, "stateful code run {runs} body: {body}");
        assert_contains(&body, &format!("\"runCount\":{runs}"), "stateful code run count");
        assert_contains(&body, &format!("\"state\":{{\"count\":{count}}}"), "state carried across code runs");
        assert_contains(&body, "\"lastOutcome\":\"fired\"", "stateful code run outcome");
        assert!(!body.contains("\"running\""), "code run finishes before response: {body}");
    }

    let (status, body) = patch(&counter_id, r#"{"action":{"type":"code","code":"return { done: true }"}}"#);
    assert_eq!(status, 200, "done action update body: {body}");
    assert_contains(&body, "\"timeout\":\"5 minutes\"", "action update keeps timeout");
    assert_contains(&body, "\"state\":{\"count\":7}", "action update keeps state");
    let (status, body) = http_request(
        "POST",
        server.port,
        &format!("/api/experimental/automation/{counter_id}/run"),
        Some(""),
    );
    assert_eq!(status, 200, "done code run body: {body}");
    assert_contains(&body, "\"status\":\"done\"", "done code stops automation");
    assert_contains(&body, "\"runCount\":3", "done code run count");
    assert_contains(&body, "\"state\":{\"count\":7}", "done without state preserves state");
    assert!(!body.contains("\"lastOutput\""), "quiet run clears lastOutput: {body}");

    let (status, body) = patch(&counter_id, r#"{"action":{"type":"prompt","prompt":"check"}}"#);
    assert_eq!(status, 400, "prompt switch with kept timeout body: {body}");
    assert_contains(
        &body,
        "timeout is only allowed for code and shell actions; pass timeout: false when switching to prompt",
        "prompt switch timeout message",
    );
    let (status, body) = patch(&counter_id, r#"{"action":{"type":"prompt","prompt":"check"},"timeout":false}"#);
    assert_eq!(status, 200, "prompt switch explicit timeout removal body: {body}");
    assert_contains(&body, "\"type\":\"prompt\"", "action switched to prompt");
    assert!(!body.contains("\"timeout\""), "timeout false removes timeout: {body}");

    let (status, body) = patch(&counter_id, r#"{"state":null}"#);
    assert_eq!(status, 200, "state null update body: {body}");
    assert!(!body.contains("\"state\""), "state null removes state: {body}");
}

/// Upstream `automation-shell.test.ts` launch/running/timeout semantics plus
/// code action timeout cancellation.
#[test]
fn automation_shell_running_timeout_and_code_timeout() {
    let server = start_server();
    write_dir_config(&server, "{\"automations\":true}");
    let (status, body) = http_request("POST", server.port, "/api/session", Some("{}"));
    assert_eq!(status, 200, "automation shell session create body: {body}");
    let session_id = json_id_with_prefix(&body, "ses_");
    let post = |payload: &str| {
        let payload = payload.replace("SESSION_ID", &session_id);
        http_request("POST", server.port, "/api/experimental/automation", Some(&payload))
    };

    let (status, body) = post(
        r#"{"sessionID":"SESSION_ID","name":"slow","trigger":{"type":"every","every":"1 hour"},"action":{"type":"shell","command":"sleep 2; echo slow-done"}}"#,
    );
    assert_eq!(status, 200, "slow shell create body: {body}");
    let slow_id = json_id_with_prefix(&body, "aut_");
    assert!(!body.contains("\"running\""), "created shell not running: {body}");

    let (status, body) = http_request(
        "POST",
        server.port,
        &format!("/api/experimental/automation/{slow_id}/run"),
        Some(""),
    );
    assert_eq!(status, 200, "slow shell runNow body: {body}");
    assert_contains(&body, "\"runCount\":1", "shell run counted at launch");
    assert_contains(&body, "\"running\":true", "shell runNow returns while command runs");
    let (status, list) = http_request("GET", server.port, "/api/experimental/automation", None);
    assert_eq!(status, 200, "list running shell body: {list}");
    assert!(
        list.contains(&slow_id) && list.contains("\"running\":true"),
        "list exposes running shell: {list}"
    );

    let deadline = Instant::now() + Duration::from_secs(10);
    let finished = loop {
        let (status, body) = http_request("GET", server.port, &format!("/api/experimental/automation/{slow_id}"), None);
        assert_eq!(status, 200, "slow shell poll body: {body}");
        if body.contains("\"lastOutcome\":\"fired\"") && body.contains("slow-done") && !body.contains("\"running\":true") {
            break body;
        }
        assert!(Instant::now() < deadline, "slow shell did not finish: {body}");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_contains(&finished, "Exit code: 0", "slow shell output");

    let (status, body) = post(
        r#"{"sessionID":"SESSION_ID","name":"limited","trigger":{"type":"every","every":"1 hour"},"action":{"type":"shell","command":"sleep 30; echo late"},"timeout":"1 second"}"#,
    );
    assert_eq!(status, 200, "limited shell create body: {body}");
    let limited_id = json_id_with_prefix(&body, "aut_");
    assert_contains(&body, "\"timeout\":\"1 second\"", "shell timeout stored");

    let started = Instant::now();
    let (status, body) = http_request(
        "POST",
        server.port,
        &format!("/api/experimental/automation/{limited_id}/run"),
        Some(""),
    );
    assert_eq!(status, 200, "limited shell first run body: {body}");
    assert_contains(&body, "\"runCount\":1", "limited shell first run count");
    assert_contains(&body, "\"running\":true", "limited shell first run running");
    let deadline = Instant::now() + Duration::from_secs(5);
    let stopped = loop {
        let (status, body) = http_request("GET", server.port, &format!("/api/experimental/automation/{limited_id}"), None);
        assert_eq!(status, 200, "limited shell poll body: {body}");
        if body.contains("\"lastOutcome\":\"failed\"")
            && body.contains("\"lastOutput\":\"Timed out after 1 second\"")
            && !body.contains("\"running\":true")
        {
            break body;
        }
        assert!(Instant::now() < deadline, "limited shell did not time out: {body}");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "shell timeout did not stop the command promptly: {:?}",
        started.elapsed()
    );
    assert_contains(&stopped, "\"status\":\"active\"", "timed out shell stays active");
    assert_contains(&stopped, "\"runCount\":1", "timed out shell run count");

    let (status, body) = http_request(
        "POST",
        server.port,
        &format!("/api/experimental/automation/{limited_id}/run"),
        Some(""),
    );
    assert_eq!(status, 200, "limited shell second run body: {body}");
    assert_contains(&body, "\"runCount\":2", "next run still allowed after timeout");
    assert_contains(&body, "\"running\":true", "limited shell second run running");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (status, body) = http_request("GET", server.port, &format!("/api/experimental/automation/{limited_id}"), None);
        assert_eq!(status, 200, "limited shell second poll body: {body}");
        if body.contains("\"runCount\":2") && body.contains("\"lastOutcome\":\"failed\"") && !body.contains("\"running\":true") {
            break;
        }
        assert!(Instant::now() < deadline, "limited shell second run did not finish: {body}");
        std::thread::sleep(Duration::from_millis(50));
    }

    let (status, body) = post(
        r#"{"sessionID":"SESSION_ID","name":"code-timeout","trigger":{"type":"every","every":"1 hour"},"action":{"type":"code","code":"await new Promise((resolve) => setTimeout(resolve, 5000)); return { state: { late: true } }"},"state":{"keep":1},"timeout":"1 second"}"#,
    );
    assert_eq!(status, 200, "code timeout create body: {body}");
    let code_id = json_id_with_prefix(&body, "aut_");
    let started = Instant::now();
    let (status, body) = http_request(
        "POST",
        server.port,
        &format!("/api/experimental/automation/{code_id}/run"),
        Some(""),
    );
    assert_eq!(status, 200, "code timeout run body: {body}");
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "timed out code action was not stopped: {:?}",
        started.elapsed()
    );
    assert_contains(&body, "\"status\":\"active\"", "timed out code stays active");
    assert_contains(&body, "\"runCount\":0", "failed code run is not counted");
    assert_contains(&body, "\"lastOutcome\":\"failed\"", "timed out code failed outcome");
    assert_contains(&body, "\"lastOutput\":\"Timed out after 1 second\"", "timed out code message");
    assert_contains(&body, "\"state\":{\"keep\":1}", "timed out code does not commit state");
    assert!(!body.contains("\"late\""), "timed out code state not written: {body}");
    assert!(!body.contains("\"running\":true"), "code run finishes before response: {body}");
}

/// Upstream automation 2.6 lifecycle gates: workspace-confined sessions
/// cannot create or update automations and pause running shell/code actions;
/// closed Code Mode worker targets fail without admitting a prompt (and stay
/// active/uncounted); targets moved to another project and vanished
/// directories pause with the exact upstream reasons.
#[test]
fn automation_workspace_closed_worker_and_missing_directory_gates() {
    let server = start_server();
    let dir = server.directory.display().to_string();
    write_dir_config(&server, "{\"automations\":true}");
    let create_session = |body: &str| -> String {
        let (status, response) = http_request("POST", server.port, "/api/session", Some(body));
        assert_eq!(status, 200, "session create body: {response}");
        json_id_with_prefix(&response, "ses_")
    };
    let create_automation = |payload: &str| -> (u16, String) {
        http_request("POST", server.port, "/api/experimental/automation", Some(payload))
    };
    let run_automation = |id: &str| -> (u16, String) {
        http_request(
            "POST",
            server.port,
            &format!("/api/experimental/automation/{id}/run"),
            Some(""),
        )
    };

    // Every action type is refused when the owning session is confined to a
    // workspace environment.
    let workspace_session = create_session(&format!(
        "{{\"location\":{{\"directory\":\"{dir}\",\"workspaceID\":\"wrk_automation_create\"}}}}"
    ));
    for action in [
        r#"{"type":"prompt","prompt":"ping"}"#.to_string(),
        r#"{"type":"shell","command":"echo x"}"#.to_string(),
        r#"{"type":"code","code":"return"}"#.to_string(),
    ] {
        let (status, body) = create_automation(&format!(
            "{{\"sessionID\":\"{workspace_session}\",\"name\":\"sandboxed\",\"trigger\":{{\"type\":\"every\",\"every\":\"1 hour\"}},\"action\":{action}}}"
        ));
        assert_eq!(status, 400, "workspace create refused: {body}");
        assert_contains(
            &body,
            "Create or update an automation from a local session, not one in a workspace environment",
            "workspace create message",
        );
    }
    let (status, list) = http_request("GET", server.port, "/api/experimental/automation", None);
    assert_eq!(status, 200, "automation list body: {list}");
    assert_contains(&list, "\"data\":[]", "no workspace automation stored");

    // An existing local automation cannot be updated after its owner moves
    // into a workspace environment.
    let updating_session = create_session("{}");
    let (status, body) = create_automation(&format!(
        "{{\"sessionID\":\"{updating_session}\",\"name\":\"mobile\",\"trigger\":{{\"type\":\"every\",\"every\":\"1 hour\"}},\"action\":{{\"type\":\"prompt\",\"prompt\":\"ping\"}}}}"
    ));
    assert_eq!(status, 200, "mobile automation create body: {body}");
    let mobile_id = json_id_with_prefix(&body, "aut_");
    let (status, body) = http_request(
        "POST",
        server.port,
        &format!("/api/session/{updating_session}/move"),
        Some(&format!(
            "{{\"directory\":\"{dir}\",\"workspaceID\":\"wrk_automation_update\"}}"
        )),
    );
    assert_eq!(status, 204, "move owner into workspace body: {body}");
    let (status, body) = http_request(
        "PATCH",
        server.port,
        &format!("/api/experimental/automation/{mobile_id}"),
        Some(r#"{"name":"renamed"}"#),
    );
    assert_eq!(status, 400, "workspace update refused: {body}");
    assert_contains(
        &body,
        "Create or update an automation from a local session, not one in a workspace environment",
        "workspace update message",
    );

    // Shell action paused once its session becomes workspace-confined.
    let shell_session = create_session("{}");
    let (status, body) = create_automation(&format!(
        "{{\"sessionID\":\"{shell_session}\",\"name\":\"confined\",\"trigger\":{{\"type\":\"every\",\"every\":\"1 hour\"}},\"action\":{{\"type\":\"shell\",\"command\":\"echo should-not-run\"}}}}"
    ));
    assert_eq!(status, 200, "confined shell create body: {body}");
    let confined_shell_id = json_id_with_prefix(&body, "aut_");
    let (status, body) = http_request(
        "POST",
        server.port,
        &format!("/api/session/{shell_session}/move"),
        Some(&format!(
            "{{\"directory\":\"{dir}\",\"workspaceID\":\"wrk_automation_shell\"}}"
        )),
    );
    assert_eq!(status, 204, "move shell owner into workspace body: {body}");
    let (status, body) = run_automation(&confined_shell_id);
    assert_eq!(status, 200, "confined shell run body: {body}");
    assert_contains(&body, "\"status\":\"paused\"", "confined shell paused");
    assert_contains(&body, "\"runCount\":0", "confined shell run count");
    assert_contains(
        &body,
        "\"lastOutput\":\"The session that authorized this command runs in a workspace environment\"",
        "confined shell reason",
    );

    // Code action paused once its session becomes workspace-confined.
    let code_session = create_session("{}");
    let (status, body) = create_automation(&format!(
        "{{\"sessionID\":\"{code_session}\",\"name\":\"read\",\"trigger\":{{\"type\":\"every\",\"every\":\"1 hour\"}},\"action\":{{\"type\":\"code\",\"code\":\"return\"}}}}"
    ));
    assert_eq!(status, 200, "confined code create body: {body}");
    let confined_code_id = json_id_with_prefix(&body, "aut_");
    let (status, body) = http_request(
        "POST",
        server.port,
        &format!("/api/session/{code_session}/move"),
        Some(&format!(
            "{{\"directory\":\"{dir}\",\"workspaceID\":\"wrk_automation_run\"}}"
        )),
    );
    assert_eq!(status, 204, "move code owner into workspace body: {body}");
    let (status, body) = run_automation(&confined_code_id);
    assert_eq!(status, 200, "confined code run body: {body}");
    assert_contains(&body, "\"status\":\"paused\"", "confined code paused");
    assert_contains(&body, "\"runCount\":0", "confined code run count");
    assert_contains(
        &body,
        "\"lastOutput\":\"The session that authorized this automation's tools runs in a workspace environment\"",
        "confined code reason",
    );

    // A closed Code Mode worker target is not admitted: active, uncounted,
    // no inbox or wake, lastOutput carries the closed/read-only message.
    let closed_session = create_session("{}");
    let (status, body) = http_request(
        "PATCH",
        server.port,
        &format!("/api/session/{closed_session}"),
        Some(&format!(
            "{{\"metadata\":{{\"codemodeAgent\":{{\"childID\":\"{closed_session}\",\"structured\":false,\"closed\":true}}}}}}"
        )),
    );
    assert_eq!(status, 204, "close worker patch body: {body}");
    let (status, body) = create_automation(&format!(
        "{{\"sessionID\":\"{closed_session}\",\"name\":\"check\",\"trigger\":{{\"type\":\"every\",\"every\":\"1 hour\"}},\"action\":{{\"type\":\"prompt\",\"prompt\":\"check\"}}}}"
    ));
    assert_eq!(status, 200, "closed target automation create body: {body}");
    let closed_automation_id = json_id_with_prefix(&body, "aut_");
    let (status, body) = run_automation(&closed_automation_id);
    assert_eq!(status, 200, "closed target run body: {body}");
    assert_contains(&body, "\"status\":\"active\"", "closed target stays active");
    assert_contains(&body, "\"runCount\":0", "closed target run not counted");
    assert_contains(&body, "\"lastOutcome\":\"failed\"", "closed target failed outcome");
    assert_contains(
        &body,
        &format!("\"lastOutput\":\"Session is closed and read-only: {closed_session}\""),
        "closed target message",
    );
    let (status, inbox) = http_request(
        "GET",
        server.port,
        &format!("/api/session/{closed_session}/inbox"),
        None,
    );
    assert_eq!(status, 200, "closed target inbox body: {inbox}");
    assert_contains(&inbox, "\"data\":[]", "closed target admitted no prompt");

    // A target session moved to another project pauses the automation.
    let owner_session = create_session("{}");
    let target_session = create_session("{}");
    let (status, body) = create_automation(&format!(
        "{{\"sessionID\":\"{owner_session}\",\"name\":\"nudge\",\"trigger\":{{\"type\":\"every\",\"every\":\"1 hour\"}},\"action\":{{\"type\":\"prompt\",\"prompt\":\"go\",\"to\":{{\"session\":\"{target_session}\"}}}}}}"
    ));
    assert_eq!(status, 200, "targeted automation create body: {body}");
    let targeted_id = json_id_with_prefix(&body, "aut_");
    let other_project = server.directory.join("other-project");
    std::fs::create_dir_all(&other_project).expect("create other project dir");
    let (status, body) = http_request(
        "POST",
        server.port,
        &format!("/api/session/{target_session}/move"),
        Some(&format!("{{\"directory\":\"{}\"}}", other_project.display())),
    );
    assert_eq!(status, 204, "move target to another project body: {body}");
    let (status, body) = run_automation(&targeted_id);
    assert_eq!(status, 200, "moved target run body: {body}");
    assert_contains(&body, "\"status\":\"paused\"", "moved target paused");
    assert_contains(
        &body,
        &format!("\"lastOutput\":\"Target session {target_session} moved to another project\""),
        "moved target reason",
    );

    // A vanished automation directory pauses the run with the saved path.
    let ephemeral = server.directory.join("ephemeral-automation-dir");
    std::fs::create_dir_all(&ephemeral).expect("create ephemeral dir");
    let ephemeral_string = ephemeral.display().to_string();
    let ephemeral_session = create_session(&format!(
        "{{\"location\":{{\"directory\":\"{ephemeral_string}\"}}}}"
    ));
    let (status, body) = create_automation(&format!(
        "{{\"sessionID\":\"{ephemeral_session}\",\"name\":\"poll\",\"trigger\":{{\"type\":\"every\",\"every\":\"1 hour\"}},\"action\":{{\"type\":\"prompt\",\"prompt\":\"poll\"}}}}"
    ));
    assert_eq!(status, 200, "ephemeral automation create body: {body}");
    let ephemeral_id = json_id_with_prefix(&body, "aut_");
    std::fs::remove_dir_all(&ephemeral).expect("remove ephemeral dir");
    let (status, body) = run_automation(&ephemeral_id);
    assert_eq!(status, 200, "vanished directory run body: {body}");
    assert_contains(&body, "\"status\":\"paused\"", "vanished directory paused");
    assert_contains(
        &body,
        &format!("\"lastOutput\":\"Directory no longer exists: {ephemeral_string}\""),
        "vanished directory reason",
    );
    let _ = std::fs::remove_dir_all(&other_project);
}

/// C (+WS/SSE): `browser-tunnel.test.ts:1-21,72-200` — waits for the
/// `opencode.browser` plugin, RPC `Browser.Definition`, ticket-gated
/// WS upgrade, `StreamWire` tunnel frames, SSE attach events.
/// Without a browser plugin no attachment can ever issue a ticket, so
/// upstream's consume-miss refusal (bare 403, handlers/
/// experimental/browser-tunnel.ts) is the correct Rust behavior:
/// a credentialed upgrade without `x-opencode-browser-ticket` is
/// refused 403, never an unconditional 101 echo (r23 gating fix).
/// Upstream's first expect (`first.capabilities` contains
/// `STREAM_CAPABILITY`, `browser-tunnel.test.ts:140`) remains
/// unreachable until a browser plugin attach exists in Rust.
#[test]
fn browser_tunnel_upgrade_refused_without_plugin() {
    let server = start_server();
    let status = ws_upgrade_status(server.port, "/api/experimental/browser/tunnel");
    assert_eq!(
        status, 403,
        "browser tunnel upgrade without ticket/plugin must be refused 403, got {status}"
    );
}

/// A-class file, ported: gating + write-only CRUD —
/// `env-secret.test.ts:44-106` (403 `ForbiddenError` while disabled,
/// set/list/remove, values never echoed, rotation keeps the id,
/// project scope without `projectID` is 400, re-disable re-locks).
/// Upstream enables via `PATCH /api/experimental/config`
/// (`experimental.config.update`); this port writes the served
/// directory's `opencode.json` instead, which `env_secrets_enabled`
/// (`src/routes_misc.rs:2254`) checks first — the PATCH overlay
/// (l.2226-2231) would write the developer's real global config file.
#[test]
fn env_secret_gating_crud() {
    let server = start_server();
    let list_path = "/api/experimental/secret?projectID=test-project";
    // Disabled by default: list and set are both 403 ForbiddenError.
    let (status, body) = http_request("GET", server.port, list_path, None);
    assert_eq!(status, 403, "env_secret gated list body: {body}");
    assert_contains(&body, "\"ForbiddenError\"", "env_secret gated list tag");
    let (status, body) = http_request(
        "PUT",
        server.port,
        "/api/experimental/secret",
        Some("{\"name\":\"ELEVENLABS_API_KEY\",\"value\":\"sk_global_top_secret_1234\",\"scope\":\"global\"}"),
    );
    assert_eq!(status, 403, "env_secret gated set body: {body}");
    assert_contains(&body, "\"ForbiddenError\"", "env_secret gated set tag");

    // Opt in via experimental.env_secrets in the served directory config.
    write_dir_config(&server, "{\"experimental\":{\"env_secrets\":true}}");

    let global_value = "sk_global_top_secret_1234";
    let project_value = "sk_project_top_secret_5678";
    let rotated_value = "sk_project_rotated_9999";
    let (status, body) = http_request(
        "PUT",
        server.port,
        "/api/experimental/secret",
        Some(&format!(
            "{{\"name\":\"ELEVENLABS_API_KEY\",\"value\":\"{global_value}\",\"scope\":\"global\"}}"
        )),
    );
    assert_eq!(status, 200, "env_secret set global body: {body}");
    assert_contains(&body, "\"name\":\"ELEVENLABS_API_KEY\"", "env_secret set global name");
    assert_contains(&body, "\"scope\":\"global\"", "env_secret set global scope");
    assert!(
        !body.contains(global_value),
        "env_secret set global must not echo the value: {body}"
    );
    let global_id = json_id_with_prefix(&body, "sec_");

    let (status, body) = http_request(
        "PUT",
        server.port,
        "/api/experimental/secret",
        Some(&format!(
            "{{\"name\":\"ELEVENLABS_API_KEY\",\"value\":\"{project_value}\",\"scope\":\"project\",\"projectID\":\"test-project\"}}"
        )),
    );
    assert_eq!(status, 200, "env_secret set project body: {body}");
    assert_contains(&body, "\"scope\":\"project\"", "env_secret set project scope");
    assert_contains(&body, "\"projectID\":\"test-project\"", "env_secret set projectID");
    assert!(
        !body.contains(project_value),
        "env_secret set project must not echo the value: {body}"
    );
    let project_id = json_id_with_prefix(&body, "sec_");
    assert_ne!(project_id, global_id, "env_secret distinct scopes have distinct ids: {body}");

    // Rotation updates in place: same id, new value never echoed.
    let (status, body) = http_request(
        "PUT",
        server.port,
        "/api/experimental/secret",
        Some(&format!(
            "{{\"name\":\"ELEVENLABS_API_KEY\",\"value\":\"{rotated_value}\",\"scope\":\"project\",\"projectID\":\"test-project\"}}"
        )),
    );
    assert_eq!(status, 200, "env_secret rotate body: {body}");
    assert_eq!(
        json_id_with_prefix(&body, "sec_"),
        project_id,
        "env_secret rotation keeps id: {body}"
    );
    assert!(!body.contains(rotated_value), "env_secret rotation must not echo the value: {body}");

    // List (global + project for this projectID): two summaries, no values.
    let (status, body) = http_request("GET", server.port, list_path, None);
    assert_eq!(status, 200, "env_secret list body: {body}");
    assert_eq!(
        body.matches("ELEVENLABS_API_KEY").count(),
        2,
        "env_secret list holds global+project summaries: {body}"
    );
    for leaked in [global_value, project_value, rotated_value] {
        assert!(!body.contains(leaked), "env_secret list must not contain {leaked:?}: {body}");
    }

    // Remove the project secret: only the global summary remains.
    let (status, body) = http_request(
        "DELETE",
        server.port,
        "/api/experimental/secret?name=ELEVENLABS_API_KEY&scope=project&projectID=test-project",
        None,
    );
    assert_eq!(status, 204, "env_secret remove body: {body}");
    let (status, body) = http_request("GET", server.port, list_path, None);
    assert_eq!(status, 200, "env_secret list after remove body: {body}");
    assert_eq!(
        body.matches("ELEVENLABS_API_KEY").count(),
        1,
        "env_secret list after remove: {body}"
    );
    assert_contains(&body, "\"scope\":\"global\"", "env_secret list after remove scope");
    assert!(!body.contains("\"scope\":\"project\""), "env_secret project summary gone: {body}");

    // Project scope without projectID is a 400 InvalidRequestError.
    let (status, body) = http_request(
        "PUT",
        server.port,
        "/api/experimental/secret",
        Some("{\"name\":\"MISSING_PROJECT_KEY\",\"value\":\"some_value\",\"scope\":\"project\"}"),
    );
    assert_eq!(status, 400, "env_secret missing projectID body: {body}");
    assert_contains(&body, "\"InvalidRequestError\"", "env_secret missing projectID tag");

    // Turning the experiment back off immediately re-locks the endpoints.
    write_dir_config(&server, "{\"experimental\":{\"env_secrets\":false}}");
    let (status, body) = http_request("GET", server.port, list_path, None);
    assert_eq!(status, 403, "env_secret relocked list body: {body}");
    assert_contains(&body, "\"ForbiddenError\"", "env_secret relocked tag");
}

/// A-class file, ported: real snapshots —
/// `heap-dump.test.ts:41-122` (401 unauthenticated, 400
/// `InvalidRequestError` for a relative `?directory=`, two dumps
/// with distinct private snapshot files under the log dir and
/// `{path,pid,memory}` payloads, snapshot shape, then a failed
/// write (log path is a file → 500 `UnknownError` naming the path)
/// that does not block later snapshots). Upstream uses short-lived
/// tmpdir roots and drives the handler twice concurrently; this
/// port passes `?directory=` explicitly, dumps sequentially, and
/// asserts `pid` against the server child's pid.
#[test]
fn heap_dump_snapshot() {
    let server = start_server();
    let log_dir = server.directory.join("log");
    let log_arg = log_dir.display().to_string();

    let (status, body) = http_request("POST", server.port, "/api/debug/heap-dump", Some(""));
    assert_eq!(status, 401, "heap_dump unauthenticated body: {body}");
    assert_contains(&body, "\"UnauthorizedError\"", "heap_dump unauthenticated tag");

    let (status, body) = http_request_auth("POST", server.port, "/api/debug/heap-dump?directory=capture", Some(""), Some(AUTH));
    assert_eq!(status, 400, "heap_dump relative directory body: {body}");
    assert_contains(&body, "\"InvalidRequestError\"", "heap_dump relative directory tag");

    let dump = |server: &Server| -> (String, i64, String) {
        let path = format!("/api/debug/heap-dump?directory={}", server.directory.join("log").display());
        let (status, body) = http_request_auth("POST", server.port, &path, Some(""), Some(AUTH));
        assert_eq!(status, 200, "heap_dump body: {body}");
        let file = json_string_after(&body, "\"path\":\"");
        let pid = json_i64_after(&body, "\"pid\":");
        (file, pid, body)
    };
    let (path1, pid1, body1) = dump(&server);
    let (path2, pid2, body2) = dump(&server);
    assert_ne!(path1, path2, "heap_dump snapshots have distinct paths: {body1} vs {body2}");
    let server_pid = i64::from(server.child.id());
    for (path, pid, body) in [(&path1, pid1, &body1), (&path2, pid2, &body2)] {
        assert_eq!(pid, server_pid, "heap_dump pid is the server pid: {body}");
        for key in ["rss", "heapTotal", "heapUsed", "external", "arrayBuffers"] {
            assert_contains(body, &format!("\"{key}\":"), "heap_dump memory keys");
        }
        assert!(
            json_i64_after(body, "\"rss\":") > json_i64_after(body, "\"heapUsed\":"),
            "heap_dump rss exceeds heapUsed: {body}"
        );
        let (dirname, basename) = path.rsplit_once('/').expect("heap_dump path has a parent");
        assert_eq!(dirname, log_arg, "heap_dump path is under the log directory: {path}");
        assert!(
            basename.starts_with(&format!("heap-{server_pid}-")),
            "heap_dump basename starts with heap-<pid>-: {basename}"
        );
        let metadata = std::fs::metadata(path).unwrap_or_else(|err| panic!("heap_dump file {path} exists: {err}"));
        assert!(metadata.len() > 0, "heap_dump file {path} is non-empty");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                metadata.permissions().mode() & 0o777,
                0o600,
                "heap_dump file {path} is private (0600)"
            );
        }
    }
    // The log directory holds exactly the two snapshot files.
    let mut on_disk: Vec<String> = std::fs::read_dir(&log_dir)
        .expect("read heap log directory")
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    on_disk.sort();
    let mut expected: Vec<String> = [&path1, &path2]
        .iter()
        .map(|path| path.rsplit('/').next().unwrap_or(path).to_string())
        .collect();
    expected.sort();
    assert_eq!(on_disk, expected, "heap_dump log dir contents match the returned paths");

    // First snapshot parses as a V8-shaped snapshot document.
    let snapshot = std::fs::read_to_string(&path1).expect("read first heap snapshot");
    assert!(
        json_i64_after(&snapshot, "\"node_count\":") > 0,
        "heap snapshot node_count > 0: {snapshot}"
    );
    assert_contains(&snapshot, "\"self_size\"", "heap snapshot meta node_fields");

    // A file where the directory should be fails the write with 500.
    let blocked = server.directory.join("logfile");
    std::fs::write(&blocked, "").expect("create heap logfile blocker");
    let blocked_arg = blocked.display().to_string();
    let (status, body) = http_request_auth(
        "POST",
        server.port,
        &format!("/api/debug/heap-dump?directory={blocked_arg}"),
        Some(""),
        Some(AUTH),
    );
    assert_eq!(status, 500, "heap_dump failed write body: {body}");
    assert_contains(&body, "\"UnknownError\"", "heap_dump failed write tag");
    assert_contains(
        &body,
        "Failed to write heap snapshot: EEXIST:",
        "heap_dump failed write message (upstream regex E[A-Z]+: …)",
    );
    assert_contains(&body, &blocked_arg, "heap_dump failed write names the path");
    assert_contains(&body, "\"ref\":\"err_", "heap_dump failed write ref");

    // …and does not block later snapshots once the blocker is gone.
    std::fs::remove_file(&blocked).expect("remove heap logfile blocker");
    let (path3, _, _) = dump(&server);
    assert!(
        std::path::Path::new(&path3).exists(),
        "heap_dump recovered snapshot exists: {path3}"
    );
}

/// Partial port of `job.test.ts:29-60` (injected `Job.Service` via a
/// `Layer.effect` override; lists by session, kind, descendants until
/// completion notice clears them): the unknown-session rejection
/// (`job.test.ts:57-59`) and the empty known-session/unfiltered
/// listings. `job_list` (`src/routes_misc.rs`) validates `sessionID`
/// against the engine when present and answers the empty located
/// list otherwise. Deliberately excluded (still class C): the
/// populated cases needing a fake `Job.Service` Layer override / job
/// store — kind/descendant filtering and completion clearing have no
/// Rust injection point yet (`job_cancel` remains always-204).
#[test]
fn job_list_ignored() {
    let server = start_server();
    let (status, body) = http_request(
        "GET",
        server.port,
        "/api/experimental/job?sessionID=ses_00000000000000000000000001",
        None,
    );
    assert_eq!(
        status, 404,
        "job list for unknown session must be 404 SessionNotFoundError, got {status} with body {body}"
    );
    assert_contains(&body, "\"SessionNotFoundError\"", "job unknown-session tag");

    // No sessionID: the unfiltered (empty) list.
    let (status, body) = http_request("GET", server.port, "/api/experimental/job", None);
    assert_eq!(status, 200, "job list unfiltered body: {body}");
    assert_contains(&body, "\"data\":[]", "job list unfiltered data");

    // A known session lists (empty) instead of rejecting.
    let (status, body) = http_request("POST", server.port, "/api/session", Some("{}"));
    assert_eq!(status, 200, "job session create body: {body}");
    let session_id = json_id_with_prefix(&body, "ses_");
    let (status, body) = http_request("GET", server.port, &format!("/api/experimental/job?sessionID={session_id}"), None);
    assert_eq!(status, 200, "job list known session body: {body}");
    assert_contains(&body, "\"data\":[]", "job list known-session data");
}

/// R55: wire leg of `machine-iroh.test.ts` (the upstream file runs
/// 12/12 in upstream-c since r54 via gated endpoint injection over
/// real QUIC; see `docs/r54-machine-iroh-seam.md`). Ported here: the
/// machines-enabled add returns a join whose reach appends the
/// `{type:"iroh"}` entry after the caller's URL reach. The
/// carrier-level legs (900-message reassembly, Noise pairing, 1008
/// refusal, hello-refused flush) are upstream-c TS-worker legs and
/// intentionally not duplicated here.
#[test]
fn machine_iroh_add_join_wire_leg() {
    let server = start_server_with_password("secret");
    write_dir_config(&server, "{\"experimental\":{\"machines\":true}}");

    let (status, body) = http_request_auth(
        "POST",
        server.port,
        "/api/experimental/machine",
        Some("{\"name\":\"gpu\",\"reach\":[{\"type\":\"url\",\"url\":\"wss://home.example/api/experimental/machine/link\"}]}"),
        Some(AUTH),
    );
    assert_eq!(status, 200, "machine add body: {body}");
    assert_contains(&body, "\"type\":\"url\"", "caller URL reach preserved");
    assert_contains(&body, "\"type\":\"iroh\"", "iroh reach appended by Rust endpoint");
    assert_contains(&body, "\"join\":\"", "join string present in add response");

    let (status, list) = http_request_auth("GET", server.port, "/api/experimental/machine", None, Some(AUTH));
    assert_eq!(status, 200, "machine list body: {list}");
    assert_contains(&list, "\"id\":\"gpu\"", "added machine lists");
}

/// `machine-link.test.ts` upgrade leg on a no-password (embedded)
/// server: the link route upgrades 101 (the full WS/Noise behavior
/// is pinned by the `machine_link_bb_*` black-box legs below; the
/// upstream file itself stays NOT-RUN — TestClock/TS-object legs are
/// structural, see `docs/r62-machine-link-mirrors.md`).
#[test]
fn machine_link_ignored() {
    let server = start_server();
    write_dir_config(&server, "{\"experimental\":{\"machines\":true}}");
    let status = ws_upgrade_status(server.port, "/api/experimental/machine/link");
    assert_eq!(
        status, 101,
        "machine link WS upgrade must succeed, got {status} (accept_empty stub, src/routes_misc.rs:9271)"
    );
}

/// R62 (machine-link :517 embedded half): on a no-password server
/// the link route answers without credentials — plain GET is the
/// unknown-route 404 and a full upgrade is 101.
#[test]
fn machine_link_embedded_no_password_shape() {
    let server = start_server();
    write_dir_config(&server, "{\"experimental\":{\"machines\":true}}");
    let (status, body) = http_request("GET", server.port, "/api/experimental/machine/link", None);
    assert_eq!(status, 404, "embedded plain GET link must be 404: {body}");
    let status = ws_upgrade_status(server.port, "/api/experimental/machine/link");
    assert_eq!(status, 101, "embedded link upgrade without password must be 101, got {status}");
}

/// Partial port (+WS remainder class C) of
/// `machine-routes.test.ts:34-53,82-105`: every management route
/// without the server password is 401 (list/add/remove/update), the
/// authenticated add succeeds, and a freshly added machine lists as
/// `unpaired` (known, never paired — no link session exists in the
/// `src/routes_misc.rs` store). The server is spawned with
/// `OPENCODE_RUST_PASSWORD=secret` (the `AUTH` header above), except
/// the wrong-password probe. Deliberately excluded (still class
/// C+B): the `Iroh.Testing` `provideService` injection and the `ws:`
/// dial of `MACHINE_LINK_PATH`, plus any paired/online transition.
#[test]
fn machine_routes_ignored() {
    let server = start_server_with_password("secret");

    // Unauthenticated: all four management routes are 401.
    for (label, method, path, body) in [
        ("list", "GET", "/api/experimental/machine", None),
        (
            "add",
            "POST",
            "/api/experimental/machine",
            Some("{\"name\":\"ws1\",\"reach\":[{\"type\":\"url\",\"url\":\"https://x\"}]}"),
        ),
        ("remove", "DELETE", "/api/experimental/machine/ws1", None),
        ("update", "POST", "/api/experimental/machine/ws1/update", Some("{}")),
    ] {
        let (status, body) = http_request(method, server.port, path, body);
        assert_eq!(
            status, 401,
            "machine {label} without the server password must be 401 (machine-routes.test.ts:82-105), got {status} with body {body}"
        );
        assert_contains(&body, "\"UnauthorizedError\"", "machine unauthenticated tag");
    }

    // A wrong Basic password is likewise 401 (`opencode:wrong`).
    let (status, body) = http_request_auth(
        "GET",
        server.port,
        "/api/experimental/machine",
        None,
        Some("Basic b3BlbmNvZGU6d3Jvbmc="),
    );
    assert_eq!(status, 401, "machine list wrong password body: {body}");

    // Authenticated add, then the machine lists as unpaired.
    let (status, body) = http_request_auth(
        "POST",
        server.port,
        "/api/experimental/machine",
        Some("{\"name\":\"ws1\",\"reach\":[{\"type\":\"url\",\"url\":\"https://x\"}]}"),
        Some(AUTH),
    );
    assert_eq!(status, 200, "machine add authenticated body: {body}");
    let (status, body) = http_request_auth("GET", server.port, "/api/experimental/machine", None, Some(AUTH));
    assert_eq!(status, 200, "machine list authenticated body: {body}");
    assert_contains(&body, "\"id\":\"ws1\"", "machine list contains added machine");
    assert_contains(&body, "\"type\":\"unpaired\"", "machine list freshly added is unpaired");
    assert!(!body.contains("\"type\":\"online\""), "machine list must not claim online: {body}");
}

/// C-partial (disk provider) + A slice (workspace seed): the upstream
/// fixture injects a memory `WorkspaceDriver` and creates the workspace
/// in-process (`machine-workspace-routes.test.ts:18-51,65-72`), then
/// reads `<wrk_id>:/workspace/a.txt` as `hello workspace`.
/// This port seeds the disk-provider registry from the served
/// directory's `machine.workspaces` config (`src/main.rs` startup,
/// `{name|id, directory, provider?}`; relative directories resolve
/// against the served directory), writes the file, restarts, and reads
/// it through the machine file route. The registry is also now exposed
/// over HTTP (`POST/GET /api/experimental/machine/workspace`,
/// `GET …/workspace/{name}` — `machine_workspace_*` handlers in
/// `src/routes_misc.rs`, gated like the other machine routes); the
/// create-based lifecycle is covered by `machine_workspace_crud`
/// below. The memory/broken injected-driver cases
/// (`WorkspaceDriver.node.replace`, 503 `ServiceUnavailableError` on
/// connect failure) remain class C.
#[test]
fn machine_workspace_routes_active() {
    let mut server = start_server();
    // Seed via served-dir config at startup (machine.workspaces),
    // then restart so the seed is read.
    std::fs::write(
        server.directory.join("opencode.json"),
        r#"{"machine":{"workspaces":[{"name":"wrk_test123","directory":".","provider":"disk"}]}}"#,
    )
    .expect("write workspace seed config");
    std::fs::create_dir_all(server.directory.join("workspace")).expect("workspace dir");
    std::fs::write(server.directory.join("workspace/a.txt"), "hello workspace").expect("workspace file");
    server.restart();
    let (status, body) = http_request_auth(
        "GET",
        server.port,
        "/api/experimental/machine/file/read?path=wrk_test123:/workspace/a.txt",
        None,
        Some(AUTH),
    );
    assert_eq!(
        status, 200,
        "workspace file read must be 200 (machine-workspace-routes.test.ts:65-72), \
         got {status} with body {body} (workspace seed missing, registry empty)"
    );
    assert_eq!(body, "hello workspace", "workspace file contents");
}

/// A slice — workspace management routes over the disk registry:
/// create (`POST /api/experimental/machine/workspace`), then the
/// created `wrk_…` id resolves through the machine file read, lists,
/// gets by id, and 404s for an unknown id; create errors (duplicate
/// id, invalid name) and the `experimental.machines` gate are pinned
/// too. Upstream exercises the same registry in-process through
/// `Workspace.Service` (`machine-workspace-routes.test.ts:60-72`);
/// this route surface is the Rust shim's local disk-provider equivalent.
#[test]
fn machine_workspace_crud() {
    let server = start_server();
    let root = server.directory.join("wsroot");
    std::fs::create_dir_all(&root).expect("workspace root");
    std::fs::write(root.join("a.txt"), "crud workspace").expect("workspace file");
    let root_str = root.display().to_string();

    // Create; the reply carries the info record under `data`.
    let create_body = format!("{{\"name\":\"wrk_crud123\",\"directory\":\"{root_str}\",\"provider\":\"disk\"}}");
    let (status, body) = http_request("POST", server.port, "/api/experimental/machine/workspace", Some(&create_body));
    assert_eq!(status, 200, "workspace create body: {body}");
    assert_contains(&body, "\"data\":{", "workspace create data envelope");
    assert_contains(&body, "\"id\":\"wrk_crud123\"", "workspace create id");
    assert_contains(&body, &format!("\"directory\":\"{root_str}\""), "workspace create directory");

    // Duplicate id and an invalid (non-`wrk_`) name are rejected.
    let (status, body) = http_request("POST", server.port, "/api/experimental/machine/workspace", Some(&create_body));
    assert_eq!(status, 409, "workspace duplicate create body: {body}");
    assert_contains(&body, "\"ConflictError\"", "workspace duplicate create tag");
    let (status, body) = http_request(
        "POST",
        server.port,
        "/api/experimental/machine/workspace",
        Some(&format!("{{\"name\":\"nope\",\"directory\":\"{root_str}\"}}")),
    );
    assert_eq!(status, 400, "workspace invalid name body: {body}");
    assert_contains(&body, "\"InvalidRequestError\"", "workspace invalid name tag");

    // The registered id resolves through the machine file read route.
    let (status, body) = http_request(
        "GET",
        server.port,
        "/api/experimental/machine/file/read?path=wrk_crud123:/a.txt",
        None,
    );
    assert_eq!(status, 200, "workspace file read body: {body}");
    assert_eq!(body, "crud workspace", "workspace file contents");

    // List contains the id; get by id returns its info.
    let (status, body) = http_request("GET", server.port, "/api/experimental/machine/workspace", None);
    assert_eq!(status, 200, "workspace list body: {body}");
    assert_contains(&body, "\"data\":[", "workspace list data envelope");
    assert_contains(&body, "\"id\":\"wrk_crud123\"", "workspace list contains created id");
    let (status, body) = http_request("GET", server.port, "/api/experimental/machine/workspace/wrk_crud123", None);
    assert_eq!(status, 200, "workspace get body: {body}");
    assert_contains(&body, "\"id\":\"wrk_crud123\"", "workspace get id");
    assert_contains(&body, &format!("\"directory\":\"{root_str}\""), "workspace get directory");

    // Unknown id is the upstream workspace 404.
    let (status, body) = http_request("GET", server.port, "/api/experimental/machine/workspace/wrk_missing", None);
    assert_eq!(status, 404, "workspace get unknown body: {body}");
    assert_contains(&body, "\"MachineNotFoundError\"", "workspace get unknown tag");

    // Disabling experimental.machines gates all three routes.
    write_dir_config(&server, "{\"experimental\":{\"machines\":false}}");
    for (label, method, path, payload) in [
        ("list", "GET", "/api/experimental/machine/workspace", None),
        (
            "create",
            "POST",
            "/api/experimental/machine/workspace",
            Some(format!("{{\"name\":\"wrk_gated\",\"directory\":\"{root_str}\"}}")),
        ),
        ("get", "GET", "/api/experimental/machine/workspace/wrk_crud123", None),
    ] {
        let (status, body) = http_request(method, server.port, path, payload.as_deref());
        assert_eq!(status, 403, "workspace {label} gated body: {body}");
        assert_contains(&body, "\"ForbiddenError\"", "workspace gated tag");
    }
}

/// C-partial, ported black-box: `options.test.ts:1-42` is a direct
/// `Schema.decodeUnknownOption(ServerOptions)` unit file (no HTTP).
/// Its port-range cases (`:7-14`) are unit-tested in-crate by
/// `src/options.rs` (`decode_port` / `decode_options`); reproduced
/// here at process level because the standalone binary's port arrives
/// via env/`--port`. Upstream accepts ephemeral port `0` (`options.ts:62`,
/// `0..=65_535`, asserted `Some` at `options.test.ts:8-9`); the Rust
/// listener binds port 0, logs the actual port, reserves that port and
/// reports it in `/api/info`. The remaining upstream cases (`:16-42`:
/// `app` metadata, `events.persist`, `cors`, embedder `fetch`) have no
/// fields in the Rust `{port, host}` shape and are not claimed.
#[test]
fn options_schema() {
    // Valid port spawns fine (the shared harness leg): ready server
    // answering GET /api/info on 200.
    let server = start_server();
    let (status, body) = http_request("GET", server.port, "/api/info", None);
    assert_eq!(status, 200, "options_schema valid-port /api/info body: {body}");
    drop(server);

    // Port 0: binds an OS-assigned ephemeral port, logs it, and reports
    // that actual port in /api/info.
    let _serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let (mut child, directory, db_path) = spawn_with_env_port0();
    let stdout = child.stdout.take().expect("port0 child stdout piped");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        use std::io::BufRead;
        for line in std::io::BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Some(rest) = line.split("listening on http://").nth(1) {
                if let Some(port) = rest
                    .split_whitespace()
                    .next()
                    .and_then(|authority| authority.rsplit(':').next())
                    .and_then(|value| value.parse::<u16>().ok())
                {
                    let _ = tx.send(port);
                }
                break;
            }
        }
    });
    let bound_port = match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(port) => port,
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            panic!("opencode-rust with OPENCODE_RUST_PORT=0 did not log a bound port within 5s");
        }
    };
    assert_ne!(bound_port, 0, "bound ephemeral port must be nonzero");
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut info_body = None;
    while Instant::now() < deadline {
        if let Ok((status, body)) = try_http_request("GET", bound_port, "/api/info", None) {
            if status == 200 {
                info_body = Some(body);
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let _ = child.kill();
    let _ = child.wait();
    let info_body = info_body.unwrap_or_else(|| panic!("port0 server did not answer GET /api/info on bound port {bound_port}"));
    assert_contains(
        &info_body,
        &format!("\"urls\":[\"http://127.0.0.1:{bound_port}\"]"),
        "options_schema port0 /api/info reports bound port",
    );
    for suffix in ["", "-wal", "-shm"] {
        let path = PathBuf::from(format!("{}{}", db_path.display(), suffix));
        let _ = std::fs::remove_file(path);
    }
    let _ = std::fs::remove_dir_all(&directory);

    // Out-of-range ports (upstream `options.test.ts:11-14`: -1 and
    // 65536 decode to None) reject at process level: the child exits
    // nonzero pre-bind instead of serving.
    for bad_port in ["-1", "65536"] {
        let suffix = unique_suffix();
        let directory = std::env::temp_dir().join(format!("opencode-rust-official-experimental-badport-{suffix}"));
        std::fs::create_dir_all(&directory).expect("create temp directory for bad-port spawn");
        let db_path = std::env::temp_dir().join(format!("opencode-rust-official-experimental-badport-{suffix}.db"));
        let mut child = Command::new(env!("CARGO_BIN_EXE_opencode-rust"))
            .env("OPENCODE_RUST_PORT", bad_port)
            .env("OPENCODE_RUST_HOST", HOST)
            .env("OPENCODE_RUST_DB", &db_path)
            .env("OPENCODE_RUST_DIRECTORY", &directory)
            .env_remove("OPENCODE_RUST_PASSWORD")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn opencode-rust binary with invalid port");
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(25)),
                Ok(None) => break None,
                Err(err) => panic!("failed to poll bad-port child: {err}"),
            }
        };
        let status = status.unwrap_or_else(|| {
            let _ = child.kill();
            let _ = child.wait();
            panic!("opencode-rust with OPENCODE_RUST_PORT={bad_port} did not exit within 5s")
        });
        assert!(!status.success(), "invalid port {bad_port} must exit nonzero, got {status}");
        assert_eq!(
            status.code(),
            Some(2),
            "invalid port {bad_port} exits with usage code 2, got {status}"
        );
        let _ = std::fs::remove_dir_all(&directory);
    }
}

/// A-class file, ported: device/session push CRUD —
/// `push-routes.test.ts:57-164` (register/list/remove device,
/// update phones, session bells, persisted settings). The public
/// key is a fixed 65-byte uncompressed-point-shaped literal (the
/// Rust route echoes it verbatim; upstream mints a real ECDH key
/// client-side). Includes the upstream rejection assertions: a
/// non-https `callbackURL` and non-UUID device id are 400, a past
/// bell `until` is 400, and bells for a child session are 400 on
/// both the device and shared session routes.
#[test]
fn push_device_crud() {
    let server = start_server();
    let device_id = "12345678-1234-1234-1234-123456789abc";
    // 0x04 || 0x01..=0x40, base64: a 65-byte uncompressed point shape.
    let public_key = "BAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8gISIjJCUmJygpKissLS4vMDEyMzQ1Njc4OTo7PD0+P0A=";
    let register_body = format!(
        "{{\"callbackURL\":\"https://relay.example.com/v2/notify/sealed\",\"expiresAt\":{},\"publicKey\":\"{public_key}\",\"platform\":\"android\",\"name\":\"Pixel\",\"formats\":[1]}}",
        now_ms() + 86_400_000
    );

    // Register, list (no callback URL or public key leaks), remove×2.
    let (status, body) = http_request_auth(
        "PUT",
        server.port,
        &format!("/api/experimental/push/device/{device_id}"),
        Some(&register_body),
        Some(AUTH),
    );
    assert_eq!(status, 200, "push register body: {body}");
    assert_contains(&body, &format!("\"publicKey\":\"{public_key}\""), "push register echoes publicKey");

    let (status, body) = http_request_auth("GET", server.port, "/api/experimental/push", None, Some(AUTH));
    assert_eq!(status, 200, "push list body: {body}");
    assert_contains(&body, &format!("\"id\":\"{device_id}\""), "push list contains device");
    assert!(!body.contains("/v2/notify"), "push list must not leak the callback URL: {body}");
    assert!(!body.contains(public_key), "push list must not leak the public key: {body}");

    // A non-https callback URL and a non-UUID device id are 400.
    let bad_callback = register_body.replace("https://relay.example.com", "http://relay.example.com");
    let (status, body) = http_request_auth(
        "PUT",
        server.port,
        &format!("/api/experimental/push/device/{device_id}"),
        Some(&bad_callback),
        Some(AUTH),
    );
    assert_eq!(status, 400, "push bad callback URL body: {body}");
    let (status, body) = http_request_auth(
        "PUT",
        server.port,
        "/api/experimental/push/device/NOT-A-UUID",
        Some(&register_body),
        Some(AUTH),
    );
    assert_eq!(status, 400, "push bad device id body: {body}");

    // Unknown device PATCH is a 404 naming the deviceID.
    let unknown_id = "12345678-1234-1234-1234-123456789abd";
    let (status, body) = http_request_auth(
        "PATCH",
        server.port,
        &format!("/api/experimental/push/device/{unknown_id}"),
        Some("{\"paused\":true}"),
        Some(AUTH),
    );
    assert_eq!(status, 404, "push patch unknown body: {body}");
    assert_contains(&body, &format!("\"deviceID\":\"{unknown_id}\""), "push patch unknown deviceID");

    // Pause, then change the default bell level; pause persists.
    let until = now_ms() + 3_600_000;
    let (status, body) = http_request_auth(
        "PATCH",
        server.port,
        &format!("/api/experimental/push/device/{device_id}"),
        Some("{\"paused\":true}"),
        Some(AUTH),
    );
    assert_eq!(status, 200, "push patch paused body: {body}");
    assert_contains(&body, "\"paused\":true", "push patch paused flag");
    assert_contains(&body, "\"settings\":{\"default\":\"all\"}", "push patch default settings");
    let (status, body) = http_request_auth(
        "PATCH",
        server.port,
        &format!("/api/experimental/push/device/{device_id}"),
        Some("{\"settings\":{\"default\":\"attention\"}}"),
        Some(AUTH),
    );
    assert_eq!(status, 200, "push patch settings body: {body}");
    assert_contains(&body, "\"paused\":true", "push patch settings keeps paused");
    assert_contains(&body, "\"settings\":{\"default\":\"attention\"}", "push patch settings level");

    // Device session bell, shared session bell, global settings.
    let (status, body) = http_request_auth(
        "PUT",
        server.port,
        &format!("/api/experimental/push/device/{device_id}/session/ses_push"),
        Some(&format!("{{\"level\":\"attention\",\"until\":{until}}}")),
        Some(AUTH),
    );
    assert_eq!(status, 200, "push device session bell body: {body}");
    assert_contains(
        &body,
        &format!("\"data\":{{\"level\":\"attention\",\"until\":{until}}}"),
        "push device bell echo",
    );
    let (status, body) = http_request_auth(
        "PUT",
        server.port,
        "/api/experimental/push/session/ses_push",
        Some("{\"level\":\"none\"}"),
        Some(AUTH),
    );
    assert_eq!(status, 200, "push shared session bell body: {body}");
    assert_contains(&body, "\"data\":{\"level\":\"none\"}", "push shared bell echo");
    let (status, body) = http_request_auth(
        "PUT",
        server.port,
        "/api/experimental/push/settings",
        Some(&format!("{{\"paused\":true,\"until\":{until}}}")),
        Some(AUTH),
    );
    assert_eq!(status, 200, "push settings body: {body}");
    assert_contains(
        &body,
        &format!("\"data\":{{\"paused\":true,\"until\":{until}}}"),
        "push settings echo",
    );

    // Everything persists into GET /api/experimental/push.
    let (status, body) = http_request_auth("GET", server.port, "/api/experimental/push", None, Some(AUTH));
    assert_eq!(status, 200, "push persisted list body: {body}");
    assert_contains(
        &body,
        &format!("\"settings\":{{\"paused\":true,\"until\":{until}}}"),
        "push persisted settings",
    );
    assert_contains(
        &body,
        "\"sessions\":{\"ses_push\":{\"level\":\"none\"}}",
        "push persisted shared bells",
    );
    assert_contains(&body, "\"paused\":true", "push persisted device paused");
    assert_contains(&body, "\"default\":\"attention\"", "push persisted device settings");
    assert_contains(
        &body,
        &format!("\"ses_push\":{{\"level\":\"attention\",\"until\":{until}}}"),
        "push persisted device bell",
    );

    // An unknown bell level is a 400.
    let (status, body) = http_request_auth(
        "PUT",
        server.port,
        "/api/experimental/push/session/ses_push",
        Some("{\"level\":\"loud\"}"),
        Some(AUTH),
    );
    assert_eq!(status, 400, "push bad bell level body: {body}");

    // A past bell `until` is a 400.
    let (status, body) = http_request_auth(
        "PUT",
        server.port,
        "/api/experimental/push/session/ses_push",
        Some("{\"level\":\"none\",\"until\":1000}"),
        Some(AUTH),
    );
    assert_eq!(status, 400, "push past bell until body: {body}");

    // Ordinary (parent) sessions carry bells; child/subagent sessions
    // are rejected with 400 on both the device and shared routes.
    let (status, body) = http_request("POST", server.port, "/api/session", Some("{\"title\":\"Parent\"}"));
    assert_eq!(status, 200, "push parent session create body: {body}");
    let parent_id = json_id_with_prefix(&body, "ses_");
    let (status, body) = http_request(
        "POST",
        server.port,
        "/api/session",
        Some(&format!("{{\"parentID\":\"{parent_id}\",\"title\":\"Child\"}}")),
    );
    assert_eq!(status, 200, "push child session create body: {body}");
    let child_id = json_id_with_prefix(&body, "ses_");
    let (status, body) = http_request_auth(
        "PUT",
        server.port,
        &format!("/api/experimental/push/device/{device_id}/session/{child_id}"),
        Some("{\"level\":\"none\"}"),
        Some(AUTH),
    );
    assert_eq!(status, 400, "push device child session bell body: {body}");
    let (status, body) = http_request_auth(
        "PUT",
        server.port,
        &format!("/api/experimental/push/session/{child_id}"),
        Some("{\"level\":\"none\"}"),
        Some(AUTH),
    );
    assert_eq!(status, 400, "push shared child session bell body: {body}");
    let (status, body) = http_request_auth(
        "PUT",
        server.port,
        &format!("/api/experimental/push/session/{parent_id}"),
        Some("{\"level\":\"none\"}"),
        Some(AUTH),
    );
    assert_eq!(status, 200, "push parent session bell body: {body}");
    let (status, body) = http_request_auth(
        "DELETE",
        server.port,
        &format!("/api/experimental/push/session/{parent_id}"),
        Some(""),
        Some(AUTH),
    );
    assert_eq!(status, 204, "push parent session bell delete body: {body}");

    // Clearing bells empties both maps; removing the device is
    // idempotently 204 and the device list empties.
    let (status, body) = http_request_auth(
        "DELETE",
        server.port,
        &format!("/api/experimental/push/device/{device_id}/session/ses_push"),
        Some(""),
        Some(AUTH),
    );
    assert_eq!(status, 204, "push device session bell delete body: {body}");
    let (status, body) = http_request_auth(
        "DELETE",
        server.port,
        "/api/experimental/push/session/ses_push",
        Some(""),
        Some(AUTH),
    );
    assert_eq!(status, 204, "push shared session bell delete body: {body}");
    let (status, body) = http_request_auth("GET", server.port, "/api/experimental/push", None, Some(AUTH));
    assert_eq!(status, 200, "push cleared list body: {body}");
    assert_contains(&body, "\"sessions\":{}", "push cleared shared bells");
    assert_eq!(
        body.matches("\"sessions\":{}").count(),
        2,
        "push cleared bells on shared and device maps: {body}"
    );
    assert!(!body.contains("ses_push"), "push cleared bells everywhere: {body}");

    for _ in 0..2 {
        let (status, body) = http_request_auth(
            "DELETE",
            server.port,
            &format!("/api/experimental/push/device/{device_id}"),
            Some(""),
            Some(AUTH),
        );
        assert_eq!(status, 204, "push device delete body: {body}");
    }
    let (status, body) = http_request_auth("GET", server.port, "/api/experimental/push", None, Some(AUTH));
    assert_eq!(status, 200, "push empty list body: {body}");
    assert_contains(&body, "\"devices\":[]", "push devices empty after removal");
}

/// C: Effect tracer internals — `request-tracing.test.ts:6-50`
/// (`withoutParentSpan` direct import, custom `Tracer.make` /
/// `NativeSpan` parentage assertions; second test `:52-87` asserts
/// handler spans nest under the request span, not
/// `ServerProcess.start`).
/// Wire-feasible subset: the generate handler forwards inbound
/// `traceparent`/`tracestate` (`generate_text_handler` →
/// `generate_text_traced` → `Provider::stream_chat`) and the
/// OpenAI-compatible providers echo them on the outbound request.
/// This test observes that end to end: a std `TcpListener` mock
/// provider captures request headers, and three
/// `POST /api/experimental/generate/text` calls pin (1) the first
/// inbound pair reaches the provider unchanged, (2) a different
/// inbound `traceparent` replaces it, (3) a call without trace
/// headers sends none. Effect `NativeSpan` parentage stays
/// unobservable over HTTP.
/// Existing binary (sequential probe, port 14419): the handler
/// answers 502 `provider not registered: mockprov` and the mock sees
/// zero requests, because `Registry::get` (`src/providers/mod.rs`)
/// carries only `openrouter`/`opencode-go`; config-defined providers
/// are catalog-only. The same probe with `OPENROUTER_BASE_URL`
/// pointed at the mock returns 200 and captures the expected
/// traceparent/tracestate, so the blocker is config-provider
/// dispatch, not trace wiring. ACTIVE since round 18: the generic
/// OpenAI-compatible config provider (`src/providers/config_provider.rs`)
/// registers `providers.*` entries for dispatch, so the mock provider
/// works black-box.
#[test]
fn request_tracing_propagates_traceparent_active() {
    let (mock_base_url, captured) = start_mock_provider();
    let config = format!(
        r#"{{"providers":{{"mockprov":{{"name":"Mock Provider","package":"aisdk:@ai-sdk/openai-compatible","settings":{{"apiKey":"secret","baseURL":"{mock_base_url}","fetchModels":false}},"models":{{"mock-1":{{}}}}}}}}}}"#
    );
    let server = start_server_with_config(&config);

    let first_traceparent = "00-11111111111111111111111111111111-2222222222222222-01";
    let second_traceparent = "00-33333333333333333333333333333333-4444444444444444-01";

    let (status, body) = post_generate_text(server.port, Some(first_traceparent), Some("c=1"));
    assert_eq!(
        status, 200,
        "generate/text with trace headers must reach the mock provider, got {status} body {body} \
         (config-provider dispatch missing)"
    );
    let (status, body) = post_generate_text(server.port, Some(second_traceparent), Some("c=2"));
    assert_eq!(status, 200, "second generate/text call body: {body}");
    let (status, body) = post_generate_text(server.port, None, None);
    assert_eq!(status, 200, "third generate/text call body: {body}");

    let captured = captured.lock().unwrap_or_else(|err| err.into_inner());
    assert_eq!(captured.len(), 3, "mock provider saw one request per generate call");
    assert_eq!(
        captured_header(&captured[0], "traceparent"),
        Some(first_traceparent),
        "first provider request traceparent"
    );
    assert_eq!(
        captured_header(&captured[0], "tracestate"),
        Some("c=1"),
        "first provider request tracestate"
    );
    assert_eq!(
        captured_header(&captured[1], "traceparent"),
        Some(second_traceparent),
        "second provider request traceparent"
    );
    assert_ne!(
        captured_header(&captured[1], "traceparent"),
        captured_header(&captured[0], "traceparent"),
        "second traceparent differs from first"
    );
    assert_eq!(
        captured_header(&captured[1], "tracestate"),
        Some("c=2"),
        "second provider request tracestate"
    );
    assert_eq!(
        captured_header(&captured[2], "traceparent"),
        None,
        "third provider request has no traceparent"
    );
    assert_eq!(
        captured_header(&captured[2], "tracestate"),
        None,
        "third provider request has no tracestate"
    );
}

/// Variant spawn helper mirroring `start_server_with_config` in
/// tests/official_session2.rs: `config::load` reads
/// `<directory>/opencode.json`, so the fixture must be written before
/// `spawn_server_child`; `start_server_inner` creates an empty
/// directory and spawns immediately.
fn start_server_with_config(opencode_json: &str) -> Server {
    let serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let suffix = unique_suffix();
    let directory = std::env::temp_dir().join(format!("opencode-rust-official-experimental-config-{suffix}"));
    std::fs::create_dir_all(&directory).expect("create temp directory for config server");
    std::fs::write(directory.join("opencode.json"), opencode_json).expect("write fixture opencode.json");
    let db_path = std::env::temp_dir().join(format!("opencode-rust-official-experimental-config-{suffix}.db"));

    let child = spawn_server_child(&directory, &db_path, None);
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

/// Mock OpenAI-compatible provider: captures the lowercased headers of
/// every request and answers a chat-completion JSON body. Returns its
/// base URL (for `providers.<id>.settings.baseURL`) and the captures.
fn start_mock_provider() -> (String, std::sync::Arc<Mutex<Vec<Vec<(String, String)>>>>) {
    let listener = std::net::TcpListener::bind((HOST, 0)).expect("bind mock provider listener");
    let port = listener.local_addr().expect("mock provider address").port();
    let captured = std::sync::Arc::new(Mutex::new(Vec::new()));
    let sink = captured.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let header_end = loop {
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    break Some(pos + 4);
                }
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break None,
                    Ok(n) => raw.extend_from_slice(&buf[..n]),
                }
            };
            let Some(header_end) = header_end else { continue };
            let head = String::from_utf8_lossy(&raw[..header_end]).into_owned();
            let mut headers = Vec::new();
            let mut length = 0usize;
            for line in head.split("\r\n").skip(1) {
                let Some((name, value)) = line.split_once(':') else { continue };
                let name = name.trim().to_ascii_lowercase();
                let value = value.trim().to_owned();
                if name == "content-length" {
                    length = value.parse().unwrap_or(0);
                }
                headers.push((name, value));
            }
            let mut remaining = length.saturating_sub(raw.len() - header_end);
            while remaining > 0 {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => remaining = remaining.saturating_sub(n),
                }
            }
            sink.lock().unwrap_or_else(|err| err.into_inner()).push(headers);
            let payload = r#"{"id":"x","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    (format!("http://{HOST}:{port}"), captured)
}

fn captured_header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(header, _)| header.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

fn post_generate_text(port: u16, traceparent: Option<&str>, tracestate: Option<&str>) -> (u16, String) {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).expect("connect generate server");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set generate read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("set generate write timeout");

    let payload = r#"{"prompt":"hi","model":{"providerID":"mockprov","id":"mock-1"}}"#;
    let mut request = format!(
        "POST /api/experimental/generate/text HTTP/1.1\r\nHost: {HOST}:{port}\r\nAccept: application/json\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        payload.len()
    );
    for (name, value) in [("traceparent", traceparent), ("tracestate", tracestate)] {
        if let Some(value) = value {
            request.push_str(&format!("{name}: {value}\r\n"));
        }
    }
    request.push_str("\r\n");
    request.push_str(payload);

    stream.write_all(request.as_bytes()).expect("write generate request");
    let raw = read_response(&mut stream).expect("read generate response");
    parse_response(&raw).expect("parse generate response")
}

/// B: SSE transport + space store — `space.test.ts:21-47` opens
/// `/api/event` and reads framed SSE chunks; sync/subscribe/write
/// follow a space across restart (`:47+`), a second client's
/// catch-up (`:330-428`) is downstream of the same stream wiring.
/// Ported against `GET /api/event` (`src/main.rs:1186`,
/// `event_stream`) and the space routes (`src/routes_misc.rs:8128+`,
/// `src/space.rs`). Deliberately excluded upstream assertions:
/// every anonymous-call rejection (`:184-192`, `:321` — anonymous
/// write/sync/subscribe/unsubscribe/reset and an unauthenticated
/// `GET /api/event` must be 401 `UnauthorizedError`; the Rust
/// handlers perform no password check, so they return 200/204 —
/// fix: gate `space_write`/`space_sync`/`space_subscribe`/
/// `space_unsubscribe`/`space_reset` in `src/routes_misc.rs` and
/// `event_stream` in `src/main.rs` on the server password), and
/// the 1024-change / 1 MiB write caps (`:239-296`, partly probed
/// for the cheap 400s asserted below).
#[test]
fn space_sse() {
    let mut server = start_server();
    let write_space =
        |server: &Server, payload: &str| http_request_auth("POST", server.port, "/api/experimental/space/write", Some(payload), Some(AUTH));
    let sync_space =
        |server: &Server, payload: &str| http_request_auth("POST", server.port, "/api/experimental/space/sync", Some(payload), Some(AUTH));

    // A stream subscribing to no space still connects at once and
    // receives its other events (session.created here).
    let mut plain = SseClient::connect(server.port, "/api/event?types=session.created", Some(AUTH));
    assert_eq!(plain.status(), 200, "space plain SSE status");
    let connected = plain.next_event();
    assert_contains(&connected, "\"type\":\"server.connected\"", "space plain connected type");
    let plain_stream = json_string_after(&connected, "\"stream\":\"");
    assert_eq!(plain_stream.len(), 36, "space stream id is a uuid: {connected}");

    let (status, body) = http_request_auth("POST", server.port, "/api/session", Some("{}"), Some(AUTH));
    assert_eq!(status, 200, "space session create body: {body}");
    assert_contains(&plain.next_event(), "\"type\":\"session.created\"", "space plain session.created");

    // One write and one sync cover several spaces.
    let (status, body) = write_space(
        &server,
        "{\"changes\":[{\"space\":\"app\",\"key\":\"draft/1\",\"value\":\"{\\\"text\\\":\\\"hi\\\",\\\"n\\\":[1,null]}\"},{\"space\":\"other\",\"key\":\"draft/1\",\"value\":\"elsewhere\"}]}",
    );
    assert_eq!(status, 200, "space write body: {body}");
    assert_contains(&body, "\"space\":\"app\"", "space write app head");
    assert_contains(&body, "\"space\":\"other\"", "space write other head");
    assert_contains(&body, "\"revision\":1", "space write revision 1");

    let mut reader = SseClient::connect(server.port, "/api/event?types=session.created", Some(AUTH));
    assert_eq!(reader.status(), 200, "space reader SSE status");
    let reader_connected = reader.next_event();
    let reader_stream = json_string_after(&reader_connected, "\"stream\":\"");
    assert_ne!(reader_stream, plain_stream, "space streams have distinct ids");

    let (status, body) = sync_space(&server, "{\"spaces\":[{\"space\":\"app\"},{\"space\":\"other\"}]}");
    assert_eq!(status, 200, "space sync body: {body}");
    let epoch = json_string_after(&body, "\"epoch\":\"");
    assert_contains(&body, "\"type\":\"snapshot\"", "space sync snapshot pages");
    assert_contains(&body, &format!("\"cursor\":\"{epoch}.1\""), "space sync cursor at revision 1");
    assert_contains(&body, "draft/1", "space sync entry key");
    assert_contains(&body, "elsewhere", "space sync other-space entry");

    // Between sync and subscribe: the catch-up event arrives first.
    let (status, body) = write_space(&server, "{\"changes\":[{\"space\":\"app\",\"key\":\"draft/2\",\"value\":\"2\"}]}");
    assert_eq!(status, 200, "space write draft/2 body: {body}");
    let (status, body) = http_request_auth(
        "POST",
        server.port,
        "/api/experimental/space/subscribe",
        Some(&format!(
            "{{\"stream\":\"{reader_stream}\",\"spaces\":[{{\"space\":\"app\",\"cursor\":\"{epoch}.1\"}}]}}"
        )),
        Some(AUTH),
    );
    assert_eq!(status, 204, "space subscribe body: {body}");
    let catchup = reader.next_event();
    assert_contains(&catchup, "\"type\":\"experimental.space.updated\"", "space catch-up type");
    assert_contains(&catchup, "\"key\":\"draft/2\"", "space catch-up key");
    assert_contains(&catchup, "\"value\":\"2\"", "space catch-up value");
    assert_contains(&catchup, "\"revision\":2", "space catch-up revision");

    // Writes to other spaces are not delivered; a delete and the
    // next session.created follow, in revision order.
    let (status, _) = write_space(
        &server,
        "{\"changes\":[{\"space\":\"other\",\"key\":\"draft/1\",\"value\":\"unseen\"}]}",
    );
    assert_eq!(status, 200, "space write other unseen status");
    let (status, _) = write_space(&server, "{\"changes\":[{\"space\":\"app\",\"key\":\"draft/1\",\"value\":null}]}");
    assert_eq!(status, 200, "space delete draft/1 status");
    let (status, _) = http_request_auth("POST", server.port, "/api/session", Some("{}"), Some(AUTH));
    assert_eq!(status, 200, "space second session create status");
    let deleted = reader.next_event();
    assert_contains(&deleted, "\"type\":\"experimental.space.deleted\"", "space deleted type");
    assert_contains(&deleted, "\"key\":\"draft/1\"", "space deleted key");
    assert_contains(&deleted, "\"revision\":3", "space deleted revision");
    assert_contains(&reader.next_event(), "\"type\":\"session.created\"", "space reader session.created");
    // The stream that subscribed to nothing sees no space events.
    assert_contains(
        &plain.next_event(),
        "\"type\":\"session.created\"",
        "space plain second session.created",
    );

    // Unsubscribing a space the stream does not follow succeeds;
    // a closed stream cannot be subscribed again.
    let (status, body) = http_request_auth(
        "POST",
        server.port,
        "/api/experimental/space/unsubscribe",
        Some(&format!("{{\"stream\":\"{plain_stream}\",\"spaces\":[\"never\"]}}")),
        Some(AUTH),
    );
    assert_eq!(status, 204, "space unsubscribe never body: {body}");
    drop(reader);
    drop(plain);
    // The server notices the client close asynchronously (transport
    // poll), so poll until the closed stream reads as gone instead
    // of asserting on the first response (CI-load race).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let (status, body) = loop {
        let (status, body) = http_request_auth(
            "POST",
            server.port,
            "/api/experimental/space/subscribe",
            Some(&format!(
                "{{\"stream\":\"{reader_stream}\",\"spaces\":[{{\"space\":\"app\",\"cursor\":\"{epoch}.3\"}}]}}"
            )),
            Some(AUTH),
        );
        if status == 400 || std::time::Instant::now() >= deadline {
            break (status, body);
        }
        assert_eq!(status, 204, "space subscribe while close propagates body: {body}");
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert_eq!(status, 400, "space subscribe closed stream body: {body}");
    assert_contains(&body, "\"stream_not_found\"", "space subscribe closed stream kind");
    assert_contains(&body, "\"field\":\"stream\"", "space subscribe closed stream field");

    // Offline batch: repeated updates, create+delete, deletes of
    // already-deleted keys — the head reports revision 7, and a
    // delta sync from revision 3 carries only the net changes.
    let (status, body) = write_space(
        &server,
        "{\"changes\":[{\"space\":\"app\",\"key\":\"draft/2\",\"value\":\"3\"},{\"space\":\"app\",\"key\":\"draft/2\",\"value\":\"4\"},{\"space\":\"app\",\"key\":\"draft/3\",\"value\":\"x\"},{\"space\":\"app\",\"key\":\"draft/3\",\"value\":null},{\"space\":\"app\",\"key\":\"draft/3\",\"value\":null},{\"space\":\"app\",\"key\":\"draft/1\",\"value\":null}]}",
    );
    assert_eq!(status, 200, "space offline write body: {body}");
    assert_contains(&body, &format!("\"cursor\":\"{epoch}.7\""), "space offline write head cursor");
    let (status, body) = sync_space(&server, &format!("{{\"spaces\":[{{\"space\":\"app\",\"cursor\":\"{epoch}.3\"}}]}}"));
    assert_eq!(status, 200, "space delta sync body: {body}");
    assert_contains(&body, "\"type\":\"delta\"", "space delta sync type");
    assert_contains(&body, "\"deleted\":[\"draft/3\"]", "space delta sync deletions");
    assert_contains(&body, "\"key\":\"draft/2\",\"value\":\"4\"", "space delta sync net entry");

    // Cheap validation caps (upstream space.test.ts:205-212,244-251).
    for (label, path, payload) in [
        ("sync zero spaces", "/api/experimental/space/sync", "{\"spaces\":[]}"),
        (
            "sync duplicate space",
            "/api/experimental/space/sync",
            "{\"spaces\":[{\"space\":\"app\"},{\"space\":\"app\"}]}",
        ),
        ("write zero changes", "/api/experimental/space/write", "{\"changes\":[]}"),
        (
            "write non-string value",
            "/api/experimental/space/write",
            "{\"changes\":[{\"space\":\"limit\",\"key\":\"c\",\"value\":1}]}",
        ),
    ] {
        let (status, body) = http_request_auth("POST", server.port, path, Some(payload), Some(AUTH));
        assert_eq!(status, 400, "space {label} body: {body}");
    }

    // Restart on the same database: a new stream subscribes with
    // the saved cursor and receives the missed change, then the
    // live delete; a reset invalidates the saved cursor (the next
    // sync is a snapshot under a fresh epoch).
    server.restart();
    let mut reader = SseClient::connect(server.port, "/api/event?types=session.created", Some(AUTH));
    assert_eq!(reader.status(), 200, "space post-restart SSE status");
    let connected = reader.next_event();
    let stream = json_string_after(&connected, "\"stream\":\"");
    let (status, body) = write_space(
        &server,
        "{\"changes\":[{\"space\":\"app\",\"key\":\"draft/4\",\"value\":\"true\"}]}",
    );
    assert_eq!(status, 200, "space post-restart write body: {body}");
    assert_contains(&body, "\"revision\":8", "space revision survives restart");
    let (status, body) = http_request_auth(
        "POST",
        server.port,
        "/api/experimental/space/subscribe",
        Some(&format!(
            "{{\"stream\":\"{stream}\",\"spaces\":[{{\"space\":\"app\",\"cursor\":\"{epoch}.7\"}}]}}"
        )),
        Some(AUTH),
    );
    assert_eq!(status, 204, "space post-restart subscribe body: {body}");
    let catchup = reader.next_event();
    assert_contains(&catchup, "\"key\":\"draft/4\"", "space post-restart catch-up key");
    assert_contains(&catchup, "\"revision\":8", "space post-restart catch-up revision");
    let (status, _) = write_space(&server, "{\"changes\":[{\"space\":\"app\",\"key\":\"draft/4\",\"value\":null}]}");
    assert_eq!(status, 200, "space post-restart delete status");
    let deleted = reader.next_event();
    assert_contains(
        &deleted,
        "\"type\":\"experimental.space.deleted\"",
        "space post-restart deleted type",
    );
    assert_contains(&deleted, "\"revision\":9", "space post-restart deleted revision");
    drop(reader);

    let (status, body) = http_request_auth("POST", server.port, "/api/experimental/space/reset", Some(""), Some(AUTH));
    assert_eq!(status, 204, "space reset body: {body}");
    let (status, body) = sync_space(&server, &format!("{{\"spaces\":[{{\"space\":\"app\",\"cursor\":\"{epoch}.7\"}}]}}"));
    assert_eq!(status, 200, "space sync after reset body: {body}");
    assert_contains(&body, "\"type\":\"snapshot\"", "space sync after reset is a snapshot");
    assert_ne!(json_string_after(&body, "\"epoch\":\""), epoch, "space epoch rotates on reset");
}

/// One parsed wire page from `POST /api/experimental/space/sync`
/// (std-only scan of the compact JSON; this test's values are plain
/// `kN` keys with numeric/`"new"` values, no escapes).
#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedSpacePage {
    kind: String,
    space: String,
    epoch: String,
    revision: i64,
    cursor: String,
    next: Option<String>,
    entries: Vec<(String, String)>,
    deleted: Vec<String>,
}

fn parse_space_page(body: &str) -> ParsedSpacePage {
    let mut entries = Vec::new();
    let mut rest = body;
    while let Some(start) = rest.find("\"key\":\"") {
        rest = &rest[start + "\"key\":\"".len()..];
        let key_end = rest.find('"').expect("unterminated key in space page");
        let key = rest[..key_end].to_string();
        rest = &rest[key_end..];
        let value_start = rest.find("\"value\":\"").expect("entry without value in space page") + "\"value\":\"".len();
        rest = &rest[value_start..];
        let value_end = rest.find('"').expect("unterminated value in space page");
        entries.push((key, rest[..value_end].to_string()));
        rest = &rest[value_end..];
    }
    let deleted = match body.find("\"deleted\":[") {
        Some(start) => {
            let rest = &body[start + "\"deleted\":[".len()..];
            let end = rest.find(']').expect("unterminated deleted array in space page");
            let inner = &rest[..end];
            let mut keys = Vec::new();
            let mut inner_rest = inner;
            while let Some(start) = inner_rest.find('"') {
                inner_rest = &inner_rest[start + 1..];
                let key_end = inner_rest.find('"').expect("unterminated deleted key in space page");
                keys.push(inner_rest[..key_end].to_string());
                inner_rest = &inner_rest[key_end + 1..];
            }
            keys
        }
        None => Vec::new(),
    };
    ParsedSpacePage {
        kind: json_string_after(body, "\"type\":\""),
        space: json_string_after(body, "\"space\":\""),
        epoch: json_string_after(body, "\"epoch\":\""),
        revision: json_i64_after(body, "\"revision\":"),
        cursor: json_string_after(body, "\"cursor\":\""),
        next: body.contains("\"next\":\"").then(|| json_string_after(body, "\"next\":\"")),
        entries,
        deleted,
    }
}

/// Client-side follower ported from upstream `follower`
/// (`space-store.test.ts:89-109`): a delta's entries and deletions
/// apply at once; a snapshot's entries apply at once and keys none
/// of its pages held are removed after its last page.
struct SpacePageFollower {
    state: std::collections::BTreeMap<String, String>,
    snapshot: Option<std::collections::BTreeSet<String>>,
}

impl SpacePageFollower {
    fn new() -> Self {
        Self {
            state: std::collections::BTreeMap::new(),
            snapshot: None,
        }
    }

    fn finish(&mut self) {
        if let Some(held) = self.snapshot.take() {
            self.state.retain(|key, _| held.contains(key));
        }
    }

    fn apply(&mut self, page: &ParsedSpacePage) {
        if page.kind == "delta" {
            self.finish();
        }
        for (key, value) in &page.entries {
            self.state.insert(key.clone(), value.clone());
        }
        if page.kind == "delta" {
            for key in &page.deleted {
                self.state.remove(key);
            }
        }
        if page.kind == "snapshot" {
            let held = self.snapshot.get_or_insert_with(std::collections::BTreeSet::new);
            for (key, _) in &page.entries {
                held.insert(key.clone());
            }
        }
        if page.next.is_none() {
            self.finish();
        }
    }
}

fn space_write_ok(server: &Server, payload: &str, context: &str) -> String {
    let (status, body) = http_request_auth("POST", server.port, "/api/experimental/space/write", Some(payload), Some(AUTH));
    assert_eq!(status, 200, "{context} body: {body}");
    body
}

/// One sync POST for space `big`; requires exactly one returned page.
fn space_sync_raw(server: &Server, cursor: Option<&str>) -> String {
    let payload = match cursor {
        Some(cursor) => format!("{{\"spaces\":[{{\"space\":\"big\",\"cursor\":\"{cursor}\"}}]}}"),
        None => "{\"spaces\":[{\"space\":\"big\"}]}".to_string(),
    };
    let (status, body) = http_request_auth("POST", server.port, "/api/experimental/space/sync", Some(&payload), Some(AUTH));
    assert_eq!(status, 200, "space paged sync body: {body}");
    assert_eq!(
        body.matches("\"space\":\"big\"").count(),
        1,
        "space paged sync must return exactly one page: {body}"
    );
    body
}

/// `syncAll` ported: follow `next` until a page has none.
fn space_sync_all_pages(server: &Server, cursor: Option<&str>) -> Vec<ParsedSpacePage> {
    let mut pages = Vec::new();
    let mut next = cursor.map(str::to_string);
    loop {
        let page = parse_space_page(&space_sync_raw(server, next.as_deref()));
        next = page.next.clone();
        pages.push(page);
        assert!(pages.len() <= 10, "space syncAll runaway cursor chain");
        if next.is_none() {
            break;
        }
    }
    pages
}

/// B: paged-sync wire leg — upstream `space-store.test.ts:129-193`
/// ("syncs a space in pages: live rows up to the starting head, then
/// a delta of what changed meanwhile"), audited wire-observable in
/// `docs/r24-space-store.md` G1-G5. `SpaceStore.BatchSize` (500) is
/// Rust `SYNC_ROW_BUDGET` (`src/space.rs:46`), spent per sync request
/// in request order; with one requested space it is that page's row
/// limit. Sequential writes between pages are sequential POSTs to
/// `/api/experimental/space/write`; pages come from
/// `/api/experimental/space/sync` (`pages[0]`, same authenticated
/// helpers as `space_sse` above).
/// Deliberately excluded (stay STRUCTURAL, no HTTP surface; r24 §3):
/// direct `SpaceRows.remove/purge/floor` on the raw DB,
/// `recordedSql` statement-count assertions, `hold()`/`Deferred`
/// gates straddling commit/delivery/subscribe, lock-ordering under
/// Fiber concurrency, and purge-cadence raw tombstone counts. The
/// purge/floor wire outcome itself (below-floor sync snapshots,
/// at/above-floor deltas) is covered by `space_purge_floor_wire_leg`
/// below via the automatic `TombstoneLimit` purge on the write
/// path. Per r24 §2 this flip replaces the old
/// `space_store_ignored` LayerNode panic body with this active wire
/// test (the `workerd_profile_ignored` pattern) and keeps that
/// excluded-cases note here, rather than splitting off a renamed
/// ignored test.
#[test]
fn space_store_paged_sync_wire_leg() {
    let server = start_server();

    // G1 seed: BatchSize + 10 = 510 sets in one write (<= the 1024 cap).
    let seed_changes: Vec<String> = (0..510)
        .map(|i| format!("{{\"space\":\"big\",\"key\":\"k{i}\",\"value\":\"{i}\"}}"))
        .collect();
    let seed_payload = format!("{{\"changes\":[{}]}}", seed_changes.join(","));
    let seed_body = space_write_ok(&server, &seed_payload, "space paged seed write");
    assert_eq!(
        json_i64_after(&seed_body, "\"revision\":"),
        510,
        "space paged seed revision: {seed_body}"
    );

    // G1 first snapshot page: 500 entries up to the starting head.
    let first_body = space_sync_raw(&server, None);
    let epoch = json_string_after(&first_body, "\"epoch\":\"");
    assert_contains(&seed_body, &format!("\"cursor\":\"{epoch}.510\""), "space paged seed cursor");
    let first = parse_space_page(&first_body);
    assert_eq!(first.kind, "snapshot", "space paged first kind");
    assert_eq!(first.space, "big", "space paged first space");
    assert_eq!(first.epoch, epoch, "space paged first epoch");
    assert_eq!(first.revision, 500, "space paged first revision (BatchSize)");
    assert_eq!(first.cursor, format!("{epoch}.500"), "space paged first cursor");
    assert_eq!(
        first.next.as_deref(),
        Some(format!("{epoch}.500.510").as_str()),
        "space paged first next"
    );
    assert!(
        !first_body.contains("\"deleted\""),
        "space paged first snapshot has no deleted field"
    );
    let expected_first: Vec<(String, String)> = (0..500).map(|i| (format!("k{i}"), i.to_string())).collect();
    assert_eq!(first.entries, expected_first, "space paged first entries k0..k499 in order");
    assert!(first.deleted.is_empty(), "space paged first deleted");

    // G2 writes between pages: four sequential POSTs, revisions 511-514.
    let between_writes: Vec<(String, i64)> = vec![
        ("{\"changes\":[{\"space\":\"big\",\"key\":\"k0\",\"value\":null}]}".to_string(), 511),
        (
            "{\"changes\":[{\"space\":\"big\",\"key\":\"k1\",\"value\":\"new\"}]}".to_string(),
            512,
        ),
        (
            "{\"changes\":[{\"space\":\"big\",\"key\":\"k505\",\"value\":\"new\"}]}".to_string(),
            513,
        ),
        (
            "{\"changes\":[{\"space\":\"big\",\"key\":\"k506\",\"value\":null}]}".to_string(),
            514,
        ),
    ];
    for (payload, revision) in &between_writes {
        let body = space_write_ok(&server, payload, "space paged between-pages write");
        assert_eq!(
            json_i64_after(&body, "\"revision\":"),
            *revision,
            "space paged between-pages revision: {body}"
        );
        assert_contains(
            &body,
            &format!("\"cursor\":\"{epoch}.{revision}\""),
            "space paged between-pages cursor",
        );
    }

    // G3 continuation snapshot page: 8 entries (k505/k506 changed meanwhile).
    let second_body = space_sync_raw(&server, first.next.as_deref());
    let second = parse_space_page(&second_body);
    assert_eq!(second.kind, "snapshot", "space paged second kind");
    assert_eq!(second.space, "big", "space paged second space");
    assert_eq!(second.epoch, epoch, "space paged second epoch");
    assert_eq!(second.revision, 510, "space paged second revision (starting head)");
    assert_eq!(second.cursor, format!("{epoch}.510"), "space paged second cursor");
    assert_eq!(
        second.next.as_deref(),
        Some(format!("{epoch}.510").as_str()),
        "space paged second next"
    );
    assert!(
        !second_body.contains("\"deleted\""),
        "space paged second snapshot has no deleted field"
    );
    let expected_second: Vec<(String, String)> = [500, 501, 502, 503, 504, 507, 508, 509]
        .into_iter()
        .map(|i| (format!("k{i}"), i.to_string()))
        .collect();
    assert_eq!(second.entries, expected_second, "space paged second entries");
    assert!(second.deleted.is_empty(), "space paged second deleted");

    // G4 delta page: what changed meanwhile, no `next`.
    let third_body = space_sync_raw(&server, second.next.as_deref());
    let third = parse_space_page(&third_body);
    assert_eq!(third.kind, "delta", "space paged third kind");
    assert_eq!(third.space, "big", "space paged third space");
    assert_eq!(third.epoch, epoch, "space paged third epoch");
    assert_eq!(third.revision, 514, "space paged third revision");
    assert_eq!(third.cursor, format!("{epoch}.514"), "space paged third cursor");
    assert_eq!(third.next, None, "space paged third has no next");
    assert_eq!(
        third.entries,
        vec![("k1".to_string(), "new".to_string()), ("k505".to_string(), "new".to_string())],
        "space paged third entries"
    );
    assert_eq!(
        third.deleted,
        vec!["k0".to_string(), "k506".to_string()],
        "space paged third deleted"
    );
    assert_contains(&third_body, "\"deleted\":[\"k0\",\"k506\"]", "space paged third deleted wire shape");

    // G5 `current`: full sync from no cursor under head 514 (2 snapshot pages).
    let current_pages = space_sync_all_pages(&server, None);
    assert_eq!(current_pages.len(), 2, "space paged current page count");
    assert!(
        current_pages.iter().all(|page| page.kind == "snapshot"),
        "space paged current pages are snapshots"
    );
    let mut current_follower = SpacePageFollower::new();
    for page in &current_pages {
        current_follower.apply(page);
    }
    let expected_current: std::collections::BTreeMap<String, String> = (0..510)
        .filter(|i| *i != 0 && *i != 506)
        .map(|i| {
            let value = if i == 1 || i == 505 { "new".to_string() } else { i.to_string() };
            (format!("k{i}"), value)
        })
        .collect();
    assert_eq!(current_follower.state.len(), 508, "space paged current entry count");
    assert!(!current_follower.state.contains_key("k0"), "space paged current lacks k0");
    assert!(!current_follower.state.contains_key("k506"), "space paged current lacks k506");
    assert_eq!(current_follower.state, expected_current, "space paged current state");

    // G5 resume loop (upstream :186-191): one cumulative follower applies
    // first/second/third in turn; from each page's cursor, syncAll reaches
    // the same current state with no snapshot page.
    let mut held = SpacePageFollower::new();
    for (index, page) in [&first, &second, &third].into_iter().enumerate() {
        held.apply(page);
        let resumed = space_sync_all_pages(&server, Some(&page.cursor));
        assert_eq!(resumed.len(), 1, "space paged resume from {} page count", page.cursor);
        assert!(
            resumed.iter().all(|resumed_page| resumed_page.kind != "snapshot"),
            "space paged resume from {} has no snapshot page",
            page.cursor
        );
        let resumed_page = &resumed[0];
        assert_eq!(resumed_page.kind, "delta", "space paged resume kind");
        assert_eq!(resumed_page.space, "big", "space paged resume space");
        assert_eq!(resumed_page.epoch, epoch, "space paged resume epoch");
        assert_eq!(resumed_page.revision, 514, "space paged resume revision");
        assert_eq!(resumed_page.cursor, format!("{epoch}.514"), "space paged resume cursor");
        assert_eq!(resumed_page.next, None, "space paged resume has no next");
        match index {
            0 => {
                let expected: Vec<(String, String)> = [500, 501, 502, 503, 504, 507, 508, 509]
                    .into_iter()
                    .map(|i| (format!("k{i}"), i.to_string()))
                    .chain([("k1".to_string(), "new".to_string()), ("k505".to_string(), "new".to_string())])
                    .collect();
                assert_eq!(resumed_page.entries, expected, "space paged resume from 500 entries");
                assert_eq!(
                    resumed_page.deleted,
                    vec!["k0".to_string(), "k506".to_string()],
                    "space paged resume from 500 deleted"
                );
            }
            1 => {
                assert_eq!(
                    resumed_page.entries,
                    vec![("k1".to_string(), "new".to_string()), ("k505".to_string(), "new".to_string())],
                    "space paged resume from 510 entries"
                );
                assert_eq!(
                    resumed_page.deleted,
                    vec!["k0".to_string(), "k506".to_string()],
                    "space paged resume from 510 deleted"
                );
            }
            _ => {
                assert!(resumed_page.entries.is_empty(), "space paged resume from 514 entries empty");
                assert!(resumed_page.deleted.is_empty(), "space paged resume from 514 deleted empty");
            }
        }
        let mut replay = SpacePageFollower {
            state: held.state.clone(),
            snapshot: None,
        };
        for resumed_page in &resumed {
            replay.apply(resumed_page);
        }
        assert_eq!(
            replay.state, expected_current,
            "space paged resume from {} reaches current",
            page.cursor
        );
    }
}

/// B: purge/floor wire leg — upstream `space-store.test.ts:281-317`
/// ("a cursor below the space's floor gets a snapshot and one at or
/// above it a delta, after a restart too"), `:319-355` ("a delta
/// page whose deletions were purged meanwhile comes back as a
/// snapshot"), and the `:914-973` cadence case's first-delete-after-
/// restart outcome. Upstream stages these with raw
/// `SpaceRows.remove`/`purge(db, space, 2)` on the database, which
/// has no HTTP surface; the wire-reachable trigger is the same
/// purge the store runs itself on the write path
/// (`space-store.ts` `tombstoned`: `TombstoneLimit = 10_000`
/// tombstones kept, checked on the first tombstone-creating delete
/// after a start and then every `PurgeInterval = 64` such deletes;
/// `core/space.ts` `purge` deletes the oldest excess tombstones
/// and raises the space's floor to the highest purged revision).
/// Staging is therefore scaled to that limit, in 1000-change write
/// batches (each batch's deletes trip a check), and every expected
/// revision below is derived from that arithmetic. Wire semantics
/// under test: a delta cursor **below** the floor can no longer
/// report every deletion after it, so sync returns a snapshot
/// (live rows only, no `deleted`); a cursor **at or above** the
/// floor still gets the delta, its `deleted` naming only the
/// tombstones still retained after the cursor; subscribe below
/// the floor gets `experimental.space.resync`
/// (`space-store.test.ts:597-660`'s purged-space leg, minus its
/// `recordedSql` counts). Deliberately excluded (stay STRUCTURAL):
/// the raw `purge(db, space, 2)` staging itself, `recordedSql`
/// statement counts, `hold()`/`Deferred` gates, and `:914-973`'s
/// raw tombstone-count/floor reads (only the restart first-delete
/// purge outcome is ported, as a floor advance).
#[test]
fn space_purge_floor_wire_leg() {
    let mut server = start_server();

    // --- Below/at/above the floor (`:281-317`, scaled) -------------
    // `d` survives; `t0..t10999` are set (revisions 2..=11001) and
    // then deleted in batches of 1000 (tombstone revisions
    // 11002..=22001). Each delete batch trips a purge check;
    // checks at 1000..=10000 tombstones purge nothing, and the
    // eleventh batch (11000 tombstones) purges the oldest 1000
    // (`t0..t999`, revisions 11002..=12001), raising the floor to
    // 12001 and keeping the newest 10000 tombstones.
    let body = space_write_ok(
        &server,
        "{\"changes\":[{\"space\":\"big\",\"key\":\"d\",\"value\":\"d\"}]}",
        "space purge survivor write",
    );
    assert_eq!(json_i64_after(&body, "\"revision\":"), 1, "space purge survivor revision: {body}");
    let seed_cursor = json_string_after(&body, "\"cursor\":\"");
    let epoch = seed_cursor.rsplit_once('.').expect("seed cursor shape").0.to_string();
    for start in (0..11_000).step_by(1000) {
        let changes: Vec<String> = (start..start + 1000)
            .map(|i| format!("{{\"space\":\"big\",\"key\":\"t{i}\",\"value\":\"{i}\"}}"))
            .collect();
        let body = space_write_ok(
            &server,
            &format!("{{\"changes\":[{}]}}", changes.join(",")),
            "space purge seed write",
        );
        assert_eq!(
            json_i64_after(&body, "\"revision\":"),
            1 + start + 1000,
            "space purge seed batch at {start}: {body}"
        );
    }
    for start in (0..11_000).step_by(1000) {
        let changes: Vec<String> = (start..start + 1000)
            .map(|i| format!("{{\"space\":\"big\",\"key\":\"t{i}\",\"value\":null}}"))
            .collect();
        let body = space_write_ok(
            &server,
            &format!("{{\"changes\":[{}]}}", changes.join(",")),
            "space purge delete write",
        );
        assert_eq!(
            json_i64_after(&body, "\"revision\":"),
            12_001 + start,
            "space purge delete batch at {start}: {body}"
        );
    }
    // Floor is now 12001, head 22001.
    let floor = 12_001;

    // Below the floor: a snapshot (upstream sync at `.4`).
    let below_body = space_sync_raw(&server, Some(&format!("{epoch}.{}", floor - 1)));
    let below = parse_space_page(&below_body);
    assert_eq!(below.kind, "snapshot", "space purge below-floor kind");
    assert_eq!(below.revision, 22_001, "space purge below-floor revision");
    assert_eq!(below.cursor, format!("{epoch}.22001"), "space purge below-floor cursor");
    assert_eq!(below.next, None, "space purge below-floor has no next");
    assert_eq!(
        below.entries,
        vec![("d".to_string(), "d".to_string())],
        "space purge below-floor entries (live rows only)"
    );
    assert!(below.deleted.is_empty(), "space purge below-floor deleted");
    assert!(
        !below_body.contains("\"deleted\""),
        "space purge below-floor snapshot has no deleted field"
    );
    // A stale follower holding every key converges via the snapshot.
    let mut stale = SpacePageFollower::new();
    stale.state.insert("d".to_string(), "d".to_string());
    stale.state.insert("stale".to_string(), "x".to_string());
    for i in 0..11_000 {
        stale.state.insert(format!("t{i}"), i.to_string());
    }
    stale.apply(&below);
    assert_eq!(
        stale.state,
        std::collections::BTreeMap::from([("d".to_string(), "d".to_string())]),
        "space purge below-floor snapshot drops held stale keys"
    );

    // At the floor: a delta naming only retained tombstones
    // (upstream sync at `.5` -> `deleted:["b","c"]`).
    let at_body = space_sync_raw(&server, Some(&format!("{epoch}.{floor}")));
    let at = parse_space_page(&at_body);
    assert_eq!(at.kind, "delta", "space purge at-floor kind");
    assert_eq!(at.revision, floor + 500, "space purge at-floor revision");
    assert_eq!(at.cursor, format!("{epoch}.{}", floor + 500), "space purge at-floor cursor");
    assert_eq!(
        at.next.as_deref(),
        Some(format!("{epoch}.{}", floor + 500).as_str()),
        "space purge at-floor next"
    );
    assert!(at.entries.is_empty(), "space purge at-floor entries");
    let expected_at: Vec<String> = (1000..1500).map(|i| format!("t{i}")).collect();
    assert_eq!(at.deleted, expected_at, "space purge at-floor deleted (retained tombstones)");

    // Above the floor: same delta shape, shifted by one revision
    // (upstream sync at `.6` -> `deleted:["c"]`).
    let above = parse_space_page(&space_sync_raw(&server, Some(&format!("{epoch}.{}", floor + 1))));
    assert_eq!(above.kind, "delta", "space purge above-floor kind");
    assert_eq!(above.revision, floor + 501, "space purge above-floor revision");
    let expected_above: Vec<String> = (1001..1501).map(|i| format!("t{i}")).collect();
    assert_eq!(above.deleted, expected_above, "space purge above-floor deleted");

    // --- After a restart too (`:281-317` boots again) --------------
    server.restart();
    let below = parse_space_page(&space_sync_raw(&server, Some(&format!("{epoch}.{}", floor - 1))));
    assert_eq!(below.epoch, epoch, "space purge epoch survives restart");
    assert_eq!(below.kind, "snapshot", "space purge below-floor kind after restart");
    assert_eq!(below.revision, 22_001, "space purge below-floor revision after restart");
    assert_eq!(
        below.entries,
        vec![("d".to_string(), "d".to_string())],
        "space purge below-floor entries after restart"
    );
    let at = parse_space_page(&space_sync_raw(&server, Some(&format!("{epoch}.{floor}"))));
    assert_eq!(at.kind, "delta", "space purge at-floor kind after restart");
    assert_eq!(at.deleted, expected_at, "space purge at-floor deleted after restart");

    // --- First delete after a restart purges again (`:914-973`) ----
    // A restarted store checks on its first tombstone-creating
    // delete: one more live key (`post`, revision 22002) deleted
    // (22003) makes 10001 tombstones, so the oldest retained one
    // (`t1000`, revision 12002) is purged and the floor advances
    // to 12002.
    let body = space_write_ok(
        &server,
        "{\"changes\":[{\"space\":\"big\",\"key\":\"post\",\"value\":\"p\"}]}",
        "space purge post-restart set",
    );
    assert_eq!(
        json_i64_after(&body, "\"revision\":"),
        22_002,
        "space purge post set revision: {body}"
    );
    let body = space_write_ok(
        &server,
        "{\"changes\":[{\"space\":\"big\",\"key\":\"post\",\"value\":null}]}",
        "space purge post-restart delete",
    );
    assert_eq!(
        json_i64_after(&body, "\"revision\":"),
        22_003,
        "space purge post delete revision: {body}"
    );
    let new_floor = floor + 1;
    let below = parse_space_page(&space_sync_raw(&server, Some(&format!("{epoch}.{floor}"))));
    assert_eq!(below.kind, "snapshot", "space purge old floor is below the new floor");
    assert_eq!(below.revision, 22_003, "space purge new below-floor revision");
    assert_eq!(
        below.entries,
        vec![("d".to_string(), "d".to_string())],
        "space purge new below-floor entries"
    );

    // From the new floor, syncAll is 20 delta pages naming every
    // retained tombstone in revision order, and a follower that
    // held the state at the floor converges to the survivor. (Local
    // follow-`next` loop: the shared `space_sync_all_pages` guard
    // allows only 10 pages, and 10000 retained tombstones page at
    // 500 rows each.)
    let mut delta_pages = Vec::new();
    let mut cursor = Some(format!("{epoch}.{new_floor}"));
    loop {
        let page = parse_space_page(&space_sync_raw(&server, cursor.as_deref()));
        cursor = page.next.clone();
        delta_pages.push(page);
        assert!(delta_pages.len() <= 25, "space purge delta runaway cursor chain");
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(delta_pages.len(), 20, "space purge delta page count from floor");
    assert!(
        delta_pages.iter().all(|page| page.kind == "delta"),
        "space purge delta pages from floor are all deltas"
    );
    assert!(
        delta_pages.iter().all(|page| page.entries.is_empty()),
        "space purge delta pages from floor have no entries"
    );
    let mut all_deleted: Vec<String> = Vec::new();
    for page in &delta_pages {
        all_deleted.extend(page.deleted.iter().cloned());
    }
    let expected_deleted: Vec<String> = (1001..11_000)
        .map(|i| format!("t{i}"))
        .chain(std::iter::once("post".to_string()))
        .collect();
    assert_eq!(all_deleted, expected_deleted, "space purge delta deletions from floor");
    assert_eq!(delta_pages[19].revision, 22_003, "space purge last delta revision");
    assert_eq!(delta_pages[19].next, None, "space purge last delta has no next");
    let mut held = SpacePageFollower::new();
    held.state.insert("d".to_string(), "d".to_string());
    for i in 1001..11_000 {
        held.state.insert(format!("t{i}"), i.to_string());
    }
    for page in &delta_pages {
        held.apply(page);
    }
    assert_eq!(
        held.state,
        std::collections::BTreeMap::from([("d".to_string(), "d".to_string())]),
        "space purge delta from floor converges to survivor"
    );

    // Subscribe below the floor resyncs instead of replaying the
    // purged deletions (`:597-660` purged-space leg).
    let mut reader = SseClient::connect(server.port, "/api/event?types=session.created", Some(AUTH));
    assert_eq!(reader.status(), 200, "space purge subscribe SSE status");
    let connected = reader.next_event();
    let stream = json_string_after(&connected, "\"stream\":\"");
    let (status, body) = http_request_auth(
        "POST",
        server.port,
        "/api/experimental/space/subscribe",
        Some(&format!(
            "{{\"stream\":\"{stream}\",\"spaces\":[{{\"space\":\"big\",\"cursor\":\"{epoch}.{floor}\"}}]}}"
        )),
        Some(AUTH),
    );
    assert_eq!(status, 204, "space purge subscribe below floor body: {body}");
    let resync = reader.next_event();
    assert_contains(
        &resync,
        "\"type\":\"experimental.space.resync\"",
        "space purge subscribe resync type",
    );
    assert_contains(&resync, "\"space\":\"big\"", "space purge subscribe resync space");
    drop(reader);

    // --- Delta page purged meanwhile (`:319-355`, scaled) ----------
    // On the fresh `app` space: the client holds `k0..k9` (revision
    // 10), 500 new keys and two tombstones follow, and the first
    // delta page from `.10` is the 500 new keys. Deleting `k2` and
    // then creating+deleting 9998 filler keys trips the automatic
    // purge on the last delete batch: 10001 tombstones purge the
    // oldest one (`k0`, revision 511), so the floor becomes 511 —
    // exactly upstream's raw-`purge(…, 2)` outcome — and following
    // the delta page's `next` (`.510`, below the floor) comes back
    // as snapshot pages instead of a delta.
    let write_app = |payload: &str, context: &str, revision: i64| {
        let body = space_write_ok(&server, payload, context);
        assert_eq!(json_i64_after(&body, "\"revision\":"), revision, "{context} revision: {body}");
    };
    let ks: Vec<String> = (0..10)
        .map(|i| format!("{{\"space\":\"app\",\"key\":\"k{i}\",\"value\":\"{i}\"}}"))
        .collect();
    write_app(&format!("{{\"changes\":[{}]}}", ks.join(",")), "space purge app seed k", 10);
    let us: Vec<String> = (0..500)
        .map(|i| format!("{{\"space\":\"app\",\"key\":\"u{i}\",\"value\":\"{i}\"}}"))
        .collect();
    write_app(&format!("{{\"changes\":[{}]}}", us.join(",")), "space purge app seed u", 510);
    write_app(
        "{\"changes\":[{\"space\":\"app\",\"key\":\"k0\",\"value\":null},{\"space\":\"app\",\"key\":\"k1\",\"value\":null}]}",
        "space purge app delete k0 k1",
        512,
    );
    let sync_app = |cursor: Option<&str>| -> ParsedSpacePage {
        let payload = match cursor {
            Some(cursor) => format!("{{\"spaces\":[{{\"space\":\"app\",\"cursor\":\"{cursor}\"}}]}}"),
            None => "{\"spaces\":[{\"space\":\"app\"}]}".to_string(),
        };
        let (status, body) = http_request_auth("POST", server.port, "/api/experimental/space/sync", Some(&payload), Some(AUTH));
        assert_eq!(status, 200, "space purge app sync body: {body}");
        assert_eq!(
            body.matches("\"space\":\"app\"").count(),
            1,
            "space purge app sync must return exactly one page: {body}"
        );
        parse_space_page(&body)
    };
    let first = sync_app(Some(&format!("{epoch}.10")));
    assert_eq!(first.kind, "delta", "space purge app first kind");
    assert_eq!(first.revision, 510, "space purge app first revision");
    assert_eq!(first.cursor, format!("{epoch}.510"), "space purge app first cursor");
    assert_eq!(
        first.next.as_deref(),
        Some(format!("{epoch}.510").as_str()),
        "space purge app first next"
    );
    let expected_us: Vec<(String, String)> = (0..500).map(|i| (format!("u{i}"), i.to_string())).collect();
    assert_eq!(first.entries, expected_us, "space purge app first entries");
    assert!(first.deleted.is_empty(), "space purge app first deleted");

    write_app(
        "{\"changes\":[{\"space\":\"app\",\"key\":\"k2\",\"value\":null}]}",
        "space purge app delete k2",
        513,
    );
    for start in (0..9998).step_by(1000) {
        let end = (start + 1000).min(9998);
        let changes: Vec<String> = (start..end)
            .map(|i| format!("{{\"space\":\"app\",\"key\":\"z{i}\",\"value\":\"{i}\"}}"))
            .collect();
        let body = space_write_ok(
            &server,
            &format!("{{\"changes\":[{}]}}", changes.join(",")),
            "space purge app filler set",
        );
        assert_eq!(
            json_i64_after(&body, "\"revision\":"),
            513 + end,
            "space purge app filler set batch at {start}: {body}"
        );
    }
    for start in (0..9998).step_by(1000) {
        let end = (start + 1000).min(9998);
        let changes: Vec<String> = (start..end)
            .map(|i| format!("{{\"space\":\"app\",\"key\":\"z{i}\",\"value\":null}}"))
            .collect();
        let body = space_write_ok(
            &server,
            &format!("{{\"changes\":[{}]}}", changes.join(",")),
            "space purge app filler delete",
        );
        assert_eq!(
            json_i64_after(&body, "\"revision\":"),
            10_511 + end,
            "space purge app filler delete batch at {start}: {body}"
        );
    }
    // Head is now 20509 and `app`'s floor is 511 (`k0` purged).
    let app_head = 20_509;

    // Following the first page's `next` snapshots instead of
    // continuing the delta: 500 then 7 entries, exactly upstream's
    // page shapes (their head was 513; here the filler keys that
    // reach the automatic limit put the head at 20509).
    let mut held = SpacePageFollower::new();
    for i in 0..10 {
        held.state.insert(format!("k{i}"), i.to_string());
    }
    held.apply(&first);
    let mut rest = Vec::new();
    let mut cursor = first.next.clone();
    loop {
        let page = sync_app(cursor.as_deref());
        cursor = page.next.clone();
        rest.push(page);
        assert!(rest.len() <= 5, "space purge app rest runaway cursor chain");
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(rest.len(), 2, "space purge app rest page count");
    assert_eq!(rest[0].kind, "snapshot", "space purge app rest first kind");
    assert_eq!(rest[0].revision, 503, "space purge app rest first revision");
    assert_eq!(rest[0].cursor, format!("{epoch}.503"), "space purge app rest first cursor");
    assert_eq!(
        rest[0].next.as_deref(),
        Some(format!("{epoch}.503.{app_head}").as_str()),
        "space purge app rest first next"
    );
    let expected_rest_first: Vec<(String, String)> = (3..10)
        .map(|i| (format!("k{i}"), i.to_string()))
        .chain((0..493).map(|i| (format!("u{i}"), i.to_string())))
        .collect();
    assert_eq!(rest[0].entries, expected_rest_first, "space purge app rest first entries");
    assert_eq!(rest[1].kind, "snapshot", "space purge app rest second kind");
    assert_eq!(rest[1].revision, app_head, "space purge app rest second revision");
    assert_eq!(rest[1].cursor, format!("{epoch}.{app_head}"), "space purge app rest second cursor");
    assert_eq!(rest[1].next, None, "space purge app rest second has no next");
    let expected_rest_second: Vec<(String, String)> = (493..500).map(|i| (format!("u{i}"), i.to_string())).collect();
    assert_eq!(rest[1].entries, expected_rest_second, "space purge app rest second entries");
    for page in &rest {
        held.apply(page);
    }
    assert!(!held.state.contains_key("k0"), "space purge app held drops k0");
    assert!(!held.state.contains_key("k2"), "space purge app held drops k2");

    // And the result is the current state (upstream `current`).
    let mut current_pages = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = sync_app(cursor.as_deref());
        cursor = page.next.clone();
        current_pages.push(page);
        assert!(current_pages.len() <= 5, "space purge app current runaway cursor chain");
        if cursor.is_none() {
            break;
        }
    }
    let mut current = SpacePageFollower::new();
    for page in &current_pages {
        current.apply(page);
    }
    assert_eq!(current.state.len(), 507, "space purge app current entry count");
    assert_eq!(held.state, current.state, "space purge app delta-then-snapshot reaches current");
}

/// R65 (space-store.test.ts:357): a restarted store resumes
/// revisions and sync from storage alone — a pre-restart cursor
/// still yields the delta (same epoch), and new writes continue
/// the revision numbering instead of restarting it. The purge
/// leg above covers floor shapes across restart; this pins the
/// plain resume path.
#[test]
fn space_restart_resumes_revisions_and_sync_leg() {
    let mut server = start_server();
    space_write_ok(
        &server,
        "{\"changes\":[{\"space\":\"big\",\"key\":\"a\",\"value\":\"1\"},{\"space\":\"big\",\"key\":\"b\",\"value\":\"2\"}]}",
        "space restart seed write",
    );
    let page = parse_space_page(&space_sync_raw(&server, None));
    assert_eq!(page.kind, "snapshot", "space restart seed kind");
    assert_eq!(page.revision, 2, "space restart seed revision");
    let epoch = page.epoch.clone();
    let cursor = page.cursor.clone();
    space_write_ok(
        &server,
        "{\"changes\":[{\"space\":\"big\",\"key\":\"c\",\"value\":\"3\"}]}",
        "space restart pre-restart write",
    );

    server.restart();

    // Delta from the pre-restart cursor: same epoch, the one
    // intervening write, nothing replayed from before it.
    let resumed = parse_space_page(&space_sync_raw(&server, Some(&cursor)));
    assert_eq!(resumed.kind, "delta", "space restart resumed kind");
    assert_eq!(resumed.epoch, epoch, "space restart resumed epoch survives restart");
    assert_eq!(resumed.revision, 3, "space restart resumed revision");
    assert_eq!(resumed.cursor, format!("{epoch}.3"), "space restart resumed cursor");
    assert_eq!(
        resumed.entries,
        vec![("c".to_string(), "3".to_string())],
        "space restart resumed entries"
    );
    assert!(resumed.deleted.is_empty(), "space restart resumed deleted");

    // Revision numbering continues across the restart.
    let after = space_write_ok(
        &server,
        "{\"changes\":[{\"space\":\"big\",\"key\":\"d\",\"value\":\"4\"}]}",
        "space restart post-restart write",
    );
    assert_eq!(
        json_i64_after(&after, "\"revision\":"),
        4,
        "space restart post-restart revision: {after}"
    );
    assert_contains(&after, &format!("\"cursor\":\"{epoch}.4\""), "space restart post-restart cursor");

    // Full sync after restart yields the whole surviving state.
    let pages = space_sync_all_pages(&server, None);
    let mut follower = SpacePageFollower::new();
    for page in &pages {
        follower.apply(page);
    }
    let expected: std::collections::BTreeMap<String, String> = [
        ("a".to_string(), "1".to_string()),
        ("b".to_string(), "2".to_string()),
        ("c".to_string(), "3".to_string()),
        ("d".to_string(), "4".to_string()),
    ]
    .into_iter()
    .collect();
    assert_eq!(follower.state, expected, "space restart full state after resume");
}

/// R65 (space-store.test.ts:662): several spaces sync in one
/// request, pages returned in request order from one row batch —
/// a snapshot for the cursor-less space and a delta for the
/// cursor-carrying one in the same response; reversing the
/// request reverses the page order.
#[test]
fn space_sync_several_spaces_one_request_leg() {
    let server = start_server();
    space_write_ok(
        &server,
        "{\"changes\":[{\"space\":\"alpha\",\"key\":\"a1\",\"value\":\"1\"},{\"space\":\"alpha\",\"key\":\"a2\",\"value\":\"2\"}]}",
        "space multi alpha write",
    );
    space_write_ok(
        &server,
        "{\"changes\":[{\"space\":\"beta\",\"key\":\"b1\",\"value\":\"3\"}]}",
        "space multi beta write",
    );
    // Warmup: sync beta alone to obtain its cursor, then advance beta.
    let (status, warmup) = http_request_auth(
        "POST",
        server.port,
        "/api/experimental/space/sync",
        Some("{\"spaces\":[{\"space\":\"beta\"}]}"),
        Some(AUTH),
    );
    assert_eq!(status, 200, "space multi beta warmup body: {warmup}");
    let beta_cursor = json_string_after(&warmup, "\"cursor\":\"");
    space_write_ok(
        &server,
        "{\"changes\":[{\"space\":\"beta\",\"key\":\"b2\",\"value\":\"4\"}]}",
        "space multi beta advance write",
    );

    let payload = format!("{{\"spaces\":[{{\"space\":\"alpha\"}},{{\"space\":\"beta\",\"cursor\":\"{beta_cursor}\"}}]}}");
    let (status, body) = http_request_auth("POST", server.port, "/api/experimental/space/sync", Some(&payload), Some(AUTH));
    assert_eq!(status, 200, "space multi sync body: {body}");
    assert_eq!(
        body.matches("\"type\":\"snapshot\"").count(),
        1,
        "space multi: exactly one snapshot page: {body}"
    );
    assert_eq!(
        body.matches("\"type\":\"delta\"").count(),
        1,
        "space multi: exactly one delta page: {body}"
    );
    let alpha_at = body.find("\"space\":\"alpha\"").expect("alpha page present");
    let beta_at = body.find("\"space\":\"beta\"").expect("beta page present");
    assert!(
        alpha_at < beta_at,
        "space multi: pages in request order (alpha before beta): {body}"
    );
    // Keys are space-unique in this fixture, so presence/absence
    // assertions are page-exact without word-level segmentation
    // (page fields serialize alphabetically).
    assert_contains(&body, "\"key\":\"a1\"", "space multi alpha snapshot carries a1");
    assert_contains(&body, "\"key\":\"a2\"", "space multi alpha snapshot carries a2");
    assert_contains(&body, "\"key\":\"b2\"", "space multi beta delta carries the intervening write");
    assert!(
        !body.contains("\"key\":\"b1\""),
        "space multi beta delta does not replay b1: {body}"
    );

    // Request order reversed -> page order reversed.
    let payload = "{\"spaces\":[{\"space\":\"beta\"},{\"space\":\"alpha\"}]}";
    let (status, body) = http_request_auth("POST", server.port, "/api/experimental/space/sync", Some(payload), Some(AUTH));
    assert_eq!(status, 200, "space multi reversed sync body: {body}");
    let alpha_at = body.find("\"space\":\"alpha\"").expect("alpha page present (reversed)");
    let beta_at = body.find("\"space\":\"beta\"").expect("beta page present (reversed)");
    assert!(beta_at < alpha_at, "space multi: reversed request reverses page order: {body}");
}

/// R66 wire-equivalent port of `workerd.test.ts:42-69`
/// (profile boot): spawned with `OPENCODE_RUST_PROFILE=workerd`
/// (the binary profile boot in `src/main.rs`, DO identity seed +
/// DO-SQL storage; see `tests/workerd_profile.rs` for the fuller
/// profile suite). The injected `version:"workerd-test"` body
/// echo (:63-64) is served from the spawn env; bare-workerd
/// locations degrade FS/PTY to typed 503s (:71-112, spot-checked
/// on fs/list). Excluded (structural, no binary surface): the
/// in-process `ServerWorkerd.create` graph, `alarm()` no-op on the
/// JS fixture, and the TestClock service legs (`:114+`).
#[test]
fn workerd_profile_boot_wire_leg() {
    let server = start_server_workerd_profile();
    let (status, body) = http_request("GET", server.port, "/api/info", None);
    assert_eq!(
        status, 401,
        "workerd profile /api/info without auth must be 401 (workerd.test.ts:51-52), got {status} with body {body}"
    );
    assert_contains(&body, "\"UnauthorizedError\"", "workerd profile unauthenticated tag");
    let (status, body) = http_request_auth("GET", server.port, "/api/info", None, Some(AUTH));
    assert_eq!(
        status, 200,
        "workerd profile authenticated /api/info must be 200 (workerd.test.ts:54-61), got {status} with body {body}"
    );
    assert_contains(&body, "\"version\":\"workerd-test\"", "workerd profile version echo (:63-64)");
    assert_contains(&body, "\"persistentPty\":false", "workerd profile persistentPty capability off");
    // Bare-workerd location: fs degrades to a typed 503 (:71-112).
    let (status, body) = http_request_auth("GET", server.port, "/api/fs/list?location[directory]=/", None, Some(AUTH));
    assert_eq!(status, 503, "workerd profile bare fs/list must be 503: {body}");
    assert_contains(&body, "\"ServiceUnavailableError\"", "workerd profile fs 503 tag");
    assert_contains(&body, "\"filesystem\"", "workerd profile fs 503 service");
}

/// Workerd-profile machine-link wire surface. The in-memory
/// `WorkerdMachineLink` pair behavior (`workerd-machine-link.test.ts`) is
/// covered by the CR-labelled pair/serve/hibernation/resume tests in
/// `src/workerd.rs`; this active binary leg verifies the workerd profile
/// exposes the machines gate, invite-capable add route, and authenticated
/// WebSocket upgrade path for `/api/experimental/machine/link`.
#[test]
fn workerd_profile_machine_link_wire_surface() {
    let server = start_server_workerd_profile();
    write_dir_config(&server, "{\"experimental\":{\"machines\":true}}");

    let (status, body) = http_request_auth("GET", server.port, "/api/experimental/machine", None, Some(AUTH));
    assert_eq!(status, 200, "workerd machine list body: {body}");
    assert_contains(&body, "\"data\":[]", "workerd machine list starts empty");

    let (status, body) = http_request_auth(
        "POST",
        server.port,
        "/api/experimental/machine",
        Some("{\"name\":\"gpu\",\"reach\":[{\"type\":\"url\",\"url\":\"wss://home.example/api/experimental/machine/link\"}]}"),
        Some(AUTH),
    );
    assert_eq!(status, 200, "workerd machine add body: {body}");
    assert_contains(&body, "\"name\":\"gpu\"", "workerd machine add name");
    assert_contains(&body, "\"join\":\"", "workerd machine add invite");

    let upgrade = ws_upgrade_status(server.port, "/api/experimental/machine/link");
    assert_eq!(upgrade, 101, "workerd machine link upgrade must return 101, got {upgrade}");

    let (status, list) = http_request_auth("GET", server.port, "/api/experimental/machine", None, Some(AUTH));
    assert_eq!(status, 200, "workerd machine list after add body: {list}");
    assert_contains(&list, "\"id\":\"gpu\"", "workerd added machine lists");
}

// ---------------------------------------------------------------------
// Round 19 auth fixes: active integration tests for the machine-file
// ticket mint gate, the stateless session-cookie HMAC, and the
// credential create/activate contract.
// ---------------------------------------------------------------------

/// `GET` with arbitrary extra request headers (cookie/origin probes).
fn http_request_with_headers(port: u16, path: &str, headers: &[(&str, &str)]) -> (u16, String) {
    try_http_request_with_headers("GET", port, path, None, headers).unwrap_or_else(|err| panic!("GET {path} with headers failed: {err}"))
}

fn try_http_request_with_headers(
    method: &str,
    port: u16,
    path: &str,
    body: Option<&str>,
    headers: &[(&str, &str)],
) -> std::io::Result<(u16, String)> {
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

/// Std-only base64 encode for building dynamic Basic credentials.
fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 { TABLE[n as usize & 63] as char } else { '=' });
    }
    out
}

/// JSON object containing exactly `"id":"<id>"`, brace-matched so nested
/// `value` objects do not truncate the entry.
fn json_object_for_id<'a>(body: &'a str, id: &str) -> &'a str {
    let marker = format!("\"id\":\"{id}\"");
    let pos = body.find(&marker).unwrap_or_else(|| panic!("id {id:?} not found in body: {body}"));
    let start = body[..pos]
        .rfind('{')
        .unwrap_or_else(|| panic!("no object start before id {id:?} in body: {body}"));
    let bytes = body.as_bytes();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (i, &byte) in bytes.iter().enumerate().skip(start) {
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return &body[start..=i];
                }
            }
            _ => {}
        }
    }
    panic!("unterminated object for id {id:?} in body: {body}")
}

fn credential_active(body: &str, id: &str) -> bool {
    let entry = json_object_for_id(body, id);
    let pos = entry
        .find("\"active\":")
        .unwrap_or_else(|| panic!("no active flag for id {id:?} in body: {body}"));
    entry[pos + "\"active\":".len()..].trim_start().starts_with("true")
}

/// R19 G1 regression: `POST /api/experimental/machine/file/ticket` is a
/// ticket *mint*, not a ticket-bearing read, so the password gate must
/// apply. With `OPENCODE_RUST_PASSWORD` set an unauthenticated mint
/// (even with a `?ticket=` query) is 401; Basic `opencode:<password>`
/// mints a path-bound URL whose ticket alone reads the file; a tampered
/// ticket is 401. `experimental.machines` is enabled through the served
/// directory config (checked after auth, like the management routes).
#[test]
fn machine_file_ticket_mint_requires_password_auth() {
    let server = start_server_with_password("secret");
    write_dir_config(&server, "{\"experimental\":{\"machines\":true}}");

    let (status, body) = http_request_auth(
        "POST",
        server.port,
        "/api/experimental/machine",
        Some("{\"name\":\"buildbox\",\"reach\":[{\"type\":\"url\",\"url\":\"https://buildbox.test\"}]}"),
        Some(AUTH),
    );
    assert_eq!(status, 200, "machine add for ticket test body: {body}");

    let target = server.directory.join("ticket-target.txt");
    std::fs::write(&target, "served through a file ticket\n").expect("write ticket target file");
    let machine_path = format!("buildbox:{}", target.display());
    let mint_body = format!("{{\"path\":{}}}", serde_json_string(&machine_path));

    // No Authorization: the global gate must reject before the handler can
    // mint, including when a bogus ticket query is supplied.
    let (status, body) = http_request(
        "POST",
        server.port,
        "/api/experimental/machine/file/ticket?ticket=fake",
        Some(&mint_body),
    );
    assert_eq!(status, 401, "unauthenticated machine ticket mint body: {body}");
    assert_contains(&body, "\"UnauthorizedError\"", "machine ticket mint unauthenticated tag");

    // Authenticated mint returns a data.url carrying a ticket.
    let (status, body) = http_request_auth(
        "POST",
        server.port,
        "/api/experimental/machine/file/ticket",
        Some(&mint_body),
        Some(AUTH),
    );
    assert_eq!(status, 200, "authenticated machine ticket mint body: {body}");
    assert_contains(&body, "\"data\":", "machine ticket mint data envelope");
    let url = json_string_after(&body, "\"url\":\"");
    assert!(
        url.starts_with("/api/experimental/machine/file/read?path="),
        "machine ticket url shape: {url}"
    );
    let (_read_path, ticket) = url
        .split_once("&ticket=")
        .unwrap_or_else(|| panic!("machine ticket url carries no ticket: {url}"));
    assert!(!ticket.is_empty(), "machine ticket url carries an empty ticket: {url}");

    // The ticket alone reads the file (route-scoped exemption).
    let (status, body) = http_request("GET", server.port, &url, None);
    assert_eq!(status, 200, "machine ticket read body: {body}");
    assert_eq!(body, "served through a file ticket\n", "machine ticket reads the bound file");

    // Tampering with the ticket value is rejected.
    let (prefix, _ticket) = url
        .split_once("&ticket=")
        .unwrap_or_else(|| panic!("machine ticket url has no ticket: {url}"));
    let forged = format!("{prefix}&ticket=ticket_forged");
    let (status, body) = http_request("GET", server.port, &forged, None);
    assert_eq!(status, 401, "forged machine ticket read body: {body}");
    assert_contains(&body, "\"UnauthorizedError\"", "forged machine ticket tag");
}

/// R36 T7 regression (`docs/r36-machine-routes.md` §3): upstream
/// `machine-routes.test.ts` "without a password a file ticket is the
/// plain read URL" expects the mint URL built with WHATWG
/// `URLSearchParams` form-encoding (`gpu%3A%7E%2Fa+b.png`), not
/// `encodeURIComponent` semantics (`gpu%3A~%2Fa%20b.png`). Pins the
/// producer string exactly (no-password plain URL, password ticket
/// URL, and the `wrk_…` workspace variant), and the consumer side:
/// form-encoded (`+`/`%7E`), producer, and legacy (`%20`/`~`) queries
/// all decode to the same path (the ticket HMAC binds the decoded
/// text), for `<machine>:~/…` and `<wrk_id>:/…` paths naming a file
/// with a space and a tilde in its name.
#[test]
fn machine_file_ticket_url_form_encoding_parity() {
    // No password: mint returns the plain read URL (T7 shape).
    {
        let server = start_server();
        write_dir_config(&server, "{\"experimental\":{\"machines\":true}}");
        let (status, body) = http_request_auth(
            "POST",
            server.port,
            "/api/experimental/machine",
            Some("{\"name\":\"gpu\",\"reach\":[{\"type\":\"url\",\"url\":\"https://gpu.test\"}]}"),
            Some(AUTH),
        );
        assert_eq!(status, 200, "machine add for encoding test body: {body}");
        std::fs::write(server.directory.join("a b.png"), "space name\n").expect("write space-name file");
        std::fs::write(server.directory.join("a b~c.png"), "tilde name\n").expect("write tilde-name file");

        let mint_url = |path: &str| -> String {
            let mint_body = format!("{{\"path\":{}}}", serde_json_string(path));
            let (status, body) = http_request("POST", server.port, "/api/experimental/machine/file/ticket", Some(&mint_body));
            assert_eq!(status, 200, "mint {path} body: {body}");
            json_string_after(&body, "\"url\":\"")
        };

        // Producer: exact upstream strings.
        let url = mint_url("gpu:~/a b.png");
        assert_eq!(
            url, "/api/experimental/machine/file/read?path=gpu%3A%7E%2Fa+b.png",
            "T7 plain ticket url"
        );
        let tilde_url = mint_url("gpu:~/a b~c.png");
        assert_eq!(
            tilde_url, "/api/experimental/machine/file/read?path=gpu%3A%7E%2Fa+b%7Ec.png",
            "tilde-name ticket url"
        );

        // Producer URL reads back.
        let (status, body) = http_request("GET", server.port, &tilde_url, None);
        assert_eq!(status, 200, "producer-url read body: {body}");
        assert_eq!(body, "tilde name\n", "producer-url read contents");

        // Consumer: form-encoded and legacy component-encoded queries
        // decode to the same machine path (`~/` expands to the served
        // directory; a mid-name `~` stays literal).
        for (encoded, expected) in [
            ("gpu%3A%7E%2Fa+b.png", "space name\n"),
            ("gpu%3A~%2Fa%20b.png", "space name\n"),
            ("gpu%3A%7E%2Fa+b%7Ec.png", "tilde name\n"),
            ("gpu%3A~%2Fa%20b~c.png", "tilde name\n"),
        ] {
            let read_path = format!("/api/experimental/machine/file/read?path={encoded}");
            let (status, body) = http_request("GET", server.port, &read_path, None);
            assert_eq!(status, 200, "read {encoded} body: {body}");
            assert_eq!(body, expected, "read {encoded} contents");
        }

        // Workspace prefix: same producer encoding, same decoding.
        let root_str = server.directory.display().to_string();
        let create_body = format!("{{\"name\":\"wrk_enc123\",\"directory\":\"{root_str}\",\"provider\":\"disk\"}}");
        let (status, body) = http_request("POST", server.port, "/api/experimental/machine/workspace", Some(&create_body));
        assert_eq!(status, 200, "workspace create for encoding test body: {body}");
        let url = mint_url("wrk_enc123:/a b~c.png");
        assert_eq!(
            url, "/api/experimental/machine/file/read?path=wrk_enc123%3A%2Fa+b%7Ec.png",
            "workspace ticket url"
        );
        for read_path in [url.as_str(), "/api/experimental/machine/file/read?path=wrk_enc123%3A%2Fa%20b~c.png"] {
            let (status, body) = http_request("GET", server.port, read_path, None);
            assert_eq!(status, 200, "workspace read {read_path} body: {body}");
            assert_eq!(body, "tilde name\n", "workspace read {read_path} contents");
        }
    }

    // Password: the ticket rides after the form-encoded path, reads
    // alone, and binds the decoded path text under either encoding.
    {
        let server = start_server_with_password("secret");
        write_dir_config(&server, "{\"experimental\":{\"machines\":true}}");
        let (status, body) = http_request_auth(
            "POST",
            server.port,
            "/api/experimental/machine",
            Some("{\"name\":\"gpu\",\"reach\":[{\"type\":\"url\",\"url\":\"https://gpu.test\"}]}"),
            Some(AUTH),
        );
        assert_eq!(status, 200, "machine add for password encoding test body: {body}");
        std::fs::write(server.directory.join("a b.png"), "ticketed space name\n").expect("write space-name file");

        let mint_body = format!("{{\"path\":{}}}", serde_json_string("gpu:~/a b.png"));
        let (status, body) = http_request_auth(
            "POST",
            server.port,
            "/api/experimental/machine/file/ticket",
            Some(&mint_body),
            Some(AUTH),
        );
        assert_eq!(status, 200, "password mint body: {body}");
        let url = json_string_after(&body, "\"url\":\"");
        assert!(
            url.starts_with("/api/experimental/machine/file/read?path=gpu%3A%7E%2Fa+b.png&ticket="),
            "password ticket url form-encoded: {url}"
        );
        assert!(
            !url.contains("%20") && !url.contains('~'),
            "no component encoding in ticket url: {url}"
        );
        let ticket = url
            .split_once("&ticket=")
            .unwrap_or_else(|| panic!("password ticket url carries no ticket: {url}"))
            .1
            .to_string();
        assert!(!ticket.is_empty(), "password ticket url carries an empty ticket: {url}");

        for encoded in ["gpu%3A%7E%2Fa+b.png", "gpu%3A~%2Fa%20b.png"] {
            let read_path = format!("/api/experimental/machine/file/read?path={encoded}&ticket={ticket}");
            let (status, body) = http_request("GET", server.port, &read_path, None);
            assert_eq!(status, 200, "ticket read {encoded} body: {body}");
            assert_eq!(body, "ticketed space name\n", "ticket read {encoded} contents");
        }
    }
}

/// Minimal JSON string escaping for building the ticket-mint body.
fn serde_json_string(value: &str) -> String {
    let mut out = String::from("\"");
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Upstream `ServerAuth.issueSession/verifySession` parity (2.6): the
/// fixed known token for password `"secret"` with `now=1700000000000`
/// is `1734560000.42tuv47MVJQOmaTt47F5r9ARnpsGGCyWjVJe1ngW5js`. Legacy
/// `opencode_session_<port>` cookies are never accepted, while the
/// signed session token is accepted in the Basic password position
/// (`opencode:<token>`).
#[test]
fn session_cookie_hmac_auth_matches_upstream() {
    const TOKEN: &str = "1734560000.42tuv47MVJQOmaTt47F5r9ARnpsGGCyWjVJe1ngW5js";

    let server = start_server_with_password("secret");
    let cookie = format!("opencode_session_{}={TOKEN}", server.port);

    for (label, headers) in [
        ("session cookie", vec![("cookie", cookie.as_str())]),
        (
            "same-origin session cookie",
            vec![("cookie", cookie.as_str()), ("origin", "http://127.0.0.1:4096")],
        ),
        (
            "cross-origin session cookie",
            vec![("cookie", cookie.as_str()), ("origin", "http://127.0.0.1:1")],
        ),
    ] {
        let (status, body) = http_request_with_headers(server.port, "/api/info", &headers);
        assert_eq!(status, 401, "legacy {label} /api/info must be 401 body: {body}");
        assert_contains(&body, "\"UnauthorizedError\"", "legacy cookie tag");
    }

    let tampered = format!("{}x", &TOKEN[..TOKEN.len() - 1]);
    let tampered_cookie = format!("opencode_session_{}={tampered}", server.port);
    let (status, body) = http_request_with_headers(server.port, "/api/info", &[("cookie", &tampered_cookie)]);
    assert_eq!(status, 401, "tampered session cookie /api/info body: {body}");

    let other_port_cookie = format!("opencode_session_1={TOKEN}");
    let (status, body) = http_request_with_headers(server.port, "/api/info", &[("cookie", &other_port_cookie)]);
    assert_eq!(status, 401, "wrong-port session cookie /api/info body: {body}");

    let basic = format!("Basic {}", base64_encode(format!("opencode:{TOKEN}").as_bytes()));
    let (status, body) = http_request_with_headers(server.port, "/api/info", &[("authorization", &basic)]);
    assert_eq!(status, 200, "session token as Basic password /api/info body: {body}");
}

/// Credential create/activate contract (round 19 fixes): omitted label
/// defaults to `"default"`, a duplicate explicit id is 409
/// `ConflictError`, `activate:false` with an existing credential for the
/// same integration stays inactive, activating an unknown id is a
/// no-op, and an activation clears the selection only for the target's
/// own integration.
#[test]
fn credential_create_activation_scoped_to_integration() {
    let server = start_server();
    let path = "/api/credential";

    // First credential for int-a: default label and active selection.
    let (status, body) = http_request(
        "POST",
        server.port,
        path,
        Some("{\"id\":\"cred_a1\",\"integrationID\":\"int-a\",\"value\":{\"type\":\"key\",\"key\":\"key-a1\"}}"),
    );
    assert_eq!(status, 200, "credential create a1 body: {body}");
    assert_contains(&body, "\"id\":\"cred_a1\"", "credential create a1 id");
    assert_contains(&body, "\"label\":\"default\"", "credential create default label");
    assert!(credential_active(&body, "cred_a1"), "first credential is active: {body}");

    // Duplicate explicit id -> 409 ConflictError.
    let (status, body) = http_request(
        "POST",
        server.port,
        path,
        Some("{\"id\":\"cred_a1\",\"integrationID\":\"int-a\",\"value\":{\"type\":\"key\",\"key\":\"duplicate\"}}"),
    );
    assert_eq!(status, 409, "duplicate credential id body: {body}");
    assert_contains(&body, "\"ConflictError\"", "duplicate credential id tag");
    assert_contains(&body, "\"resource\":\"cred_a1\"", "duplicate credential id resource");

    // activate:false on the same integration keeps the new row inactive.
    let (status, body) = http_request(
        "POST",
        server.port,
        path,
        Some(
            "{\"id\":\"cred_a2\",\"integrationID\":\"int-a\",\"label\":\"second\",\"activate\":false,\
             \"value\":{\"type\":\"key\",\"key\":\"key-a2\"}}",
        ),
    );
    assert_eq!(status, 200, "credential create a2 body: {body}");
    assert_contains(&body, "\"label\":\"second\"", "credential create a2 label");
    assert!(
        !credential_active(&body, "cred_a2"),
        "activate:false credential stays inactive: {body}"
    );

    let (status, body) = http_request("GET", server.port, path, None);
    assert_eq!(status, 200, "credential list after a2 body: {body}");
    assert!(credential_active(&body, "cred_a1"), "a1 remains selected: {body}");
    assert!(!credential_active(&body, "cred_a2"), "a2 stays inactive: {body}");

    // A second integration gets its own active credential.
    let (status, body) = http_request(
        "POST",
        server.port,
        path,
        Some("{\"id\":\"cred_b1\",\"integrationID\":\"int-b\",\"label\":\"b\",\"value\":{\"type\":\"key\",\"key\":\"key-b1\"}}"),
    );
    assert_eq!(status, 200, "credential create b1 body: {body}");
    assert!(credential_active(&body, "cred_b1"), "first int-b credential is active: {body}");

    // Activating an unknown id is a silent no-op: all selections stay.
    let (status, body) = http_request("POST", server.port, "/api/credential/cred_missing/activate", Some(""));
    assert_eq!(status, 204, "unknown credential activate body: {body}");

    let (status, body) = http_request("GET", server.port, path, None);
    assert_eq!(status, 200, "credential list after unknown activate body: {body}");
    assert!(
        credential_active(&body, "cred_a1"),
        "a1 selection unchanged by unknown activate: {body}"
    );
    assert!(
        !credential_active(&body, "cred_a2"),
        "a2 still inactive after unknown activate: {body}"
    );
    assert!(
        credential_active(&body, "cred_b1"),
        "b1 selection unchanged by unknown activate: {body}"
    );

    // Activating a2 switches only int-a; int-b keeps b1 selected.
    let (status, body) = http_request("POST", server.port, "/api/credential/cred_a2/activate", Some(""));
    assert_eq!(status, 204, "credential a2 activate body: {body}");

    let (status, body) = http_request("GET", server.port, path, None);
    assert_eq!(status, 200, "credential list after a2 activate body: {body}");
    assert!(!credential_active(&body, "cred_a1"), "a1 deselected by a2 activation: {body}");
    assert!(credential_active(&body, "cred_a2"), "a2 selected by activation: {body}");
    assert!(credential_active(&body, "cred_b1"), "b1 unaffected by int-a activation: {body}");
}

/// R23 FLIP leg — machine HTTP CRUD over the password gate with
/// `experimental.machines` enabled (`docs/r23-iroh.md` §3,
/// machine-routes FLIP): unauthenticated add is 401; authenticated
/// add returns 200 (`data.name`/`join`/`reach` — the `id` surfaces
/// in the list as the name) and the machine lists `unpaired`.
/// The update-renames leg is dropped as unconfirmable against the
/// binary and pinned negatively instead (verified by probe,
/// `src/routes_misc.rs` `machine_update`): there is no PATCH route
/// and `POST /{name}/update` accepts only `version`/`mode` — a
/// `name` field is 400 `unknown field`, a valid version on a known
/// unpaired machine is 503 `ServiceUnavailableError` (offline),
/// never a reflected rename. Also covered: the stateless HMAC
/// file-ticket leg (mint with Basic auth, ticket alone reads the
/// bound file; pattern from `machine_file_ticket_mint_requires_…`)
/// and remove (204, list excludes, update then 404s).
#[test]
fn machine_routes_http_crud_leg() {
    let server = start_server_with_password("secret");
    write_dir_config(&server, "{\"experimental\":{\"machines\":true}}");

    let add_body = "{\"name\":\"crudleg1\",\"reach\":[{\"type\":\"url\",\"url\":\"https://crudleg.test\"}]}";

    // Unauthenticated add is rejected before the handler runs.
    let (status, body) = http_request("POST", server.port, "/api/experimental/machine", Some(add_body));
    assert_eq!(status, 401, "machine crud unauthenticated add body: {body}");
    assert_contains(&body, "\"UnauthorizedError\"", "machine crud unauthenticated add tag");

    // Authenticated add: 200 with name, join string and reach echo.
    let (status, body) = http_request_auth("POST", server.port, "/api/experimental/machine", Some(add_body), Some(AUTH));
    assert_eq!(status, 200, "machine crud add body: {body}");
    assert_eq!(json_string_after(&body, "\"name\":\""), "crudleg1", "machine crud add name: {body}");
    assert_contains(&body, "\"join\":\"ocjoin_", "machine crud add join");
    assert_contains(&body, "\"url\":\"https://crudleg.test\"", "machine crud add reach url");

    // List contains it under its id, still unpaired.
    let (status, body) = http_request_auth("GET", server.port, "/api/experimental/machine", None, Some(AUTH));
    assert_eq!(status, 200, "machine crud list body: {body}");
    assert_contains(&body, "\"id\":\"crudleg1\"", "machine crud list id");
    assert_contains(&body, "\"type\":\"unpaired\"", "machine crud list unpaired");
    assert!(
        !body.contains("\"type\":\"online\""),
        "machine crud list must not claim online: {body}"
    );

    // Update is not a rename: `name` is an unknown field (400), and
    // a valid version update on the known unpaired machine is the
    // offline 503. The original id remains listed, unrenamed.
    let (status, body) = http_request_auth(
        "POST",
        server.port,
        "/api/experimental/machine/crudleg1/update",
        Some("{\"name\":\"crudrenamed\"}"),
        Some(AUTH),
    );
    assert_eq!(status, 400, "machine crud rename attempt body: {body}");
    assert_contains(&body, "\"InvalidRequestError\"", "machine crud rename attempt tag");
    assert_contains(&body, "unknown field: name", "machine crud rename attempt message");

    let (status, body) = http_request_auth(
        "POST",
        server.port,
        "/api/experimental/machine/crudleg1/update",
        Some("{\"version\":\"1.2.3\"}"),
        Some(AUTH),
    );
    assert_eq!(status, 503, "machine crud update known-unpaired body: {body}");
    assert_contains(&body, "\"ServiceUnavailableError\"", "machine crud update tag");
    assert_contains(&body, "\"service\":\"crudleg1\"", "machine crud update service");

    let (status, body) = http_request_auth("GET", server.port, "/api/experimental/machine", None, Some(AUTH));
    assert_eq!(status, 200, "machine crud list after update body: {body}");
    assert_contains(&body, "\"id\":\"crudleg1\"", "machine crud list after update keeps id");
    assert!(!body.contains("crudrenamed"), "machine crud rename never reflected: {body}");

    // File-ticket HMAC leg: the registered name aliases this
    // server's directory, so mint a ticket for a file under it and
    // read through the returned URL with no credentials at all.
    let target = server.directory.join("crud-target.txt");
    std::fs::write(&target, "crud leg file\n").expect("write machine crud target file");
    let machine_path = format!("crudleg1:{}", target.display());
    let mint_body = format!("{{\"path\":{}}}", serde_json_string(&machine_path));
    let (status, body) = http_request_auth(
        "POST",
        server.port,
        "/api/experimental/machine/file/ticket",
        Some(&mint_body),
        Some(AUTH),
    );
    assert_eq!(status, 200, "machine crud ticket mint body: {body}");
    let url = json_string_after(&body, "\"url\":\"");
    assert!(
        url.starts_with("/api/experimental/machine/file/read?path="),
        "machine crud ticket url shape: {url}"
    );
    let (_read_path, ticket) = url
        .split_once("&ticket=")
        .unwrap_or_else(|| panic!("machine crud ticket url carries no ticket: {url}"));
    assert!(!ticket.is_empty(), "machine crud ticket url carries an empty ticket: {url}");

    let (status, body) = http_request("GET", server.port, &url, None);
    assert_eq!(status, 200, "machine crud ticket read body: {body}");
    assert_eq!(body, "crud leg file\n", "machine crud ticket reads the bound file");

    // Remove: 204, then list excludes it and update is 404.
    let (status, body) = http_request_auth("DELETE", server.port, "/api/experimental/machine/crudleg1", None, Some(AUTH));
    assert_eq!(status, 204, "machine crud remove body: {body}");

    let (status, body) = http_request_auth("GET", server.port, "/api/experimental/machine", None, Some(AUTH));
    assert_eq!(status, 200, "machine crud list after remove body: {body}");
    assert!(!body.contains("crudleg1"), "machine crud list after remove excludes id: {body}");

    let (status, body) = http_request_auth(
        "POST",
        server.port,
        "/api/experimental/machine/crudleg1/update",
        Some("{\"version\":\"1.2.3\"}"),
        Some(AUTH),
    );
    assert_eq!(status, 404, "machine crud update after remove body: {body}");
    assert_contains(&body, "\"MachineNotFoundError\"", "machine crud update after remove tag");

    // A second remove is a 404 naming the machine.
    let (status, body) = http_request_auth("DELETE", server.port, "/api/experimental/machine/crudleg1", None, Some(AUTH));
    assert_eq!(status, 404, "machine crud second remove body: {body}");
    assert_contains(&body, "\"MachineNotFoundError\"", "machine crud second remove tag");
}

/// R23 FLIP leg — machine link WS upgrade (`docs/r23-iroh.md` §3,
/// machine-link FLIP: upgrade only; the `Link.connect` handshake
/// past 101 remains structural). Raw `TcpStream` handshake inline
/// (same shape as `ws_upgrade_status` above, kept local to this
/// leg): with the password gate engaged an authenticated upgrade
/// is 101 `Switching Protocols`; a non-upgrade GET is not an
/// upgrade at all — upstream `makeMachineLink` answers it 404
/// (unknown route) with `Authorization` present, and the auth
/// middleware answers 401 without it (the upgrade exemption does
/// not extend to plain GETs). Only an upgrade-shaped request with
/// no valid WebSocket handshake still gets the WS layer's 400
/// (machine-link.test.ts:502/:528, r40-4).
#[test]
fn machine_link_upgrade_101_leg() {
    let server = start_server_with_password("secret");
    write_dir_config(&server, "{\"experimental\":{\"machines\":true}}");
    let port = server.port;

    // Minimal raw HTTP exchange: send `path` headers, return the
    // status code of the first response line. Stops at the header
    // terminator so the held-open 101 socket does not block.
    let raw_status = |path: &str, extra_headers: &str| -> u16 {
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).expect("connect machine link");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set machine link timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .expect("set machine link write timeout");
        let request = format!("GET {path} HTTP/1.1\r\nHost: {HOST}:{port}\r\n{extra_headers}\r\n");
        stream.write_all(request.as_bytes()).expect("send machine link request");
        let mut raw: Vec<u8> = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            if find_header_end(&raw).is_some() {
                break;
            }
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => raw.extend_from_slice(&buf[..n]),
                Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) && !raw.is_empty() => break,
                Err(err) => panic!("machine link read failed: {err}"),
            }
        }
        let text = String::from_utf8_lossy(&raw);
        text.split_whitespace()
            .nth(1)
            .and_then(|token| token.parse().ok())
            .unwrap_or_else(|| panic!("machine link got no status line: {text}"))
    };

    let upgrade = format!(
        "Connection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nAuthorization: {AUTH}\r\n"
    );
    let status = raw_status("/api/experimental/machine/link", &upgrade);
    assert_eq!(status, 101, "machine link WS upgrade must be 101, got {status}");

    let plain_authed = format!("Connection: close\r\nAuthorization: {AUTH}\r\n");
    let status = raw_status("/api/experimental/machine/link", &plain_authed);
    assert_eq!(
        status, 404,
        "machine link non-upgrade authed GET must be 404 (unknown route, machine-link.test.ts:502), got {status}"
    );
    assert_ne!(status, 101, "machine link non-upgrade must not upgrade");

    let status = raw_status("/api/experimental/machine/link", "Connection: close\r\n");
    assert_eq!(
        status, 401,
        "machine link non-upgrade unauthenticated GET must be 401, got {status}"
    );
}

/// Raw machine-link upgrade: Some((stream, leftover-bytes)) only on a
/// 101 response head; the caller owns the upgraded socket.
fn machine_link_try_upgrade(port: u16) -> Option<(TcpStream, Vec<u8>)> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    stream.set_write_timeout(Some(Duration::from_secs(5))).ok()?;
    let request = format!(
        "GET /api/experimental/machine/link HTTP/1.1\r\nHost: {HOST}:{port}\r\nConnection: Upgrade\r\n\
         Upgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).ok()?;
    let mut buffered: Vec<u8> = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        if let Some((pos, len)) = find_header_end(&buffered) {
            let head = String::from_utf8_lossy(&buffered[..pos + len]).into_owned();
            if !head.lines().next().is_some_and(|line| line.contains(" 101")) {
                return None;
            }
            buffered.drain(..pos + len);
            return Some((stream, buffered));
        }
        match stream.read(&mut buf) {
            Ok(0) => return None,
            Ok(n) => buffered.extend_from_slice(&buf[..n]),
            Err(_) => return None,
        }
    }
}

/// One raw HTTP exchange with no client `Connection: close`: returns
/// the response head text and whether the server closed the socket
/// (EOF) on its own within the read timeout.
fn machine_link_raw_exchange(port: u16, method: &str, path: &str, headers: &str) -> (String, bool) {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).expect("connect exchange");
    stream.set_read_timeout(Some(Duration::from_secs(3))).expect("set read timeout");
    stream.set_write_timeout(Some(Duration::from_secs(3))).expect("set write timeout");
    let request = format!("{method} {path} HTTP/1.1\r\nHost: {HOST}:{port}\r\n{headers}\r\n");
    stream.write_all(request.as_bytes()).expect("send exchange");
    let mut raw: Vec<u8> = Vec::new();
    let mut buf = [0u8; 4096];
    let mut eof = false;
    loop {
        match stream.read(&mut buf) {
            Ok(0) => {
                eof = true;
                break;
            }
            Ok(n) => raw.extend_from_slice(&buf[..n]),
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => break,
            Err(err) => panic!("exchange read failed: {err}"),
        }
    }
    (String::from_utf8_lossy(&raw).into_owned(), eof)
}

/// Read one server WebSocket frame (unmasked) from the buffered
/// stream; `None` on clean EOF/timeout with nothing complete buffered.
fn machine_link_read_server_frame(stream: &mut TcpStream, buffered: &mut Vec<u8>) -> Option<(u8, Vec<u8>)> {
    loop {
        if buffered.len() >= 2 {
            let rest = buffered[1] & 0x7f;
            let header = if rest < 126 {
                2
            } else if rest == 126 {
                4
            } else {
                10
            };
            if buffered.len() >= header {
                let len = match rest {
                    126 => usize::from(u16::from_be_bytes([buffered[2], buffered[3]])),
                    127 => usize::try_from(u64::from_be_bytes(buffered[2..10].try_into().unwrap())).unwrap_or(usize::MAX),
                    n => usize::from(n),
                };
                if buffered.len() >= header + len {
                    let opcode = buffered[0] & 0x0f;
                    let payload = buffered[header..header + len].to_vec();
                    buffered.drain(..header + len);
                    return Some((opcode, payload));
                }
            }
        }
        let mut buf = [0u8; 4096];
        match stream.read(&mut buf) {
            Ok(0) => return None,
            Ok(n) => buffered.extend_from_slice(&buf[..n]),
            Err(_) => return None,
        }
    }
}

/// Upstream registers no GET on `/api/experimental/machine/{name}`
/// (DELETE + POST update only): a WS upgrade to a non-link name is a
/// bare 404, not axum's template 405.
#[test]
fn machine_name_get_upgrade_is_404_not_405() {
    let server = start_server_with_password("secret");
    write_dir_config(&server, "{\"experimental\":{\"machines\":true}}");
    let addr = SocketAddr::from(([127, 0, 0, 1], server.port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).expect("connect other-name probe");
    stream.set_read_timeout(Some(Duration::from_secs(5))).expect("set timeout");
    stream
        .write_all(format!("GET /api/experimental/machine/other HTTP/1.1\r\nHost: {HOST}:{}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nAuthorization: Basic b3BlbmNvZGU6c2VjcmV0\r\n\r\n", server.port).as_bytes())
        .expect("send other-name upgrade");
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                if raw.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) && !raw.is_empty() => break,
            Err(err) => panic!("other-name read failed: {err}"),
        }
    }
    let text = String::from_utf8_lossy(&raw);
    let status: u16 = text.split_whitespace().nth(1).and_then(|t| t.parse().ok()).expect("status line");
    assert_eq!(status, 404, "GET /machine/other upgrade must be 404, got {status}: {text}");
}

const MACHINE_LINK_WS_HEADERS: &str = "Connection: Upgrade\r\nUpgrade: websocket\r\n\
     Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n";

/// Round39-1 T4 (:498) — an upgrade-shaped request refused with 401
/// ends the socket: upstream `exchange()` reads until close, and a
/// keep-alive 401 hung it (middleware emitted 401 with no
/// `connection: close`). Neighbour path, trailing-slash link path,
/// and a non-GET link request (exemption is GET-only upstream) all
/// get the same 401 + close; auth itself is unchanged.
#[test]
fn machine_link_upgrade_shaped_401_closes() {
    let server = start_server_with_password("secret");
    let port = server.port;
    for (label, method, path) in [
        ("job neighbour", "GET", "/api/experimental/job"),
        ("link trailing slash", "GET", "/api/experimental/machine/link/"),
        ("link POST", "POST", "/api/experimental/machine/link"),
    ] {
        let (head, eof) = machine_link_raw_exchange(port, method, path, MACHINE_LINK_WS_HEADERS);
        let status_line = head.lines().next().unwrap_or_default();
        assert_eq!(status_line, "HTTP/1.1 401 Unauthorized", "{label}: {head}");
        assert!(
            head.to_lowercase().contains("connection: close"),
            "{label}: refusal must carry connection: close: {head}"
        );
        assert!(eof, "{label}: server must close the socket after the 401");
    }
}

/// Round39-1 T6 (:582) — 32 dial-only peers hold every handshake
/// place; the 33rd upgrade is refused pre-upgrade as 503 (empty
/// body, socket closes) and never becomes a WebSocket. Closing the
/// holders frees places again.
#[test]
fn machine_link_handshake_cap_503_leg() {
    let server = start_server_with_password("secret");
    write_dir_config(&server, "{\"experimental\":{\"machines\":true}}");
    let port = server.port;
    let mut holders: Vec<TcpStream> = Vec::new();
    for i in 0..32 {
        let (stream, _leftover) = machine_link_try_upgrade(port).unwrap_or_else(|| panic!("holder {i}: expected 101 upgrade"));
        holders.push(stream);
    }
    let (head, eof) = machine_link_raw_exchange(port, "GET", "/api/experimental/machine/link", MACHINE_LINK_WS_HEADERS);
    assert_eq!(
        head.lines().next().unwrap_or_default(),
        "HTTP/1.1 503 Service Unavailable",
        "33rd handshake must be pre-upgrade 503: {head}"
    );
    assert!(eof, "503 refusal must close the socket");
    drop(holders);
    let mut reopened = false;
    for _ in 0..30 {
        if let Some((_stream, _leftover)) = machine_link_try_upgrade(port) {
            reopened = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(reopened, "closing holders must free handshake places");
}

/// Round39-1 T17 (:944) — SIGTERM to the server child closes a live
/// link socket gracefully: bare 1008 close frame (not the 1006 TCP
/// drop of a killed process), then the child exits on its own.
#[test]
fn machine_link_sigterm_closes_1008() {
    let mut server = start_server_with_password("secret");
    write_dir_config(&server, "{\"experimental\":{\"machines\":true}}");
    let port = server.port;
    let (mut stream, mut buffered) = machine_link_try_upgrade(port).expect("link upgrade must be 101 before SIGTERM");
    stream.set_read_timeout(Some(Duration::from_secs(5))).expect("set read timeout");
    let pid = server.child.id();
    let status = Command::new("kill")
        .arg("-TERM")
        .arg(pid.to_string())
        .status()
        .expect("spawn kill -TERM");
    assert!(status.success(), "kill -TERM {pid} failed: {status}");
    let frame = machine_link_read_server_frame(&mut stream, &mut buffered).expect("SIGTERM must deliver a close frame, not a TCP drop");
    assert_eq!(frame.0, 8, "expected a close frame on shutdown, got opcode {}", frame.0);
    assert!(frame.1.len() >= 2, "close frame must carry a code");
    assert_eq!(u16::from_be_bytes([frame.1[0], frame.1[1]]), 1008, "shutdown close is bare 1008");
    assert_eq!(frame.1.len(), 2, "shutdown close carries no reason");
    // The child exits by itself after the graceful drain.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match server.child.try_wait().expect("poll child after SIGTERM") {
            Some(_) => break,
            None => assert!(Instant::now() < deadline, "server child did not exit after SIGTERM"),
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Round40-4 T4 (:502 decision, r38 §6d) — upstream shape matrix for
/// the link path with machines ON (`makeMachineLink` gate,
/// `handlers/machine.ts:341-347`): a non-upgrade GET with credentials
/// is empty 404 (:502, :531), never the axum extractor's 400; the
/// unauthenticated Upgrade-only shape is 401 (:526, auth middleware);
/// an upgrade-shaped request with no valid WebSocket handshake
/// (no `Sec-WebSocket-*`) is the WS layer's 400 (:528); POST/HEAD
/// impostors with credentials are 404 (method is part of
/// `isWebSocketUpgrade`).
#[test]
fn machine_link_nonupgrade_404_shape_matrix() {
    let server = start_server_with_password("secret");
    write_dir_config(&server, "{\"experimental\":{\"machines\":true}}");
    let port = server.port;
    let raw_status_line = |method: &str, path: &str, headers: &str| -> String {
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).expect("connect shape matrix");
        stream.set_read_timeout(Some(Duration::from_secs(5))).expect("set read timeout");
        stream.set_write_timeout(Some(Duration::from_secs(5))).expect("set write timeout");
        let request = format!("{method} {path} HTTP/1.1\r\nHost: {HOST}:{port}\r\n{headers}\r\n");
        stream.write_all(request.as_bytes()).expect("send shape matrix request");
        let mut raw: Vec<u8> = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            if find_header_end(&raw).is_some() {
                break;
            }
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => raw.extend_from_slice(&buf[..n]),
                Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) && !raw.is_empty() => break,
                Err(err) => panic!("shape matrix read failed: {err}"),
            }
        }
        String::from_utf8_lossy(&raw).lines().next().unwrap_or_default().to_owned()
    };
    let link = "/api/experimental/machine/link";
    // :502 — authed plain GET (no upgrade) is the unknown-route 404.
    assert_eq!(
        raw_status_line("GET", link, &format!("Connection: close\r\nAuthorization: {AUTH}\r\n")),
        "HTTP/1.1 404 Not Found",
        "authed plain GET must be 404"
    );
    // :502 body is empty (upstream `HttpServerResponse.empty({status:404})`).
    let (head, eof) = machine_link_raw_exchange(port, "GET", link, &format!("Connection: close\r\nAuthorization: {AUTH}\r\n"));
    assert_eq!(
        head.lines().next().unwrap_or_default(),
        "HTTP/1.1 404 Not Found",
        ":502 head: {head}"
    );
    assert!(eof, ":502 exchange must close (Connection: close was sent)");
    assert_eq!(head.split("\r\n\r\n").nth(1), Some(""), ":502 body must be empty: {head:?}");
    // :531 — Upgrade header alone (Connection: close) with credentials.
    assert_eq!(
        raw_status_line(
            "GET",
            link,
            &format!("Connection: close\r\nUpgrade: websocket\r\nAuthorization: {AUTH}\r\n")
        ),
        "HTTP/1.1 404 Not Found",
        "authed Upgrade-only must be 404"
    );
    // :526 — the same shape without credentials is the middleware 401.
    assert_eq!(
        raw_status_line("GET", link, "Connection: close\r\nUpgrade: websocket\r\n"),
        "HTTP/1.1 401 Unauthorized",
        "unauth Upgrade-only must be 401"
    );
    // :528 — upgrade-shaped but no Sec-WebSocket-* handshake: WS layer 400.
    let incomplete = "Connection: Upgrade\r\nUpgrade: websocket\r\n";
    assert_eq!(
        raw_status_line("GET", link, incomplete),
        "HTTP/1.1 400 Bad Request",
        "incomplete WS handshake (unauth, exemption shape) must be 400"
    );
    assert_eq!(
        raw_status_line("GET", link, &format!("{incomplete}Authorization: {AUTH}\r\n")),
        "HTTP/1.1 400 Bad Request",
        "incomplete WS handshake (authed) must be 400"
    );
    // Impostors (:466-467) with credentials: method is part of the shape.
    assert_eq!(
        raw_status_line("POST", link, &format!("{MACHINE_LINK_WS_HEADERS}Authorization: {AUTH}\r\n")),
        "HTTP/1.1 404 Not Found",
        "authed POST impostor must be 404"
    );
    assert_eq!(
        raw_status_line(
            "HEAD",
            link,
            &format!("Connection: close\r\nUpgrade: websocket\r\nAuthorization: {AUTH}\r\n")
        ),
        "HTTP/1.1 404 Not Found",
        "authed HEAD impostor must be 404"
    );
    // Impostor paths (machine-link.test.ts:65-67 BORROWED rows):
    // authority-lookalike and dot-segment lookalikes are not the
    // link route.
    assert_eq!(
        raw_status_line(
            "GET",
            "//evil.example/api/experimental/machine/link",
            &format!("Connection: close\r\nAuthorization: {AUTH}\r\n")
        ),
        "HTTP/1.1 404 Not Found",
        "authority-lookalike path must be 404"
    );
    assert_eq!(
        raw_status_line(
            "GET",
            "/x/../api/experimental/machine/link",
            &format!("Connection: close\r\nAuthorization: {AUTH}\r\n")
        ),
        "HTTP/1.1 404 Not Found",
        "dot-segment lookalike path must be 404"
    );
    // A query string does not change the route: full upgrade -> 101.
    assert_eq!(
        raw_status_line(
            "GET",
            "/api/experimental/machine/link?from=worker",
            &format!("{MACHINE_LINK_WS_HEADERS}Authorization: {AUTH}\r\n")
        ),
        "HTTP/1.1 101 Switching Protocols",
        "link upgrade with query must be 101"
    );
    // Connection-token matching is case-insensitive and list-aware.
    assert_eq!(
        raw_status_line(
            "GET",
            link,
            &format!(
                "Connection: keep-alive, UPGRADE\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nAuthorization: {AUTH}\r\n"
            )
        ),
        "HTTP/1.1 101 Switching Protocols",
        "Connection: keep-alive, UPGRADE must upgrade"
    );
}

/// Round40-4 (r38 §6e) — with `experimental.machines` off the link
/// upgrade is refused as an unknown route: empty 404 for every shape
/// that reaches the handler (`makeMachineLink`'s `!enabled` branch,
/// machines-off test :603-613), NOT `machines_gate`'s 403 (that is
/// the `machine.*` HTTP routes) and NOT 101. The gate precedes the
/// WS layer, so even an incomplete handshake is 404 while off.
/// Flipping the flag on re-enables 101 (config is re-read per request).
#[test]
fn machine_link_machines_off_refused_404() {
    let server = start_server_with_password("secret");
    write_dir_config(&server, "{\"experimental\":{\"machines\":false}}");
    let port = server.port;
    let raw_status_line = |method: &str, path: &str, headers: &str| -> String {
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).expect("connect machines-off");
        stream.set_read_timeout(Some(Duration::from_secs(5))).expect("set read timeout");
        stream.set_write_timeout(Some(Duration::from_secs(5))).expect("set write timeout");
        let request = format!("{method} {path} HTTP/1.1\r\nHost: {HOST}:{port}\r\n{headers}\r\n");
        stream.write_all(request.as_bytes()).expect("send machines-off request");
        let mut raw: Vec<u8> = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            if find_header_end(&raw).is_some() {
                break;
            }
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => raw.extend_from_slice(&buf[..n]),
                Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) && !raw.is_empty() => break,
                Err(err) => panic!("machines-off read failed: {err}"),
            }
        }
        String::from_utf8_lossy(&raw).lines().next().unwrap_or_default().to_owned()
    };
    let link = "/api/experimental/machine/link";
    assert_eq!(
        raw_status_line("GET", link, MACHINE_LINK_WS_HEADERS),
        "HTTP/1.1 404 Not Found",
        "machines-off full upgrade (unauth exemption shape) must be 404, not 101"
    );
    assert_eq!(
        raw_status_line("GET", link, &format!("{MACHINE_LINK_WS_HEADERS}Authorization: {AUTH}\r\n")),
        "HTTP/1.1 404 Not Found",
        "machines-off full upgrade (authed) must be 404"
    );
    assert_eq!(
        raw_status_line("GET", link, "Connection: Upgrade\r\nUpgrade: websocket\r\n"),
        "HTTP/1.1 404 Not Found",
        "machines-off incomplete handshake must be 404 (gate precedes WS layer), not 400"
    );
    assert_eq!(
        raw_status_line("GET", link, &format!("Connection: close\r\nAuthorization: {AUTH}\r\n")),
        "HTTP/1.1 404 Not Found",
        "machines-off plain authed GET must be 404"
    );
    // Control: the flag really is off — management routes take the
    // `machines_gate` 403, the link route takes the handler 404.
    let (status, body) = http_request_auth("GET", port, "/api/experimental/machine", None, Some(AUTH));
    assert_eq!(status, 403, "machines-off management route must be machines_gate 403: {body}");
    assert_contains(&body, "\"ForbiddenError\"", "machines-off management tag");
    // Flag on: the same upgrade is 101 again.
    write_dir_config(&server, "{\"experimental\":{\"machines\":true}}");
    assert!(
        machine_link_try_upgrade(port).is_some(),
        "machines-on full upgrade must be 101 after flag flip"
    );
}

/// Round40-4 (r40 §3.5) — SIGTERM with zero live link sockets exits
/// without the 1s STOPPING grace (nothing was signalled to flush);
/// exit status stays success (0). With a live link the grace still
/// applies and 1008 is delivered first (`machine_link_sigterm_closes_1008`).
#[test]
fn machine_link_sigterm_no_links_exits_without_grace_sleep() {
    let mut server = start_server_with_password("secret");
    let pid = server.child.id();
    let started = Instant::now();
    let status = Command::new("kill")
        .arg("-TERM")
        .arg(pid.to_string())
        .status()
        .expect("spawn kill -TERM");
    assert!(status.success(), "kill -TERM {pid} failed: {status}");
    let deadline = started + Duration::from_millis(900);
    let exit_status = loop {
        if let Some(status) = server.child.try_wait().expect("poll child after SIGTERM") {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "no-link SIGTERM must exit without the 1s grace sleep (took {:?})",
            started.elapsed()
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(exit_status.success(), "SIGTERM exit must be 0, got {exit_status}");
}

/// Round 32-2 — machine link garbage frames close 1008 (black-box leg
/// of the Noise XX Link wiring in `src/tunnel_ws.rs`). A full
/// initiator handshake cannot run here (the integration crate has
/// no `snow`; the in-crate duplex tests in `tunnel_ws` drive both
/// sides), so this pins the refusal shape a stranger gets: upgrade
/// 101, then a bare policy-violation close (1008, no reason —
/// upstream `handlers/machine.ts` `CLOSE`) with no application
/// frame before it, for (a) a carrier-framed garbage first message
/// (length 7, not the 32-byte Noise message 1) and (b) a text
/// frame (the upstream WS carrier ends on text before decrypting).
#[test]
fn machine_link_garbage_frames_close_1008() {
    let server = start_server_with_password("secret");
    write_dir_config(&server, "{\"experimental\":{\"machines\":true}}");
    let port = server.port;

    // Masked client WebSocket frame (single FIN frame, opcode given).
    fn ws_client_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
        assert!(payload.len() < 126);
        let mask = [0x37, 0xfa, 0x21, 0x3d];
        let mut frame = vec![0x80 | opcode, 0x80 | payload.len() as u8];
        frame.extend_from_slice(&mask);
        frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        frame
    }

    // Read one server frame (unmasked, FIN assumed by our server's
    // close) from the buffered stream; `None` on clean EOF/timeout
    // with nothing buffered.
    fn ws_server_frame(stream: &mut TcpStream, buffered: &mut Vec<u8>) -> Option<(u8, Vec<u8>)> {
        loop {
            if buffered.len() >= 2 {
                let rest = buffered[1] & 0x7f;
                let header = if rest < 126 {
                    2
                } else if rest == 126 {
                    4
                } else {
                    10
                };
                if buffered.len() >= header {
                    let len = match rest {
                        126 => usize::from(u16::from_be_bytes([buffered[2], buffered[3]])),
                        127 => usize::try_from(u64::from_be_bytes(buffered[2..10].try_into().unwrap())).unwrap_or(usize::MAX),
                        n => usize::from(n),
                    };
                    if buffered.len() >= header + len {
                        let opcode = buffered[0] & 0x0f;
                        let payload = buffered[header..header + len].to_vec();
                        buffered.drain(..header + len);
                        return Some((opcode, payload));
                    }
                }
            }
            let mut buf = [0u8; 4096];
            match stream.read(&mut buf) {
                Ok(0) => return None,
                Ok(n) => buffered.extend_from_slice(&buf[..n]),
                Err(_) => return None,
            }
        }
    }

    let run_case = |label: &str, first_frame: Vec<u8>| {
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).expect("connect machine link");
        stream.set_read_timeout(Some(Duration::from_secs(5))).expect("set read timeout");
        stream.set_write_timeout(Some(Duration::from_secs(5))).expect("set write timeout");
        let request = format!(
            "GET /api/experimental/machine/link HTTP/1.1\r\nHost: {HOST}:{port}\r\nConnection: Upgrade\r\n\
             Upgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Authorization: {AUTH}\r\n\r\n"
        );
        stream.write_all(request.as_bytes()).expect("send upgrade");
        // Read the 101 header block; keep any bytes past it buffered.
        let mut buffered: Vec<u8> = Vec::new();
        let mut buf = [0u8; 4096];
        let header_end = loop {
            if let Some((pos, len)) = find_header_end(&buffered) {
                break pos + len;
            }
            let n = stream.read(&mut buf).expect("read upgrade response");
            assert!(n > 0, "{label}: EOF before 101");
            buffered.extend_from_slice(&buf[..n]);
        };
        let status_line = String::from_utf8_lossy(&buffered[..header_end])
            .lines()
            .next()
            .unwrap_or_default()
            .to_owned();
        assert!(status_line.contains(" 101"), "{label}: expected 101 upgrade, got {status_line}");
        buffered.drain(..header_end);

        stream.write_all(&first_frame).expect("send garbage frame");
        let mut frames = Vec::new();
        while let Some(frame) = ws_server_frame(&mut stream, &mut buffered) {
            let is_close = frame.0 == 8;
            frames.push(frame);
            if is_close {
                break;
            }
        }
        assert_eq!(frames.len(), 1, "{label}: refusal must be a bare close, got {frames:?}");
        let (opcode, payload) = &frames[0];
        assert_eq!(*opcode, 8, "{label}: expected a close frame");
        assert!(payload.len() >= 2, "{label}: close frame must carry a code");
        let code = u16::from_be_bytes([payload[0], payload[1]]);
        assert_eq!(code, 1008, "{label}: upstream link close is policy violation 1008");
        assert_eq!(payload.len(), 2, "{label}: upstream link close carries no reason");
    };

    // (a) Framed garbage: 2-byte BE length 7 + "garbage" as one
    // binary WebSocket message — not a 32-byte Noise message 1.
    let mut framed_garbage = vec![0x00, 0x07];
    framed_garbage.extend_from_slice(b"garbage");
    run_case("framed garbage", ws_client_frame(2, &framed_garbage));

    // (b) Text frame: the WS carrier ends on text before decrypting.
    run_case("text garbage", ws_client_frame(1, b"garbage"));
}

// ---------------------------------------------------------------------------
// Round35-3 — black-box machine-link wire interop. Everything below drives
// the spawned server's `/api/experimental/machine/link` endpoint as a true
// external Link initiator: raw masked WebSocket frames over `TcpStream`
// (same handshake shape as `machine_link_garbage_frames_close_1008` above)
// and a Noise XX handshake built directly on the `snow` dev-dependency —
// deliberately NOT via the crate's `machine_noise` module, so a bug shared
// by both in-crate sides cannot pass here. Ed25519 sign-bind proofs are
// checked with `ed25519-dalek` directly. Wire expectations mirror the r32
// responder (`src/tunnel_ws.rs` `MachineLinkResponder`): message 2 payload
// is `home_pub ‖ sign(home, "opencode-link-v1/home:"‖resp_static‖h1)`,
// message 3 payload is `worker_pub ‖ sign(worker,
// "opencode-link-v1/machine:"‖worker_static‖h2) ‖ flag ‖ secret` with
// flag 1 carrying an invite secret (flag 0 + zero secret is the paired-key
// reconnect shape; the route snapshot's paired list is empty, so only the
// invite-secret path can admit here).
// ---------------------------------------------------------------------------

fn machine_link_bb_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Unpadded base64url decode (join `home`/`secret` and the `ocjoin_` payload).
fn machine_link_bb_b64url_decode(input: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let mut acc: u32 = 0;
    let mut nbits: u32 = 0;
    for &b in input.trim_end_matches('=').as_bytes() {
        let v: u32 = match b {
            b'A'..=b'Z' => u32::from(b - b'A'),
            b'a'..=b'z' => u32::from(b - b'a' + 26),
            b'0'..=b'9' => u32::from(b - b'0' + 52),
            b'-' => 62,
            b'_' => 63,
            _ => panic!("machine_link_bb: invalid base64url byte {b:#x} in {input:?}"),
        };
        acc = (acc << 6) | v;
        nbits += 6;
        if nbits >= 8 {
            nbits -= 8;
            out.push((acc >> nbits) as u8);
            if nbits > 0 {
                acc &= (1u32 << nbits) - 1;
            } else {
                acc = 0;
            }
        }
    }
    out
}

/// Minimal masked-client WebSocket endpoint for the machine-link route:
/// upgrade 101 over `TcpStream`, then binary frames in, frames out.
struct MachineLinkBbWs {
    stream: TcpStream,
    buffered: Vec<u8>,
}

impl MachineLinkBbWs {
    fn connect(port: u16) -> MachineLinkBbWs {
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).expect("machine_link_bb: connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("machine_link_bb: read timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .expect("machine_link_bb: write timeout");
        let request = format!(
            "GET /api/experimental/machine/link HTTP/1.1\r\nHost: {HOST}:{port}\r\nConnection: Upgrade\r\n\
             Upgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Authorization: {AUTH}\r\n\r\n"
        );
        stream.write_all(request.as_bytes()).expect("machine_link_bb: send upgrade");
        let mut buffered: Vec<u8> = Vec::new();
        let mut buf = [0u8; 4096];
        let header_end = loop {
            if let Some((pos, len)) = find_header_end(&buffered) {
                break pos + len;
            }
            let n = stream.read(&mut buf).expect("machine_link_bb: read upgrade response");
            assert!(n > 0, "machine_link_bb: EOF before 101");
            buffered.extend_from_slice(&buf[..n]);
        };
        let status_line = String::from_utf8_lossy(&buffered[..header_end])
            .lines()
            .next()
            .unwrap_or_default()
            .to_owned();
        assert!(
            status_line.contains(" 101"),
            "machine_link_bb: expected 101 upgrade, got {status_line}"
        );
        buffered.drain(..header_end);
        MachineLinkBbWs { stream, buffered }
    }

    /// One masked client frame, FIN set, opcode as given (2 = binary).
    fn send_frame(&mut self, opcode: u8, payload: &[u8]) {
        let mask = [0x37, 0xfa, 0x21, 0x3d];
        let mut frame = Vec::with_capacity(payload.len() + 14);
        frame.push(0x80 | opcode);
        if payload.len() < 126 {
            frame.push(0x80 | payload.len() as u8);
        } else if payload.len() <= u16::MAX as usize {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        } else {
            panic!("machine_link_bb: client frame too large: {}", payload.len());
        }
        frame.extend_from_slice(&mask);
        frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        self.stream.write_all(&frame).expect("machine_link_bb: send frame");
    }

    fn send_binary(&mut self, payload: &[u8]) {
        self.send_frame(2, payload);
    }

    /// Next server frame, or `None` on EOF/timeout with nothing complete.
    fn recv_frame(&mut self) -> Option<(u8, Vec<u8>)> {
        loop {
            if self.buffered.len() >= 2 {
                let rest = self.buffered[1] & 0x7f;
                let header = if rest < 126 {
                    2
                } else if rest == 126 {
                    4
                } else {
                    10
                };
                if self.buffered.len() >= header {
                    let len = match rest {
                        126 => usize::from(u16::from_be_bytes([self.buffered[2], self.buffered[3]])),
                        127 => usize::try_from(u64::from_be_bytes(self.buffered[2..10].try_into().unwrap())).unwrap_or(usize::MAX),
                        n => usize::from(n),
                    };
                    if self.buffered.len() >= header + len {
                        let opcode = self.buffered[0] & 0x0f;
                        let payload = self.buffered[header..header + len].to_vec();
                        self.buffered.drain(..header + len);
                        return Some((opcode, payload));
                    }
                }
            }
            let mut buf = [0u8; 4096];
            match self.stream.read(&mut buf) {
                Ok(0) => return None,
                Ok(n) => self.buffered.extend_from_slice(&buf[..n]),
                Err(_) => return None,
            }
        }
    }

    /// Next binary payload; pings are answered with pongs, any close/EOF
    /// is a test failure naming `label`.
    fn recv_binary(&mut self, label: &str) -> Vec<u8> {
        loop {
            let Some((opcode, payload)) = self.recv_frame() else {
                panic!("machine_link_bb {label}: connection closed/timed out waiting for a binary frame");
            };
            match opcode {
                2 => return payload,
                9 => self.send_frame(0xA, &payload),
                10 => {}
                8 => panic!(
                    "machine_link_bb {label}: unexpected close frame payload={:?}",
                    machine_link_bb_hex(&payload)
                ),
                other => panic!("machine_link_bb {label}: unexpected frame opcode {other} len {}", payload.len()),
            }
        }
    }

    /// The refusal shape: a single bare close frame, code 1008, no reason,
    /// and no application frame before it.
    fn expect_silent_close_1008(&mut self, label: &str) {
        loop {
            let Some((opcode, payload)) = self.recv_frame() else {
                panic!("machine_link_bb {label}: connection closed/timed out without the expected 1008 close frame");
            };
            match opcode {
                8 => {
                    assert_eq!(
                        payload,
                        vec![0x03, 0xF0],
                        "machine_link_bb {label}: silent close must be bare policy-violation 1008 (no reason), got {}",
                        machine_link_bb_hex(&payload)
                    );
                    return;
                }
                9 => self.send_frame(0xA, &payload),
                10 => {}
                other => panic!(
                    "machine_link_bb {label}: expected bare close as first frame, got opcode {other} len {}",
                    payload.len()
                ),
            }
        }
    }
}

/// Drive one initiator handshake (msg1 → verified msg2 → msg3 with the
/// given flag/secret) over a fresh connection, returning the socket plus
/// the finished snow handshake (caller splits transport, or expects the
/// bare 1008 close for a refused msg3).
fn machine_link_bb_dial(
    port: u16,
    expected_home_pub: &[u8; 32],
    worker_seed: [u8; 32],
    flag: u8,
    secret: [u8; 32],
    label: &str,
) -> (MachineLinkBbWs, snow::HandshakeState) {
    use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};

    let params = || {
        "Noise_XX_25519_AESGCM_SHA256"
            .parse::<snow::params::NoiseParams>()
            .expect("machine_link_bb: parse Noise pattern")
    };
    let worker_static = snow::Builder::new(params())
        .generate_keypair()
        .expect("machine_link_bb: generate worker static");
    assert_eq!(worker_static.public.len(), 32, "machine_link_bb {label}: worker static pub len");
    assert_eq!(worker_static.private.len(), 32, "machine_link_bb {label}: worker static priv len");

    let mut initiator = snow::Builder::new(params())
        .local_private_key(&worker_static.private)
        .expect("machine_link_bb: worker static key rejected")
        .prologue(b"opencode-link-v1")
        .expect("machine_link_bb: prologue rejected")
        .build_initiator()
        .expect("machine_link_bb: build initiator");

    // Message 1: initiator ephemeral only (32 bytes), empty payload.
    let mut msg1 = vec![0u8; 65_535];
    let n1 = initiator.write_message(b"", &mut msg1).expect("machine_link_bb: write msg1");
    msg1.truncate(n1);
    assert_eq!(n1, 32, "machine_link_bb {label}: msg1 must be 32 bytes, got {n1}");
    let h1 = initiator.get_handshake_hash().to_vec();
    assert_eq!(h1.len(), 32, "machine_link_bb {label}: h1 must be 32 bytes");

    let mut ws = MachineLinkBbWs::connect(port);
    ws.send_binary(&msg1);

    // Message 2 (192 bytes): responder ephemeral + encrypted static +
    // encrypted payload `home_pub ‖ sign(home, HOME‖resp_static‖h1)`.
    let msg2 = ws.recv_binary(&format!("{label} msg2"));
    assert_eq!(
        msg2.len(),
        192,
        "machine_link_bb {label}: msg2 must be 192 bytes, got {}",
        msg2.len()
    );
    let mut payload2 = vec![0u8; 65_535];
    let n2 = initiator.read_message(&msg2, &mut payload2).expect("machine_link_bb: read msg2");
    payload2.truncate(n2);
    assert_eq!(n2, 96, "machine_link_bb {label}: msg2 payload must be 96 bytes, got {n2}");
    let claimed_home: [u8; 32] = payload2[..32].try_into().expect("machine_link_bb: msg2 home slice");
    assert_eq!(
        claimed_home,
        *expected_home_pub,
        "machine_link_bb {label}: msg2 home_pub diverges from join home: join={} claimed={}",
        machine_link_bb_hex(expected_home_pub),
        machine_link_bb_hex(&claimed_home)
    );
    let remote_static = initiator
        .get_remote_static()
        .expect("machine_link_bb: remote static after msg2")
        .to_vec();
    let mut home_signed = Vec::with_capacity(21 + 32 + 32);
    home_signed.extend_from_slice(b"opencode-link-v1/home:");
    home_signed.extend_from_slice(&remote_static);
    home_signed.extend_from_slice(&h1);
    let verifying = VerifyingKey::from_bytes(expected_home_pub).expect("machine_link_bb: join home must be an Ed25519 key");
    let home_sig = Signature::from_bytes(payload2[32..96].try_into().expect("machine_link_bb: msg2 sig slice"));
    verifying
        .verify(&home_signed, &home_sig)
        .unwrap_or_else(|err| panic!("machine_link_bb {label}: home sign-bind proof over h1 failed: {err}"));
    let h2 = initiator.get_handshake_hash().to_vec();
    assert_eq!(h2.len(), 32, "machine_link_bb {label}: h2 must be 32 bytes");

    // Message 3 (193 bytes): encrypted worker static + encrypted payload
    // `worker_pub ‖ sign(worker, MACHINE‖worker_static‖h2) ‖ flag ‖ secret`.
    let worker = SigningKey::from_bytes(&worker_seed);
    let worker_pub: [u8; 32] = *worker.verifying_key().as_bytes();
    let mut machine_signed = Vec::with_capacity(24 + 32 + 32);
    machine_signed.extend_from_slice(b"opencode-link-v1/machine:");
    machine_signed.extend_from_slice(&worker_static.public);
    machine_signed.extend_from_slice(&h2);
    let machine_sig = worker.sign(&machine_signed).to_bytes();
    let mut payload3 = Vec::with_capacity(129);
    payload3.extend_from_slice(&worker_pub);
    payload3.extend_from_slice(&machine_sig);
    payload3.push(flag);
    payload3.extend_from_slice(&secret);
    assert_eq!(payload3.len(), 129, "machine_link_bb {label}: msg3 payload len");
    let mut msg3 = vec![0u8; 65_535];
    let n3 = initiator.write_message(&payload3, &mut msg3).expect("machine_link_bb: write msg3");
    msg3.truncate(n3);
    assert_eq!(n3, 193, "machine_link_bb {label}: msg3 must be 193 bytes, got {n3}");
    ws.send_binary(&msg3);
    (ws, initiator)
}

/// Round35-3 black-box interop, good path: machine_add over HTTP yields
/// the join payload (`home` + invite `secret`); a snow-direct initiator
/// completes the XX handshake against the spawned server, verifies the
/// home sign-bind proof against the join home, is admitted with flag 1 +
/// the invite secret (welcome = machine name, first transport message),
/// sends a protocol-3 Frames hello (the exact fields `parse_link_hello`
/// requires: type/protocol/os/arch/home/instance/processes), and gets
/// its Frames ping echoed — proving the hello was accepted (a non-hello
/// first Frames message would close 1008 instead). Wrong-secret variant:
/// a fresh handshake with a flipped secret byte is refused with a bare
/// silent 1008 close and no application frame.
#[test]
fn machine_link_black_box_interop() {
    let server = start_server_with_password("secret");
    write_dir_config(&server, "{\"experimental\":{\"machines\":true}}");

    // Machine add: recover home pubkey + invite secret from the join string.
    let add_body = "{\"name\":\"bbmlink1\",\"reach\":[{\"type\":\"url\",\"url\":\"https://bbmlink.test\"}]}";
    let (status, body) = http_request_auth("POST", server.port, "/api/experimental/machine", Some(add_body), Some(AUTH));
    assert_eq!(status, 200, "machine_link_bb add body: {body}");
    let join = json_string_after(&body, "\"join\":\"");
    let join_b64 = join
        .strip_prefix("ocjoin_")
        .unwrap_or_else(|| panic!("machine_link_bb: join must start with ocjoin_: {join}"));
    let join_json = String::from_utf8(machine_link_bb_b64url_decode(join_b64)).expect("machine_link_bb: join payload utf8");
    let home_b64 = json_string_after(&join_json, "\"home\":\"");
    let secret_b64 = json_string_after(&join_json, "\"secret\":\"");
    let home_bytes = machine_link_bb_b64url_decode(&home_b64);
    assert_eq!(
        home_bytes.len(),
        32,
        "machine_link_bb: join home must decode to 32 bytes, got {}",
        home_bytes.len()
    );
    let expected_home: [u8; 32] = home_bytes[..].try_into().expect("machine_link_bb: join home slice");
    let secret_bytes = machine_link_bb_b64url_decode(&secret_b64);
    assert_eq!(
        secret_bytes.len(),
        32,
        "machine_link_bb: invite secret must decode to 32 bytes, got {}",
        secret_bytes.len()
    );
    let invite_secret: [u8; 32] = secret_bytes[..].try_into().expect("machine_link_bb: invite secret slice");

    // Good path: flag 1 + the real invite secret admits an unknown worker key.
    let (mut ws, initiator) = machine_link_bb_dial(server.port, &expected_home, [7u8; 32], 1, invite_secret, "good-secret");
    let mut transport = initiator.into_transport_mode().expect("machine_link_bb: initiator transport split");

    // Welcome: first transport message, raw (no Frames tag byte).
    let welcome_sealed = ws.recv_binary("good-secret welcome");
    let mut welcome = vec![0u8; 65_535];
    let wn = transport
        .read_message(&welcome_sealed, &mut welcome)
        .expect("machine_link_bb: decrypt welcome");
    welcome.truncate(wn);
    assert_eq!(
        welcome,
        b"bbmlink1",
        "machine_link_bb: welcome must carry the admitted machine name, got {:?}",
        String::from_utf8_lossy(&welcome)
    );

    // Frames hello (protocol 3): one final piece, tag byte 0 + JSON.
    let hello = br#"{"type":"hello","protocol":3,"os":"linux","arch":"x86_64","home":"/home/tester","instance":"inst-1","processes":[]}"#;
    let mut hello_frame = vec![0u8];
    hello_frame.extend_from_slice(hello);
    let mut sealed = vec![0u8; hello_frame.len() + 16];
    let sn = transport
        .write_message(&hello_frame, &mut sealed)
        .expect("machine_link_bb: encrypt hello");
    sealed.truncate(sn);
    ws.send_binary(&sealed);

    // Open-phase echo: a non-hello Frames message is echoed verbatim.
    let ping = br#"{"type":"ping"}"#;
    let mut ping_frame = vec![0u8];
    ping_frame.extend_from_slice(ping);
    let mut sealed = vec![0u8; ping_frame.len() + 16];
    let sn = transport
        .write_message(&ping_frame, &mut sealed)
        .expect("machine_link_bb: encrypt ping");
    sealed.truncate(sn);
    ws.send_binary(&sealed);

    let echo_sealed = ws.recv_binary("good-secret frames echo");
    let mut echo = vec![0u8; 65_535];
    let en = transport
        .read_message(&echo_sealed, &mut echo)
        .expect("machine_link_bb: decrypt echo (hello must have been accepted)");
    echo.truncate(en);
    assert!(!echo.is_empty(), "machine_link_bb: echo frame must carry a tag byte");
    assert_eq!(echo[0], 0, "machine_link_bb: echo must be one final Frames piece (tag 0)");
    assert_eq!(
        &echo[1..],
        ping.as_slice(),
        "machine_link_bb: echo payload must round-trip verbatim"
    );

    // Wrong-secret variant: fresh handshake, flipped secret byte — the
    // responder sends nothing and closes bare 1008 after msg3.
    let mut wrong_secret = invite_secret;
    wrong_secret[0] ^= 0xff;
    let (mut ws2, _initiator2) = machine_link_bb_dial(server.port, &expected_home, [8u8; 32], 1, wrong_secret, "wrong-secret");
    ws2.expect_silent_close_1008("wrong-secret");
}

/// Machine add -> (join home pubkey, invite secret), the black-box
/// setup `machine_link_bb_dial` consumes (shared by the R62 mirror
/// legs below; mirrors the inline setup in
/// `machine_link_black_box_interop`).
fn machine_link_bb_add(port: u16, name: &str) -> ([u8; 32], [u8; 32]) {
    let add_body = format!("{{\"name\":\"{name}\",\"reach\":[{{\"type\":\"url\",\"url\":\"https://{name}.test\"}}]}}");
    let (status, body) = http_request_auth("POST", port, "/api/experimental/machine", Some(&add_body), Some(AUTH));
    assert_eq!(status, 200, "machine_link_bb add {name} body: {body}");
    let join = json_string_after(&body, "\"join\":\"");
    let join_b64 = join
        .strip_prefix("ocjoin_")
        .unwrap_or_else(|| panic!("machine_link_bb: join must start with ocjoin_: {join}"));
    let join_json = String::from_utf8(machine_link_bb_b64url_decode(join_b64)).expect("machine_link_bb: join payload utf8");
    let home_b64 = json_string_after(&join_json, "\"home\":\"");
    let secret_b64 = json_string_after(&join_json, "\"secret\":\"");
    let home_bytes = machine_link_bb_b64url_decode(&home_b64);
    let expected_home: [u8; 32] = home_bytes[..].try_into().expect("machine_link_bb: join home slice");
    let secret_bytes = machine_link_bb_b64url_decode(&secret_b64);
    let invite_secret: [u8; 32] = secret_bytes[..].try_into().expect("machine_link_bb: invite secret slice");
    (expected_home, invite_secret)
}

/// Frames hello (protocol 3): one final piece, tag byte 0 + JSON.
/// Pairing is persisted server-side at hello-accept, so reconnect
/// legs must send this before dropping the socket.
fn machine_link_bb_send_hello(ws: &mut MachineLinkBbWs, transport: &mut snow::TransportState) {
    let hello = br#"{"type":"hello","protocol":3,"os":"linux","arch":"x86_64","home":"/home/tester","instance":"inst-1","processes":[]}"#;
    let mut hello_frame = vec![0u8];
    hello_frame.extend_from_slice(hello);
    let mut sealed = vec![0u8; hello_frame.len() + 16];
    let sn = transport
        .write_message(&hello_frame, &mut sealed)
        .expect("machine_link_bb: encrypt hello");
    sealed.truncate(sn);
    ws.send_binary(&sealed);
}

fn machine_link_bb_welcome(ws: &mut MachineLinkBbWs, transport: &mut snow::TransportState, label: &str) -> Vec<u8> {
    let sealed = ws.recv_binary(&format!("{label} welcome"));
    let mut welcome = vec![0u8; 65_535];
    let wn = transport
        .read_message(&sealed, &mut welcome)
        .unwrap_or_else(|err| panic!("machine_link_bb {label}: decrypt welcome: {err}"));
    welcome.truncate(wn);
    welcome
}

/// R62 mirror (machine-link.test.ts:616 oversized leg): a first
/// message over the 65535-byte WS cap is refused at the WS layer
/// (upstream `ws` maxPayload -> close 1009; 1006 tolerated per the
/// upstream assertion) before any Noise handshake bytes are read.
#[test]
fn machine_link_oversized_first_message_too_big_leg() {
    let server = start_server_with_password("secret");
    write_dir_config(&server, "{\"experimental\":{\"machines\":true}}");
    let _ = machine_link_bb_add(server.port, "bigframe");
    let mut ws = MachineLinkBbWs::connect(server.port);
    // Raw masked binary frame past the client helper's own cap:
    // the 65536-byte payload must reach the server WS layer.
    let mut frame = vec![0x82u8, 0x80 | 127];
    frame.extend_from_slice(&65_536u64.to_be_bytes());
    frame.extend_from_slice(&[0x37, 0xfa, 0x21, 0x3d]);
    frame.extend(vec![0u8; 65_536]);
    ws.stream.write_all(&frame).expect("machine_link_bb oversized: raw send");
    ws.stream.flush().expect("machine_link_bb oversized: raw flush");
    // Tungstenite signals the oversized message by dropping the
    // connection (wire 1006) where `ws` sends an explicit 1009;
    // upstream accepts either at this leg. A prompt EOF (not a
    // read timeout) or a 1009/1006 close passes; anything else —
    // including the pre-fix 1008 Noise refusal — fails.
    let started = Instant::now();
    match ws.recv_frame() {
        Some((8, payload)) => {
            assert!(
                payload.len() >= 2,
                "machine_link_bb oversized: close payload carries a code: {payload:?}"
            );
            let code = u16::from_be_bytes([payload[0], payload[1]]);
            assert!(
                code == 1009 || code == 1006,
                "machine_link_bb oversized: first message over cap closes 1009 (1006 tolerated per upstream), got {code}"
            );
        }
        Some((other, _)) => panic!("machine_link_bb oversized: close frame expected, got opcode {other}"),
        None => assert!(
            started.elapsed() < Duration::from_secs(5),
            "machine_link_bb oversized: prompt EOF expected (1006), took {:?}",
            started.elapsed()
        ),
    }
}

/// R62 mirror (machine-link.test.ts:407): the inviting admission
/// spends the secret; the same worker key then reconnects with
/// flag 0 and a zero secret (paired reconnect, welcome again),
/// while a fresh key presenting the spent secret is refused
/// silently (bare 1008, no frame).
#[test]
fn machine_link_reconnect_flag0_and_spent_secret_leg() {
    let server = start_server_with_password("secret");
    write_dir_config(&server, "{\"experimental\":{\"machines\":true}}");
    let (home, secret) = machine_link_bb_add(server.port, "reconnect1");

    let (mut ws, initiator) = machine_link_bb_dial(server.port, &home, [7u8; 32], 1, secret, "reconnect-first");
    let mut transport = initiator.into_transport_mode().expect("machine_link_bb: transport split");
    let welcome = machine_link_bb_welcome(&mut ws, &mut transport, "reconnect-first");
    assert_eq!(welcome, b"reconnect1", "machine_link_bb: first admission welcome");
    machine_link_bb_send_hello(&mut ws, &mut transport);
    drop(ws);

    let (mut ws2, initiator2) = machine_link_bb_dial(server.port, &home, [7u8; 32], 0, [0u8; 32], "reconnect-flag0");
    let mut transport2 = initiator2.into_transport_mode().expect("machine_link_bb: transport split 2");
    let welcome2 = machine_link_bb_welcome(&mut ws2, &mut transport2, "reconnect-flag0");
    assert_eq!(welcome2, b"reconnect1", "machine_link_bb: flag-0 paired reconnect welcome");
    drop(ws2);

    let (mut ws3, _initiator3) = machine_link_bb_dial(server.port, &home, [9u8; 32], 1, secret, "reconnect-spent");
    ws3.expect_silent_close_1008("reconnect-spent");
}

/// R62 mirror (machine-link.test.ts:435 stranger leg): an unknown
/// worker key with flag 0 (no secret) completes the Noise handshake
/// but is refused admission (bare silent 1008); the machine stays
/// listed `unpaired` (no place is taken).
#[test]
fn machine_link_stranger_flag0_refused_leg() {
    let server = start_server_with_password("secret");
    write_dir_config(&server, "{\"experimental\":{\"machines\":true}}");
    let (home, _secret) = machine_link_bb_add(server.port, "stranger1");

    let (mut ws, _initiator) = machine_link_bb_dial(server.port, &home, [11u8; 32], 0, [0u8; 32], "stranger-flag0");
    ws.expect_silent_close_1008("stranger-flag0");

    let (status, body) = http_request_auth("GET", server.port, "/api/experimental/machine", None, Some(AUTH));
    assert_eq!(status, 200, "machine list after stranger refusal body: {body}");
    assert_contains(&body, "\"id\":\"stranger1\"", "stranger machine still listed");
    assert_contains(&body, "\"type\":\"unpaired\"", "stranger never paired");
}

// ---------------------------------------------------------------------------
// Round42 — machine-routes HTTP transition pins (docs/r36-final-assessment.md
// row 10). Legs of upstream `machine-routes.test.ts` not already covered by
// `machine_routes_http_crud_leg` (unpaired CRUD), `machine_routes_ignored`
// (401 gate) and the WS dial leg in `machine_link_black_box_interop` above:
// paired/online/offline/incompatible list transitions, paired-add
// conflict/replace, update success and worker-refusal mapping, DELETE with
// a live socket, and list/join overlay fields. The dial/hello legs reuse
// the black-box Noise helpers above (`machine_link_bb_dial`).
//
// Round42: the HTTP machine store (`src/routes_misc.rs` `MACHINES`) now
// binds link sessions (hello-accept / refusal / drop from
// `tunnel_ws`), paired re-add conflicts 409 without rotating the
// invite, `machine_update` dispatches over the live socket (minimal
// req/reply leg; the full worker driver is deferred per
// docs/r42-worker-protocol.md), and `machine_remove` ends the live
// socket. The pins below assert the upstream shapes directly.
//
// The bound home Iroh endpoint appends `{type: "iroh"}` to invite
// reach (`machine-routes.test.ts:136-138`); the join/reach pin in
// `machine_routes_list_overlay_and_join_fields` asserts the appended
// entry in both the response body and the decoded join.
// ---------------------------------------------------------------------------

const MACHINE_ROUTES_HELLO_V2: &[u8] = br#"{"type":"hello","protocol":3,"os":"linux","arch":"x64","home":"/home/worker","instance":"11111111-2222-4333-8444-555555555555","processes":[],"version":"0.2.0"}"#;
const MACHINE_ROUTES_HELLO_LEGACY: &[u8] =
    br#"{"type":"hello","protocol":3,"os":"linux","arch":"x64","home":"/home/worker","instance":"11111111-2222-4333-8444-555555555555","processes":[]}"#;

/// Authenticated machine add; returns (join, home, invite secret, raw body,
/// decoded join JSON). `reach` is the raw JSON array literal.
fn machine_routes_add(server: &Server, name: &str, reach: &str) -> (String, [u8; 32], [u8; 32], String, String) {
    let body = format!("{{\"name\":\"{name}\",\"reach\":{reach}}}");
    let (status, resp) = http_request_auth("POST", server.port, "/api/experimental/machine", Some(&body), Some(AUTH));
    assert_eq!(status, 200, "machine_routes add {name} body: {resp}");
    let join = json_string_after(&resp, "\"join\":\"");
    let join_b64 = join
        .strip_prefix("ocjoin_")
        .unwrap_or_else(|| panic!("machine_routes add {name}: join must start with ocjoin_: {join}"));
    let join_json = String::from_utf8(machine_link_bb_b64url_decode(join_b64))
        .unwrap_or_else(|err| panic!("machine_routes add {name}: join payload utf8: {err}"));
    let home_bytes = machine_link_bb_b64url_decode(&json_string_after(&join_json, "\"home\":\""));
    let secret_bytes = machine_link_bb_b64url_decode(&json_string_after(&join_json, "\"secret\":\""));
    let home: [u8; 32] = home_bytes
        .try_into()
        .unwrap_or_else(|bytes: Vec<u8>| panic!("machine_routes add {name}: join home must be 32 bytes, got {}", bytes.len()));
    let secret: [u8; 32] = secret_bytes
        .try_into()
        .unwrap_or_else(|bytes: Vec<u8>| panic!("machine_routes add {name}: invite secret must be 32 bytes, got {}", bytes.len()));
    (join, home, secret, resp, join_json)
}

fn machine_routes_list(server: &Server) -> String {
    let (status, body) = http_request_auth("GET", server.port, "/api/experimental/machine", None, Some(AUTH));
    assert_eq!(status, 200, "machine_routes list body: {body}");
    body
}

/// Drive the Noise XX handshake + welcome for `name` over a fresh link
/// socket (invite-secret path, flag 1); returns the socket and the split
/// transport, positioned before the hello Frames message.
fn machine_routes_handshake(
    port: u16,
    home: &[u8; 32],
    secret: [u8; 32],
    seed: [u8; 32],
    name: &str,
    label: &str,
) -> (MachineLinkBbWs, snow::TransportState) {
    let (mut ws, initiator) = machine_link_bb_dial(port, home, seed, 1, secret, label);
    let mut transport = initiator
        .into_transport_mode()
        .unwrap_or_else(|err| panic!("machine_routes {label}: initiator transport split: {err}"));
    let welcome_sealed = ws.recv_binary(&format!("{label} welcome"));
    let mut welcome = vec![0u8; 65_535];
    let wn = transport
        .read_message(&welcome_sealed, &mut welcome)
        .unwrap_or_else(|err| panic!("machine_routes {label}: decrypt welcome: {err}"));
    welcome.truncate(wn);
    assert_eq!(
        welcome,
        name.as_bytes(),
        "machine_routes {label}: welcome must carry the admitted machine name {}",
        String::from_utf8_lossy(&welcome)
    );
    (ws, transport)
}

/// Send one reassembled Frames application message (tag 0 + payload),
/// encrypted under the transport.
fn machine_routes_send_frames(ws: &mut MachineLinkBbWs, transport: &mut snow::TransportState, payload: &[u8]) {
    let mut frame = Vec::with_capacity(payload.len() + 1);
    frame.push(0);
    frame.extend_from_slice(payload);
    let mut sealed = vec![0u8; frame.len() + 16];
    let n = transport
        .write_message(&frame, &mut sealed)
        .expect("machine_routes: encrypt frames");
    sealed.truncate(n);
    ws.send_binary(&sealed);
}

/// Receive one reassembled Frames application message (one final piece).
fn machine_routes_recv_frames(ws: &mut MachineLinkBbWs, transport: &mut snow::TransportState, label: &str) -> Vec<u8> {
    let sealed = ws.recv_binary(label);
    let mut plain = vec![0u8; 65_535];
    let n = transport
        .read_message(&sealed, &mut plain)
        .unwrap_or_else(|err| panic!("machine_routes {label}: decrypt frames: {err}"));
    plain.truncate(n);
    assert!(
        !plain.is_empty() && plain[0] == 0,
        "machine_routes {label}: expected one final Frames piece (tag 0), got tag {:?}",
        plain.first()
    );
    plain[1..].to_vec()
}

/// Open-phase proof: a non-hello Frames message echoes verbatim, which
/// the responder only does after accepting the hello.
fn machine_routes_ping_echo(ws: &mut MachineLinkBbWs, transport: &mut snow::TransportState, label: &str) {
    let ping = br#"{"type":"ping"}"#;
    machine_routes_send_frames(ws, transport, ping);
    let echo = machine_routes_recv_frames(ws, transport, &format!("{label} ping echo"));
    assert_eq!(
        echo, ping,
        "machine_routes {label}: ping echo must round-trip verbatim (hello accepted)"
    );
}

/// Assert the worker socket receives no frame within ~400ms (used to pin
/// the up-to-date short-circuit: no update frame is sent at all).
fn machine_routes_no_frame(ws: &mut MachineLinkBbWs, label: &str) {
    ws.stream
        .set_read_timeout(Some(Duration::from_millis(400)))
        .expect("machine_routes: set probe timeout");
    let got = ws.recv_frame();
    ws.stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("machine_routes: restore read timeout");
    assert!(got.is_none(), "machine_routes {label}: expected no frame, got {got:?}");
}

/// Fire a machine update over HTTP on a background thread (the test
/// thread then plays the worker: receive the update frame, reply,
/// and join to read the HTTP result).
fn machine_routes_update_async(port: u16, name: &str, body: &str) -> std::thread::JoinHandle<(u16, String)> {
    let path = format!("/api/experimental/machine/{name}/update");
    let body = body.to_owned();
    std::thread::spawn(move || http_request_auth("POST", port, &path, Some(&body), Some(AUTH)))
}

/// Receive the home's `update` request frame and return its raw JSON
/// text (the test answers it as the worker would, driver.ts style).
fn machine_routes_recv_update_req(ws: &mut MachineLinkBbWs, transport: &mut snow::TransportState, label: &str) -> String {
    let frame = machine_routes_recv_frames(ws, transport, label);
    let text = String::from_utf8_lossy(&frame).into_owned();
    assert_contains(&text, "\"type\":\"update\"", "machine_routes update request type");
    text
}

/// Answer the pending update request with `extra_fields` appended
/// after the echoed `req` (e.g. `,"ok":true,"state":"downloading"`).
fn machine_routes_answer_update(
    ws: &mut MachineLinkBbWs,
    transport: &mut snow::TransportState,
    request_text: &str,
    extra_fields: &str,
    label: &str,
) {
    let req = json_i64_after(request_text, "\"req\":");
    let reply = format!("{{\"type\":\"update\",\"req\":{req}{extra_fields}}}");
    machine_routes_send_frames(ws, transport, reply.as_bytes());
    let _ = label;
}

/// Poll the machine list until it contains `needle` (socket-drop
/// binding is asynchronous server-side), up to ~5s.
fn machine_routes_list_until(server: &Server, needle: &str, label: &str) -> String {
    for _ in 0..50 {
        let list = machine_routes_list(server);
        if list.contains(needle) {
            return list;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("machine_routes {label}: list never contained {needle}");
}

/// Status transitions via the HTTP-visible store — upstream
/// `machine-routes.test.ts`: freshly added lists `unpaired` (`:139-141`);
/// after the protocol-3 hello the same list entry turns `online` with the
/// hello overlay `{os, arch, version, connection:{type:"websocket"}}`
/// (`:166-176`, `:299-305`; schema `Machine.Status`, `machines.ts:296-306`);
/// after the socket drops it reads `offline` (joined, no connection:
/// `machines.ts:307`, `keys.has(id)`), and an update then maps to the
/// offline 503 (`:357-360`).
/// The Rust store binds the link session at hello-accept and
/// unbinds on drop, so all three transitions are HTTP-visible.
#[test]
fn machine_routes_status_transitions_http_visible() {
    let server = start_server_with_password("secret");
    write_dir_config(&server, "{\"experimental\":{\"machines\":true}}");

    let (_join, home, secret, _body, _join_json) = machine_routes_add(
        &server,
        "gpu",
        "[{\"type\":\"url\",\"url\":\"wss://example.com/api/experimental/machine/link\"}]",
    );

    // Freshly added: unpaired (upstream :139-141; matches Rust).
    let list = machine_routes_list(&server);
    assert_contains(
        &list,
        "\"id\":\"gpu\",\"status\":{\"type\":\"unpaired\"}",
        "machine_routes fresh list unpaired",
    );

    // Pair over the real WebSocket link with a versioned hello.
    let (mut ws, mut transport) = machine_routes_handshake(server.port, &home, secret, [7u8; 32], "gpu", "status-transitions");
    machine_routes_send_frames(&mut ws, &mut transport, MACHINE_ROUTES_HELLO_V2);
    machine_routes_ping_echo(&mut ws, &mut transport, "status-transitions");

    // Online with the hello overlay (upstream :166-176).
    let list = machine_routes_list(&server);
    assert_contains(
        &list,
        "\"id\":\"gpu\",\"status\":{\"arch\":\"x64\",\"connection\":{\"type\":\"websocket\"},\"os\":\"linux\",\"type\":\"online\",\"version\":\"0.2.0\"}",
        "machine_routes online status",
    );

    // Socket drops: paired but disconnected reads `offline`.
    drop(ws);
    drop(transport);
    let list = machine_routes_list_until(&server, "\"id\":\"gpu\",\"status\":{\"type\":\"offline\"}", "offline after drop");
    assert_contains(
        &list,
        "\"id\":\"gpu\",\"status\":{\"type\":\"offline\"}",
        "machine_routes offline status",
    );

    // Offline update: 503 ServiceUnavailableError naming the machine as
    // offline (upstream :357-360; matches Rust).
    let (status, body) = http_request_auth(
        "POST",
        server.port,
        "/api/experimental/machine/gpu/update",
        Some("{\"version\":\"0.3.0\"}"),
        Some(AUTH),
    );
    assert_eq!(status, 503, "machine_routes offline update body: {body}");
    assert_contains(&body, "\"ServiceUnavailableError\"", "machine_routes offline update tag");
    assert_contains(&body, "\"service\":\"gpu\"", "machine_routes offline update service");
    assert_contains(&body, "gpu is offline", "machine_routes offline update message");
}

/// Incompatible transition — upstream: a worker whose hello speaks a
/// protocol other than the server's is refused (`Refusal
/// {type:"protocol-mismatch", worker, server}`, schema machine.ts:42-47);
/// the server sends the `hello-refused` hint then closes (link.ts:237-259,
/// pinned at wire level in machine-link.test.ts:893-900), and the list
/// entry reads `{type:"incompatible", reason:{...}}` until the worker
/// next connects (machines.ts:306, schema machine.ts:79-80).
/// Rust binds the refusal (`LINK_PROTOCOL_MAX` is the single
/// literal 3, hint min=max=3; the list entry reads `incompatible`
/// with the protocol-mismatch reason).
#[test]
fn machine_routes_incompatible_hello_status() {
    let server = start_server_with_password("secret");
    write_dir_config(&server, "{\"experimental\":{\"machines\":true}}");

    let (_join, home, secret, _body, _join_json) = machine_routes_add(
        &server,
        "gpu",
        "[{\"type\":\"url\",\"url\":\"wss://example.com/api/experimental/machine/link\"}]",
    );
    let (mut ws, mut transport) = machine_routes_handshake(server.port, &home, secret, [8u8; 32], "gpu", "incompatible");

    // Incompatible hello: protocol 2 (< server minimum), minimal shape —
    // parseHello reports the mismatch before required-field decoding.
    machine_routes_send_frames(&mut ws, &mut transport, br#"{"type":"hello","protocol":2}"#);
    let hint = machine_routes_recv_frames(&mut ws, &mut transport, "incompatible hello-refused hint");
    let hint = String::from_utf8_lossy(&hint).into_owned();
    assert_contains(&hint, "\"type\":\"hello-refused\"", "machine_routes incompatible hint type");
    assert_contains(&hint, "\"reason\":\"protocol-mismatch\"", "machine_routes incompatible hint reason");
    assert_contains(&hint, "\"minProtocol\":3", "machine_routes incompatible hint minProtocol");
    assert_contains(
        &hint,
        "\"recommendedVersion\":\"0.2.0\"",
        "machine_routes incompatible hint recommendedVersion",
    );
    assert_contains(&hint, "\"maxProtocol\":3", "machine_routes incompatible hint maxProtocol");

    // Then the bare 1008 close, no reason.
    let close = ws
        .recv_frame()
        .expect("machine_routes incompatible: expected a close frame after the hint");
    assert_eq!(close, (8, vec![0x03, 0xF0]), "machine_routes incompatible close must be bare 1008");

    // The refusal is bound: incompatible with the mismatch reason.
    let list = machine_routes_list(&server);
    assert_contains(
        &list,
        "\"id\":\"gpu\",\"status\":{\"reason\":{\"server\":3,\"type\":\"protocol-mismatch\",\"worker\":2},\"type\":\"incompatible\"}",
        "machine_routes incompatible status",
    );
}

/// Paired-add conflict and replace — upstream `machine-routes.test.ts`:
/// re-adding an UNPAIRED machine mints a fresh join (`:143-146`); once
/// paired, add without `replace` is 409 ConflictError{resource} with the
/// "already paired" message (`:180-188`; machines.ts AlreadyPaired), and
/// `replace: true` issues a new invite (`:190-194`).
/// Rust answers the paired re-add without replace with the 409
/// (no secret rotation: the live socket is untouched); the
/// unpaired fresh-join and replace:true fresh-join shapes match.
#[test]
fn machine_routes_paired_add_conflict_and_replace() {
    let server = start_server_with_password("secret");
    write_dir_config(&server, "{\"experimental\":{\"machines\":true}}");
    let reach = "[{\"type\":\"url\",\"url\":\"wss://example.com/api/experimental/machine/link\"}]";

    let (first_join, _home, _secret, _b, _j) = machine_routes_add(&server, "gpu", reach);
    // Unpaired re-add: fresh join string (upstream :143-146; matches Rust).
    let (second_join, home, secret, _b, _j) = machine_routes_add(&server, "gpu", reach);
    assert_ne!(second_join, first_join, "machine_routes unpaired re-add must mint a fresh join");

    // Pair with the latest invite, prove the hello landed via ping echo.
    let (mut ws, mut transport) = machine_routes_handshake(server.port, &home, secret, [9u8; 32], "gpu", "paired-conflict");
    machine_routes_send_frames(&mut ws, &mut transport, MACHINE_ROUTES_HELLO_V2);
    machine_routes_ping_echo(&mut ws, &mut transport, "paired-conflict");

    // Paired re-add without replace: 409 ConflictError{resource:"gpu"}
    // "\"gpu\" is already paired. Use replace to pair it again." — and
    // no fresh join is issued (the invite is not rotated).
    let conflict_body = format!("{{\"name\":\"gpu\",\"reach\":{reach}}}");
    let (status, body3) = http_request_auth("POST", server.port, "/api/experimental/machine", Some(&conflict_body), Some(AUTH));
    assert_eq!(status, 409, "machine_routes paired re-add conflict body: {body3}");
    assert_contains(&body3, "\"ConflictError\"", "machine_routes paired re-add conflict tag");
    assert_contains(&body3, "\"resource\":\"gpu\"", "machine_routes paired re-add conflict resource");
    assert_contains(
        &body3,
        "is already paired. Use replace to pair it again.",
        "machine_routes paired re-add conflict message",
    );
    assert!(
        !body3.contains("\"join\""),
        "machine_routes paired re-add must not mint a join: {body3}"
    );
    // The live socket is untouched by the refused re-add (echo answers).
    machine_routes_ping_echo(&mut ws, &mut transport, "paired-conflict after re-add");

    // replace:true issues another fresh invite (upstream :190-194; shape
    // matches Rust — a decodable join with 32-byte home/secret).
    let replace_body = format!("{{\"name\":\"gpu\",\"reach\":{reach},\"replace\":true}}");
    let (status, body) = http_request_auth("POST", server.port, "/api/experimental/machine", Some(&replace_body), Some(AUTH));
    assert_eq!(status, 200, "machine_routes replace add body: {body}");
    let replaced_join = json_string_after(&body, "\"join\":\"");
    assert_ne!(replaced_join, second_join, "machine_routes replace must mint a new join");
    assert!(
        replaced_join.starts_with("ocjoin_"),
        "machine_routes replace join shape: {replaced_join}"
    );

    // The replace invite is pending only: the current pairing stays
    // live (online) until a new worker actually joins with it.
    // Still exactly one list entry for gpu.
    let list = machine_routes_list(&server);
    assert_contains(
        &list,
        "\"id\":\"gpu\",\"status\":{\"arch\":\"x64\",\"connection\":{\"type\":\"websocket\"},\"os\":\"linux\",\"type\":\"online\",\"version\":\"0.2.0\"}",
        "machine_routes replace keeps current pairing online",
    );
    assert_eq!(
        list.matches("\"id\":\"gpu\"").count(),
        1,
        "machine_routes replace keeps one entry: {list}"
    );
}

/// Update success over a live link — upstream `machine-routes.test.ts`:
/// updating a connected 0.2.0 worker to 0.3.0 sends `{type:"update",...}`
/// to the worker and returns its first answer mapped to
/// `{machine, version:"0.3.0", state:"downloading", runningProcesses:1,
/// activeForwards:0}` (`:307-309`; driver.ts:963-1008); a bare
/// `{mode:"force"}` update of an already-current worker short-circuits
/// to `{machine, version:WORKER_VERSION ("0.2.0"), state:"up-to-date"}`
/// without asking the worker (`:310-316`, driver.ts:978-979); an invalid
/// version is 400 `invalid_version`/`version` (`:343-345`).
/// Rust dispatches the update over the live link and maps the
/// worker's first answer; the bare-force leg short-circuits
/// without a frame. The invalid-version 400 matches upstream.
#[test]
fn machine_routes_update_success_leg() {
    let server = start_server_with_password("secret");
    write_dir_config(&server, "{\"experimental\":{\"machines\":true}}");

    let (_join, home, secret, _b, _j) = machine_routes_add(
        &server,
        "gpu",
        "[{\"type\":\"url\",\"url\":\"wss://example.com/api/experimental/machine/link\"}]",
    );
    let (mut ws, mut transport) = machine_routes_handshake(server.port, &home, secret, [10u8; 32], "gpu", "update-success");
    machine_routes_send_frames(&mut ws, &mut transport, MACHINE_ROUTES_HELLO_V2);
    machine_routes_ping_echo(&mut ws, &mut transport, "update-success");

    // Version update: the home sends {type:"update", req, version,
    // mode} over the link; the worker's first answer maps to 200
    // {machine, version, state:"downloading", runningProcesses,
    // activeForwards} (upstream :307-309).
    let pending = machine_routes_update_async(server.port, "gpu", "{\"version\":\"0.3.0\"}");
    let request = machine_routes_recv_update_req(&mut ws, &mut transport, "update-success request");
    assert_contains(&request, "\"version\":\"0.3.0\"", "machine_routes update request version");
    assert_contains(&request, "\"mode\":\"drain\"", "machine_routes update request default mode");
    machine_routes_answer_update(
        &mut ws,
        &mut transport,
        &request,
        ",\"ok\":true,\"state\":\"downloading\",\"runningProcesses\":1,\"activeForwards\":0",
        "update-success answer",
    );
    let (status, body) = pending.join().expect("machine_routes update-success thread");
    assert_eq!(status, 200, "machine_routes update-success body: {body}");
    assert_contains(&body, "\"machine\":\"gpu\"", "machine_routes update-success machine");
    assert_contains(&body, "\"version\":\"0.3.0\"", "machine_routes update-success version");
    assert_contains(&body, "\"state\":\"downloading\"", "machine_routes update-success state");
    assert_contains(&body, "\"runningProcesses\":1", "machine_routes update-success runningProcesses");
    assert_contains(&body, "\"activeForwards\":0", "machine_routes update-success activeForwards");

    // Force update with no version on an already-current worker:
    // 200 up-to-date at once, without asking the worker (no frame).
    let (status, body) = http_request_auth(
        "POST",
        server.port,
        "/api/experimental/machine/gpu/update",
        Some("{\"mode\":\"force\"}"),
        Some(AUTH),
    );
    assert_eq!(status, 200, "machine_routes update-force body: {body}");
    assert_contains(&body, "\"machine\":\"gpu\"", "machine_routes update-force machine");
    assert_contains(&body, "\"version\":\"0.2.0\"", "machine_routes update-force version");
    assert_contains(&body, "\"state\":\"up-to-date\"", "machine_routes update-force state");
    assert!(
        !body.contains("runningProcesses"),
        "machine_routes update-force short-circuit carries no counts: {body}"
    );
    machine_routes_no_frame(&mut ws, "update-force: short-circuit sends no frame");

    // Explicit version equal to current with force still asks the
    // worker (upstream :317-326): its up-to-date answer with counts
    // maps through verbatim.
    let pending = machine_routes_update_async(server.port, "gpu", "{\"version\":\"0.2.0\",\"mode\":\"force\"}");
    let request = machine_routes_recv_update_req(&mut ws, &mut transport, "update-current request");
    assert_contains(&request, "\"version\":\"0.2.0\"", "machine_routes update-current request version");
    assert_contains(&request, "\"mode\":\"force\"", "machine_routes update-current request mode");
    machine_routes_answer_update(
        &mut ws,
        &mut transport,
        &request,
        ",\"ok\":true,\"state\":\"up-to-date\",\"runningProcesses\":1,\"activeForwards\":0",
        "update-current answer",
    );
    let (status, body) = pending.join().expect("machine_routes update-current thread");
    assert_eq!(status, 200, "machine_routes update-current body: {body}");
    assert_contains(&body, "\"version\":\"0.2.0\"", "machine_routes update-current version");
    assert_contains(&body, "\"state\":\"up-to-date\"", "machine_routes update-current state");
    assert_contains(&body, "\"runningProcesses\":1", "machine_routes update-current runningProcesses");
    assert_contains(&body, "\"activeForwards\":0", "machine_routes update-current activeForwards");

    // Invalid version: 400 InvalidRequestError{kind:"invalid_version",
    // field:"version"} (upstream :343-345; matches Rust).
    let (status, body) = http_request_auth(
        "POST",
        server.port,
        "/api/experimental/machine/gpu/update",
        Some("{\"version\":\"latest\"}"),
        Some(AUTH),
    );
    assert_eq!(status, 400, "machine_routes update invalid version body: {body}");
    assert_contains(&body, "\"InvalidRequestError\"", "machine_routes update invalid version tag");
    assert_contains(&body, "\"kind\":\"invalid_version\"", "machine_routes update invalid version kind");
    assert_contains(&body, "\"field\":\"version\"", "machine_routes update invalid version field");
}

/// Worker-refusal and failure mapping — upstream
/// `machine-routes.test.ts`: a worker answering its update with
/// `{ok:false, reason:"not-found", message:"no release 9.9.9"}` maps to
/// 409 ConflictError{resource:"gpu", message:"gpu's worker did not
/// update: no release 9.9.9"} (`:329-331`, driver.ts:990-997); a pre-0.2.0
/// worker (hello without `version`) fails 409 with "worker predates
/// remote updates" WITHOUT dropping its link (`:333-341`,
/// driver.ts:970-977); an unknown name is 404 MachineNotFoundError and a
/// never-joined machine is the offline 503 (`:357-364`).
/// Rust dispatches over the link: the worker refusal maps to the
/// 409, the legacy worker to the predates 409 (link kept, still
/// `online` in the list). The unknown-name 404 and never-joined
/// 503 match upstream.
#[test]
fn machine_routes_update_worker_refusal_legs() {
    let server = start_server_with_password("secret");
    write_dir_config(&server, "{\"experimental\":{\"machines\":true}}");
    let reach = "[{\"type\":\"url\",\"url\":\"wss://example.com/api/experimental/machine/link\"}]";

    let (_j, gpu_home, gpu_secret, _b, _jj) = machine_routes_add(&server, "gpu", reach);
    let (_j, legacy_home, legacy_secret, _b, _jj) = machine_routes_add(&server, "legacy", reach);
    // Added and never joined, so it has no connection (upstream :221-222).
    let _laptop = machine_routes_add(&server, "laptop", reach);

    let (mut gpu_ws, mut gpu_transport) =
        machine_routes_handshake(server.port, &gpu_home, gpu_secret, [11u8; 32], "gpu", "worker-refusal gpu");
    machine_routes_send_frames(&mut gpu_ws, &mut gpu_transport, MACHINE_ROUTES_HELLO_V2);
    machine_routes_ping_echo(&mut gpu_ws, &mut gpu_transport, "worker-refusal gpu");
    let (mut legacy_ws, mut legacy_transport) = machine_routes_handshake(
        server.port,
        &legacy_home,
        legacy_secret,
        [12u8; 32],
        "legacy",
        "worker-refusal legacy",
    );
    machine_routes_send_frames(&mut legacy_ws, &mut legacy_transport, MACHINE_ROUTES_HELLO_LEGACY);
    machine_routes_ping_echo(&mut legacy_ws, &mut legacy_transport, "worker-refusal legacy");

    // Worker refusal (9.9.9): the home sends the update frame; the
    // worker answers {ok:false, reason:"not-found", message:"no
    // release 9.9.9"} -> 409 ConflictError{resource:"gpu", message:
    // "gpu's worker did not update: no release 9.9.9"} (:329-331).
    let pending = machine_routes_update_async(server.port, "gpu", "{\"version\":\"9.9.9\"}");
    let request = machine_routes_recv_update_req(&mut gpu_ws, &mut gpu_transport, "worker-refusal request");
    assert_contains(&request, "\"version\":\"9.9.9\"", "machine_routes worker-refusal request version");
    machine_routes_answer_update(
        &mut gpu_ws,
        &mut gpu_transport,
        &request,
        ",\"ok\":false,\"reason\":\"not-found\",\"message\":\"no release 9.9.9\"",
        "worker-refusal answer",
    );
    let (status, body) = pending.join().expect("machine_routes worker-refusal thread");
    assert_eq!(status, 409, "machine_routes worker-refusal body: {body}");
    assert_contains(&body, "\"ConflictError\"", "machine_routes worker-refusal tag");
    assert_contains(&body, "\"resource\":\"gpu\"", "machine_routes worker-refusal resource");
    assert_contains(
        &body,
        "gpu's worker did not update: no release 9.9.9",
        "machine_routes worker-refusal message",
    );

    // Legacy worker (no hello version): 409 "worker predates remote
    // updates" without sending anything, and the link is kept.
    let (status, body) = http_request_auth(
        "POST",
        server.port,
        "/api/experimental/machine/legacy/update",
        Some("{}"),
        Some(AUTH),
    );
    assert_eq!(status, 409, "machine_routes legacy-update body: {body}");
    assert_contains(&body, "\"ConflictError\"", "machine_routes legacy-update tag");
    assert_contains(&body, "\"resource\":\"legacy\"", "machine_routes legacy-update resource");
    assert_contains(&body, "worker predates remote updates", "machine_routes legacy-update message");
    machine_routes_no_frame(&mut legacy_ws, "legacy-update: predates refusal sends no frame");
    // The refusal must not drop the legacy link: ping still echoes,
    // and the list still reads `online` (no version overlay).
    machine_routes_ping_echo(&mut legacy_ws, &mut legacy_transport, "worker-refusal legacy after update");
    let list = machine_routes_list(&server);
    assert_contains(
        &list,
        "\"id\":\"legacy\",\"status\":{\"arch\":\"x64\",\"connection\":{\"type\":\"websocket\"},\"os\":\"linux\",\"type\":\"online\"}",
        "machine_routes legacy online status",
    );

    // Never-joined machine: offline 503 (upstream :357-360; matches Rust).
    let (status, body) = http_request_auth(
        "POST",
        server.port,
        "/api/experimental/machine/laptop/update",
        Some("{\"version\":\"0.3.0\"}"),
        Some(AUTH),
    );
    assert_eq!(status, 503, "machine_routes laptop offline update body: {body}");
    assert_contains(&body, "\"service\":\"laptop\"", "machine_routes laptop offline update service");
    assert_contains(&body, "laptop is offline", "machine_routes laptop offline update message");

    // Unknown machine: 404 MachineNotFoundError (upstream :362-364; matches).
    let (status, body) = http_request_auth(
        "POST",
        server.port,
        "/api/experimental/machine/unknown/update",
        Some("{}"),
        Some(AUTH),
    );
    assert_eq!(status, 404, "machine_routes unknown update body: {body}");
    assert_contains(&body, "\"MachineNotFoundError\"", "machine_routes unknown update tag");
    assert_contains(&body, "\"machine\":\"unknown\"", "machine_routes unknown update machine field");
}

/// DELETE with a live socket — upstream `machine-routes.test.ts` removes
/// the machine (`:196-207`): list excludes it, a second remove (or any
/// unknown name) is 404 MachineNotFoundError{machine}. Removal also ends
/// the machine and its live link at once (core `Machines.remove`:
/// "Forgets the machine and ends it", machines.ts:125-128; the socket
/// close is pinned in machine-link.test.ts T12), and the spent invite no
/// longer admits a fresh dial.
/// Rust ends the admitted socket with the removal (bare 1008);
/// the 204/list-exclusion, second-remove 404, and refused re-dial
/// with the deleted invite all match upstream.
#[test]
fn machine_routes_delete_with_live_socket() {
    let server = start_server_with_password("secret");
    write_dir_config(&server, "{\"experimental\":{\"machines\":true}}");

    let (_join, home, secret, _b, _j) = machine_routes_add(
        &server,
        "gpu",
        "[{\"type\":\"url\",\"url\":\"wss://example.com/api/experimental/machine/link\"}]",
    );
    let (mut ws, mut transport) = machine_routes_handshake(server.port, &home, secret, [13u8; 32], "gpu", "delete-live");
    machine_routes_send_frames(&mut ws, &mut transport, MACHINE_ROUTES_HELLO_V2);
    machine_routes_ping_echo(&mut ws, &mut transport, "delete-live");

    // Remove answers 204 and the list excludes the machine (upstream match).
    let (status, body) = http_request_auth("DELETE", server.port, "/api/experimental/machine/gpu", None, Some(AUTH));
    assert_eq!(status, 204, "machine_routes delete-live remove body: {body}");
    let list = machine_routes_list(&server);
    assert!(
        !list.contains("\"id\":\"gpu\""),
        "machine_routes delete-live list must exclude gpu: {list}"
    );

    // The live socket is ended by the removal: bare 1008 close, no
    // reason (upstream T12), and no further traffic.
    let close = ws
        .recv_frame()
        .expect("machine_routes delete-live: expected a close frame after DELETE");
    assert_eq!(close, (8, vec![0x03, 0xF0]), "machine_routes delete-live close must be bare 1008");
    assert!(
        ws.recv_frame().is_none(),
        "machine_routes delete-live: socket must stay ended (no more echo)"
    );

    // Second remove: 404 naming the machine (upstream :199-207; matches).
    let (status, body) = http_request_auth("DELETE", server.port, "/api/experimental/machine/gpu", None, Some(AUTH));
    assert_eq!(status, 404, "machine_routes delete-live second remove body: {body}");
    assert_contains(&body, "\"MachineNotFoundError\"", "machine_routes delete-live second remove tag");
    assert_contains(
        &body,
        "\"machine\":\"gpu\"",
        "machine_routes delete-live second remove machine field",
    );

    // Re-dial with the deleted machine's invite secret: refused with the
    // bare 1008 close and no application frame (matches upstream — the
    // invite snapshot is taken from the live store at upgrade time).
    let (mut ws2, _initiator2) = machine_link_bb_dial(server.port, &home, [14u8; 32], 1, secret, "delete-live redial");
    ws2.expect_silent_close_1008("delete-live redial after remove");
}

/// List overlay fields and join payload — upstream
/// `machine-routes.test.ts`: invalid name `local` is 400
/// InvalidRequestError{kind:"invalid_name", field:"name"} creating
/// nothing (`:111-119`); a reach URL pushing the join past Join.MAX_LENGTH
/// (4096) is 400 {kind:"join_too_long", field:"reach"} creating nothing
/// (`:121-129`); a valid add returns `{name, join, expires, reach}` whose
/// `expires` equals the decoded join's and whose reach is the supplied
/// URLs plus the bound endpoint's entry (`:131-138`); the freshly added
/// machine lists exactly `{id, status:{type:"unpaired"}}` (`:139-141`).
/// PINNED DIVERGENCE (structural): no `{type:"iroh"}` reach append — the
/// home Iroh endpoint binding is the (a)-structural `Iroh.Testing`
/// sub-leg (see section header); Rust echoes the supplied reach verbatim
/// in both the invite and the decoded join. The error kinds, expiry
/// agreement, join wire (`v`/`home`/`secret`/`expires`/`reach`, join.ts)
/// and the exact unpaired list entry all match upstream.
#[test]
fn machine_routes_list_overlay_and_join_fields() {
    let server = start_server_with_password("secret");
    write_dir_config(&server, "{\"experimental\":{\"machines\":true}}");
    let reach = "[{\"type\":\"url\",\"url\":\"wss://example.com/api/experimental/machine/link\"},{\"type\":\"url\",\"url\":\"ws://127.0.0.1:4096\"}]";

    // Invalid name: 400 invalid_name/name, nothing created (upstream match).
    let (status, body) = http_request_auth(
        "POST",
        server.port,
        "/api/experimental/machine",
        Some(&format!("{{\"name\":\"local\",\"reach\":{reach}}}")),
        Some(AUTH),
    );
    assert_eq!(status, 400, "machine_routes invalid name body: {body}");
    assert_contains(&body, "\"InvalidRequestError\"", "machine_routes invalid name tag");
    assert_contains(&body, "\"kind\":\"invalid_name\"", "machine_routes invalid name kind");
    assert_contains(&body, "\"field\":\"name\"", "machine_routes invalid name field");
    let list = machine_routes_list(&server);
    assert_contains(&list, "\"data\":[]", "machine_routes invalid name created nothing");

    // Oversized reach: 400 join_too_long/reach, nothing created (upstream match).
    let long_url = format!("wss://example.com/{}", "a".repeat(4_000));
    let (status, body) = http_request_auth(
        "POST",
        server.port,
        "/api/experimental/machine",
        Some(&format!(
            "{{\"name\":\"toolong1\",\"reach\":[{{\"type\":\"url\",\"url\":\"{long_url}\"}}]}}"
        )),
        Some(AUTH),
    );
    assert_eq!(status, 400, "machine_routes join too long body: {body}");
    assert_contains(&body, "\"InvalidRequestError\"", "machine_routes join too long tag");
    assert_contains(&body, "\"kind\":\"join_too_long\"", "machine_routes join too long kind");
    assert_contains(&body, "\"field\":\"reach\"", "machine_routes join too long field");
    let list = machine_routes_list(&server);
    assert!(!list.contains("toolong1"), "machine_routes join too long created nothing: {list}");

    // Valid add: name/expires/reach in the invite, expires agrees with
    // the decoded join, and the join wire carries v/home/secret/expires.
    let (join, _home, _secret, body, join_json) = machine_routes_add(&server, "gpu", reach);
    assert_eq!(
        json_string_after(&body, "\"name\":\""),
        "gpu",
        "machine_routes join fields name: {body}"
    );
    assert_eq!(
        json_i64_after(&body, "\"expires\":"),
        json_i64_after(&join_json, "\"expires\":"),
        "machine_routes join fields: invite expires must equal decoded join expires"
    );
    assert_contains(&join_json, "\"v\":1", "machine_routes join wire version");
    assert!(join.starts_with("ocjoin_"), "machine_routes join prefix: {join}");
    // Reach echo: supplied URLs verbatim plus the appended
    // `{"type":"iroh"}` entry (home endpoint binds in the test env;
    // upstream `handlers/machine.ts:686`). The exact-token check is
    // safe: the base64url join/secret alphabet contains no quotes.
    assert_contains(
        &body,
        "\"url\":\"wss://example.com/api/experimental/machine/link\"",
        "machine_routes invite reach url 1",
    );
    assert_contains(&body, "\"url\":\"ws://127.0.0.1:4096\"", "machine_routes invite reach url 2");
    assert_contains(&body, "\"type\":\"iroh\"", "machine_routes invite reach has appended iroh entry");
    assert_contains(
        &join_json,
        "\"type\":\"iroh\"",
        "machine_routes decoded join reach has appended iroh entry",
    );

    // Fresh list entry: exactly the unpaired status, no overlay fields
    // (os/arch/version/connection) before any hello (upstream :139-141).
    let list = machine_routes_list(&server);
    assert_contains(
        &list,
        "\"data\":[{\"id\":\"gpu\",\"status\":{\"type\":\"unpaired\"}}]",
        "machine_routes fresh list entry exact",
    );
    assert!(
        !list.contains("\"connection\""),
        "machine_routes fresh list has no connection overlay: {list}"
    );
    assert!(!list.contains("\"os\":"), "machine_routes fresh list has no os overlay: {list}");
}

// ---------------------------------------------------------------------------
// Round42 F-leg black-box pins (docs/r42-worker-protocol.md §4.5.2):
// the fake worker (snow initiator, same helpers as the update legs
// above) answers home-initiated `fs` requests over the live link, and
// the existing ticket-gated HTTP file read/list routes serve worker
// bytes/listings with the §1.5 error mapping. Offline/unbound keep
// the local-alias behavior (pinned by route CRUD legs elsewhere).
// ---------------------------------------------------------------------------

/// Fire a machine file GET on a background thread (the test thread
/// then plays the worker: receive the `fs` frame, reply, join).
fn machine_routes_file_async(port: u16, path: &str) -> std::thread::JoinHandle<(u16, String)> {
    let path = path.to_owned();
    std::thread::spawn(move || http_request_auth("GET", port, &path, None, Some(AUTH)))
}

/// Receive the home's `fs` request frame and return its raw JSON text.
fn machine_routes_recv_fs_req(ws: &mut MachineLinkBbWs, transport: &mut snow::TransportState, label: &str, call: &str) -> String {
    let frame = machine_routes_recv_frames(ws, transport, label);
    let text = String::from_utf8_lossy(&frame).into_owned();
    assert_contains(&text, "\"type\":\"fs\"", "machine_routes fs request type");
    assert_contains(&text, &format!("\"call\":\"{call}\""), "machine_routes fs request call");
    text
}

/// Answer the pending `fs` request: `extra_fields` carries the rest
/// of the reply envelope after `req` (e.g. `,"ok":true,"result":...`).
fn machine_routes_answer_fs(ws: &mut MachineLinkBbWs, transport: &mut snow::TransportState, request_text: &str, extra_fields: &str) {
    let req = json_i64_after(request_text, "\"req\":");
    let reply = format!("{{\"type\":\"fs\",\"req\":{req}{extra_fields}}}");
    machine_routes_send_frames(ws, transport, reply.as_bytes());
}

/// Worker-served file read/list end to end: the home sends
/// `{type:"fs", req, call:"read"|"list", path}` over the link, the
/// worker's reply serves the HTTP response, and §1.5 errors map to
/// the existing HTTP shapes (404 FileNotFoundError for
/// not_found/wrong_kind refusals, 403 for permission causes, 409
/// otherwise). `fs` replies and process replies (`started` et al.)
/// are consumed by the driver, never echoed.
#[test]
fn machine_routes_file_via_worker_leg() {
    let server = start_server_with_password("secret");
    write_dir_config(&server, "{\"experimental\":{\"machines\":true}}");

    let (_j, home, secret, _b, _jj) = machine_routes_add(
        &server,
        "gpu",
        "[{\"type\":\"url\",\"url\":\"wss://example.com/api/experimental/machine/link\"}]",
    );
    let (mut ws, mut transport) = machine_routes_handshake(server.port, &home, secret, [21u8; 32], "gpu", "file-via-worker");
    machine_routes_send_frames(&mut ws, &mut transport, MACHINE_ROUTES_HELLO_V2);
    machine_routes_ping_echo(&mut ws, &mut transport, "file-via-worker");

    // Spawn leg landed: `started` is consumed by the driver (no
    // tracked process `p1` here, so it is dropped), never echoed.
    let started = br#"{"type":"started","id":"p1","pid":1000}"#;
    machine_routes_send_frames(&mut ws, &mut transport, started);
    machine_routes_no_frame(&mut ws, "file-via-worker: started consumed, not echoed");

    // --- read: one-byte probe then the worker bytes served over HTTP ---
    let pending = machine_routes_file_async(server.port, "/api/experimental/machine/file/read?path=gpu:/note");
    let probe = machine_routes_recv_fs_req(&mut ws, &mut transport, "file read probe request", "read");
    assert_contains(&probe, "\"path\":\"/note\"", "machine_routes file read probe path");
    assert_contains(&probe, "\"range\":{", "machine_routes file read probe range");
    assert_contains(&probe, "\"length\":1", "machine_routes file read probe range length");
    assert_contains(&probe, "\"offset\":0", "machine_routes file read probe range offset");
    machine_routes_answer_fs(
        &mut ws,
        &mut transport,
        &probe,
        ",\"ok\":true,\"result\":{\"info\":{\"type\":\"file\",\"size\":5,\"mtimeMs\":1700000000000},\"bytes\":\"aA==\"}",
    );
    let request = machine_routes_recv_fs_req(&mut ws, &mut transport, "file read request", "read");
    assert_contains(&request, "\"path\":\"/note\"", "machine_routes file read path");
    assert_contains(&request, "\"range\":{", "machine_routes file read range");
    assert_contains(&request, "\"length\":5", "machine_routes file read range length");
    assert_contains(&request, "\"offset\":0", "machine_routes file read range offset");
    machine_routes_answer_fs(
        &mut ws,
        &mut transport,
        &request,
        ",\"ok\":true,\"result\":{\"info\":{\"type\":\"file\",\"size\":5,\"mtimeMs\":1700000000000},\"bytes\":\"aGVsbG8=\"}",
    );
    let (status, body) = pending.join().expect("machine_routes file read thread");
    assert_eq!(status, 200, "machine_routes file read via worker body: {body}");
    assert_eq!(body, "hello", "machine_routes file read serves worker bytes verbatim");
    // The fs reply itself is consumed by the driver, never echoed.
    machine_routes_no_frame(&mut ws, "file read: fs reply not echoed");

    // --- list: worker entries, dirs first, symlink probed to its target type ---
    let pending = machine_routes_file_async(server.port, "/api/experimental/machine/file/list?path=gpu:/dir");
    let request = machine_routes_recv_fs_req(&mut ws, &mut transport, "file list request", "list");
    assert_contains(&request, "\"path\":\"/dir\"", "machine_routes file list path");
    machine_routes_answer_fs(
        &mut ws,
        &mut transport,
        &request,
        ",\"ok\":true,\"result\":[{\"name\":\"b.txt\",\"type\":\"file\"},{\"name\":\"sub\",\"type\":\"directory\"},{\"name\":\"link\",\"type\":\"symlink\"}]",
    );
    let probe = machine_routes_recv_fs_req(&mut ws, &mut transport, "file list symlink probe", "read");
    assert_contains(&probe, "\"path\":\"/dir/link\"", "machine_routes file list symlink probe path");
    assert_contains(&probe, "\"range\":{", "machine_routes file list symlink probe range");
    assert_contains(&probe, "\"length\":0", "machine_routes file list symlink probe range length");
    assert_contains(&probe, "\"offset\":0", "machine_routes file list symlink probe range offset");
    machine_routes_answer_fs(
        &mut ws,
        &mut transport,
        &probe,
        ",\"ok\":true,\"result\":{\"info\":{\"type\":\"file\",\"size\":3,\"mtimeMs\":1700000000000},\"bytes\":\"\"}",
    );
    let (status, body) = pending.join().expect("machine_routes file list thread");
    assert_eq!(status, 200, "machine_routes file list via worker body: {body}");
    assert_contains(&body, "\"path\":\"gpu:/dir/sub\"", "machine_routes file list dir path");
    assert_contains(&body, "\"path\":\"gpu:/dir/b.txt\"", "machine_routes file list file path");
    assert_contains(
        &body,
        "{\"path\":\"gpu:/dir/link\",\"type\":\"file\"}",
        "machine_routes file list resolves a symlink to its target type",
    );
    let dir_at = body.find("gpu:/dir/sub").expect("dir entry present");
    let file_at = body.find("gpu:/dir/b.txt").expect("file entry present");
    assert!(dir_at < file_at, "machine_routes file list sorts directories first: {body}");

    // --- error mapping legs (one round trip each) ---
    // read not_found -> 404 FileNotFoundError "File not found: {text}".
    let pending = machine_routes_file_async(server.port, "/api/experimental/machine/file/read?path=gpu:/missing");
    let request = machine_routes_recv_fs_req(&mut ws, &mut transport, "file read not_found request", "read");
    machine_routes_answer_fs(
        &mut ws,
        &mut transport,
        &request,
        ",\"ok\":false,\"error\":{\"kind\":\"not_found\",\"message\":\"no such file\"}",
    );
    let (status, body) = pending.join().expect("machine_routes file read not_found thread");
    assert_eq!(status, 404, "machine_routes file read not_found body: {body}");
    assert_contains(&body, "\"FileNotFoundError\"", "machine_routes file read not_found tag");
    assert_contains(&body, "File not found: gpu:/missing", "machine_routes file read not_found message");

    // read wrong_kind -> 404 too (allowsRefusal for read).
    let pending = machine_routes_file_async(server.port, "/api/experimental/machine/file/read?path=gpu:/dir");
    let request = machine_routes_recv_fs_req(&mut ws, &mut transport, "file read wrong_kind request", "read");
    machine_routes_answer_fs(
        &mut ws,
        &mut transport,
        &request,
        ",\"ok\":false,\"error\":{\"kind\":\"wrong_kind\",\"message\":\"is a directory\",\"actual\":\"directory\"}",
    );
    let (status, body) = pending.join().expect("machine_routes file read wrong_kind thread");
    assert_eq!(status, 404, "machine_routes file read wrong_kind body: {body}");
    assert_contains(&body, "\"FileNotFoundError\"", "machine_routes file read wrong_kind tag");

    // read failed+EACCES -> 403 ForbiddenError "{machine} could not serve {text}: {cause}".
    let pending = machine_routes_file_async(server.port, "/api/experimental/machine/file/read?path=gpu:/secret");
    let request = machine_routes_recv_fs_req(&mut ws, &mut transport, "file read eacces request", "read");
    machine_routes_answer_fs(
        &mut ws,
        &mut transport,
        &request,
        ",\"ok\":false,\"error\":{\"kind\":\"failed\",\"message\":\"EACCES: permission denied\"}",
    );
    let (status, body) = pending.join().expect("machine_routes file read eacces thread");
    assert_eq!(status, 403, "machine_routes file read eacces body: {body}");
    assert_contains(&body, "\"ForbiddenError\"", "machine_routes file read eacces tag");
    assert_contains(
        &body,
        "gpu could not serve gpu:/secret: EACCES: permission denied",
        "machine_routes file read eacces message",
    );

    // read failed (other) -> 409 ConflictError{resource:text}.
    let pending = machine_routes_file_async(server.port, "/api/experimental/machine/file/read?path=gpu:/weird");
    let request = machine_routes_recv_fs_req(&mut ws, &mut transport, "file read failed request", "read");
    machine_routes_answer_fs(
        &mut ws,
        &mut transport,
        &request,
        ",\"ok\":false,\"error\":{\"kind\":\"failed\",\"message\":\"disk exploded\"}",
    );
    let (status, body) = pending.join().expect("machine_routes file read failed thread");
    assert_eq!(status, 409, "machine_routes file read failed body: {body}");
    assert_contains(&body, "\"ConflictError\"", "machine_routes file read failed tag");
    assert_contains(&body, "\"resource\":\"gpu:/weird\"", "machine_routes file read failed resource");

    // list not_found -> 404 "Directory not found: {text}".
    let pending = machine_routes_file_async(server.port, "/api/experimental/machine/file/list?path=gpu:/missing");
    let request = machine_routes_recv_fs_req(&mut ws, &mut transport, "file list not_found request", "list");
    machine_routes_answer_fs(
        &mut ws,
        &mut transport,
        &request,
        ",\"ok\":false,\"error\":{\"kind\":\"not_found\",\"message\":\"no such directory\"}",
    );
    let (status, body) = pending.join().expect("machine_routes file list not_found thread");
    assert_eq!(status, 404, "machine_routes file list not_found body: {body}");
    assert_contains(&body, "\"FileNotFoundError\"", "machine_routes file list not_found tag");
    assert_contains(
        &body,
        "Directory not found: gpu:/missing",
        "machine_routes file list not_found message",
    );
}

/// Worker disconnects mid-call: the in-flight HTTP read fails with
/// the transient/offline mapping (503 `ServiceUnavailableError`)
/// instead of hanging (driver `lose` -> `Unknown` -> transient).
/// Bounded wait: the test fails if no response lands within 10 s.
#[test]
fn machine_routes_file_read_worker_disconnect_mid_call() {
    let server = start_server_with_password("secret");
    write_dir_config(&server, "{\"experimental\":{\"machines\":true}}");

    let (_j, home, secret, _b, _jj) = machine_routes_add(
        &server,
        "gpu",
        "[{\"type\":\"url\",\"url\":\"wss://example.com/api/experimental/machine/link\"}]",
    );
    let (mut ws, mut transport) = machine_routes_handshake(server.port, &home, secret, [22u8; 32], "gpu", "file-disconnect");
    machine_routes_send_frames(&mut ws, &mut transport, MACHINE_ROUTES_HELLO_V2);
    machine_routes_ping_echo(&mut ws, &mut transport, "file-disconnect");

    let (tx, rx) = std::sync::mpsc::channel::<(u16, String)>();
    let port = server.port;
    std::thread::spawn(move || {
        let result = http_request_auth("GET", port, "/api/experimental/machine/file/read?path=gpu:/note", None, Some(AUTH));
        let _ = tx.send(result);
    });

    // The fs request is in flight at the worker when the link dies.
    let _request = machine_routes_recv_fs_req(&mut ws, &mut transport, "file disconnect request", "read");
    drop(ws);
    drop(transport);

    let (status, body) = rx
        .recv_timeout(Duration::from_secs(10))
        .unwrap_or_else(|err| panic!("machine_routes file disconnect: HTTP read hung past 10s ({err})"));
    assert_eq!(status, 503, "machine_routes file disconnect body: {body}");
    assert_contains(&body, "\"ServiceUnavailableError\"", "machine_routes file disconnect tag");
    assert_contains(&body, "machine gpu is offline", "machine_routes file disconnect message");
}

/// Round47 residual from `docs/r47-waivers-final.md` §1.4.5:
/// `machine-routes.test.ts` "refuses Windows network shares and
/// device paths with 400 before asking the machine" (leg `:368`,
/// first assert `:427`). A paired win32 machine is online; all nine
/// upstream share/device paths × read/list answer 400
/// `InvalidRequestError{field:"path"}` (the first with the
/// WindowsShareNotAllowed message), and no `fs` frame ever reaches
/// the worker. A drive-absolute rest on the same machine still
/// reaches the worker verbatim (positive control).
#[test]
fn machine_routes_windows_share_refused_before_asking() {
    let server = start_server_with_password("secret");
    write_dir_config(&server, "{\"experimental\":{\"machines\":true}}");

    let (_j, home, secret, _b, _jj) = machine_routes_add(
        &server,
        "win",
        "[{\"type\":\"url\",\"url\":\"wss://example.com/api/experimental/machine/link\"}]",
    );
    let (mut ws, mut transport) = machine_routes_handshake(server.port, &home, secret, [23u8; 32], "win", "file-winshare");
    const WIN32_HELLO: &[u8] = br#"{"type":"hello","protocol":3,"os":"win32","arch":"x64","home":"C:\\Users\\worker","instance":"11111111-2222-4333-8444-555555555555","processes":[],"version":"0.2.0"}"#;
    machine_routes_send_frames(&mut ws, &mut transport, WIN32_HELLO);
    machine_routes_ping_echo(&mut ws, &mut transport, "file-winshare");

    // Query-value encoding: keep the readable set verbatim, %XX the
    // rest (backslashes and the `?` in `//?/…` must not reach the
    // request line raw).
    fn enc(s: &str) -> String {
        let mut out = String::new();
        for b in s.bytes() {
            if b.is_ascii_alphanumeric() || matches!(b, b':' | b'/' | b'.' | b'-' | b'_') {
                out.push(b as char);
            } else {
                out.push_str(&format!("%{b:02X}"));
            }
        }
        out
    }

    // The exact upstream path table (`machine-routes.test.ts`):
    // network shares, mixed separators, and the `\\?\` / `\\.\`
    // device forms of both UNC and drive paths.
    let paths = [
        r"win:\\attacker\share\a.png",
        r"win:/\attacker\share\a.png",
        r"win:\/attacker/share/a.png",
        "win://attacker/share/a.png",
        r"win:\\?\UNC\attacker\share\a.png",
        r"win:\\?\C:\a.png",
        r"win:\\.\C:\a.png",
        "win://./C:/a.png",
        "win://?/C:/a.png",
    ];
    let mut first_body = String::new();
    for path in paths {
        for action in ["read", "list"] {
            let url = format!("/api/experimental/machine/file/{action}?path={}", enc(path));
            let (status, body) = http_request_auth("GET", server.port, &url, None, Some(AUTH));
            assert_eq!(status, 400, "machine_routes winshare {action} {path} body: {body}");
            assert_contains(&body, "\"InvalidRequestError\"", "machine_routes winshare tag");
            assert_contains(&body, "\"field\":\"path\"", "machine_routes winshare field");
            if first_body.is_empty() {
                first_body = body;
            }
        }
    }
    assert_contains(
        &first_body,
        "Windows network shares and device paths are not read",
        "machine_routes winshare first message",
    );
    // Upstream `asked.filter(type === "fs")` is empty: the refusals
    // above never produced a worker frame.
    machine_routes_no_frame(&mut ws, "file-winshare: share paths never asked");

    // Positive control: a drive-absolute rest reaches the same
    // worker verbatim (probe then full read) and its reply serves the HTTP read.
    let pending = machine_routes_file_async(
        server.port,
        &format!("/api/experimental/machine/file/read?path={}", enc(r"win:C:\a.png")),
    );
    let probe = machine_routes_recv_fs_req(&mut ws, &mut transport, "file winshare drive probe", "read");
    assert_contains(&probe, r#""path":"C:\\a.png""#, "machine_routes winshare drive probe path verbatim");
    assert_contains(&probe, "\"range\":{", "machine_routes winshare probe range");
    assert_contains(&probe, "\"length\":1", "machine_routes winshare probe range length");
    machine_routes_answer_fs(
        &mut ws,
        &mut transport,
        &probe,
        ",\"ok\":true,\"result\":{\"info\":{\"type\":\"file\",\"size\":2,\"mtimeMs\":1700000000000},\"bytes\":\"aGk=\"}",
    );
    let request = machine_routes_recv_fs_req(&mut ws, &mut transport, "file winshare drive request", "read");
    assert_contains(&request, r#""path":"C:\\a.png""#, "machine_routes winshare drive path verbatim");
    assert_contains(&request, "\"range\":{", "machine_routes winshare drive range");
    assert_contains(&request, "\"length\":2", "machine_routes winshare drive range length");
    machine_routes_answer_fs(
        &mut ws,
        &mut transport,
        &request,
        ",\"ok\":true,\"result\":{\"info\":{\"type\":\"file\",\"size\":2,\"mtimeMs\":1700000000000},\"bytes\":\"aGk=\"}",
    );
    let (status, body) = pending.join().expect("machine_routes winshare drive thread");
    assert_eq!(status, 200, "machine_routes winshare drive body: {body}");
    assert_eq!(body, "hi", "machine_routes winshare drive serves worker bytes");
}

// ---------------------------------------------------------------------------
// Round43 shell-over-worker legs (docs/r43-shell-trigger.md §3, option B):
// `POST /api/shell` with a `machine:<name>:/abs` cwd spawns
// `[hello.shell, "-c", command]` on the fake worker (streamed `start`,
// no `outputFile`), awaits `started`, streams `output{}` chunks into
// the record, and settles on `exit`. Offline/unknown machines keep the
// pinned 503s and never spawn locally.
// ---------------------------------------------------------------------------

const SHELL_MACHINE_HELLO: &[u8] = br#"{"type":"hello","protocol":3,"os":"linux","arch":"x64","home":"/home/worker","shell":"/bin/sh","instance":"11111111-2222-4333-8444-555555555555","processes":[],"version":"0.2.0"}"#;

/// Fire a shell create over HTTP on a background thread (the test
/// thread then plays the worker: receive `start`, reply `started`).
fn shell_create_async(port: u16, body: &str) -> std::thread::JoinHandle<(u16, String)> {
    let body = body.to_owned();
    std::thread::spawn(move || http_request_auth("POST", port, "/api/shell", Some(&body), Some(AUTH)))
}

/// Scan SSE events until one carries `type` (bounded; unrelated
/// events are skipped). Returns the matching payload.
fn shell_sse_wait(sse: &mut SseClient, ty: &str) -> String {
    let marker = format!("\"type\":\"{ty}\"");
    for _ in 0..40 {
        let event = sse.next_event();
        if event.contains(&marker) {
            return event;
        }
    }
    panic!("shell SSE: no {ty} event within 40 events");
}

/// Poll `GET /api/shell/{id}` until the body contains `needle`.
fn shell_poll_until(port: u16, id: &str, needle: &str) -> String {
    let path = format!("/api/shell/{id}");
    let mut body = String::new();
    for _ in 0..50 {
        let (status, b) = http_request_auth("GET", port, &path, None, Some(AUTH));
        assert_eq!(status, 200, "shell poll GET {path} body: {b}");
        body = b;
        if body.contains(needle) {
            return body;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("shell poll: {path} never contained {needle:?}: {body}");
}

#[test]
fn machine_routes_shell_via_worker_leg() {
    let server = start_server_with_password("secret");
    write_dir_config(&server, "{\"experimental\":{\"machines\":true}}");

    let mut sse = SseClient::connect(server.port, "/api/event", Some(AUTH));
    assert_eq!(sse.status(), 200, "machine shell SSE status");

    let (_j, home, secret, _b, _jj) = machine_routes_add(
        &server,
        "shellbox",
        "[{\"type\":\"url\",\"url\":\"wss://example.com/api/experimental/machine/link\"}]",
    );
    let (mut ws, mut transport) = machine_routes_handshake(server.port, &home, secret, [31u8; 32], "shellbox", "shell-via-worker");
    machine_routes_send_frames(&mut ws, &mut transport, SHELL_MACHINE_HELLO);
    machine_routes_ping_echo(&mut ws, &mut transport, "shell-via-worker");

    // Create: option-B streamed start, argv from hello shell, no outputFile.
    let pending = shell_create_async(server.port, "{\"command\":\"echo hi\",\"cwd\":\"shellbox:/tmp/work\"}");
    let frame = machine_routes_recv_frames(&mut ws, &mut transport, "shell start frame");
    let start = String::from_utf8_lossy(&frame).into_owned();
    assert_contains(&start, "\"type\":\"start\"", "machine shell start type");
    assert_contains(&start, "\"argv\":[\"/bin/sh\",\"-c\",\"echo hi\"]", "machine shell start argv");
    assert_contains(&start, "\"cwd\":\"/tmp/work\"", "machine shell start cwd");
    assert_contains(&start, "\"stdin\":false", "machine shell start stdin");
    assert_contains(&start, "\"TERM\":\"xterm-256color\"", "machine shell start env term");
    assert_contains(&start, "\"OPENCODE_TERMINAL\":\"1\"", "machine shell start env terminal");
    assert!(
        !start.contains("outputFile"),
        "machine shell start has no outputFile (option B): {start}"
    );
    let proc_id = json_string_after(&start, "\"id\":\"");

    machine_routes_send_frames(
        &mut ws,
        &mut transport,
        format!("{{\"type\":\"started\",\"id\":\"{proc_id}\",\"pid\":4242}}").as_bytes(),
    );
    let (status, body) = pending.join().expect("machine shell create thread");
    assert_eq!(status, 200, "machine shell create body: {body}");
    assert_contains(&body, "\"status\":\"running\"", "machine shell create status");
    assert_contains(&body, "\"shell\":\"/bin/sh\"", "machine shell create shell field");
    assert_contains(&body, "\"pid\":4242", "machine shell create pid");
    assert_contains(&body, "\"cwd\":\"/tmp/work\"", "machine shell create cwd");
    let shell_id = json_id_with_prefix(&body, "sh_");

    let created = shell_sse_wait(&mut sse, "shell.created");
    assert_contains(&created, &shell_id, "machine shell created event id");

    // Merged-stream chunks by offset, then exit 0.
    let out1 = format!(
        "{{\"type\":\"output\",\"id\":\"{proc_id}\",\"offset\":0,\"stream\":\"stdout\",\"data\":\"{}\"}}",
        base64_encode(b"hi\n")
    );
    let out2 = format!(
        "{{\"type\":\"output\",\"id\":\"{proc_id}\",\"offset\":3,\"stream\":\"stderr\",\"data\":\"{}\"}}",
        base64_encode(b"warn\n")
    );
    machine_routes_send_frames(&mut ws, &mut transport, out1.as_bytes());
    machine_routes_send_frames(&mut ws, &mut transport, out2.as_bytes());
    machine_routes_send_frames(
        &mut ws,
        &mut transport,
        format!("{{\"type\":\"exit\",\"id\":\"{proc_id}\",\"bytes\":8,\"code\":0}}").as_bytes(),
    );

    let got = shell_poll_until(server.port, &shell_id, "\"status\":\"exited\"");
    assert_contains(&got, "\"exit\":0", "machine shell exited code");
    assert_contains(&got, "\"pid\":4242", "machine shell get pid");

    let (status, body) = http_request_auth("GET", server.port, &format!("/api/shell/{shell_id}/output"), None, Some(AUTH));
    assert_eq!(status, 200, "machine shell output body: {body}");
    assert_contains(&body, "hi\\nwarn\\n", "machine shell output streamed bytes");
    assert_contains(&body, "\"size\":8", "machine shell output size");
    assert_contains(&body, "\"truncated\":false", "machine shell output truncated");

    let exited = shell_sse_wait(&mut sse, "shell.exited");
    assert_contains(&exited, &shell_id, "machine shell exited event id");
    assert_contains(&exited, "\"status\":\"exited\"", "machine shell exited event status");
}

#[test]
fn machine_shell_offline_create_503() {
    let server = start_server_with_password("secret");
    write_dir_config(&server, "{\"experimental\":{\"machines\":true}}");

    // Registered but never linked: offline wording, service "shell".
    let _added = machine_routes_add(
        &server,
        "shellbox",
        "[{\"type\":\"url\",\"url\":\"wss://example.com/api/experimental/machine/link\"}]",
    );
    let (status, body) = http_request_auth(
        "POST",
        server.port,
        "/api/shell",
        Some("{\"command\":\"echo hi\",\"cwd\":\"shellbox:/tmp/work\"}"),
        Some(AUTH),
    );
    assert_eq!(status, 503, "machine shell offline create body: {body}");
    assert_contains(&body, "\"_tag\":\"ServiceUnavailableError\"", "machine shell offline tag");
    assert_contains(&body, "\"service\":\"shell\"", "machine shell offline service");
    assert_contains(&body, "machine shellbox is offline", "machine shell offline message");

    // Unknown machine: today's pinned message verbatim, no spawn text.
    let (status, body) = http_request_auth(
        "POST",
        server.port,
        "/api/shell",
        Some("{\"command\":\"echo hi\",\"cwd\":\"nopebox:/tmp\"}"),
        Some(AUTH),
    );
    assert_eq!(status, 503, "machine shell unknown create body: {body}");
    assert_contains(
        &body,
        "Working directory does not exist on nopebox: /tmp",
        "machine shell unknown message",
    );
    assert!(!body.contains("failed to spawn"), "machine shell unknown has no spawn text: {body}");

    let (status, body) = http_request_auth("GET", server.port, "/api/shell", None, Some(AUTH));
    assert_eq!(status, 200, "machine shell offline list body: {body}");
    assert_contains(&body, "\"data\":[]", "machine shell offline created no record");
}

#[test]
fn machine_routes_shell_delete_kills_via_worker_leg() {
    let server = start_server_with_password("secret");
    write_dir_config(&server, "{\"experimental\":{\"machines\":true}}");

    let (_j, home, secret, _b, _jj) = machine_routes_add(
        &server,
        "shellbox",
        "[{\"type\":\"url\",\"url\":\"wss://example.com/api/experimental/machine/link\"}]",
    );
    let (mut ws, mut transport) = machine_routes_handshake(server.port, &home, secret, [32u8; 32], "shellbox", "shell-delete");
    machine_routes_send_frames(&mut ws, &mut transport, SHELL_MACHINE_HELLO);
    machine_routes_ping_echo(&mut ws, &mut transport, "shell-delete");

    let pending = shell_create_async(server.port, "{\"command\":\"sleep 60\",\"cwd\":\"shellbox:/tmp/work\"}");
    let frame = machine_routes_recv_frames(&mut ws, &mut transport, "shell delete start frame");
    let start = String::from_utf8_lossy(&frame).into_owned();
    assert_contains(
        &start,
        "\"argv\":[\"/bin/sh\",\"-c\",\"sleep 60\"]",
        "machine shell delete start argv",
    );
    let proc_id = json_string_after(&start, "\"id\":\"");
    machine_routes_send_frames(
        &mut ws,
        &mut transport,
        format!("{{\"type\":\"started\",\"id\":\"{proc_id}\",\"pid\":7777}}").as_bytes(),
    );
    let (status, body) = pending.join().expect("machine shell delete create thread");
    assert_eq!(status, 200, "machine shell delete create body: {body}");
    let shell_id = json_id_with_prefix(&body, "sh_");

    // DELETE kills through the driver (SIGTERM frame to the worker);
    // the worker pid 7777 is never signalled locally.
    let (status, body) = http_request_auth("DELETE", server.port, &format!("/api/shell/{shell_id}"), None, Some(AUTH));
    assert_eq!(status, 204, "machine shell delete body: {body}");
    let frame = machine_routes_recv_frames(&mut ws, &mut transport, "shell delete kill frame");
    let kill = String::from_utf8_lossy(&frame).into_owned();
    assert_contains(&kill, "\"type\":\"kill\"", "machine shell delete kill type");
    assert_contains(&kill, &format!("\"id\":\"{proc_id}\""), "machine shell delete kill proc id");
    assert_contains(&kill, "\"signal\":\"SIGTERM\"", "machine shell delete kill signal");

    let (status, body) = http_request_auth("GET", server.port, &format!("/api/shell/{shell_id}"), None, Some(AUTH));
    assert_eq!(status, 404, "machine shell delete get body: {body}");
    assert_contains(&body, "\"ShellNotFoundError\"", "machine shell delete get tag");
    let (status, body) = http_request_auth("GET", server.port, "/api/shell", None, Some(AUTH));
    assert_eq!(status, 200, "machine shell delete list body: {body}");
    assert_contains(&body, "\"data\":[]", "machine shell delete record gone");
}

// ---------------------------------------------------------------------------
// Round44 iroh-probe blocker 1 legs: `POST
// /api/experimental/machine/file/write` — the Rust-only HTTP bridge
// for the worker `files.write` surface (upstream has no HTTP write
// route; `handlers/machine.ts` serves ticket/read/list only). The
// snow fake worker answers `fs` write frames; §1.5 mapping mirrors
// the read legs, except write-class refusals (`not_found`) map to
// `Failed` (driver `allowsRefusal` is false for write) → 409.
// ---------------------------------------------------------------------------

/// Fire a machine file write on a background thread (the test
/// thread then plays the worker: receive the `fs` frame, reply, join).
fn machine_routes_file_write_async(port: u16, path: &str, body: &str) -> std::thread::JoinHandle<(u16, String)> {
    let path = path.to_owned();
    let body = body.to_owned();
    std::thread::spawn(move || http_request_auth("POST", port, &path, Some(&body), Some(AUTH)))
}

/// Worker-served file write end to end: the home sends
/// `{type:"fs", req, call:"write", path, bytes}` over the link, the
/// worker's `result:null` reply serves `200 {"data":null}`, and
/// write refusals map §1.5-style (403 permission causes, 409
/// otherwise). Gating mirrors file/read: a present `?ticket=` is
/// validated for the exact path text in place of Basic, a bad
/// ticket is 401 before anything reaches the worker.
#[test]
fn machine_routes_file_write_via_worker_leg() {
    let server = start_server_with_password("secret");
    write_dir_config(&server, "{\"experimental\":{\"machines\":true}}");

    let (_j, home, secret, _b, _jj) = machine_routes_add(
        &server,
        "gpu",
        "[{\"type\":\"url\",\"url\":\"wss://example.com/api/experimental/machine/link\"}]",
    );
    let (mut ws, mut transport) = machine_routes_handshake(server.port, &home, secret, [41u8; 32], "gpu", "file-write");
    machine_routes_send_frames(&mut ws, &mut transport, MACHINE_ROUTES_HELLO_V2);
    machine_routes_ping_echo(&mut ws, &mut transport, "file-write");

    // Mint a read ticket for the write path text (the stateless
    // ticket binds the exact path; the write gate reuses it).
    let (status, body) = http_request_auth(
        "POST",
        server.port,
        "/api/experimental/machine/file/ticket",
        Some("{\"path\":\"gpu:/note.bin\"}"),
        Some(AUTH),
    );
    assert_eq!(status, 200, "machine file write ticket mint body: {body}");
    let url = json_string_after(&body, "\"url\":\"");
    let ticket = url
        .split_once("&ticket=")
        .map(|(_, t)| t.to_owned())
        .unwrap_or_else(|| panic!("machine file write ticket url carries no ticket: {url}"));

    // Bad ticket (Basic present so the global gate passes and the
    // handler's ticket branch decides): 401, nothing sent to worker.
    let (status, body) = http_request_auth(
        "POST",
        server.port,
        "/api/experimental/machine/file/write?path=gpu:/note.bin&ticket=forged",
        Some("{\"bytes\":\"aGk=\"}"),
        Some(AUTH),
    );
    assert_eq!(status, 401, "machine file write bad-ticket body: {body}");
    assert_contains(&body, "\"UnauthorizedError\"", "machine file write bad-ticket tag");
    assert_contains(
        &body,
        "File ticket is invalid, expired or for another path",
        "machine file write bad-ticket message",
    );
    machine_routes_no_frame(&mut ws, "file-write: bad ticket sent nothing");

    // No credentials at all: 401 before the handler.
    let (status, body) = http_request(
        "POST",
        server.port,
        "/api/experimental/machine/file/write?path=gpu:/note.bin",
        Some("{\"bytes\":\"aGk=\"}"),
    );
    assert_eq!(status, 401, "machine file write unauthenticated body: {body}");
    assert_contains(&body, "\"UnauthorizedError\"", "machine file write unauthenticated tag");

    // --- write ok via ?path= + JSON bytes ---
    let payload = b"hello\x00world";
    let payload_b64 = base64_encode(payload);
    let write_body = format!("{{\"bytes\":\"{payload_b64}\"}}");
    let pending = machine_routes_file_write_async(server.port, "/api/experimental/machine/file/write?path=gpu:/note.bin", &write_body);
    let request = machine_routes_recv_fs_req(&mut ws, &mut transport, "file write request", "write");
    assert_contains(&request, "\"path\":\"/note.bin\"", "machine_routes file write path");
    assert_contains(&request, &format!("\"bytes\":\"{payload_b64}\""), "machine_routes file write bytes");
    machine_routes_answer_fs(&mut ws, &mut transport, &request, ",\"ok\":true,\"result\":null");
    let (status, body) = pending.join().expect("machine_routes file write thread");
    assert_eq!(status, 200, "machine_routes file write body: {body}");
    assert_contains(&body, "\"data\":null", "machine_routes file write success shape");
    machine_routes_no_frame(&mut ws, "file write: fs reply not echoed");

    // --- write ok via body {machine, path, bytes} (no query) ---
    let second_body = format!(
        "{{\"machine\":\"gpu\",\"path\":\"/second.bin\",\"bytes\":\"{}\"}}",
        base64_encode(b"second")
    );
    let pending = machine_routes_file_write_async(server.port, "/api/experimental/machine/file/write", &second_body);
    let request = machine_routes_recv_fs_req(&mut ws, &mut transport, "file write body-path request", "write");
    assert_contains(&request, "\"path\":\"/second.bin\"", "machine_routes file write body path");
    machine_routes_answer_fs(&mut ws, &mut transport, &request, ",\"ok\":true,\"result\":null");
    let (status, body) = pending.join().expect("machine_routes file write body-path thread");
    assert_eq!(status, 200, "machine_routes file write body-path body: {body}");

    // --- write ok with the minted ticket for the exact path ---
    let ticket_path = format!("/api/experimental/machine/file/write?path=gpu:/note.bin&ticket={ticket}");
    let pending = machine_routes_file_write_async(server.port, &ticket_path, &write_body);
    let request = machine_routes_recv_fs_req(&mut ws, &mut transport, "file write ticket request", "write");
    machine_routes_answer_fs(&mut ws, &mut transport, &request, ",\"ok\":true,\"result\":null");
    let (status, body) = pending.join().expect("machine_routes file write ticket thread");
    assert_eq!(status, 200, "machine_routes file write ticket body: {body}");

    // --- write failed+EACCES -> 403 ---
    let pending = machine_routes_file_write_async(
        server.port,
        "/api/experimental/machine/file/write?path=gpu:/locked",
        "{\"bytes\":\"aGk=\"}",
    );
    let request = machine_routes_recv_fs_req(&mut ws, &mut transport, "file write eacces request", "write");
    machine_routes_answer_fs(
        &mut ws,
        &mut transport,
        &request,
        ",\"ok\":false,\"error\":{\"kind\":\"failed\",\"message\":\"EACCES: permission denied\"}",
    );
    let (status, body) = pending.join().expect("machine_routes file write eacces thread");
    assert_eq!(status, 403, "machine_routes file write eacces body: {body}");
    assert_contains(&body, "\"ForbiddenError\"", "machine_routes file write eacces tag");
    assert_contains(
        &body,
        "gpu could not serve gpu:/locked: EACCES: permission denied",
        "machine_routes file write eacces message",
    );

    // --- write failed (other) -> 409 {resource:text} ---
    let pending = machine_routes_file_write_async(
        server.port,
        "/api/experimental/machine/file/write?path=gpu:/weird",
        "{\"bytes\":\"aGk=\"}",
    );
    let request = machine_routes_recv_fs_req(&mut ws, &mut transport, "file write failed request", "write");
    machine_routes_answer_fs(
        &mut ws,
        &mut transport,
        &request,
        ",\"ok\":false,\"error\":{\"kind\":\"failed\",\"message\":\"disk exploded\"}",
    );
    let (status, body) = pending.join().expect("machine_routes file write failed thread");
    assert_eq!(status, 409, "machine_routes file write failed body: {body}");
    assert_contains(&body, "\"ConflictError\"", "machine_routes file write failed tag");
    assert_contains(&body, "\"resource\":\"gpu:/weird\"", "machine_routes file write failed resource");

    // --- write not_found refusal -> 409, not 404: write-class
    // calls allow no refusal (driver allowsRefusal), so the
    // worker's message surfaces as a Failed cause.
    let pending = machine_routes_file_write_async(
        server.port,
        "/api/experimental/machine/file/write?path=gpu:/gone",
        "{\"bytes\":\"aGk=\"}",
    );
    let request = machine_routes_recv_fs_req(&mut ws, &mut transport, "file write not_found request", "write");
    machine_routes_answer_fs(
        &mut ws,
        &mut transport,
        &request,
        ",\"ok\":false,\"error\":{\"kind\":\"not_found\",\"message\":\"no such directory\"}",
    );
    let (status, body) = pending.join().expect("machine_routes file write not_found thread");
    assert_eq!(status, 409, "machine_routes file write not_found body: {body}");
    assert_contains(&body, "\"ConflictError\"", "machine_routes file write not_found tag");
    assert_contains(
        &body,
        "gpu could not serve gpu:/gone: no such directory",
        "machine_routes file write not_found message",
    );
}

/// Offline/unknown write legs: a registered machine with no live
/// link is the 503 offline body (`ServiceUnavailableError`,
/// service = machine name — no local-alias fallback for writes),
/// an unregistered name is 404 `MachineNotFoundError`, and auth
/// precedes both (401 with no credentials / a bad ticket).
#[test]
fn machine_routes_file_write_offline_and_unknown_legs() {
    let server = start_server_with_password("secret");
    write_dir_config(&server, "{\"experimental\":{\"machines\":true}}");

    let _added = machine_routes_add(
        &server,
        "gpu",
        "[{\"type\":\"url\",\"url\":\"wss://example.com/api/experimental/machine/link\"}]",
    );

    let (status, body) = http_request_auth(
        "POST",
        server.port,
        "/api/experimental/machine/file/write?path=gpu:/note",
        Some("{\"bytes\":\"aGk=\"}"),
        Some(AUTH),
    );
    assert_eq!(status, 503, "machine file write offline body: {body}");
    assert_contains(&body, "\"ServiceUnavailableError\"", "machine file write offline tag");
    assert_contains(&body, "\"service\":\"gpu\"", "machine file write offline service");
    assert_contains(&body, "machine gpu is offline", "machine file write offline message");

    let (status, body) = http_request_auth(
        "POST",
        server.port,
        "/api/experimental/machine/file/write?path=nopebox:/note",
        Some("{\"bytes\":\"aGk=\"}"),
        Some(AUTH),
    );
    assert_eq!(status, 404, "machine file write unknown body: {body}");
    assert_contains(&body, "\"MachineNotFoundError\"", "machine file write unknown tag");
    assert_contains(&body, "nopebox", "machine file write unknown name");

    // Auth precedes the offline leg: no credentials -> 401.
    let (status, body) = http_request(
        "POST",
        server.port,
        "/api/experimental/machine/file/write?path=gpu:/note",
        Some("{\"bytes\":\"aGk=\"}"),
    );
    assert_eq!(status, 401, "machine file write offline unauthenticated body: {body}");
    assert_contains(&body, "\"UnauthorizedError\"", "machine file write offline unauthenticated tag");
}

// ---------------------------------------------------------------------------
// Round45 generic spawn bridge legs: `POST
// /api/experimental/machine/spawn` (+ output/stdin/delete) — the
// Rust-only HTTP surface that preserves argv over the link (upstream
// has no such HTTP route; the /api/shell route's `sh -c` mapping is
// what T1 died on). The snow fake worker captures `start` frames and
// answers `started`/`stdin`/`exit` like a real worker; polling legs
// go through the HTTP output endpoint.
// ---------------------------------------------------------------------------

/// Fire a machine spawn POST on a background thread (the test thread
/// then plays the worker: receive the `start` frame, reply, join).
fn machine_spawn_async(port: u16, body: &str) -> std::thread::JoinHandle<(u16, String)> {
    let body = body.to_owned();
    std::thread::spawn(move || http_request_auth("POST", port, "/api/experimental/machine/spawn", Some(&body), Some(AUTH)))
}

/// Fire a machine stdin POST on a background thread (the test thread
/// then plays the worker: receive the `stdin` frame, reply, join).
fn machine_spawn_stdin_async(port: u16, id: &str, machine: &str, body: &str) -> std::thread::JoinHandle<(u16, String)> {
    let path = format!("/api/experimental/machine/spawn/{id}/stdin?machine={machine}");
    let body = body.to_owned();
    std::thread::spawn(move || http_request_auth("POST", port, &path, Some(&body), Some(AUTH)))
}

/// Receive one home→worker frame and return its raw JSON text.
fn machine_spawn_recv_frame(ws: &mut MachineLinkBbWs, transport: &mut snow::TransportState, label: &str) -> String {
    let frame = machine_routes_recv_frames(ws, transport, label);
    String::from_utf8_lossy(&frame).into_owned()
}

/// Poll the spawn output endpoint until the body contains `needle`.
fn machine_spawn_poll_output(port: u16, id: &str, machine: &str, stream: &str, needle: &str) -> String {
    let path = format!("/api/experimental/machine/spawn/{id}/output?machine={machine}&stream={stream}");
    let mut body = String::new();
    for _ in 0..50 {
        let (status, b) = http_request_auth("GET", port, &path, None, Some(AUTH));
        assert_eq!(status, 200, "machine spawn output poll {path} body: {b}");
        body = b;
        if body.contains(needle) {
            return body;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("machine spawn output poll: {path} never contained {needle:?}: {body}");
}

/// Happy path: argv/cwd/env/stdin reach the worker EXACTLY (no
/// `sh -c`), `started` answers `{id,pid}`, merged output polls back
/// interleaved by offset, stdin bytes + EOF round-trip, a code exit
/// reports `exit{code}` with the bytes still readable, and a worker
/// start refusal maps to 409.
#[test]
fn machine_spawn_via_worker_leg() {
    let server = start_server_with_password("secret");
    write_dir_config(&server, "{\"experimental\":{\"machines\":true}}");

    let (_j, home, secret, _b, _jj) = machine_routes_add(
        &server,
        "gpu",
        "[{\"type\":\"url\",\"url\":\"wss://example.com/api/experimental/machine/link\"}]",
    );
    let (mut ws, mut transport) = machine_routes_handshake(server.port, &home, secret, [45u8; 32], "gpu", "spawn");
    machine_routes_send_frames(&mut ws, &mut transport, MACHINE_ROUTES_HELLO_V2);
    machine_routes_ping_echo(&mut ws, &mut transport, "spawn");

    // --- spawn: argv fidelity (the T1 leg) ---
    let pending = machine_spawn_async(
        server.port,
        "{\"machine\":\"gpu\",\"argv\":[\"/bin/echo\",\"over the link\"],\"cwd\":\"/work\",\"env\":{\"BRIDGE\":\"1\"},\"stdin\":true}",
    );
    let start = machine_spawn_recv_frame(&mut ws, &mut transport, "spawn start frame");
    assert_contains(&start, "\"type\":\"start\"", "machine spawn start type");
    assert_contains(
        &start,
        "\"argv\":[\"/bin/echo\",\"over the link\"]",
        "machine spawn start argv exact (no sh -c)",
    );
    assert_contains(&start, "\"cwd\":\"/work\"", "machine spawn start cwd");
    assert_contains(&start, "\"env\":{\"BRIDGE\":\"1\"}", "machine spawn start env");
    assert_contains(&start, "\"stdin\":true", "machine spawn start stdin flag");
    assert!(!start.contains("outputFile"), "machine spawn start has no outputFile: {start}");
    let proc_id = json_string_after(&start, "\"id\":\"");
    machine_routes_send_frames(
        &mut ws,
        &mut transport,
        format!("{{\"type\":\"started\",\"id\":\"{proc_id}\",\"pid\":4242}}").as_bytes(),
    );
    let (status, body) = pending.join().expect("machine spawn create thread");
    assert_eq!(status, 200, "machine spawn create body: {body}");
    assert_contains(&body, &format!("\"id\":\"{proc_id}\""), "machine spawn create id");
    assert_contains(&body, "\"pid\":4242", "machine spawn create pid");

    // --- output: interleaved stdout/stderr chunks by merged offset ---
    for (offset, stream, data) in [
        (0u64, "stdout", b"over ".as_slice()),
        (5, "stderr", b"warn ".as_slice()),
        (10, "stdout", b"the link\n".as_slice()),
    ] {
        let frame = format!(
            "{{\"type\":\"output\",\"id\":\"{proc_id}\",\"offset\":{offset},\"stream\":\"{stream}\",\"data\":\"{}\"}}",
            base64_encode(data)
        );
        machine_routes_send_frames(&mut ws, &mut transport, frame.as_bytes());
    }
    let expected_b64 = base64_encode(b"over warn the link\n");
    let body = machine_spawn_poll_output(server.port, &proc_id, "gpu", "all", &expected_b64);
    assert_contains(&body, &format!("\"bytes\":\"{expected_b64}\""), "machine spawn output merged bytes");
    assert_contains(&body, "\"delivered\":19", "machine spawn output delivered");
    assert_contains(&body, "\"running\":true", "machine spawn output running");
    assert!(!body.contains("\"exit\""), "machine spawn output has no exit while running: {body}");

    // --- stdin bytes round-trip ---
    let stdin_b64 = base64_encode(b"hello stdin");
    let pending = machine_spawn_stdin_async(server.port, &proc_id, "gpu", &format!("{{\"bytes\":\"{stdin_b64}\"}}"));
    let frame = machine_spawn_recv_frame(&mut ws, &mut transport, "spawn stdin frame");
    assert_contains(&frame, "\"type\":\"stdin\"", "machine spawn stdin frame type");
    assert_contains(&frame, &format!("\"id\":\"{proc_id}\""), "machine spawn stdin frame id");
    assert_contains(&frame, &format!("\"data\":\"{stdin_b64}\""), "machine spawn stdin frame data");
    let req = json_i64_after(&frame, "\"req\":");
    machine_routes_send_frames(
        &mut ws,
        &mut transport,
        format!("{{\"type\":\"stdin\",\"id\":\"{proc_id}\",\"req\":{req},\"ok\":true}}").as_bytes(),
    );
    let (status, body) = pending.join().expect("machine spawn stdin thread");
    assert_eq!(status, 200, "machine spawn stdin body: {body}");
    assert_contains(&body, "\"data\":null", "machine spawn stdin success shape");

    // --- stdin EOF round-trip (data:null frame) ---
    let pending = machine_spawn_stdin_async(server.port, &proc_id, "gpu", "{\"eof\":true}");
    let frame = machine_spawn_recv_frame(&mut ws, &mut transport, "spawn stdin eof frame");
    assert_contains(&frame, "\"type\":\"stdin\"", "machine spawn stdin eof frame type");
    assert_contains(&frame, "\"data\":null", "machine spawn stdin eof data null");
    let req = json_i64_after(&frame, "\"req\":");
    machine_routes_send_frames(
        &mut ws,
        &mut transport,
        format!("{{\"type\":\"stdin\",\"id\":\"{proc_id}\",\"req\":{req},\"ok\":true}}").as_bytes(),
    );
    let (status, body) = pending.join().expect("machine spawn stdin eof thread");
    assert_eq!(status, 200, "machine spawn stdin eof body: {body}");
    assert_contains(&body, "\"data\":null", "machine spawn stdin eof success shape");

    // --- exit code 3: running false, exit{code}, bytes retained ---
    machine_routes_send_frames(
        &mut ws,
        &mut transport,
        format!("{{\"type\":\"exit\",\"id\":\"{proc_id}\",\"bytes\":19,\"code\":3}}").as_bytes(),
    );
    let release = machine_spawn_recv_frame(&mut ws, &mut transport, "spawn exit release frame");
    assert_contains(&release, "\"type\":\"release\"", "machine spawn exit release type");
    let body = machine_spawn_poll_output(server.port, &proc_id, "gpu", "all", "\"exit\":{\"code\":3}");
    assert_contains(&body, "\"running\":false", "machine spawn exited running false");
    assert_contains(
        &body,
        &format!("\"bytes\":\"{expected_b64}\""),
        "machine spawn exited bytes retained",
    );

    // --- worker start refusal -> 409 ConflictError{resource:name} ---
    let pending = machine_spawn_async(server.port, "{\"machine\":\"gpu\",\"argv\":[\"/nope\"],\"cwd\":\"/work\"}");
    let frame = machine_spawn_recv_frame(&mut ws, &mut transport, "spawn refused start frame");
    let refused_id = json_string_after(&frame, "\"id\":\"");
    machine_routes_send_frames(
        &mut ws,
        &mut transport,
        format!("{{\"type\":\"failed\",\"id\":\"{refused_id}\",\"request\":\"start\",\"message\":\"no such binary\"}}").as_bytes(),
    );
    let (status, body) = pending.join().expect("machine spawn refused thread");
    assert_eq!(status, 409, "machine spawn refused body: {body}");
    assert_contains(&body, "\"ConflictError\"", "machine spawn refused tag");
    assert_contains(&body, "no such binary", "machine spawn refused message");
    assert_contains(&body, "\"resource\":\"gpu\"", "machine spawn refused resource");
}

/// Separate-view + kill legs on a fresh spawn (the first output read
/// locks the view): `stream=stdout` returns only stdout bytes, a
/// later `stream=all` is the 409 view-conflict pin, DELETE sends the
/// SIGTERM kill frame, and a signal exit reports `exit{signal}`.
#[test]
fn machine_spawn_stdout_view_and_kill_leg() {
    let server = start_server_with_password("secret");
    write_dir_config(&server, "{\"experimental\":{\"machines\":true}}");

    let (_j, home, secret, _b, _jj) = machine_routes_add(
        &server,
        "gpu",
        "[{\"type\":\"url\",\"url\":\"wss://example.com/api/experimental/machine/link\"}]",
    );
    let (mut ws, mut transport) = machine_routes_handshake(server.port, &home, secret, [46u8; 32], "gpu", "spawn-view");
    machine_routes_send_frames(&mut ws, &mut transport, MACHINE_ROUTES_HELLO_V2);
    machine_routes_ping_echo(&mut ws, &mut transport, "spawn-view");

    let pending = machine_spawn_async(server.port, "{\"machine\":\"gpu\",\"argv\":[\"/bin/cat\"],\"cwd\":\"/work\"}");
    let frame = machine_spawn_recv_frame(&mut ws, &mut transport, "spawn view start frame");
    assert_contains(&frame, "\"argv\":[\"/bin/cat\"]", "machine spawn view argv");
    assert_contains(&frame, "\"stdin\":false", "machine spawn view stdin default false");
    let proc_id = json_string_after(&frame, "\"id\":\"");
    machine_routes_send_frames(
        &mut ws,
        &mut transport,
        format!("{{\"type\":\"started\",\"id\":\"{proc_id}\",\"pid\":777}}").as_bytes(),
    );
    let (status, body) = pending.join().expect("machine spawn view thread");
    assert_eq!(status, 200, "machine spawn view create body: {body}");

    for (offset, stream, data) in [(0u64, "stdout", b"out\n".as_slice()), (4, "stderr", b"err\n".as_slice())] {
        let frame = format!(
            "{{\"type\":\"output\",\"id\":\"{proc_id}\",\"offset\":{offset},\"stream\":\"{stream}\",\"data\":\"{}\"}}",
            base64_encode(data)
        );
        machine_routes_send_frames(&mut ws, &mut transport, frame.as_bytes());
    }
    let stdout_b64 = base64_encode(b"out\n");
    let body = machine_spawn_poll_output(server.port, &proc_id, "gpu", "stdout", &stdout_b64);
    assert_contains(&body, &format!("\"bytes\":\"{stdout_b64}\""), "machine spawn stdout-only bytes");
    assert_contains(&body, "\"running\":true", "machine spawn stdout running");

    // View lock: after separate-half reads, `all` conflicts (409).
    let (status, body) = http_request_auth(
        "GET",
        server.port,
        &format!("/api/experimental/machine/spawn/{proc_id}/output?machine=gpu&stream=all"),
        None,
        Some(AUTH),
    );
    assert_eq!(status, 409, "machine spawn view-conflict body: {body}");
    assert_contains(&body, "\"ConflictError\"", "machine spawn view-conflict tag");
    assert_contains(
        &body,
        "read either all, or stdout and stderr, not both",
        "machine spawn view-conflict message",
    );

    // --- DELETE kills via the driver (SIGTERM frame) ---
    let (status, body) = http_request_auth(
        "DELETE",
        server.port,
        &format!("/api/experimental/machine/spawn/{proc_id}?machine=gpu"),
        None,
        Some(AUTH),
    );
    assert_eq!(status, 200, "machine spawn delete body: {body}");
    assert_contains(&body, "\"data\":null", "machine spawn delete shape");
    let kill = machine_spawn_recv_frame(&mut ws, &mut transport, "spawn kill frame");
    assert_contains(&kill, "\"type\":\"kill\"", "machine spawn kill type");
    assert_contains(&kill, &format!("\"id\":\"{proc_id}\""), "machine spawn kill id");
    assert_contains(&kill, "\"signal\":\"SIGTERM\"", "machine spawn kill signal");

    // --- signal exit reports exit{signal} ---
    machine_routes_send_frames(
        &mut ws,
        &mut transport,
        format!("{{\"type\":\"exit\",\"id\":\"{proc_id}\",\"bytes\":8,\"code\":null,\"signal\":\"SIGTERM\"}}").as_bytes(),
    );
    let _release = machine_spawn_recv_frame(&mut ws, &mut transport, "spawn signal exit release frame");
    let body = machine_spawn_poll_output(server.port, &proc_id, "gpu", "stdout", "\"exit\":{\"signal\":\"SIGTERM\"}");
    assert_contains(&body, "\"running\":false", "machine spawn signal exit running false");
}

/// Error legs with no live worker: unknown machine 404, registered
/// offline 503, no-auth 401, empty argv 400, unknown process id 404
/// (output + delete), and a missing `?machine=` 400.
#[test]
fn machine_spawn_error_legs() {
    let server = start_server_with_password("secret");
    write_dir_config(&server, "{\"experimental\":{\"machines\":true}}");

    let _added = machine_routes_add(
        &server,
        "gpu",
        "[{\"type\":\"url\",\"url\":\"wss://example.com/api/experimental/machine/link\"}]",
    );
    let valid = "{\"machine\":\"gpu\",\"argv\":[\"/bin/echo\",\"hi\"],\"cwd\":\"/work\"}";

    // Unknown machine -> 404 MachineNotFoundError.
    let (status, body) = http_request_auth(
        "POST",
        server.port,
        "/api/experimental/machine/spawn",
        Some("{\"machine\":\"nopebox\",\"argv\":[\"/bin/echo\"],\"cwd\":\"/work\"}"),
        Some(AUTH),
    );
    assert_eq!(status, 404, "machine spawn unknown body: {body}");
    assert_contains(&body, "\"MachineNotFoundError\"", "machine spawn unknown tag");
    assert_contains(&body, "nopebox", "machine spawn unknown name");

    // Registered but offline -> 503 offline shape.
    let (status, body) = http_request_auth("POST", server.port, "/api/experimental/machine/spawn", Some(valid), Some(AUTH));
    assert_eq!(status, 503, "machine spawn offline body: {body}");
    assert_contains(&body, "\"ServiceUnavailableError\"", "machine spawn offline tag");
    assert_contains(&body, "\"service\":\"gpu\"", "machine spawn offline service");
    assert_contains(&body, "machine gpu is offline", "machine spawn offline message");

    // No credentials -> 401 (Basic-required, no ticket exemption).
    let (status, body) = http_request("POST", server.port, "/api/experimental/machine/spawn", Some(valid));
    assert_eq!(status, 401, "machine spawn unauthenticated body: {body}");
    assert_contains(&body, "\"UnauthorizedError\"", "machine spawn unauthenticated tag");
    assert_contains(&body, "Authentication required", "machine spawn unauthenticated message");

    // Empty argv -> 400 InvalidRequestError (validation precedes the
    // offline leg).
    let (status, body) = http_request_auth(
        "POST",
        server.port,
        "/api/experimental/machine/spawn",
        Some("{\"machine\":\"gpu\",\"argv\":[],\"cwd\":\"/work\"}"),
        Some(AUTH),
    );
    assert_eq!(status, 400, "machine spawn empty-argv body: {body}");
    assert_contains(&body, "\"InvalidRequestError\"", "machine spawn empty-argv tag");

    // Unknown process id -> 404 on output and delete.
    let (status, body) = http_request_auth(
        "GET",
        server.port,
        "/api/experimental/machine/spawn/nope/output?machine=gpu",
        None,
        Some(AUTH),
    );
    assert_eq!(status, 404, "machine spawn output unknown-id body: {body}");
    assert_contains(&body, "\"NotFoundError\"", "machine spawn output unknown-id tag");
    assert_contains(&body, "\"resource\":\"nope\"", "machine spawn output unknown-id resource");

    let (status, body) = http_request_auth(
        "DELETE",
        server.port,
        "/api/experimental/machine/spawn/nope?machine=gpu",
        None,
        Some(AUTH),
    );
    assert_eq!(status, 404, "machine spawn delete unknown-id body: {body}");
    assert_contains(&body, "\"NotFoundError\"", "machine spawn delete unknown-id tag");

    // Missing ?machine= -> 400.
    let (status, body) = http_request_auth("GET", server.port, "/api/experimental/machine/spawn/nope/output", None, Some(AUTH));
    assert_eq!(status, 400, "machine spawn missing-machine body: {body}");
    assert_contains(&body, "\"InvalidRequestError\"", "machine spawn missing-machine tag");
}

// ---- machine.* agent tools, black-box prompt-loop leg (round46 P3) ----
//
// Upstream `tool-machine.test.ts` drives `machine.list` through the
// tool registry; the Rust equivalent is a scripted provider issuing a
// `machine_list` tool call in a real prompt loop against a server
// with one paired (snow-initiator) fake worker online. The direct
// two-worker peer copy legs run in-process in `src/tools.rs` tests
// (the fake-worker harness there answers peer frames); the snow
// initiator here cannot answer peer frames, so copy/forward stay
// unit-covered.

/// Spawn variant of `start_server_with_config` with a password, so
/// the machine add/handshake helpers (AUTH) and the mock-provider
/// session prompt run against the same server.
fn start_server_with_config_and_password(opencode_json: &str) -> Server {
    let serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let suffix = unique_suffix();
    let directory = std::env::temp_dir().join(format!("opencode-rust-official-experimental-toolcfg-{suffix}"));
    std::fs::create_dir_all(&directory).expect("create temp directory for config+password server");
    std::fs::write(directory.join("opencode.json"), opencode_json).expect("write fixture opencode.json");
    let db_path = std::env::temp_dir().join(format!("opencode-rust-official-experimental-toolcfg-{suffix}.db"));
    let child = spawn_server_child(&directory, &db_path, Some("secret"));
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

fn read_scripted_mock_request(stream: &mut TcpStream) -> Option<String> {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => return None,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
        }
    };
    let head = String::from_utf8_lossy(&raw[..header_end]).into_owned();
    let mut length = 0usize;
    for line in head.split("\r\n").skip(1) {
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = raw[header_end..].to_vec();
    while body.len() < length {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => body.extend_from_slice(&buf[..n]),
        }
    }
    body.truncate(length);
    Some(String::from_utf8_lossy(&body).into_owned())
}

fn write_scripted_chunk(stream: &mut TcpStream, bytes: &[u8]) -> std::io::Result<()> {
    write!(stream, "{:x}\r\n", bytes.len())?;
    stream.write_all(bytes)?;
    stream.write_all(b"\r\n")
}

/// Scripted OpenAI-compatible SSE mock (pattern:
/// `tests/official_permissions.rs`): serves `responses[index]` as
/// SSE events per request and captures every request body.
fn start_scripted_tool_mock_provider(responses: Vec<Vec<String>>) -> (String, std::sync::Arc<Mutex<Vec<String>>>) {
    let listener = std::net::TcpListener::bind((HOST, 0)).expect("bind scripted mock provider");
    let port = listener.local_addr().expect("scripted mock address").port();
    let captured = std::sync::Arc::new(Mutex::new(Vec::new()));
    let sink = captured.clone();
    std::thread::spawn(move || {
        for index in 0..responses.len().max(8) {
            let Ok((mut stream, _)) = listener.accept() else { continue };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let Some(body) = read_scripted_mock_request(&mut stream) else {
                continue;
            };
            sink.lock().unwrap_or_else(|err| err.into_inner()).push(body);
            let events = responses.get(index).cloned().unwrap_or_else(|| {
                vec![
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"fallback\"}}]}\n\n".to_string(),
                    "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n".to_string(),
                    "data: [DONE]\n\n".to_string(),
                ]
            });
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            );
            for event in &events {
                if write_scripted_chunk(&mut stream, event.as_bytes()).is_err() {
                    break;
                }
            }
            let _ = stream.write_all(b"0\r\n\r\n");
        }
    });
    (format!("http://{HOST}:{port}"), captured)
}

#[test]
fn machine_tool_list_prompt_loop_leg() {
    let tool_call = vec![
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_machine_list\",\"type\":\"function\",\"function\":{\"name\":\"machine_list\",\"arguments\":\"{}\"}}]}}]}\n\n".to_string(),
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n".to_string(),
        "data: [DONE]\n\n".to_string(),
    ];
    let stop = vec![
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Done\"}}]}\n\n".to_string(),
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n".to_string(),
        "data: [DONE]\n\n".to_string(),
    ];
    let (mock_url, captured) = start_scripted_tool_mock_provider(vec![tool_call, stop]);
    let config = r#"{"providers":{"mockprov":{"name":"Mock Provider","package":"aisdk:@ai-sdk/openai-compatible","settings":{"apiKey":"secret","baseURL":"MOCK_URL","fetchModels":false},"models":{"mock-1":{}}}},"experimental":{"machines":true}}"#
        .replace("MOCK_URL", &mock_url);
    let server = start_server_with_config_and_password(&config);

    // Pair one fake worker over the snow initiator (online status).
    let (_join, home, secret, _body, _join_json) = machine_routes_add(
        &server,
        "gpu",
        "[{\"type\":\"url\",\"url\":\"wss://example.com/api/experimental/machine/link\"}]",
    );
    let (mut ws, mut transport) = machine_routes_handshake(server.port, &home, secret, [7u8; 32], "gpu", "tool-list");
    machine_routes_send_frames(&mut ws, &mut transport, MACHINE_ROUTES_HELLO_V2);
    machine_routes_ping_echo(&mut ws, &mut transport, "tool-list");

    let (status, body) = http_request_auth(
        "POST",
        server.port,
        "/api/session",
        Some(r#"{"model":{"id":"mock-1","providerID":"mockprov"}}"#),
        Some(AUTH),
    );
    assert_eq!(status, 200, "machine tool session create body: {body}");
    let session_id = json_id_with_prefix(&body, "ses_");

    let (status, body) = http_request_auth(
        "POST",
        server.port,
        &format!("/api/session/{session_id}/prompt"),
        Some(r#"{"text":"list the machines"}"#),
        Some(AUTH),
    );
    assert_eq!(status, 200, "machine tool prompt body: {body}");

    // Poll until the final stop assistant lands carrying the tool part.
    let deadline = Instant::now() + Duration::from_secs(15);
    let messages = loop {
        let (status, body) = http_request_auth(
            "GET",
            server.port,
            &format!("/api/session/{session_id}/message?order=asc&limit=200"),
            None,
            Some(AUTH),
        );
        assert_eq!(status, 200, "machine tool messages body: {body}");
        if body.contains("machine_list") && body.contains("\"finish\":\"stop\"") {
            break body;
        }
        if Instant::now() >= deadline {
            panic!("machine tool list: timed out waiting for tool result; last messages: {body}");
        }
        std::thread::sleep(Duration::from_millis(50));
    };

    // The provider was offered machine_list, and the executed tool
    // result in the session names the online machine.
    let captured = captured.lock().unwrap_or_else(|err| err.into_inner());
    assert!(!captured.is_empty(), "scripted provider captured no request");
    assert_contains(&captured[0], "machine_list", "machine_list offered to the provider");
    assert_contains(&messages, "\"name\":\"machine_list\"", "machine_list tool part name");
    assert_contains(&messages, "gpu", "machine_list result contains the paired machine");
    assert_contains(&messages, "online", "machine_list result status online");
}

// ---------------------------------------------------------------------------
// Round48 — in-repo worker stdio mode black-box leg: `opencode-rust worker
// stdio` speaks the upstream 4-byte big-endian length-prefixed wire JSON
// contract (WorkerClient.stdio / opencode-worker stdio): emits a protocol-3
// hello, serves the fs leg, and ends cleanly when stdin closes.
// ---------------------------------------------------------------------------

fn worker_stdio_write_frame(stdin: &mut impl Write, payload: &[u8]) {
    let len = u32::try_from(payload.len()).expect("worker frame len");
    stdin.write_all(&len.to_be_bytes()).expect("write worker frame header");
    stdin.write_all(payload).expect("write worker frame payload");
    stdin.flush().expect("flush worker frame");
}

fn worker_stdio_read_frame(reader: &mut impl Read) -> Vec<u8> {
    let mut header = [0u8; 4];
    reader.read_exact(&mut header).expect("read worker frame header");
    let len = u32::from_be_bytes(header) as usize;
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload).expect("read worker frame payload");
    payload
}

#[test]
fn worker_stdio_black_box_fs_framing() {
    let dir = std::env::temp_dir().join(format!("opencode-worker-cli-{}", unique_suffix()));
    std::fs::create_dir_all(&dir).expect("create worker temp dir");
    let mut child = Command::new(env!("CARGO_BIN_EXE_opencode-rust"))
        .args(["worker", "stdio", "--no-peer", "--home"])
        .arg(dir.display().to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn worker stdio");
    let mut stdin = child.stdin.take().expect("worker stdin");
    let mut stdout = std::io::BufReader::new(child.stdout.take().expect("worker stdout"));

    // First frame is the protocol-3 hello naming the configured home.
    let hello: serde_json::Value = serde_json::from_slice(&worker_stdio_read_frame(&mut stdout)).expect("hello json");
    assert_eq!(hello["type"], "hello");
    assert_eq!(hello["protocol"], 3);
    assert_eq!(hello["home"], dir.display().to_string());
    assert_eq!(hello["processes"], serde_json::json!([]));

    let note = dir.join("note.txt");
    let write = serde_json::json!({
        "type": "fs",
        "req": 1,
        "call": "write",
        "path": note.display().to_string(),
        "bytes": base64_encode(b"via worker stdio"),
    });
    worker_stdio_write_frame(&mut stdin, write.to_string().as_bytes());
    let reply: serde_json::Value = serde_json::from_slice(&worker_stdio_read_frame(&mut stdout)).expect("write reply json");
    assert_eq!(reply["type"], "fs");
    assert_eq!(reply["req"], 1);
    assert_eq!(reply["ok"], true);
    assert_eq!(reply["result"], serde_json::Value::Null);
    assert_eq!(std::fs::read(&note).expect("worker wrote file"), b"via worker stdio");

    let read = serde_json::json!({
        "type": "fs",
        "req": 2,
        "call": "read",
        "path": note.display().to_string(),
    });
    worker_stdio_write_frame(&mut stdin, read.to_string().as_bytes());
    let reply: serde_json::Value = serde_json::from_slice(&worker_stdio_read_frame(&mut stdout)).expect("read reply json");
    assert_eq!(reply["req"], 2);
    assert_eq!(reply["ok"], true);
    assert_eq!(reply["result"]["info"]["type"], "file");
    assert_eq!(reply["result"]["bytes"], serde_json::json!(base64_encode(b"via worker stdio")));

    // Process lifecycle over the same framed stdio contract: start emits
    // started, then captured output, then exit; release forgets it.
    let start = serde_json::json!({
        "type": "start",
        "id": "p-cli",
        "argv": ["/bin/sh", "-c", "printf cli-process"],
        "cwd": dir.display().to_string(),
        "env": {},
        "stdin": false,
    });
    worker_stdio_write_frame(&mut stdin, start.to_string().as_bytes());
    let mut saw_started = false;
    let mut process_output_chunks = Vec::new();
    let exit = loop {
        let frame: serde_json::Value = serde_json::from_slice(&worker_stdio_read_frame(&mut stdout)).expect("worker process frame json");
        match frame["type"].as_str() {
            Some("started") => {
                assert_eq!(frame["id"], "p-cli");
                assert!(frame["pid"].as_u64().is_some_and(|pid| pid > 0));
                saw_started = true;
            }
            Some("output") => {
                assert!(saw_started, "started precedes output");
                assert_eq!(frame["id"], "p-cli");
                assert_eq!(frame["stream"], "stdout");
                process_output_chunks.push(frame["data"].as_str().expect("output data").to_owned());
            }
            Some("exit") => {
                assert!(saw_started, "started precedes exit");
                break frame;
            }
            other => panic!("unexpected worker process frame {other:?}: {frame}"),
        }
    };
    assert_eq!(process_output_chunks, vec![base64_encode(b"cli-process")]);
    assert_eq!(exit["id"], "p-cli");
    assert_eq!(exit["code"], 0);
    assert_eq!(exit["bytes"], 11);
    worker_stdio_write_frame(
        &mut stdin,
        serde_json::json!({"type": "release", "id": "p-cli"}).to_string().as_bytes(),
    );

    drop(stdin);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait().expect("poll worker stdio") {
            Some(status) => {
                assert!(status.success(), "worker stdio exit status: {status:?}");
                break;
            }
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("worker stdio did not exit after stdin EOF");
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}
