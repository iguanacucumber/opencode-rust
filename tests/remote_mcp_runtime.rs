//! End-to-end tests for configured remote Streamable HTTP MCP servers
//! through the real `opencode-rust` binary and an OpenAI-compatible mock
//! provider.
//!
//! A local mock MCP HTTP server speaks JSON-RPC over Streamable HTTP with
//! JSON and SSE responses, session ids, paginated `tools/list`, and failure
//! injection for HTTP auth/timeout/session expiry. Exercises config parsing,
//! prompt-loop tool mapping, JSON-RPC/isError projection, `tools/list_changed`
//! over SSE, reconnect after session expiry, and `/api/mcp` lifecycle routes.

use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PORT: u16 = 14292;
const HOST: &str = "127.0.0.1";

static SERIAL: Mutex<()> = Mutex::new(());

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
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

fn unique_suffix() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    format!("{}-{nanos}-{counter}", std::process::id())
}

fn spawn_server(config: &str) -> Server {
    let serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let suffix = unique_suffix();
    let directory = std::env::temp_dir().join(format!("opencode-rust-remote-mcp-{suffix}"));
    std::fs::create_dir_all(&directory).expect("create fixture directory");
    std::fs::write(directory.join("opencode.json"), config).expect("write opencode.json");
    let db_path = std::env::temp_dir().join(format!("opencode-rust-remote-mcp-{suffix}.db"));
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

fn http_request(port: u16, method: &str, path: &str, body: Option<&str>) -> (u16, String) {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).expect("connect");
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    stream.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
    let body = body.unwrap_or("");
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {HOST}:{port}\r\nAccept: application/json\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).expect("send");
    let raw = read_response(&mut stream).expect("read response");
    parse_response(&raw).expect("parse response")
}

fn http_post(port: u16, path: &str, body: &str) -> (u16, String) {
    http_request(port, "POST", path, Some(body))
}

fn http_put(port: u16, path: &str, body: &str) -> (u16, String) {
    http_request(port, "PUT", path, Some(body))
}

fn http_delete(port: u16, path: &str) -> (u16, String) {
    http_request(port, "DELETE", path, None)
}

fn mcp_statuses(port: u16) -> Vec<Value> {
    let (status, body) = http_get(port, "/api/mcp");
    assert_eq!(status, 200, "GET /api/mcp: {body}");
    let parsed: Value = serde_json::from_str(&body).expect("mcp statuses JSON");
    parsed["data"].as_array().cloned().unwrap_or_default()
}

fn status_row(port: u16, name: &str) -> Option<Value> {
    mcp_statuses(port)
        .into_iter()
        .find(|row| row.get("name").and_then(Value::as_str) == Some(name))
}

fn wait_status(port: u16, name: &str, expected: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Some(row) = status_row(port, name) {
            if row["status"]["status"] == expected {
                return row;
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {name} status {expected}: {:?}",
            mcp_statuses(port)
        );
        std::thread::sleep(Duration::from_millis(30));
    }
}

// ---- Mock remote MCP HTTP server ------------------------------------------

#[derive(Clone, Debug)]
struct RecordedRequest {
    path: String,
    headers: BTreeMap<String, String>,
    body: Value,
}

struct MockState {
    sessionful: bool,
    session_seq: usize,
    current_session: Option<String>,
    expire_next_status: Option<u16>,
    expire_next_plain: bool,
    auth_fail_status: Option<u16>,
    required_auth: Option<String>,
    token_forms: Vec<String>,
    token_reject: bool,
    token_reject_code: bool,
    token_scope_refuse: bool,
    drop_next: bool,
    init_delay_ms: u64,
    sse_calls: bool,
    sse_list: bool,
    sse_content: bool,
    capabilities: Value,
    resources: Vec<Value>,
    resource_templates: Vec<Value>,
    prompts: Vec<Value>,
    read_delay_ms: u64,
    tools: Vec<Value>,
    init_count: usize,
    list_count: usize,
    call_count: usize,
    requests: Vec<RecordedRequest>,
}

impl MockState {
    fn new() -> Self {
        Self {
            sessionful: true,
            session_seq: 0,
            current_session: None,
            expire_next_status: None,
            expire_next_plain: true,
            auth_fail_status: None,
            required_auth: None,
            token_forms: Vec::new(),
            token_reject: false,
            token_reject_code: false,
            token_scope_refuse: false,
            drop_next: false,
            init_delay_ms: 0,
            sse_calls: true,
            sse_list: false,
            sse_content: false,
            capabilities: json!({"tools": {"listChanged": true}}),
            resources: Vec::new(),
            resource_templates: Vec::new(),
            prompts: Vec::new(),
            read_delay_ms: 0,
            tools: vec![
                json!({"name": "echo", "description": "Remote echo", "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}}),
                json!({"name": "fail_tool", "description": "Always fails", "inputSchema": {"type": "object"}}),
                json!({"name": "json_error_tool", "description": "JSON-RPC error", "inputSchema": {"type": "object"}}),
                json!({"name": "trigger_change", "description": "Adds a tool", "inputSchema": {"type": "object"}}),
                json!({"name": "", "inputSchema": {"type": "object"}}),
            ],
            init_count: 0,
            list_count: 0,
            call_count: 0,
            requests: Vec::new(),
        }
    }
}

struct MockRemote {
    url: String,
    addr: SocketAddr,
    state: Arc<Mutex<MockState>>,
    stop: Arc<AtomicBool>,
    accept: Option<JoinHandle<()>>,
}

impl Drop for MockRemote {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(100));
        if let Some(handle) = self.accept.take() {
            let _ = handle.join();
        }
    }
}

impl MockRemote {
    fn start(config: impl FnOnce(&mut MockState)) -> Self {
        let listener = TcpListener::bind((HOST, 0)).expect("bind mock remote MCP");
        listener.set_nonblocking(true).expect("nonblocking listener");
        let addr = listener.local_addr().expect("mock remote addr");
        let url = format!("http://{addr}/mcp");
        let mut state = MockState::new();
        config(&mut state);
        let state = Arc::new(Mutex::new(state));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_state = Arc::clone(&state);
        let thread_stop = Arc::clone(&stop);
        let accept = std::thread::spawn(move || {
            while !thread_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let state = Arc::clone(&thread_state);
                        std::thread::spawn(move || handle_mock_connection(stream, state));
                    }
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            url,
            addr,
            state,
            stop,
            accept: Some(accept),
        }
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .requests
            .clone()
    }

    fn expire_next(&self, status: u16, plain: bool) {
        let mut state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        state.expire_next_status = Some(status);
        state.expire_next_plain = plain;
    }

    fn init_count(&self) -> usize {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).init_count
    }

    fn token_forms(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .token_forms
            .clone()
    }

    fn origin(&self) -> String {
        let url = reqwest::Url::parse(&self.url).expect("mock url");
        url.origin().ascii_serialization()
    }
}

fn read_http_request(stream: &mut TcpStream) -> Option<(String, String, BTreeMap<String, String>, Vec<u8>)> {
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
    let mut lines = head.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let length: usize = headers.get("content-length").and_then(|value| value.parse().ok()).unwrap_or(0);
    let mut body = raw[header_end..].to_vec();
    while body.len() < length {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => body.extend_from_slice(&buf[..n]),
        }
    }
    body.truncate(length);
    Some((method, path, headers, body))
}

