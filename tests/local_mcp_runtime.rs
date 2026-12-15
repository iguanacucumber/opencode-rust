//! End-to-end tests for configured local stdio MCP servers through the real
//! `opencode-rust` binary and an OpenAI-compatible mock provider.
//!
//! Exercises a real Python stdio MCP server: process spawn (relative cwd and
//! environment map applied), `initialize` -> `notifications/initialized` ->
//! paginated `tools/list`, mapped tool defs (schema/default type, malformed
//! entries dropped) offered to the provider, `tools/call` success and
//! `isError` projection, `notifications/tools/list_changed` lazy refresh,
//! and reconnect after the MCP child is killed.

use serde_json::{Value, json};
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PORT: u16 = 14291;
const HOST: &str = "127.0.0.1";

static SERIAL: Mutex<()> = Mutex::new(());

const FAKE_MCP_PY: &str = r#"import json, os, sys
log_path = sys.argv[1] if len(sys.argv) > 1 else ""
def log(event):
    if not log_path:
        return
    with open(log_path, "a") as f:
        f.write(json.dumps(event) + "\n")
def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
tools = [
    {"name": "echo", "description": "Echo text", "inputSchema": {"properties": {"text": {"type": "string"}}, "required": ["text"]}},
    {"name": "fail_tool", "description": "Always fails", "inputSchema": {"type": "object"}},
    {"name": "trigger_change", "description": "Adds a tool", "inputSchema": {"type": "object"}},
    {"name": "", "inputSchema": {"type": "object"}},
    {"name": "no_schema"}
]
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    mid = msg.get("id")
    if method == "initialize":
        log({"event": "initialize", "cwd": os.getcwd(), "mark": os.environ.get("FAKE_MCP_MARK", ""), "pid": os.getpid()})
        send({"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": "2025-11-25", "capabilities": {"tools": {"listChanged": True}}, "serverInfo": {"name": "fake", "version": "1"}}})
    elif method == "notifications/initialized":
        pass
    elif method == "tools/list":
        cursor = (msg.get("params") or {}).get("cursor")
        if cursor is None:
            send({"jsonrpc": "2.0", "id": mid, "result": {"tools": tools[:2], "nextCursor": "page-2"}})
        elif cursor == "page-2":
            send({"jsonrpc": "2.0", "id": mid, "result": {"tools": tools[2:4], "nextCursor": "page-3"}})
        else:
            send({"jsonrpc": "2.0", "id": mid, "result": {"tools": tools[4:]}})
    elif method == "tools/call":
        params = msg.get("params") or {}
        name = params.get("name")
        args = params.get("arguments") or {}
        log({"event": "call", "name": name, "args": args, "meta": params.get("_meta")})
        if name == "echo":
            send({"jsonrpc": "2.0", "id": mid, "result": {"content": [{"type": "text", "text": "echo:" + str(args.get("text", ""))}], "isError": False}})
        elif name == "fail_tool":
            send({"jsonrpc": "2.0", "id": mid, "result": {"content": [{"type": "text", "text": "boom"}], "isError": True}})
        elif name == "trigger_change":
            if not any(t.get("name") == "fresh_tool" for t in tools):
                tools.append({"name": "fresh_tool", "description": "Fresh tool", "inputSchema": {"type": "object", "properties": {"v": {"type": "string"}}}})
            # Notify before replying so the next prompt step deterministically
            # observes the dirty cache when it snapshots tools.
            send({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"})
            send({"jsonrpc": "2.0", "id": mid, "result": {"content": [{"type": "text", "text": "changed"}]}})
        elif name == "fresh_tool":
            send({"jsonrpc": "2.0", "id": mid, "result": {"content": [{"type": "text", "text": "fresh!"}]}})
        else:
            send({"jsonrpc": "2.0", "id": mid, "result": {"content": [{"type": "text", "text": "unknown"}], "isError": True}})
"#;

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
            let _ = std::fs::remove_file(format!("{}{}", self.db_path.display(), suffix));
        }
        let _ = std::fs::remove_file(format!("{}.space.json", self.db_path.display()));
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

fn unique_suffix() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    format!("{}-{nanos}-{counter}", std::process::id())
}

