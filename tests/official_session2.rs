//! Round-2 session conformance ports (std-only, black-box HTTP).
//!
//! Upstream sources in `/tmp/opencode/upstream/packages/server/test/`:
//! `message.test.ts`, `session-move-interactions.test.ts`, `session-diff.test.ts`,
//! `session-import.test.ts`, `session-instances.test.ts`,
//! `session-admit-location.test.ts`, `session-form.test.ts`, `session-shell.test.ts`.
//!
//! Helper copied from `tests/conformance.rs` (raw `TcpStream` HTTP/1.1, no
//! external crates), with two adaptations: unique port `14212`, and a
//! header-aware request variant for `x-opencode-directory` (the Rust server
//! does not honour that header yet; see `docs/official-session2-notes.md`).
//!
//! Classification: tests that only assert shapes the Rust binary already
//! serves are active. Tests asserting upstream behaviour Rust lacks are
//! ignore-marked (`pending: …`) with the upstream test cited and an exact
//! src fix pointer. Round 11 flipped the import/admit/diff/move/instances
//! group active (verified `--ignored` vs the existing binary; instances
//! keeps only its HTTP-observable half active — the upstream file's Effect
//! `LayerMap`/plugin/`TestLLM` internals have no black-box equivalent).
//! The two session-shell 503 tests are active (env-gated Rust 503s; see
//! their section note, r48 reclassification in docs/r48-session-diff-seam.md).

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PORT: u16 = 14212;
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
    start_server_with_config(None, &[])
}

/// Variant spawn helper (mirrors `spawn_with_dir` in tests/official_mcp.rs):
/// the base helper creates the server directory empty, so a fixture
/// `opencode.json` must be written before spawn. `config::load` reads
/// `<directory>/opencode.json` (src/config.rs `load`), and both the legacy
/// `command` and native `commands` spellings normalize to a command entry
/// requiring `template` (src/config.rs `migrate_legacy_command` /
/// `normalize_native_command`). Also writes a `.opencode/command/test.md`
/// markdown command so implementations discovering commands from files see
/// the same `test` command.
fn spawn_with_config(opencode_json: &str) -> Server {
    start_server_with_config(
        Some(opencode_json),
        &[(
            ".opencode/command/test.md",
            "---\ndescription: fixture test command\n---\nTestCommandTemplate42 $ARGUMENTS\n",
        )],
    )
}

fn start_server_with_config(opencode_json: Option<&str>, extra_files: &[(&str, &str)]) -> Server {
    start_server_with_config_env(opencode_json, extra_files, &[])
}

fn start_server_no_execution_plane() -> Server {
    start_server_with_config_env(None, &[], &[("OPENCODE_RUST_NO_EXECUTION_PLANE", "1")])
}

fn start_server_with_config_env(opencode_json: Option<&str>, extra_files: &[(&str, &str)], extra_env: &[(&str, &str)]) -> Server {
    let serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let suffix = unique_suffix();
    let directory = std::env::temp_dir().join(format!("opencode-rust-official-session2-{suffix}"));
    std::fs::create_dir_all(&directory).expect("create temp directory for official-session2 server");
    if let Some(content) = opencode_json {
        std::fs::write(directory.join("opencode.json"), content).expect("write fixture opencode.json");
    }
    for (rel, content) in extra_files {
        let path = directory.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create fixture file parent directory");
        }
        std::fs::write(&path, content).expect("write fixture file");
    }
    let db_path = std::env::temp_dir().join(format!("opencode-rust-official-session2-{suffix}.db"));

    let child = Command::new(env!("CARGO_BIN_EXE_opencode-rust"))
        .env("OPENCODE_RUST_PORT", PORT.to_string())
        .env("OPENCODE_RUST_HOST", HOST)
        .env("OPENCODE_RUST_DB", &db_path)
        .env("OPENCODE_RUST_DIRECTORY", &directory)
        .envs(extra_env.iter().copied())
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

/// Spawn a server with an isolated `XDG_DATA_HOME` (inside the server temp
/// dir, removed with it on drop) and explicit `OPENCODE_FLAGS`, mirroring
/// upstream `scratch.test.ts`'s `Flag.Overrides` + temp global layer.
fn start_scratch_server(flags: &str) -> Server {
    let serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let suffix = unique_suffix();
    let directory = std::env::temp_dir().join(format!("opencode-rust-official-session2-{suffix}"));
    std::fs::create_dir_all(&directory).expect("create temp directory for scratch server");
    let db_path = std::env::temp_dir().join(format!("opencode-rust-official-session2-{suffix}.db"));
    let data_home = directory.join(".xdg-data");
    let child = Command::new(env!("CARGO_BIN_EXE_opencode-rust"))
        .env("OPENCODE_RUST_PORT", PORT.to_string())
        .env("OPENCODE_RUST_HOST", HOST)
        .env("OPENCODE_RUST_DB", &db_path)
        .env("OPENCODE_RUST_DIRECTORY", &directory)
        .env("OPENCODE_FLAGS", flags)
        .env("XDG_DATA_HOME", &data_home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn opencode-rust scratch server");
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

fn http_request_headers(method: &str, port: u16, path: &str, body: Option<&str>, headers: &[(&str, &str)]) -> (u16, String) {
    try_http_request_with_headers(method, port, path, body, headers).unwrap_or_else(|err| panic!("{method} {path} failed: {err}"))
}

fn http_get(port: u16, path: &str) -> (u16, String) {
    http_request("GET", port, path, None)
}

fn http_post_status_body(port: u16, path: &str, body: &str) -> (u16, String) {
    http_request("POST", port, path, Some(body))
}

fn try_http_request(method: &str, port: u16, path: &str, body: Option<&str>) -> std::io::Result<(u16, String)> {
    try_http_request_with_headers(method, port, path, body, &[])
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
    if body.is_some() {
        request.push_str("Content-Type: application/json\r\n");
        request.push_str(&format!("Content-Length: {}\r\n", payload.len()));
    }
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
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

/// All `"id":"..."` values in order. In message-list bodies these are the
/// message ids (fixtures used below carry no nested ids).
fn ids_in_order(body: &str) -> Vec<String> {
    let marker = "\"id\":\"";
    let mut out = Vec::new();
    let mut pos = 0usize;
    while let Some(rel) = body[pos..].find(marker) {
        let start = pos + rel + marker.len();
        let rest = &body[start..];
        let Some(end) = rest.find('"') else { break };
        let v = &rest[..end];
        // Message ids only: skips nested model ids (e.g. assistant model.id).
        if v.starts_with("msg_") || v.starts_with("ses_") {
            out.push(v.to_string());
        }
        pos = start + end + 1;
    }
    out
}

fn extract_str_field(body: &str, field: &str) -> String {
    let marker = format!("\"{field}\":\"");
    let start = body
        .find(&marker)
        .unwrap_or_else(|| panic!("expected \"{field}\" string field in body: {body}"))
        + marker.len();
    let rest = &body[start..];
    let end = rest
        .find('"')
        .unwrap_or_else(|| panic!("unterminated \"{field}\" field in body: {body}"));
    rest[..end].to_string()
}

/// The `data` object of a create-session response, as raw JSON text.
/// Assumes the compact `{"data":{...}}` envelope the binary emits.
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

fn with_parent_id(info: &str, parent_id: &str) -> String {
    assert!(info.ends_with('}'), "info object must end with }}: {info}");
    format!("{},\"parentID\":\"{parent_id}\"}}", &info[..info.len() - 1])
}

fn fake_id(prefix: &str) -> String {
    format!("{prefix}_{}", unique_suffix().replace('-', "_"))
}

fn temp_subdir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("opencode-rust-official-session2-{label}-{}", unique_suffix()));
    std::fs::create_dir_all(&dir).expect("create temp subdir");
    dir
}

fn create_session(port: u16, body: &str) -> (String, String) {
    let (status, resp) = http_post_status_body(port, "/api/session", body);
    assert_eq!(status, 200, "POST /api/session body: {resp}");
    let id = extract_id(&resp);
    (id, resp)
}

// ---------------------------------------------------------------------------
// Active: shapes the Rust binary already serves.
// Upstream slices: message.test.ts (empty-list/end-page shape),
// session-form.test.ts (global form list), session-move-interactions.test.ts
// (permission create effect=ask, reply 204) and session-instances.test.ts
// (foreign permission GET -> 404).
// ---------------------------------------------------------------------------

#[test]
fn message_list_get_shapes_active() {
    let server = start_server();
    let port = server.port;
    let (id, created) = create_session(port, "{\"title\":\"Message filtering\"}");
    assert_contains(&created, "\"data\"", "session create wrapper");
    assert_contains(&created, "\"location\"", "session create location");

    let (status, body) = http_get(port, &format!("/api/session/{id}"));
    assert_eq!(status, 200, "GET session body: {body}");
    assert_contains(&body, "\"data\"", "session get wrapper");
    assert_contains(&body, &id, "session get id");

    // Upstream message.test.ts end-page expectation:
    // {data: [], cursor: {previous: null, next: null}}.
    let (status, body) = http_get(port, &format!("/api/session/{id}/message"));
    assert_eq!(status, 200, "GET message list body: {body}");
    assert_contains(&body, "\"data\":[]", "empty message list");
    assert_contains(&body, "\"cursor\"", "message list cursor");
    assert_contains(&body, "\"previous\":null", "message list previous cursor");
    assert_contains(&body, "\"next\":null", "message list next cursor");
}

#[test]
fn global_form_list_shape_active() {
    let server = start_server();
    // src/routes_misc.rs: GET /api/form is a located stub returning [].
    let (status, body) = http_get(server.port, "/api/form");
    assert_eq!(status, 200, "GET /api/form body: {body}");
    assert_contains(&body, "\"data\":[]", "global form list");
    assert_contains(&body, &server.directory.display().to_string(), "global form list location");
}

#[test]
fn global_permission_request_list_shape_active() {
    let server = start_server();
    // src/routes_misc.rs: GET /api/permission/request returns the
    // (fresh-process empty) permission-request store, location-wrapped.
    let (status, body) = http_get(server.port, "/api/permission/request");
    assert_eq!(status, 200, "GET /api/permission/request body: {body}");
    assert_contains(&body, "\"data\":[]", "global permission request list");
    assert_contains(&body, &server.directory.display().to_string(), "permission request location");
}

#[test]
fn session_permission_lifecycle_active() {
    let server = start_server();
    let port = server.port;
    let (session_id, _) = create_session(port, "{}");
    let (other_id, _) = create_session(port, "{}");

    // Upstream move/instances tests expect effect "ask" for a shell permission.
    let (status, body) = http_post_status_body(
        port,
        &format!("/api/session/{session_id}/permission"),
        "{\"action\":\"shell\",\"resources\":[\"pwd\"]}",
    );
    assert_eq!(status, 200, "POST permission body: {body}");
    assert_contains(&body, "\"effect\":\"ask\"", "permission create effect");
    let permission_id = extract_id(&body);

    let (status, body) = http_get(port, &format!("/api/session/{session_id}/permission"));
    assert_eq!(status, 200, "GET permission list body: {body}");
    assert_contains(&body, &permission_id, "permission list id");
    assert_contains(&body, &format!("\"sessionID\":\"{session_id}\""), "permission list sessionID");
    assert_contains(&body, "\"action\":\"shell\"", "permission list action");

    let (status, body) = http_get(port, &format!("/api/session/{session_id}/permission/{permission_id}"));
    assert_eq!(status, 200, "GET permission body: {body}");
    assert_contains(&body, &permission_id, "permission get id");

    // session-instances.test.ts: an id belonging to another session is 404.
    // (Form half covered by `session_instances_http_isolation_active` below.)
    let (status, body) = http_get(port, &format!("/api/session/{other_id}/permission/{permission_id}"));
    assert_eq!(status, 404, "foreign GET permission must be 404, body: {body}");
    assert_contains(&body, "PermissionNotFoundError", "foreign permission tag");

    let (status, body) = http_post_status_body(
        port,
        &format!("/api/session/{session_id}/permission/{permission_id}/reply"),
        "{\"decision\":\"reject\"}",
    );
    assert_eq!(status, 204, "POST permission reply body: {body}");

    let (status, body) = http_get(port, &format!("/api/session/{session_id}/permission"));
    assert_eq!(status, 200, "GET permission list after reply body: {body}");
    assert_contains(&body, "\"data\":[]", "permission list empty after reply");
}

// ---------------------------------------------------------------------------
// Active (round 4): POST /api/session/{id}/move wiring.
// Route + Engine::move_session are being built by the round-4 main/session
// owners per docs/r3-move-notes.md §1 (top-level `{directory}` payload,
// 204 on success, session gate 404 before destination validation, missing /
// non-directory destination 400 InvalidRequestError, children in the same
// workspace moved recursively). This test pins exactly that HTTP contract;
// the per-location interactions test below is active since round 11 (see
// its note on the global-store caveat).
// ---------------------------------------------------------------------------

#[test]
fn session_move_active() {
    let server = start_server();
    let port = server.port;
    let destination = temp_subdir("move-dest");
    let dest_dir = destination.display().to_string();
    // Destination may be canonicalized by the engine; on Linux temp_dir is
    // already canonical, so both spellings normally coincide.
    let dest_canon = std::fs::canonicalize(&destination)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| dest_dir.clone());
    let at_dest =
        |body: &str| body.contains(&format!("\"directory\":\"{dest_dir}\"")) || body.contains(&format!("\"directory\":\"{dest_canon}\""));

    let (session_id, _) = create_session(port, "{\"title\":\"Move parent\"}");
    let (child_id, child_body) = create_session(port, &format!("{{\"parentID\":\"{session_id}\",\"title\":\"Move child\"}}"));
    assert_contains(&child_body, &format!("\"parentID\":\"{session_id}\""), "child parentID before move");

    // Missing destination directory (nonexistent path) -> 400.
    let missing_dir = std::env::temp_dir().join(format!("opencode-rust-official-session2-move-missing-{}", unique_suffix()));
    let missing_dir = missing_dir.display().to_string();
    let (status, body) = http_post_status_body(
        port,
        &format!("/api/session/{session_id}/move"),
        &format!("{{\"directory\":\"{missing_dir}\"}}"),
    );
    assert_eq!(status, 400, "POST move to missing directory body: {body}");
    assert_contains(&body, "InvalidRequestError", "move missing directory tag");

    // Missing `directory` field entirely -> 400 (status only: a typed
    // extractor rejection and InvalidRequestError both surface as 400).
    let (status, body) = http_post_status_body(port, &format!("/api/session/{session_id}/move"), "{}");
    assert_eq!(status, 400, "POST move without directory body: {body}");

    // Missing session (with a valid destination) -> 404, checked first.
    let missing_session = fake_id("ses");
    let (status, body) = http_post_status_body(
        port,
        &format!("/api/session/{missing_session}/move"),
        &format!("{{\"directory\":\"{dest_dir}\"}}"),
    );
    assert_eq!(status, 404, "POST move missing session body: {body}");
    assert_contains(&body, "SessionNotFoundError", "move missing session tag");
    assert_contains(&body, &missing_session, "move missing sessionID");

    // Successful move -> 204, then location.directory is the absolute dest.
    let (status, body) = http_post_status_body(
        port,
        &format!("/api/session/{session_id}/move"),
        &format!("{{\"directory\":\"{dest_dir}\"}}"),
    );
    assert_eq!(status, 204, "POST move body: {body}");

    let (status, body) = http_get(port, &format!("/api/session/{session_id}"));
    assert_eq!(status, 200, "GET moved session body: {body}");
    assert_contains(&body, &session_id, "moved session id");
    assert!(
        body.contains(&format!("\"location\":{{\"directory\":\"{dest_dir}\""))
            || body.contains(&format!("\"location\":{{\"directory\":\"{dest_canon}\"")),
        "session location.directory must be absolute dest {dest_dir:?} (canon {dest_canon:?}): {body}"
    );

    // Children in the same workspace move too.
    let (status, body) = http_get(port, &format!("/api/session/{child_id}"));
    assert_eq!(status, 200, "GET moved child body: {body}");
    assert_contains(&body, &format!("\"parentID\":\"{session_id}\""), "child parentID after move");
    assert!(
        at_dest(&body),
        "child location.directory must be absolute dest {dest_dir:?} (canon {dest_canon:?}): {body}"
    );

    let _ = std::fs::remove_dir_all(&destination);
}

