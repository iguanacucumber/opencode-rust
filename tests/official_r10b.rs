//! Round-10b active ports (std-only, black-box HTTP) of upstream
//! `packages/server/test/` cases against the `opencode-rust` binary.
//!
//! Sources (read in `/tmp/opencode/upstream`):
//! - `space.test.ts` — write+sync snapshot (`:82-117`) and the offline
//!   delta (`:155-182`); subscribe on a never-existent stream
//!   (`:145-153`). NOTE on method: upstream sync is **POST**
//!   (`packages/protocol/src/groups/space.ts:39` `HttpApiEndpoint.post`;
//!   the test's own `post` helper at `space.test.ts:193-200` posts to
//!   `sync`/`subscribe`/`unsubscribe`), and Rust registers POST for all
//!   three (`src/routes_misc.rs` `/api/experimental/space/{write,sync,
//!   subscribe,unsubscribe}`). The delta is therefore fetched with a
//!   second POST sync carrying the snapshot cursor — there is no GET
//!   sync upstream. The subscribe case is pinned only to its exact
//!   method+path existence behaviour (bogus stream -> 400
//!   `stream_not_found`, not 405); the live `/api/event` stream flow
//!   (`space.test.ts:88-141`) is not ported here.
//! - `usage.test.ts` — "returns null for a location that isn't signed
//!   in to OpenCode Console" (`:70-77`): signed-out is **200
//!   `{data: null}`**, not 503. The 503 case (`:79-88`) is only for a
//!   signed-in location whose Console budgets are unavailable
//!   (injected `UnavailableError`), unreachable black-box signed-out.
//! - `media.test.ts` — valid 64-hex hash with no blob
//!   (`"0".repeat(64)` -> 404, `:190-192`; unreferenced stored blob ->
//!   404, `:263`) against `GET /api/experimental/media/{hash}`.
//!
//! Harness copied from `tests/official_r10.rs` (`spawn_server`,
//! `http_request_full`, chunked/content-length parsing, terminating
//! chunk), port 14221, binary via `CARGO_BIN_EXE_opencode-rust`
//! falling back to `$OPENCODE_RUST_BIN` / `target/debug/opencode-rust`
//! for a bare `rustc --test` compile-check. Spawn strips
//! `OPENCODE_API_KEY`/`OPENCODE_GO_API_KEY` so the usage test is
//! signed-out regardless of ambient env.
//!
//! All four tests are deliberately ACTIVE (no `#[ignore]`): if e.g.
//! POST subscribe were 405 today the `assert_eq!(status, 400)` would
//! fail expected-red rather than be skipped.

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PORT: u16 = 14221;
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
    let root = std::env::temp_dir().join(format!("opencode-rust-official-r10b-{tag}-{}", unique_suffix()));
    std::fs::create_dir_all(&root).expect("create temp fixture root");
    root
}