fn write_http_response(stream: &mut TcpStream, status: u16, reason: &str, content_type: &str, extra_headers: &[(&str, &str)], body: &[u8]) {
    let mut response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (name, value) in extra_headers {
        response.push_str(&format!("{name}: {value}\r\n"));
    }
    response.push_str("\r\n");
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

fn write_sse_response(stream: &mut TcpStream, extra_headers: &[(&str, &str)], frames: &[String]) {
    let mut head = String::from("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n");
    for (name, value) in extra_headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    for frame in frames {
        if stream.write_all(frame.as_bytes()).is_err() {
            return;
        }
    }
    let _ = stream.flush();
}

fn sse_data(value: &Value) -> String {
    format!("data: {value}\n\n")
}

fn rpc_result(id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn rpc_error(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn handle_mock_connection(mut stream: TcpStream, state: Arc<Mutex<MockState>>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let Some((method, path, headers, body_bytes)) = read_http_request(&mut stream) else {
        return;
    };
    if path == "/.well-known/oauth-authorization-server" {
        let host = headers.get("host").cloned().unwrap_or_else(|| "127.0.0.1".to_string());
        let origin = format!("http://{host}");
        let metadata = json!({
            "issuer": origin,
            "authorization_endpoint": format!("{origin}/authorize"),
            "token_endpoint": format!("{origin}/token"),
            "registration_endpoint": format!("{origin}/register"),
            "response_types_supported": ["code"]
        });
        write_http_response(&mut stream, 200, "OK", "application/json", &[], metadata.to_string().as_bytes());
        return;
    }
    if path == "/token" {
        let form = String::from_utf8_lossy(&body_bytes).into_owned();
        let (reject, reject_code, scope_refuse) = {
            let mut state = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            state.token_forms.push(form.clone());
            (state.token_reject, state.token_reject_code, state.token_scope_refuse)
        };
        if scope_refuse && form.contains("scope=") {
            write_http_response(
                &mut stream,
                400,
                "Bad Request",
                "application/json",
                &[],
                br#"{"error":"invalid_scope","error_description":"scope must be omitted"}"#,
            );
        } else if reject {
            write_http_response(
                &mut stream,
                400,
                "Bad Request",
                "application/json",
                &[],
                br#"{"error":"invalid_grant","error_description":"refresh token revoked"}"#,
            );
        } else if reject_code {
            write_http_response(
                &mut stream,
                400,
                "Bad Request",
                "application/json",
                &[],
                br#"{"code":"invalid_grant","description":"The specified refresh token is no longer valid."}"#,
            );
        } else {
            let tokens = json!({
                "access_token": "a2",
                "token_type": "Bearer",
                "refresh_token": "r2",
                "expires_in": 3600
            });
            write_http_response(&mut stream, 200, "OK", "application/json", &[], tokens.to_string().as_bytes());
        }
        return;
    }
    let body: Value = serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
    let rpc_method = body.get("method").and_then(Value::as_str).unwrap_or("").to_string();
    let rpc_id = body.get("id").cloned().unwrap_or(Value::Null);
    let params = body.get("params").cloned().unwrap_or(json!({}));
    let session_header = headers.get("mcp-session-id").cloned();
    {
        let mut state = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = method;
        state.requests.push(RecordedRequest {
            path,
            headers: headers.clone(),
            body: body.clone(),
        });
        if state.drop_next {
            state.drop_next = false;
            return;
        }
        if let Some(required) = state.required_auth.clone() {
            if headers.get("authorization").map(String::as_str) != Some(required.as_str()) {
                drop(state);
                write_http_response(
                    &mut stream,
                    401,
                    "Unauthorized",
                    "application/json",
                    &[("WWW-Authenticate", "Bearer")],
                    br#"{"error":"invalid_token"}"#,
                );
                return;
            }
        }
        if let Some(status) = state.auth_fail_status {
            drop(state);
            let reason = if status == 403 { "Forbidden" } else { "Unauthorized" };
            write_http_response(&mut stream, status, reason, "text/plain", &[], b"denied");
            return;
        }
        if rpc_method == "initialize" {
            state.init_count += 1;
            let delay = state.init_delay_ms;
            let session = if state.sessionful {
                state.session_seq += 1;
                let session = format!("sess-{}", state.session_seq);
                state.current_session = Some(session.clone());
                Some(session)
            } else {
                None
            };
            let capabilities = state.capabilities.clone();
            drop(state);
            if delay > 0 {
                std::thread::sleep(Duration::from_millis(delay));
            }
            let result = rpc_result(
                &rpc_id,
                json!({
                    "protocolVersion": "2025-11-25",
                    "capabilities": capabilities,
                    "serverInfo": {"name": "mock-remote", "version": "1"}
                }),
            );
            let headers = session
                .as_deref()
                .map(|session| vec![("Mcp-Session-Id", session)])
                .unwrap_or_default();
            write_http_response(&mut stream, 200, "OK", "application/json", &headers, result.to_string().as_bytes());
            return;
        }
        if rpc_method == "notifications/initialized" {
            if !mock_session_valid(&state, session_header.as_deref()) {
                drop(state);
                write_session_refusal(&mut stream, 404, true, &rpc_id);
                return;
            }
            drop(state);
            write_http_response(&mut stream, 202, "Accepted", "text/plain", &[], b"");
            return;
        }
        if let Some(status) = state.expire_next_status.take() {
            let plain = state.expire_next_plain;
            state.current_session = None;
            drop(state);
            write_session_refusal(&mut stream, status, plain, &rpc_id);
            return;
        }
        if !mock_session_valid(&state, session_header.as_deref()) {
            drop(state);
            write_session_refusal(&mut stream, 404, true, &rpc_id);
            return;
        }
    }
    match rpc_method.as_str() {
        "tools/list" => {
            let (result, sse) = {
                let mut state = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                state.list_count += 1;
                let cursor = params.get("cursor").and_then(Value::as_str);
                let page = if cursor.is_none() {
                    json!({"tools": state.tools.iter().take(2).cloned().collect::<Vec<_>>(), "nextCursor": "page-2"})
                } else {
                    json!({"tools": state.tools.iter().skip(2).cloned().collect::<Vec<_>>()})
                };
                (rpc_result(&rpc_id, page), state.sse_list)
            };
            if sse {
                let frames = vec![": heartbeat\n\n".to_string(), sse_data(&result)];
                write_sse_response(&mut stream, &[], &frames);
            } else {
                write_http_response(&mut stream, 200, "OK", "application/json", &[], result.to_string().as_bytes());
            }
        }
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("").to_string();
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            let mut sse_frames = Vec::new();
            let response = {
                let mut state = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                state.call_count += 1;
                let response = match name.as_str() {
                    "echo" => rpc_result(
                        &rpc_id,
                        json!({"content": [{"type": "text", "text": format!("remote:{}", args.get("text").and_then(Value::as_str).unwrap_or(""))}], "isError": false}),
                    ),
                    "fail_tool" => rpc_result(&rpc_id, json!({"content": [{"type": "text", "text": "boom"}], "isError": true})),
                    "json_error_tool" => rpc_error(&rpc_id, -32002, "call exploded"),
                    "trigger_change" => {
                        if !state
                            .tools
                            .iter()
                            .any(|tool| tool.get("name").and_then(Value::as_str) == Some("fresh_tool"))
                        {
                            state.tools.push(json!({
                                "name": "fresh_tool",
                                "description": "Fresh remote tool",
                                "inputSchema": {"type": "object", "properties": {"v": {"type": "string"}}}
                            }));
                        }
                        sse_frames.push(": heartbeat\n\n".to_string());
                        sse_frames.push(sse_data(&json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"})));
                        rpc_result(&rpc_id, json!({"content": [{"type": "text", "text": "changed"}], "isError": false}))
                    }
                    "app_tool" => rpc_result(
                        &rpc_id,
                        json!({"content": [{"type": "text", "text": format!("remote:{}", args.get("x").and_then(Value::as_u64).unwrap_or(0))}], "isError": false}),
                    ),
                    _ => rpc_result(&rpc_id, json!({"content": [{"type": "text", "text": "unknown"}], "isError": true})),
                };
                (response, state.sse_calls || name == "trigger_change")
            };
            let use_sse = response.1;
            let result = response.0;
            if use_sse {
                sse_frames.push(sse_data(&result));
                write_sse_response(&mut stream, &[], &sse_frames);
            } else {
                write_http_response(&mut stream, 200, "OK", "application/json", &[], result.to_string().as_bytes());
            }
        }
        "resources/list" => {
            let (result, sse) = {
                let mut state = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let cursor = params.get("cursor").and_then(Value::as_str);
                let page = if cursor.is_none() && state.resources.len() > 1 {
                    json!({"resources": state.resources.iter().take(1).cloned().collect::<Vec<_>>(), "nextCursor": "res-page-2"})
                } else {
                    let items: Vec<Value> = if cursor.is_none() {
                        state.resources.clone()
                    } else {
                        state.resources.iter().skip(1).cloned().collect()
                    };
                    json!({"resources": items})
                };
                (rpc_result(&rpc_id, page), state.sse_content)
            };
            if sse {
                write_sse_response(&mut stream, &[], &[sse_data(&result)]);
            } else {
                write_http_response(&mut stream, 200, "OK", "application/json", &[], result.to_string().as_bytes());
            }
        }
        "resources/templates/list" => {
            let (result, sse) = {
                let mut state = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let cursor = params.get("cursor").and_then(Value::as_str);
                let page = if cursor.is_none() && state.resource_templates.len() > 1 {
                    json!({"resourceTemplates": state.resource_templates.iter().take(1).cloned().collect::<Vec<_>>(), "nextCursor": "tpl-page-2"})
                } else {
                    let items: Vec<Value> = if cursor.is_none() {
                        state.resource_templates.clone()
                    } else {
                        state.resource_templates.iter().skip(1).cloned().collect()
                    };
                    json!({"resourceTemplates": items})
                };
                (rpc_result(&rpc_id, page), state.sse_content)
            };
            if sse {
                write_sse_response(&mut stream, &[], &[sse_data(&result)]);
            } else {
                write_http_response(&mut stream, 200, "OK", "application/json", &[], result.to_string().as_bytes());
            }
        }
        "resources/read" => {
            let uri = params.get("uri").and_then(Value::as_str).unwrap_or("").to_string();
            let delay = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).read_delay_ms;
            if uri == "test://slow" && delay > 0 {
                std::thread::sleep(Duration::from_millis(delay));
            }
            let result = match uri.as_str() {
                "test://slow" => rpc_result(
                    &rpc_id,
                    json!({"contents": [{"uri": uri, "mimeType": "text/plain", "text": "late"}]}),
                ),
                "test://alpha" => rpc_result(
                    &rpc_id,
                    json!({"contents": [{"uri": uri, "mimeType": "text/plain", "text": "alpha content"}]}),
                ),
                "test://blob" => rpc_result(
                    &rpc_id,
                    json!({"contents": [{"uri": uri, "mimeType": "application/octet-stream", "blob": "YmxvYi1ieXRlcw=="}]}),
                ),
                "ui://app/view.html" => rpc_result(
                    &rpc_id,
                    json!({"contents": [{"uri": uri, "mimeType": "text/html", "text": "<html>remote app</html>"}]}),
                ),
                "test://error" => rpc_error(&rpc_id, -32002, "remote read exploded"),
                "test://large" => {
                    let large = "x".repeat(1024 * 1024 + 1);
                    rpc_result(
                        &rpc_id,
                        json!({"contents": [{"uri": uri, "mimeType": "text/plain", "text": large}]}),
                    )
                }
                _ => rpc_error(&rpc_id, -32002, "unknown remote resource"),
            };
            let sse = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).sse_content;
            if sse {
                write_sse_response(&mut stream, &[], &[sse_data(&result)]);
            } else {
                write_http_response(&mut stream, 200, "OK", "application/json", &[], result.to_string().as_bytes());
            }
        }
        "resources/subscribe" => {
            let result = rpc_result(&rpc_id, json!({}));
            write_http_response(&mut stream, 200, "OK", "application/json", &[], result.to_string().as_bytes());
        }
        "prompts/list" => {
            let (result, sse) = {
                let mut state = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let cursor = params.get("cursor").and_then(Value::as_str);
                let page = if cursor.is_none() && state.prompts.len() > 1 {
                    json!({"prompts": state.prompts.iter().take(1).cloned().collect::<Vec<_>>(), "nextCursor": "prompt-page-2"})
                } else {
                    let items: Vec<Value> = if cursor.is_none() {
                        state.prompts.clone()
                    } else {
                        state.prompts.iter().skip(1).cloned().collect()
                    };
                    json!({"prompts": items})
                };
                (rpc_result(&rpc_id, page), state.sse_content)
            };
            if sse {
                write_sse_response(&mut stream, &[], &[sse_data(&result)]);
            } else {
                write_http_response(&mut stream, 200, "OK", "application/json", &[], result.to_string().as_bytes());
            }
        }
        "prompts/get" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            let result = match name {
                "greet" => rpc_result(
                    &rpc_id,
                    json!({"description": "Remote greeting", "messages": [
                        {"role": "user", "content": {"type": "text", "text": format!("Remote hello {}", args.get("who").and_then(Value::as_str).unwrap_or(""))}}
                    ]}),
                ),
                "second" => rpc_result(
                    &rpc_id,
                    json!({"messages": [{"role": "assistant", "content": {"type": "text", "text": "remote second prompt"}}]}),
                ),
                _ => rpc_error(&rpc_id, -32003, "remote prompt exploded"),
            };
            let sse = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).sse_content;
            if sse {
                write_sse_response(&mut stream, &[], &[sse_data(&result)]);
            } else {
                write_http_response(&mut stream, 200, "OK", "application/json", &[], result.to_string().as_bytes());
            }
        }
        "ping" => {
            let result = rpc_result(&rpc_id, json!({}));
            write_http_response(&mut stream, 200, "OK", "application/json", &[], result.to_string().as_bytes());
        }
        other => {
            let result = rpc_error(&rpc_id, -32601, &format!("Method not found: {other}"));
            write_http_response(&mut stream, 200, "OK", "application/json", &[], result.to_string().as_bytes());
        }
    }
}