// ---------------------------------------------------------------------------
// Ignored-pending: upstream message.test.ts.
// Seeding needs POST /api/experimental/session/import (absent); type filter,
// order, limit and cursor pagination are ignored by the current handler
// (src/main.rs session_messages takes no query).
// ---------------------------------------------------------------------------

#[test]
fn message_filter_pagination_both_directions_pending() {
    // Upstream: message.test.ts "filters message types before paginating in
    // either direction through the generated client" (fixture of 9 messages
    // imported, timestamps/ids deliberately non-monotonic vs insertion).
    let server = start_server();
    let port = server.port;
    let (_template_id, created) = create_session(port, "{\"title\":\"Message filtering\"}");
    let info = with_new_id(&data_object(&created), &extract_id(&created), &fake_id("ses"));
    let session_id = extract_id(&format!("\"id\":\"{}\"", extract_str_field(&info, "id")));
    let messages = r#"[
      {"id":"msg_z","type":"user","text":"First request","time":{"created":300}},
      {"id":"msg_assistant","type":"assistant","agent":"build","model":{"providerID":"test","id":"test"},"content":[{"type":"text","text":"First answer"}],"finish":"stop","time":{"created":400,"completed":500}},
      {"id":"msg_b","type":"user","text":"Second request","time":{"created":100}},
      {"id":"msg_synthetic","type":"synthetic","text":"Background completion","time":{"created":200}},
      {"id":"msg_compaction","type":"compaction","status":"completed","reason":"manual","summary":"Conversation summary","time":{"created":700}},
      {"id":"msg_x","type":"user","text":"Third request","time":{"created":600}},
      {"id":"msg_system","type":"system","text":"Updated instructions","time":{"created":800}},
      {"id":"msg_a","type":"user","text":"Fourth request","time":{"created":500}},
      {"id":"msg_idle","type":"idle","outcome":"succeeded","time":{"created":900}}
    ]"#;
    let payload = format!("{{\"info\":{info},\"messages\":{messages}}}");
    let (status, body) = http_post_status_body(port, "/api/experimental/session/import", &payload);
    assert_eq!(status, 200, "POST import body: {body}");

    // Default order: durable sequence reversed (msg_idle .. msg_z).
    let (status, body) = http_get(port, &format!("/api/session/{session_id}/message"));
    assert_eq!(status, 200, "GET messages body: {body}");
    assert_eq!(
        ids_in_order(&body),
        [
            "msg_idle",
            "msg_a",
            "msg_system",
            "msg_x",
            "msg_compaction",
            "msg_synthetic",
            "msg_b",
            "msg_assistant",
            "msg_z"
        ]
        .iter()
        .map(|s| s.to_string())
        .collect::<Vec<_>>(),
        "default message order body: {body}"
    );

    for (order, expected) in [
        ("asc", ["msg_z", "msg_b", "msg_x", "msg_a"]),
        ("desc", ["msg_a", "msg_x", "msg_b", "msg_z"]),
    ] {
        let base = format!("/api/session/{session_id}/message?type=user&limit=2&order={order}");
        let (status, first) = http_get(port, &base);
        assert_eq!(status, 200, "GET messages first page body: {first}");
        assert_eq!(
            ids_in_order(&first),
            expected[..2].iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            "first page: {first}"
        );
        let follow_base = format!("/api/session/{session_id}/message?type=user&limit=2");
        let next = extract_str_field(&first, "next");
        let (status, second) = http_get(port, &format!("{follow_base}&cursor={next}"));
        assert_eq!(status, 200, "GET messages second page body: {second}");
        assert_eq!(
            ids_in_order(&second),
            expected[2..].iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            "second page: {second}"
        );
        let previous = extract_str_field(&second, "previous");
        let (_status, prev_body) = http_get(port, &format!("{follow_base}&cursor={previous}"));
        assert_eq!(
            ids_in_order(&prev_body),
            expected[..2].iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            "previous page: {prev_body}"
        );
        let end_next = extract_str_field(&second, "next");
        let (status, end) = http_get(port, &format!("{follow_base}&cursor={end_next}"));
        assert_eq!(status, 200, "GET messages end page body: {end}");
        assert_contains(&end, "\"data\":[]", "end page data");
        assert_contains(&end, "\"previous\":null", "end page previous");
        assert_contains(&end, "\"next\":null", "end page next");
    }

    for (filter, expected) in [
        ("compaction", vec!["msg_compaction"]),
        ("idle", vec!["msg_idle"]),
        ("shell", vec![]),
    ] {
        let (status, body) = http_get(port, &format!("/api/session/{session_id}/message?type={filter}"));
        assert_eq!(status, 200, "GET messages filter={filter} body: {body}");
        assert_eq!(
            ids_in_order(&body),
            expected.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            "filter {filter}: {body}"
        );
    }
    let (status, body) = http_get(port, &format!("/api/session/{session_id}/message?type=assistant&limit=1"));
    assert_eq!(status, 200, "GET messages assistant body: {body}");
    assert_eq!(ids_in_order(&body), ["msg_assistant"], "assistant filter: {body}");
}

#[test]
fn message_unknown_type_rejected_pending() {
    // Upstream: message.test.ts "rejects unknown message type filters at the
    // HTTP boundary" for ["unknown", "tool", "User", ""].
    let server = start_server();
    let port = server.port;
    let (session_id, _) = create_session(port, "{}");
    for ty in ["unknown", "tool", "User", ""] {
        let (status, body) = http_get(port, &format!("/api/session/{session_id}/message?type={ty}"));
        assert_eq!(status, 400, "type={ty:?} must be 400, body: {body}");
        assert_contains(&body, "InvalidRequestError", "unknown message type tag");
    }
}

// ---------------------------------------------------------------------------
// Active (round 11): session-move-interactions.test.ts, per-location half.
// Caveat: Rust still has single global form/permission stores and ignores
// the `x-opencode-directory` header, so source/destination scoping below is
// exercised only as far as the global stores go: src/main.rs `session_move`
// calls `routes_misc::purge_session_interactions` on success, draining the
// moved session's pending interactions (source lists read empty under
// either header), and destination create/reply then work on the same
// global stores. True per-Location stores remain a larger change
// (docs/r3-move-notes.md §1 caveat); the HTTP assertions below all pass.
// ---------------------------------------------------------------------------

