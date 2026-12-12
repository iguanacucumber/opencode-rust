//! Round-10c active ports (std-only, black-box HTTP) of upstream
//! `packages/server/test/fs.test.ts` against the `opencode-rust` binary.
//!
//! Source (read in `/tmp/opencode/upstream`):
//! - `fs.test.ts` test 1 “browsing parents and siblings reuses the current
//!   Location and its MCP process” (`:9-79`). Simplified: the local-MCP
//!   subprocess spawn-count (`fixture/mcp-starts.cjs`, `:53-64,76`) is
//!   dropped (subprocess counting is not black-box HTTP behaviour), but
//!   the location-reuse core is kept: a server started in an unrelated
//!   `config` dir is asked to list `.`, `..`, `../sibling` and the
//!   absolute sibling path under `location[directory]=<current>`, and
//!   every reply must echo that current directory — not the startup
//!   dir — while `/api/debug/location` stays pinned to current alone.
//!   Upstream entry equality (`:68-72`) is relaxed to containment
//!   (`sibling`/`nested`/`file.txt`), per the simplified brief.
//! - `fs.test.ts` §8 confinement (`:262-271`): read of
//!   `..%2Foutside%2Fsecret.txt` under a confined `location[directory]`
//!   is **404 `FileNotFoundError`** (not 403, not 500).
//!
//! Routes (discovered in `src/routes_misc.rs`): `GET /api/fs/list`
//! (`fs_list`, `?location[directory]=…&path=…`) and
//! `GET /api/fs/read/{*path}` (`fs_read`, `?location[directory]=…`).
//! Upstream counterpart: `packages/server/src/handlers/fs.ts`
//! `fs.list`/`fs.read`; upstream list is deliberately unconfined
//! navigation (`packages/core/src/filesystem.ts:195-199`: “Navigation
//! can leave the cwd without activating another Location”), while read
//! is confined to the location (`filesystem.ts:173-181`).
//!
//! Harness copied from `tests/official_r10.rs` (`spawn_server`,
//! `http_request_full`, chunked/content-length parsing), port 14222.
//! The binary path is `CARGO_BIN_EXE_opencode-rust` when built by Cargo,
//! falling back to `$OPENCODE_RUST_BIN` / `target/debug/opencode-rust`
//! for a bare `rustc --test` compile-check.
//!
//! ACTIVE (no `#[ignore]`). Expected state today: the read-confinement
//! test passes (404 `FileNotFoundError`); the browsing test is
//! expected-red at the `..` step — `fs_list` confines via `confine()`
//! (`src/routes_misc.rs`) and replies 400 `InvalidRequestError`
//! (“path escapes directory: ../…”), where upstream lists the parent.

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PORT: u16 = 14222;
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
    let root = std::env::temp_dir().join(format!("opencode-rust-official-r10c-{tag}-{}", unique_suffix()));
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
    let db_path = std::env::temp_dir().join(format!("opencode-rust-official-r10c-{}.db", unique_suffix()));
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
    assert!(!body.contains(needle), "{context}: did not expect {needle:?} in body: {body}");
}

/// `GET /api/fs/list` under an explicit location — the upstream test's
/// `list(directory)` helper (`fs.test.ts:37-47`), asserting 200 and that
/// `location.directory` echoes the requested current directory.
fn fs_list(port: u16, current: &Path, path_param: &str) -> String {
    let url = format!("/api/fs/list?location[directory]={}&path={path_param}", current.display());
    let (status, _, body) = http_get(port, &url);
    assert_eq!(status, 200, "GET {url} body: {body}");
    assert_contains(&body, "\"location\"", &format!("GET {url} envelope"));
    assert_contains(
        &body,
        &format!("\"directory\":\"{}\"", current.display()),
        &format!("GET {url} location.directory echoes current"),
    );
    body
}

fn loaded_locations(port: u16) -> String {
    let (status, _, body) = http_get(port, "/api/debug/location");
    assert_eq!(status, 200, "GET /api/debug/location body: {body}");
    body
}

