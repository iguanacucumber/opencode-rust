//! Black-box HTTP coverage for `GET /api/reference` (`reference.list`):
//! empty location-scoped list, configured local/Git references with the
//! public protocol shape, and location query/header overrides.

use serde_json::{Value, json};
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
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
    cleanup: PathBuf,
    db_path: PathBuf,
    _serial: MutexGuard<'static, ()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{}", self.db_path.display(), suffix));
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
    let root = std::env::temp_dir().join(format!("opencode-rust-reference-api-{tag}-{}", unique_suffix()));
    std::fs::create_dir_all(&root).expect("create temp fixture root");
    root
}

fn write_file(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create fixture parent dir");
    }
    std::fs::write(path, text).expect("write fixture file");
}

struct ServerEnv {
    root: PathBuf,
    server_dir: PathBuf,
    global_dir: PathBuf,
    data_dir: PathBuf,
    home_dir: PathBuf,
}

impl ServerEnv {
    fn new(tag: &str) -> Self {
        let root = temp_root(tag);
        let server_dir = root.join("server");
        let global_dir = root.join("global");
        let data_dir = root.join("data");
        let home_dir = root.join("home");
        for dir in [&server_dir, &global_dir, &data_dir, &home_dir] {
            std::fs::create_dir_all(dir).expect("create fixture dir");
        }
        Self {
            root,
            server_dir,
            global_dir,
            data_dir,
            home_dir,
        }
    }

    fn spawn(&self) -> Server {
        let serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
        let db_path = std::env::temp_dir().join(format!("opencode-rust-reference-api-{}.db", unique_suffix()));
        let child = Command::new(env!("CARGO_BIN_EXE_opencode-rust"))
            .env("OPENCODE_RUST_PORT", PORT.to_string())
            .env("OPENCODE_RUST_HOST", HOST)
            .env("OPENCODE_RUST_DB", &db_path)
            .env("OPENCODE_RUST_DIRECTORY", &self.server_dir)
            .env("OPENCODE_RUST_GLOBAL_CONFIG_DIR", &self.global_dir)
            .env("OPENCODE_RUST_SYSTEM_CONFIG_DIR", self.root.join("system-absent"))
            .env("XDG_CONFIG_HOME", self.root.join("xdg-config-absent"))
            .env("XDG_DATA_HOME", &self.data_dir)
            .env("HOME", &self.home_dir)
            .env("OPENCODE_TEST_HOME", &self.home_dir)
            .env_remove("OPENCODE_RUST_PASSWORD")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn opencode-rust binary");
        let mut server = Server {
            child,
            port: PORT,
            cleanup: self.root.clone(),
            db_path,
            _serial: serial,
        };
        server.wait_until_ready();
        server
    }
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
            if let Ok((status, _, _)) = try_http_request(self.port, "/api/info", &[]) {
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

fn try_http_request(port: u16, path: &str, headers: &[(&str, &str)]) -> std::io::Result<(u16, String, String)> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut request = format!("GET {path} HTTP/1.1\r\nHost: {HOST}:{port}\r\nAccept: application/json\r\nConnection: close\r\n");
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes())?;
    let raw = read_response(&mut stream)?;
    parse_response(&raw)
}

fn http_get(port: u16, path: &str) -> (u16, String) {
    let (status, _, body) = try_http_request(port, path, &[]).unwrap_or_else(|err| panic!("GET {path} failed: {err}"));
    (status, body)
}

fn http_get_with_headers(port: u16, path: &str, headers: &[(&str, &str)]) -> (u16, String) {
    let (status, _, body) = try_http_request(port, path, headers).unwrap_or_else(|err| panic!("GET {path} with headers failed: {err}"));
    (status, body)
}