#[test]
fn session_move_clears_source_interactions_active() {
    // Upstream: session-move-interactions.test.ts "leaves no pending form or
    // permission in the source Location after a move". The permission-agent
    // wait (`waitForAskPermission`) is polling GET /api/agent and is
    // black-boxable once per-location activation exists.
    let server = start_server();
    let port = server.port;
    let source = temp_subdir("move-source");
    let destination = temp_subdir("move-destination");
    let source_dir = source.display().to_string();
    let dest_dir = destination.display().to_string();
    // Temp paths contain no characters needing URL-encoding.
    let source_headers = [("x-opencode-directory", source_dir.as_str())];
    let dest_headers = [("x-opencode-directory", dest_dir.as_str())];

    let (status, body) = http_request_headers(
        "POST",
        port,
        "/api/session",
        Some(&format!("{{\"location\":{{\"directory\":\"{source_dir}\"}}}}")),
        &source_headers,
    );
    assert_eq!(status, 200, "create session in source body: {body}");
    let session_id = extract_id(&body);

    let (status, body) = http_post_status_body(
        port,
        &format!("/api/session/{session_id}/form"),
        "{\"title\":\"Pick one\",\"fields\":[{\"key\":\"answer\",\"type\":\"string\"}]}",
    );
    assert_eq!(status, 200, "create form body: {body}");
    let form_id = extract_id(&body);

    let (status, body) = http_post_status_body(
        port,
        &format!("/api/session/{session_id}/permission"),
        "{\"action\":\"shell\",\"resources\":[\"pwd\"]}",
    );
    assert_eq!(status, 200, "create permission body: {body}");
    assert_contains(&body, "\"effect\":\"ask\"", "source permission effect");
    let permission_id = extract_id(&body);

    let (status, body) = http_request_headers("GET", port, "/api/form", None, &source_headers);
    assert_eq!(status, 200, "source form list body: {body}");
    assert_contains(&body, &form_id, "source form listed before move");

    let (status, body) = http_request_headers("GET", port, "/api/permission/request", None, &source_headers);
    assert_eq!(status, 200, "source permission list body: {body}");
    assert_contains(&body, &permission_id, "source permission listed before move");

    let (status, body) = http_post_status_body(
        port,
        &format!("/api/session/{session_id}/move"),
        &format!("{{\"directory\":\"{dest_dir}\"}}"),
    );
    assert_eq!(status, 204, "POST move body: {body}");

    let mut moved_body = String::new();
    for _ in 0..50 {
        let (status, body) = http_get(port, &format!("/api/session/{session_id}"));
        assert_eq!(status, 200, "GET moved session body: {body}");
        moved_body.clone_from(&body);
        if body.contains(&dest_dir) {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_contains(&moved_body, &dest_dir, "session location after move");

    let (status, body) = http_request_headers("GET", port, "/api/form", None, &source_headers);
    assert_eq!(status, 200, "source form list after move body: {body}");
    assert_contains(&body, "\"data\":[]", "source forms cleared after move");
    let (status, body) = http_request_headers("GET", port, "/api/permission/request", None, &source_headers);
    assert_eq!(status, 200, "source permission list after move body: {body}");
    assert_contains(&body, "\"data\":[]", "source permissions cleared after move");

    // Destination still answers interactions created there.
    let (status, body) = http_request_headers(
        "POST",
        port,
        &format!("/api/session/{session_id}/form"),
        Some("{\"title\":\"Pick one\",\"fields\":[{\"key\":\"answer\",\"type\":\"string\"}]}"),
        &dest_headers,
    );
    assert_eq!(status, 200, "destination form create body: {body}");
    let dest_form_id = extract_id(&body);
    let (status, body) = http_request_headers(
        "POST",
        port,
        &format!("/api/session/{session_id}/form/{dest_form_id}/reply"),
        Some("{\"answer\":{\"answer\":\"done\"}}"),
        &dest_headers,
    );
    assert_eq!(status, 204, "destination form reply body: {body}");

    let (status, body) = http_request_headers(
        "POST",
        port,
        &format!("/api/session/{session_id}/permission"),
        Some("{\"action\":\"shell\",\"resources\":[\"pwd\"]}"),
        &dest_headers,
    );
    assert_eq!(status, 200, "destination permission create body: {body}");
    assert_contains(&body, "\"effect\":\"ask\"", "destination permission effect");
    let dest_permission_id = extract_id(&body);
    let (status, body) = http_request_headers(
        "POST",
        port,
        &format!("/api/session/{session_id}/permission/{dest_permission_id}/reply"),
        Some("{\"decision\":\"reject\"}"),
        &dest_headers,
    );
    assert_eq!(status, 204, "destination permission reply body: {body}");
}

// ---------------------------------------------------------------------------
// Active (round 11): session-diff.test.ts.
// Route exists (src/main.rs `session_diff` -> src/session.rs
// `Engine::session_turn_diff`). Upstream seeds a turn via SessionExecution/
// Bus internals; that seeding is not black-box, so the assistant-range case
// below is seeded via experimental import instead. HTTP range validation
// is the ported surface.
// ---------------------------------------------------------------------------

#[test]
fn session_diff_range_validation_active() {
    // Upstream: session-diff.test.ts "serves turn diffs by user message with
    // range validation": empty diff 200 {data:[]}; from=<assistant id> -> 400
    // {_tag:InvalidRequestError, field:"from"}; from=<unknown id> -> 404
    // MessageNotFoundError; unknown session -> 404. The assistant-id case is
    // seeded black-box via experimental import (user + assistant messages in
    // a fresh imported session), replacing upstream's SessionExecution/Bus
    // seeding. Route: src/main.rs `session_diff` -> src/session.rs
    // `Engine::session_turn_diff` / `SessionDiffError::to_wire`.
    let server = start_server();
    let port = server.port;
    let (session_id, created) = create_session(port, "{}");

    let (status, body) = http_get(port, &format!("/api/session/{session_id}/diff"));
    assert_eq!(status, 200, "GET diff empty body: {body}");
    assert_contains(&body, "\"data\":[]", "empty diff");

    let (status, body) = http_get(port, &format!("/api/session/{session_id}/diff?from=msg_missing_user&context=3"));
    assert_eq!(status, 404, "GET diff unknown from body: {body}");
    assert_contains(&body, "MessageNotFoundError", "unknown from tag");

    // Seed user+assistant via import under a fresh session id.
    let imported_id = fake_id("ses");
    let imported_info = with_new_id(&data_object(&created), &session_id, &imported_id);
    let seeded = r#"[
      {"id":"msg_diff_user","type":"user","text":"Seed turn","time":{"created":1}},
      {"id":"msg_diff_assistant","type":"assistant","agent":"build","model":{"providerID":"test","id":"test"},"content":[{"type":"text","text":"Seed answer"}],"finish":"stop","time":{"created":2,"completed":3}}
    ]"#;
    let payload = format!("{{\"info\":{imported_info},\"messages\":{seeded}}}");
    let (status, body) = http_post_status_body(port, "/api/experimental/session/import", &payload);
    assert_eq!(status, 200, "POST import seed for diff body: {body}");

    // from=<assistant id> -> 400 InvalidRequestError, field "from".
    let (status, body) = http_get(port, &format!("/api/session/{imported_id}/diff?from=msg_diff_assistant&context=3"));
    assert_eq!(status, 400, "GET diff from assistant body: {body}");
    assert_contains(&body, "InvalidRequestError", "assistant from tag");
    assert_contains(&body, "\"field\":\"from\"", "assistant from field");

    // from=<user id> -> 200, empty (seeded turn recorded no file changes).
    let (status, body) = http_get(port, &format!("/api/session/{imported_id}/diff?from=msg_diff_user&context=3"));
    assert_eq!(status, 200, "GET diff from user body: {body}");
    assert_contains(&body, "\"data\":[]", "user turn diff empty (no file changes)");

    let unknown_session = fake_id("ses");
    let (status, body) = http_get(port, &format!("/api/session/{unknown_session}/diff"));
    assert_eq!(status, 404, "GET diff unknown session body: {body}");
}

// ---------------------------------------------------------------------------
// Active (round 11): session-import.test.ts (7 upstream tests).
// POST /api/experimental/session/import and GET .../export exist
// (src/main.rs `session_import` / `session_export` -> src/storage.rs
// `Db::import_session_at` / `export_session_sanitized`).
// ---------------------------------------------------------------------------

#[test]
fn import_preserves_parent_id_active() {
    // Upstream: session-import.test.ts "preserves imported parentID through
    // HTTP import, read, and parent filter".
    let server = start_server();
    let port = server.port;
    let (parent_id, parent_body) = create_session(port, "{\"title\":\"Parent\"}");
    let child_id = fake_id("ses");
    let info = with_parent_id(
        &with_new_id(&data_object(&parent_body), &parent_id, &child_id).replace("\"title\":\"Parent\"", "\"title\":\"Imported child\""),
        &parent_id,
    );
    let payload = format!("{{\"info\":{info},\"messages\":[]}}");
    let (status, body) = http_post_status_body(port, "/api/experimental/session/import", &payload);
    assert_eq!(status, 200, "POST import body: {body}");
    assert_contains(&body, &format!("\"parentID\":\"{parent_id}\""), "imported parentID");

    let (status, body) = http_get(port, &format!("/api/session/{child_id}"));
    assert_eq!(status, 200, "GET imported child body: {body}");
    assert_contains(&body, &format!("\"parentID\":\"{parent_id}\""), "read parentID");

    let (status, body) = http_get(port, &format!("/api/session?parentID={parent_id}"));
    assert_eq!(status, 200, "GET children body: {body}");
    assert_contains(&body, &child_id, "parent filter lists imported child");
}

#[test]
fn import_upgrades_legacy_native_active() {
    // Upstream: session-import.test.ts "upgrades native data in transcripts
    // exported before v2.1": providerState -> native, compaction recent ->
    // metadata.recent, location-switched kept.
    let server = start_server();
    let port = server.port;
    let (template_id, created) = create_session(port, "{}");
    let new_id = fake_id("ses");
    let info = with_new_id(&data_object(&created), &template_id, &new_id);
    let messages = r#"[
      {"id":"msg_legacy","type":"assistant","agent":"build","model":{"providerID":"anthropic","id":"claude"},"providerState":{"finish":"kept"},"content":[{"type":"text","text":"Answer","state":{"signature":"text"}},{"type":"reasoning","text":"Thinking","state":{"signature":"reasoning"}},{"type":"tool","id":"call","name":"web_search","executed":true,"providerState":{"call":"kept"},"providerResultState":{"result":"kept"},"state":{"status":"completed","input":{},"content":[{"type":"text","text":"Found"}]},"time":{"created":1,"ran":1,"completed":2}}],"time":{"created":1,"completed":2}},
      {"id":"msg_compaction","type":"compaction","status":"completed","reason":"manual","summary":"Summary","recent":"[User]: kept","providerState":{"compaction":"kept"},"time":{"created":3}},
      {"id":"msg_moved","type":"location-switched","location":{"directory":"/moved"},"time":{"created":4}}
    ]"#;
    let payload = format!("{{\"info\":{info},\"messages\":{messages}}}");
    let (status, body) = http_post_status_body(port, "/api/experimental/session/import", &payload);
    assert_eq!(status, 200, "POST import body: {body}");

    let (status, body) = http_get(port, &format!("/api/session/{new_id}/message?order=asc"));
    assert_eq!(status, 200, "GET imported messages body: {body}");
    assert_contains(&body, "\"native\":{\"finish\":\"kept\"}", "legacy assistant native finish");
    assert_contains(&body, "\"native\":{\"signature\":\"text\"}", "legacy text native signature");
    assert_contains(
        &body,
        "\"native\":{\"signature\":\"reasoning\"}",
        "legacy reasoning native signature",
    );
    assert_contains(&body, "\"native\":{\"call\":\"kept\",\"result\":\"kept\"}", "legacy tool native");
    assert_contains(&body, "\"native\":{\"compaction\":\"kept\"}", "legacy compaction native");
    assert_contains(
        &body,
        "\"metadata\":{\"recent\":\"[User]: kept\"}",
        "legacy compaction metadata.recent",
    );
    assert_contains(&body, "\"directory\":\"/moved\"", "location-switched directory");
}

