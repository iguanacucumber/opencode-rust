//! Std-only port of the upstream v2.6.7 test additions not covered elsewhere:
//! `packages/server/test/etag.test.ts` (middleware validators/CORS/304),
//! `packages/server/test/session-permission-list.test.ts` (deleted-location
//! permission list), and the `process.test.ts` HTTP/1.1 keep-alive check.
//!
//! Spawns the compiled binary on port 14226 and speaks HTTP/1.1 over raw
//! `TcpStream`s. No external crates are used.

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PORT: u16 = 14226;
const HOST: &str = "127.0.0.1";

static SERIAL: Mutex<()> = Mutex::new(());

struct Server {
    child: Child,
    port: u16,
    root: PathBuf,
    _serial: MutexGuard<'static, ()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn unique_suffix() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("{}-{nanos}-{counter}", std::process::id())
}

fn temp_root(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("opencode-rust-official-v267-{tag}-{}", unique_suffix()));
    std::fs::create_dir_all(&root).expect("create temp fixture root");
    root
}

fn spawn_server(tag: &str, config: Option<&str>) -> Server {
    let serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let root = temp_root(tag);
    if let Some(config) = config {
        std::fs::write(root.join("opencode.json"), config).expect("write fixture config");
    }
    let db_path = root.join("opencode.db");
    let child = Command::new(env!("CARGO_BIN_EXE_opencode-rust"))
        .env("OPENCODE_PORT", PORT.to_string())
        .env("OPENCODE_HOST", HOST)
        .env("OPENCODE_DB", &db_path)
        .env("OPENCODE_DIRECTORY", &root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn opencode-rust binary");
    let mut server = Server {
        child,
        port: PORT,
        root,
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
            if let Ok(resp) = request("GET", self.port, "/api/info", &[], None)
                && resp.status == 200
            {
                return;
            }
            if Instant::now() >= deadline {
                panic!("opencode-rust did not answer GET /api/info within 10s");
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

struct Resp {
    status: u16,
    headers: String,
    body: Vec<u8>,
}

impl Resp {
    fn header(&self, name: &str) -> Option<String> {
        self.headers.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim().eq_ignore_ascii_case(name).then(|| value.trim().to_string())
        })
    }

    fn body_text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

fn request(method: &str, port: u16, path: &str, headers: &[(&str, &str)], body: Option<&str>) -> std::io::Result<Resp> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let payload = body.unwrap_or("");
    let mut raw = format!("{method} {path} HTTP/1.1\r\nHost: {HOST}:{port}\r\nAccept: application/json\r\nConnection: close\r\n");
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
    parse_response(&read_response(&mut stream)?)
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

fn response_complete(raw: &[u8]) -> bool {
    let Some((header_end, sep_len)) = find_header_end(raw) else {
        return false;
    };
    let headers = String::from_utf8_lossy(&raw[..header_end]);
    let body = &raw[header_end + sep_len..];
    if header_value(&headers, "transfer-encoding").is_some_and(|value| value.to_ascii_lowercase().contains("chunked")) {
        return decode_chunked(body).is_some();
    }
    match header_value(&headers, "content-length").and_then(|value| value.parse::<usize>().ok()) {
        Some(len) => body.len() >= len,
        None => false,
    }
}

fn decode_chunked(body: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut i = 0usize;
    loop {
        let line_end = body[i..].windows(2).position(|w| w == b"\r\n")? + i;
        let size_line = std::str::from_utf8(&body[i..line_end]).ok()?;
        let size = usize::from_str_radix(size_line.split(';').next()?.trim(), 16).ok()?;
        i = line_end + 2;
        if size == 0 {
            return Some(out);
        }
        if body.len() < i + size + 2 {
            return None;
        }
        out.extend_from_slice(&body[i..i + size]);
        i += size + 2;
    }
}

fn parse_response(raw: &[u8]) -> std::io::Result<Resp> {
    let invalid = || std::io::Error::new(ErrorKind::InvalidData, "malformed HTTP response");
    let (header_end, sep_len) = find_header_end(raw).ok_or_else(invalid)?;
    let headers = String::from_utf8_lossy(&raw[..header_end]).into_owned();
    let status: u16 = headers
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .ok_or_else(invalid)?;
    let raw_body = &raw[header_end + sep_len..];
    let body = if header_value(&headers, "transfer-encoding").is_some_and(|value| value.to_ascii_lowercase().contains("chunked")) {
        decode_chunked(raw_body).unwrap_or_else(|| raw_body.to_vec())
    } else if let Some(len) = header_value(&headers, "content-length").and_then(|value| value.parse::<usize>().ok()) {
        raw_body[..raw_body.len().min(len)].to_vec()
    } else {
        raw_body.to_vec()
    };
    Ok(Resp { status, headers, body })
}

fn assert_weak_etag(etag: &str, context: &str) {
    assert!(etag.starts_with("W/\""), "{context}: ETag must be weak, got {etag:?}");
    assert!(etag.ends_with('"'), "{context}: ETag must be quoted, got {etag:?}");
    let inner = &etag[3..etag.len() - 1];
    assert!(
        !inner.is_empty() && inner.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
        "{context}: ETag must be URL-safe base64, got {etag:?}"
    );
}

#[test]
fn etag_middleware_validators_cors_and_directory_scope() {
    let server = spawn_server("etag", Some(r#"{"cors":["http://localhost:3001"]}"#));
    let resp = request(
        "GET",
        server.port,
        "/api/model",
        &[("Accept-Encoding", "gzip"), ("Origin", "http://localhost:3001")],
        None,
    )
    .expect("GET /api/model");
    assert_eq!(resp.status, 200, "GET /api/model headers: {}", resp.headers);
    assert_eq!(resp.header("content-encoding").as_deref(), Some("gzip"), "body gzip encoding");
    let etag = resp.header("etag").expect("ETag on cacheable JSON");
    assert_weak_etag(&etag, "GET /api/model");
    assert_eq!(resp.header("cache-control").as_deref(), Some("no-cache"), "cache-control");
    let vary = resp.header("vary").expect("Vary header").to_ascii_lowercase();
    for token in ["accept-encoding", "authorization", "x-opencode-directory", "origin"] {
        assert!(vary.contains(token), "Vary must contain {token}, got {vary:?}");
    }
    let expose = resp
        .header("access-control-expose-headers")
        .expect("CORS expose headers")
        .to_ascii_lowercase();
    assert!(expose.contains("etag") && expose.contains("vary"), "expose headers: {expose:?}");

    let strong = &etag[2..];
    for if_none_match in [
        etag.clone(),
        strong.to_string(),
        "*".to_string(),
        format!("\"other\", {etag}"),
        format!("w/{strong}"),
    ] {
        let hit = request("GET", server.port, "/api/model", &[("If-None-Match", &if_none_match)], None).expect("conditional GET");
        assert_eq!(hit.status, 304, "If-None-Match {if_none_match:?} headers: {}", hit.headers);
        assert!(hit.body.is_empty(), "304 body must be empty for {if_none_match:?}");
        assert_eq!(hit.header("etag").as_deref(), Some(etag.as_str()), "304 keeps ETag");
        assert_eq!(hit.header("cache-control").as_deref(), Some("no-cache"), "304 keeps cache-control");
        assert_eq!(hit.header("content-encoding"), None, "304 must skip gzip for {if_none_match:?}");
    }
    let head_hit = request("HEAD", server.port, "/api/model", &[("If-None-Match", &etag)], None).expect("HEAD 304");
    assert_eq!(head_hit.status, 304, "HEAD If-None-Match headers: {}", head_hit.headers);
    assert!(head_hit.body.is_empty(), "HEAD 304 body must be empty");

    for non_match in [
        "W/\"different\"",
        "W/\"a,*,b\"",
        "\"foo, bar\"",
        "\"unclosed, *",
        &format!("{etag}, \"unclosed"),
        "\"other\", *",
        "\"a\" \"b\"",
    ] {
        let miss = request("GET", server.port, "/api/model", &[("If-None-Match", non_match)], None).expect("non-match GET");
        assert_eq!(miss.status, 200, "If-None-Match {non_match:?} must miss, headers: {}", miss.headers);
        assert!(miss.header("etag").is_some(), "200 keeps ETag for {non_match:?}");
    }

    let project_a = server.root.join("project-a");
    let project_b = server.root.join("project-b");
    std::fs::create_dir_all(&project_a).expect("create project a");
    std::fs::create_dir_all(&project_b).expect("create project b");
    std::fs::write(
        project_a.join("opencode.json"),
        r#"{"permissions":[{"action":"shell","resource":"echo project-a","effect":"allow"}]}"#,
    )
    .expect("write project a config");
    std::fs::write(
        project_b.join("opencode.json"),
        r#"{"permissions":[{"action":"shell","resource":"pwd","effect":"ask"}]}"#,
    )
    .expect("write project b config");
    let path_a = project_a.display().to_string();
    let path_b = project_b.display().to_string();
    let res_a = request("GET", server.port, "/api/config", &[("x-opencode-directory", &path_a)], None).expect("config A");
    let res_b = request("GET", server.port, "/api/config", &[("x-opencode-directory", &path_b)], None).expect("config B");
    assert_eq!(res_a.status, 200, "config A headers: {}", res_a.headers);
    assert_eq!(res_b.status, 200, "config B headers: {}", res_b.headers);
    let etag_a = res_a.header("etag").expect("config A ETag");
    let etag_b = res_b.header("etag").expect("config B ETag");
    assert_weak_etag(&etag_a, "config A");
    assert_ne!(etag_a, etag_b, "different directories must have different ETags");
    let res_a_304 = request(
        "GET",
        server.port,
        "/api/config",
        &[("x-opencode-directory", &path_a), ("If-None-Match", &etag_a)],
        None,
    )
    .expect("config A 304");
    assert_eq!(res_a_304.status, 304, "config A 304 headers: {}", res_a_304.headers);

    let preflight = request(
        "OPTIONS",
        server.port,
        "/api/config",
        &[
            ("Origin", "http://localhost:3001"),
            ("Access-Control-Request-Method", "GET"),
            ("Access-Control-Request-Headers", "if-none-match"),
        ],
        None,
    )
    .expect("OPTIONS /api/config");
    assert_eq!(preflight.status, 204, "preflight headers: {}", preflight.headers);
    let allow_headers = preflight
        .header("access-control-allow-headers")
        .unwrap_or_default()
        .to_ascii_lowercase();
    assert!(
        allow_headers.contains("if-none-match"),
        "preflight allow-headers: {allow_headers:?}"
    );

    let mutation = request("POST", server.port, "/api/config", &[], Some("{}")).expect("POST /api/config");
    assert!(
        mutation.header("etag").is_none(),
        "mutations must skip ETag, headers: {}",
        mutation.headers
    );
}

#[test]
fn repeated_if_none_match_fields_form_one_list() {
    let server = spawn_server("etag-list", None);
    // Exercise both the precomputed model validator and the middleware.
    for path in ["/api/model", "/api/config"] {
        let etag = request("GET", server.port, path, &[], None).unwrap().header("etag").unwrap();
        for (first, second, expected) in [("\"other\"", etag.as_str(), 304), (etag.as_str(), "\"unclosed", 200)] {
            let response = request(
                "GET",
                server.port,
                path,
                &[("If-None-Match", first), ("If-None-Match", second)],
                None,
            )
            .unwrap();
            assert_eq!(response.status, expected, "{path}: {first}, {second}");
        }
    }
}

#[test]
fn gzip_can_appear_in_a_second_accept_encoding_field() {
    let server = spawn_server("encoding-list", None);
    let response = request(
        "GET",
        server.port,
        "/api/model",
        &[("Accept-Encoding", "br"), ("Accept-Encoding", "gzip")],
        None,
    )
    .unwrap();
    assert_eq!(response.header("content-encoding").as_deref(), Some("gzip"));
}

#[test]
fn session_permission_list_deleted_location_returns_empty_without_booting() {
    let server = spawn_server("permission-list", None);
    let deleted = server.root.join("deleted-location");
    std::fs::create_dir_all(&deleted).expect("create location dir");
    let directory = deleted.display().to_string();
    let body = format!(r#"{{"location":{{"directory":"{directory}"}}}}"#);
    let created = request("POST", server.port, "/api/session", &[], Some(&body)).expect("create session");
    assert_eq!(created.status, 200, "create session body: {}", created.body_text());
    let value: serde_json::Value = serde_json::from_slice(&created.body).expect("session JSON");
    let session_id = value["data"]["id"].as_str().expect("session id").to_string();
    std::fs::remove_dir_all(&deleted).expect("delete session location");
    let list = request("GET", server.port, &format!("/api/session/{session_id}/permission"), &[], None).expect("permission list");
    assert_eq!(list.status, 200, "permission list body: {}", list.body_text());
    let value: serde_json::Value = serde_json::from_slice(&list.body).expect("permission list JSON");
    assert_eq!(
        value,
        serde_json::json!({"data": []}),
        "deleted location permission list must be empty"
    );
}

#[test]
fn keepalive_timeout_advertised() {
    let server = spawn_server("keepalive", None);
    let addr = SocketAddr::from(([127, 0, 0, 1], server.port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).expect("connect");
    stream.set_read_timeout(Some(Duration::from_secs(5))).expect("set timeout");
    stream
        .write_all(format!("GET /api/info HTTP/1.1\r\nHost: {HOST}:{}\r\n\r\n", server.port).as_bytes())
        .expect("write request");
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => head.push(byte[0]),
            Err(err) => panic!("read response headers: {err}"),
        }
    }
    let head = String::from_utf8_lossy(&head).to_ascii_lowercase();
    assert!(head.starts_with("http/1.1 200"), "status line: {head}");
    assert!(head.contains("connection: keep-alive"), "connection header: {head}");
    assert!(head.contains("keep-alive: timeout=60"), "keep-alive header: {head}");
}
