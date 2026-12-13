//! Managed-policy permission enforcement in the prompt loop (mock provider + HTTP).
//!
//! Upstream sources: `packages/core/src/managed-policy.ts`
//! (`toolPolicy`/`saveDenied`), `packages/core/src/permission.ts`
//! (`evaluateInput`, `BlockedError`, unattended ask denial), and
//! `packages/core/src/session/model-request.ts` (blocked calls settle as
//! model-facing tool errors and never execute).
//!
//! Each test runs the real binary against a local OpenAI-compatible SSE
//! mock. The project config carries `policies` rules; the mock issues tool
//! calls and the assertions cover: `tool.use` deny -> `permission.rejected`
//! tool part error, no execution (selective per resource); and
//! `experimental.tool.auto` deny -> ask semantics (call blocked, error part
//! with the unattended-approval message, `permission.asked` on the event
//! stream, and `experimental.permission.save` deny stripping the asked
//! request's `save` candidates so no approval can persist).

use serde_json::{Value, json};
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PORT: u16 = 14224;
const HOST: &str = "127.0.0.1";

static SERIAL: Mutex<()> = Mutex::new(());

// ---- opencode-rust server fixture -----------------------------------------

struct Server {
    child: Child,
    port: u16,
    directory: PathBuf,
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
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

fn unique_suffix() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("{}-{nanos}-{counter}", std::process::id())
}

fn start_server(mock_base_url: &str, policies: Value) -> Server {
    let serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let suffix = unique_suffix();
    let directory = std::env::temp_dir().join(format!("opencode-rust-permissions-{suffix}"));
    std::fs::create_dir_all(&directory).expect("create test directory");
    let config = json!({
        "providers": {
            "mock": {
                "name": "Mock SSE Provider",
                "package": "aisdk:@ai-sdk/openai-compatible",
                "settings": {
                    "baseURL": mock_base_url,
                    "apiKey": "test-key",
                    "fetchModels": false
                },
                "models": {"mock-1": {"name": "Mock 1"}}
            }
        },
        "policies": policies,
    });
    std::fs::write(directory.join("opencode.json"), config.to_string()).expect("write opencode.json");
    let db_path = std::env::temp_dir().join(format!("opencode-rust-permissions-{suffix}.db"));
    // Isolate managed policy from any developer global/system config: point
    // both at absent directories inside the scratch area (absent system dir
    // contributes nothing; absent global files contribute nothing).
    let empty_global = directory.join("no-global-config");
    let empty_system = directory.join("no-system-config");
    let child = Command::new(env!("CARGO_BIN_EXE_opencode-rust"))
        .env("OPENCODE_RUST_PORT", PORT.to_string())
        .env("OPENCODE_RUST_HOST", HOST)
        .env("OPENCODE_RUST_DB", &db_path)
        .env("OPENCODE_RUST_DIRECTORY", &directory)
        .env("OPENCODE_RUST_GLOBAL_CONFIG_DIR", &empty_global)
        .env("OPENCODE_RUST_SYSTEM_CONFIG_DIR", &empty_system)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn opencode-rust");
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
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => panic!("opencode-rust exited early with {status}"),
                Ok(None) => {}
                Err(err) => panic!("failed to poll child: {err}"),
            }
            if let Ok((status, _)) = try_http_request("GET", self.port, "/api/info", None) {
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

fn http_request(method: &str, port: u16, path: &str, body: Option<&str>) -> (u16, String) {
    try_http_request(method, port, path, body).unwrap_or_else(|err| panic!("{method} {path} failed: {err}"))
}

fn try_http_request(method: &str, port: u16, path: &str, body: Option<&str>) -> std::io::Result<(u16, String)> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
    stream.set_read_timeout(Some(Duration::from_secs(15)))?;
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
    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) && !raw.is_empty() => break,
            Err(err) => return Err(err),
        }
        if response_complete(&raw) {
            break;
        }
    }
    parse_response(&raw)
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
        key.trim().eq_ignore_ascii_case(name).then(|| value.trim().to_string())
    })
}

fn response_complete(raw: &[u8]) -> bool {
    let Some((header_end, sep_len)) = find_header_end(raw) else {
        return false;
    };
    let headers = String::from_utf8_lossy(&raw[..header_end]);
    let body = &raw[header_end + sep_len..];
    if header_value(&headers, "transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked")) {
        return decode_chunked(body).is_some();
    }
    match header_value(&headers, "content-length").and_then(|v| v.parse::<usize>().ok()) {
        Some(len) => body.len() >= len,
        None => false,
    }
}