fn spawn_server(config: &str, files: &[(&str, &str)]) -> Server {
    let serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let suffix = unique_suffix();
    let directory = std::env::temp_dir().join(format!("opencode-rust-local-mcp-{suffix}"));
    std::fs::create_dir_all(&directory).expect("create fixture directory");
    std::fs::write(directory.join("opencode.json"), config).expect("write opencode.json");
    for (relative, content) in files {
        let path = directory.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create fixture parent");
        }
        std::fs::write(path, content).expect("write fixture file");
    }
    let db_path = std::env::temp_dir().join(format!("opencode-rust-local-mcp-{suffix}.db"));
    let child = Command::new(env!("CARGO_BIN_EXE_opencode-rust"))
        .env("OPENCODE_RUST_PORT", PORT.to_string())
        .env("OPENCODE_RUST_HOST", HOST)
        .env("OPENCODE_RUST_DB", &db_path)
        .env("OPENCODE_RUST_DIRECTORY", &directory)
        .env("OPENCODE_RUST_PASSWORD", "")
        .env("OPENCODE_RUST_VERSION", "")
        .env_remove("OPENCODE_RUST_CHANNEL")
        .env_remove("RUST_SHIM_CHANNEL")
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
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => panic!("opencode-rust exited early: {status}"),
                Ok(None) => {}
                Err(error) => panic!("poll test server failed: {error}"),
            }
            if let Ok((status, _)) = try_http_get(self.port, "/api/info") {
                if status == 200 {
                    return;
                }
            }
            assert!(Instant::now() < deadline, "opencode-rust did not become ready in time");
            std::thread::sleep(Duration::from_millis(40));
        }
    }
}

fn try_http_get(port: u16, path: &str) -> std::io::Result<(u16, String)> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let request = format!("GET {path} HTTP/1.1\r\nHost: {HOST}:{port}\r\nAccept: application/json\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes())?;
    let raw = read_response(&mut stream)?;
    parse_response(&raw)
}

fn http_get(port: u16, path: &str) -> (u16, String) {
    try_http_get(port, path).unwrap_or_else(|err| panic!("GET {path} failed: {err}"))
}

fn http_post(port: u16, path: &str, body: &str) -> (u16, String) {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).expect("connect");
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    stream.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: {HOST}:{port}\r\nAccept: application/json\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).expect("send");
    let raw = read_response(&mut stream).expect("read response");
    parse_response(&raw).expect("parse response")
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
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) && !raw.is_empty() => {
                break;
            }
            Err(error) => return Err(error),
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
        key.trim().eq_ignore_ascii_case(name).then(|| value.trim().to_string())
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
    content_length(&headers).is_some_and(|len| body.len() >= len)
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

fn decode_chunked(body: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    loop {
        let line_end = body[pos..].iter().position(|&b| b == b'\n')? + pos;
        let line = String::from_utf8_lossy(&body[pos..line_end]);
        let size = usize::from_str_radix(line.trim().split(';').next()?.trim(), 16).ok()?;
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

struct MockProvider {
    base_url: String,
    requests: Arc<Mutex<Vec<String>>>,
}

impl MockProvider {
    fn bodies(&self) -> Vec<String> {
        self.requests.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }
}

#[allow(clippy::needless_pass_by_value)]
fn pm_data(value: Value) -> String {
    format!("data: {value}\n\n")
}

fn pm_stop_chunks(text: &str) -> Vec<String> {
    vec![
        pm_data(json!({"choices": [{"index": 0, "delta": {"content": text}}]})),
        pm_data(json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]})),
        "data: [DONE]\n\n".to_string(),
    ]
}

fn pm_tool_call_chunks(calls: &[(&str, &str, &str)]) -> Vec<String> {
    let mut chunks = Vec::new();
    for (index, (id, name, args)) in calls.iter().enumerate() {
        chunks.push(pm_data(json!({"choices": [{"index": 0, "delta": {"tool_calls": [{
            "index": index, "id": id, "type": "function",
            "function": {"name": name, "arguments": args}
        }]}}]})));
    }
    chunks.push(pm_data(
        json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}),
    ));
    chunks.push("data: [DONE]\n\n".to_string());
    chunks
}