#[test]
fn import_rejects_clone_with_existing_messages_active() {
    // Upstream: session-import.test.ts "rejects an exported session imported
    // under a new ID whose messages already exist" -> 409 ConflictError
    // resource=<clone>, and the clone session is not created. Export route
    // is also pending; this skeleton reuses the message id directly.
    let server = start_server();
    let port = server.port;
    let (template_id, created) = create_session(port, "{}");
    let template_info = data_object(&created);

    let source_id = fake_id("ses");
    let source_info = with_new_id(&template_info, &template_id, &source_id);
    let payload = format!(
        "{{\"info\":{source_info},\"messages\":[{{\"id\":\"msg_clone_source\",\"type\":\"user\",\"text\":\"Clone me\",\"time\":{{\"created\":1}}}}]}}"
    );
    let (status, body) = http_post_status_body(port, "/api/experimental/session/import", &payload);
    assert_eq!(status, 200, "POST import source body: {body}");

    let (status, body) = http_get(port, &format!("/api/experimental/session/{source_id}/export"));
    assert_eq!(status, 200, "GET export body: {body}");

    let clone_id = fake_id("ses");
    let clone_info = with_new_id(&template_info, &template_id, &clone_id);
    let payload = format!(
        "{{\"info\":{clone_info},\"messages\":[{{\"id\":\"msg_clone_source\",\"type\":\"user\",\"text\":\"Clone me\",\"time\":{{\"created\":1}}}}]}}"
    );
    let (status, body) = http_post_status_body(port, "/api/experimental/session/import", &payload);
    assert_eq!(status, 409, "POST import clone must conflict, body: {body}");
    assert_contains(&body, "ConflictError", "clone conflict tag");
    assert_contains(&body, &clone_id, "clone conflict resource");

    let (status, body) = http_get(port, &format!("/api/session/{clone_id}"));
    assert_eq!(status, 404, "GET clone must be 404, body: {body}");
    assert_contains(&body, "SessionNotFoundError", "clone not created tag");
    assert_contains(&body, &clone_id, "clone not created sessionID");
}

#[test]
fn import_rejects_duplicate_message_ids_active() {
    // Upstream: session-import.test.ts "rejects an import whose message IDs
    // repeat without creating the session" -> 409 ConflictError resource=<id>.
    let server = start_server();
    let port = server.port;
    let (template_id, created) = create_session(port, "{}");
    let new_id = fake_id("ses");
    let info = with_new_id(&data_object(&created), &template_id, &new_id);
    let message = "{\"id\":\"msg_duplicate\",\"type\":\"user\",\"text\":\"Twice\",\"time\":{\"created\":1}}";
    let payload = format!("{{\"info\":{info},\"messages\":[{message},{message}]}}");
    let (status, body) = http_post_status_body(port, "/api/experimental/session/import", &payload);
    assert_eq!(status, 409, "POST duplicate import must conflict, body: {body}");
    assert_contains(&body, "ConflictError", "duplicate conflict tag");
    assert_contains(&body, &new_id, "duplicate conflict resource");

    let (status, body) = http_get(port, &format!("/api/session/{new_id}"));
    assert_eq!(status, 404, "GET rejected import must be 404, body: {body}");
    assert_contains(&body, "SessionNotFoundError", "rejected import not created tag");
}

#[test]
fn import_rejects_invalid_message_active() {
    // Upstream: session-import.test.ts "rejects an invalid imported message
    // without creating the session" -> 400 InvalidRequestError kind=Payload,
    // message mentioning ["messages"][0].
    let server = start_server();
    let port = server.port;
    let (template_id, created) = create_session(port, "{}");
    let new_id = fake_id("ses");
    let info = with_new_id(&data_object(&created), &template_id, &new_id);
    let payload = format!("{{\"info\":{info},\"messages\":[{{\"id\":\"msg_invalid\",\"type\":\"assistant\"}}]}}");
    let (status, body) = http_post_status_body(port, "/api/experimental/session/import", &payload);
    assert_eq!(status, 400, "POST invalid import must be 400, body: {body}");
    assert_contains(&body, "InvalidRequestError", "invalid import tag");
    assert_contains(&body, "\"kind\":\"Payload\"", "invalid import kind");
    assert_contains(&body, "[\\\"messages\\\"][0]", "invalid import field path");

    let (status, body) = http_get(port, &format!("/api/session/{new_id}"));
    assert_eq!(status, 404, "GET rejected import must be 404, body: {body}");
    assert_contains(&body, "SessionNotFoundError", "rejected import not created tag");
}

#[test]
fn import_rejects_missing_parent_active() {
    // Upstream: session-import.test.ts "rejects a missing parent ..." ->
    // 404 SessionNotFoundError sessionID=<parentID>, session not created.
    let server = start_server();
    let port = server.port;
    let (template_id, created) = create_session(port, "{}");
    let new_id = fake_id("ses");
    let parent_id = fake_id("ses");
    let info = with_parent_id(&with_new_id(&data_object(&created), &template_id, &new_id), &parent_id);
    let payload = format!("{{\"info\":{info},\"messages\":[]}}");
    let (status, body) = http_post_status_body(port, "/api/experimental/session/import", &payload);
    assert_eq!(status, 404, "POST import with missing parent must be 404, body: {body}");
    assert_contains(&body, "SessionNotFoundError", "missing parent tag");
    assert_contains(&body, &parent_id, "missing parent sessionID");

    let (status, body) = http_get(port, &format!("/api/session/{new_id}"));
    assert_eq!(status, 404, "GET rejected import must be 404, body: {body}");
    assert_contains(&body, "SessionNotFoundError", "rejected import not created tag");
}

#[test]
fn import_rejects_self_parent_active() {
    // Upstream: session-import.test.ts "rejects a self parent ..." ->
    // 404 SessionNotFoundError sessionID=<id>, session not created.
    let server = start_server();
    let port = server.port;
    let (template_id, created) = create_session(port, "{}");
    let new_id = fake_id("ses");
    let info = with_parent_id(&with_new_id(&data_object(&created), &template_id, &new_id), &new_id);
    let payload = format!("{{\"info\":{info},\"messages\":[]}}");
    let (status, body) = http_post_status_body(port, "/api/experimental/session/import", &payload);
    assert_eq!(status, 404, "POST import with self parent must be 404, body: {body}");
    assert_contains(&body, "SessionNotFoundError", "self parent tag");
    assert_contains(&body, &new_id, "self parent sessionID");

    let (status, body) = http_get(port, &format!("/api/session/{new_id}"));
    assert_eq!(status, 404, "GET rejected import must be 404, body: {body}");
    assert_contains(&body, "SessionNotFoundError", "rejected import not created tag");
}

// ---------------------------------------------------------------------------
// Active (round 11): session-instances.test.ts, HTTP-observable half.
// Upstream builds per-session Effect LayerMaps (Instance.Service selector),
// registers plugin hooks (prompt/context/generate/permission/tool/command
// transforms), drives a TestLLM, and reads Form/Permission services and
// LocationServiceMap.keys directly. None of that seeding is reachable over
// HTTP. The test below asserts only the HTTP-observable isolation
// (own form/permission visible, foreign ids 404, own reply 204); per-session
// form routes now exist (src/routes_misc.rs form handlers), so this half
// passes black-box. Boot-once order, hook temperature/tool/command effects
// and `locations.keys == []` remain TS-internal assertions with no
// black-box equivalent and are deliberately not asserted here.
// ---------------------------------------------------------------------------

#[test]
fn session_instances_http_isolation_active() {
    let server = start_server();
    let port = server.port;
    let (first_id, _) = create_session(port, "{\"title\":\"instance_first\"}");
    let (second_id, _) = create_session(port, "{\"title\":\"instance_second\"}");

    for (session_id, foreign_id) in [(&first_id, &second_id), (&second_id, &first_id)] {
        let (status, body) = http_post_status_body(
            port,
            &format!("/api/session/{session_id}/form"),
            "{\"title\":\"instance\",\"fields\":[{\"key\":\"answer\",\"type\":\"string\"}]}",
        );
        assert_eq!(status, 200, "create own form body: {body}");
        let form_id = extract_id(&body);

        let (status, body) = http_post_status_body(
            port,
            &format!("/api/session/{session_id}/permission"),
            "{\"action\":\"instance-test\",\"resources\":[\"instance\"]}",
        );
        assert_eq!(status, 200, "create own permission body: {body}");
        let permission_id = extract_id(&body);

        let (status, body) = http_get(port, &format!("/api/session/{session_id}/form"));
        assert_eq!(status, 200, "list own forms body: {body}");
        assert_contains(&body, &form_id, "own form listed");

        // Foreign ids exist in the shared instance but belong to the other
        // session: GET and reply must both be 404 for form and permission
        // (src/routes_misc.rs session-scoped form/permission handlers).
        let (status, body) = http_get(port, &format!("/api/session/{foreign_id}/form/{form_id}"));
        assert_eq!(status, 404, "foreign GET form must be 404, body: {body}");
        let (status, body) = http_get(port, &format!("/api/session/{foreign_id}/permission/{permission_id}"));
        assert_eq!(status, 404, "foreign GET permission must be 404, body: {body}");
        let (status, body) = http_post_status_body(
            port,
            &format!("/api/session/{foreign_id}/form/{form_id}/reply"),
            "{\"answer\":{\"answer\":\"wrong\"}}",
        );
        assert_eq!(status, 404, "foreign form reply must be 404, body: {body}");
        let (status, body) = http_post_status_body(
            port,
            &format!("/api/session/{foreign_id}/permission/{permission_id}/reply"),
            "{\"decision\":\"once\"}",
        );
        assert_eq!(status, 404, "foreign permission reply must be 404, body: {body}");

        let (status, body) = http_post_status_body(
            port,
            &format!("/api/session/{session_id}/form/{form_id}/reply"),
            "{\"answer\":{\"answer\":\"done\"}}",
        );
        assert_eq!(status, 204, "own form reply body: {body}");
        let (status, body) = http_post_status_body(
            port,
            &format!("/api/session/{session_id}/permission/{permission_id}/reply"),
            "{\"decision\":\"once\"}",
        );
        assert_eq!(status, 204, "own permission reply body: {body}");
    }
}

// ---------------------------------------------------------------------------
// Active (round 11): session-admit-location.test.ts.
// POST /api/session/{id}/synthetic and /compact routes exist (src/main.rs
// `session_synthetic` / `session_compact`) and admit without requiring the
// session location directory to exist. `locations.keys`/`sessions.inbox`
// assertions upstream are TS-internal; HTTP-visible admission is ported.
// ---------------------------------------------------------------------------