fn mock_session_valid(state: &MockState, header: Option<&str>) -> bool {
    if !state.sessionful {
        return true;
    }
    let Some(header) = header else {
        return false;
    };
    state.current_session.as_deref() == Some(header)
}

fn write_session_refusal(stream: &mut TcpStream, status: u16, plain: bool, id: &Value) {
    let reason = match status {
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        _ => "Error",
    };
    if plain {
        let body = if status == 400 {
            "Bad Request: No valid session ID provided"
        } else {
            "Unknown session"
        };
        write_http_response(stream, status, reason, "text/plain", &[], body.as_bytes());
    } else {
        let error = rpc_error(id, -32000, "Bad Request: No valid session ID provided");
        write_http_response(stream, status, reason, "application/json", &[], error.to_string().as_bytes());
    }
}

fn sha1_hex(input: &[u8]) -> String {
    let mut h: [u32; 5] = [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476, 0xc3d2_e1f0];
    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut msg = input.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 80];
        for (i, word) in chunk.chunks(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, word) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5a82_7999),
                20..=39 => (b ^ c ^ d, 0x6ed9_eba1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1b_bcdc),
                _ => (b ^ c ^ d, 0xca62_c1d6),
            };
            let temp = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(*word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    h.iter().map(|word| format!("{word:08x}")).collect()
}

#[test]
fn remote_mcp_oauth_proactive_refresh_attaches_bearer() {
    let mock = MockRemote::start(|state| {
        state.sse_list = false;
        state.sse_calls = false;
        state.required_auth = Some("Bearer a2".to_string());
    });
    let responses = vec![pm_stop_chunks("oauth done")];
    let provider = start_mock_provider(responses);
    let mut config = provider_config(&provider.base_url);
    config["mcp"] = json!({
        "servers": {
            "oauthsrv": {
                "type": "remote",
                "url": mock.url,
                "timeout": {"startup": 5000, "catalog": 5000, "execution": 5000}
            }
        }
    });
    let server = spawn_server(&config.to_string());
    let integration_id = format!("mcp_{}", &sha1_hex(format!("oauthsrv\0{}", mock.url).as_bytes())[..16]);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as i64;
    let credential = json!({
        "id": "cred_mcp_oauth",
        "integrationID": integration_id,
        "label": "oauth test",
        "active": true,
        "value": {
            "type": "oauth",
            "methodID": "oauth",
            "access": "a1",
            "refresh": "r1",
            "expires": now + 10_000,
            "metadata": {
                "serverUrl": mock.url,
                "issuer": mock.origin(),
                "scope": "api://app/.default offline_access",
                "discovery": {"authorizationServer": mock.origin(), "resource": mock.url},
                "client": {"client_id": "client"}
            }
        }
    });
    let (status, body) = http_post(server.port, "/api/credential", &credential.to_string());
    assert!((200..300).contains(&status), "create credential: {status} {body}");
    let session_id = create_session(server.port);
    post_prompt(server.port, &session_id, "hello oauth");
    wait_status(server.port, "oauthsrv", "connected");

    let requests = mock.requests();
    let init = requests_with_method(&requests, "initialize")
        .into_iter()
        .next()
        .expect("initialize");
    assert_eq!(
        header_lower(&init.headers, "authorization"),
        Some("Bearer a2"),
        "refreshed bearer attached to MCP initialize"
    );
    let token_forms = mock.token_forms();
    assert_eq!(token_forms.len(), 1, "one refresh request");
    assert!(token_forms[0].contains("grant_type=refresh_token"), "{}", token_forms[0]);
    assert!(token_forms[0].contains("refresh_token=r1"), "{}", token_forms[0]);
    assert!(token_forms[0].contains("client_id=client"), "{}", token_forms[0]);
    assert!(
        token_forms[0].contains(&format!("resource={}", mock.url.replace(':', "%3A").replace('/', "%2F"))),
        "resource echoed on refresh: {}",
        token_forms[0]
    );
    assert!(token_forms[0].contains("offline_access"), "scope preserved: {}", token_forms[0]);

    let (_, cred_body) = http_get(server.port, "/api/credential");
    let creds: Value = serde_json::from_str(&cred_body).expect("credentials JSON");
    let stored = creds["data"]
        .as_array()
        .and_then(|items| items.iter().find(|item| item["id"] == "cred_mcp_oauth"))
        .expect("credential returned");
    assert_eq!(stored["value"]["access"], "a2");
    assert_eq!(stored["value"]["refresh"], "r2");
    assert_eq!(stored["value"]["metadata"]["issuer"], mock.origin());
}