fn decode_chunked(mut body: &[u8]) -> Option<Vec<u8>> {
    loop {
        let line_end = body.windows(2).position(|w| w == b"\r\n")?;
        let size = usize::from_str_radix(String::from_utf8_lossy(&body[..line_end]).split(';').next()?.trim(), 16).ok()?;
        body = &body[line_end + 2..];
        if size == 0 {
            return Some(Vec::new());
        }
        if body.len() < size + 2 {
            return None;
        }
        body = &body[size + 2..];
    }
}

fn parse_response(raw: &[u8]) -> std::io::Result<(u16, String)> {
    let invalid = || std::io::Error::new(ErrorKind::InvalidData, "malformed HTTP response");
    let (header_end, sep_len) = find_header_end(raw).ok_or_else(invalid)?;
    let headers = String::from_utf8_lossy(&raw[..header_end]).into_owned();
    let status = headers
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|token| token.parse().ok())
        .ok_or_else(invalid)?;
    let body = &raw[header_end + sep_len..];
    let decoded = if header_value(&headers, "transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked")) {
        concat_chunked(body)
    } else if let Some(len) = header_value(&headers, "content-length").and_then(|v| v.parse::<usize>().ok()) {
        body[..body.len().min(len)].to_vec()
    } else {
        body.to_vec()
    };
    Ok((status, String::from_utf8_lossy(&decoded).into_owned()))
}

fn concat_chunked(mut body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let Some(line_end) = body.windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let Ok(size) = usize::from_str_radix(
            String::from_utf8_lossy(&body[..line_end]).split(';').next().unwrap_or("").trim(),
            16,
        ) else {
            break;
        };
        body = &body[line_end + 2..];
        if size == 0 || body.len() < size {
            break;
        }
        out.extend_from_slice(&body[..size]);
        body = &body[size..];
        if body.starts_with(b"\r\n") {
            body = &body[2..];
        }
    }
    out
}

fn create_session(server: &Server) -> String {
    let body = json!({"model": {"id": "mock-1", "providerID": "mock"}}).to_string();
    let (status, response) = http_request("POST", server.port, "/api/session", Some(&body));
    assert_eq!(status, 200, "POST /api/session body: {response}");
    let value: Value = serde_json::from_str(&response).expect("session response JSON");
    value["data"]["id"].as_str().expect("session id").to_string()
}

fn messages(server: &Server, session_id: &str) -> Vec<Value> {
    let (status, body) = http_request(
        "GET",
        server.port,
        &format!("/api/session/{session_id}/message?order=asc&limit=200"),
        None,
    );
    assert_eq!(status, 200, "GET messages body: {body}");
    let value: Value = serde_json::from_str(&body).expect("messages response JSON");
    value["data"].as_array().cloned().unwrap_or_default()
}

fn wait_for_finish(server: &Server, session_id: &str, label: &str) -> Vec<Value> {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let current = messages(server, session_id);
        let done = current.iter().filter(|m| m["type"] == "assistant").any(|m| m["finish"] == "stop");
        if done {
            return current;
        }
        if Instant::now() >= deadline {
            panic!("{label}: timed out waiting for final assistant; last: {current:#?}");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn tool_parts(message: &Value) -> Vec<&Value> {
    message["content"]
        .as_array()
        .expect("assistant content")
        .iter()
        .filter(|part| part["type"] == "tool")
        .collect()
}

/// Subscribe to the SSE event stream filtered to permission asks and
/// accumulate frames until `stop` is set.
fn capture_permission_events(port: u16) -> (Arc<Mutex<String>>, Arc<AtomicBool>) {
    let buffer = Arc::new(Mutex::new(String::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let (sink, halt) = (buffer.clone(), stop.clone());
    std::thread::spawn(move || {
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_secs(2)) else {
            return;
        };
        let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
        let request = format!("GET /api/event?types=permission.asked HTTP/1.1\r\nHost: {HOST}:{port}\r\nAccept: text/event-stream\r\n\r\n");
        if stream.write_all(request.as_bytes()).is_err() {
            return;
        }
        let mut buf = [0u8; 4096];
        while !halt.load(Ordering::SeqCst) {
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    sink.lock()
                        .unwrap_or_else(|err| err.into_inner())
                        .push_str(&String::from_utf8_lossy(&buf[..n]));
                }
                Err(_) => {}
            }
        }
    });
    (buffer, stop)
}

// ---- mock OpenAI-compatible SSE provider ----------------------------------

fn start_mock_provider(responses: Vec<Vec<String>>) -> String {
    let listener = TcpListener::bind((HOST, 0)).expect("bind mock provider");
    let port = listener.local_addr().expect("mock address").port();
    std::thread::spawn(move || {
        for index in 0..responses.len().max(8) {
            let Ok((mut stream, _)) = listener.accept() else { continue };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let Some(body) = read_mock_request(&mut stream) else {
                continue;
            };
            let _ = body;
            let events = responses.get(index).cloned().unwrap_or_else(|| stop_response("fallback"));
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            );
            for event in &events {
                if write_http_chunk(&mut stream, event.as_bytes()).is_err() {
                    break;
                }
            }
            let _ = stream.write_all(b"0\r\n\r\n");
        }
    });
    format!("http://{HOST}:{port}")
}

