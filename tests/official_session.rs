//! Std-only HTTP tests translating upstream `packages/server/test/
//! session-{create,update,delete-interactions,unarchive}.test.ts`.
//!
//! Helper pattern copied from `tests/conformance.rs`: spawn the compiled
//! binary (`CARGO_BIN_EXE_opencode-rust`) and speak HTTP/1.1 over raw
//! `TcpStream`s. No external crates are used. Assertions follow the
//! upstream tests (and upstream handler semantics), not current Rust
//! behaviour; where `main.rs`/`routes_misc.rs` wiring is missing a test
//! fails — see `docs/official-session-notes.md`.

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PORT: u16 = 14211;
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

// ---- extra helpers (same std-only pattern as conformance.rs) ----

fn http_request_headers(method: &str, port: u16, path: &str, body: Option<&str>, headers: &[(&str, &str)]) -> (u16, String) {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream =
        TcpStream::connect_timeout(&addr, Duration::from_secs(2)).unwrap_or_else(|err| panic!("{method} {path} connect failed: {err}"));
    stream.set_read_timeout(Some(Duration::from_secs(10))).expect("set read timeout");
    stream.set_write_timeout(Some(Duration::from_secs(5))).expect("set write timeout");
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
    stream
        .write_all(request.as_bytes())
        .unwrap_or_else(|err| panic!("{method} {path} write failed: {err}"));
    let raw = read_response(&mut stream).unwrap_or_else(|err| panic!("{method} {path} read failed: {err}"));
    parse_response(&raw).unwrap_or_else(|err| panic!("{method} {path} parse failed: {err}"))
}

fn http_patch(port: u16, path: &str, body: &str) -> (u16, String) {
    http_request("PATCH", port, path, Some(body))
}

/// Session ids (`ses_...`) among every `"id":"..."` value, in order.
/// Session infos embed a nested model `id`, so model ids are filtered out
/// by the `ses_` prefix `gen_id("ses")` stamps on session ids.
fn extract_all_ids(body: &str) -> Vec<String> {
    let marker = "\"id\":\"";
    let mut out = Vec::new();
    let mut from = 0usize;
    while let Some(rel) = body[from..].find(marker) {
        let start = from + rel + marker.len();
        let Some(end_rel) = body[start..].find('"') else { break };
        let id = &body[start..start + end_rel];
        if id.starts_with("ses_") {
            out.push(id.to_string());
        }
        from = start + end_rel + 1;
    }
    out
}