#[test]
fn admit_synthetic_compact_deleted_location_active() {
    // Upstream: session-admit-location.test.ts "admits synthetic messages and
    // compaction requests without booting or requiring the session Location".
    let server = start_server();
    let port = server.port;
    let deleted = temp_subdir("admit-deleted");
    let dir = deleted.display().to_string();
    let (session_id, _) = create_session(port, &format!("{{\"location\":{{\"directory\":\"{dir}\"}}}}"));
    std::fs::remove_dir_all(&deleted).expect("delete session worktree dir");

    let (status, body) = http_post_status_body(
        port,
        &format!("/api/session/{session_id}/synthetic"),
        "{\"text\":\"note on deleted worktree\",\"resume\":false}",
    );
    assert_eq!(status, 200, "POST synthetic on deleted location body: {body}");

    let (status, body) = http_post_status_body(port, &format!("/api/session/{session_id}/compact"), "{}");
    assert_eq!(status, 200, "POST compact on deleted location body: {body}");

    let (status, body) = http_get(port, &format!("/api/session/{session_id}/message"));
    assert_eq!(status, 200, "GET messages after admission body: {body}");
    assert_contains(&body, "\"type\":\"synthetic\"", "admitted synthetic message");
    assert_contains(&body, "\"type\":\"compaction\"", "admitted compaction message");

    // Upstream asserts the pending inbox types are exactly
    // ["synthetic", "compaction"] in admission order: synthetic's
    // route enqueue plus compact's pending compaction item
    // (payload {}, delivery steer).
    let (status, body) = http_get(port, &format!("/api/session/{session_id}/inbox"));
    assert_eq!(status, 200, "GET inbox after admission body: {body}");
    let synthetic_pos = body.find("\"type\":\"synthetic\"").expect("inbox synthetic type");
    let compaction_pos = body.find("\"type\":\"compaction\"").expect("inbox compaction type");
    assert!(synthetic_pos < compaction_pos, "inbox order synthetic before compaction: {body}");
    assert_contains(&body, "\"payload\":{}", "pending compaction payload");
    assert_contains(&body, "\"delivery\":\"steer\"", "pending compaction delivery");
}

// ---------------------------------------------------------------------------
// Active (round 3, tightened round 4): session-form.test.ts.
// Per-session form create/list exist in src/routes_misc.rs
// (POST/GET /api/session/{id}/form, in-memory FORM_REQUESTS) and now match
// the r3-form spec (docs/r3-form-notes.md): session-scoped lists are plain
// `{data:[...]}` with NO `location` wrapper (only the global GET /api/form
// is located), created ids are `frm_...`, and Info carries no `time` field.
// Assertions below pin that shape (exact `{data:[]}` for the deleted-
// Location case, plain-data prefix + no-`location` for the live list).
// ---------------------------------------------------------------------------

#[test]
fn session_form_deleted_and_live_location_active() {
    // Upstream: session-form.test.ts "lists no forms for a Session whose
    // Location is not live, and pending forms once it is".
    let server = start_server();
    let port = server.port;
    let deleted = temp_subdir("form-deleted");
    let dir = deleted.display().to_string();
    let (orphan_id, _) = create_session(port, &format!("{{\"location\":{{\"directory\":\"{dir}\"}}}}"));
    std::fs::remove_dir_all(&deleted).expect("delete orphan worktree dir");

    let (status, body) = http_get(port, &format!("/api/session/{orphan_id}/form"));
    assert_eq!(status, 200, "GET forms for deleted-location session body: {body}");
    // Upstream exact equality: plain {data:[]} — no `location` wrapper.
    assert_eq!(body.trim(), "{\"data\":[]}", "no forms for deleted-location session (plain data)");

    let (live_id, _) = create_session(port, "{}");
    let (status, body) = http_post_status_body(
        port,
        &format!("/api/session/{live_id}/form"),
        "{\"title\":\"Pick one\",\"fields\":[{\"key\":\"answer\",\"type\":\"string\"}]}",
    );
    assert_eq!(status, 200, "POST form (live) body: {body}");
    let form_id = extract_id(&body);
    // r3-form spec: Form.Info id is `frm_...` (schema/form.ts), no `time`.
    assert!(form_id.starts_with("frm_"), "created form id must be frm_*: {form_id}");
    assert_contains(&body, "\"title\":\"Pick one\"", "created form title");
    assert_contains(&body, &format!("\"sessionID\":\"{live_id}\""), "created form sessionID");
    assert!(!body.contains("\"time\":"), "created form Info must have no time field: {body}");

    let (status, body) = http_get(port, &format!("/api/session/{live_id}/form"));
    assert_eq!(status, 200, "GET forms (live) body: {body}");
    // Plain session-scoped {data:[...]} (global /api/form is the located one).
    assert!(
        body.trim_start().starts_with("{\"data\":["),
        "session form list must be plain data (no location wrapper): {body}"
    );
    assert!(
        !body.contains("\"location\""),
        "session form list must have no location key: {body}"
    );
    assert_contains(&body, &form_id, "pending form listed for live session");
}

// ---------------------------------------------------------------------------
// Active (round 3): session-delete-interactions.test.ts.
// Upstream additionally polls `waitForAskPermission` (GET /api/agent must
// carry build's shell/* ask rule from the per-test config) before creating
// anything; that seeding is shim/config state, not HTTP behavior of these
// routes (see docs/r3-form-notes.md). The HTTP-observable core — pending
// form+permission visible in the location-wide lists, DELETE session ->
// 204, both lists empty afterwards — works today: src/main.rs
// `delete_session` calls `routes_misc::purge_session_interactions`.
// Round 4: assertions verified against the r3-form spec as landed in
// routes_misc — created form ids are `frm_...`, the session-scoped list is
// plain `{data:[...]}` (no `location`), while the global lists checked
// here ARE located (`{location,data}`), so `"data":[]` is a contains-check
// on those, matching upstream's toMatchObject({data:[]}).
// ---------------------------------------------------------------------------

#[test]
fn session_delete_purges_pending_interactions_active() {
    let server = start_server();
    let port = server.port;
    let (session_id, _) = create_session(port, "{}");

    let (status, body) = http_post_status_body(
        port,
        &format!("/api/session/{session_id}/form"),
        "{\"title\":\"Pick one\",\"fields\":[{\"key\":\"answer\",\"type\":\"string\"}]}",
    );
    assert_eq!(status, 200, "create form body: {body}");
    let form_id = extract_id(&body);
    // r3-form spec: Form.Info id is `frm_...`.
    assert!(form_id.starts_with("frm_"), "created form id must be frm_*: {form_id}");
    assert!(!body.contains("\"time\":"), "created form Info must have no time field: {body}");

    let (status, body) = http_post_status_body(
        port,
        &format!("/api/session/{session_id}/permission"),
        "{\"action\":\"shell\",\"resources\":[\"pwd\"]}",
    );
    assert_eq!(status, 200, "create permission body: {body}");
    assert_contains(&body, "\"effect\":\"ask\"", "permission create effect");
    let permission_id = extract_id(&body);

    // Session-scoped list is plain {data:[...]} per r3-form spec.
    let (status, body) = http_get(port, &format!("/api/session/{session_id}/form"));
    assert_eq!(status, 200, "session form list before delete body: {body}");
    assert!(
        body.trim_start().starts_with("{\"data\":["),
        "session form list must be plain data (no location wrapper): {body}"
    );
    assert!(
        !body.contains("\"location\""),
        "session form list must have no location key: {body}"
    );
    assert_contains(&body, &form_id, "pending form in session list before delete");

    let (status, body) = http_get(port, "/api/form");
    assert_eq!(status, 200, "global form list before delete body: {body}");
    assert_contains(&body, &form_id, "pending form in global list before delete");
    let (status, body) = http_get(port, "/api/permission/request");
    assert_eq!(status, 200, "global permission list before delete body: {body}");
    assert_contains(&body, &permission_id, "pending permission in global list before delete");

    let (status, body) = http_request("DELETE", port, &format!("/api/session/{session_id}"), None);
    assert_eq!(status, 204, "DELETE session body: {body}");

    for path in ["/api/form", "/api/permission/request"] {
        let (status, body) = http_get(port, path);
        assert_eq!(status, 200, "GET {path} after delete body: {body}");
        assert_contains(&body, "\"data\":[]", "global list empty after session delete");
    }
}

// ---------------------------------------------------------------------------
// Active (r48 reclassification): session-shell.test.ts (2 tests) — Rust
// answers the declared 503s under OPENCODE_RUST_NO_EXECUTION_PLANE=1.
// Historical round-11 note (verified FAIL then; both handlers executed
// locally) preserved below for context:
// Both handlers execute locally instead of answering the declared 503 when
// the host has no execution plane: there is no execution-plane gate before
// spawn, so on a host with /bin/bash the commands simply run.
// Fix pointers:
//   * session shell: src/main.rs `session_shell` (~L572) runs
//     `tools::run_shell_capture` unconditionally and returns 204 on success;
//     503 `ServiceUnavailableError{service:"shell"}` is produced only on
//     capture Err (~L601-609). Gate on execution-plane availability before
//     spawn and answer 503 there (helper exists: src/types.rs
//     `service_unavailable` ~L1848 / routes_misc `shell_unavailable`).
//     Observed round 11: POST .../shell -> 204 (expected 503).
//   * global shell/pty: src/routes_misc.rs `shell_create` (~L6416) spawns
//     /bin/bash and returns 200 "running" (`shell_unavailable` ~L6384 is
//     used only for machine-prefix/bad-workdir); `pty_create` (~L5381)
//     returns a 200 "running" stub unconditionally. Same gate needed:
//     503 ServiceUnavailableError{service:"shell"|"pty"} before spawn.
//     Observed round 11: POST /api/shell -> 200 running (expected 503).
// ---------------------------------------------------------------------------

#[test]
fn session_shell_unavailable_host_503_active() {
    // Upstream: session-shell.test.ts "a shell command that cannot start
    // answers 503, a declared status, instead of 500".
    let server = start_server_no_execution_plane();
    let port = server.port;
    let (session_id, _) = create_session(port, "{}");
    let (status, body) = http_post_status_body(port, &format!("/api/session/{session_id}/shell"), "{\"command\":\"echo hi\"}");
    assert_eq!(status, 503, "POST session shell without host must be 503, body: {body}");
    assert_contains(&body, "ServiceUnavailableError", "session shell unavailable tag");
    assert_contains(&body, "\"service\":\"shell\"", "session shell unavailable service");
}

#[test]
fn global_shell_pty_unavailable_host_503_active() {
    // Upstream: session-shell.test.ts "POST /api/shell and POST /api/pty
    // answer 503 when the host has no execution plane".
    let server = start_server_no_execution_plane();
    let port = server.port;
    let dir = server.directory.display().to_string();
    let (status, body) = http_post_status_body(port, &format!("/api/shell?location[directory]={dir}"), "{\"command\":\"echo hi\"}");
    assert_eq!(status, 503, "POST /api/shell without host must be 503, body: {body}");
    assert_contains(&body, "ServiceUnavailableError", "global shell unavailable tag");
    assert_contains(&body, "\"service\":\"shell\"", "global shell unavailable service");

    let (status, body) = http_post_status_body(port, &format!("/api/pty?location[directory]={dir}"), "{}");
    assert_eq!(status, 503, "POST /api/pty without host must be 503, body: {body}");
    assert_contains(&body, "ServiceUnavailableError", "pty unavailable tag");
    assert_contains(&body, "\"service\":\"pty\"", "pty unavailable service");
}