#[test]
fn remote_mcp_oauth_retries_once_after_401_refresh() {
    let mock = MockRemote::start(|state| {
        state.sse_list = false;
        state.sse_calls = false;
        state.required_auth = Some("Bearer a2".to_string());
    });
    let responses = vec![pm_stop_chunks("retried")];
    let provider = start_mock_provider(responses);
    let mut config = provider_config(&provider.base_url);
    config["mcp"] = json!({
        "servers": {
            "oauthretry": {
                "type": "remote",
                "url": mock.url,
                "timeout": {"startup": 5000, "catalog": 5000, "execution": 5000}
            }
        }
    });
    let server = spawn_server(&config.to_string());
    let integration_id = format!("mcp_{}", &sha1_hex(format!("oauthretry\0{}", mock.url).as_bytes())[..16]);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as i64;
    let credential = json!({
        "id": "cred_mcp_retry",
        "integrationID": integration_id,
        "label": "oauth retry",
        "active": true,
        "value": {
            "type": "oauth",
            "methodID": "oauth",
            "access": "a1",
            "refresh": "r1",
            "expires": now + 3_600_000,
            "metadata": {
                "serverUrl": mock.url,
                "issuer": mock.origin(),
                "scope": "read",
                "discovery": {"authorizationServer": mock.origin(), "resource": mock.url},
                "client": {"client_id": "client"}
            }
        }
    });
    let (status, body) = http_post(server.port, "/api/credential", &credential.to_string());
    assert!((200..300).contains(&status), "create credential: {status} {body}");
    let session_id = create_session(server.port);
    post_prompt(server.port, &session_id, "hello retry");
    wait_status(server.port, "oauthretry", "connected");

    let requests = mock.requests();
    let inits: Vec<_> = requests_with_method(&requests, "initialize");
    assert_eq!(inits.len(), 2, "first attempt 401 then retried after refresh: {requests:?}");
    assert_eq!(header_lower(&inits[0].headers, "authorization"), Some("Bearer a1"));
    assert_eq!(header_lower(&inits[1].headers, "authorization"), Some("Bearer a2"));
    assert_eq!(mock.token_forms().len(), 1);
}

#[test]
fn remote_mcp_oauth_revoked_refresh_invalidates_credential_in_place() {
    let mock = MockRemote::start(|state| {
        state.sse_list = false;
        state.sse_calls = false;
        state.required_auth = Some("Bearer a2".to_string());
        state.token_reject = true;
    });
    let provider = start_mock_provider(vec![pm_stop_chunks("auth failed")]);
    let mut config = provider_config(&provider.base_url);
    config["mcp"] = json!({
        "servers": {
            "oauthrevoked": {
                "type": "remote",
                "url": mock.url,
                "timeout": {"startup": 5000, "catalog": 5000, "execution": 5000}
            }
        }
    });
    let server = spawn_server(&config.to_string());
    let integration_id = format!("mcp_{}", &sha1_hex(format!("oauthrevoked\0{}", mock.url).as_bytes())[..16]);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as i64;
    let credential = json!({
        "id": "cred_mcp_revoked",
        "integrationID": integration_id,
        "label": "oauth revoked",
        "active": true,
        "value": {
            "type": "oauth",
            "methodID": "oauth",
            "access": "a1",
            "refresh": "r1",
            "expires": now + 10_000,
            "metadata": {
                "serverUrl": mock.url,
                "issuer": mock.origin(),
                "discovery": {"authorizationServer": mock.origin(), "resource": mock.url},
                "client": {"client_id": "client"}
            }
        }
    });
    let (status, body) = http_post(server.port, "/api/credential", &credential.to_string());
    assert!((200..300).contains(&status), "create credential: {status} {body}");

    // Subscribe to the global event feed before triggering the MCP failure.
    let addr = SocketAddr::from(([127, 0, 0, 1], server.port));
    let mut events = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).expect("connect event stream");
    events.set_read_timeout(Some(Duration::from_millis(150))).expect("event timeout");
    events
        .write_all(
            format!(
                "GET /api/event HTTP/1.1\r\nHost: {HOST}:{}\r\nAccept: text/event-stream\r\nConnection: close\r\n\r\n",
                server.port
            )
            .as_bytes(),
        )
        .expect("write event request");

    let session_id = create_session(server.port);
    post_prompt(server.port, &session_id, "hello revoked");
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let (_, cred_body) = http_get(server.port, "/api/credential");
        let creds: Value = serde_json::from_str(&cred_body).expect("credentials JSON");
        let stored = creds["data"]
            .as_array()
            .and_then(|items| items.iter().find(|item| item["id"] == "cred_mcp_revoked"));
        if stored.is_some_and(|item| {
            item["active"] == json!(true)
                && item["value"]["access"] == json!("")
                && item["value"]["refresh"] == json!("")
                && item["value"]["expires"] == json!(0)
                && item["value"]["metadata"]["rejected"] == json!(true)
        }) {
            break;
        }
        assert!(Instant::now() < deadline, "credential was not invalidated in place: {cred_body}");
        std::thread::sleep(Duration::from_millis(40));
    }
    let token_forms = mock.token_forms();
    assert!(token_forms.len() >= 2, "proactive + reactive refresh attempts: {token_forms:?}");
    assert!(token_forms.iter().all(|form| form.contains("grant_type=refresh_token")));

    // The invalidated row stays selected and publishes credential.updated without credential.switched.
    let mut seen = String::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let mut buf = [0u8; 4096];
        match events.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => seen.push_str(&String::from_utf8_lossy(&buf[..n])),
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(_) => break,
        }
        if seen.contains("\"type\":\"credential.updated\"") && seen.contains("\"credentialID\":\"cred_mcp_revoked\"") {
            std::thread::sleep(Duration::from_millis(250));
            if let Ok(n) = events.read(&mut [0u8; 4096]) {
                if n > 0 {
                    seen.push_str(" [extra event]");
                }
            }
            break;
        }
    }
    assert!(seen.contains("\"type\":\"credential.updated\""), "updated event in: {seen}");
    assert!(!seen.contains("\"type\":\"credential.switched\""), "no switched event in: {seen}");
    assert!(seen.contains(&integration_id), "integration id in event: {seen}");
    assert!(
        seen.contains("\"credentialID\":\"cred_mcp_revoked\""),
        "credential id in event: {seen}"
    );
}