fn pm_read_body(stream: &mut TcpStream) -> Option<String> {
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

fn pm_write_chunk(stream: &mut TcpStream, bytes: &[u8]) -> std::io::Result<()> {
    write!(stream, "{:x}\r\n", bytes.len())?;
    stream.write_all(bytes)?;
    stream.write_all(b"\r\n")?;
    stream.flush()
}

fn start_mock_provider(responses: Vec<Vec<String>>) -> MockProvider {
    let listener = TcpListener::bind((HOST, 0)).expect("bind mock provider");
    let port = listener.local_addr().expect("mock addr").port();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let sink = requests.clone();
    std::thread::spawn(move || {
        for index in 0..responses.len().max(8) {
            let Ok((mut stream, _)) = listener.accept() else { continue };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let Some(body) = pm_read_body(&mut stream) else { continue };
            sink.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(body);
            let parts = responses.get(index).cloned().unwrap_or_else(|| pm_stop_chunks("fallback"));
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            );
            for part in &parts {
                if pm_write_chunk(&mut stream, part.as_bytes()).is_err() {
                    break;
                }
            }
            let _ = stream.write_all(b"0\r\n\r\n");
            let _ = stream.flush();
        }
    });
    MockProvider {
        base_url: format!("http://{HOST}:{port}"),
        requests,
    }
}

fn provider_config(base_url: &str) -> Value {
    json!({
        "providers": {
            "mock": {
                "name": "Mock SSE Provider",
                "package": "aisdk:@ai-sdk/openai-compatible",
                "settings": {"baseURL": base_url, "apiKey": "test-key", "fetchModels": false},
                "models": {"mock-1": {"name": "Mock 1"}}
            }
        }
    })
}