fn read_mock_request(stream: &mut TcpStream) -> Option<String> {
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
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap_or(0);
            }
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

fn write_http_chunk(stream: &mut TcpStream, bytes: &[u8]) -> std::io::Result<()> {
    write!(stream, "{:x}\r\n", bytes.len())?;
    stream.write_all(bytes)?;
    stream.write_all(b"\r\n")?;
    stream.flush()
}

fn data(value: Value) -> String {
    format!("data: {value}\n\n")
}

fn stop_response(text: &str) -> Vec<String> {
    vec![
        data(json!({"choices": [{"index": 0, "delta": {"content": text}}]})),
        data(json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]})),
        "data: [DONE]\n\n".to_string(),
    ]
}

fn tool_call_response(calls: &[(&str, &str, Value)]) -> Vec<String> {
    let deltas: Vec<Value> = calls
        .iter()
        .enumerate()
        .map(|(index, (id, name, arguments))| {
            json!({"index": index, "id": id, "type": "function",
                   "function": {"name": name, "arguments": arguments.to_string()}})
        })
        .collect();
    vec![
        data(json!({"choices": [{"index": 0, "delta": {"tool_calls": deltas}}]})),
        data(json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]})),
        "data: [DONE]\n\n".to_string(),
    ]
}

// ---- tests ----------------------------------------------------------------