/// Upstream `fs.test.ts:9-79` first case, simplified (no MCP spawn
/// counting): browsing `.`, `..`, `../sibling` and the absolute sibling
/// path reuses the current Location — `location.directory` stays
/// `current`, the sibling entries are visible, and the loaded-location
/// registry never gains the startup `config` dir.
#[test]
fn fs_list_browsing_parents_and_siblings_reuses_current_location_r10c() {
    let tmp = temp_root("browse");
    // tmp/root/{current,sibling/nested,.git} + sibling/file.txt, as upstream.
    let current = tmp.join("root").join("current");
    let sibling = tmp.join("root").join("sibling");
    std::fs::create_dir_all(&current).expect("create current dir");
    std::fs::create_dir_all(tmp.join("root").join(".git")).expect("create .git dir");
    write_file(&sibling.join("nested").join("keep.txt"), "nested");
    write_file(&sibling.join("file.txt"), "outside");
    write_file(&tmp.join("root").join("opencode.json"), "{}\n");
    // Server started in an unrelated config dir (upstream `startServer(config)`).
    let config = tmp.join("config");
    std::fs::create_dir_all(&config).expect("create config dir");
    let server = spawn_server(config.clone(), tmp.clone());
    let port = server.port;

    // Current dir itself: empty, location echoes current.
    let body = fs_list(port, &current, ".");
    assert_contains(&body, "\"data\":[]", "list(\".\") current is empty");

    // Loaded registry holds current alone (upstream `:58`), not config.
    let loaded = loaded_locations(port);
    assert_contains(
        &loaded,
        &format!("\"directory\":\"{}\"", current.display()),
        "loaded locations after list(\".\")",
    );
    assert_not_contains(
        &loaded,
        &config.display().to_string(),
        "loaded locations must not gain startup config dir",
    );

    // Parent: sibling (and current) are visible from current's location.
    let body = fs_list(port, &current, "..");
    assert_contains(&body, "sibling", "list(\"..\") entries contain sibling");

    // Sibling itself, relative and absolute (upstream `:67-72`): the
    // nested dir and file.txt entries appear, still under current's location.
    for path_param in ["../sibling", &sibling.display().to_string()] {
        let body = fs_list(port, &current, path_param);
        assert_contains(&body, "sibling", &format!("list({path_param:?}) entries name sibling"));
        assert_contains(&body, "nested", &format!("list({path_param:?}) entries contain nested"));
        assert_contains(&body, "file.txt", &format!("list({path_param:?}) entries contain file.txt"));
    }

    // Re-browsing nested + sibling (upstream `:73-76`) reuses the same
    // single loaded location.
    fs_list(port, &current, "../sibling/nested");
    fs_list(port, &current, "../sibling");
    let loaded = loaded_locations(port);
    assert_contains(
        &loaded,
        &format!("\"directory\":\"{}\"", current.display()),
        "loaded locations after sibling browsing",
    );
    assert_not_contains(
        &loaded,
        &config.display().to_string(),
        "loaded locations still exclude startup config dir",
    );
}

/// Upstream `fs.test.ts` §8 (`:262-271`): a read escaping the confined
/// location (`..%2Foutside%2Fsecret.txt` under `location[directory]=project`)
/// is 404 `FileNotFoundError` — the outside bytes are never served.
#[test]
fn fs_read_outside_confinement_is_404_file_not_found_r10c() {
    let tmp = temp_root("confine");
    let project = tmp.join("project");
    let outside = tmp.join("outside");
    write_file(&outside.join("secret.txt"), "outside-secret-content");
    write_file(&project.join("inside.txt"), "inside-content");
    std::fs::create_dir_all(project.join("nested")).expect("create nested dir");
    let config = tmp.join("config");
    std::fs::create_dir_all(&config).expect("create config dir");
    let server = spawn_server(config, tmp.clone());
    let port = server.port;
    let loc = format!("location[directory]={}", project.display());

    // Inside the confinement dir the read succeeds (control).
    let (status, _, body) = http_get(port, &format!("/api/fs/read/inside.txt?{loc}"));
    assert_eq!(status, 200, "GET fs/read inside confined dir body: {body}");
    assert_eq!(body, "inside-content");

    // Outside: upstream encodes the escape as `..%2Foutside%2Fsecret.txt`.
    let (status, _, body) = http_get(port, &format!("/api/fs/read/..%2Foutside%2Fsecret.txt?{loc}"));
    assert_eq!(status, 404, "GET fs/read outside confinement body: {body}");
    assert_contains(&body, "\"_tag\":\"FileNotFoundError\"", "read outside confinement tag");
    assert_not_contains(&body, "outside-secret-content", "read outside confinement bytes not served");
}
