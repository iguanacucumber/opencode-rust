//! Std-only port of upstream `config.test.ts`, `fs.test.ts`, `skill.test.ts`,
//! `flag.test.ts` (server package) against the `opencode-rust` binary.
//!
//! Spawns the compiled binary (`CARGO_BIN_EXE_opencode-rust`) on port 14214
//! with `OPENCODE_RUST_DIRECTORY` pointing at a temp fixture tree and speaks
//! HTTP/1.1 over raw `TcpStream`s. No external crates are used.
//!
//! Adaptations to current `src/main.rs` / `src/routes_misc.rs` behaviour:
//! `location[directory]` overrides the server directory for fs
//! read/list/find/write (see `fs_location_directory_*` below), fs paths are
//! confined to the resolved directory (read escape = 404
//! `FileNotFoundError`, other endpoints = 400), and the flag stub returns an
//! empty `data` object. The skill test expects `/api/skill` to be wired to
//! `config::discover_skills`. Range/HEAD/conditional/download-header and watch
//! cases from `fs.test.ts` run against `serve_file`/`fs_watch_*` in
//! `routes_misc.rs` — see `docs/r3-fs-notes.md`.

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PORT: u16 = 14214;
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

fn unique_suffix() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("{}-{nanos}-{counter}", std::process::id())
}

fn temp_root(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("opencode-rust-official-config-{tag}-{}", unique_suffix()));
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
    let db_path = std::env::temp_dir().join(format!("opencode-rust-official-config-{}.db", unique_suffix()));
    let child = Command::new(env!("CARGO_BIN_EXE_opencode-rust"))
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