fn spawn_server(serve: PathBuf, cleanup: PathBuf) -> Server {
    let serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let db_path = std::env::temp_dir().join(format!("opencode-rust-official-r10b-{}.db", unique_suffix()));
    let child = Command::new(binary_path())
        .env("OPENCODE_RUST_PORT", PORT.to_string())
        .env("OPENCODE_RUST_HOST", HOST)
        .env("OPENCODE_RUST_DB", &db_path)
        .env("OPENCODE_RUST_DIRECTORY", &serve)
        .env_remove("OPENCODE_API_KEY")
        .env_remove("OPENCODE_GO_API_KEY")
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

/// Returns `(status, headers, body)`.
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

fn assert_not_contains(body: &str, needle: &str, context: &str) {
    assert!(!body.contains(needle), "{context}: unexpected {needle:?} in body: {body}");
}

/// First `"<field>":"<value>"` string field in a JSON body.
fn extract_string_field(body: &str, field: &str) -> String {
    let marker = format!("\"{field}\":\"");
    let start = body
        .find(&marker)
        .unwrap_or_else(|| panic!("expected \"{field}\" string field in body: {body}"))
        + marker.len();
    let rest = &body[start..];
    let end = rest
        .find('"')
        .unwrap_or_else(|| panic!("unterminated \"{field}\" field in body: {body}"));
    let value = &rest[..end];
    assert!(!value.is_empty(), "\"{field}\" must not be empty: {body}");
    value.to_string()
}

/// POST one space change (or a delete when `value` is null JSON).
fn space_write_one(port: u16, space: &str, key: &str, value_json: &str) -> (u16, String) {
    let payload = format!("{{\"changes\":[{{\"space\":\"{space}\",\"key\":\"{key}\",\"value\":{value_json}}}]}}");
    let (status, _, body) = http_post(port, "/api/experimental/space/write", &payload);
    (status, body)
}

/// Upstream `space.test.ts:82-117,119-127,169-182` (trimmed): one POST
/// write across two spaces, POST sync with no cursor -> snapshot pages
/// at revision 1 under one epoch, then a second write and a POST sync
/// with the snapshot cursor -> delta page (only the changed key).
/// Sync is POST upstream, not GET (see module doc).
#[test]
fn space_write_sync_snapshot_then_delta_r10b() {
    let root = temp_root("space");
    let server = spawn_server(root.clone(), root);
    let port = server.port;

    // One write covers several spaces (space.test.ts:82-99).
    let (status, _, body) = http_post(
        port,
        "/api/experimental/space/write",
        r#"{"changes":[{"space":"app","key":"draft/1","value":"{\"text\":\"hi\",\"n\":[1,null]}"},{"space":"other","key":"draft/1","value":"elsewhere"}]}"#,
    );
    assert_eq!(status, 200, "POST space/write body: {body}");
    assert_contains(&body, "\"space\":\"app\"", "space write app head");
    assert_contains(&body, "\"space\":\"other\"", "space write other head");
    assert_contains(&body, "\"revision\":1", "space write both spaces at revision 1");

    // Sync with no cursor: snapshot per space, shared epoch (:91-117).
    let (status, _, body) = http_post(
        port,
        "/api/experimental/space/sync",
        r#"{"spaces":[{"space":"app"},{"space":"other"}]}"#,
    );
    assert_eq!(status, 200, "POST space/sync (snapshot) body: {body}");
    let epoch = extract_string_field(&body, "epoch");
    assert_contains(&body, "\"type\":\"snapshot\"", "space sync snapshot type");
    assert_contains(&body, "\"space\":\"app\"", "space sync snapshot app page");
    assert_contains(&body, "\"space\":\"other\"", "space sync snapshot other page");
    assert_contains(
        &body,
        "\"value\":\"{\\\"text\\\":\\\"hi\\\",\\\"n\\\":[1,null]}\"",
        "space sync snapshot app entry value verbatim",
    );
    assert_contains(&body, "\"value\":\"elsewhere\"", "space sync snapshot other entry");
    assert_contains(&body, &format!("\"cursor\":\"{epoch}.1\""), "space sync snapshot cursor epoch.1");
    assert_not_contains(&body, "\"deleted\"", "space sync snapshot has no deleted list");

    // One more write, then sync from the snapshot cursor -> delta (:169-181 shape).
    let (status, body) = space_write_one(port, "app", "draft/2", "\"2\"");
    assert_eq!(status, 200, "POST space/write draft/2 body: {body}");
    assert_contains(&body, "\"revision\":2", "space write draft/2 revision 2");

    let payload = format!("{{\"spaces\":[{{\"space\":\"app\",\"cursor\":\"{epoch}.1\"}}]}}");
    let (status, _, body) = http_post(port, "/api/experimental/space/sync", &payload);
    assert_eq!(status, 200, "POST space/sync (delta) body: {body}");
    assert_contains(&body, "\"type\":\"delta\"", "space sync delta type");
    assert_contains(&body, "\"space\":\"app\"", "space sync delta space");
    assert_contains(&body, "\"revision\":2", "space sync delta revision 2");
    assert_contains(&body, "\"key\":\"draft/2\"", "space sync delta changed key");
    assert_contains(&body, "\"value\":\"2\"", "space sync delta changed value");
    assert_contains(&body, "\"deleted\":[]", "space sync delta no deletions");
    assert_contains(&body, &format!("\"cursor\":\"{epoch}.2\""), "space sync delta cursor epoch.2");
    assert_not_contains(&body, "draft/1", "space sync delta excludes unchanged snapshot key");
}

/// Upstream `space.test.ts:144-150`: subscribing a stream that never
/// existed is rejected `InvalidRequestError` /
/// `kind:"stream_not_found"` / `field:"stream"`. Here that pins the
/// exact upstream method+path `POST /api/experimental/space/subscribe`
/// exists (a bare 405 would fail the status assertion expected-red).
#[test]
fn space_subscribe_endpoint_exists_r10b() {
    let root = temp_root("spacesub");
    let server = spawn_server(root.clone(), root);
    let port = server.port;

    // Seed a real cursor the way upstream does before the bogus-stream probes.
    let (status, body) = space_write_one(port, "app", "draft/1", "\"1\"");
    assert_eq!(status, 200, "POST space/write (seed) body: {body}");
    let (status, _, body) = http_post(port, "/api/experimental/space/sync", r#"{"spaces":[{"space":"app"}]}"#);
    assert_eq!(status, 200, "POST space/sync (seed) body: {body}");
    let cursor = extract_string_field(&body, "cursor");

    let payload = format!(r#"{{"stream":"not-a-stream","spaces":[{{"space":"app","cursor":"{cursor}"}}]}}"#);
    let (status, _, body) = http_post(port, "/api/experimental/space/subscribe", &payload);
    assert_ne!(status, 405, "POST space/subscribe must be registered, not 405: {body}");
    assert_eq!(status, 400, "POST space/subscribe bogus stream body: {body}");
    assert_contains(&body, "\"_tag\":\"InvalidRequestError\"", "space subscribe bogus stream tag");
    assert_contains(&body, "\"kind\":\"stream_not_found\"", "space subscribe bogus stream kind");
    assert_contains(&body, "\"field\":\"stream\"", "space subscribe bogus stream field");
}

/// Upstream `usage.test.ts:70-77`: a location that is not signed in to
/// OpenCode Console gets **200 `{data: null}`** (the 503 at `:79-88` is
/// a different, signed-in-but-unavailable case). The server directory
/// is the signed-out location (spawn strips the Go keys).
#[test]
fn usage_limits_signed_out_data_null_r10b() {
    let root = temp_root("usage");
    let server = spawn_server(root.clone(), root.clone());
    let path = format!("/api/experimental/usage/limits?location%5Bdirectory%5D={}", root.display());

    let (status, headers, body) = http_get(server.port, &path);
    assert_eq!(status, 200, "GET usage/limits signed-out body: {body}");
    assert_contains(&body, "\"data\":null", "usage limits signed-out data null");
    assert_not_contains(&body, "\"budgets\"", "usage limits signed-out has no budgets");
    let content_type = header_value(&headers, "content-type").unwrap_or_default();
    assert!(
        content_type.contains("application/json"),
        "usage limits content-type must be JSON: {headers}"
    );
}

/// Upstream `media.test.ts:190-192,263`: a well-formed 64-hex hash that
/// no message/inbox references (here: no blob at all in a fresh DB) is
/// 404 — and, per this port's brief, as JSON (`application/json`), not
/// an HTML fallback page.
#[test]
fn media_unreferenced_hash_404_json_r10b() {
    let root = temp_root("media");
    let server = spawn_server(root.clone(), root);
    let hash = "0".repeat(64);
    let path = format!("/api/experimental/media/{hash}");

    let (status, headers, body) = http_get(server.port, &path);
    assert_eq!(status, 404, "GET media unreferenced body: {body}");
    let content_type = header_value(&headers, "content-type").unwrap_or_default();
    assert!(
        content_type.contains("application/json"),
        "media 404 content-type must be application/json: {headers}"
    );
    assert!(
        !content_type.contains("text/html"),
        "media 404 content-type must not be text/html: {headers}"
    );
    assert_contains(&body, "\"_tag\":\"FileNotFoundError\"", "media unreferenced tag");
    assert_contains(&body, &hash, "media unreferenced names the hash");
    assert!(
        !body.trim_start().starts_with('<'),
        "media 404 body must be JSON, not an HTML page: {body}"
    );
}