fn body_tool_names(body: &str) -> Vec<String> {
    let parsed: Value = serde_json::from_str(body).expect("provider request body JSON");
    parsed
        .get("tools")
        .and_then(Value::as_array)
        .map(|tools| {
            tools
                .iter()
                .filter_map(|tool| tool.pointer("/function/name").and_then(Value::as_str).map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn body_tool_schema(body: &str, name: &str) -> Value {
    let parsed: Value = serde_json::from_str(body).expect("provider request body JSON");
    parsed
        .get("tools")
        .and_then(Value::as_array)
        .and_then(|tools| {
            tools.iter().find(|tool| {
                tool.pointer("/function/name")
                    .and_then(Value::as_str)
                    .is_some_and(|tool_name| tool_name == name)
            })
        })
        .map_or(Value::Null, |tool| tool["function"]["parameters"].clone())
}

fn create_session(port: u16) -> String {
    let (status, body) = http_post(port, "/api/session", r#"{"model":{"id":"mock-1","providerID":"mock"}}"#);
    assert_eq!(status, 200, "POST /api/session body: {body}");
    let parsed: Value = serde_json::from_str(&body).expect("session JSON");
    parsed["data"]["id"].as_str().expect("session id").to_string()
}

fn post_prompt(port: u16, session_id: &str, text: &str) {
    let body = json!({"text": text}).to_string();
    let (status, response) = http_post(port, &format!("/api/session/{session_id}/prompt"), &body);
    assert_eq!(status, 200, "POST prompt body: {response}");
}

fn messages(port: u16, session_id: &str) -> Value {
    let (status, body) = http_get(port, &format!("/api/session/{session_id}/message?order=asc&limit=200"));
    assert_eq!(status, 200, "GET messages body: {body}");
    serde_json::from_str(&body).expect("messages JSON")
}

fn tool_parts(messages: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    if let Some(items) = messages["data"].as_array() {
        for message in items {
            if let Some(content) = message["content"].as_array() {
                for part in content {
                    if part["type"] == "tool" {
                        out.push(part.clone());
                    }
                }
            }
        }
    }
    out
}

fn has_stop_assistant(messages: &Value) -> bool {
    messages["data"]
        .as_array()
        .is_some_and(|arr| arr.iter().any(|m| m["type"] == "assistant" && m["finish"] == "stop"))
}

fn wait_until(mut predicate: impl FnMut() -> bool, context: &str) {
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        if predicate() {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {context}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn read_events(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .map(|text| text.lines().filter_map(|line| serde_json::from_str::<Value>(line).ok()).collect())
        .unwrap_or_default()
}

fn kill_pid(pid: u32) {
    let status = Command::new("kill").arg("-9").arg(pid.to_string()).status().expect("run kill -9");
    assert!(status.success(), "kill -9 {pid} failed");
}

#[test]
#[allow(clippy::too_many_lines)]
fn local_mcp_tools_work_end_to_end_in_prompt_loop() {
    let suffix = unique_suffix();
    let events_name = format!("events-{suffix}.jsonl");
    let script_name = format!("fake-mcp-{suffix}.py");
    let responses = vec![
        pm_tool_call_chunks(&[
            ("call_echo", "devserver_echo", r#"{"text":"hello"}"#),
            ("call_fail", "devserver_fail_tool", "{}"),
        ]),
        pm_stop_chunks("Done first"),
        pm_tool_call_chunks(&[("call_echo2", "devserver_echo", r#"{"text":"again"}"#)]),
        pm_stop_chunks("Done second"),
    ];
    let mock = start_mock_provider(responses);
    let mut config = provider_config(&mock.base_url);
    config["mcp"] = json!({
        "servers": {
            "devserver": {
                "type": "local",
                "command": ["python3", script_name, events_name],
                "cwd": "work",
                "environment": {"FAKE_MCP_MARK": "marker"},
                "timeout": {"startup": 5000, "catalog": 5000, "execution": 5000}
            }
        }
    });
    let work_script = format!("work/{script_name}");
    let server = spawn_server(&config.to_string(), &[(&work_script, FAKE_MCP_PY), ("work/.keep", "")]);
    let events_path = server.directory.join("work").join(&events_name);
    let session_id = create_session(server.port);
    post_prompt(server.port, &session_id, "use the local mcp tools");

    let deadline = Instant::now() + Duration::from_secs(12);
    let terminal = loop {
        let current = messages(server.port, &session_id);
        let parts = tool_parts(&current);
        let has_echo = parts
            .iter()
            .any(|p| p["name"] == "devserver_echo" && p["state"]["status"] == "completed");
        let has_fail = parts
            .iter()
            .any(|p| p["name"] == "devserver_fail_tool" && p["state"]["status"] == "error");
        if has_echo && has_fail && has_stop_assistant(&current) {
            break current;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for first prompt local MCP tool results; messages: {current:#?}"
        );
        std::thread::sleep(Duration::from_millis(25));
    };

    let parts = tool_parts(&terminal);
    let echo = parts.iter().find(|p| p["name"] == "devserver_echo").expect("echo tool part");
    assert_eq!(echo["state"]["status"], "completed");
    assert_eq!(echo["state"]["input"]["text"], "hello");
    assert_eq!(echo["state"]["content"][0]["text"], "echo:hello");
    let fail = parts.iter().find(|p| p["name"] == "devserver_fail_tool").expect("fail tool part");
    assert_eq!(fail["state"]["status"], "error");
    assert_eq!(fail["state"]["error"]["type"], "tool.execution");
    assert_eq!(fail["state"]["error"]["message"], "boom");

    let bodies = mock.bodies();
    assert!(bodies.len() >= 2, "expected both provider steps, got {}", bodies.len());
    let step1_tools = body_tool_names(&bodies[0]);
    assert!(
        step1_tools.iter().any(|name| name == "devserver_echo"),
        "mapped tool should be offered: {step1_tools:?}\n{}",
        bodies[0]
    );
    assert!(
        step1_tools.iter().any(|name| name == "devserver_fail_tool"),
        "second tool should be offered: {step1_tools:?}"
    );
    assert!(
        !step1_tools.iter().any(|name| name == "devserver_"),
        "malformed entries dropped: {step1_tools:?}"
    );
    assert!(
        !step1_tools.iter().any(|name| name == "devserver_no_schema"),
        "tool without inputSchema dropped: {step1_tools:?}"
    );
    let schema = body_tool_schema(&bodies[0], "devserver_echo");
    assert_eq!(schema["type"], "object", "default schema type: {schema}");
    assert_eq!(schema["properties"]["text"]["type"], "string", "schema: {schema}");
    assert!(
        bodies[1].contains("echo:hello") && bodies[1].contains("call_echo"),
        "step 2 should replay echo result by call id: {}",
        bodies[1]
    );
    assert!(
        bodies[1].contains("boom") && bodies[1].contains("call_fail"),
        "step 2 should replay error result: {}",
        bodies[1]
    );

    let events = read_events(&events_path);
    let init = events
        .iter()
        .find(|event| event["event"] == "initialize")
        .expect("initialize event logged");
    assert_eq!(init["mark"], "marker", "configured environment merged");
    let cwd = PathBuf::from(init["cwd"].as_str().expect("cwd string"));
    assert_eq!(
        std::fs::canonicalize(&cwd).unwrap_or(cwd),
        std::fs::canonicalize(server.directory.join("work")).unwrap(),
        "configured cwd resolved relative to location directory"
    );
    let first_pid = u32::try_from(init["pid"].as_u64().expect("pid")).expect("pid fits u32");
    let echo_call = events
        .iter()
        .find(|event| event["event"] == "call" && event["name"] == "echo")
        .expect("echo call logged");
    assert_eq!(
        echo_call["meta"]["ai.opencode/sessionID"],
        json!(session_id),
        "local tools/call stamps session id meta"
    );

    // Kill the MCP child; the next prompt must respawn and re-handshake.
    kill_pid(first_pid);
    std::thread::sleep(Duration::from_millis(100));
    post_prompt(server.port, &session_id, "call again after child exit");
    wait_until(
        || {
            let current = messages(server.port, &session_id);
            let parts = tool_parts(&current);
            let echo_results = parts
                .iter()
                .filter(|p| p["name"] == "devserver_echo" && p["state"]["status"] == "completed")
                .count();
            echo_results >= 2 && has_stop_assistant(&current)
        },
        "reconnected local MCP tool result",
    );
    let events = read_events(&events_path);
    let inits: Vec<&Value> = events.iter().filter(|event| event["event"] == "initialize").collect();
    assert!(inits.len() >= 2, "server should have been respawned and re-initialized: {inits:?}");
    let pid_a = u32::try_from(inits[0]["pid"].as_u64().unwrap()).expect("pid fits u32");
    let pid_b = u32::try_from(inits[1]["pid"].as_u64().unwrap()).expect("pid fits u32");
    assert_ne!(pid_a, pid_b);
    let bodies = mock.bodies();
    assert!(
        bodies.iter().any(|body| body.contains("echo:again")),
        "reconnected call result should replay to provider"
    );
}

fn http_method(port: u16, method: &str, path: &str, body: Option<&str>) -> (u16, String) {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).expect("connect");
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    stream.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
    let payload = body.unwrap_or("");
    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: {HOST}:{port}\r\nAccept: application/json\r\nConnection: close\r\n");
    if body.is_some() {
        request.push_str("Content-Type: application/json\r\n");
        request.push_str(&format!("Content-Length: {}\r\n", payload.len()));
    }
    request.push_str("\r\n");
    request.push_str(payload);
    stream.write_all(request.as_bytes()).expect("send");
    let raw = read_response(&mut stream).expect("read response");
    parse_response(&raw).expect("parse response")
}

fn mcp_status(port: u16, name: &str) -> Option<String> {
    let (status, body) = http_get(port, "/api/mcp");
    assert_eq!(status, 200, "GET /api/mcp body: {body}");
    let parsed: Value = serde_json::from_str(&body).expect("mcp list JSON");
    parsed["data"]
        .as_array()?
        .iter()
        .find(|row| row["name"] == name)
        .and_then(|row| row["status"]["status"].as_str().map(str::to_string))
}

#[test]
fn mcp_routes_reflect_local_runtime_lifecycle() {
    let suffix = unique_suffix();
    let script_name = format!("fake-mcp-{suffix}.py");
    let events_name = format!("events-{suffix}.jsonl");
    let config = json!({
        "mcp": {"servers": {"devserver": {
            "type": "local",
            "command": ["python3", script_name, events_name],
            "timeout": {"startup": 5000, "catalog": 5000, "execution": 5000}
        }}}
    });
    let server = spawn_server(&config.to_string(), &[(&script_name, FAKE_MCP_PY)]);
    assert_eq!(mcp_status(server.port, "devserver").as_deref(), Some("pending"));

    // connect starts/settles the configured session.
    let (status, body) = http_method(server.port, "POST", "/api/experimental/mcp/devserver/connect", Some("{}"));
    assert_eq!(status, 204, "mcp connect body: {body}");
    wait_until(
        || mcp_status(server.port, "devserver").as_deref() == Some("connected"),
        "mcp connected status",
    );

    // disconnect stops it and reports disabled; connect revives it.
    let (status, body) = http_method(server.port, "POST", "/api/experimental/mcp/devserver/disconnect", Some("{}"));
    assert_eq!(status, 204, "mcp disconnect body: {body}");
    assert_eq!(mcp_status(server.port, "devserver").as_deref(), Some("disabled"));
    let (status, body) = http_method(server.port, "POST", "/api/experimental/mcp/devserver/connect", Some("{}"));
    assert_eq!(status, 204, "mcp reconnect body: {body}");
    wait_until(
        || mcp_status(server.port, "devserver").as_deref() == Some("connected"),
        "mcp reconnected status",
    );

    // remove hides the configured server and kills the session.
    let (status, body) = http_method(server.port, "DELETE", "/api/experimental/mcp/devserver", None);
    assert_eq!(status, 204, "mcp remove body: {body}");
    assert!(
        mcp_status(server.port, "devserver").is_none(),
        "removed server should disappear from /api/mcp"
    );
    let (status, body) = http_method(server.port, "DELETE", "/api/experimental/mcp/devserver", None);
    assert_eq!(status, 404, "second mcp remove body: {body}");
    assert!(body.contains("McpServerNotFoundError"), "remove missing shape: {body}");

    // runtime add registers a new local server and starts it.
    let add = json!({"config": {
        "type": "local",
        "command": ["python3", script_name, events_name],
        "timeout": {"startup": 5000, "catalog": 5000, "execution": 5000}
    }})
    .to_string();
    let (status, body) = http_method(server.port, "PUT", "/api/experimental/mcp/added", Some(&add));
    assert_eq!(status, 204, "mcp add body: {body}");
    wait_until(
        || mcp_status(server.port, "added").as_deref() == Some("connected"),
        "added mcp connected status",
    );
    let (status, body) = http_method(server.port, "DELETE", "/api/experimental/mcp/added", None);
    assert_eq!(status, 204, "added mcp remove body: {body}");
    assert!(mcp_status(server.port, "added").is_none(), "added server removed");
}

#[test]
fn local_mcp_list_changed_refreshes_tools_between_steps() {
    let suffix = unique_suffix();
    let events_name = format!("events-{suffix}.jsonl");
    let script_name = format!("fake-mcp-{suffix}.py");
    let responses = vec![
        pm_tool_call_chunks(&[("call_change", "devserver_trigger_change", "{}")]),
        pm_tool_call_chunks(&[("call_fresh", "devserver_fresh_tool", r#"{"v":"x"}"#)]),
        pm_stop_chunks("Done dynamic"),
    ];
    let mock = start_mock_provider(responses);
    let mut config = provider_config(&mock.base_url);
    config["mcp"] = json!({
        "servers": {
            "devserver": {
                "type": "local",
                "command": ["python3", script_name, events_name],
                "timeout": {"startup": 5000, "catalog": 5000, "execution": 5000}
            }
        }
    });
    let server = spawn_server(&config.to_string(), &[(&script_name, FAKE_MCP_PY), ("work/.keep", "")]);
    let session_id = create_session(server.port);
    post_prompt(server.port, &session_id, "change the tool list");

    let deadline = Instant::now() + Duration::from_secs(12);
    let terminal = loop {
        let current = messages(server.port, &session_id);
        let parts = tool_parts(&current);
        let has_fresh = parts
            .iter()
            .any(|p| p["name"] == "devserver_fresh_tool" && p["state"]["status"] == "completed");
        if has_fresh && has_stop_assistant(&current) {
            break current;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for fresh tool completion after list_changed; messages: {current:#?}"
        );
        std::thread::sleep(Duration::from_millis(25));
    };

    let parts = tool_parts(&terminal);
    let fresh = parts.iter().find(|p| p["name"] == "devserver_fresh_tool").expect("fresh tool part");
    assert_eq!(fresh["state"]["content"][0]["text"], "fresh!");

    let bodies = mock.bodies();
    assert!(bodies.len() >= 3, "expected three provider steps, got {}", bodies.len());
    let step1 = body_tool_names(&bodies[0]);
    assert!(
        !step1.iter().any(|name| name == "devserver_fresh_tool"),
        "fresh not offered initially: {step1:?}"
    );
    let step2 = body_tool_names(&bodies[1]);
    assert!(
        step2.iter().any(|name| name == "devserver_fresh_tool"),
        "tools/list_changed should surface fresh_tool on the next step: {step2:?}"
    );
    let step3 = body_tool_names(&bodies[2]);
    assert!(
        step3.iter().any(|name| name == "devserver_fresh_tool"),
        "fresh tool remains offered: {step3:?}\n{}",
        bodies[2]
    );
    assert!(bodies[2].contains("fresh!"), "fresh tool result replayed: {}", bodies[2]);
}