/// Variant spawn helper mirroring `spawn_with_dir` in
/// `tests/official_mcp.rs`: writes `opencode_json` as
/// `<root>/opencode.json` before spawning with `root` as both the server
/// directory (`OPENCODE_RUST_DIRECTORY`) and cleanup root, so
/// `config::load(directory)` (whose `.raw` the CORS middleware reads per
/// request) sees the fixture config.
fn spawn_with_config_json(root: PathBuf, opencode_json: &str) -> Server {
    write_file(&root.join("opencode.json"), opencode_json);
    spawn_server(root.clone(), root)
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
            if let Ok((status, _, _)) = try_http_request("GET", self.port, "/api/info", None) {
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
fn try_http_request(method: &str, port: u16, path: &str, body: Option<&str>) -> std::io::Result<(u16, String, String)> {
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

fn http_request(method: &str, port: u16, path: &str, body: Option<&str>) -> (u16, String, String) {
    try_http_request(method, port, path, body).unwrap_or_else(|err| panic!("{method} {path} failed: {err}"))
}

fn http_get(port: u16, path: &str) -> (u16, String) {
    let (status, _, body) = http_request("GET", port, path, None);
    (status, body)
}

fn http_post(port: u16, path: &str, body: &str) -> (u16, String) {
    let (status, _, response) = http_request("POST", port, path, Some(body));
    (status, response)
}

/// Like `http_request` but with caller-supplied headers (Range/conditional/HEAD probes).
fn http_request_full(method: &str, port: u16, path: &str, headers: &[(&str, &str)], body: Option<&str>) -> (u16, String, String) {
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
    parse_response(&raw).unwrap_or_else(|err| panic!("{method} {path} failed: {err}"))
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

// Upstream: "returns ordered config entries for the requested directory".
// Here the server directory is the project; ancestor and `.opencode/`
// configs merge under it (`config::load`).
#[test]
fn config_document_listing_and_merging() {
    let root = temp_root("config");
    let project = root.join("project");
    write_file(
        &root.join("opencode.json"),
        r#"{"model":"provider/parent","experimental":{"subagent_depth":2}}"#,
    );
    write_file(
        &project.join("opencode.json"),
        r#"{"permissions":[{"action":"shell","resource":"*","effect":"ask"},{"action":"shell","resource":"git status","effect":"allow"}],"mcp":{"servers":{"docs":{"type":"remote","url":"https://example.com/mcp"}}}}"#,
    );
    write_file(&project.join(".opencode/opencode.json"), r#"{"model":"provider/project"}"#);
    let server = spawn_server(project.clone(), root);

    let (status, body) = http_get(server.port, "/api/config");
    assert_eq!(status, 200, "GET /api/config body: {body}");
    assert!(body.trim_start().starts_with('['), "config body must be an array: {body}");
    assert_contains(&body, "\"type\":\"document\"", "config_document_listing_and_merging");
    assert_contains(&body, "\"resource\":\"git status\"", "config_document_listing_and_merging");
    assert_contains(&body, "\"effect\":\"allow\"", "config_document_listing_and_merging");
    assert_contains(&body, "\"url\":\"https://example.com/mcp\"", "config_document_listing_and_merging");
    assert_contains(
        &body,
        "\"model\":{\"model\":\"project\",\"providerID\":\"provider\"}",
        "config_document_listing_and_merging normalized model",
    );
    assert_contains(&body, "\"subagent_depth\":2", "config_document_listing_and_merging parent merge");
    assert_not_contains(&body, "provider/parent", "config_document_listing_and_merging override");
    assert_not_contains(&body, "\"headers\"", "config_document_listing_and_merging no injected defaults");
    assert_not_contains(&body, "\"oauth\"", "config_document_listing_and_merging no injected defaults");
}

// Upstream: shells list is a bare array; here it is `{location,data}`.
#[test]
fn config_shells_shape() {
    let root = temp_root("shells");
    let server = spawn_server(root.clone(), root);

    let (status, body) = http_get(server.port, "/api/config/shell");
    assert_eq!(status, 200, "GET /api/config/shell body: {body}");
    assert!(body.starts_with('['), "config shells bare array: {body}");
    assert_contains(&body, "\"name\":\"bash\"", "config_shells_shape");
    assert_contains(&body, "\"path\":\"/bin/bash\"", "config_shells_shape");
    assert!(!body.contains("\"id\":"), "config shells must not carry an id: {body}");
}

// Upstream fs.test.ts browsing/find, confined to the server directory.
#[test]
fn fs_list_and_find() {
    let root = temp_root("fslist");
    write_file(&root.join("top.txt"), "top");
    write_file(&root.join("nested/hello.txt"), "hello");
    write_file(&root.join("nested/deep.md"), "deep");
    let server = spawn_server(root.clone(), root.clone());

    let (status, body) = http_get(server.port, "/api/fs/list?path=.");
    assert_eq!(status, 200, "GET /api/fs/list?path=. body: {body}");
    assert_contains(&body, &server.cleanup.display().to_string(), "fs_list_and_find location");
    assert_contains(&body, "\"path\":\"top.txt\"", "fs_list_and_find root list");
    assert_contains(&body, "\"path\":\"nested/\"", "fs_list_and_find root list");
    assert_contains(&body, "\"type\":\"directory\"", "fs_list_and_find root list");
    assert_not_contains(&body, "hello.txt", "fs_list_and_find root list is not recursive");

    let (status, body) = http_get(server.port, "/api/fs/list?path=nested");
    assert_eq!(status, 200, "GET /api/fs/list?path=nested body: {body}");
    assert_contains(&body, "\"path\":\"nested/hello.txt\"", "fs_list_and_find nested list");
    assert_contains(&body, "\"path\":\"nested/deep.md\"", "fs_list_and_find nested list");
    assert_not_contains(&body, "top.txt", "fs_list_and_find nested list");

    let (status, body) = http_get(server.port, "/api/fs/find?pattern=*.txt");
    assert_eq!(status, 200, "GET /api/fs/find?pattern=*.txt body: {body}");
    assert_contains(&body, "top.txt", "fs_list_and_find find glob");
    assert_contains(&body, "hello.txt", "fs_list_and_find find glob");
    assert_not_contains(&body, "deep.md", "fs_list_and_find find glob");

    let (status, body) = http_get(server.port, "/api/fs/find?pattern=deep");
    assert_eq!(status, 200, "GET /api/fs/find?pattern=deep body: {body}");
    assert_contains(&body, "deep.md", "fs_list_and_find find substring");

    let (status, body) = http_get(server.port, "/api/fs/list?path=missing");
    assert_eq!(status, 404, "GET /api/fs/list?path=missing body: {body}");
    assert_contains(&body, "\"_tag\":\"FileNotFoundError\"", "fs_list_and_find missing");

    // Upstream: list navigation is unconfined (can leave cwd, Location stays).
    let (status, body) = http_get(server.port, "/api/fs/list?path=..");
    assert_eq!(status, 200, "GET /api/fs/list parent body: {body}");
    assert_contains(
        &body,
        &server.cleanup.display().to_string(),
        "fs_list_and_find parent location stays",
    );
    let (status, body) = http_get(server.port, "/api/fs/list?path=../outside");
    assert_eq!(status, 404, "GET /api/fs/list missing-outside body: {body}");
    assert_contains(&body, "\"_tag\":\"FileNotFoundError\"", "fs_list_and_find missing outside");
}

// Upstream fs.test.ts read/write; current routes serve plain bytes only.
#[test]
fn fs_write_read_roundtrip_and_confinement() {
    let root = temp_root("fswrite");
    write_file(&root.join("nested/inner.txt"), "inner");
    let server = spawn_server(root.clone(), root);

    let (status, body) = http_post(server.port, "/api/experimental/fs/write?path=notes/new.txt", "written-by-test");
    assert_eq!(status, 200, "POST fs/write raw body: {body}");
    assert_contains(&body, "notes/new.txt", "fs_write_read_roundtrip_and_confinement write");

    let (status, headers, body) = http_request("GET", server.port, "/api/fs/read/notes/new.txt", None);
    assert_eq!(status, 200, "GET fs/read body: {body}");
    assert_eq!(body, "written-by-test");
    let content_type = header_value(&headers, "content-type").unwrap_or_default();
    assert!(content_type.contains("text/plain"), "fs read content-type: {headers}");

    let (status, body) = http_post(
        server.port,
        "/api/experimental/fs/write",
        r#"{"path":"json.txt","content":"json-body"}"#,
    );
    assert_eq!(status, 200, "POST fs/write JSON body: {body}");
    let (status, body) = http_get(server.port, "/api/fs/read/json.txt");
    assert_eq!(status, 200, "GET fs/read json.txt body: {body}");
    assert_eq!(body, "json-body");

    let (status, body) = http_get(server.port, "/api/fs/read/missing.txt");
    assert_eq!(status, 404, "GET fs/read missing body: {body}");
    assert_contains(
        &body,
        "\"_tag\":\"FileNotFoundError\"",
        "fs_write_read_roundtrip_and_confinement missing",
    );

    let (status, body) = http_get(server.port, "/api/fs/read/nested");
    assert_eq!(status, 404, "GET fs/read directory body: {body}");
    assert_contains(
        &body,
        "\"_tag\":\"FileNotFoundError\"",
        "fs_write_read_roundtrip_and_confinement directory",
    );

    let (status, body) = http_post(server.port, "/api/experimental/fs/write?path=../escape.txt", "x");
    assert_eq!(status, 400, "POST fs/write escape body: {body}");
    assert_contains(
        &body,
        "\"_tag\":\"InvalidRequestError\"",
        "fs_write_read_roundtrip_and_confinement escape",
    );
}

// `?location[directory]=<B>` must override the server directory (A) for fs
// read/list/find/write: files live in B, the server is spawned in A.
#[test]
fn fs_location_directory_read_list_find_write() {
    let root = temp_root("fsloc");
    let serve_a = root.join("a");
    let other_b = root.join("b");
    write_file(&serve_a.join("hello.txt"), "hello-A");
    write_file(&serve_a.join("only-a.txt"), "only-a");
    write_file(&other_b.join("hello.txt"), "hello-B");
    write_file(&other_b.join("only-b.txt"), "only-b");
    write_file(&other_b.join("nested/deep.txt"), "deep-B");
    let server = spawn_server(serve_a.clone(), root.clone());
    let loc = format!("location[directory]={}", other_b.display());

    // Read from B, not A (same relative name exists in both).
    let (status, body) = http_get(server.port, &format!("/api/fs/read/hello.txt?{loc}"));
    assert_eq!(status, 200, "GET fs/read?location[directory]=B body: {body}");
    assert_eq!(body, "hello-B", "fs_location_directory_read_list_find_write read honours B");
    let (status, body) = http_get(server.port, "/api/fs/read/hello.txt");
    assert_eq!(status, 200, "GET fs/read (server dir) body: {body}");
    assert_eq!(body, "hello-A", "fs_location_directory_read_list_find_write read defaults to A");

    // List B root: B files and B location, no A-only file.
    let (status, body) = http_get(server.port, &format!("/api/fs/list?path=.&{loc}"));
    assert_eq!(status, 200, "GET fs/list?location[directory]=B body: {body}");
    assert_contains(
        &body,
        &other_b.display().to_string(),
        "fs_location_directory_read_list_find_write list location",
    );
    assert_contains(&body, "\"path\":\"hello.txt\"", "fs_location_directory_read_list_find_write list B");
    assert_contains(
        &body,
        "\"path\":\"only-b.txt\"",
        "fs_location_directory_read_list_find_write list B",
    );
    assert_not_contains(&body, "only-a.txt", "fs_location_directory_read_list_find_write list excludes A");
    assert_not_contains(
        &body,
        &serve_a.display().to_string(),
        "fs_location_directory_read_list_find_write list excludes A location",
    );

    // Find under B: B matches only, no A-only file.
    let (status, body) = http_get(server.port, &format!("/api/fs/find?pattern=*.txt&{loc}"));
    assert_eq!(status, 200, "GET fs/find?location[directory]=B body: {body}");
    assert_contains(
        &body,
        &other_b.display().to_string(),
        "fs_location_directory_read_list_find_write find location",
    );
    assert_contains(&body, "only-b.txt", "fs_location_directory_read_list_find_write find B");
    assert_contains(&body, "nested/deep.txt", "fs_location_directory_read_list_find_write find B nested");
    assert_not_contains(&body, "only-a.txt", "fs_location_directory_read_list_find_write find excludes A");

    // Write under B: created in B (not A), readable back through B.
    let (status, body) = http_post(
        server.port,
        &format!("/api/experimental/fs/write?path=notes/written.txt&{loc}"),
        "written-in-B",
    );
    assert_eq!(status, 200, "POST fs/write?location[directory]=B body: {body}");
    assert_eq!(
        std::fs::read_to_string(other_b.join("notes/written.txt")).expect("written file exists in B"),
        "written-in-B",
        "fs_location_directory_read_list_find_write write creates in B",
    );
    assert!(
        !serve_a.join("notes/written.txt").exists(),
        "fs_location_directory_read_list_find_write write must not create in A",
    );
    let (status, body) = http_get(server.port, &format!("/api/fs/read/notes/written.txt?{loc}"));
    assert_eq!(status, 200, "GET fs/read written?location[directory]=B body: {body}");
    assert_eq!(body, "written-in-B");
}

// Escape from the `location[directory]` root (B) must stay confined even
// though the target file (`../a/hello.txt`) really exists outside B.
#[test]
fn fs_location_directory_escape_is_confined() {
    let root = temp_root("fslocexp");
    let serve_a = root.join("a");
    let other_b = root.join("b");
    write_file(&serve_a.join("hello.txt"), "hello-A");
    write_file(&other_b.join("hello.txt"), "hello-B");
    let server = spawn_server(serve_a.clone(), root.clone());
    let loc = format!("location[directory]={}", other_b.display());

    // Read escape: 404 FileNotFoundError (upstream confinement mapping).
    let (status, body) = http_get(server.port, &format!("/api/fs/read/../a/hello.txt?{loc}"));
    assert_eq!(status, 404, "GET fs/read escape?location[directory]=B body: {body}");
    assert_contains(
        &body,
        "\"_tag\":\"FileNotFoundError\"",
        "fs_location_directory_escape_is_confined read escape",
    );
    assert_not_contains(&body, "hello-A", "fs_location_directory_escape_is_confined read escape not served");

    // List/find/write escapes: rejected (not 200), nothing served or created
    // outside B. (Status/tag for these endpoints are pinned to 400 in the
    // non-location confinement tests above.)
    // List navigation leaves the Location cwd (upstream fs browsing);
    // Location.directory still echoes B. Reads stay confined (above).
    let (status, body) = http_get(server.port, &format!("/api/fs/list?path=../a&{loc}"));
    assert_eq!(status, 200, "GET fs/list escape?location[directory]=B body: {body}");
    assert_not_contains(&body, "hello-A", "fs_location_directory_escape_is_confined list escape");

    let (status, body) = http_get(server.port, &format!("/api/fs/find?pattern=hello&path=../a&{loc}"));
    assert_ne!(status, 200, "GET fs/find escape?location[directory]=B body: {body}");

    let (status, body) = http_post(
        server.port,
        &format!("/api/experimental/fs/write?path=../escape.txt&{loc}"),
        "escape",
    );
    assert_ne!(status, 200, "POST fs/write escape?location[directory]=B body: {body}");
    assert!(
        !root.join("escape.txt").exists(),
        "fs_location_directory_escape_is_confined write not created outside B"
    );
    assert!(
        !serve_a.join("escape.txt").exists(),
        "fs_location_directory_escape_is_confined write not created in A"
    );
    assert!(
        !other_b.join("escape.txt").exists(),
        "fs_location_directory_escape_is_confined write not created via escape"
    );
}

#[cfg(unix)]
#[test]
fn fs_read_rejects_symlink_escape() {
    let root = temp_root("fssymlink");
    let project = root.join("project");
    let outside = root.join("outside");
    write_file(&outside.join("secret.txt"), "secret");
    write_file(&project.join("keep.txt"), "keep");
    std::os::unix::fs::symlink(&outside, project.join("escape-link")).expect("create symlink escape");
    let server = spawn_server(project, root);

    let (status, body) = http_get(server.port, "/api/fs/read/escape-link/secret.txt");
    assert_ne!(status, 200, "symlink escape must not be served: {body}");
    assert_eq!(status, 404, "GET fs/read symlink escape body: {body}");
}

// Upstream fs.test.ts:81-300 "streams files with Range, conditional requests,
// confinement, and multi-megabyte byte integrity" (sections 1,3,4,5,6,7 below).
// `serve_file` (routes_misc.rs) implements Range/ETag/conditional/206/416/304;
// confinement (§8) cases stay in the non-ignored tests above (see r3 notes §3.1).
#[test]
fn fs_read_range_and_conditionals() {
    let root = temp_root("fsrange");
    write_file(&root.join("clip.mp4"), "0123456789");
    write_file(&root.join("empty.bin"), "");
    let server = spawn_server(root.clone(), root);

    // §1 full 200 headers/body (fs.test.ts:118-131)
    let (status, headers, body) = http_request_full("GET", server.port, "/api/fs/read/clip.mp4", &[], None);
    assert_eq!(status, 200, "full GET body: {body}");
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
    assert_eq!(
        header_value(&headers, "content-type").as_deref(),
        Some("video/mp4"),
        "full GET headers: {headers}"
    );
    assert_eq!(header_value(&headers, "content-encoding"), None, "full GET headers: {headers}");
    assert_eq!(
        header_value(&headers, "cache-control").as_deref(),
        Some("private, no-cache, no-transform"),
        "full GET headers: {headers}"
    );
    assert_eq!(
        header_value(&headers, "referrer-policy").as_deref(),
        Some("no-referrer"),
        "full GET headers: {headers}"
    );
    let etag = header_value(&headers, "etag").expect("full GET must send etag");
    let inner = etag
        .strip_prefix("W/\"")
        .and_then(|v| v.strip_suffix('"'))
        .expect("etag is weak quoted");
    assert!(
        !inner.is_empty()
            && inner
                .chars()
                .all(|c| c == '-' || (c.is_ascii_hexdigit() && !c.is_ascii_uppercase())),
        "etag must match W/\"<hex>-<hex>\": {etag}"
    );
    let last_modified = header_value(&headers, "last-modified").expect("full GET must send last-modified");
    assert_eq!(body, "0123456789");

    // §3 satisfiable ranges -> 206 (fs.test.ts:144-168)
    for (range, expected_body, expected_range) in [
        ("bytes=0-0", "0", "bytes 0-0/10"),
        ("bytes=2-5", "2345", "bytes 2-5/10"),
        ("bytes=7-99", "789", "bytes 7-9/10"),
        ("bytes=6-", "6789", "bytes 6-9/10"),
        ("bytes=-3", "789", "bytes 7-9/10"),
        ("bytes=-99", "0123456789", "bytes 0-9/10"),
    ] {
        let (status, headers, body) = http_request_full("GET", server.port, "/api/fs/read/clip.mp4", &[("Range", range)], None);
        assert_eq!(status, 206, "Range {range} body: {body}");
        assert_eq!(
            header_value(&headers, "accept-ranges").as_deref(),
            Some("bytes"),
            "Range {range} headers: {headers}"
        );
        assert_eq!(
            header_value(&headers, "content-range").as_deref(),
            Some(expected_range),
            "Range {range} headers: {headers}"
        );
        let expected_len = expected_body.len().to_string();
        assert_eq!(
            header_value(&headers, "content-length").as_deref(),
            Some(expected_len.as_str()),
            "Range {range} headers: {headers}"
        );
        assert_eq!(
            header_value(&headers, "content-type").as_deref(),
            Some("video/mp4"),
            "Range {range} headers: {headers}"
        );
        assert_eq!(
            header_value(&headers, "cache-control").as_deref(),
            Some("private, no-cache, no-transform"),
            "Range {range} headers: {headers}"
        );
        assert_eq!(
            header_value(&headers, "referrer-policy").as_deref(),
            Some("no-referrer"),
            "Range {range} headers: {headers}"
        );
        assert_eq!(
            header_value(&headers, "etag"),
            Some(etag.clone()),
            "Range {range} headers: {headers}"
        );
        assert_eq!(
            header_value(&headers, "last-modified"),
            Some(last_modified.clone()),
            "Range {range} headers: {headers}"
        );
        assert_eq!(body, expected_body, "Range {range}");
    }

    // §4 unsatisfiable ranges -> 416 (fs.test.ts:170-187)
    for (file, range, total) in [
        ("clip.mp4", "bytes=10-12", "10"),
        ("clip.mp4", "bytes=10-", "10"),
        ("clip.mp4", "bytes=5-2", "10"),
        ("clip.mp4", "bytes=-0", "10"),
        ("empty.bin", "bytes=0-0", "0"),
    ] {
        let path = format!("/api/fs/read/{file}");
        let (status, headers, body) = http_request_full("GET", server.port, &path, &[("Range", range)], None);
        assert_eq!(status, 416, "Range {range} on {file} body: {body}");
        let expected_content_range = format!("bytes */{total}");
        assert_eq!(
            header_value(&headers, "content-range").as_deref(),
            Some(expected_content_range.as_str()),
            "Range {range} on {file} headers: {headers}"
        );
        assert_eq!(
            header_value(&headers, "cache-control").as_deref(),
            Some("private, no-store"),
            "Range {range} on {file} headers: {headers}"
        );
        assert_eq!(body, "", "Range {range} on {file}");
    }

    // §5 multi-range/malformed -> full 200 fallback (fs.test.ts:189-200)
    for range in ["bytes=0-1, 4-5", "items=0-3", "bytes=", "bytes=-", "bytes=abc-def", "bytes=0-1-2"] {
        let (status, headers, body) = http_request_full("GET", server.port, "/api/fs/read/clip.mp4", &[("Range", range)], None);
        assert_eq!(status, 200, "Range {range} body: {body}");
        assert_eq!(header_value(&headers, "content-range"), None, "Range {range} headers: {headers}");
        assert_eq!(
            header_value(&headers, "content-length").as_deref(),
            Some("10"),
            "Range {range} headers: {headers}"
        );
        assert_eq!(body, "0123456789", "Range {range}");
    }

    // §6 conditionals -> 304 (fs.test.ts:202-236); If-None-Match takes precedence over If-Modified-Since
    let strong_etag = etag[2..].to_string();
    let inm_other = format!("\"other\", {etag}");
    for (name, value) in [
        ("If-None-Match", etag.as_str()),
        ("If-None-Match", strong_etag.as_str()),
        ("If-None-Match", inm_other.as_str()),
        ("If-None-Match", "*"),
        ("If-Modified-Since", last_modified.as_str()),
    ] {
        let (status, headers, body) = http_request_full("GET", server.port, "/api/fs/read/clip.mp4", &[(name, value)], None);
        assert_eq!(status, 304, "{name}: {value} body: {body}");
        assert_eq!(
            header_value(&headers, "etag"),
            Some(etag.clone()),
            "{name}: {value} headers: {headers}"
        );
        assert_eq!(
            header_value(&headers, "last-modified"),
            Some(last_modified.clone()),
            "{name}: {value} headers: {headers}"
        );
        assert_eq!(
            header_value(&headers, "cache-control").as_deref(),
            Some("private, no-cache, no-transform"),
            "{name}: {value} headers: {headers}"
        );
        assert_eq!(
            header_value(&headers, "referrer-policy").as_deref(),
            Some("no-referrer"),
            "{name}: {value} headers: {headers}"
        );
        assert_eq!(body, "", "{name}: {value}");
    }
    let (status, _, body) = http_request_full(
        "GET",
        server.port,
        "/api/fs/read/clip.mp4",
        &[("If-Modified-Since", "Wed, 01 Jan 2020 00:00:00 GMT")],
        None,
    );
    assert_eq!(status, 200, "stale If-Modified-Since body: {body}");
    assert_eq!(body, "0123456789");
    let (status, _, body) = http_request_full(
        "GET",
        server.port,
        "/api/fs/read/clip.mp4",
        &[("If-None-Match", "W/\"mismatch\""), ("If-Modified-Since", last_modified.as_str())],
        None,
    );
    assert_eq!(status, 200, "mismatched If-None-Match beats If-Modified-Since body: {body}");
    assert_eq!(body, "0123456789");

    // §7 If-Range: match -> 206, mismatch -> full 200 (fs.test.ts:238-260)
    for if_range in [etag.as_str(), strong_etag.as_str(), last_modified.as_str()] {
        let (status, headers, body) = http_request_full(
            "GET",
            server.port,
            "/api/fs/read/clip.mp4",
            &[("Range", "bytes=1-4"), ("If-Range", if_range)],
            None,
        );
        assert_eq!(status, 206, "If-Range {if_range} body: {body}");
        assert_eq!(
            header_value(&headers, "content-range").as_deref(),
            Some("bytes 1-4/10"),
            "If-Range {if_range} headers: {headers}"
        );
        assert_eq!(body, "1234", "If-Range {if_range}");
    }
    for if_range in ["W/\"stale\"", "\"stale\"", "Wed, 01 Jan 2020 00:00:00 GMT", "not-a-date"] {
        let (status, headers, body) = http_request_full(
            "GET",
            server.port,
            "/api/fs/read/clip.mp4",
            &[("Range", "bytes=1-4"), ("If-Range", if_range)],
            None,
        );
        assert_eq!(status, 200, "If-Range {if_range} body: {body}");
        assert_eq!(
            header_value(&headers, "content-range"),
            None,
            "If-Range {if_range} headers: {headers}"
        );
        assert_eq!(
            header_value(&headers, "content-length").as_deref(),
            Some("10"),
            "If-Range {if_range} headers: {headers}"
        );
        assert_eq!(body, "0123456789", "If-Range {if_range}");
    }
}

// Upstream fs.test.ts:133-142 (HEAD, §2) + 302-373 (download headers, Test 3) + 273-278 (gzip §9).
// `serve_file` HEAD + `download_headers` (routes_misc.rs; docs/r3-fs-notes.md §3.5-3.6).
// HEAD fd/abort semantics (fs.test.ts:375-414) are not portable black-box and are
// intentionally not asserted here.
#[test]
fn fs_read_head_and_download_headers() {
    let root = temp_root("fshead");
    write_file(&root.join("clip.mp4"), "0123456789");
    write_file(&root.join("page.html"), "<!doctype html><script>document.title = 'x'</script>");
    write_file(&root.join("logo.svg"), "<svg xmlns=\"http://www.w3.org/2000/svg\"/>");
    write_file(&root.join("feed.xml"), "<feed/>");
    write_file(&root.join("app.js"), "export {}");
    write_file(&root.join("photo.png"), "png");
    write_file(&root.join("notes.txt"), &"compressible ".repeat(1024));
    write_file(&root.join("naïve 100% (1).txt"), "text");
    let server = spawn_server(root.clone(), root);

    let assert_download = |headers: &str, filename: &str| {
        assert_eq!(
            header_value(headers, "content-disposition"),
            Some(format!("attachment; filename=\"{filename}\"; filename*=UTF-8''{filename}")),
            "download headers: {headers}"
        );
        assert_eq!(
            header_value(headers, "content-security-policy").as_deref(),
            Some("default-src 'none'; img-src 'self'; media-src 'self'; sandbox"),
            "download headers: {headers}"
        );
        assert_eq!(
            header_value(headers, "x-content-type-options").as_deref(),
            Some("nosniff"),
            "download headers: {headers}"
        );
    };

    // Full GET validators, captured for HEAD equality (§1-2).
    let (status, full_headers, _) = http_request_full("GET", server.port, "/api/fs/read/clip.mp4", &[], None);
    assert_eq!(status, 200, "full GET headers: {full_headers}");
    let etag = header_value(&full_headers, "etag").expect("full GET must send etag");
    let last_modified = header_value(&full_headers, "last-modified").expect("full GET must send last-modified");

    // §2 HEAD probe: Range ignored, full-length headers, empty body (fs.test.ts:133-142)
    let (status, headers, body) = http_request_full("HEAD", server.port, "/api/fs/read/clip.mp4", &[("Range", "bytes=0-3")], None);
    assert_eq!(status, 200, "HEAD body: {body}");
    assert_eq!(
        header_value(&headers, "accept-ranges").as_deref(),
        Some("bytes"),
        "HEAD headers: {headers}"
    );
    assert_eq!(
        header_value(&headers, "content-length").as_deref(),
        Some("10"),
        "HEAD headers: {headers}"
    );
    assert_eq!(
        header_value(&headers, "content-type").as_deref(),
        Some("video/mp4"),
        "HEAD headers: {headers}"
    );
    assert_eq!(header_value(&headers, "content-range"), None, "HEAD headers: {headers}");
    assert_eq!(header_value(&headers, "etag"), Some(etag), "HEAD headers: {headers}");
    assert_eq!(
        header_value(&headers, "last-modified"),
        Some(last_modified),
        "HEAD headers: {headers}"
    );
    assert_eq!(body, "");

    // Test 3 table: remapped content types + download headers on GET and HEAD (fs.test.ts:321-353)
    for (file, expected_type) in [
        ("page.html", "text/plain; charset=utf-8"),
        ("logo.svg", "text/plain; charset=utf-8"),
        ("feed.xml", "text/plain; charset=utf-8"),
        ("app.js", "text/plain; charset=utf-8"),
        ("photo.png", "image/png"),
        ("clip.mp4", "video/mp4"),
    ] {
        let path = format!("/api/fs/read/{file}");
        let (status, headers, _) = http_request_full("GET", server.port, &path, &[], None);
        assert_eq!(status, 200, "GET {file} headers: {headers}");
        assert_eq!(
            header_value(&headers, "content-type").as_deref(),
            Some(expected_type),
            "GET {file} headers: {headers}"
        );
        assert_download(&headers, file);
        let (status, headers, body) = http_request_full("HEAD", server.port, &path, &[], None);
        assert_eq!(status, 200, "HEAD {file} body: {body}");
        assert_eq!(
            header_value(&headers, "content-type").as_deref(),
            Some(expected_type),
            "HEAD {file} headers: {headers}"
        );
        assert_download(&headers, file);
        assert_eq!(body, "", "HEAD {file}");
    }

    let (status, _, body) = http_request_full("GET", server.port, "/api/fs/read/page.html", &[], None);
    assert_eq!(status, 200, "GET page.html body: {body}");
    assert_eq!(body, "<!doctype html><script>document.title = 'x'</script>");

    // Download headers also ride on 206 and 304 (fs.test.ts:358-366)
    let (status, headers, body) = http_request_full("GET", server.port, "/api/fs/read/clip.mp4", &[("Range", "bytes=2-5")], None);
    assert_eq!(status, 206, "partial GET body: {body}");
    assert_eq!(
        header_value(&headers, "content-type").as_deref(),
        Some("video/mp4"),
        "partial GET headers: {headers}"
    );
    assert_download(&headers, "clip.mp4");
    assert_eq!(body, "2345");
    let (status, headers, body) = http_request_full("GET", server.port, "/api/fs/read/clip.mp4", &[("If-None-Match", "*")], None);
    assert_eq!(status, 304, "cached GET body: {body}");
    assert_download(&headers, "clip.mp4");
    assert_eq!(body, "");

    // UTF-8 filename disposition (fs.test.ts:368-371)
    let (status, headers, _) = http_request_full("GET", server.port, "/api/fs/read/na%C3%AFve%20100%25%20(1).txt", &[], None);
    assert_eq!(status, 200, "GET named headers: {headers}");
    assert_eq!(
        header_value(&headers, "content-disposition").as_deref(),
        Some("attachment; filename=\"na_ve 100_ (1).txt\"; filename*=UTF-8''na%C3%AFve%20100%25%20%281%29.txt"),
        "GET named headers: {headers}"
    );

    // §9 compressible file is never gzipped (fs.test.ts:273-278)
    let (status, headers, body) = http_request_full("GET", server.port, "/api/fs/read/notes.txt", &[("Accept-Encoding", "gzip")], None);
    assert_eq!(status, 200, "GET notes.txt body: {body}");
    assert_eq!(header_value(&headers, "content-encoding"), None, "GET notes.txt headers: {headers}");
    assert_eq!(
        header_value(&headers, "content-length").as_deref(),
        Some("13312"),
        "GET notes.txt headers: {headers}"
    );
    assert_eq!(body, "compressible ".repeat(1024));
}

// Upstream fs.test.ts:416-443 "confines watch requests like read and reports a disabled watcher".
// `fs_watch_create` (routes_misc.rs) confines → 404 escape/missing, 503 disabled;
// `fs_watch_delete` → 204 (docs/r3-fs-notes.md §4).
#[test]
fn fs_watch_confinement_and_disabled() {
    let root = temp_root("fswatch");
    let project = root.join("project");
    write_file(&project.join("a.ts"), "a");
    write_file(&root.join("outside.ts"), "outside");
    let server = spawn_server(project, root);

    let (status, _, body) = http_request_full(
        "POST",
        server.port,
        "/api/experimental/fs/watch",
        &[],
        Some("{\"path\":\"../outside.ts\"}"),
    );
    assert_eq!(status, 404, "POST watch escape body: {body}");
    assert_contains(&body, "\"_tag\":\"FileNotFoundError\"", "fs_watch_confinement_and_disabled escape");

    let (status, _, body) = http_request_full(
        "POST",
        server.port,
        "/api/experimental/fs/watch",
        &[],
        Some("{\"path\":\"missing.ts\"}"),
    );
    assert_eq!(status, 404, "POST watch missing body: {body}");
    assert_contains(&body, "\"_tag\":\"FileNotFoundError\"", "fs_watch_confinement_and_disabled missing");

    let (status, _, body) = http_request_full("POST", server.port, "/api/experimental/fs/watch", &[], Some("{\"path\":\"a.ts\"}"));
    assert_eq!(status, 503, "POST watch disabled body: {body}");
    assert_contains(
        &body,
        "\"_tag\":\"ServiceUnavailableError\"",
        "fs_watch_confinement_and_disabled disabled",
    );
    assert_contains(&body, "filewatcher", "fs_watch_confinement_and_disabled disabled service");

    let (status, _, body) = http_request_full(
        "DELETE",
        server.port,
        "/api/experimental/fs/watch",
        &[],
        Some("{\"path\":\"a.ts\"}"),
    );
    assert_eq!(status, 204, "DELETE watch body: {body}");
    assert_eq!(body, "");
}

// Upstream: "lists configured skills and reads their files"; here skills are
// discovered from `<directory>/.opencode/skills/*/SKILL.md`.
#[test]
fn skill_listing_from_project_skills() {
    let root = temp_root("skill");
    write_file(
        &root.join(".opencode/skills/demo/SKILL.md"),
        "---\nname: Demo Skill\ndescription: Demo skill\n---\nbody-marker\n",
    );
    write_file(
        &root.join(".opencode/skills/beta/SKILL.md"),
        "---\nname: beta\ndescription: Beta skill\n---\nbeta body\n",
    );
    let server = spawn_server(root.clone(), root);

    let (status, body) = http_get(server.port, "/api/skill");
    assert_eq!(status, 200, "GET /api/skill body: {body}");
    assert_contains(&body, "\"id\":\"demo\"", "skill_listing_from_project_skills");
    assert_contains(&body, "\"name\":\"Demo Skill\"", "skill_listing_from_project_skills");
    assert_contains(&body, "\"description\":\"Demo skill\"", "skill_listing_from_project_skills");
    assert_contains(&body, ".opencode/skills/demo/SKILL.md", "skill_listing_from_project_skills path");
    assert_contains(&body, "body-marker", "skill_listing_from_project_skills content");
    assert_not_contains(
        &body,
        "name: Demo Skill",
        "skill_listing_from_project_skills content strips frontmatter",
    );
    assert_contains(&body, "\"id\":\"beta\"", "skill_listing_from_project_skills second skill");
}

// Upstream skill.test.ts "lists configured skills and reads their files":
// the fixture is NOT `.opencode/skills` (covered above) but an
// `opencode.json` at the server directory (`OPENCODE_RUST_DIRECTORY` via
// `spawn_server`) with `skills: [<abs dir>]` pointing at a skills root
// holding `demo/SKILL.md`, plus a relative entry for the same mechanism.
// `config::discover_skills` resolves both entry forms; the file endpoint
// then reads through the discovered skill. Upstream's `%ZZ` case (router
// rejecting invalid percent-encoding before the handler) is not asserted:
// axum's Path rejection status is router behaviour, not skill semantics.
#[test]
fn skill_listing_from_config_skills_entries() {
    let root = temp_root("skillcfg");
    write_file(
        &root.join("skills/demo/SKILL.md"),
        "---\nname: demo\ndescription: Demo skill\n---\nbody\n",
    );
    write_file(
        &root.join("extra/alpha/SKILL.md"),
        "---\nname: alpha\ndescription: Alpha skill\n---\nalpha body\n",
    );
    let skills_abs = root.join("skills").display().to_string();
    write_file(&root.join("opencode.json"), &format!("{{\"skills\":[\"{skills_abs}\",\"extra\"]}}"));
    let server = spawn_server(root.clone(), root.clone());

    // Upstream passes the directory as ?location[directory]=... (URL-encoded
    // by URLSearchParams); the fixture directory is also the server
    // directory (OPENCODE_RUST_DIRECTORY), so both agree.
    let (status, body) = http_get(server.port, &format!("/api/skill?location%5Bdirectory%5D={}", root.display()));
    assert_eq!(status, 200, "GET /api/skill (config entries) body: {body}");
    assert_contains(&body, "\"data\":[", "skill_listing_from_config_skills_entries data list");
    assert_contains(&body, "\"id\":\"demo\"", "skill_listing_from_config_skills_entries abs entry id");
    assert_contains(
        &body,
        "\"name\":\"demo\"",
        "skill_listing_from_config_skills_entries abs entry name",
    );
    assert_contains(
        &body,
        "\"description\":\"Demo skill\"",
        "skill_listing_from_config_skills_entries description",
    );
    assert_contains(
        &body,
        "skills/demo/SKILL.md",
        "skill_listing_from_config_skills_entries abs entry path",
    );
    assert_contains(
        &body,
        "\"id\":\"alpha\"",
        "skill_listing_from_config_skills_entries relative entry id",
    );
    assert_contains(
        &body,
        "\"name\":\"alpha\"",
        "skill_listing_from_config_skills_entries relative entry name",
    );

    // Reads their files: SKILL.md returns the body without frontmatter.
    let (status, body) = http_get(server.port, "/api/experimental/skill/demo/file/SKILL.md");
    assert_eq!(status, 200, "GET skill file SKILL.md body: {body}");
    assert_eq!(body, "body\n", "skill file content strips frontmatter");

    let (status, body) = http_get(server.port, "/api/experimental/skill/demo/file/other.md");
    assert_eq!(status, 404, "GET skill missing file body: {body}");
    assert_contains(
        &body,
        "FileNotFoundError",
        "skill_listing_from_config_skills_entries missing file tag",
    );

    let (status, body) = http_get(server.port, "/api/experimental/skill/demo/file/..%2Fsecret");
    assert_eq!(status, 404, "GET skill unsafe file body: {body}");
    assert_contains(
        &body,
        "FileNotFoundError",
        "skill_listing_from_config_skills_entries unsafe file tag",
    );

    let (status, body) = http_get(server.port, "/api/experimental/skill/missing/file/SKILL.md");
    assert_eq!(status, 404, "GET missing skill file body: {body}");
    assert_contains(
        &body,
        "SkillNotFoundError",
        "skill_listing_from_config_skills_entries missing skill tag",
    );
}

// Upstream command.list: builtin `init` plus commands discovered from
// `<directory>/.opencode/command/<name>.md` frontmatter and `opencode.json`
// `commands` entries. EXPECTED-RED until main wires
// `config::discover_commands` into GET /api/command: `list_commands`
// (src/main.rs) currently hardcodes only the `init` builtin, so the
// `review`/`deploy` assertions fail today. Deliberately active (not
// #[ignore]).
// Response shape per docs/spec/openapi.json `Command.Info`: required
// `name`, optional `description` (so the deploy template itself is not
// asserted — it is not part of the list payload).
#[test]
fn command_listing_builtin_file_and_config_commands() {
    let root = temp_root("command");
    write_file(
        &root.join(".opencode/command/review.md"),
        "---\ndescription: Review the code\n---\nReview this code: $ARGUMENTS\n",
    );
    write_file(
        &root.join("opencode.json"),
        r#"{"commands":{"deploy":{"template":"ship $ARGUMENTS","description":"Deploy"}}}"#,
    );
    // Fixture directory is also the server directory (OPENCODE_RUST_DIRECTORY
    // via spawn_server, the only spawn helper in this file), and it is also
    // passed as ?location[directory]=... (URL-encoded, as upstream does);
    // both agree, mirroring skill_listing_from_config_skills_entries.
    let server = spawn_server(root.clone(), root.clone());

    let (status, body) = http_get(server.port, &format!("/api/command?location%5Bdirectory%5D={}", root.display()));
    assert_eq!(status, 200, "GET /api/command body: {body}");
    assert_contains(&body, "\"data\":[", "command_listing_builtin_file_and_config_commands data list");
    assert_contains(
        &body,
        "\"name\":\"init\"",
        "command_listing_builtin_file_and_config_commands builtin",
    );
    assert_contains(
        &body,
        "\"name\":\"review\"",
        "command_listing_builtin_file_and_config_commands file command",
    );
    assert_contains(
        &body,
        "\"description\":\"Review the code\"",
        "command_listing_builtin_file_and_config_commands file frontmatter description",
    );
    assert_contains(
        &body,
        "\"name\":\"deploy\"",
        "command_listing_builtin_file_and_config_commands config command",
    );
    assert_contains(
        &body,
        "\"description\":\"Deploy\"",
        "command_listing_builtin_file_and_config_commands config description",
    );
}

// Upstream flag.test.ts: `{location, data}` envelope. Current stub returns
// the four UI flag keys (full_codemode/mcp_apps/sidebar_multi_select/side_threads).
#[test]
fn flag_get_shape() {
    let root = temp_root("flag");
    let server = spawn_server(root.clone(), root.clone());

    let (status, body) = http_get(server.port, "/api/experimental/flag");
    assert_eq!(status, 200, "GET /api/experimental/flag body: {body}");
    assert_contains(&body, "\"location\":{", "flag_get_shape");
    assert_contains(&body, &root.display().to_string(), "flag_get_shape location directory");
    assert_contains(&body, "\"data\":{", "flag_get_shape data object");
}

// Configured CORS origins (`cors` in opencode.json, read per request by the
// main CORS middleware from `load().raw.cors`): a preflight from the
// configured origin echoes it in `access-control-allow-origin`; a
// preflight from an unconfigured origin gets no ACAO header.
#[test]
fn config_cors_preflight_echoes_configured_origin_only() {
    let root = temp_root("cors");
    let server = spawn_with_config_json(root.clone(), r#"{"cors":["https://app.example.com"]}"#);

    let (status, headers, body) = http_request_full(
        "OPTIONS",
        server.port,
        "/api/info",
        &[("Origin", "https://app.example.com"), ("Access-Control-Request-Method", "GET")],
        None,
    );
    assert_eq!(status, 204, "OPTIONS /api/info configured preflight body: {body}");
    assert_eq!(
        header_value(&headers, "access-control-allow-origin").as_deref(),
        Some("https://app.example.com"),
        "configured preflight headers: {headers}"
    );

    let (status, headers, body) = http_request_full(
        "OPTIONS",
        server.port,
        "/api/info",
        &[("Origin", "https://evil.example.com"), ("Access-Control-Request-Method", "GET")],
        None,
    );
    assert_eq!(
        header_value(&headers, "access-control-allow-origin"),
        None,
        "unconfigured preflight must get no ACAO (status {status}): {headers} body: {body}"
    );
}

// --- Round 30-2: Rust-native port of upstream `flag-channel.test.ts` --------
//
// Upstream builds `createEmbeddedRoutes` only to drive `Session.Service` /
// `Database.Service` in-process (no HTTP): dev channel => a `BlobTable` row
// plus the stored user file rewritten to `media:<hash>`; latest => no blob
// row and the inline base64 retained. Per docs/r27-flag-channel.md the honest
// Rust evidence is the wire analogue: (a) spawned servers under
// `OPENCODE_RUST_CHANNEL` dev/latest/unknown/unset answering
// `GET /api/experimental/flag` (upstream `flag.test.ts` UI keys
// `full_codemode`/`mcp_apps`/`sidebar_multi_select`/`side_threads`), and (b) a session prompt
// carrying the same 1x1 png whose externalization (prompt payload +
// stored message under the media capability header + referenced-only
// `GET /api/experimental/media/{sha256}`) flips with the resolved
// `media_blob` flag. Intentionally skipped (no wire analogue, r27 §5.5):
// the in-process `App.Service {name,version,channel}` asserts and the
// TestLLM/Image/Global service substitutions. Precedence pinned here is
// upstream `flag/resolve.ts`: `OPENCODE_FLAGS` explicit/`all` first, then
// `experimental.<key>`/`all_flags` config, then the channel default.

/// Upstream `flag-channel.test.ts:29` png (68 decoded bytes).
const FLAG_CHANNEL_PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
/// sha256 of the decoded png bytes above (upstream `SessionBlob.hashBytes`).
const FLAG_CHANNEL_PNG_SHA256: &str = "431ced6916a2a21a156e38701afe55bbd7f88969fbbfc56d7fe099d47f265460";

/// `spawn_server` variant with hermetic flag/provider env: channel and
/// `OPENCODE_FLAGS` start unset (then `overrides` apply last), the global
/// config dir is an empty fixture dir, and provider keys are stripped so
/// prompt execution cannot dial out. `serve` is the server directory (and
/// the session location), so its `opencode.json` is the project config the
/// flag/media resolvers read.
fn spawn_flag_server(serve: PathBuf, cleanup: PathBuf, overrides: &[(&str, &str)]) -> Server {
    let serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let global_dir = cleanup.join(".flag-channel-global");
    std::fs::create_dir_all(&global_dir).expect("create empty global config dir");
    let db_path = std::env::temp_dir().join(format!("opencode-rust-official-config-{}.db", unique_suffix()));
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_opencode-rust"));
    cmd.env("OPENCODE_RUST_PORT", PORT.to_string())
        .env("OPENCODE_RUST_HOST", HOST)
        .env("OPENCODE_RUST_DB", &db_path)
        .env("OPENCODE_RUST_DIRECTORY", &serve)
        .env("OPENCODE_RUST_GLOBAL_CONFIG_DIR", &global_dir)
        .env_remove("OPENCODE_FLAGS")
        .env_remove("OPENCODE_RUST_CHANNEL")
        .env_remove("RUST_SHIM_CHANNEL")
        .env_remove("OPENCODE_RUST_MEDIA_BLOB")
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("OPENROUTER_API_KEY")
        .env_remove("XAI_API_KEY")
        .env_remove("GOOGLE_API_KEY")
        .env_remove("GEMINI_API_KEY")
        .env_remove("OPENCODE_API_KEY")
        .env_remove("OPENCODE_GO_API_KEY")
        .env_remove("OPENROUTER_BASE_URL");
    for (key, value) in overrides {
        cmd.env(key, value);
    }
    let child = cmd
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

fn flag_field_str(body: &str, marker: &str) -> String {
    let start = body
        .find(marker)
        .unwrap_or_else(|| panic!("marker {marker:?} not found in body: {body}"))
        + marker.len();
    let rest = &body[start..];
    let end = rest
        .find('"')
        .unwrap_or_else(|| panic!("unterminated field after {marker:?} in body: {body}"));
    rest[..end].to_string()
}

fn flag_create_session(port: u16) -> String {
    let (status, body) = http_post(port, "/api/session", "{}");
    assert_eq!(status, 200, "POST /api/session body: {body}");
    flag_field_str(&body, "\"id\":\"")
}

/// Poll the message list under the media capability header until `needle`
/// appears (prompt storage is the async `run_prompt` spawn). Returns the
/// last body either way; caller assertions decide pass/fail.
fn flag_poll_messages(port: u16, session_id: &str, needle: &str) -> String {
    let cap: &[(&str, &str)] = &[("X-OpenCode-Capabilities", "experimental-media-uri")];
    let path = format!("/api/session/{session_id}/message");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (status, _, body) = http_request_full("GET", port, &path, cap, None);
        assert_eq!(status, 200, "GET messages body: {body}");
        if body.contains(needle) || Instant::now() >= deadline {
            return body;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Prompt with upstream's exact file (`flag-channel.test.ts:96`):
/// `files:[{uri:"data:image/png;base64,…", name:"shot.png"}]`.
fn flag_post_png_prompt(port: u16, session_id: &str) -> (u16, String) {
    let body = format!(r#"{{"text":"store image","files":[{{"uri":"data:image/png;base64,{FLAG_CHANNEL_PNG_B64}","name":"shot.png"}}]}}"#);
    http_post(port, &format!("/api/session/{session_id}/prompt"), &body)
}

/// media_blob ON leg (upstream dev): the prompt payload and the stored
/// user message carry the `media:<sha256>` ref (mime/name/bytes, no inline
/// base64) and the referenced blob serves at the media route.
fn flag_assert_prompt_externalized(port: u16, session_id: &str, context: &str) {
    let media_ref = format!("\"uri\":\"media:{FLAG_CHANNEL_PNG_SHA256}\"");
    let (status, prompt) = flag_post_png_prompt(port, session_id);
    assert_eq!(status, 200, "{context} prompt body: {prompt}");
    assert_contains(&prompt, &media_ref, context);
    assert_not_contains(&prompt, FLAG_CHANNEL_PNG_B64, context);

    let messages = flag_poll_messages(port, session_id, &media_ref);
    assert_contains(&messages, &media_ref, context);
    assert_contains(&messages, "\"mime\":\"image/png\"", context);
    assert_contains(&messages, "\"name\":\"shot.png\"", context);
    assert_not_contains(&messages, FLAG_CHANNEL_PNG_B64, context);

    let (status, body) = http_get(port, &format!("/api/experimental/media/{FLAG_CHANNEL_PNG_SHA256}"));
    assert_eq!(status, 200, "{context} referenced media GET body: {body}");
}

/// media_blob OFF leg (upstream latest): the prompt payload and the stored
/// user message retain the inline `data:` uri verbatim (no `media:` ref),
/// and no referenced blob serves at the media route.
fn flag_assert_prompt_inline(port: u16, session_id: &str, context: &str) {
    let inline_uri = format!("\"data:image/png;base64,{FLAG_CHANNEL_PNG_B64}\"");
    let (status, prompt) = flag_post_png_prompt(port, session_id);
    assert_eq!(status, 200, "{context} prompt body: {prompt}");
    assert_contains(&prompt, &inline_uri, context);
    assert!(
        !prompt.contains(&format!("\"uri\":\"media:{FLAG_CHANNEL_PNG_SHA256}\"")),
        "{context} flag-off prompt must not mint a media: ref: {prompt}"
    );

    let messages = flag_poll_messages(port, session_id, FLAG_CHANNEL_PNG_B64);
    assert_contains(&messages, FLAG_CHANNEL_PNG_B64, context);
    assert!(
        !messages.contains(&format!("\"uri\":\"media:{FLAG_CHANNEL_PNG_SHA256}\"")),
        "{context} flag-off stored message must not expose a media: ref: {messages}"
    );

    let (status, body) = http_get(port, &format!("/api/experimental/media/{FLAG_CHANNEL_PNG_SHA256}"));
    assert_eq!(status, 404, "{context} unreferenced media GET body: {body}");
    assert_contains(&body, "\"_tag\":\"FileNotFoundError\"", context);
}

// Upstream flag.test.ts channel defaults on the wire: dev (and Rust's
// unset-channel source-build default, `flag_channel_from`) reports
// full_codemode/mcp_apps on; latest and any unknown channel report all
// off; todos and model_speeds are opt-in-only (off everywhere, even
// under the `all` wildcard). `media_blob` is a registry flag but not a UI key, so it
// never appears in `data` (r27 §3.1) — the prompt legs below carry it.
#[test]
fn flag_channel_endpoint_defaults_dev_latest_unknown_unset_and_all() {
    for (label, channel, flags_env, expected_data) in [
        (
            "dev",
            Some("dev"),
            "",
            r#"{"full_codemode":true,"mcp_apps":true,"sidebar_multi_select":true,"side_threads":true}"#,
        ),
        (
            "latest",
            Some("latest"),
            "",
            r#"{"full_codemode":false,"mcp_apps":false,"sidebar_multi_select":false,"side_threads":false}"#,
        ),
        (
            "unknown",
            Some("unknown"),
            "",
            r#"{"full_codemode":false,"mcp_apps":false,"sidebar_multi_select":false,"side_threads":false}"#,
        ),
        (
            "unset",
            None,
            "",
            r#"{"full_codemode":true,"mcp_apps":true,"sidebar_multi_select":true,"side_threads":true}"#,
        ),
        (
            "latest+all",
            Some("latest"),
            "all",
            r#"{"full_codemode":true,"mcp_apps":true,"sidebar_multi_select":true,"side_threads":true}"#,
        ),
    ] {
        let root = temp_root("flagchannel");
        let project = root.join("project");
        std::fs::create_dir_all(&project).expect("create project dir");
        let mut overrides: Vec<(&str, &str)> = vec![("OPENCODE_FLAGS", flags_env)];
        if let Some(channel) = channel {
            overrides.push(("OPENCODE_RUST_CHANNEL", channel));
        }
        let server = spawn_flag_server(project.clone(), root, &overrides);

        let (status, body) = http_get(server.port, "/api/experimental/flag");
        assert_eq!(status, 200, "flag endpoint ({label}) body: {body}");
        assert_contains(&body, &project.display().to_string(), "flag endpoint location");
        // Exact substring pins both values and upstream UI key order.
        assert_contains(&body, &format!("\"data\":{expected_data}"), "flag endpoint data");
        assert_not_contains(&body, "\"media_blob\"", "flag endpoint reports UI keys only");
    }
}

// Upstream flag-channel.test.ts core scenario, black-box: with no config
// and no env overrides the channel default decides `media_blob` (dev on,
// latest off); `OPENCODE_FLAGS` then flips it either way on a spawned
// server (explicit `media_blob` on latest, `-media_blob` on dev).
#[test]
fn flag_channel_media_blob_prompt_channel_defaults_and_env_overrides() {
    for (label, channel, flags_env, externalized) in [
        ("dev default", "dev", "", true),
        ("latest default", "latest", "", false),
        ("latest + media_blob", "latest", "media_blob", true),
        ("dev + -media_blob", "dev", "-media_blob", false),
    ] {
        let root = temp_root("flagprompt");
        let project = root.join("project");
        std::fs::create_dir_all(&project).expect("create project dir");
        let server = spawn_flag_server(project, root, &[("OPENCODE_RUST_CHANNEL", channel), ("OPENCODE_FLAGS", flags_env)]);
        let session_id = flag_create_session(server.port);
        if externalized {
            flag_assert_prompt_externalized(server.port, &session_id, label);
        } else {
            flag_assert_prompt_inline(server.port, &session_id, label);
        }
    }
}

// Upstream `flag/resolve.ts` precedence on the prompt leg: `OPENCODE_FLAGS`
// (explicit, then the `all` wildcard) beats explicit
// `experimental.media_blob` config, `-media_blob` excludes even under
// `all`, and config `all_flags:true` enables `media_blob` only when the
// env layer is silent. These legs expose the pre-fix divergence where the
// config-only media gate let explicit config beat `OPENCODE_FLAGS`.
#[test]
fn flag_media_blob_env_precedence_over_config_and_wildcards_prompt() {
    for (label, channel, flags_env, config, externalized) in [
        (
            "env media_blob beats config false",
            "latest",
            "media_blob",
            r#"{"experimental":{"media_blob":false}}"#,
            true,
        ),
        (
            "env -media_blob beats config true",
            "dev",
            "-media_blob",
            r#"{"experimental":{"media_blob":true}}"#,
            false,
        ),
        (
            "env all beats config false",
            "latest",
            "all",
            r#"{"experimental":{"media_blob":false}}"#,
            true,
        ),
        (
            "env all,-media_blob beats config true",
            "latest",
            "all,-media_blob",
            r#"{"experimental":{"media_blob":true}}"#,
            false,
        ),
        (
            "config all_flags enables on latest",
            "latest",
            "",
            r#"{"experimental":{"all_flags":true}}"#,
            true,
        ),
        (
            "env all,-media_blob beats config all_flags",
            "latest",
            "all,-media_blob",
            r#"{"experimental":{"all_flags":true}}"#,
            false,
        ),
    ] {
        let root = temp_root("flagprec");
        let project = root.join("project");
        write_file(&project.join("opencode.json"), config);
        let server = spawn_flag_server(project, root, &[("OPENCODE_RUST_CHANNEL", channel), ("OPENCODE_FLAGS", flags_env)]);
        let session_id = flag_create_session(server.port);
        if externalized {
            flag_assert_prompt_externalized(server.port, &session_id, label);
        } else {
            flag_assert_prompt_inline(server.port, &session_id, label);
        }
    }
}