// ---------------------------------------------------------------------------
// Active (round 5): session param routes wired by main from the round-5
// session-engine methods (`Engine::fork_session`, `Engine::switch_agent`,
// `Engine::switch_model` in src/session.rs, plus the compact/context/diff
// methods). Paths, bodies and responses below are pinned to
// docs/spec/openapi.json (extracted via python):
//   POST /api/session/{sessionID}/fork    body {"before": msg_id|null}?
//                                         -> 200 {data: Session.Info}
//   POST /api/session/{sessionID}/agent   body {"agent": Agent.ID} (req)
//                                         -> 204
//   POST /api/session/{sessionID}/model   body {"model": Model.Ref} (req)
//                                         -> 204
//   POST /api/session/{sessionID}/compact body {"id"?, "delivery"?}?
//                                         -> 200 {data: Session.Inbox.Compaction}
//   GET  /api/session/{sessionID}/context -> 200 {data: Session.Message.Info[]}
//   GET  /api/session/{sessionID}/diff    -> 200 {data: FileDiff.Info[]}
// As of writing none of the six routes exists in src/main.rs /
// src/routes_misc.rs (probed: POSTs answer 405, GETs fall through to the
// HTML fallback), so all six tests are EXPECTED-RED until main wires the
// routes; they are deliberately active (not #[ignore]) so the wiring
// cannot land half-done without turning them green. The complementary
// range-validation / deleted-location tests above are active since
// round 11.
// ---------------------------------------------------------------------------

#[test]
fn session_fork_active_route() {
    let server = start_server();
    let port = server.port;
    let (session_id, _) = create_session(port, "{\"title\":\"Fork source\"}");

    // Seed one history message via the existing synthetic route so the
    // fork has history to copy (omitted `before` copies the full history).
    let (status, body) = http_post_status_body(
        port,
        &format!("/api/session/{session_id}/synthetic"),
        "{\"text\":\"Fork history\",\"resume\":false}",
    );
    assert_eq!(status, 200, "POST synthetic seed body: {body}");

    let (status, body) = http_post_status_body(port, &format!("/api/session/{session_id}/fork"), "{}");
    assert_eq!(status, 200, "POST fork body: {body}");
    assert_contains(&body, "\"data\":", "fork data envelope");
    let fork_id = extract_id(&body);
    assert_ne!(fork_id, session_id, "fork must mint a new session id: {body}");
    assert!(fork_id.starts_with("ses_"), "fork id must be ses_*: {fork_id}");
    // Session.Info per spec: a fork is a child of its source and records
    // the fork provenance {sessionID, boundary}.
    assert_contains(&body, &format!("\"parentID\":\"{session_id}\""), "fork parentID is source session");
    assert_contains(&body, "\"fork\":{", "fork info carries fork object");
    assert_contains(
        &body,
        &format!("\"sessionID\":\"{session_id}\""),
        "fork.sessionID is source session",
    );
    assert_contains(&body, "\"boundary\":{", "fork.boundary object present");

    // The fork is persisted under its new id, with the copied history.
    let (status, body) = http_get(port, &format!("/api/session/{fork_id}"));
    assert_eq!(status, 200, "GET forked session body: {body}");
    assert_contains(&body, &fork_id, "GET forked session id");
    let (status, body) = http_get(port, &format!("/api/session/{fork_id}/message"));
    assert_eq!(status, 200, "GET forked messages body: {body}");
    assert_contains(&body, "Fork history", "forked session copies source history");
    // Source session is untouched.
    let (status, body) = http_get(port, &format!("/api/session/{session_id}"));
    assert_eq!(status, 200, "GET source session after fork body: {body}");
    assert_contains(&body, &session_id, "source session id after fork");

    let missing = fake_id("ses");
    let (status, body) = http_post_status_body(port, &format!("/api/session/{missing}/fork"), "{}");
    assert_eq!(status, 404, "POST fork missing session body: {body}");
    assert_contains(&body, "SessionNotFoundError", "fork missing session tag");
    assert_contains(&body, &missing, "fork missing sessionID");
}

#[test]
fn session_agent_switch_active_route() {
    let server = start_server();
    let port = server.port;
    let (session_id, created) = create_session(port, "{}");
    assert_contains(&created, "\"agent\":\"build\"", "new session default agent (precondition)");

    let (status, body) = http_post_status_body(port, &format!("/api/session/{session_id}/agent"), "{\"agent\":\"plan\"}");
    assert_eq!(status, 204, "POST agent switch body: {body}");

    let (status, body) = http_get(port, &format!("/api/session/{session_id}"));
    assert_eq!(status, 200, "GET session after agent switch body: {body}");
    assert_contains(&body, "\"agent\":\"plan\"", "session agent after switch");

    // `agent` is required by the spec: {} is rejected (400 typed-error
    // envelope, or 422 from an extractor-based handler).
    let (status, body) = http_post_status_body(port, &format!("/api/session/{session_id}/agent"), "{}");
    assert!(
        status == 400 || status == 422,
        "POST agent switch without agent must be 400/422, got {status}: {body}"
    );

    let missing = fake_id("ses");
    let (status, body) = http_post_status_body(port, &format!("/api/session/{missing}/agent"), "{\"agent\":\"plan\"}");
    assert_eq!(status, 404, "POST agent switch missing session body: {body}");
    assert_contains(&body, "SessionNotFoundError", "agent switch missing session tag");
    assert_contains(&body, &missing, "agent switch missing sessionID");
}

#[test]
fn session_model_switch_active_route() {
    let server = start_server();
    let port = server.port;
    let (session_id, _) = create_session(port, "{}");

    let (status, body) = http_post_status_body(
        port,
        &format!("/api/session/{session_id}/model"),
        "{\"model\":{\"id\":\"m-switched\",\"providerID\":\"openrouter\"}}",
    );
    assert_eq!(status, 204, "POST model switch body: {body}");

    let (status, body) = http_get(port, &format!("/api/session/{session_id}"));
    assert_eq!(status, 200, "GET session after model switch body: {body}");
    assert_contains(&body, "\"model\":{", "session model present after switch");
    assert_contains(&body, "\"id\":\"m-switched\"", "session model id after switch");
    assert_contains(&body, "\"providerID\":\"openrouter\"", "session model provider after switch");

    // `model` (with Model.Ref id+providerID) is required by the spec.
    let (status, body) = http_post_status_body(port, &format!("/api/session/{session_id}/model"), "{}");
    assert!(
        status == 400 || status == 422,
        "POST model switch without model must be 400/422, got {status}: {body}"
    );

    let missing = fake_id("ses");
    let (status, body) = http_post_status_body(
        port,
        &format!("/api/session/{missing}/model"),
        "{\"model\":{\"id\":\"m-switched\",\"providerID\":\"openrouter\"}}",
    );
    assert_eq!(status, 404, "POST model switch missing session body: {body}");
    assert_contains(&body, "SessionNotFoundError", "model switch missing session tag");
    assert_contains(&body, &missing, "model switch missing sessionID");
}

#[test]
fn session_compact_active_route() {
    let server = start_server();
    let port = server.port;
    let (session_id, _) = create_session(port, "{}");

    // Empty body is spec-valid (id/delivery optional); delivery defaults
    // to "steer". Response is {data: Session.Inbox.Compaction}.
    let (status, body) = http_post_status_body(port, &format!("/api/session/{session_id}/compact"), "{}");
    assert_eq!(status, 200, "POST compact body: {body}");
    assert_contains(&body, "\"data\":{", "compact data envelope");
    let compaction_id = extract_id(&body);
    assert!(compaction_id.starts_with("msg_"), "compaction id must be msg_*: {compaction_id}");
    assert_contains(&body, &format!("\"sessionID\":\"{session_id}\""), "compaction sessionID");
    assert_contains(&body, "\"type\":\"compaction\"", "compaction type");
    assert_contains(&body, "\"payload\":", "compaction payload present");
    assert_contains(&body, "\"delivery\":\"steer\"", "compaction delivery defaults to steer");

    let missing = fake_id("ses");
    let (status, body) = http_post_status_body(port, &format!("/api/session/{missing}/compact"), "{}");
    assert_eq!(status, 404, "POST compact missing session body: {body}");
    assert_contains(&body, "SessionNotFoundError", "compact missing session tag");
    assert_contains(&body, &missing, "compact missing sessionID");
}

#[test]
fn session_context_active_route() {
    let server = start_server();
    let port = server.port;
    let (session_id, _) = create_session(port, "{}");

    // Shape-tolerant per spec {data: Session.Message.Info[]}: envelope
    // `data` array on an empty session first.
    let (status, body) = http_get(port, &format!("/api/session/{session_id}/context"));
    assert_eq!(status, 200, "GET context (empty) body: {body}");
    assert_contains(&body, "\"data\":[", "context data array (empty session)");

    // Seed a message; context is "all messages after the last compaction".
    let (status, body) = http_post_status_body(
        port,
        &format!("/api/session/{session_id}/synthetic"),
        "{\"text\":\"Context seed text\",\"resume\":false}",
    );
    assert_eq!(status, 200, "POST synthetic seed body: {body}");

    let (status, body) = http_get(port, &format!("/api/session/{session_id}/context"));
    assert_eq!(status, 200, "GET context (seeded) body: {body}");
    assert_contains(&body, "\"data\":[", "context data array (seeded session)");
    assert_contains(&body, "Context seed text", "context contains seeded message");

    let missing = fake_id("ses");
    let (status, body) = http_get(port, &format!("/api/session/{missing}/context"));
    assert_eq!(status, 404, "GET context missing session body: {body}");
    assert_contains(&body, "SessionNotFoundError", "context missing session tag");
    assert_contains(&body, &missing, "context missing sessionID");
}

#[test]
fn session_diff_active_route() {
    let server = start_server();
    let port = server.port;
    let (session_id, _) = create_session(port, "{}");

    // Spec {data: FileDiff.Info[]}: a session with no turns/files diffs empty.
    let (status, body) = http_get(port, &format!("/api/session/{session_id}/diff"));
    assert_eq!(status, 200, "GET diff body: {body}");
    assert_contains(&body, "\"data\":[]", "diff data array empty for new session");

    let missing = fake_id("ses");
    let (status, body) = http_get(port, &format!("/api/session/{missing}/diff"));
    assert_eq!(status, 404, "GET diff missing session body: {body}");
}

// ---------------------------------------------------------------------------
// Active (round 6): inbox routes, wired by the integrator from the
// round-6 Engine inbox (subagent 3) + storage (subagent 4) work:
//   POST   /api/session/{sessionID}/synthetic        -> 200 {data: Session.Inbox.Synthetic}
//   GET    /api/session/{sessionID}/inbox            -> 200 {data: Session.Inbox.Info[]}
//   PATCH  /api/session/{sessionID}/inbox/{inboxID}  -> {delivery} (spec 204)
//   DELETE /api/session/{sessionID}/inbox/{inboxID}  -> cancel (spec 204)
// POST /synthetic exists today but returns the legacy message_wire shape
// ({data:{id,time,text,type}}, no sessionID/payload/delivery); the three
// inbox routes do not exist yet. All three tests below are therefore
// EXPECTED-RED until that wiring lands, and deliberately active (not
// #[ignore]) so partial wiring cannot pass silently. Status tolerance:
// PATCH/DELETE accept any 2xx (spec says 204, but 200 is tolerated where
// the integrator returns the updated item); the authoritative check is
// always the state observed via a subsequent GET /inbox. Synthetic is
// seeded with resume:false so the item stays pending (not delivered)
// for the list/PATCH/DELETE assertions.
// ---------------------------------------------------------------------------