/// `directory` of the first `"location":{"directory":"..."}` object.
fn location_directory(body: &str) -> Option<String> {
    let marker = "\"location\":{\"directory\":\"";
    let start = body.find(marker)? + marker.len();
    let rest = &body[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

/// True when `time.archived` is present as a number (upstream: a timestamp).
fn has_archived_stamp(body: &str) -> bool {
    let Some(pos) = body.find("\"archived\":") else { return false };
    body[pos + "\"archived\":".len()..]
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_digit())
}

fn assert_not_contains(body: &str, needle: &str, context: &str) {
    assert!(!body.contains(needle), "{context}: did not expect {needle:?} in body: {body}");
}

fn create_session(port: u16, body: &str) -> (String, String) {
    let (status, resp) = http_post_status_body(port, "/api/session", body);
    assert_eq!(status, 200, "POST /api/session {body} body: {resp}");
    (extract_id(&resp), resp)
}

fn get_session(port: u16, id: &str) -> (u16, String) {
    http_get(port, &format!("/api/session/{id}"))
}

fn listed_ids(port: u16, query: &str) -> Vec<String> {
    let (status, body) = http_get(port, &format!("/api/session?{query}"));
    assert_eq!(status, 200, "GET /api/session?{query} body: {body}");
    extract_all_ids(&body)
}

/// Poll like upstream `untilEmpty`: until `path` stops mentioning `id`
/// (1s budget), returning the last body either way.
fn wait_until_id_gone(port: u16, path: &str, headers: &[(&str, &str)], id: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        let (_status, body) = http_request_headers("GET", port, path, None, headers);
        if !body.contains(id) || Instant::now() >= deadline {
            return body;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

// ---- session-create.test.ts ----

#[test]
fn create_child_at_parent_location_and_lists_under_parent() {
    let server = start_server();
    let port = server.port;

    let (parent_id, parent_body) = create_session(port, "{\"title\":\"Parent\"}");
    let parent_location =
        location_directory(&parent_body).unwrap_or_else(|| panic!("parent create must carry a location directory: {parent_body}"));

    let (child_id, child_body) = create_session(
        port,
        &format!("{{\"parentID\":\"{parent_id}\",\"title\":\"Child\",\"location\":{{\"directory\":\"/unused\"}}}}"),
    );
    assert_ne!(child_id, parent_id, "child id must differ from parent");
    assert_contains(&child_body, &format!("\"parentID\":\"{parent_id}\""), "child parentID");
    assert_eq!(
        location_directory(&child_body).as_deref(),
        Some(parent_location.as_str()),
        "child must inherit parent location, ignoring supplied /unused: {child_body}"
    );

    let ids = listed_ids(port, &format!("parentID={parent_id}"));
    assert_eq!(ids, vec![child_id.clone()], "list ?parentID=<parent> must be exactly [child]");
}

#[test]
fn create_child_of_missing_parent_returns_session_not_found() {
    let server = start_server();
    let missing = "ses_doesnotexist0001";
    let body = format!("{{\"parentID\":\"{missing}\",\"title\":\"Child\"}}");
    let (status, resp) = http_post_status_body(server.port, "/api/session", &body);
    assert_eq!(status, 404, "POST child of missing parent body: {resp}");
    assert_contains(&resp, "\"_tag\":\"SessionNotFoundError\"", "missing parent error tag");
    assert_contains(&resp, &format!("\"sessionID\":\"{missing}\""), "missing parent error sessionID");
}

#[test]
fn create_child_inherits_agent_and_model_unless_supplied() {
    let server = start_server();
    let port = server.port;
    let (parent_id, _) = create_session(
        port,
        "{\"title\":\"P\",\"agent\":\"plan\",\"model\":{\"id\":\"m-x\",\"providerID\":\"opencode-go\"}}",
    );

    let (_child_id, child_body) = create_session(port, &format!("{{\"parentID\":\"{parent_id}\"}}"));
    assert_contains(&child_body, "\"agent\":\"plan\"", "child inherits parent agent when omitted");
    assert_contains(&child_body, "\"id\":\"m-x\"", "child inherits parent model when omitted");
    assert_contains(
        &child_body,
        "\"providerID\":\"opencode-go\"",
        "child inherits parent model provider",
    );

    let (_explicit_id, explicit_body) = create_session(
        port,
        &format!("{{\"parentID\":\"{parent_id}\",\"agent\":\"build\",\"model\":{{\"id\":\"m-y\",\"providerID\":\"openrouter\"}}}}"),
    );
    assert_contains(&explicit_body, "\"agent\":\"build\"", "explicit child agent wins over parent");
    assert_contains(&explicit_body, "\"id\":\"m-y\"", "explicit child model wins over parent");
}

#[test]
fn list_parent_filter_root_and_children() {
    let server = start_server();
    let port = server.port;
    let (root_a, _) = create_session(port, "{\"title\":\"A\"}");
    let (child_b, _) = create_session(port, &format!("{{\"parentID\":\"{root_a}\",\"title\":\"B\"}}"));
    let (root_c, _) = create_session(port, "{\"title\":\"C\"}");

    let children = listed_ids(port, &format!("parentID={root_a}"));
    assert_eq!(children, vec![child_b.clone()], "?parentID=<root> lists only its children");

    let roots = listed_ids(port, "parentID=null");
    assert!(roots.contains(&root_a), "?parentID=null must contain root A: {roots:?}");
    assert!(roots.contains(&root_c), "?parentID=null must contain root C: {roots:?}");
    assert!(!roots.contains(&child_b), "?parentID=null must not contain child B: {roots:?}");
}

// ---- session-update.test.ts ----

#[test]
fn patch_updates_title_metadata_and_permissions() {
    let server = start_server();
    let port = server.port;
    let (id, _) = create_session(port, "{\"metadata\":{\"source\":\"create\",\"stale\":true}}");
    let path = format!("/api/session/{id}");

    let (status, body) = http_patch(port, &path, "{\"title\":\"New title\"}");
    assert_eq!(status, 204, "PATCH title body: {body}");
    let (status, body) = http_patch(port, &path, "{\"metadata\":{\"source\":\"patch\"}}");
    assert_eq!(status, 204, "PATCH metadata body: {body}");
    let (status, body) = http_patch(
        port,
        &path,
        "{\"permissions\":[{\"action\":\"shell\",\"resource\":\"*\",\"effect\":\"ask\"}]}",
    );
    assert_eq!(status, 204, "PATCH permissions body: {body}");

    let (status, body) = get_session(port, &id);
    assert_eq!(status, 200, "GET after PATCH body: {body}");
    assert_contains(&body, "\"title\":\"New title\"", "patched title");
    assert_contains(&body, "\"metadata\":{\"source\":\"patch\"}", "patched metadata replaces wholesale");
    assert_not_contains(&body, "\"stale\":true", "stale metadata key must be replaced, not merged");
    assert_contains(&body, "\"permissions\":[", "patched permissions present");
    assert_contains(&body, "\"action\":\"shell\"", "patched permission action");
    assert_contains(&body, "\"effect\":\"ask\"", "patched permission effect");
}

#[test]
fn patch_archives_and_unarchives() {
    let server = start_server();
    let port = server.port;
    let (id, _) = create_session(port, "{}");
    let path = format!("/api/session/{id}");

    let (status, body) = http_patch(port, &path, "{\"archived\":true}");
    assert_eq!(status, 204, "PATCH archived=true body: {body}");
    let (status, body) = get_session(port, &id);
    assert_eq!(status, 200, "GET archived session body: {body}");
    assert!(
        has_archived_stamp(&body),
        "archived session must carry numeric time.archived: {body}"
    );
    assert!(
        listed_ids(port, "archived=true").contains(&id),
        "?archived=true must contain archived id"
    );
    assert!(
        !listed_ids(port, "archived=false").contains(&id),
        "?archived=false must exclude archived id"
    );

    let (status, body) = http_patch(port, &path, "{\"archived\":false}");
    assert_eq!(status, 204, "PATCH archived=false body: {body}");
    let (status, body) = get_session(port, &id);
    assert_eq!(status, 200, "GET unarchived session body: {body}");
    assert!(!has_archived_stamp(&body), "unarchived session must have no time.archived: {body}");
    assert!(
        listed_ids(port, "archived=false").contains(&id),
        "?archived=false must contain restored id"
    );
}

#[test]
fn patch_missing_session_returns_session_not_found() {
    let server = start_server();
    let (status, body) = http_patch(server.port, "/api/session/ses_doesnotexist0002", "{\"title\":\"x\"}");
    assert_eq!(status, 404, "PATCH missing session body: {body}");
    assert_contains(&body, "\"_tag\":\"SessionNotFoundError\"", "PATCH missing session tag");
}

// ---- session-unarchive.test.ts ----

#[test]
fn prompt_shell_synthetic_leave_archived_session_archived() {
    let server = start_server();
    let port = server.port;

    // One archived session per verb, as in the three upstream cases.
    for (verb, payload) in [
        ("prompt", "{\"text\":\"hello\",\"resume\":false}"),
        ("shell", "{\"command\":\"true\"}"),
        ("synthetic", "{\"text\":\"background notice\",\"resume\":false}"),
    ] {
        let (id, _) = create_session(port, "{}");
        let path = format!("/api/session/{id}");
        let (status, body) = http_patch(port, &path, "{\"archived\":true}");
        assert_eq!(status, 204, "PATCH archived=true ({verb}) body: {body}");
        let (status, body) = get_session(port, &id);
        assert_eq!(status, 200, "GET archived ({verb}) body: {body}");
        assert!(has_archived_stamp(&body), "precondition: session archived ({verb}): {body}");

        let (status, body) = http_request("POST", port, &format!("{path}/{verb}"), Some(payload));
        assert!(
            status < 300,
            "POST {verb} on archived session must succeed (<300), got {status}: {body}"
        );

        let (status, body) = get_session(port, &id);
        assert_eq!(status, 200, "GET after {verb} body: {body}");
        assert!(has_archived_stamp(&body), "{verb} must leave archived session archived: {body}");
    }
}

// ---- session-delete-interactions.test.ts ----

#[test]
fn delete_session_leaves_no_pending_form_or_permission() {
    let server = start_server();
    let port = server.port;
    let directory = server.directory.display().to_string();
    let headers: [(&str, &str); 1] = [("x-opencode-directory", &directory)];

    let (id, _) = create_session(port, &format!("{{\"location\":{{\"directory\":\"{directory}\"}}}}"));

    let (status, form_body) = http_request_headers(
        "POST",
        port,
        &format!("/api/session/{id}/form"),
        Some("{\"title\":\"Pick one\",\"fields\":[{\"key\":\"answer\",\"type\":\"string\"}]}"),
        &headers,
    );
    assert_eq!(status, 200, "POST form body: {form_body}");
    let form_id = extract_id(&form_body);

    let (status, perm_body) = http_request_headers(
        "POST",
        port,
        &format!("/api/session/{id}/permission"),
        Some("{\"action\":\"shell\",\"resources\":[\"pwd\"]}"),
        &headers,
    );
    assert_eq!(status, 200, "POST permission body: {perm_body}");
    assert_contains(&perm_body, "\"effect\":\"ask\"", "permission defaults to ask");
    let permission_id = extract_id(&perm_body);

    let (_status, body) = http_request_headers("GET", port, "/api/form", None, &headers);
    assert_contains(&body, &form_id, "pending form listed before delete");
    let (_status, body) = http_request_headers("GET", port, "/api/permission/request", None, &headers);
    assert_contains(&body, &permission_id, "pending permission listed before delete");

    let (status, body) = http_request_headers("DELETE", port, &format!("/api/session/{id}"), None, &headers);
    assert_eq!(status, 204, "DELETE session body: {body}");

    let body = wait_until_id_gone(port, "/api/form", &headers, &form_id);
    assert_not_contains(&body, &form_id, "no pending form after delete");
    assert_contains(&body, "\"data\":[]", "form list empty after delete");
    let body = wait_until_id_gone(port, "/api/permission/request", &headers, &permission_id);
    assert_not_contains(&body, &permission_id, "no pending permission after delete");
    assert_contains(&body, "\"data\":[]", "permission list empty after delete");
}

#[test]
fn delete_parent_deletes_children() {
    let server = start_server();
    let port = server.port;
    let (parent_id, _) = create_session(port, "{\"title\":\"Parent\"}");
    let (child_id, _) = create_session(port, &format!("{{\"parentID\":\"{parent_id}\",\"title\":\"Child\"}}"));
    let (grandchild_id, _) = create_session(port, &format!("{{\"parentID\":\"{child_id}\",\"title\":\"Grandchild\"}}"));

    let (status, body) = http_delete(port, &format!("/api/session/{parent_id}"));
    assert_eq!(status, 204, "DELETE parent body: {body}");

    for gone in [&parent_id, &child_id, &grandchild_id] {
        let (status, _) = get_session(port, gone);
        assert_eq!(status, 404, "GET {gone} after parent delete must be 404");
    }
    let ids = listed_ids(port, &format!("parentID={parent_id}"));
    assert!(!ids.contains(&child_id), "children of deleted parent must be gone: {ids:?}");
}

// ---- revert routes (upstream core `session-revert`, no upstream server file) ----

#[test]
fn revert_stage_clear_commit_http_semantics() {
    let server = start_server();
    let port = server.port;
    let (id, _) = create_session(port, "{\"title\":\"Revert\"}");

    let (status, body) = http_request(
        "POST",
        port,
        &format!("/api/session/{id}/shell"),
        Some("{\"command\":\"echo keep me\"}"),
    );
    assert_eq!(status, 204, "seed one body: {body}");
    let (status, body) = http_request(
        "POST",
        port,
        &format!("/api/session/{id}/shell"),
        Some("{\"command\":\"echo drop me\"}"),
    );
    assert_eq!(status, 204, "seed two body: {body}");
    let (status, messages) = http_get(port, &format!("/api/session/{id}/message"));
    assert_eq!(status, 200, "seeded messages: {messages}");
    let parsed: serde_json::Value = serde_json::from_str(&messages).expect("messages json");
    let id_for_text = |text: &str| -> String {
        parsed["data"]
            .as_array()
            .and_then(|items| items.iter().find(|item| item.to_string().contains(text)))
            .and_then(|item| item["id"].as_str())
            .map(str::to_owned)
            .unwrap_or_else(|| panic!("message {text} in {messages}"))
    };
    let msg_keep = id_for_text("echo keep me");
    let msg_drop = id_for_text("echo drop me");
    assert_ne!(msg_keep, msg_drop, "distinct seeded message ids");

    // Nothing staged: clear/commit are both idempotent 204 no-ops.
    let (status, body) = http_request("DELETE", port, &format!("/api/session/{id}/revert"), None);
    assert_eq!(status, 204, "clear with nothing staged: {body}");
    let (status, body) = http_request("POST", port, &format!("/api/session/{id}/revert/commit"), None);
    assert_eq!(status, 204, "commit with nothing staged: {body}");

    // Stage returns canonical `{messageID, files: []}` and persists on info.
    let (status, body) = http_post_status_body(
        port,
        &format!("/api/session/{id}/revert/stage"),
        &format!("{{\"messageID\":\"{msg_drop}\"}}"),
    );
    assert_eq!(status, 200, "stage body: {body}");
    assert_contains(&body, "\"messageID\":\"", "stage data messageID");
    assert_contains(&body, &msg_drop, "stage boundary id");
    assert_contains(&body, "\"files\":[]", "stage canonical files array");
    let (status, body) = get_session(port, &id);
    assert_eq!(status, 200, "get staged session: {body}");
    assert_contains(&body, &msg_drop, "staged boundary persisted in info.revert");

    // Non-boolean `files` is rejected 400; unknown boundary is 404 MessageNotFound.
    let (status, body) = http_post_status_body(
        port,
        &format!("/api/session/{id}/revert/stage"),
        &format!("{{\"messageID\":\"{msg_keep}\",\"files\":\"yes\"}}"),
    );
    assert_eq!(status, 400, "non-bool files rejected: {body}");
    let (status, body) = http_post_status_body(port, &format!("/api/session/{id}/revert/stage"), "{\"messageID\":\"msg_missing\"}");
    assert_eq!(status, 404, "unknown boundary body: {body}");
    assert_contains(&body, "\"_tag\":\"MessageNotFoundError\"", "unknown boundary tag");
    assert_contains(&body, "\"message\":\"Message not found: msg_missing\"", "unknown boundary message");

    // Clear restores no-revert state with messages untouched.
    let (status, body) = http_request("DELETE", port, &format!("/api/session/{id}/revert"), None);
    assert_eq!(status, 204, "clear staged body: {body}");
    let (status, body) = http_get(port, &format!("/api/session/{id}/message"));
    assert_eq!(status, 200, "messages after clear: {body}");
    assert_contains(&body, &msg_keep, "first message still present after clear");
    assert_contains(&body, &msg_drop, "second message still present after clear");

    // Re-stage with explicit files:false then commit: boundary inclusive,
    // so the boundary message and everything after it disappear.
    let (status, body) = http_post_status_body(
        port,
        &format!("/api/session/{id}/revert/stage"),
        &format!("{{\"messageID\":\"{msg_drop}\",\"files\":false}}"),
    );
    assert_eq!(status, 200, "restage body: {body}");
    let (status, body) = http_request("POST", port, &format!("/api/session/{id}/revert/commit"), None);
    assert_eq!(status, 204, "commit body: {body}");
    let (status, body) = http_get(port, &format!("/api/session/{id}/message"));
    assert_eq!(status, 200, "messages after commit: {body}");
    assert_contains(&body, &msg_keep, "pre-boundary message kept");
    assert!(!body.contains(&msg_drop), "boundary message removed: {body}");
    let (status, body) = get_session(port, &id);
    assert_eq!(status, 200, "session after commit: {body}");
    assert!(!body.contains("\"revert\":"), "revert cleared from session info: {body}");
}