/// `tool.use` deny: the denied call settles as a `permission.rejected`
/// tool part error and never executes, while a sibling call whose resource
/// the rule does not match still executes.
#[test]
fn tool_use_deny_blocks_only_matching_resource_and_never_executes() {
    let first = tool_call_response(&[
        ("call_denied", "write", json!({"filePath": "denied.txt", "content": "no\n"})),
        ("call_allowed", "write", json!({"filePath": "allowed.txt", "content": "yes\n"})),
    ]);
    let mock = start_mock_provider(vec![first, stop_response("Done")]);
    let server = start_server(
        &mock,
        json!([{"action": "tool.use", "resource": "edit:denied.txt", "effect": "deny"}]),
    );
    let session_id = create_session(&server);

    let (status, body) = http_request(
        "POST",
        server.port,
        &format!("/api/session/{session_id}/prompt"),
        Some(&json!({"text": "go"}).to_string()),
    );
    assert_eq!(status, 200, "prompt body: {body}");

    let messages = wait_for_finish(&server, &session_id, "tool.use deny");
    let first_assistant = messages
        .iter()
        .find(|m| m["type"] == "assistant" && m["finish"] == "tool-calls")
        .expect("tool-call step");
    let parts = tool_parts(first_assistant);
    assert_eq!(parts.len(), 2, "{first_assistant:#?}");

    let denied = parts.iter().find(|p| p["id"] == "call_denied").expect("denied part");
    assert_eq!(denied["state"]["status"], "error", "{denied:#?}");
    assert_eq!(denied["state"]["error"]["type"], "permission.rejected");
    let message = denied["state"]["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains("Blocked by configuration policy"), "message: {message}");
    assert!(message.contains("tool.use denies edit:denied.txt"), "message: {message}");
    assert!(
        !server.directory.join("denied.txt").exists(),
        "tool.use-denied call must never execute"
    );

    let allowed = parts.iter().find(|p| p["id"] == "call_allowed").expect("allowed part");
    assert_eq!(allowed["state"]["status"], "completed", "{allowed:#?}");
    assert_eq!(
        std::fs::read_to_string(server.directory.join("allowed.txt")).expect("allowed.txt written"),
        "yes\n"
    );
}

/// `experimental.tool.auto` deny: the call is blocked (never executed), the
/// tool part carries upstream's unattended-ask denial, a
/// `permission.asked` event is published, and a simultaneous
/// `experimental.permission.save` deny strips the asked request's `save`
/// candidates so no approval can be persisted for it.
#[test]
fn tool_auto_deny_asks_blocks_and_save_deny_strips_save_candidates() {
    let first = tool_call_response(&[("call_ask", "write", json!({"filePath": "ask.txt", "content": "no\n"}))]);
    let mock = start_mock_provider(vec![first, stop_response("Done")]);
    let server = start_server(
        &mock,
        json!([
            {"action": "experimental.tool.auto", "resource": "edit:ask.txt", "effect": "deny"},
            {"action": "experimental.permission.save", "resource": "edit:ask.txt", "effect": "deny"},
        ]),
    );
    let (events, halt) = capture_permission_events(server.port);
    let session_id = create_session(&server);

    let (status, body) = http_request(
        "POST",
        server.port,
        &format!("/api/session/{session_id}/prompt"),
        Some(&json!({"text": "go"}).to_string()),
    );
    assert_eq!(status, 200, "prompt body: {body}");

    let messages = wait_for_finish(&server, &session_id, "tool.auto ask");
    let first_assistant = messages
        .iter()
        .find(|m| m["type"] == "assistant" && m["finish"] == "tool-calls")
        .expect("tool-call step");
    let parts = tool_parts(first_assistant);
    assert_eq!(parts.len(), 1, "{first_assistant:#?}");
    let part = parts[0];
    assert_eq!(part["state"]["status"], "error", "{part:#?}");
    assert_eq!(part["state"]["error"]["type"], "permission.rejected");
    assert_eq!(
        part["state"]["error"]["message"],
        "Permission edit needs approval, and nobody is present to give it"
    );
    assert!(!server.directory.join("ask.txt").exists(), "auto-denied call must never execute");

    // The ask was published on the event stream with save candidates stripped.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let seen = events.lock().unwrap_or_else(|err| err.into_inner()).clone();
        if seen.contains("permission.asked") {
            assert!(seen.contains("\"action\":\"edit\""), "asked action in event: {seen}");
            assert!(seen.contains("ask.txt"), "asked resources in event: {seen}");
            assert!(seen.contains("\"save\":[]"), "saveDenied must strip save candidates: {seen}");
            break;
        }
        assert!(Instant::now() < deadline, "no permission.asked event received; seen: {seen}");
        std::thread::sleep(Duration::from_millis(25));
    }
    halt.store(true, Ordering::SeqCst);
}

/// `tool.use` deny outranks `experimental.tool.auto` deny for shell calls
/// (upstream `toolPolicy` order), and broad `shell:*` patterns match the
/// whole-command resource.
#[test]
fn tool_use_shell_deny_outranks_auto_and_blocks_command() {
    let first = tool_call_response(&[("call_sh", "bash", json!({"command": "echo should-not-run"}))]);
    let mock = start_mock_provider(vec![first, stop_response("Done")]);
    let server = start_server(
        &mock,
        json!([
            {"action": "experimental.tool.auto", "resource": "shell:*", "effect": "deny"},
            {"action": "tool.use", "resource": "shell:echo *", "effect": "deny"},
        ]),
    );
    let session_id = create_session(&server);
    let marker = server.directory.join("marker.txt");

    let (status, body) = http_request(
        "POST",
        server.port,
        &format!("/api/session/{session_id}/prompt"),
        Some(&json!({"text": "go"}).to_string()),
    );
    assert_eq!(status, 200, "prompt body: {body}");

    let messages = wait_for_finish(&server, &session_id, "shell deny");
    let first_assistant = messages
        .iter()
        .find(|m| m["type"] == "assistant" && m["finish"] == "tool-calls")
        .expect("tool-call step");
    let parts = tool_parts(first_assistant);
    assert_eq!(parts.len(), 1, "{first_assistant:#?}");
    assert_eq!(parts[0]["state"]["status"], "error", "{:#?}", parts[0]);
    assert_eq!(parts[0]["state"]["error"]["type"], "permission.rejected");
    let message = parts[0]["state"]["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains("tool.use denies shell:echo should-not-run"), "message: {message}");
    assert!(!marker.exists(), "denied shell command must never execute");
}