#[test]
fn remote_mcp_oauth_misnamed_code_error_invalidates_credential() {
    let mock = MockRemote::start(|state| {
        state.sse_list = false;
        state.sse_calls = false;
        state.required_auth = Some("Bearer a2".to_string());
        state.token_reject_code = true;
    });
    let provider = start_mock_provider(vec![pm_stop_chunks("auth failed")]);
    let mut config = provider_config(&provider.base_url);
    config["mcp"] = json!({
        "servers": {
            "oauthcode": {
                "type": "remote",
                "url": mock.url,
                "timeout": {"startup": 5000, "catalog": 5000, "execution": 5000}
            }
        }
    });
    let server = spawn_server(&config.to_string());
    let integration_id = format!("mcp_{}", &sha1_hex(format!("oauthcode\0{}", mock.url).as_bytes())[..16]);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as i64;
    let credential = json!({
        "id": "cred_mcp_code",
        "integrationID": integration_id,
        "label": "oauth code error",
        "active": true,
        "value": {
            "type": "oauth",
            "methodID": "oauth",
            "access": "a1",
            "refresh": "r1",
            "expires": now + 10_000,
            "metadata": {
                "serverUrl": mock.url,
                "issuer": mock.origin(),
                "discovery": {"authorizationServer": mock.origin(), "resource": mock.url},
                "client": {"client_id": "client"}
            }
        }
    });
    let (status, body) = http_post(server.port, "/api/credential", &credential.to_string());
    assert!((200..300).contains(&status), "create credential: {status} {body}");
    let session_id = create_session(server.port);
    post_prompt(server.port, &session_id, "hello code error");
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let (_, cred_body) = http_get(server.port, "/api/credential");
        let creds: Value = serde_json::from_str(&cred_body).expect("credentials JSON");
        let stored = creds["data"]
            .as_array()
            .and_then(|items| items.iter().find(|item| item["id"] == "cred_mcp_code"));
        if stored.is_some_and(|item| {
            item["active"] == json!(true)
                && item["value"]["access"] == json!("")
                && item["value"]["refresh"] == json!("")
                && item["value"]["metadata"]["rejected"] == json!(true)
        }) {
            break;
        }
        assert!(Instant::now() < deadline, "misnamed code rejection did not invalidate: {cred_body}");
        std::thread::sleep(Duration::from_millis(40));
    }
    assert!(!mock.token_forms().is_empty());
}

#[test]
fn remote_mcp_oauth_retries_refresh_without_scope_on_invalid_scope() {
    let mock = MockRemote::start(|state| {
        state.sse_list = false;
        state.sse_calls = false;
        state.required_auth = Some("Bearer a2".to_string());
        state.token_scope_refuse = true;
    });
    let provider = start_mock_provider(vec![pm_stop_chunks("scoped done")]);
    let mut config = provider_config(&provider.base_url);
    config["mcp"] = json!({
        "servers": {
            "oauthscope": {
                "type": "remote",
                "url": mock.url,
                "timeout": {"startup": 5000, "catalog": 5000, "execution": 5000}
            }
        }
    });
    let server = spawn_server(&config.to_string());
    let integration_id = format!("mcp_{}", &sha1_hex(format!("oauthscope\0{}", mock.url).as_bytes())[..16]);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as i64;
    let credential = json!({
        "id": "cred_mcp_scope",
        "integrationID": integration_id,
        "label": "oauth scope",
        "active": true,
        "value": {
            "type": "oauth",
            "methodID": "oauth",
            "access": "a1",
            "refresh": "r1",
            "expires": now + 10_000,
            "metadata": {
                "serverUrl": mock.url,
                "issuer": mock.origin(),
                "scope": "mcp.read",
                "discovery": {"authorizationServer": mock.origin(), "resource": mock.url},
                "client": {"client_id": "client"}
            }
        }
    });
    let (status, body) = http_post(server.port, "/api/credential", &credential.to_string());
    assert!((200..300).contains(&status), "create credential: {status} {body}");
    let session_id = create_session(server.port);
    post_prompt(server.port, &session_id, "hello scope");
    wait_status(server.port, "oauthscope", "connected");
    let forms = mock.token_forms();
    assert_eq!(forms.len(), 2, "retried refresh once without scope: {forms:?}");
    assert!(forms[0].contains("scope=mcp.read"), "first refresh names scope: {}", forms[0]);
    assert!(!forms[1].contains("scope="), "retry omits scope: {}", forms[1]);
    let (_, cred_body) = http_get(server.port, "/api/credential");
    let creds: Value = serde_json::from_str(&cred_body).expect("credentials JSON");
    let stored = creds["data"]
        .as_array()
        .and_then(|items| items.iter().find(|item| item["id"] == "cred_mcp_scope"))
        .expect("credential present");
    assert_eq!(stored["value"]["access"], json!("a2"));
}

// ---- Mock OpenAI-compatible SSE provider ----------------------------------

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

fn wait_for_tool_state(port: u16, session_id: &str, predicate: impl Fn(&[Value]) -> bool, context: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        let current = messages(port, session_id);
        let parts = tool_parts(&current);
        if predicate(&parts) && has_stop_assistant(&current) {
            return current;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {context}; messages: {current:#?}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn header_lower<'a>(headers: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    headers.get(name).map(String::as_str)
}

fn requests_with_method<'a>(requests: &'a [RecordedRequest], method: &str) -> Vec<&'a RecordedRequest> {
    requests
        .iter()
        .filter(|request| request.body.get("method").and_then(Value::as_str) == Some(method))
        .collect()
}

