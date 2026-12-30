//! Std-only black-box security/permission tests for the `opencode-rust` binary.
//!
//! Ports upstream `packages/server/test/` cases onto port 14215:
//! `permission-duplicate-id`, `permission-saved`, `schema-error` (request
//! decoding), `handler-policy` (not-found shapes), and the active subset of
//! `defect-response` / `request-site` that this server can already satisfy.
//! CORS preflight and cross-site request-site cases are now ACTIVE
//! middleware-expectation tests: they assert upstream behaviour and are
//! expected to fail until the middleware lands in the main integration.
//! Basic-auth password cases are ACTIVE via `start_server_with_env`
//! (`OPENCODE_RUST_PASSWORD` on the child); pairing-token acceptance
//! (`pairing_token_as_basic_password_200_wrong_token_401`) and server
//! session-token acceptance (`basic_auth_session_token_accepted`, via
//! the same pair flow) are ACTIVE and pass now that the auth middleware
//! accepts `pairing.validate_token`. The OpenAI OAuth connect/status
//! cases below are ACTIVE (connect asserts 200 + `data` envelope
//! tolerantly; callback-server design still pending). The `/api/*` 404
//! fallback (`unknown_api_route_404`) is ACTIVE since the src fix.
//! Remote-access pair-policy remains an `#[ignore]` parity gap citing
//! the source case, so un-ignoring it is the parity checklist. The
//! defect-response shape is ACTIVE via a wire storage-failure analogue
//! (`defect_500_unknown_error_shape`).
//!
//! No external crates: spawn `CARGO_BIN_EXE_opencode-rust`, speak HTTP/1.1
//! over raw `TcpStream`s (mirrors `tests/conformance.rs`).

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PORT: u16 = 14215;
const HOST: &str = "127.0.0.1";

/// Serializes tests in this binary: every test binds the same fixed `PORT`.
static SERIAL: Mutex<()> = Mutex::new(());