#[test]
fn session_synthetic_returns_inbox_item_active() {
    let server = start_server();
    let port = server.port;
    let (session_id, _) = create_session(port, "{}");

    // Spec Session.Inbox.Synthetic: {id, sessionID, time:{created},
    // type:"synthetic", payload:{text,...}, delivery}. `delivery` is an
    // enum (steer|queue); either is accepted here, the PATCH lifecycle
    // test below pins the queue transition via GET.
    let (status, body) = http_post_status_body(
        port,
        &format!("/api/session/{session_id}/synthetic"),
        "{\"text\":\"Inbox synthetic note\",\"resume\":false,\"delivery\":\"steer\"}",
    );
    assert_eq!(status, 200, "POST synthetic body: {body}");
    assert_contains(&body, "\"data\":{", "synthetic data envelope");
    let inbox_id = extract_id(&body);
    assert!(inbox_id.starts_with("msg_"), "synthetic inbox id must be msg_*: {inbox_id}");
    assert_contains(&body, &format!("\"sessionID\":\"{session_id}\""), "synthetic sessionID");
    assert_contains(&body, "\"type\":\"synthetic\"", "synthetic type");
    assert_contains(&body, "\"time\":{\"created\":", "synthetic time.created");
    assert_contains(&body, "\"payload\":{", "synthetic payload object");
    assert_contains(&body, "Inbox synthetic note", "synthetic payload text");
    assert!(
        body.contains("\"delivery\":\"steer\"") || body.contains("\"delivery\":\"queue\""),
        "synthetic delivery must be steer or queue: {body}"
    );
}

#[test]
fn session_inbox_list_patch_delete_active() {
    let server = start_server();
    let port = server.port;
    let (session_id, _) = create_session(port, "{}");

    // Empty inbox shape first: {data:[...]} (contents not pinned beyond
    // the array envelope on a freshly created session).
    let (status, body) = http_get(port, &format!("/api/session/{session_id}/inbox"));
    assert_eq!(status, 200, "GET inbox (empty) body: {body}");
    assert_contains(&body, "\"data\":[", "inbox data array (empty session)");

    // Seed one pending synthetic item (resume:false keeps it pending).
    // Seeding assertions stay tolerant (200 + extractable id) so this
    // lifecycle test measures the inbox routes even if the POST shape
    // test above is still red; the strict POST shape is pinned there.
    let (status, body) = http_post_status_body(
        port,
        &format!("/api/session/{session_id}/synthetic"),
        "{\"text\":\"Inbox lifecycle note\",\"resume\":false,\"delivery\":\"steer\"}",
    );
    assert_eq!(status, 200, "POST synthetic seed body: {body}");
    let inbox_id = extract_id(&body);
    assert!(inbox_id.starts_with("msg_"), "seeded inbox id must be msg_*: {inbox_id}");

    // GET inbox lists the pending synthetic item.
    let (status, body) = http_get(port, &format!("/api/session/{session_id}/inbox"));
    assert_eq!(status, 200, "GET inbox (seeded) body: {body}");
    assert_contains(&body, "\"data\":[", "inbox data array (seeded session)");
    assert_contains(&body, &inbox_id, "inbox contains synthetic item id");
    assert_contains(&body, &format!("\"sessionID\":\"{session_id}\""), "inbox item sessionID");
    assert_contains(&body, "\"type\":\"synthetic\"", "inbox item type");
    assert_contains(&body, "Inbox lifecycle note", "inbox item text");

    // PATCH delivery -> queue: accept any 2xx, then GET must reflect it.
    let (status, body) = http_request(
        "PATCH",
        port,
        &format!("/api/session/{session_id}/inbox/{inbox_id}"),
        Some("{\"delivery\":\"queue\"}"),
    );
    assert!(
        (200..300).contains(&status),
        "PATCH inbox delivery must be 2xx, got {status}: {body}"
    );
    let (status, body) = http_get(port, &format!("/api/session/{session_id}/inbox"));
    assert_eq!(status, 200, "GET inbox after PATCH body: {body}");
    assert_contains(&body, &inbox_id, "inbox item still listed after PATCH");
    assert_contains(&body, "\"delivery\":\"queue\"", "inbox item delivery after PATCH");

    // DELETE cancels the pending item: accept any 2xx, then GET must
    // no longer list it.
    let (status, body) = http_request("DELETE", port, &format!("/api/session/{session_id}/inbox/{inbox_id}"), None);
    assert!((200..300).contains(&status), "DELETE inbox item must be 2xx, got {status}: {body}");
    let (status, body) = http_get(port, &format!("/api/session/{session_id}/inbox"));
    assert_eq!(status, 200, "GET inbox after DELETE body: {body}");
    assert!(!body.contains(&inbox_id), "cancelled inbox item must be removed from list: {body}");
}

#[test]
fn session_inbox_missing_session_active() {
    let server = start_server();
    let missing = fake_id("ses");
    let (status, body) = http_get(server.port, &format!("/api/session/{missing}/inbox"));
    assert_eq!(status, 404, "GET inbox missing session body: {body}");
    assert_contains(&body, "SessionNotFoundError", "inbox missing session tag");
    assert_contains(&body, &missing, "inbox missing sessionID");
}

// ---------------------------------------------------------------------------
// Active (round 7): remaining session param routes, being wired by the
// routes_misc owner (subagent 1). None of the five routes below exists in
// src/main.rs / src/routes_misc.rs today (grep-verified), so all six tests
// are EXPECTED-RED until that wiring lands — deliberately active (not
// #[ignore]), same pattern as the round-5/6 sections above. Shapes are
// pinned to docs/spec/openapi.json, with two documented tolerances where
// the round-7 brief and the spec diverge:
//   * command body: brief sends {command, arguments}, spec sends
//     {name, text} (both required, additionalProperties:false). Bodies
//     below carry BOTH spellings so either parser sees its required
//     fields; `Json<Value>` handlers in this codebase ignore extras.
//   * environment body: brief sends {env}, spec sends {variables};
//     both keys are sent with the same map.
//   * known command success: brief expects 200 {data} (inbox-ish), spec
//     says 204 No Content. 200|204 accepted; a 200 must carry {data}.
// The brief's unknown-command example name "init" is NOT used as the
// unknown probe: GET /api/command hardcodes `init` (src/main.rs
// `list_commands`), so init may legitimately resolve as known. A unique
// name is unknown under any command registry.
// ---------------------------------------------------------------------------

#[test]
fn session_command_unknown_active_route() {
    let server = start_server();
    let port = server.port;
    let (session_id, _) = create_session(port, "{}");

    let unknown_command = "missing-cmd-xyz";
    let body =
        format!("{{\"command\":\"{unknown_command}\",\"name\":\"{unknown_command}\",\"arguments\":\"cmdarg42\",\"text\":\"cmdarg42\"}}");
    let (status, resp) = http_post_status_body(port, &format!("/api/session/{session_id}/command"), &body);
    assert_eq!(status, 404, "POST command unknown must be 404, body: {resp}");
    assert_contains(&resp, "CommandNotFoundError", "unknown command tag");
    assert_contains(&resp, &format!("\"command\":\"{unknown_command}\""), "unknown command name field");
    assert_contains(&resp, "\"message\":", "unknown command message field");

    // Missing session is also 404 (spec anyOf SessionNotFound |
    // CommandNotFound | LocationNotFound; tag not pinned here).
    let missing = fake_id("ses");
    let (status, resp) = http_post_status_body(port, &format!("/api/session/{missing}/command"), &body);
    assert_eq!(status, 404, "POST command missing session must be 404, body: {resp}");
}

#[test]
fn session_command_known_fixture_active_route() {
    // Fixture command `test` defined three ways so any discovery path in
    // the implementation finds it: legacy `command` and native `commands`
    // in opencode.json (both require `template` per config normalization)
    // and `.opencode/command/test.md` (written by spawn_with_config).
    let opencode_json = r#"{"command":{"test":{"template":"TestCommandTemplate42 $ARGUMENTS","description":"fixture test command"}},"commands":{"test":{"template":"TestCommandTemplate42 $ARGUMENTS","description":"fixture test command"}}}"#;
    let server = spawn_with_config(opencode_json);
    let port = server.port;
    let (session_id, _) = create_session(port, "{}");

    let (status, resp) = http_post_status_body(
        port,
        &format!("/api/session/{session_id}/command"),
        "{\"command\":\"test\",\"name\":\"test\",\"arguments\":\"cmdarg42\",\"text\":\"cmdarg42\"}",
    );
    assert!(
        status == 200 || status == 204,
        "POST known command must be 200 (brief) or 204 (spec), got {status}: {resp}"
    );
    assert!(
        !resp.contains("CommandNotFoundError"),
        "known command must not answer CommandNotFoundError: {resp}"
    );
    if status == 200 {
        assert_contains(&resp, "\"data\":", "known command data envelope");
    }

    // Inbox-ish follow-up: when the 200 shape carries the enqueued item
    // id, that item must be listed in the session inbox.
    if resp.contains("\"id\":\"") {
        let item_id = extract_id(&resp);
        assert!(item_id.starts_with("msg_"), "known command item id must be msg_*: {item_id}");
        let (status, body) = http_get(port, &format!("/api/session/{session_id}/inbox"));
        assert_eq!(status, 200, "GET inbox after known command body: {body}");
        assert_contains(&body, &item_id, "inbox contains known-command item");
        assert_contains(&body, &format!("\"sessionID\":\"{session_id}\""), "inbox item sessionID");
    }
}

#[test]
fn session_environment_put_active_route() {
    let server = start_server();
    let port = server.port;
    let (session_id, _) = create_session(port, "{}");

    // Both spellings sent: brief {env:{...}}, spec {variables:{...}}.
    let (status, body) = http_request(
        "PUT",
        port,
        &format!("/api/session/{session_id}/environment"),
        Some("{\"env\":{\"A\":\"1\"},\"variables\":{\"A\":\"1\"}}"),
    );
    assert!((200..300).contains(&status), "PUT environment must be 2xx, got {status}: {body}");

    let missing = fake_id("ses");
    let (status, body) = http_request(
        "PUT",
        port,
        &format!("/api/session/{missing}/environment"),
        Some("{\"env\":{\"A\":\"1\"},\"variables\":{\"A\":\"1\"}}"),
    );
    assert_eq!(status, 404, "PUT environment missing session body: {body}");
    assert_contains(&body, "SessionNotFoundError", "environment missing session tag");
    assert_contains(&body, &missing, "environment missing sessionID");
}