fn json_body(body: &str) -> Value {
    serde_json::from_str(body).unwrap_or_else(|err| panic!("invalid JSON body ({err}): {body}"))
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

fn content_length(headers: &str) -> Option<usize> {
    header_value(headers, "content-length")?.parse().ok()
}

fn is_chunked(headers: &str) -> bool {
    header_value(headers, "transfer-encoding").is_some_and(|value| value.to_ascii_lowercase().contains("chunked"))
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

#[test]
fn reference_list_empty_and_location_gate() {
    let env = ServerEnv::new("empty");
    let project = env.server_dir.clone();
    let other = env.root.join("other");
    std::fs::create_dir_all(&other).expect("create other location");
    let server = env.spawn();

    let (status, body) = http_get(server.port, "/api/reference");
    assert_eq!(status, 200, "GET /api/reference body: {body}");
    assert_eq!(
        json_body(&body),
        json!({"location": {"directory": project.display().to_string()}, "data": []})
    );

    let path = format!("/api/reference?location%5Bdirectory%5D={}", other.display());
    let (status, body) = http_get(server.port, &path);
    assert_eq!(status, 200, "location override body: {body}");
    assert_eq!(
        json_body(&body),
        json!({"location": {"directory": other.display().to_string()}, "data": []})
    );

    let missing = env.root.join("missing");
    let path = format!("/api/reference?location%5Bdirectory%5D={}", missing.display());
    let (status, body) = http_get(server.port, &path);
    assert_eq!(status, 404, "missing location body: {body}");
    let body = json_body(&body);
    assert_eq!(body["_tag"], json!("LocationNotFoundError"));
    assert_eq!(body["location"]["directory"], json!(missing.display().to_string()));
}

#[test]
fn reference_list_configured_local_and_git_with_location_override() {
    let env = ServerEnv::new("configured");
    let server_dir = env.server_dir.clone();
    let target = env.root.join("target");
    let shared_docs = env.root.join("shared").join("docs");
    let legacy_docs = target.join("legacy-docs");
    let inner_docs = target.join(".opencode").join("inner-docs");
    let absolute_docs = env.root.join("absolute-docs");
    let home_docs = env.home_dir.join("home-docs");
    let server_docs = server_dir.join("server-docs");
    for dir in [
        &target,
        &shared_docs,
        &legacy_docs,
        &inner_docs,
        &absolute_docs,
        &home_docs,
        &server_docs,
    ] {
        std::fs::create_dir_all(dir).expect("create fixture directory");
    }

    write_file(
        &server_dir.join("opencode.json"),
        &json!({"references": {"server": "./server-docs"}}).to_string(),
    );
    write_file(
        &target.join("opencode.json"),
        &json!({
            "reference": {
                "legacy": {"path": "./legacy-docs", "description": "Legacy docs", "hidden": true}
            },
            "references": {
                "docs": {"path": "../shared/docs", "description": "Use for product documentation"},
                "absolute": {"path": absolute_docs.display().to_string()},
                "home": {"path": "~/home-docs"},
                "sdk": {
                    "repository": "owner/repo",
                    "branch": "feature/docs",
                    "description": "SDK documentation",
                    "hidden": true
                },
                "mirror": {
                    "repository": "https://gitlab.example.com/group/sub/repo.git",
                    "branch": "main"
                },
                "shorthand": {"repository": "github:owner/repo", "hidden": false},
                "docs/root": {"path": "./ignored"},
                "docs root": {"path": "./ignored"},
                "docs,root": {"path": "./ignored"},
                "docs`root": {"path": "./ignored"},
                "invalid": "invalid",
                "file": {"repository": "file:///docs"},
                "badbranch": {"repository": "owner/repo", "branch": "../escape"}
            }
        })
        .to_string(),
    );
    write_file(
        &target.join(".opencode/opencode.json"),
        &json!({"references": {"inner": "./inner-docs"}}).to_string(),
    );
    let server = env.spawn();

    let (status, body) = http_get(server.port, "/api/reference");
    assert_eq!(status, 200, "server location body: {body}");
    assert_eq!(
        json_body(&body),
        json!({
            "location": {"directory": server_dir.display().to_string()},
            "data": [{
                "name": "server",
                "path": server_docs.display().to_string(),
                "source": {"type": "local", "path": server_docs.display().to_string()}
            }]
        })
    );

    let target_str = target.display().to_string();
    let query_path = format!("/api/reference?location%5Bdirectory%5D={target_str}");
    let (status, body) = http_get(server.port, &query_path);
    assert_eq!(status, 200, "target location body: {body}");
    let body = json_body(&body);
    assert_eq!(body["location"]["directory"], json!(target_str));
    let data = body["data"].as_array().expect("data array");
    assert_eq!(data.len(), 8, "expected 8 valid references: {body}");
    let find = |name: &str| {
        data.iter()
            .find(|entry| entry["name"] == json!(name))
            .unwrap_or_else(|| panic!("missing reference {name}: {body}"))
    };

    let legacy_path = legacy_docs.display().to_string();
    assert_eq!(
        find("legacy"),
        &json!({
            "name": "legacy",
            "path": legacy_path,
            "description": "Legacy docs",
            "hidden": true,
            "source": {"type": "local", "path": legacy_path}
        })
    );

    let shared_path = shared_docs.display().to_string();
    let docs = find("docs");
    assert_eq!(
        docs,
        &json!({
            "name": "docs",
            "path": shared_path,
            "description": "Use for product documentation",
            "source": {"type": "local", "path": shared_path}
        })
    );
    assert!(docs.get("hidden").is_none(), "unset hidden must be omitted: {docs}");

    let absolute_path = absolute_docs.display().to_string();
    assert_eq!(
        find("absolute"),
        &json!({
            "name": "absolute",
            "path": absolute_path,
            "source": {"type": "local", "path": absolute_path}
        })
    );

    let home_path = home_docs.display().to_string();
    assert_eq!(
        find("home"),
        &json!({
            "name": "home",
            "path": home_path,
            "source": {"type": "local", "path": home_path}
        })
    );

    let inner_path = inner_docs.display().to_string();
    assert_eq!(
        find("inner"),
        &json!({
            "name": "inner",
            "path": inner_path,
            "source": {"type": "local", "path": inner_path}
        })
    );

    let repos = env.data_dir.join("opencode").join("repos");
    let sdk_path = repos.join("github.com/owner/repo@feature%2Fdocs").display().to_string();
    let sdk = find("sdk");
    assert_eq!(
        sdk,
        &json!({
            "name": "sdk",
            "path": sdk_path,
            "description": "SDK documentation",
            "hidden": true,
            "source": {"type": "git", "repository": "owner/repo", "branch": "feature/docs"}
        })
    );
    assert!(sdk["source"].get("description").is_none(), "source must omit description: {sdk}");
    assert!(sdk["source"].get("hidden").is_none(), "source must omit hidden: {sdk}");

    let mirror_path = repos.join("gitlab.example.com/group/sub/repo@main").display().to_string();
    assert_eq!(
        find("mirror"),
        &json!({
            "name": "mirror",
            "path": mirror_path,
            "source": {
                "type": "git",
                "repository": "https://gitlab.example.com/group/sub/repo.git",
                "branch": "main"
            }
        })
    );

    let shorthand_path = repos.join("github.com/owner/repo").display().to_string();
    assert_eq!(
        find("shorthand"),
        &json!({
            "name": "shorthand",
            "path": shorthand_path,
            "hidden": false,
            "source": {"type": "git", "repository": "github:owner/repo"}
        })
    );

    for invalid in ["docs/root", "docs root", "docs,root", "docs`root", "invalid", "file", "badbranch"] {
        assert!(
            data.iter().all(|entry| entry["name"] != json!(invalid)),
            "invalid reference {invalid:?} must be omitted: {body}"
        );
    }

    // Header location override resolves the same target entries.
    let (status, body) = http_get_with_headers(server.port, "/api/reference", &[("x-opencode-directory", &target_str)]);
    assert_eq!(status, 200, "header override body: {body}");
    let header_body = json_body(&body);
    assert_eq!(header_body["location"]["directory"], json!(target_str));
    assert_eq!(header_body["data"].as_array().map(Vec::len), Some(8));
}