struct Server {
    child: Child,
    port: u16,
    directory: PathBuf,
    db_path: PathBuf,
    /// Server stdout+stderr capture file, only for
    /// `start_server_with_log_capture` spawns (all others keep
    /// `Stdio::null()` and this is `None`).
    log_path: Option<PathBuf>,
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
        if let Some(path) = &self.log_path {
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
    start_server_inner(None)
}

/// Spawn variant that sets `OPENCODE_RUST_PASSWORD=<password>` on the child
/// so Basic-auth middleware is engaged. Readiness accepts either 200 (no
/// middleware yet) or 401 (unauthenticated probe, middleware live).
fn start_server_with_env(password: &str) -> Server {
    start_server_inner(Some(password))
}

/// Spawn variant that captures the child's stdout+stderr into a temp
/// log file (readable via `Server::captured_log`) instead of nulling
/// them, for defect log-redaction legs. Tracing writes synchronously,
/// so anything logged handling a request is in the file by the time
/// that request's response is received.
fn start_server_with_log_capture() -> Server {
    start_server_inner_opts(None, true, false)
}

/// Spawn variant with env-gated test seams enabled
/// (`OPENCODE_RUST_TEST_SEAMS=1`).
fn start_server_with_test_seams() -> Server {
    start_server_inner_opts(None, false, true)
}

fn start_server_inner(password: Option<&str>) -> Server {
    start_server_inner_opts(password, false, false)
}

fn start_server_inner_opts(password: Option<&str>, capture_log: bool, test_seams: bool) -> Server {
    let serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let suffix = unique_suffix();
    let directory = std::env::temp_dir().join(format!("opencode-rust-security-{suffix}"));
    std::fs::create_dir_all(&directory).expect("create temp directory for security server");
    let db_path = std::env::temp_dir().join(format!("opencode-rust-security-{suffix}.db"));
    let log_path = capture_log.then(|| std::env::temp_dir().join(format!("opencode-rust-security-{suffix}.log")));

    let mut command = Command::new(env!("CARGO_BIN_EXE_opencode-rust"));
    command
        .env("OPENCODE_RUST_PORT", PORT.to_string())
        .env("OPENCODE_RUST_HOST", HOST)
        .env("OPENCODE_RUST_DB", &db_path)
        .env("OPENCODE_RUST_DIRECTORY", &directory)
        .env_remove("OPENCODE_RUST_MAX_PAGE_COUNT")
        .stdin(Stdio::null());
    if test_seams {
        command.env("OPENCODE_RUST_TEST_SEAMS", "1");
    }
    if let Some(path) = &log_path {
        let file = std::fs::File::create(path).expect("create server log capture file");
        let cloned = file.try_clone().expect("clone server log capture file");
        command.stdout(Stdio::from(file)).stderr(Stdio::from(cloned));
    } else {
        command.stdout(Stdio::null()).stderr(Stdio::null());
    }
    match password {
        Some(password) => {
            command.env("OPENCODE_RUST_PASSWORD", password);
        }
        None => {
            command.env_remove("OPENCODE_RUST_PASSWORD");
        }
    }
    let child = command.spawn().expect("spawn opencode-rust binary");

    let mut server = Server {
        child,
        port: PORT,
        directory,
        db_path,
        log_path,
        _serial: serial,
    };
    server.wait_until_ready(password.is_some());
    server
}

struct Resp {
    status: u16,
    headers: String,
    body: String,
}

impl Server {
    fn wait_until_ready(&mut self, expect_auth: bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => panic!("opencode-rust exited early with {status} before becoming ready"),
                Ok(None) => {}
                Err(err) => panic!("failed to poll opencode-rust child process: {err}"),
            }
            if let Ok(resp) = try_request(self.port, "GET", "/api/info", None, &[]) {
                if resp.status == 200 || (expect_auth && resp.status == 401) {
                    return;
                }
            }
            if Instant::now() >= deadline {
                panic!("opencode-rust did not answer GET /api/info within 5s (expect_auth={expect_auth})");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Restart this server on the same DB/directory with
    /// `OPENCODE_RUST_MAX_PAGE_COUNT` set from the DB main-file size
    /// (`file_size / 4096`, floor 1; page size is SQLite's default
    /// 4096). The main file is the measure on purpose: uncheckpointed
    /// WAL frames are not in it after the kill, but SQLite never
    /// lowers the limit below the logical current size (upstream
    /// `defect-response.test.ts:53-55`), so any positive cap at or
    /// below the current size still makes the next growth write fail
    /// with `SQLITE_FULL`. Keeps the same `Server` (serial guard,
    /// paths, drop cleanup); the capped child drops the env on any
    /// later plain spawn because normal spawns remove it.
    fn restart_capped_at_current_size(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let main_len = std::fs::metadata(&self.db_path).map(|m| m.len()).unwrap_or(0);
        let pages = (main_len / 4096).max(1);
        let child = Command::new(env!("CARGO_BIN_EXE_opencode-rust"))
            .env("OPENCODE_RUST_PORT", self.port.to_string())
            .env("OPENCODE_RUST_HOST", HOST)
            .env("OPENCODE_RUST_DB", &self.db_path)
            .env("OPENCODE_RUST_DIRECTORY", &self.directory)
            .env("OPENCODE_RUST_MAX_PAGE_COUNT", pages.to_string())
            .env_remove("OPENCODE_RUST_PASSWORD")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn capped opencode-rust binary");
        self.child = child;
        self.wait_until_ready(false);
    }

    /// Current captured stdout+stderr (empty for non-capturing spawns).
    /// Reads through the path while the child runs; safe on Linux
    /// because the child writes via the inherited fd.
    fn captured_log(&self) -> String {
        self.log_path
            .as_ref()
            .and_then(|path| std::fs::read_to_string(path).ok())
            .unwrap_or_default()
    }
}

fn request(port: u16, method: &str, path: &str, body: Option<&str>, headers: &[(&str, &str)]) -> Resp {
    try_request(port, method, path, body, headers).unwrap_or_else(|err| panic!("{method} {path} failed: {err}"))
}

fn try_request(method_port: u16, method: &str, path: &str, body: Option<&str>, headers: &[(&str, &str)]) -> std::io::Result<Resp> {
    let addr = SocketAddr::from(([127, 0, 0, 1], method_port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;

    let payload = body.unwrap_or("");
    let mut raw = format!("{method} {path} HTTP/1.1\r\nHost: {HOST}:{method_port}\r\nAccept: application/json\r\nConnection: close\r\n");
    for (name, value) in headers {
        raw.push_str(&format!("{name}: {value}\r\n"));
    }
    if body.is_some() {
        raw.push_str("Content-Type: application/json\r\n");
        raw.push_str(&format!("Content-Length: {}\r\n", payload.len()));
    }
    raw.push_str("\r\n");
    raw.push_str(payload);

    stream.write_all(raw.as_bytes())?;
    let bytes = read_response(&mut stream)?;
    parse_response(&bytes)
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

fn parse_response(raw: &[u8]) -> std::io::Result<Resp> {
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
    Ok(Resp {
        status,
        headers,
        body: String::from_utf8_lossy(&decoded).into_owned(),
    })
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

/// Upstream defect `ref` shape (`defect-response.test.ts:62,79`):
/// `err_` + exactly 8 lowercase hex digits (`/^err_[0-9a-f]{8}$/`).
fn assert_err_ref_shape(body: &str, context: &str) {
    let reference = extract_string_field(body, "ref");
    let hex = reference
        .strip_prefix("err_")
        .unwrap_or_else(|| panic!("{context}: ref must start with err_, got {reference:?} in body: {body}"));
    assert!(
        hex.len() == 8 && hex.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
        "{context}: ref must match ^err_[0-9a-f]{{8}}$, got {reference:?} in body: {body}"
    );
}

fn get(port: u16, path: &str) -> Resp {
    request(port, "GET", path, None, &[])
}

fn post(port: u16, path: &str, body: &str) -> Resp {
    request(port, "POST", path, Some(body), &[])
}

fn patch(port: u16, path: &str, body: &str) -> Resp {
    request(port, "PATCH", path, Some(body), &[])
}

fn delete(port: u16, path: &str) -> Resp {
    request(port, "DELETE", path, None, &[])
}

/// First `"id":"..."` value in an object body (session/ask/saved responses).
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
    assert!(!id.is_empty(), "id must not be empty: {body}");
    id.to_string()
}

/// First `"<field>":"..."` string value in a JSON body (pair/connect).
fn extract_string_field(body: &str, field: &str) -> String {
    let marker = format!("\"{field}\":\"");
    let start = body
        .find(&marker)
        .unwrap_or_else(|| panic!("expected a {marker:?} field in body: {body}"))
        + marker.len();
    let rest = &body[start..];
    let end = rest
        .find('"')
        .unwrap_or_else(|| panic!("unterminated {field:?} field in body: {body}"));
    let value = &rest[..end];
    assert!(!value.is_empty(), "{field} must not be empty: {body}");
    value.to_string()
}

/// Std-only base64 encode for building dynamic Basic credentials.
fn b64_encode(data: &[u8]) -> String {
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

/// `Authorization: Basic <base64>` value for a `"user:password"` string.
fn basic_auth(credentials: &str) -> String {
    format!("Basic {}", b64_encode(credentials.as_bytes()))
}

/// Saved entry id whose object carries `"resource":"<resource>"`.
fn saved_id_for_resource(body: &str, resource: &str) -> String {
    let needle = format!("\"resource\":\"{resource}\"");
    let pos = body
        .find(&needle)
        .unwrap_or_else(|| panic!("expected {needle:?} in saved list: {body}"));
    let before = &body[..pos];
    let start = before
        .rfind("\"id\":\"")
        .unwrap_or_else(|| panic!("no id before {needle:?} in saved list: {body}"))
        + "\"id\":\"".len();
    let rest = &before[start..];
    let end = rest.find('"').unwrap_or_else(|| panic!("unterminated id in saved list: {body}"));
    rest[..end].to_string()
}

/// Mirrors the upstream flows: a session whose rules ask on `deploy`.
fn create_session(port: u16) -> String {
    let resp = post(
        port,
        "/api/session",
        "{\"permissions\":[{\"action\":\"deploy\",\"resource\":\"*\",\"effect\":\"ask\"}]}",
    );
    assert_eq!(resp.status, 200, "POST /api/session body: {}", resp.body);
    extract_id(&resp.body)
}

// --- permission-saved / duplicate-id / handler-policy (active) ---

/// Upstream `permission-duplicate-id.test.ts:40-53` plus the create/get/reply
/// flow: ask, list, get, reply "once" -> 204, then the request is gone.
#[test]
fn permission_create_get_list_reply_once_flow() {
    let server = start_server();
    let port = server.port;
    let session = create_session(port);

    let asked = post(
        port,
        &format!("/api/session/{session}/permission"),
        "{\"action\":\"deploy\",\"resources\":[\"src/*\"]}",
    );
    assert_eq!(asked.status, 200, "permission ask body: {}", asked.body);
    let request_id = extract_id(&asked.body);
    assert_contains(&asked.body, "\"effect\":\"ask\"", "ask effect");

    let single = get(port, &format!("/api/session/{session}/permission/{request_id}"));
    assert_eq!(single.status, 200, "GET permission body: {}", single.body);
    assert_contains(&single.body, "\"action\":\"deploy\"", "permission get action");
    assert_contains(&single.body, "\"resources\":[\"src/*\"]", "permission get resources");

    let list = get(port, &format!("/api/session/{session}/permission"));
    assert_eq!(list.status, 200, "GET permission list body: {}", list.body);
    assert_contains(&list.body, &request_id, "permission list contains request");

    let reply = post(
        port,
        &format!("/api/session/{session}/permission/{request_id}/reply"),
        "{\"decision\":\"once\"}",
    );
    assert_eq!(reply.status, 204, "reply once body: {}", reply.body);

    let gone = get(port, &format!("/api/session/{session}/permission/{request_id}"));
    assert_eq!(gone.status, 404, "replied permission must be gone, body: {}", gone.body);
    assert_contains(&gone.body, "\"_tag\":\"PermissionNotFoundError\"", "gone _tag");
}

/// Upstream `permission-duplicate-id.test.ts:44-53`: duplicate pending id is
/// a 409 ConflictError (not a defect) and leaves the original pending.
#[test]
fn permission_duplicate_id_conflict_keeps_original() {
    let server = start_server();
    let port = server.port;
    let session = create_session(port);
    let payload = "{\"id\":\"per_duplicate\",\"action\":\"deploy\",\"resources\":[\"src/*\"]}";

    let first = post(port, &format!("/api/session/{session}/permission"), payload);
    assert_eq!(first.status, 200, "first ask body: {}", first.body);
    assert_contains(&first.body, "\"id\":\"per_duplicate\"", "first ask id");
    assert_contains(&first.body, "\"effect\":\"ask\"", "first ask effect");

    let second = post(port, &format!("/api/session/{session}/permission"), payload);
    assert_eq!(second.status, 409, "duplicate ask body: {}", second.body);
    assert_contains(&second.body, "\"_tag\":\"ConflictError\"", "duplicate _tag");
    assert_contains(&second.body, "\"resource\":\"per_duplicate\"", "duplicate resource");
    assert_contains(
        &second.body,
        "\"message\":\"Permission request already pending: per_duplicate\"",
        "duplicate message",
    );

    let still = get(port, &format!("/api/session/{session}/permission/per_duplicate"));
    assert_eq!(still.status, 200, "original must stay pending, body: {}", still.body);
}

/// Handler-policy analogue (`handler-policy.test.ts`): missing requests map
/// to PermissionNotFoundError with requestID + message, incl. wrong session.
#[test]
fn permission_not_found_shape() {
    let server = start_server();
    let port = server.port;
    let session = create_session(port);
    let other = create_session(port);

    let missing = get(port, &format!("/api/session/{session}/permission/per_missing"));
    assert_eq!(missing.status, 404, "missing get body: {}", missing.body);
    assert_contains(&missing.body, "\"_tag\":\"PermissionNotFoundError\"", "missing _tag");
    assert_contains(&missing.body, "\"requestID\":\"per_missing\"", "missing requestID");
    assert_contains(
        &missing.body,
        "\"message\":\"Permission request not found: per_missing\"",
        "missing message",
    );

    let asked = post(
        port,
        &format!("/api/session/{session}/permission"),
        "{\"id\":\"per_owned\",\"action\":\"deploy\",\"resources\":[\"src/*\"]}",
    );
    assert_eq!(asked.status, 200, "ask body: {}", asked.body);
    let wrong_session = get(port, &format!("/api/session/{other}/permission/per_owned"));
    assert_eq!(wrong_session.status, 404, "wrong-session get body: {}", wrong_session.body);

    let reply_missing = post(
        port,
        &format!("/api/session/{session}/permission/per_missing/reply"),
        "{\"decision\":\"once\"}",
    );
    assert_eq!(reply_missing.status, 404, "missing reply body: {}", reply_missing.body);
    assert_contains(&reply_missing.body, "\"_tag\":\"PermissionNotFoundError\"", "reply missing _tag");
}

/// Upstream `permission-saved.test.ts:38-71`: "always" replies save entries;
/// PATCH edits resource (200), conflicts on duplicate (409), 404s on missing.
#[test]
fn permission_saved_crud_via_always_reply() {
    let server = start_server();
    let port = server.port;
    let session = create_session(port);

    for resource in ["src/*", "docs/*"] {
        let asked = post(
            port,
            &format!("/api/session/{session}/permission"),
            &format!("{{\"action\":\"deploy\",\"resources\":[\"{resource}\"],\"save\":[\"{resource}\"]}}"),
        );
        assert_eq!(asked.status, 200, "ask {resource} body: {}", asked.body);
        assert_contains(&asked.body, "\"effect\":\"ask\"", "ask effect");
        let request_id = extract_id(&asked.body);
        let reply = post(
            port,
            &format!("/api/session/{session}/permission/{request_id}/reply"),
            "{\"decision\":\"always\"}",
        );
        assert_eq!(reply.status, 204, "reply always {resource} body: {}", reply.body);
    }

    let saved = get(port, "/api/permission/saved");
    assert_eq!(saved.status, 200, "saved list body: {}", saved.body);
    assert_contains(&saved.body, "\"action\":\"deploy\"", "saved action");
    let saved_project = extract_string_field(&saved.body, "projectID");
    assert_eq!(saved_project.len(), 40, "saved projectID is a sha1");
    assert!(
        saved_project.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
        "saved projectID hex: {saved_project}"
    );
    assert_contains(&saved.body, "\"created\":", "saved time.created");
    let src_id = saved_id_for_resource(&saved.body, "src/*");
    assert!(src_id.starts_with("psv_"), "saved id must be psv_*, got {src_id}");

    let updated = patch(
        port,
        &format!("/api/permission/saved/{src_id}"),
        "{\"resource\":\"src/allowed.ts\"}",
    );
    assert_eq!(updated.status, 200, "PATCH saved body: {}", updated.body);
    assert_contains(&updated.body, &format!("\"id\":\"{src_id}\""), "PATCH id unchanged");
    assert_contains(&updated.body, "\"action\":\"deploy\"", "PATCH action unchanged");
    assert_contains(&updated.body, "\"resource\":\"src/allowed.ts\"", "PATCH resource");

    let after = get(port, "/api/permission/saved");
    assert_eq!(after.status, 200, "saved list after PATCH body: {}", after.body);
    assert_contains(&after.body, "\"resource\":\"docs/*\"", "saved list keeps docs/*");
    assert_contains(&after.body, "\"resource\":\"src/allowed.ts\"", "saved list has edited resource");
    assert!(
        !after.body.contains("\"resource\":\"src/*\""),
        "saved list must not keep old src/*: {}",
        after.body
    );

    let conflict = patch(port, &format!("/api/permission/saved/{src_id}"), "{\"resource\":\"docs/*\"}");
    assert_eq!(conflict.status, 409, "PATCH to duplicate body: {}", conflict.body);
    assert_contains(&conflict.body, "\"_tag\":\"ConflictError\"", "PATCH conflict _tag");

    let missing = patch(port, "/api/permission/saved/psv_missing", "{\"resource\":\"x\"}");
    assert_eq!(missing.status, 404, "PATCH missing body: {}", missing.body);
    assert_contains(&missing.body, "\"_tag\":\"PermissionSavedNotFoundError\"", "PATCH missing _tag");
    assert_contains(&missing.body, "\"id\":\"psv_missing\"", "PATCH missing id");
    assert_contains(
        &missing.body,
        "\"message\":\"Saved permission not found: psv_missing\"",
        "PATCH missing message",
    );

    let removed = delete(port, &format!("/api/permission/saved/{src_id}"));
    assert_eq!(removed.status, 204, "DELETE saved body: {}", removed.body);
    let after_delete = get(port, "/api/permission/saved");
    assert!(
        !after_delete.body.contains("src/allowed.ts"),
        "deleted saved entry must be gone: {}",
        after_delete.body
    );
    assert_contains(&after_delete.body, "\"resource\":\"docs/*\"", "docs/* survives delete");
}

// --- schema-error (active request-decoding half) ---

/// Upstream `schema-error.test.ts:50-52`: request decoding failures are 400
/// InvalidRequestError kind Payload (here on the permission payload).
#[test]
fn permission_malformed_and_typed_payload_400() {
    let server = start_server();
    let port = server.port;
    let session = create_session(port);
    let path = format!("/api/session/{session}/permission");

    let cases: [(&str, &str); 5] = [
        ("{not json", "malformed JSON"),
        ("{\"action\":1,\"resources\":\"x\"}", "wrong field types"),
        ("{\"resources\":[]}", "missing action"),
        ("{\"action\":\"deploy\",\"resources\":\"src/*\"}", "resources not an array"),
        ("{\"action\":\"deploy\",\"resources\":[1]}", "non-string resource"),
    ];
    for (body, label) in cases {
        let resp = post(port, &path, body);
        assert_eq!(resp.status, 400, "{label}: expected 400, body: {}", resp.body);
        assert_contains(&resp.body, "\"_tag\":\"InvalidRequestError\"", label);
        assert_contains(&resp.body, "\"kind\":\"Payload\"", label);
    }

    // Server must still answer the valid flow afterwards (no defect crash).
    let ok = post(port, &path, "{\"action\":\"deploy\",\"resources\":[\"src/*\"]}");
    assert_eq!(ok.status, 200, "valid ask after malformed bodies: {}", ok.body);
}

/// Axum `Json` extractor routes decode malformed bodies as 400 too
/// (`schema-error.test.ts:50-52` status half), and the server survives.
#[test]
fn malformed_json_prompt_400_and_server_survives() {
    let server = start_server();
    let port = server.port;
    let session = create_session(port);

    let resp = post(port, &format!("/api/session/{session}/prompt"), "{bad");
    assert_eq!(resp.status, 400, "malformed prompt body: {}", resp.body);

    let info = get(port, "/api/info");
    assert_eq!(info.status, 200, "server must survive malformed body: {}", info.body);
}

// --- request-site / defect-response active analogues ---

/// `request-site.test.ts:32-36`: native clients (no Sec-Fetch) and
/// same-origin calls pass. Cross-site rejection is asserted below
/// (`request_site_cross_site_post_403`).
#[test]
fn native_and_same_origin_clients_pass() {
    let server = start_server();
    let port = server.port;

    let native = get(port, "/api/info");
    assert_eq!(native.status, 200, "native client body: {}", native.body);

    let same_origin = request(
        port,
        "GET",
        "/api/info",
        None,
        &[("Sec-Fetch-Site", "same-origin"), ("Sec-Fetch-Mode", "cors")],
    );
    assert_eq!(same_origin.status, 200, "same-origin body: {}", same_origin.body);
}

/// Current Rust fallback for non-API routes is the SPA shell (see also
/// `conformance::unknown_route_html`). Upstream `/api/*` 404 is asserted
/// active below (`unknown_api_route_404`).
#[test]
fn unknown_non_api_route_serves_spa_fallback() {
    let server = start_server();
    let resp = get(server.port, "/nope-security");
    assert_eq!(resp.status, 200, "unknown route body: {}", resp.body);
    assert!(
        resp.body.starts_with("<!doctype"),
        "unknown route must serve SPA fallback, got: {}",
        &resp.body.chars().take(80).collect::<String>()
    );
}

// --- middleware expectations (active; red until middleware parity) ---

/// Upstream `cors.test.ts:4-16`: custom origins extend defaults on
/// preflight — OPTIONS with Origin -> 200 + ACAO echo + allow-methods.
#[test]
fn cors_preflight_allowed_origin() {
    let server = start_server();
    let resp = request(
        server.port,
        "OPTIONS",
        "/api/info",
        None,
        &[("Origin", "http://localhost:3001"), ("Access-Control-Request-Method", "GET")],
    );
    assert_eq!(resp.status, 204, "preflight body: {}", resp.body);
    assert_eq!(
        header_value(&resp.headers, "access-control-allow-origin").as_deref(),
        Some("http://localhost:3001"),
        "preflight ACAO must echo allowed origin, headers: {}",
        resp.headers
    );
    let allow_methods = header_value(&resp.headers, "access-control-allow-methods")
        .unwrap_or_else(|| panic!("preflight must send Access-Control-Allow-Methods, headers: {}", resp.headers));
    assert!(
        allow_methods.contains("GET"),
        "preflight allow-methods must include requested GET, got {allow_methods:?}"
    );
}

/// Upstream `cors.test.ts:12-16`: lookalike/disallowed origins get no ACAO.
#[test]
fn cors_preflight_disallowed_origin() {
    let server = start_server();
    let resp = request(
        server.port,
        "OPTIONS",
        "/api/info",
        None,
        &[
            ("Origin", "https://example.com.evil.test"),
            ("Access-Control-Request-Method", "GET"),
        ],
    );
    assert!(
        header_value(&resp.headers, "access-control-allow-origin").is_none(),
        "disallowed origin must get no ACAO header: status {} headers {}",
        resp.status,
        resp.headers
    );
}

/// Upstream `auth.test.ts:5-9`: with a server password set at spawn, a
/// request carrying no credentials is 401 UnauthorizedError. Active
/// expectation: red until Basic-auth middleware lands in main.
#[test]
fn basic_auth_no_auth_401_when_password_set() {
    let server = start_server_with_env("secret");

    let resp = get(server.port, "/api/info");
    assert_eq!(resp.status, 401, "no-auth body: {}", resp.body);
    assert_contains(&resp.body, "\"_tag\":\"UnauthorizedError\"", "no-auth _tag");
}

/// Upstream `auth.test.ts:5-9`: only the fixed `opencode` username passes;
/// `wrong:secret` is 401 UnauthorizedError.
#[test]
fn basic_auth_wrong_user_401_when_password_set() {
    let server = start_server_with_env("secret");

    let wrong_user = request(
        server.port,
        "GET",
        "/api/info",
        None,
        &[("Authorization", "Basic d3Jvbmc6c2VjcmV0")], // wrong:secret
    );
    assert_eq!(wrong_user.status, 401, "wrong username body: {}", wrong_user.body);
    assert_contains(&wrong_user.body, "\"_tag\":\"UnauthorizedError\"", "wrong user _tag");
}

/// Upstream `auth.test.ts:5-9`: `opencode:secret` (the configured password)
/// passes with 200.
#[test]
fn basic_auth_correct_opencode_password_200() {
    let server = start_server_with_env("secret");

    let correct = request(
        server.port,
        "GET",
        "/api/info",
        None,
        &[("Authorization", "Basic b3BlbmNvZGU6c2VjcmV0")], // opencode:secret
    );
    assert_eq!(correct.status, 200, "opencode user body: {}", correct.body);
}

/// Upstream `auth.test.ts` garbage-credential analogue: a malformed
/// `Authorization` header is 401 UnauthorizedError, not a 200 or a defect.
#[test]
fn basic_auth_garbage_header_401_when_password_set() {
    let server = start_server_with_env("secret");

    let garbage = request(
        server.port,
        "GET",
        "/api/info",
        None,
        &[("Authorization", "Basic !!!not-base64!!!")],
    );
    assert_eq!(garbage.status, 401, "garbage header body: {}", garbage.body);
    assert_contains(&garbage.body, "\"_tag\":\"UnauthorizedError\"", "garbage header _tag");
}

/// Pairing flow: with a password set at spawn, the password-authenticated
/// owner creates a code (POST /api/pair, behind Basic middleware), the
/// unauthenticated client redeems it (GET /auth/connect/{code} -> bare
/// PairingSession `{token}` for this harness's `Accept: application/json`),
/// and the issued token is then accepted as the Basic password
/// (`opencode:<token>`) on /api/* — while a never-issued token is 401.
///
/// ACTIVE and passing: the auth middleware now accepts
/// `pairing.validate_token` alongside the configured password, so the
/// issued-token request gets 200 while a never-issued token stays 401
/// (acceptance stays selective).
#[test]
fn pairing_token_as_basic_password_200_wrong_token_401() {
    let server = start_server_with_env("secret");
    let port = server.port;

    let pair = request(
        port,
        "POST",
        "/api/pair",
        Some("{}"),
        &[("Authorization", "Basic b3BlbmNvZGU6c2VjcmV0")], // opencode:secret
    );
    assert_eq!(pair.status, 200, "POST /api/pair body: {}", pair.body);
    let code = extract_string_field(&pair.body, "code");

    let connect = get(port, &format!("/auth/connect/{code}"));
    assert_eq!(connect.status, 200, "GET /auth/connect/{{code}} body: {}", connect.body);
    let token = extract_string_field(&connect.body, "token");

    let issued = request(
        port,
        "GET",
        "/api/info",
        None,
        &[("Authorization", &basic_auth(&format!("opencode:{token}")))],
    );
    assert_eq!(issued.status, 200, "issued pairing token body: {}", issued.body);

    let wrong = request(
        port,
        "GET",
        "/api/info",
        None,
        &[("Authorization", &basic_auth("opencode:wrong-token-not-issued"))],
    );
    assert_eq!(wrong.status, 401, "wrong pairing token body: {}", wrong.body);
    assert_contains(&wrong.body, "\"_tag\":\"UnauthorizedError\"", "wrong token _tag");
}

// --- integration OAuth connect/status (active) ---

/// Upstream `fetch.test.ts:446-468` (helper `connectOpenAI` :179-206):
/// `POST /api/integration/openai/connect/oauth` -> 200 `{data:{attemptID,url}}`
/// where `url` carries a `redirect_uri` to a local (127.0.0.1) callback.
/// Upstream asserts the concrete provider-redirect ports 1455 (:455) and
/// the 1457 fallback (:468) — those ports are provider-redirect targets
/// and are NOT asserted here: the callback-server design (subagent 23) is
/// still pending in routes, so this asserts tolerantly (200 + `data`
/// envelope + non-empty `attemptID`/`url` field; `url` value unchecked).
/// Sends upstream's `{methodID:"chatgpt-browser"}` (:203).
#[test]
fn integration_oauth_connect_openai_200_attempt_id() {
    let server = start_server();
    let resp = post(
        server.port,
        "/api/integration/openai/connect/oauth",
        "{\"methodID\":\"chatgpt-browser\"}",
    );
    assert_eq!(resp.status, 200, "openai oauth connect body: {}", resp.body);
    assert_contains(&resp.body, "\"data\":{", "oauth connect envelope");
    let attempt_id = extract_string_field(&resp.body, "attemptID");
    assert!(!attempt_id.is_empty(), "attemptID must not be empty: {}", resp.body);
    assert_contains(
        &resp.body,
        "\"url\":\"",
        "oauth connect url field (value unchecked, callback pending)",
    );
}

/// Upstream `fetch.test.ts:446+` OAuth cases + spec
/// `IntegrationAttemptNotFoundErrorEncoded`: GET status for an unknown
/// attempt -> 404 `{_tag,integrationID,attemptID,message}`.

#[test]
fn integration_oauth_status_unknown_attempt_404_attempt_not_found() {
    let server = start_server();
    let resp = get(server.port, "/api/integration/openai/connect/oauth/attempt_unknown_oauth");
    assert_eq!(resp.status, 404, "unknown oauth attempt body: {}", resp.body);
    assert_contains(&resp.body, "\"_tag\":\"IntegrationAttemptNotFoundError\"", "unknown attempt _tag");
    assert_contains(&resp.body, "\"integrationID\":\"openai\"", "unknown attempt integrationID");
    assert_contains(&resp.body, "\"attemptID\":\"attempt_unknown_oauth\"", "unknown attempt attemptID");
    assert_contains(
        &resp.body,
        "\"message\":\"Integration attempt not found: attempt_unknown_oauth\"",
        "unknown attempt message",
    );
}

/// Upstream `integration-oauth.test.ts` (2.6): OAuth attempts outlive
/// plugin registration reloads, so status/cancel no longer require the
/// integration to remain registered. An unknown integration/attempt pair
/// is an attempt-not-found, not IntegrationNotFoundError.
#[test]
fn integration_oauth_attempt_status_survives_missing_registration() {
    let server = start_server();
    let resp = get(server.port, "/api/integration/plugin_removed/connect/oauth/attempt_missing");
    assert_eq!(resp.status, 404, "missing integration oauth status body: {}", resp.body);
    assert_contains(
        &resp.body,
        "\"_tag\":\"IntegrationAttemptNotFoundError\"",
        "oauth status attempts before registration check",
    );
    assert_contains(
        &resp.body,
        "\"integrationID\":\"plugin_removed\"",
        "oauth status echoes integrationID",
    );
    let cancel = delete(server.port, "/api/integration/plugin_removed/connect/oauth/attempt_missing");
    assert_eq!(cancel.status, 404, "missing integration oauth cancel body: {}", cancel.body);
    assert_contains(
        &cancel.body,
        "\"_tag\":\"IntegrationAttemptNotFoundError\"",
        "oauth cancel attempts before registration check",
    );
}

/// Upstream `auth.test.ts:11-30` + `remote-access.test.ts:61-68`: server
/// session tokens (as Basic password) are accepted until password rotation.
/// Rewritten via `start_server_with_env` + the pair flow (helpers exist):
/// the password-authenticated owner creates a code (POST /api/pair), the
/// unauthenticated client redeems it (GET /auth/connect/{code} -> bare
/// PairingSession `{token}` for this harness), and the issued token is
/// then accepted as the Basic password on /api/* — on a second route too
/// — while the configured password still works and a fabricated token
/// is 401. ACTIVE and passing (middleware accepts
/// `pairing.validate_token`); see `pairing_token_as_basic_password_*`.
#[test]
fn basic_auth_session_token_accepted() {
    let server = start_server_with_env("secret");
    let port = server.port;

    let pair = request(
        port,
        "POST",
        "/api/pair",
        Some("{}"),
        &[("Authorization", "Basic b3BlbmNvZGU6c2VjcmV0")], // opencode:secret
    );
    assert_eq!(pair.status, 200, "POST /api/pair body: {}", pair.body);
    let code = extract_string_field(&pair.body, "code");

    let connect = get(port, &format!("/auth/connect/{code}"));
    assert_eq!(connect.status, 200, "GET /auth/connect/{{code}} body: {}", connect.body);
    let token = extract_string_field(&connect.body, "token");

    let issued = request(
        port,
        "GET",
        "/api/info",
        None,
        &[("Authorization", &basic_auth(&format!("opencode:{token}")))],
    );
    assert_eq!(issued.status, 200, "issued session token body: {}", issued.body);

    // Token also passes on a second /api route, and the configured
    // password still works alongside it (rotation not yet done).
    let second = request(
        port,
        "GET",
        "/api/permission/saved",
        None,
        &[("Authorization", &basic_auth(&format!("opencode:{token}")))],
    );
    assert_eq!(second.status, 200, "session token on saved list body: {}", second.body);

    let password = request(
        port,
        "GET",
        "/api/info",
        None,
        &[("Authorization", "Basic b3BlbmNvZGU6c2VjcmV0")], // opencode:secret
    );
    assert_eq!(password.status, 200, "password alongside token body: {}", password.body);

    let fabricated = request(
        port,
        "GET",
        "/api/info",
        None,
        &[("Authorization", &basic_auth("opencode:1893456000.abc"))],
    );
    assert_eq!(fabricated.status, 401, "fabricated session token body: {}", fabricated.body);
    assert_contains(&fabricated.body, "\"_tag\":\"UnauthorizedError\"", "fabricated token _tag");
}

/// Upstream `request-site.test.ts:38-60`: cross-site API calls are 403 —
/// here a POST whose Origin mismatches the built-in Host header
/// (`127.0.0.1:<port>`), and a POST carrying only
/// `Sec-Fetch-Site: cross-site`. Allowed origins and media/no-cors dests
/// pass (see `native_and_same_origin_clients_pass`).
#[test]
fn request_site_cross_site_post_403() {
    let server = start_server();

    let origin_mismatch = request(
        server.port,
        "POST",
        "/api/session",
        Some("{}"),
        &[("Origin", "https://evil.example.com"), ("Sec-Fetch-Site", "cross-site")],
    );
    assert_eq!(origin_mismatch.status, 403, "cross-site Origin POST body: {}", origin_mismatch.body);
    assert_contains(
        &origin_mismatch.body,
        "Cross-site requests to the API are not allowed",
        "cross-site message",
    );

    // navigate mode from cross-site is always rejected (request-site.ts)
    let navigate = request(
        server.port,
        "POST",
        "/api/session",
        Some("{}"),
        &[("Sec-Fetch-Site", "cross-site"), ("Sec-Fetch-Mode", "navigate")],
    );
    assert_eq!(navigate.status, 403, "cross-site navigate POST body: {}", navigate.body);
}

/// Upstream `remote-access.test.ts:54-69`: pair-deny policy refuses pairing
/// and session/cookie remote access with 403 ForbiddenError, while a local
/// password Basic auth still wins and passes. Password env at spawn now
/// exists (`start_server_with_env`), but there is no remote-access-off
/// config/env knob or pair-policy wiring in `src/` yet (verified: pair
/// with the password returns 200), so this stays ignored.
#[test]
fn remote_access_pair_policy_deny_403() {
    let server = start_server_with_env("secret");
    let port = server.port;
    let pre_pair = request(
        port,
        "POST",
        "/api/pair",
        Some("{}"),
        &[("Authorization", "Basic b3BlbmNvZGU6c2VjcmV0")],
    );
    assert_eq!(pre_pair.status, 200, "pre-policy pair body: {}", pre_pair.body);
    let code = extract_string_field(&pre_pair.body, "code");
    let connect = get(port, &format!("/auth/connect/{code}"));
    assert_eq!(connect.status, 200, "pre-policy pair redeem body: {}", connect.body);
    let token = extract_string_field(&connect.body, "token");
    // Managed-policy deny for experimental.server.pair (upstream
    // remote-access.ts): written post-spawn; pair gate loads config
    // per request.
    std::fs::write(
        server.directory.join("opencode.json"),
        r#"{"policies":[{"action":"experimental.server.pair","resource":"*","effect":"deny"}]}"#,
    )
    .expect("write pair policy config");
    let pair = request(
        port,
        "POST",
        "/api/pair",
        Some("{}"),
        &[("Authorization", "Basic b3BlbmNvZGU6c2VjcmV0")],
    );
    assert_eq!(pair.status, 403, "pair deny body: {}", pair.body);
    assert_contains(&pair.body, "\"_tag\":\"ForbiddenError\"", "pair deny _tag");
    assert_contains(
        &pair.body,
        "Blocked by configuration policy: remote access is turned off",
        "pair deny message",
    );

    // A paired session token is refused even locally under the deny policy.
    let paired = request(
        port,
        "GET",
        "/api/info",
        None,
        &[("Authorization", &basic_auth(&format!("opencode:{token}")))],
    );
    assert_eq!(paired.status, 403, "paired session under deny body: {}", paired.body);
    assert_contains(&paired.body, "\"_tag\":\"ForbiddenError\"", "paired deny _tag");

    // Legacy pairing cookies are unauthenticated (401), while an explicit
    // Basic password sign-in wins regardless of a leftover cookie.
    let legacy_cookie = format!("opencode_session_{port}={token}");
    let cookie_only = request(port, "GET", "/api/info", None, &[("Cookie", legacy_cookie.as_str())]);
    assert_eq!(cookie_only.status, 401, "legacy cookie under deny body: {}", cookie_only.body);
    assert_contains(&cookie_only.body, "\"_tag\":\"UnauthorizedError\"", "legacy cookie 401 tag");

    let local_with_cookie = request(
        port,
        "GET",
        "/api/info",
        None,
        &[("Authorization", "Basic b3BlbmNvZGU6c2VjcmV0"), ("Cookie", legacy_cookie.as_str())],
    );
    assert_eq!(
        local_with_cookie.status, 200,
        "local password wins with leftover cookie body: {}",
        local_with_cookie.body
    );
    let local = request(port, "GET", "/api/info", None, &[("Authorization", "Basic b3BlbmNvZGU6c2VjcmV0")]);
    assert_eq!(local.status, 200, "local password wins body: {}", local.body);
}

/// Round 48: Rust-owned `remoteAccessDenied` report through the env-gated
/// seam (`remote-access.test.ts` leg 3, `ServerProcess.start`): deny policy
/// -> exact upstream message, no policy -> null, seams-off server -> 404.
#[test]
fn remote_access_denied_seam_reports_policy() {
    let server = start_server_with_test_seams();
    let plain = request(server.port, "POST", "/__rust_shim/remote_access_denied", Some("{}"), &[]);
    assert_eq!(plain.status, 200, "denied seam (allow) body: {}", plain.body);
    assert_contains(&plain.body, "\"denied\":null", "denied seam allow null");

    std::fs::write(
        server.directory.join("opencode.json"),
        r#"{"policies":[{"action":"experimental.server.pair","resource":"*","effect":"deny"}]}"#,
    )
    .expect("write pair policy config");
    let denied = request(server.port, "POST", "/__rust_shim/remote_access_denied", Some("{}"), &[]);
    assert_eq!(denied.status, 200, "denied seam (deny) body: {}", denied.body);
    assert_contains(
        &denied.body,
        "Blocked by configuration policy: remote access is turned off",
        "denied seam deny message",
    );

    // Drop the seams server first: Server holds the suite SERIAL guard for
    // its lifetime, so a second spawn while it lives would deadlock.
    drop(server);
    let gated = start_server();
    let off = request(gated.port, "POST", "/__rust_shim/remote_access_denied", Some("{}"), &[]);
    // Non-API fallback: POST to an unmounted seam path is 405.
    assert_eq!(off.status, 405, "denied seam seams-off body: {}", off.body);
}

/// Round 51: Rust-owned `ServerAuth` operations through the env-gated
/// `auth` seam (`auth.test.ts`): required/authorized, session issue/
/// verify (stamp, rotation, tamper, past-minted), file tickets
/// (expiry/path/tamper/rotation/cross-domain), empty-password and
/// non-canonical stamp rejection.
#[test]
fn auth_seam_cases() {
    let server = start_server_with_test_seams();
    let call = |body: &str| request(server.port, "POST", "/__rust_shim/auth", Some(body), &[]);
    let now = 1_700_000_000_000i64;

    let required = call(r#"{"op":"required","password":"secret"}"#);
    assert_contains(&required.body, "\"result\":true", "required secret");
    let required_empty = call(r#"{"op":"required","password":""}"#);
    assert_contains(&required_empty.body, "\"result\":false", "required empty string");
    let required_none = call(r#"{"op":"required","password":null}"#);
    assert_contains(&required_none.body, "\"result\":false", "required none");

    let authorized = call(
        r#"{"op":"authorized","username":"opencode","presentedPassword":"secret","configUsername":"opencode","configPassword":"secret"}"#,
    );
    assert_contains(&authorized.body, "\"result\":true", "authorized fixed username");
    let wrong_user =
        call(r#"{"op":"authorized","username":"root","presentedPassword":"secret","configUsername":"opencode","configPassword":"secret"}"#);
    assert_contains(&wrong_user.body, "\"result\":false", "authorized wrong username");

    let issued = call(&format!(r#"{{"op":"issue_session","configPassword":"secret","nowMs":{now}}}"#));
    assert_eq!(issued.status, 200, "issue session body: {}", issued.body);
    let token = {
        let start = issued.body.find("\"token\":\"").expect("token field") + "\"token\":\"".len();
        let end = issued.body[start..].find('"').expect("token end") + start;
        issued.body[start..end].to_string()
    };
    let stamp: i64 = token.split('.').next().unwrap().parse().unwrap();
    assert_eq!(stamp, now / 1000 + 34_560_000, "session stamp future seconds");
    let verified = call(&format!(r#"{{"op":"verify_session","token":"{token}","configPassword":"secret"}}"#));
    assert_contains(&verified.body, "\"result\":true", "verify session");
    let rotated = call(&format!(r#"{{"op":"verify_session","token":"{token}","configPassword":"other"}}"#));
    assert_contains(&rotated.body, "\"result\":false", "rotated password revokes");
    let tampered = call(&format!(
        r#"{{"op":"verify_session","token":"{token}x","configPassword":"secret"}}"#
    ));
    assert_contains(&tampered.body, "\"result\":false", "tampered session");
    let as_password = call(&format!(
        r#"{{"op":"authorized","username":"opencode","presentedPassword":"{token}","configUsername":"opencode","configPassword":"secret"}}"#
    ));
    assert_contains(&as_password.body, "\"result\":true", "session token as password");
    let no_issue = call(r#"{"op":"issue_session","configPassword":null,"nowMs":1700000000000}"#);
    assert_contains(&no_issue.body, "\"token\":null", "issue with no password is null");
    for bad in [format!(" {token}"), format!("+{token}"), format!("0x{token}")] {
        let rejected = call(&format!(
            r#"{{"op":"verify_session","token":"{}","configPassword":"secret"}}"#,
            bad.replace('"', "'")
        ));
        assert_contains(&rejected.body, "\"result\":false", "non-canonical stamp rejected: {bad}");
    }

    let file = call(&format!(
        r#"{{"op":"issue_file_ticket","configPassword":"secret","path":"gpu:~/clip.mp4","nowMs":{now}}}"#
    ));
    assert_eq!(file.status, 200, "issue file ticket body: {}", file.body);
    let ticket = {
        let start = file.body.find("\"ticket\":\"").expect("ticket field") + "\"ticket\":\"".len();
        let end = file.body[start..].find('"').expect("ticket end") + start;
        file.body[start..end].to_string()
    };
    assert_contains(
        &file.body,
        &format!("\"expires\":{}", (now / 1000 + 3600) * 1000),
        "file ticket expires ms",
    );
    let verify_file = |ticket: &str, path: &str, pw: &str, at: i64| {
        call(&format!(
            r#"{{"op":"verify_file_ticket","ticket":"{ticket}","path":"{path}","configPassword":"{pw}","nowMs":{at}}}"#
        ))
    };
    assert_contains(
        &verify_file(&ticket, "gpu:~/clip.mp4", "secret", now).body,
        "\"result\":true",
        "verify file same path",
    );
    assert_contains(
        &verify_file(&ticket, "gpu:~/other.mp4", "secret", now).body,
        "\"result\":false",
        "verify file other path",
    );
    assert_contains(
        &verify_file(&ticket, "gpu:~/clip.mp4", "secret", (now / 1000 + 3600) * 1000).body,
        "\"result\":false",
        "verify file at expiry",
    );
    assert_contains(
        &verify_file(&ticket, "gpu:~/clip.mp4", "other", now).body,
        "\"result\":false",
        "verify file rotated",
    );
    let cross = call(&format!(
        r#"{{"op":"verify_session","token":"{ticket}","configPassword":"secret"}}"#
    ));
    assert_contains(&cross.body, "\"result\":false", "file ticket is not a session");
    let cross2 = verify_file(&token, "gpu:~/clip.mp4", "secret", now);
    assert_contains(&cross2.body, "\"result\":false", "session is not a file ticket");

    let bad_op = call(r#"{"op":"explode"}"#);
    assert_eq!(bad_op.status, 400, "unknown op body: {}", bad_op.body);
}

/// Round 51: Rust-owned defect induction through the env-gated `defect`
/// seam (`defect-response.test.ts` legs 1-2): TEMP shadow makes the
/// session read fail into the generic 500; drop restores 200; page cap
/// makes the large prompt write answer exactly Storage is full.
#[test]
fn defect_seam_shadow_and_page_cap() {
    let server = start_server_with_test_seams();
    let created = request(server.port, "POST", "/api/session", Some("{}"), &[]);
    assert_eq!(created.status, 200, "create session body: {}", created.body);
    let session_id = {
        let start = created.body.find("\"id\":\"").expect("session id") + "\"id\":\"".len();
        let end = created.body[start..].find('"').expect("id end") + start;
        created.body[start..end].to_string()
    };

    let shadow = request(
        server.port,
        "POST",
        "/__rust_shim/defect",
        Some(r#"{"sql":"CREATE TEMP TABLE session_v2 (shadow text)"}"#),
        &[],
    );
    assert_eq!(shadow.status, 204, "shadow seam body: {}", shadow.body);
    let read = request(server.port, "GET", &format!("/api/session/{session_id}"), None, &[]);
    assert_eq!(read.status, 500, "shadowed read body: {}", read.body);
    assert_contains(&read.body, "\"_tag\":\"UnknownError\"", "shadowed read tag");
    assert_contains(
        &read.body,
        "Server failed to handle the request. Check server logs for details.",
        "shadowed read generic message",
    );
    let drop_seam = request(
        server.port,
        "POST",
        "/__rust_shim/defect",
        Some(r#"{"sql":"DROP TABLE temp.session_v2"}"#),
        &[],
    );
    assert_eq!(drop_seam.status, 204, "drop seam body: {}", drop_seam.body);
    let restored = request(server.port, "GET", &format!("/api/session/{session_id}"), None, &[]);
    assert_eq!(restored.status, 200, "restored read body: {}", restored.body);

    let cap = request(
        server.port,
        "POST",
        "/__rust_shim/defect",
        Some(r#"{"sql":"PRAGMA max_page_count = 1"}"#),
        &[],
    );
    assert_eq!(cap.status, 204, "pragma seam body: {}", cap.body);
    let large = "x".repeat(60_000);
    let prompt = request(
        server.port,
        "POST",
        &format!("/api/session/{session_id}/prompt"),
        Some(&format!(r#"{{"text":"{large}"}}"#)),
        &[],
    );
    assert_eq!(prompt.status, 500, "capped prompt body: {}", prompt.body);
    assert_contains(&prompt.body, "\"_tag\":\"UnknownError\"", "capped prompt tag");
    assert_contains(
        &prompt.body,
        "\"message\":\"Storage is full\"",
        "capped prompt storage-full message",
    );

    let rejected = request(
        server.port,
        "POST",
        "/__rust_shim/defect",
        Some(r#"{"sql":"DROP TABLE sessions"}"#),
        &[],
    );
    assert_eq!(rejected.status, 400, "unallowlisted sql body: {}", rejected.body);
}

/// Upstream `defect-response.test.ts:67-80` + `schema-error.test.ts:42-48`:
/// handler defects / response-encoding failures are 500 UnknownError with an
/// `err_*` ref instead of an empty body. Upstream induces them in-process
/// (`PRAGMA max_page_count` SQLITE_FULL, per-connection TEMP shadow table,
/// fake `Generate` returning `42`) — none reproducible black-box here.
/// Wire analogue probed against the binary: a handler storage failure
/// (fs write onto an existing directory) must surface the same shape.
/// Candidates that do NOT produce it: malformed JSON -> 400, oversized
/// body -> 413, invalid-UTF-8 path -> 400, read-only/locked DB -> still
/// 200 (sessions are memory-backed; startup RO DB exits pre-HTTP).
#[test]
fn defect_500_unknown_error_shape() {
    let server = start_server();
    std::fs::create_dir(server.directory.join("defect-target")).expect("create fs-write target dir");

    let resp = post(server.port, "/api/experimental/fs/write?path=defect-target", "hello");
    assert_eq!(resp.status, 500, "defect body: {}", resp.body);
    assert_contains(&resp.body, "\"_tag\":\"UnknownError\"", "defect _tag");
    assert_contains(&resp.body, "\"ref\":\"err_", "defect ref prefix");
    assert_contains(&resp.body, "\"message\":\"", "defect message");
    // r37-2: strict upstream ref shape (was prefix-only) + bare defect
    // body (no `data` envelope), mirroring legs 1/2's `toEqual` bodies.
    assert_err_ref_shape(&resp.body, "defect");
    assert!(
        !resp.body.contains("\"data\":"),
        "defect body must be bare, no data envelope: {}",
        resp.body
    );

    // Server survives the defect and keeps serving valid writes.
    let ok = post(server.port, "/api/experimental/fs/write?path=ok.txt", "hello");
    assert_eq!(ok.status, 200, "valid write after defect body: {}", ok.body);
    let info = get(server.port, "/api/info");
    assert_eq!(info.status, 200, "server must survive defect: {}", info.body);
}

/// Upstream `defect-response.test.ts:82`: unknown `/api/*` routes are 404.
/// ACTIVE and passing since the src `/api/*` fallback fix: unmatched
/// `/api/*` GET -> 404 `{"_tag":"NotFoundError","message":"Unknown API
/// route: /api/does-not-exist"}` (verified against the current binary,
/// unauthenticated and password-authenticated), while unmatched non-API
/// paths still serve the SPA shell (see
/// `unknown_non_api_route_serves_spa_fallback`).
#[test]
fn unknown_api_route_404() {
    let server = start_server();
    let resp = get(server.port, "/api/does-not-exist");
    assert_eq!(resp.status, 404, "unknown api route body: {}", resp.body);
    assert_contains(&resp.body, "\"_tag\":\"NotFoundError\"", "unknown api _tag");
    assert_contains(
        &resp.body,
        "\"message\":\"Unknown API route: /api/does-not-exist\"",
        "unknown api message",
    );
    assert!(
        !resp.body.trim_start().starts_with("<!doctype"),
        "unknown /api route must not serve the SPA fallback, got: {}",
        &resp.body.chars().take(120).collect::<String>()
    );
}

// --- defect-response wire legs completion (r37-2; docs/r37-defect-legs.md) ---
//
// Upstream `defect-response.test.ts` boots in-process with
// `Database.Service` access (`:25`) and seeds per-connection state
// (`PRAGMA max_page_count = 1` `:55`, `CREATE TEMP TABLE session_v2`
// `:72/:94`) on the server's own SQLite connection — none of that
// crosses to a spawned black-box server (PRAGMA/TEMP are
// per-connection; see r27-defect §2 and r37 doc). The legs below are
// the wire-observable remainder: request-decoding failures answer the
// upstream 400 `InvalidRequestError{kind:"Payload"}` shape
// (`schema-error.test.ts:50-52` contract, same decode class), and
// credential query values never reach the captured server log or the
// defect body on the upstream leg-3 shaped requests.

/// Malformed JSON / typed-wrong payloads on POST routes are 400
/// `InvalidRequestError` with `kind:"Payload"` (upstream
/// `schema-error.test.ts:50-52` decode half; the generate route is
/// upstream's verbatim subject there, prompt/session-create are the
/// defect-file routes). No defect 500, no plain-text extractor body,
/// and the server keeps serving valid requests afterwards.
#[test]
fn defect_malformed_json_post_routes_400_payload_shape() {
    let server = start_server();
    let port = server.port;
    let session = create_session(port);

    let cases: Vec<(String, &str, &str)> = vec![
        ("/api/experimental/generate".to_string(), "{bad", "generate malformed JSON"),
        (
            "/api/experimental/generate".to_string(),
            "{\"prompt\":1}",
            "generate typed-wrong prompt (schema-error.test.ts:50-52 verbatim)",
        ),
        (format!("/api/session/{session}/prompt"), "{bad", "prompt malformed JSON"),
        ("/api/session".to_string(), "{bad", "session create malformed JSON"),
    ];
    for (path, body, label) in cases {
        let resp = post(port, &path, body);
        assert_eq!(resp.status, 400, "{label}: expected 400, body: {}", resp.body);
        assert_contains(&resp.body, "\"_tag\":\"InvalidRequestError\"", label);
        assert_contains(&resp.body, "\"kind\":\"Payload\"", label);
        assert!(
            !resp.body.contains("Failed to parse the request body as JSON"),
            "{label}: must not leak the plain-text extractor rejection: {}",
            resp.body
        );
    }

    // Server survives every decoding failure (valid prompt still works;
    // resume:false keeps it inert under the harness).
    let ok = post(
        port,
        &format!("/api/session/{session}/prompt"),
        "{\"text\":\"hi\",\"resume\":false}",
    );
    assert_eq!(ok.status, 200, "valid prompt after malformed bodies: {}", ok.body);
    let info = get(port, "/api/info");
    assert_eq!(info.status, 200, "server must survive decoding failures: {}", info.body);
}

/// Upstream leg 3 (`defect-response.test.ts:86-105`): credential query
/// values (`ticket=1.secret`, `auth_token=...`) on a defecting session
/// request must not reach the log. Black-box honest remainder: the
/// TEMP-shadow 500 cannot be induced here (per-connection), so this
/// fires the same shaped requests on healthy + defecting routes and
/// asserts the secret values appear in neither the defect body nor
/// the captured server log. The positive assertion (a `request
/// failed` line whose route reads `ticket=REDACTED&auth_token=REDACTED`)
/// is NOT reachable black-box: only the panic / bare-empty-500 paths
/// log a route at all (mapped 500s do not), and neither is inducible
/// over the wire — the redaction function itself is pinned in-crate
/// (`defect_middleware_tests::redacted_route_scrubs_credential_query_values`).
/// See docs/r37-defect-legs.md.
#[test]
fn defect_query_secrets_absent_from_body_and_captured_log() {
    let server = start_server_with_log_capture();
    let port = server.port;
    let session = create_session(port);
    let ticket = "1.secret";
    let auth_token = "b3BlbmNvZGU6c2VjcmV0";
    let secret_query = format!("ticket={ticket}&auth_token={auth_token}");
    std::fs::create_dir(server.directory.join("defect-target")).expect("create fs-write target dir");

    // Healthy leg-3-shaped read: 200 (upstream 500 needs the TEMP shadow).
    let read = get(port, &format!("/api/session/{session}?{secret_query}"));
    assert_eq!(read.status, 200, "session read with secret query body: {}", read.body);
    assert!(!read.body.contains(ticket), "read body must not echo ticket: {}", read.body);
    assert!(!read.body.contains(auth_token), "read body must not echo auth_token: {}", read.body);

    // Defecting route carrying the same query: upstream leg-1/2 shape,
    // and neither secret value in the body.
    let defect = post(
        port,
        &format!("/api/experimental/fs/write?path=defect-target&{secret_query}"),
        "hello",
    );
    assert_eq!(defect.status, 500, "defect write body: {}", defect.body);
    assert_contains(&defect.body, "\"_tag\":\"UnknownError\"", "defect _tag");
    assert_err_ref_shape(&defect.body, "defect");
    assert!(!defect.body.contains(ticket), "defect body must not echo ticket: {}", defect.body);
    assert!(
        !defect.body.contains(auth_token),
        "defect body must not echo auth_token: {}",
        defect.body
    );

    // Raw-target shape (semicolon form from the r32-6 raw legs,
    // ticket-flavoured): on a no-password server the segment reaches
    // routing as the sessionID itself (`{id};ticket=1.secret` is one
    // path segment) -> 404 SessionNotFoundError echoing that id to
    // the caller. The body echo is caller-visible routing, not a
    // log; the log absence asserts below are the leg-3 claim.
    let raw = raw_socket_request(port, "GET", &format!("/api/session/{session};ticket={ticket}"), "");
    assert_eq!(raw.status, 404, "semicolon ticket target body: {}", raw.body);
    assert_contains(&raw.body, "\"_tag\":\"SessionNotFoundError\"", "semicolon ticket _tag");

    // Capture must be live before absence means anything: the startup
    // line is logged before the listener serves readiness. Poll
    // briefly for it, then assert both secret values are absent from
    // everything captured (stdout+stderr).
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut log = server.captured_log();
    while !log.contains("opencode-rust listening") && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
        log = server.captured_log();
    }
    assert!(
        log.contains("opencode-rust listening"),
        "log capture must contain the startup line before absence asserts, got: {log}"
    );
    assert!(!log.contains(ticket), "captured log must not contain ticket value: {log}");
    assert!(!log.contains(auth_token), "captured log must not contain auth_token value: {log}");
    assert!(
        !log.contains(&format!("ticket={ticket}")),
        "captured log must not contain the ticket pair: {log}"
    );
    assert!(
        !log.contains(&format!("auth_token={auth_token}")),
        "captured log must not contain the auth_token pair: {log}"
    );

    // Server still healthy after the defect + rejected target.
    let info = get(port, "/api/info");
    assert_eq!(info.status, 200, "server must survive defect/redacted legs: {}", info.body);
}

// --- handler-policy parity completion (r27-4) ---
//
// Upstream `packages/server/test/handler-policy.test.ts` (43 lines) has
// exactly two tests, importing `missingSession` + `failedMessageDecode`
// from `../src/handlers/session-error`:
//
// 1. `missingSession` (`:8-19`): `Session.NotFoundError{sessionID}` maps
//    to wire `SessionNotFoundError{sessionID, message: "Session not
//    found: {sessionID}"}`. PORTED below as HTTP exact-body pins
//    (`handler_policy_missing_session_exact_body`): the r23-fixed
//    `types::not_found` special-case (`src/types.rs:257`) synthesizes
//    that message on every `not_found(.., "sessionID", ..)` route, so
//    the wire body is pinned byte-exact across three such routes.
//    (Same helper unit-pinned in `types::not_found_session_exact_keys`
//    and the diff seam `SessionDiffError::to_wire` in `src/session.rs`.)
// 2. `failedMessageDecode` (`:21-43`): `Session.MessageDecodeError`
//    maps to `UnknownError{message: "Unexpected server error...",
//    ref: ^err_[0-9a-f]{8}$}` plus an error log line
//    `"failed to decode session message"` annotated
//    `{ref, sessionID, messageID}` (same ref in both). BLOCKED at the
//    HTTP wire seam in this harness, honestly not faked: no production
//    route surfaces `types::message_decode_error_body` (grep: only
//    `types.rs`/`session.rs` tests + the `session::` re-export call
//    it); the one wired decode site (`db_messages_with_rowids`,
//    `src/session.rs:1031`) logs via `log_message_decode_failure` but
//    preserves its infallible `Value::Null` fallback, so no
//    `UnknownError` body ever reaches a client. Seeding a corrupt
//    `data_json` row black-box is also infeasible here: integration
//    tests have no rusqlite dev-dependency and no test in `tests/*`
//    seeds sqlite directly (restart-on-same-DB is the only pattern).
//    The feasible seam is the in-crate unit mirror already landed in
//    r25 and re-verified this round: `session.rs`
//    `handler_policy_parity_tests` (body exact, ref shape) +
//    `types.rs` `message_decode_error_body_exact_keys_and_message` +
//    `corrupt_stored_message_falls_back_to_null`. Residual gap: the
//    upstream log-message/annotation equality asserts are NOT captured
//    in Rust (no tracing subscriber in unit tests; the helper call is
//    pinned only as presence/no-panic) — log capture remains blocked.
//
// Other `handlers/session-error.ts` exports, for completeness: the
// upstream test file does not exercise them, but `missingMessage`
// (`MessageNotFoundError{sessionID, messageID, message}`) has a live
// HTTP seam and is pinned below
// (`handler_policy_missing_message_exact_body`). `skillLoadFailed` and
// `failedSnapshot` have no Rust analogue in `src/` (grep:
// `SkillLoadError`/`skill_load`/`failed_snapshot` empty) and no wire
// seam — blocked, documented, not ported.

/// Upstream `handler-policy.test.ts:8-19` (`missingSession`,
/// `handlers/session-error.ts:7-12`): unknown session -> 404 with the
/// exact body `{"_tag":"SessionNotFoundError","message":"Session not
/// found: {id}","sessionID":"{id}"}` (no envelope, no extra keys;
/// `err_body` emits `_tag`/`message`/extra and both B-tree-sorted and
/// insertion orders coincide here). Pinned on three independent
/// `not_found`/`err_body` routes: session shell, revert-clear, and
/// message-get (unknown-session check first).
#[test]
fn handler_policy_missing_session_exact_body() {
    let server = start_server();
    let id = "ses_missing_handler_policy";
    let expected = format!("{{\"_tag\":\"SessionNotFoundError\",\"message\":\"Session not found: {id}\",\"sessionID\":\"{id}\"}}");

    let shell = post(server.port, &format!("/api/session/{id}/shell"), "{}");
    assert_eq!(shell.status, 404, "missing-session shell body: {}", shell.body);
    assert_eq!(shell.body.trim(), expected, "missing-session shell exact body");

    let revert = delete(server.port, &format!("/api/session/{id}/revert"));
    assert_eq!(revert.status, 404, "missing-session revert-clear body: {}", revert.body);
    assert_eq!(revert.body.trim(), expected, "missing-session revert-clear exact body");

    let message_get = get(server.port, &format!("/api/session/{id}/message/msg_any"));
    assert_eq!(message_get.status, 404, "missing-session message-get body: {}", message_get.body);
    assert_eq!(message_get.body.trim(), expected, "missing-session message-get exact body");
}

/// `handlers/session-error.ts:18-24` (`missingMessage`, sibling export
/// not exercised by `handler-policy.test.ts`): known session, unknown
/// message -> 404 `MessageNotFoundError{sessionID, messageID, message:
/// "Message not found: {messageID}"}` via the message-get route
/// (`err_status` + `err_body`, bare, no `data` envelope). Field order
/// is not pinned (sorted vs insertion order differ for `messageID`
/// vs `sessionID`); the four fields and exact message are.
#[test]
fn handler_policy_missing_message_exact_body() {
    let server = start_server();
    let session = create_session(server.port);

    let resp = get(server.port, &format!("/api/session/{session}/message/msg_missing_handler"));
    assert_eq!(resp.status, 404, "missing-message body: {}", resp.body);
    assert_contains(&resp.body, "\"_tag\":\"MessageNotFoundError\"", "missing message _tag");
    assert_contains(&resp.body, &format!("\"sessionID\":\"{session}\""), "missing message sessionID");
    assert_contains(&resp.body, "\"messageID\":\"msg_missing_handler\"", "missing message messageID");
    assert_contains(
        &resp.body,
        "\"message\":\"Message not found: msg_missing_handler\"",
        "missing message message",
    );
    assert!(
        !resp.body.contains("\"data\""),
        "missing message must be bare, no envelope: {}",
        resp.body
    );
}

// --- raw request-target guard (r32-6; upstream process.test.ts T4) ---
//
// Upstream `rawHttpStatus` (process.test.ts:268-285) writes the
// request-target literally over a fresh TCP connection, because
// fetch/WHATWG-URL would normalize `//`, `%2e%2e`, and `;` before
// sending. The five T4 legs (:298-318, server password `secret`):
// `;`-smuggled ticket -> 401, `%2e%2e` ticket smuggle -> 401,
// `//a:b/api/info` -> 401 unauthenticated / 404 authenticated,
// `//api/info` cross-site navigate -> 403. Below mirrors each leg
// plus the sibling non-origin/malformed forms the same upstream
// `rawRequestURL` dispatch rejects (process.ts:347-354): absolute-form,
// asterisk-form, authority-form, backslash, dot segments, malformed
// percent-encoding. Literal control bytes and relative targets never
// reach the middleware (hyper rejects them 400 at parse time).

/// `Authorization: Basic opencode:secret` header line for raw sends.
const RAW_AUTH: &str = "Authorization: Basic b3BlbmNvZGU6c2VjcmV0\r\n";

/// Sends one literal request head over a fresh TCP connection (the
/// upstream `node:net` write shape) and parses the response.
fn raw_socket_request(port: u16, method: &str, target: &str, extra_headers: &str) -> Resp {
    let raw = format!("{method} {target} HTTP/1.1\r\nHost: {HOST}:{port}\r\n{extra_headers}Connection: close\r\n\r\n");
    raw_socket_bytes(port, raw.as_bytes())
}

fn raw_socket_bytes(port: u16, raw: &[u8]) -> Resp {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream =
        TcpStream::connect_timeout(&addr, Duration::from_secs(2)).unwrap_or_else(|err| panic!("raw connect to {addr} failed: {err}"));
    stream.set_read_timeout(Some(Duration::from_secs(10))).expect("set read timeout");
    stream.set_write_timeout(Some(Duration::from_secs(5))).expect("set write timeout");
    stream
        .write_all(raw)
        .unwrap_or_else(|err| panic!("raw write to {addr} failed: {err}"));
    let bytes = read_response(&mut stream).unwrap_or_else(|err| panic!("raw read from {addr} failed: {err}"));
    parse_response(&bytes).unwrap_or_else(|err| panic!("raw response from {addr} unparseable ({err}): {bytes:02x?}"))
}

fn assert_raw_unauthorized(resp: &Resp, context: &str) {
    assert_eq!(resp.status, 401, "{context}: expected 401, body: {}", resp.body);
    assert_contains(&resp.body, "\"_tag\":\"UnauthorizedError\"", context);
    assert_contains(&resp.body, "\"message\":\"Authentication required\"", context);
    assert_eq!(
        header_value(&resp.headers, "www-authenticate").as_deref(),
        Some("Basic realm=\"Secure Area\""),
        "{context}: missing Basic challenge, headers: {}",
        resp.headers
    );
}

fn assert_raw_not_found(resp: &Resp, context: &str) {
    assert_eq!(resp.status, 404, "{context}: expected 404, body: {}", resp.body);
    assert_contains(&resp.body, "\"_tag\":\"NotFoundError\"", context);
    assert!(
        !resp.body.trim_start().starts_with("<!doctype"),
        "{context}: malformed target must not reach the SPA fallback, body: {}",
        resp.body
    );
}

/// Upstream `process.test.ts:287-320` T4 legs verbatim (password
/// `secret`), plus the non-origin/malformed siblings: unauthenticated
/// -> 401 `UnauthorizedError`, authenticated -> 404, cross-site -> 403.
#[test]
fn raw_target_guard_password_server() {
    let server = start_server_with_env("secret");
    let port = server.port;
    let absolute = format!("http://{HOST}:{port}/api/info");
    let authority = format!("{HOST}:{port}");

    // Unauthenticated: every malformed/non-origin target is 401, even
    // the ticket-smuggling ones (upstream ticket checks key on the
    // parsed URL the guard rejected).
    for (label, method, target) in [
        (
            "T4 leg1 semicolon ticket smuggle",
            "GET",
            "/api/experimental/machine/file/read;path=gpu%3A%2Fetc%2Fpasswd&a=/../read?ticket=1",
        ),
        (
            "T4 leg2 %2e%2e ticket smuggle",
            "GET",
            "/x/%2e%2e/api/experimental/machine/file/read?path=gpu%3A%2Fetc%2Fpasswd&ticket=1",
        ),
        ("T4 leg3 //a:b/api/info", "GET", "//a:b/api/info"),
        ("//api/info plain", "GET", "//api/info"),
        ("absolute-form /api/info", "GET", absolute.as_str()),
        ("asterisk-form GET *", "GET", "*"),
        ("asterisk-form OPTIONS *", "OPTIONS", "*"),
        ("authority-form CONNECT", "CONNECT", authority.as_str()),
        ("backslash /api\\info", "GET", r"/api\info"),
        ("dot segment /./api/info", "GET", "/./api/info"),
        ("dot segment /x/%2e/api/info", "GET", "/x/%2e/api/info"),
        ("semicolon /foo;bar", "GET", "/foo;bar"),
        ("malformed percent /foo%zz", "GET", "/foo%zz"),
        ("malformed percent /api/%2", "GET", "/api/%2"),
    ] {
        let resp = raw_socket_request(port, method, target, "");
        assert_raw_unauthorized(&resp, label);
    }

    // Authenticated: the same targets reach downstream as 404 (T4 leg
    // 4: `//a:b/api/info` + auth -> 404), never the SPA shell and never
    // the normalized route's handler.
    for (label, method, target) in [
        ("T4 leg4 //a:b/api/info auth", "GET", "//a:b/api/info"),
        (
            "T4 leg2 target with auth",
            "GET",
            "/x/%2e%2e/api/experimental/machine/file/read?path=gpu%3A%2Fetc%2Fpasswd&ticket=1",
        ),
        ("//api/info auth", "GET", "//api/info"),
        ("absolute-form /api/info auth", "GET", absolute.as_str()),
        ("asterisk-form GET * auth", "GET", "*"),
        ("authority-form CONNECT auth", "CONNECT", authority.as_str()),
        ("backslash /api\\info auth", "GET", r"/api\info"),
        ("dot segment /./api/info auth", "GET", "/./api/info"),
        ("malformed percent /foo%zz auth", "GET", "/foo%zz"),
        ("malformed percent /api/%zz auth", "GET", "/api/%zz"),
    ] {
        let resp = raw_socket_request(port, method, target, RAW_AUTH);
        assert_raw_not_found(&resp, label);
    }

    // T4 leg 5: `//api/info` + auth + cross-site navigate -> 403. The
    // cross-site rejection also wins unauthenticated (RequestSite wraps
    // the auth dispatch upstream), so it must stay 403, not 401.
    for (label, extra) in [
        (
            "T4 leg5 //api/info auth cross-site",
            format!("{RAW_AUTH}Sec-Fetch-Site: cross-site\r\nSec-Fetch-Mode: navigate\r\n"),
        ),
        (
            "//api/info cross-site noauth",
            "Sec-Fetch-Site: cross-site\r\nSec-Fetch-Mode: navigate\r\n".to_string(),
        ),
    ] {
        let resp = raw_socket_request(port, "GET", "//api/info", &extra);
        assert_eq!(resp.status, 403, "{label}: expected 403, body: {}", resp.body);
        assert_contains(&resp.body, "\"_tag\":\"ForbiddenError\"", label);
    }

    // Clean origin-form is unchanged: known route 200 with auth, SPA
    // shell for unknown non-API paths.
    let info = raw_socket_request(port, "GET", "/api/info", RAW_AUTH);
    assert_eq!(info.status, 200, "clean /api/info auth body: {}", info.body);
    let spa = raw_socket_request(port, "GET", "/nope", RAW_AUTH);
    assert_eq!(spa.status, 200, "clean /nope auth body: {}", spa.body);
    assert!(
        spa.body.starts_with("<!doctype"),
        "clean unknown path keeps the SPA fallback, got: {}",
        &spa.body.chars().take(80).collect::<String>()
    );

    // Parser-level rejections happen before the middleware: literal
    // control bytes and relative targets are hyper 400s.
    for (label, raw) in [
        (
            "control byte in target",
            format!("GET /api/\u{1}info HTTP/1.1\r\nHost: {HOST}:{port}\r\nConnection: close\r\n\r\n").into_bytes(),
        ),
        (
            "relative target",
            format!("GET api/info HTTP/1.1\r\nHost: {HOST}:{port}\r\nConnection: close\r\n\r\n").into_bytes(),
        ),
    ] {
        let resp = raw_socket_bytes(port, &raw);
        assert_eq!(resp.status, 400, "{label}: expected parser 400, body: {}", resp.body);
    }
}

/// No-password mirror: with no server password there is no auth gate,
/// so malformed/non-origin targets take the downstream branch of the
/// T4 legs directly — 404 (never the SPA shell), cross-site still 403,
/// clean paths unchanged.
#[test]
fn raw_target_guard_no_password_server() {
    let server = start_server();
    let port = server.port;
    let absolute = format!("http://{HOST}:{port}/api/info");
    let authority = format!("{HOST}:{port}");

    for (label, method, target) in [
        (
            "T4 leg2 target",
            "GET",
            "/x/%2e%2e/api/experimental/machine/file/read?path=gpu%3A%2Fetc%2Fpasswd&ticket=1",
        ),
        ("T4 leg3 //a:b/api/info", "GET", "//a:b/api/info"),
        ("//api/info plain", "GET", "//api/info"),
        ("absolute-form /api/info", "GET", absolute.as_str()),
        ("asterisk-form GET *", "GET", "*"),
        ("authority-form CONNECT", "CONNECT", authority.as_str()),
        ("backslash /api\\info", "GET", r"/api\info"),
        ("dot segment /x/../api/info", "GET", "/x/../api/info"),
        ("semicolon /foo;bar", "GET", "/foo;bar"),
        ("malformed percent /foo%zz", "GET", "/foo%zz"),
    ] {
        let resp = raw_socket_request(port, method, target, "");
        assert_raw_not_found(&resp, label);
    }

    let cross = raw_socket_request(
        port,
        "GET",
        "//api/info",
        "Sec-Fetch-Site: cross-site\r\nSec-Fetch-Mode: navigate\r\n",
    );
    assert_eq!(
        cross.status, 403,
        "//api/info cross-site (no password): expected 403, body: {}",
        cross.body
    );
    assert_contains(&cross.body, "\"_tag\":\"ForbiddenError\"", "cross-site no-password");

    // Clean origin-form is unchanged without a password too.
    let info = raw_socket_request(port, "GET", "/api/info", "");
    assert_eq!(info.status, 200, "clean /api/info (no password) body: {}", info.body);
    let spa = raw_socket_request(port, "GET", "/nope", "");
    assert_eq!(spa.status, 200, "clean /nope (no password) body: {}", spa.body);
    assert!(
        spa.body.starts_with("<!doctype"),
        "clean unknown path keeps the SPA fallback, got: {}",
        &spa.body.chars().take(80).collect::<String>()
    );
}

// --- defect storage-full legs (r38-3; OPENCODE_RUST_MAX_PAGE_COUNT seam) ---
//
// Upstream leg 1 (`defect-response.test.ts:49-65`) seeds
// `PRAGMA max_page_count = 1` on the server's own connection, which a
// spawned black-box server cannot receive (per-connection pragma;
// r37 blocked list §2). `Db::open` now honours the test-support env
// `OPENCODE_RUST_MAX_PAGE_COUNT` (positive integer only, file DBs,
// after migrations; unset = no-op), so a seeded DB restarted via
// `restart_capped_at_current_size` fails growth writes with real
// `SQLITE_FULL` over the wire. Upstream legs 2/3 (TEMP shadow,
// in-process log capture) stay at their r37 status — only the
// storage-full legs are ported here.

/// Exact upstream storage-full defect body: status 500 and bare
/// `{"_tag":"UnknownError","message":"Storage is full","ref":"err_<8hex>"}`
/// — exact key set/order (serde_json BTree map order coincides with
/// insertion order here), no `data` envelope.
fn assert_storage_full_500(resp: &Resp, context: &str) {
    assert_eq!(resp.status, 500, "{context}: expected 500, body: {}", resp.body);
    assert_err_ref_shape(&resp.body, context);
    let reference = extract_string_field(&resp.body, "ref");
    let expected = format!("{{\"_tag\":\"UnknownError\",\"message\":\"Storage is full\",\"ref\":\"{reference}\"}}");
    assert_eq!(resp.body.trim(), expected, "{context}: exact storage-full body");
}

/// `{"data":{...}}` object substring (std-only info capture for import).
fn data_object(body: &str) -> String {
    let marker = "\"data\":";
    let start = body
        .find(marker)
        .unwrap_or_else(|| panic!("expected a {marker:?} field in body: {body}"))
        + marker.len();
    let end = body
        .rfind('}')
        .unwrap_or_else(|| panic!("unterminated data object in body: {body}"));
    body[start..end].to_string()
}

/// Seed a DB (session + one pending inbox item), capture the session
/// info JSON, then restart capped at the current DB size.
fn capped_seed() -> (Server, String, String) {
    let mut server = start_server();
    let port = server.port;
    let session = create_session(port);
    let seed_prompt = post(
        port,
        &format!("/api/session/{session}/prompt"),
        "{\"text\":\"seed\",\"resume\":false}",
    );
    assert_eq!(seed_prompt.status, 200, "seed prompt body: {}", seed_prompt.body);
    let read = get(port, &format!("/api/session/{session}"));
    assert_eq!(read.status, 200, "seed session read body: {}", read.body);
    let info_json = data_object(&read.body);
    server.restart_capped_at_current_size();
    (server, session, info_json)
}

/// Storage-full leg 1: session create with a huge title fails its
/// synchronous DB upsert -> 500 `UnknownError` "Storage is full",
/// and no session row is created.
#[test]
fn defect_storage_full_session_create_500() {
    let (server, _session, _info) = capped_seed();
    let title = format!("storagefullcreate{}", "x".repeat(60_000));
    let resp = post(server.port, "/api/session", &format!("{{\"title\":\"{title}\"}}"));
    assert_storage_full_500(&resp, "storage-full session create");

    let list = get(server.port, "/api/session");
    assert_eq!(list.status, 200, "session list after failed create body: {}", list.body);
    assert!(
        !list.body.contains("storagefullcreate"),
        "failed create must not leave a session row: {}",
        list.body
    );
}

/// Upstream leg 1 verbatim (`defect-response.test.ts:57-63`): prompt
/// with 60k text -> 500 exactly `{UnknownError, "Storage is full",
/// ref:/^err_[0-9a-f]{8}$/}`, nothing queued.
///
/// Divergence from the r28 async path, probed against the capped
/// binary: the HTTP prompt handler's checked enqueue
/// (`enqueue_with_id_checked`) persists the inbox item first and
/// propagates `SQLITE_FULL` synchronously, so the async
/// `push_message` annotation (`error.message: "Storage is full"` on
/// the RAM copy, pinned in-crate by
/// `session::storage_full_push_message_annotates_async_copy`) never
/// runs for a large prompt — matching upstream's synchronous 500.
/// (A moderate prompt whose inbox row fits but whose stored
/// user-message row does not would annotate the RAM copy, but the
/// user-message wire projection drops `error`, so that annotation
/// has no stable black-box assertion; the in-crate pin stands.)
#[test]
fn defect_storage_full_prompt_large_500() {
    let (server, session, _info) = capped_seed();
    // Post-restart the prompt handler's RAM-only session check would
    // 404 a DB-only session; PATCH {} loads it into memory via
    // `load_or_get` (its same-size upsert reuses the existing page,
    // so it still succeeds under the cap).
    let patch = patch(server.port, &format!("/api/session/{session}"), "{}");
    assert_eq!(patch.status, 204, "loader patch body: {}", patch.body);

    let large = "x".repeat(60_000);
    let resp = post(
        server.port,
        &format!("/api/session/{session}/prompt"),
        &format!("{{\"text\":\"{large}\"}}"),
    );
    assert_storage_full_500(&resp, "storage-full prompt (upstream leg 1)");

    // Nothing queued for the failed prompt (only the seed item stays).
    let inbox = get(server.port, &format!("/api/session/{session}/inbox"));
    assert_eq!(inbox.status, 200, "inbox after failed prompt body: {}", inbox.body);
    assert!(!inbox.body.contains(&large), "failed prompt must not be queued: {}", inbox.body);

    let info = get(server.port, "/api/info");
    assert_eq!(info.status, 200, "server must survive storage-full prompt: {}", info.body);
}

/// Storage-full leg 3: session import whose settled user message
/// needs new pages fails its transaction -> 500 `UnknownError`
/// "Storage is full", and neither the session nor the message is
/// created.
#[test]
fn defect_storage_full_import_500() {
    let (server, session, info_json) = capped_seed();
    let import_id = "ses_storagefullimport1";
    let info = info_json.replacen(&format!("\"id\":\"{session}\""), &format!("\"id\":\"{import_id}\""), 1);
    assert!(info.contains(import_id), "import info id must be replaced: {info}");
    let huge = "z".repeat(60_000);
    let payload = format!(
        "{{\"info\":{info},\"messages\":[{{\"id\":\"msg_storagefullimport\",\"type\":\"user\",\"text\":\"{huge}\",\"time\":{{\"created\":1}}}}]}}"
    );
    let resp = post(server.port, "/api/experimental/session/import", &payload);
    assert_storage_full_500(&resp, "storage-full import");

    let list = get(server.port, "/api/session");
    assert_eq!(list.status, 200, "session list after failed import body: {}", list.body);
    assert!(
        !list.body.contains(import_id),
        "failed import must not leave a session row: {}",
        list.body
    );
}