#[test]
fn session_generate_no_provider_active_route() {
    let server = start_server();
    let port = server.port;
    let (session_id, _) = create_session(port, "{}");

    // Fresh server: no provider key configured for the session model, so
    // generation cannot succeed. Brief accepts 502 ProviderRequestError
    // or 503 (spec: 503 ServiceUnavailableError); _tag must be present
    // and name one of the two.
    let (status, body) = http_post_status_body(port, &format!("/api/session/{session_id}/generate"), "{\"prompt\":\"hi\"}");
    assert!(
        status == 502 || status == 503,
        "POST generate without provider must be 502/503, got {status}: {body}"
    );
    assert_contains(&body, "\"_tag\":\"", "generate error _tag present");
    assert!(
        body.contains("ProviderRequestError") || body.contains("ServiceUnavailableError"),
        "generate error tag must be ProviderRequestError or ServiceUnavailableError: {body}"
    );
}

#[test]
fn session_message_get_found_missing_active_route() {
    let server = start_server();
    let port = server.port;
    let (session_id, _) = create_session(port, "{}");

    // Seed via synthetic. NOTE: POST /synthetic today returns the INBOX
    // item id (src/main.rs `session_synthetic` returns the enqueue item;
    // the stored message id is minted separately in
    // `Engine::add_synthetic`), so the found-case id is taken from the
    // message list — the messages()-backed lookup the route is specified
    // against (docs/r5-session-notes.md row 11).
    let (status, body) = http_post_status_body(
        port,
        &format!("/api/session/{session_id}/synthetic"),
        "{\"text\":\"Message get seed\",\"resume\":false}",
    );
    assert_eq!(status, 200, "POST synthetic seed body: {body}");

    let (status, body) = http_get(port, &format!("/api/session/{session_id}/message"));
    assert_eq!(status, 200, "GET message list (seeded) body: {body}");
    let listed = ids_in_order(&body);
    assert!(!listed.is_empty(), "seeded synthetic must appear in message list: {body}");
    let message_id = listed[0].clone();
    assert!(message_id.starts_with("msg_"), "seeded message id must be msg_*: {message_id}");

    let (status, body) = http_get(port, &format!("/api/session/{session_id}/message/{message_id}"));
    assert_eq!(status, 200, "GET message by id body: {body}");
    assert_contains(&body, "\"data\":", "message get data envelope");
    assert_contains(&body, &message_id, "message get id");
    assert_contains(&body, "\"type\":\"synthetic\"", "message get synthetic type");
    assert_contains(&body, "Message get seed", "message get text");

    let missing_message = fake_id("msg");
    let (status, body) = http_get(port, &format!("/api/session/{session_id}/message/{missing_message}"));
    assert_eq!(status, 404, "GET missing message body: {body}");
    assert_contains(&body, "MessageNotFoundError", "missing message tag");
    assert_contains(&body, &format!("\"sessionID\":\"{session_id}\""), "missing message sessionID");
    assert_contains(&body, &format!("\"messageID\":\"{missing_message}\""), "missing message messageID");

    // Missing session: 404 (spec anyOf SessionNotFound | MessageNotFound;
    // tag not pinned here).
    let missing_session = fake_id("ses");
    let (status, body) = http_get(port, &format!("/api/session/{missing_session}/message/{message_id}"));
    assert_eq!(status, 404, "GET message missing session body: {body}");
}

#[test]
fn session_background_active_route() {
    let server = start_server();
    let port = server.port;
    let (session_id, _) = create_session(port, "{}");

    // Idle session: spec says backgrounding is a no-op -> 204; any 2xx
    // accepted here (brief: "POST .../background -> 2xx").
    let (status, body) = http_post_status_body(port, &format!("/api/session/{session_id}/background"), "{}");
    assert!((200..300).contains(&status), "POST background must be 2xx, got {status}: {body}");

    let missing = fake_id("ses");
    let (status, body) = http_post_status_body(port, &format!("/api/session/{missing}/background"), "{}");
    assert_eq!(status, 404, "POST background missing session body: {body}");
    assert_contains(&body, "SessionNotFoundError", "background missing session tag");
    assert_contains(&body, &missing, "background missing sessionID");
}

/// R20 G1: pending inbox items are persisted (`inbox_items`), so they
/// survive a server restart on the same DB file — including delivery
/// patches — while cancelled items stay gone. Before the fix the
/// inbox was memory-only and `GET …/inbox` returned `[]` after restart.
#[test]
fn inbox_survives_server_restart_active() {
    let mut server = start_server();
    let port = server.port;
    let (session_id, _) = create_session(port, "{}");

    // Enqueue a synthetic inbox item (resume:false keeps it pending).
    let (status, body) = http_post_status_body(
        port,
        &format!("/api/session/{session_id}/synthetic"),
        "{\"text\":\"durable inbox item\",\"resume\":false}",
    );
    assert_eq!(status, 200, "POST synthetic body: {body}");
    let item_id = extract_id(&body);
    assert!(item_id.starts_with("msg_"), "inbox item id must be msg_*: {item_id}");

    // A second item that we cancel before the restart.
    let (status, body) = http_post_status_body(
        port,
        &format!("/api/session/{session_id}/synthetic"),
        "{\"text\":\"cancel me\",\"resume\":false}",
    );
    assert_eq!(status, 200, "POST synthetic second body: {body}");
    let cancelled_id = extract_id(&body);

    // Patch delivery on the surviving item, cancel the other.
    let (status, body) = http_request(
        "PATCH",
        port,
        &format!("/api/session/{session_id}/inbox/{item_id}"),
        Some("{\"delivery\":\"queue\"}"),
    );
    assert_eq!(status, 204, "PATCH inbox body: {body}");
    let (status, body) = http_request("DELETE", port, &format!("/api/session/{session_id}/inbox/{cancelled_id}"), None);
    assert_eq!(status, 204, "DELETE inbox body: {body}");

    let (status, body) = http_get(port, &format!("/api/session/{session_id}/inbox"));
    assert_eq!(status, 200, "GET inbox before restart body: {body}");
    assert_contains(&body, &item_id, "inbox item before restart");
    assert!(
        !body.contains(&cancelled_id),
        "cancelled item must be absent before restart: {body}"
    );

    // Restart the server process on the identical DB file/directory.
    server.child.kill().expect("kill first server");
    server.child.wait().expect("reap first server");
    server.child = Command::new(env!("CARGO_BIN_EXE_opencode-rust"))
        .env("OPENCODE_RUST_PORT", port.to_string())
        .env("OPENCODE_RUST_HOST", HOST)
        .env("OPENCODE_RUST_DB", &server.db_path)
        .env("OPENCODE_RUST_DIRECTORY", &server.directory)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn restarted opencode-rust binary");
    server.wait_until_ready();

    let (status, body) = http_get(port, &format!("/api/session/{session_id}/inbox"));
    assert_eq!(status, 200, "GET inbox after restart body: {body}");
    assert_contains(&body, &item_id, "inbox item survives restart");
    assert_contains(
        &body,
        &format!("\"sessionID\":\"{session_id}\""),
        "inbox item sessionID after restart",
    );
    assert_contains(&body, "\"delivery\":\"queue\"", "patched delivery survives restart");
    assert_contains(&body, "\"type\":\"synthetic\"", "inbox item kind survives restart");
    assert!(!body.contains(&cancelled_id), "cancelled item must stay gone after restart: {body}");
}

// ---------------------------------------------------------------------------
// Active: upstream v2.6.0 `packages/server/test/scratch.test.ts`.
// ---------------------------------------------------------------------------

#[test]
fn scratch_creation_rejected_when_no_project_disabled() {
    let server = start_scratch_server("-no_project");
    let (status, body) = http_request("POST", server.port, "/api/experimental/location/scratch", None);
    assert_eq!(status, 403, "scratch with no_project disabled body: {body}");
    assert_contains(&body, "\"_tag\":\"ForbiddenError\"", "scratch disabled tag");
    assert_contains(&body, "\"message\":\"No project is disabled\"", "scratch disabled message");
}

#[test]
fn scratch_sessions_have_independent_roots_and_move_to_listed_project() {
    let server = start_scratch_server("no_project");
    let port = server.port;
    let create_scratch = || -> String {
        let (status, body) = http_request("POST", port, "/api/experimental/location/scratch", None);
        assert_eq!(status, 200, "POST scratch body: {body}");
        let directory = extract_str_field(&body, "directory");
        assert!(
            std::path::Path::new(&directory).is_dir(),
            "scratch directory must exist: {directory}"
        );
        directory
    };
    let first_location = create_scratch();
    let second_location = create_scratch();
    assert_ne!(first_location, second_location, "scratch locations must be distinct");

    let create_scratch_session = |location: &str| -> (String, String) {
        let body = format!("{{\"location\":{{\"directory\":\"{location}\"}}}}");
        let (status, resp) = http_post_status_body(port, "/api/session", &body);
        assert_eq!(status, 200, "create scratch session body: {resp}");
        assert_contains(
            &resp,
            &format!("\"location\":{{\"directory\":\"{location}\"}}"),
            "scratch session keeps location",
        );
        let project_id = extract_str_field(&resp, "projectID");
        assert!(project_id.starts_with("scratch-"), "scratch projectID: {resp}");
        (extract_id(&resp), resp)
    };
    let (first_id, first_body) = create_scratch_session(&first_location);
    let (second_id, second_body) = create_scratch_session(&second_location);
    let first_project = extract_str_field(&first_body, "projectID");
    let second_project = extract_str_field(&second_body, "projectID");
    assert_ne!(first_project, second_project, "scratch project IDs must be distinct");

    let (status, projects) = http_get(port, "/api/project?archived=true");
    assert_eq!(status, 200, "project list body: {projects}");
    assert!(!projects.contains(&first_project), "scratch project must not be listed: {projects}");
    assert!(
        !projects.contains(&second_project),
        "scratch project must not be listed: {projects}"
    );

    let target = temp_subdir("scratch-target");
    let target_path = target.display().to_string();
    let (status, body) = http_request(
        "POST",
        port,
        &format!("/api/session/{first_id}/move"),
        Some(&format!("{{\"directory\":\"{target_path}\"}}")),
    );
    assert_eq!(status, 204, "move scratch session body: {body}");

    let mut moved_body = String::new();
    for _ in 0..100 {
        let (status, body) = http_get(port, &format!("/api/session/{first_id}"));
        assert_eq!(status, 200, "GET moved scratch session body: {body}");
        moved_body = body;
        if moved_body.contains(&format!("\"directory\":\"{target_path}\"")) {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_contains(&moved_body, &format!("\"directory\":\"{target_path}\""), "moved location");
    let moved_project = extract_str_field(&moved_body, "projectID");
    assert!(
        !moved_project.starts_with("scratch-"),
        "moved projectID must leave scratch namespace: {moved_body}"
    );

    let (status, second) = http_get(port, &format!("/api/session/{second_id}"));
    assert_eq!(status, 200, "GET second scratch session body: {second}");
    assert_contains(
        &second,
        &format!("\"directory\":\"{second_location}\""),
        "second scratch session unchanged",
    );
    assert_eq!(
        extract_str_field(&second, "projectID"),
        second_project,
        "second projectID unchanged"
    );

    let (status, projects) = http_get(port, "/api/project");
    assert_eq!(status, 200, "project list after move body: {projects}");
    let target_canonical = std::fs::canonicalize(&target)
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| target_path.clone());
    assert!(
        projects.contains(&format!("\"canonical\":\"{target_canonical}\""))
            || projects.contains(&format!("\"canonical\":\"{target_path}\"")),
        "moved-to project must be listed with canonical target: {projects}"
    );
    let _ = std::fs::remove_dir_all(&target);
}