#[test]
#[allow(clippy::too_many_lines)]
fn remote_mcp_tools_work_end_to_end_with_json_and_sse() {
    let mock = MockRemote::start(|state| {
        state.sse_list = false;
        state.sse_calls = true;
    });
    let responses = vec![
        pm_tool_call_chunks(&[
            ("call_echo", "remote_echo", r#"{"text":"hello"}"#),
            ("call_fail", "remote_fail_tool", "{}"),
            ("call_rpc_err", "remote_json_error_tool", "{}"),
            ("call_change", "remote_trigger_change", "{}"),
        ]),
        pm_stop_chunks("Done remote"),
    ];
    let provider = start_mock_provider(responses);
    let mut config = provider_config(&provider.base_url);
    config["mcp"] = json!({
        "servers": {
            "remote": {
                "type": "remote",
                "url": mock.url,
                "headers": {"Authorization": "Bearer test-secret", "X-Custom": "marker"},
                "timeout": {"startup": 5000, "catalog": 5000, "execution": 5000}
            }
        }
    });
    let server = spawn_server(&config.to_string());
    let session_id = create_session(server.port);
    post_prompt(server.port, &session_id, "use the remote mcp tools");

    let terminal = wait_for_tool_state(
        server.port,
        &session_id,
        |parts| {
            parts
                .iter()
                .any(|p| p["name"] == "remote_echo" && p["state"]["status"] == "completed")
                && parts
                    .iter()
                    .any(|p| p["name"] == "remote_fail_tool" && p["state"]["status"] == "error")
                && parts
                    .iter()
                    .any(|p| p["name"] == "remote_json_error_tool" && p["state"]["status"] == "error")
                && parts
                    .iter()
                    .any(|p| p["name"] == "remote_trigger_change" && p["state"]["status"] == "completed")
        },
        "remote MCP tool results",
    );
    let parts = tool_parts(&terminal);
    let echo = parts.iter().find(|p| p["name"] == "remote_echo").expect("echo part");
    assert_eq!(echo["state"]["content"][0]["text"], "remote:hello");
    let failed = parts.iter().find(|p| p["name"] == "remote_fail_tool").expect("fail part");
    assert_eq!(failed["state"]["error"]["type"], "tool.execution");
    assert_eq!(failed["state"]["error"]["message"], "boom");
    let rpc_err = parts.iter().find(|p| p["name"] == "remote_json_error_tool").expect("rpc err part");
    assert!(
        rpc_err["state"]["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("call exploded"),
        "rpc err: {rpc_err:?}"
    );
    let changed = parts.iter().find(|p| p["name"] == "remote_trigger_change").expect("change part");
    assert_eq!(changed["state"]["content"][0]["text"], "changed");

    let bodies = provider.bodies();
    assert!(bodies.len() >= 2, "expected both provider steps, got {}", bodies.len());
    let step1_tools = body_tool_names(&bodies[0]);
    assert!(step1_tools.iter().any(|name| name == "remote_echo"), "{step1_tools:?}");
    assert!(step1_tools.iter().any(|name| name == "remote_fail_tool"), "{step1_tools:?}");
    assert!(
        !step1_tools.iter().any(|name| name == "remote_"),
        "malformed dropped: {step1_tools:?}"
    );
    let schema = body_tool_schema(&bodies[0], "remote_echo");
    assert_eq!(schema["type"], "object", "schema: {schema}");
    assert_eq!(schema["properties"]["text"]["type"], "string", "schema: {schema}");
    let step2_tools = body_tool_names(&bodies[1]);
    assert!(
        step2_tools.iter().any(|name| name == "remote_fresh_tool"),
        "tools/list_changed over SSE should refresh mapped tools: {step2_tools:?}"
    );
    assert!(bodies[1].contains("remote:hello"), "step 2 replays echo result");

    let requests = mock.requests();
    let inits = requests_with_method(&requests, "initialize");
    assert_eq!(inits.len(), 1, "initialize once per handle");
    let init = inits[0];
    assert_eq!(init.path, "/mcp");
    assert_eq!(init.body["params"]["protocolVersion"], "2025-11-25");
    assert_eq!(init.body["params"]["clientInfo"]["name"], "opencode-rust");
    assert!(init.body["params"]["capabilities"].is_object());
    assert_eq!(
        header_lower(&init.headers, "content-type").map(str::to_ascii_lowercase).as_deref(),
        Some("application/json")
    );
    let accept = header_lower(&init.headers, "accept").unwrap_or("");
    assert!(
        accept.contains("application/json") && accept.contains("text/event-stream"),
        "accept={accept}"
    );
    assert_eq!(header_lower(&init.headers, "authorization"), Some("Bearer test-secret"));
    assert_eq!(header_lower(&init.headers, "x-custom"), Some("marker"));
    assert!(
        header_lower(&init.headers, "mcp-session-id").is_none(),
        "initialize does not send session id"
    );

    let initialized = requests_with_method(&requests, "notifications/initialized");
    assert_eq!(initialized.len(), 1);
    assert_eq!(header_lower(&initialized[0].headers, "mcp-session-id"), Some("sess-1"));

    let lists = requests_with_method(&requests, "tools/list");
    assert!(lists.len() >= 2, "paginated tools/list expected, got {}", lists.len());
    assert!(
        lists
            .iter()
            .all(|request| header_lower(&request.headers, "mcp-session-id") == Some("sess-1"))
    );
    assert!(lists.iter().any(|request| request.body["params"]["cursor"] == "page-2"));
    assert!(
        lists
            .iter()
            .all(|request| header_lower(&request.headers, "mcp-protocol-version") == Some("2025-11-25")),
        "subsequent requests carry negotiated protocol header"
    );

    let calls = requests_with_method(&requests, "tools/call");
    let echo_call = calls
        .iter()
        .find(|request| request.body["params"]["name"] == "echo")
        .expect("echo call logged");
    assert_eq!(echo_call.body["params"]["arguments"]["text"], "hello");
    assert_eq!(echo_call.body["params"]["_meta"]["ai.opencode/sessionID"], session_id);
    assert_eq!(header_lower(&echo_call.headers, "mcp-session-id"), Some("sess-1"));
    assert_eq!(header_lower(&echo_call.headers, "authorization"), Some("Bearer test-secret"));
    assert_eq!(header_lower(&echo_call.headers, "x-custom"), Some("marker"));
}

#[test]
fn remote_mcp_reconnects_after_session_expiry() {
    let mock = MockRemote::start(|state| {
        state.sse_calls = false;
    });
    let responses = vec![
        pm_tool_call_chunks(&[("call_one", "remote_echo", r#"{"text":"one"}"#)]),
        pm_stop_chunks("Done one"),
        pm_tool_call_chunks(&[("call_two", "remote_echo", r#"{"text":"two"}"#)]),
        pm_stop_chunks("Done two"),
        pm_tool_call_chunks(&[("call_three", "remote_echo", r#"{"text":"three"}"#)]),
        pm_stop_chunks("Done three"),
    ];
    let provider = start_mock_provider(responses);
    let mut config = provider_config(&provider.base_url);
    config["mcp"] = json!({
        "servers": {
            "remote": {
                "type": "remote",
                "url": mock.url,
                "timeout": {"startup": 5000, "catalog": 5000, "execution": 5000}
            }
        }
    });
    let server = spawn_server(&config.to_string());
    let session_id = create_session(server.port);

    post_prompt(server.port, &session_id, "first");
    wait_for_tool_state(
        server.port,
        &session_id,
        |parts| {
            parts
                .iter()
                .any(|p| p["name"] == "remote_echo" && p["state"]["status"] == "completed")
        },
        "first remote call",
    );

    mock.expire_next(404, true);
    post_prompt(server.port, &session_id, "second");
    wait_for_tool_state(
        server.port,
        &session_id,
        |parts| parts.iter().any(|p| p["name"] == "remote_echo" && p["state"]["status"] == "error"),
        "session-expired remote call",
    );

    post_prompt(server.port, &session_id, "third");
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        let current = messages(server.port, &session_id);
        let parts = tool_parts(&current);
        let success = parts.iter().any(|p| {
            p["name"] == "remote_echo" && p["state"]["status"] == "completed" && p["state"]["content"][0]["text"] == "remote:three"
        });
        if success && has_stop_assistant(&current) {
            break;
        }
        assert!(Instant::now() < deadline, "third remote call did not reconnect; {current:#?}");
        std::thread::sleep(Duration::from_millis(25));
    }
    let requests = mock.requests();
    let inits = requests_with_method(&requests, "initialize");
    assert!(inits.len() >= 2, "session expiry should re-initialize: {}", inits.len());
    let calls = requests_with_method(&requests, "tools/call");
    let sessions: Vec<Option<&str>> = calls
        .iter()
        .map(|request| header_lower(&request.headers, "mcp-session-id"))
        .collect();
    assert!(sessions.contains(&Some("sess-1")), "first session used: {sessions:?}");
    assert!(
        sessions.iter().any(|session| *session != Some("sess-1") && session.is_some()),
        "new session used after reconnect: {sessions:?}"
    );
    assert!(mock.init_count() >= 2);
}

#[test]
#[allow(clippy::too_many_lines)]
fn remote_mcp_routes_lifecycle_and_error_statuses() {
    let mock = MockRemote::start(|_| {});
    let slow = MockRemote::start(|state| {
        state.init_delay_ms = 600;
    });
    let auth = MockRemote::start(|state| {
        state.auth_fail_status = Some(401);
    });
    let config = json!({
        "mcp": {
            "servers": {
                "r": {
                    "type": "remote",
                    "url": mock.url,
                    "headers": {"X-Route": "yes"},
                    "timeout": {"startup": 5000, "catalog": 5000, "execution": 5000}
                },
                "slow": {
                    "type": "remote",
                    "url": slow.url,
                    "timeout": {"startup": 100, "catalog": 100, "execution": 5000}
                },
                "auth": {
                    "type": "remote",
                    "url": auth.url,
                    "headers": {"Authorization": "Bearer top-secret-token"}
                },
                "bad": {"type": "remote", "url": "ftp://example.invalid/mcp"}
            }
        }
    });
    let server = spawn_server(&config.to_string());

    let (status, _) = http_post(server.port, "/api/experimental/mcp/r/connect", "");
    assert_eq!(status, 204);
    let row = wait_status(server.port, "r", "connected");
    assert_eq!(row["status"]["status"], "connected");
    assert_eq!(mock.init_count(), 1);
    let init = requests_with_method(&mock.requests(), "initialize")[0].clone();
    assert_eq!(header_lower(&init.headers, "x-route"), Some("yes"));

    let (status, _) = http_post(server.port, "/api/experimental/mcp/r/disconnect", "");
    assert_eq!(status, 204);
    let row = wait_status(server.port, "r", "disabled");
    assert_eq!(row["status"]["status"], "disabled");

    let (status, _) = http_post(server.port, "/api/experimental/mcp/r/connect", "");
    assert_eq!(status, 204);
    wait_status(server.port, "r", "connected");
    assert!(mock.init_count() >= 2, "reconnect initializes again");

    // Runtime add of a remote server via PUT uses the same parse/start path.
    let dynamic_body = json!({
        "config": {
            "type": "remote",
            "url": mock.url,
            "headers": {"X-Dynamic": "one"},
            "timeout": {"startup": 5000, "catalog": 5000, "execution": 5000}
        }
    })
    .to_string();
    let (status, body) = http_put(server.port, "/api/experimental/mcp/dynamic", &dynamic_body);
    assert_eq!(status, 204, "PUT dynamic remote: {body}");
    wait_status(server.port, "dynamic", "connected");
    assert!(
        requests_with_method(&mock.requests(), "initialize")
            .iter()
            .any(|request| header_lower(&request.headers, "x-dynamic") == Some("one")),
        "runtime-added remote sent configured header"
    );
    let (status, _) = http_delete(server.port, "/api/experimental/mcp/dynamic");
    assert_eq!(status, 204);
    assert!(status_row(server.port, "dynamic").is_none(), "removed remote gone from statuses");

    // Invalid configured remote reports a failed status row; connecting it is
    // a no-op ACK because the failed status is already authoritative.
    let (status, body) = http_post(server.port, "/api/experimental/mcp/bad/connect", "");
    assert_eq!(status, 204, "bad connect body: {body}");
    let bad = wait_status(server.port, "bad", "failed");
    assert!(
        bad["status"]["error"].as_str().unwrap_or("").contains("Invalid MCP server URL"),
        "bad={bad}"
    );

    // Schema-valid remote config with semantic header error is stored and
    // reported as failed; structural validation is covered by local_mcp_runtime.
    let bad_headers = json!({
        "config": {
            "type": "remote",
            "url": "http://127.0.0.1:9/mcp",
            "headers": {"X-Bad": 7}
        }
    })
    .to_string();
    let (status, body) = http_put(server.port, "/api/experimental/mcp/badheaders", &bad_headers);
    assert_eq!(status, 204, "badheaders body: {body}");
    let row = wait_status(server.port, "badheaders", "failed");
    assert!(row["status"]["error"].as_str().unwrap_or("").contains("header"), "row={row}");

    // Startup timeout and auth failure (without leaking configured secret).
    let (status, _) = http_post(server.port, "/api/experimental/mcp/slow/connect", "");
    assert_eq!(status, 204);
    let slow_row = wait_status(server.port, "slow", "failed");
    assert!(
        slow_row["status"]["error"].as_str().unwrap_or("").contains("timed out"),
        "slow={slow_row}"
    );
    let (status, _) = http_post(server.port, "/api/experimental/mcp/auth/connect", "");
    assert_eq!(status, 204);
    let auth_row = wait_status(server.port, "auth", "failed");
    let auth_error = auth_row["status"]["error"].as_str().unwrap_or("");
    assert!(auth_error.contains("401"), "auth row={auth_row}");
    assert!(!auth_error.contains("top-secret-token"), "error leaked secret: {auth_error}");
}

fn remote_content_capabilities() -> Value {
    json!({
        "tools": {"listChanged": true},
        "resources": {"subscribe": true, "listChanged": true},
        "prompts": {"listChanged": true},
        "experimental": {"io.modelcontextprotocol/ui": {}}
    })
}

fn remote_content_resources() -> Vec<Value> {
    vec![
        json!({"name": "Alpha", "uri": "test://alpha", "description": "Remote first", "mimeType": "text/plain"}),
        json!({"name": "Blob", "uri": "test://blob", "description": "Remote blob", "mimeType": "application/octet-stream"}),
        json!({"name": "View", "uri": "ui://app/view.html", "description": "Remote app view", "mimeType": "text/html"}),
        json!({"name": "Error", "uri": "test://error", "description": "Errors"}),
        json!({"name": "Large", "uri": "test://large", "description": "Large"}),
        json!({"name": "Slow", "uri": "test://slow", "description": "Slow"}),
    ]
}

fn remote_content_prompts() -> Vec<Value> {
    vec![
        json!({"name": "greet", "description": "Remote greeting prompt", "arguments": [{"name": "who", "required": true}]}),
        json!({"name": "second", "description": "Remote second prompt"}),
        json!({"name": "error", "description": "Remote failing prompt"}),
    ]
}

#[test]
#[allow(clippy::too_many_lines)]
fn remote_mcp_content_catalog_read_prompt_skills_apps_and_tools() {
    let mock = MockRemote::start(|state| {
        state.sse_content = true;
        state.capabilities = remote_content_capabilities();
        state.resources = remote_content_resources();
        state.resource_templates = vec![
            json!({"name": "Item", "uriTemplate": "test://items/{id}", "description": "Remote item template", "mimeType": "text/plain"}),
            json!({"name": "Other", "uriTemplate": "test://other/{id}"}),
        ];
        state.prompts = remote_content_prompts();
        state.tools.push(json!({
            "name": "app_tool",
            "description": "Remote app tool",
            "inputSchema": {"type": "object", "properties": {"x": {"type": "integer"}}},
            "_meta": {"ui": {"resourceUri": "ui://app/view.html", "visibility": ["model", "app"]}}
        }));
        state
            .tools
            .push(json!({"name": "hidden_app_tool", "description": "Not app", "inputSchema": {"type": "object"}}));
    });
    let responses = vec![
        pm_tool_call_chunks(&[
            ("call_read", "read_mcp_resource", r#"{"server":"remote","uri":"test://blob"}"#),
            (
                "call_prompt",
                "get_mcp_prompt",
                r#"{"server":"remote","name":"greet","arguments":{"who":"Ada"}}"#,
            ),
        ]),
        pm_stop_chunks("Done remote content"),
    ];
    let provider = start_mock_provider(responses);
    let mut config = provider_config(&provider.base_url);
    config["experimental"] = json!({"mcp_apps": true});
    config["mcp"] = json!({
        "servers": {
            "remote": {
                "type": "remote",
                "url": mock.url,
                "timeout": {"startup": 5000, "catalog": 5000, "execution": 5000}
            }
        }
    });
    let server = spawn_server(&config.to_string());

    let (status, body) = http_get(server.port, "/api/mcp/resource");
    assert_eq!(status, 200, "GET /api/mcp/resource body: {body}");
    let catalog: Value = serde_json::from_str(&body).expect("catalog JSON");
    let resources = catalog["data"]["resources"].as_array().expect("resources");
    let uris: Vec<&str> = resources.iter().filter_map(|r| r["uri"].as_str()).collect();
    assert!(
        uris.contains(&"test://alpha") && uris.contains(&"test://blob") && uris.contains(&"ui://app/view.html"),
        "{uris:?}"
    );
    let alpha = resources.iter().find(|r| r["uri"] == "test://alpha").expect("alpha");
    assert_eq!(alpha["server"], "remote");
    assert_eq!(alpha["description"], "Remote first");
    let templates = catalog["data"]["templates"].as_array().expect("templates");
    assert_eq!(templates.len(), 2, "{templates:?}");
    assert_eq!(templates[0]["server"], "remote");

    let (status, body) = http_get(server.port, "/api/experimental/mcp/remote/capabilities");
    assert_eq!(status, 200, "caps body: {body}");
    let caps: Value = serde_json::from_str(&body).expect("caps JSON");
    assert_eq!(caps["data"]["resources"], true);
    assert_eq!(caps["data"]["resourcesSubscribe"], true);
    assert_eq!(caps["data"]["prompts"], true);
    assert_eq!(caps["data"]["apps"], true);

    let (status, body) = http_get(server.port, "/api/skill");
    assert_eq!(status, 200, "skills body: {body}");
    let skills: Value = serde_json::from_str(&body).expect("skills JSON");
    let skill_ids: Vec<&str> = skills["data"]
        .as_array()
        .expect("skills")
        .iter()
        .filter_map(|s| s["id"].as_str())
        .collect();
    assert!(
        skill_ids.contains(&"mcp:remote:greet") && skill_ids.contains(&"mcp:remote:second"),
        "{skill_ids:?}"
    );

    let session_id = create_session(server.port);
    let app_resource = json!({"sessionID": session_id, "uri": "ui://app/view.html"}).to_string();
    let (status, body) = http_post(server.port, "/api/experimental/mcp/remote/app/resource", &app_resource);
    assert_eq!(status, 200, "app resource body: {body}");
    let parsed: Value = serde_json::from_str(&body).expect("app resource JSON");
    assert_eq!(parsed["data"]["server"], "remote");
    assert_eq!(parsed["data"]["contents"][0]["text"], "<html>remote app</html>");

    let missing_server = json!({"sessionID": session_id, "uri": "ui://app/view.html"}).to_string();
    let (status, body) = http_post(server.port, "/api/experimental/mcp/missing/app/resource", &missing_server);
    assert_eq!(status, 404, "missing server body: {body}");
    assert!(body.contains("McpServerNotFoundError"), "body={body}");
    let missing_session = json!({"sessionID": "ses_missing", "uri": "ui://app/view.html"}).to_string();
    let (status, body) = http_post(server.port, "/api/experimental/mcp/remote/app/resource", &missing_session);
    assert_eq!(status, 404, "missing session body: {body}");
    assert!(body.contains("SessionNotFoundError"), "body={body}");

    let app_call = json!({"sessionID": session_id, "name": "app_tool", "arguments": {"x": 3}}).to_string();
    let (status, body) = http_post(server.port, "/api/experimental/mcp/remote/app/call", &app_call);
    assert_eq!(status, 200, "app call body: {body}");
    let parsed: Value = serde_json::from_str(&body).expect("app call JSON");
    assert_eq!(parsed["data"]["isError"], false);
    assert!(
        parsed["data"]["content"][0]["text"].as_str().unwrap_or("").contains("remote:3"),
        "app call body: {body}"
    );
    let hidden = json!({"sessionID": session_id, "name": "hidden_app_tool"}).to_string();
    let (status, body) = http_post(server.port, "/api/experimental/mcp/remote/app/call", &hidden);
    assert_eq!(status, 403, "hidden app call body: {body}");
    assert!(body.contains("does not offer tool hidden_app_tool"), "body={body}");

    post_prompt(server.port, &session_id, "read remote content");
    let terminal = wait_for_tool_state(
        server.port,
        &session_id,
        |parts| {
            parts
                .iter()
                .any(|p| p["name"] == "read_mcp_resource" && p["state"]["status"] == "completed")
                && parts
                    .iter()
                    .any(|p| p["name"] == "get_mcp_prompt" && p["state"]["status"] == "completed")
        },
        "remote MCP content tools",
    );
    let parts = tool_parts(&terminal);
    let read_part = parts.iter().find(|p| p["name"] == "read_mcp_resource").expect("read part");
    assert_eq!(
        read_part["state"]["content"][0]["text"],
        "data:application/octet-stream;base64,YmxvYi1ieXRlcw=="
    );
    let prompt_part = parts.iter().find(|p| p["name"] == "get_mcp_prompt").expect("prompt part");
    assert_eq!(prompt_part["state"]["content"][0]["text"], "Remote hello Ada");
    let bodies = provider.bodies();
    let offered = body_tool_names(&bodies[0]);
    for expected in ["read_mcp_resource", "list_mcp_resources", "get_mcp_prompt", "list_mcp_prompts"] {
        assert!(offered.iter().any(|name| name == expected), "missing {expected}: {offered:?}");
    }
    assert!(offered.iter().any(|name| name == "remote_app_tool"), "{offered:?}");

    let requests = mock.requests();
    let resource_lists = requests_with_method(&requests, "resources/list");
    assert!(resource_lists.len() >= 2, "paginated resources/list: {}", resource_lists.len());
    assert!(
        resource_lists
            .iter()
            .any(|request| request.body["params"]["cursor"] == "res-page-2")
    );
    let template_lists = requests_with_method(&requests, "resources/templates/list");
    assert!(
        template_lists
            .iter()
            .any(|request| request.body["params"]["cursor"] == "tpl-page-2"),
        "paginated templates/list"
    );
    let prompt_lists = requests_with_method(&requests, "prompts/list");
    assert!(
        prompt_lists
            .iter()
            .any(|request| request.body["params"]["cursor"] == "prompt-page-2"),
        "paginated prompts/list"
    );
    let app_calls = requests_with_method(&requests, "tools/call");
    let app_call = app_calls
        .iter()
        .find(|request| request.body["params"]["name"] == "app_tool")
        .expect("app tool call recorded");
    assert_eq!(app_call.body["params"]["_meta"]["ai.opencode/sessionID"], json!(session_id));
    let prompt_gets = requests_with_method(&requests, "prompts/get");
    assert!(
        prompt_gets
            .iter()
            .any(|request| request.body["params"]["arguments"]["who"] == "Ada"),
        "prompts/get arguments forwarded: {prompt_gets:?}"
    );

    let skill_session = create_session(server.port);
    let activate = json!({"id": "mcp:remote:greet", "arguments": {"who": "Cara"}, "resume": false}).to_string();
    let (status, body) = http_post(server.port, &format!("/api/experimental/session/{skill_session}/skill"), &activate);
    assert_eq!(status, 204, "activate skill body: {body}");
    let history = messages(server.port, &skill_session);
    let skill_msg = history["data"]
        .as_array()
        .expect("messages")
        .iter()
        .find(|m| m["type"] == "skill")
        .cloned()
        .expect("skill message");
    assert_eq!(skill_msg["text"], "Remote hello Cara");

    let attached_session = create_session(server.port);
    let prompt_body = json!({"text": "attach remote skill", "skills": [{"id": "mcp:remote:second"}]}).to_string();
    let (status, body) = http_post(server.port, &format!("/api/session/{attached_session}/prompt"), &prompt_body);
    assert_eq!(status, 200, "prompt skill body: {body}");
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        if provider.bodies().iter().any(|body| body.contains("remote second prompt")) {
            break;
        }
        assert!(Instant::now() < deadline, "provider did not receive remote skill text");
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn remote_mcp_content_feature_gating_errors_and_timeouts() {
    let gated = MockRemote::start(|state| {
        state.capabilities = json!({"resources": {}});
        state.resources = vec![json!({"name": "Only", "uri": "test://only", "description": "Only resource"})];
        state.resource_templates = vec![json!({"name": "OnlyTpl", "uriTemplate": "test://only/{id}"})];
        state.prompts = remote_content_prompts();
        state.tools = vec![json!({"name": "echo", "inputSchema": {"type": "object"}})];
    });
    let config = json!({
        "experimental": {"mcp_apps": false},
        "mcp": {"servers": {
            "gated": {
                "type": "remote",
                "url": gated.url,
                "timeout": {"startup": 5000, "catalog": 5000, "execution": 5000}
            }
        }}
    });
    let server = spawn_server(&config.to_string());
    let (status, body) = http_get(server.port, "/api/mcp/resource");
    assert_eq!(status, 200, "resource catalog body: {body}");
    assert!(body.contains("test://only"), "body={body}");
    let (status, body) = http_get(server.port, "/api/skill");
    assert_eq!(status, 200, "skill list body: {body}");
    assert!(
        !body.contains("mcp:gated:"),
        "resources-only server exposes no remote skills: {body}"
    );
    let requests = gated.requests();
    assert!(
        requests_with_method(&requests, "tools/list").is_empty(),
        "tools/list disabled by capabilities"
    );
    assert!(
        requests_with_method(&requests, "prompts/list").is_empty(),
        "prompts/list disabled by capabilities"
    );
    let session_id = {
        let (status, body) = http_post(server.port, "/api/session", r#"{}"#);
        assert_eq!(status, 200, "session body: {body}");
        serde_json::from_str::<Value>(&body).expect("session JSON")["data"]["id"]
            .as_str()
            .expect("session id")
            .to_string()
    };
    let app_resource = json!({"sessionID": session_id, "uri": "test://only"}).to_string();
    let (status, body) = http_post(server.port, "/api/experimental/mcp/gated/app/resource", &app_resource);
    assert_eq!(status, 403, "apps disabled body: {body}");
    assert!(body.contains("MCP Apps are not enabled"), "body={body}");
    // `spawn_server` serializes tests through a guard stored on `Server`;
    // release the first server before spawning the second in this test.
    drop(server);

    // Error/timeout server with apps enabled.
    let failing = MockRemote::start(|state| {
        state.sse_content = false;
        state.capabilities = remote_content_capabilities();
        state.resources = remote_content_resources();
        state.resource_templates = vec![];
        state.prompts = remote_content_prompts();
        state.read_delay_ms = 500;
    });
    let config = json!({
        "experimental": {"mcp_apps": true},
        "mcp": {"servers": {
            "failing": {
                "type": "remote",
                "url": failing.url,
                "timeout": {"startup": 5000, "catalog": 5000, "execution": 120}
            }
        }}
    });
    let server = spawn_server(&config.to_string());
    let session_id = {
        let (status, body) = http_post(server.port, "/api/session", r#"{}"#);
        assert_eq!(status, 200, "session body: {body}");
        serde_json::from_str::<Value>(&body).expect("session JSON")["data"]["id"]
            .as_str()
            .expect("session id")
            .to_string()
    };
    for (uri, expected) in [
        ("test://error", "remote read exploded"),
        ("test://large", "exceeds"),
        ("test://slow", "timed out"),
    ] {
        let body = json!({"sessionID": session_id, "uri": uri}).to_string();
        let (status, response) = http_post(server.port, "/api/experimental/mcp/failing/app/resource", &body);
        assert_eq!(status, 400, "app resource {uri} body: {response}");
        assert!(response.contains(expected), "app resource {uri}: {response}");
    }
    let activate = json!({"id": "mcp:failing:error", "resume": false}).to_string();
    let (status, body) = http_post(server.port, &format!("/api/experimental/session/{session_id}/skill"), &activate);
    assert_eq!(status, 502, "error prompt skill body: {body}");
    assert!(
        body.contains("SkillLoadError") && body.contains("remote prompt exploded"),
        "body={body}"
    );
}
