//! Native plugin tools (`question`, `skill`, `todowrite`) prompt-loop
//! coverage against a real server process + local OpenAI-compatible mock.
//!
//! Upstream sources: `packages/core/src/tool/plugin/{question,skill,todo}.ts`,
//! `packages/core/src/form.ts`, and `packages/schema/src/{question,form}.ts`.

use serde_json::{Value, json};
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PORT: u16 = 14294;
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

fn merge_json_value(base: &mut Value, extra: &Value) {
    match (base, extra) {
        (Value::Object(base_map), Value::Object(extra_map)) => {
            for (key, value) in extra_map {
                if let Some(existing) = base_map.get_mut(key) {
                    merge_json_value(existing, value);
                } else {
                    base_map.insert(key.clone(), value.clone());
                }
            }
        }
        (base, extra) => *base = extra.clone(),
    }
}

fn start_server(mock_base_url: &str, extra_config: Value, setup: impl FnOnce(&std::path::Path)) -> Server {
    let serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let suffix = unique_suffix();
    let directory = std::env::temp_dir().join(format!("opencode-rust-native-tools-{suffix}"));
    std::fs::create_dir_all(&directory).expect("create test directory");
    setup(&directory);
    let mut config = json!({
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
        }
    });
    merge_json_value(&mut config, &extra_config);
    std::fs::write(directory.join("opencode.json"), config.to_string()).expect("write opencode.json");
    let db_path = std::env::temp_dir().join(format!("opencode-rust-native-tools-{suffix}.db"));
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

fn decode_chunked(mut body: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line_end = body.windows(2).position(|w| w == b"\r\n")?;
        let size_text = String::from_utf8_lossy(&body[..line_end]);
        let size = usize::from_str_radix(size_text.split(';').next()?.trim(), 16).ok()?;
        body = &body[line_end + 2..];
        if size == 0 {
            return Some(out);
        }
        if body.len() < size + 2 {
            return None;
        }
        out.extend_from_slice(&body[..size]);
        body = &body[size + 2..];
    }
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
        decode_chunked(body).unwrap_or_else(|| body.to_vec())
    } else if let Some(len) = header_value(&headers, "content-length").and_then(|v| v.parse::<usize>().ok()) {
        body[..body.len().min(len)].to_vec()
    } else {
        body.to_vec()
    };
    Ok((status, String::from_utf8_lossy(&decoded).into_owned()))
}

#[derive(Clone)]
struct MockRequest {
    body: String,
}

struct MockProvider {
    base_url: String,
    requests: Arc<Mutex<Vec<MockRequest>>>,
}

impl MockProvider {
    fn requests(&self) -> Vec<MockRequest> {
        self.requests.lock().unwrap_or_else(|err| err.into_inner()).clone()
    }
    fn request_body(&self, index: usize) -> Value {
        let requests = self.requests();
        let body = requests
            .get(index)
            .unwrap_or_else(|| panic!("mock request {index} missing"))
            .body
            .clone();
        serde_json::from_str(&body).unwrap_or_else(|err| panic!("request {index} is not JSON ({err}): {body}"))
    }
}

fn start_mock_provider(responses: Vec<Vec<String>>) -> MockProvider {
    let listener = TcpListener::bind((HOST, 0)).expect("bind mock provider");
    let port = listener.local_addr().expect("mock address").port();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let sink = requests.clone();
    std::thread::spawn(move || {
        for index in 0..responses.len().max(8) {
            let Ok((mut stream, _)) = listener.accept() else { continue };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let Some(body) = read_mock_body(&mut stream) else { continue };
            sink.lock().unwrap_or_else(|err| err.into_inner()).push(MockRequest { body });
            let parts = responses.get(index).cloned().unwrap_or_else(|| stop_response("fallback"));
            write_sse_response(&mut stream, &parts);
        }
    });
    MockProvider {
        base_url: format!("http://{HOST}:{port}"),
        requests,
    }
}

fn write_sse_response(stream: &mut TcpStream, parts: &[String]) {
    let _ =
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n");
    for text in parts {
        if write_http_chunk(stream, text.as_bytes()).is_err() {
            break;
        }
    }
    let _ = stream.write_all(b"0\r\n\r\n");
}

fn start_dynamic_mock_provider(handler: impl Fn(&Value) -> Vec<String> + Send + Sync + 'static) -> MockProvider {
    let listener = TcpListener::bind((HOST, 0)).expect("bind mock provider");
    let port = listener.local_addr().expect("mock address").port();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let sink = requests.clone();
    std::thread::spawn(move || {
        loop {
            let Ok((mut stream, _)) = listener.accept() else { continue };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let Some(body) = read_mock_body(&mut stream) else { continue };
            let parsed: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            sink.lock().unwrap_or_else(|err| err.into_inner()).push(MockRequest { body });
            let parts = handler(&parsed);
            write_sse_response(&mut stream, &parts);
        }
    });
    MockProvider {
        base_url: format!("http://{HOST}:{port}"),
        requests,
    }
}

fn read_mock_body(stream: &mut TcpStream) -> Option<String> {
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
    let length = head
        .split("\r\n")
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0);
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

fn sse(value: Value) -> String {
    format!("data: {value}\n\n")
}

fn tool_call_response(id: &str, name: &str, arguments: Value) -> Vec<String> {
    vec![
        sse(json!({"choices": [{"index": 0, "delta": {"tool_calls": [
            {"index": 0, "id": id, "type": "function", "function": {"name": name, "arguments": arguments.to_string()}}
        ]}}]})),
        sse(json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]})),
        "data: [DONE]\n\n".to_string(),
    ]
}

fn custom_tool_call_response(id: &str, name: &str, chunks: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    for (index, chunk) in chunks.iter().enumerate() {
        let call = if index == 0 {
            json!({
                "index": 0,
                "id": id,
                "type": "custom",
                "custom": {"name": name, "input": chunk}
            })
        } else {
            json!({"index": 0, "custom": {"input": chunk}})
        };
        out.push(sse(json!({"choices": [{"index": 0, "delta": {"tool_calls": [call]}}]})));
    }
    out.push(sse(json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]})));
    out.push("data: [DONE]\n\n".to_string());
    out
}

fn stop_response(text: &str) -> Vec<String> {
    vec![
        sse(json!({"choices": [{"index": 0, "delta": {"content": text}}]})),
        sse(json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]})),
        "data: [DONE]\n\n".to_string(),
    ]
}

fn create_session(server: &Server) -> String {
    let body = json!({"model": {"id": "mock-1", "providerID": "mock"}}).to_string();
    let (status, response) = http_request("POST", server.port, "/api/session", Some(&body));
    assert_eq!(status, 200, "POST /api/session body: {response}");
    let value: Value = serde_json::from_str(&response).expect("session response JSON");
    value["data"]["id"].as_str().expect("session id").to_string()
}

fn post_prompt(server: &Server, session_id: &str, text: &str) -> (u16, String) {
    let body = json!({"text": text}).to_string();
    http_request("POST", server.port, &format!("/api/session/{session_id}/prompt"), Some(&body))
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

fn wait_until(label: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if f() {
            return;
        }
        if Instant::now() >= deadline {
            panic!("{label}: timed out");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn assistant_messages(messages: &[Value]) -> Vec<&Value> {
    messages.iter().filter(|m| m["type"] == "assistant").collect()
}

#[test]
fn question_tool_creates_form_waits_and_projects_answers() {
    let mock = start_mock_provider(vec![
        tool_call_response(
            "call_question",
            "question",
            json!({"questions": [
                {"question": "What should happen?", "header": "Action", "options": [{"label": "Build", "description": "Build it"}]},
                {"question": "Which environment?", "header": "Environment", "options": [{"label": "Dev", "description": "Development"}], "multiple": true},
                {"question": "Anything else?", "header": "Optional", "options": []}
            ]}),
        ),
        stop_response("Done"),
    ]);
    let server = start_server(&mock.base_url, json!({}), |_| {});
    let session_id = create_session(&server);
    let (status, body) = post_prompt(&server, &session_id, "ask me");
    assert_eq!(status, 200, "prompt body: {body}");

    let mut form_id = String::new();
    wait_until("question form created", || {
        let (status, body) = http_request("GET", server.port, &format!("/api/session/{session_id}/form"), None);
        if status != 200 {
            return false;
        }
        let value: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        if let Some(data) = value["data"].as_array() {
            if let Some(first) = data.first() {
                assert_eq!(first["title"], "Questions");
                assert_eq!(first["metadata"]["kind"], "question");
                assert!(
                    first["metadata"]["tool"]["messageID"]
                        .as_str()
                        .is_some_and(|id| id.starts_with("msg_")),
                    "question metadata messageID: {first}"
                );
                assert_eq!(first["fields"][0]["key"], "q0");
                assert_eq!(first["fields"][0]["type"], "string");
                assert_eq!(first["fields"][0]["custom"], true);
                assert_eq!(first["fields"][1]["type"], "multiselect");
                form_id = first["id"].as_str().unwrap_or_default().to_string();
                return true;
            }
        }
        false
    });
    assert!(form_id.starts_with("frm_"), "form id: {form_id}");

    let reply = json!({"answer": {"q0": "Build", "q1": ["Dev"]}}).to_string();
    let (status, body) = http_request(
        "POST",
        server.port,
        &format!("/api/session/{session_id}/form/{form_id}/reply"),
        Some(&reply),
    );
    assert_eq!(status, 204, "form reply body: {body}");

    wait_until("question completed", || {
        let msgs = messages(&server, &session_id);
        assistant_messages(&msgs).iter().any(|m| m["finish"] == "stop")
    });
    let msgs = messages(&server, &session_id);
    let assistants = assistant_messages(&msgs);
    let tool = assistants[0]["content"]
        .as_array()
        .unwrap()
        .iter()
        .find(|part| part["type"] == "tool")
        .expect("question tool part");
    assert_eq!(tool["state"]["status"], "completed");
    assert_eq!(tool["state"]["metadata"]["answers"], json!([["Build"], ["Dev"], []]));
    assert_eq!(
        tool["state"]["content"][0]["text"],
        "User has answered your questions: \"What should happen?\"=\"Build\", \"Which environment?\"=\"Dev\", \"Anything else?\"=\"Unanswered\". You can now continue with the user's answers in mind."
    );

    let second = mock.request_body(1);
    let tool_messages: Vec<&Value> = second["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .collect();
    assert_eq!(tool_messages.len(), 1);
    assert!(
        tool_messages[0]["content"]
            .as_str()
            .unwrap_or_default()
            .contains("User has answered your questions: \"What should happen?\"=\"Build\", \"Which environment?\"=\"Dev\", \"Anything else?\"=\"Unanswered\"")
    );

    let (status, body) = http_request("GET", server.port, &format!("/api/session/{session_id}/form/{form_id}"), None);
    assert_eq!(status, 200, "form get body: {body}");
    let value: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(value["data"]["state"]["status"], "answered");
    assert_eq!(value["data"]["state"]["answer"]["q0"], "Build");
}

#[test]
fn question_tool_cancel_with_message_is_model_facing_failure() {
    let mock = start_mock_provider(vec![
        tool_call_response(
            "call_question",
            "question",
            json!({"questions": [
                {"question": "Continue?", "header": "Continue", "options": [{"label": "Yes", "description": "Continue"}]}
            ]}),
        ),
        stop_response("Okay"),
    ]);
    let server = start_server(&mock.base_url, json!({}), |_| {});
    let session_id = create_session(&server);
    let (status, _) = post_prompt(&server, &session_id, "ask");
    assert_eq!(status, 200);

    let mut form_id = String::new();
    wait_until("question form created", || {
        let (_, body) = http_request("GET", server.port, &format!("/api/session/{session_id}/form"), None);
        let value: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        if let Some(first) = value["data"].as_array().and_then(|arr| arr.first()) {
            form_id = first["id"].as_str().unwrap_or_default().to_string();
            return !form_id.is_empty();
        }
        false
    });
    let (status, _) = http_request(
        "DELETE",
        server.port,
        &format!("/api/session/{session_id}/form/{form_id}?message=No%20thanks"),
        None,
    );
    assert_eq!(status, 204);
    wait_until("question failure handled", || {
        let msgs = messages(&server, &session_id);
        assistant_messages(&msgs).iter().any(|m| m["finish"] == "stop")
    });
    let msgs = messages(&server, &session_id);
    let tool = assistant_messages(&msgs)[0]["content"]
        .as_array()
        .unwrap()
        .iter()
        .find(|part| part["type"] == "tool")
        .unwrap();
    assert_eq!(tool["state"]["status"], "error");
    assert_eq!(tool["state"]["error"]["type"], "tool.execution");
    assert_eq!(tool["state"]["error"]["message"], "No thanks");
    let second = mock.request_body(1);
    let tool_message = second["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "tool")
        .expect("tool result replayed");
    assert_eq!(tool_message["content"], "No thanks");
}

#[test]
fn skill_tool_loads_content_and_samples_files() {
    let mock = start_mock_provider(vec![
        tool_call_response("call_skill", "skill", json!({"id": "demo"})),
        stop_response("Skill applied"),
    ]);
    let server = start_server(&mock.base_url, json!({}), |dir| {
        let skill_dir = dir.join(".opencode/skills/demo");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: Demo Skill\ndescription: Demo\n---\n# Demo\n\nUse this body.\n",
        )
        .unwrap();
        std::fs::write(skill_dir.join("reference.md"), "ref").unwrap();
    });
    let session_id = create_session(&server);
    let (status, _) = post_prompt(&server, &session_id, "use skill");
    assert_eq!(status, 200);
    wait_until("skill completed", || {
        let msgs = messages(&server, &session_id);
        assistant_messages(&msgs).iter().any(|m| m["finish"] == "stop")
    });
    let msgs = messages(&server, &session_id);
    let tool = assistant_messages(&msgs)[0]["content"]
        .as_array()
        .unwrap()
        .iter()
        .find(|part| part["type"] == "tool")
        .unwrap();
    assert_eq!(tool["state"]["status"], "completed");
    assert_eq!(tool["state"]["metadata"]["name"], "Demo Skill");
    let expected_dir = server.directory.join(".opencode/skills/demo");
    assert_eq!(tool["state"]["metadata"]["directory"], expected_dir.display().to_string());
    let text = tool["state"]["content"][0]["text"].as_str().unwrap();
    assert!(
        text.starts_with("<skill_content name=\"Demo Skill\">\n# Skill: Demo Skill\n\n# Demo\n\nUse this body."),
        "{text}"
    );
    assert!(text.contains(&format!("Base directory for this skill: {}", expected_dir.display())));
    assert!(text.contains(&format!("<file>{}</file>", expected_dir.join("reference.md").display())));
    assert!(!text.contains("SKILL.md</file>"), "manifest excluded from sampled files: {text}");
    assert!(text.ends_with("</skill_files>\n</skill_content>"));
    let second = mock.request_body(1);
    let tool_message = second["messages"].as_array().unwrap().iter().find(|m| m["role"] == "tool").unwrap();
    assert!(
        tool_message["content"]
            .as_str()
            .unwrap()
            .contains("<skill_content name=\"Demo Skill\">")
    );
}

#[test]
fn todowrite_registers_when_flag_on_and_updates_metadata() {
    let mock = start_mock_provider(vec![
        tool_call_response(
            "call_todo",
            "todowrite",
            json!({"todos": [
                {"content": "Write tests", "status": "in_progress"},
                {"content": "Ship it", "status": "pending"},
                {"content": "Read the code", "status": "completed"},
                {"content": "Rewrite everything", "status": "cancelled"}
            ]}),
        ),
        stop_response("Done"),
    ]);
    let server = start_server(&mock.base_url, json!({"experimental": {"todo": true}}), |_| {});
    let session_id = create_session(&server);
    let (status, _) = post_prompt(&server, &session_id, "plan");
    assert_eq!(status, 200);
    wait_until("todo completed", || {
        let msgs = messages(&server, &session_id);
        assistant_messages(&msgs).iter().any(|m| m["finish"] == "stop")
    });
    let msgs = messages(&server, &session_id);
    let tool = assistant_messages(&msgs)[0]["content"]
        .as_array()
        .unwrap()
        .iter()
        .find(|part| part["type"] == "tool")
        .unwrap();
    assert_eq!(tool["state"]["status"], "completed");
    assert_eq!(
        tool["state"]["content"][0]["text"],
        "Todos updated: 1/4 completed, 1 in progress, 1 pending, 1 cancelled. In progress: \"Write tests\""
    );
    assert_eq!(tool["state"]["metadata"]["todos"].as_array().unwrap().len(), 4);
    let first = mock.request_body(0);
    let names: Vec<&str> = first["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["function"]["name"].as_str())
        .collect();
    assert!(names.contains(&"todowrite"), "todowrite offered with flag on: {names:?}");
}

#[test]
fn subagent_tool_spawns_child_and_delivers_background_result() {
    let mock = start_dynamic_mock_provider(|request| {
        let rendered = request.get("messages").map(Value::to_string).unwrap_or_default();
        if rendered.contains("background-result kind=\\\"subagent\\\"") || rendered.contains("background-result kind=\"subagent\"") {
            return stop_response("Parent noticed child");
        }
        if rendered.contains("You are a subagent spawned by another session.") {
            return stop_response("child final response");
        }
        let has_tool_message = request
            .get("messages")
            .and_then(Value::as_array)
            .is_some_and(|msgs| msgs.iter().any(|m| m["role"] == "tool"));
        if has_tool_message {
            return stop_response("Launching background");
        }
        tool_call_response(
            "call_subagent",
            "subagent",
            json!({"agent": "reviewer", "description": "Review task", "prompt": "do child work"}),
        )
    });
    let server = start_server(
        &mock.base_url,
        json!({"agents": {"reviewer": {"mode": "subagent", "description": "Reviewer"}}}),
        |_| {},
    );
    let parent_id = create_session(&server);
    let (status, body) = post_prompt(&server, &parent_id, "delegate work");
    assert_eq!(status, 200, "prompt body: {body}");
    wait_until("parent queued subagent request", || !mock.requests().is_empty());
    let first = mock.request_body(0);
    let subagent_description = first["tools"]
        .as_array()
        .and_then(|tools| tools.iter().find(|tool| tool["function"]["name"] == "subagent"))
        .and_then(|tool| tool.pointer("/function/description"))
        .and_then(Value::as_str)
        .unwrap_or("");
    assert!(
        subagent_description.contains("Available subagents:\n") && subagent_description.contains("- reviewer: Reviewer"),
        "available subagents appended to description: {subagent_description}"
    );

    let mut child_id = String::new();
    wait_until("parent got subagent tool result", || {
        let msgs = messages(&server, &parent_id);
        let assistants = assistant_messages(&msgs);
        if let Some(first) = assistants.first() {
            if let Some(tool) = first["content"]
                .as_array()
                .and_then(|parts| parts.iter().find(|part| part["type"] == "tool"))
            {
                if tool["state"]["status"] == "completed" {
                    child_id = tool["state"]["metadata"]["sessionID"].as_str().unwrap_or_default().to_string();
                    assert!(child_id.starts_with("ses_"), "child id: {child_id}");
                    assert_eq!(tool["state"]["metadata"]["status"], "running");
                    let text = tool["state"]["content"][0]["text"].as_str().unwrap_or("");
                    assert!(
                        text.contains(&format!("working in the background (sessionID: {child_id})")),
                        "{text}"
                    );
                    return true;
                }
            }
        }
        false
    });

    wait_until("parent received background result notice", || {
        let msgs = messages(&server, &parent_id);
        let has_notice = msgs
            .iter()
            .any(|m| m["type"] == "synthetic" && m["metadata"]["source"] == "subagent");
        let has_final = assistant_messages(&msgs)
            .iter()
            .any(|m| m["finish"] == "stop" && m.to_string().contains("Parent noticed child"));
        has_notice && has_final
    });
    let parent_msgs = messages(&server, &parent_id);
    let notice = parent_msgs
        .iter()
        .find(|m| m["type"] == "synthetic" && m["metadata"]["source"] == "subagent")
        .expect("synthetic background result notice");
    assert_eq!(notice["description"], "Review task");
    assert_eq!(notice["metadata"]["childID"], child_id);
    assert_eq!(notice["metadata"]["agent"], "reviewer");
    assert_eq!(notice["metadata"]["state"], "completed");
    assert_eq!(
        notice["text"],
        format!(
            "<background-result kind=\"subagent\" sessionID=\"{child_id}\" state=\"completed\" description=\"Review task\">\nchild final response\n</background-result>"
        )
    );

    let (status, body) = http_request("GET", server.port, &format!("/api/session/{child_id}"), None);
    assert_eq!(status, 200, "child session get body: {body}");
    let child: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(child["data"]["parentID"], parent_id);
    assert_eq!(child["data"]["title"], "Review task");
    assert_eq!(child["data"]["agent"], "reviewer");
    assert_eq!(child["data"]["model"]["providerID"], "mock");
    assert_eq!(child["data"]["model"]["id"], "mock-1");
    let child_msgs = messages(&server, &child_id);
    assert!(
        child_msgs
            .iter()
            .any(|m| m["type"] == "user" && m["text"] == "You are a subagent spawned by another session.\ndo child work")
    );
    assert!(
        child_msgs
            .iter()
            .any(|m| m["type"] == "assistant" && m["finish"] == "stop" && m.to_string().contains("child final response"))
    );

    // The provider saw the synthetic notice rendered as user context.
    let saw_notice = mock
        .requests()
        .iter()
        .any(|request| request.body.contains("background-result") && request.body.contains("Parent noticed child"));
    // `Parent noticed child` is our response, not request body; assert the
    // request that carried the notice existed.
    assert!(
        mock.requests()
            .iter()
            .any(|request| request.body.contains("<background-result kind=\\\"subagent\\\"")
                || request.body.contains("<background-result kind=\"subagent\"")),
        "provider request should carry the background-result notice (saw_notice={saw_notice})"
    );

    wait_until("subagent job completed", || {
        let (status, body) = http_request(
            "GET",
            server.port,
            &format!("/api/experimental/job?sessionID={parent_id}&kind=subagent"),
            None,
        );
        if status != 200 {
            return false;
        }
        let value: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        value["data"].as_array().is_some_and(|jobs| {
            jobs.iter().any(|job| {
                job["id"] == child_id && job["status"] == "completed" && job["description"] == "Review task" && job["agent"] == "reviewer"
            })
        })
    });
    // Synthetic inbox item was consumed by the wake.
    let (status, body) = http_request("GET", server.port, &format!("/api/session/{parent_id}/inbox"), None);
    assert_eq!(status, 200, "parent inbox body: {body}");
    let inbox: Value = serde_json::from_str(&body).unwrap();
    assert!(
        inbox["data"]
            .as_array()
            .is_some_and(|items| !items.iter().any(|item| item["type"] == "synthetic")),
        "synthetic notice consumed by wake: {inbox}"
    );
}

#[test]
fn subagent_tool_continuation_reuses_child_and_notifies_again() {
    let child_cell = Arc::new(Mutex::new(String::new()));
    let mock = start_dynamic_mock_provider({
        let child_cell = child_cell.clone();
        move |request| {
            let rendered = request.get("messages").map(Value::to_string).unwrap_or_default();
            let last = request
                .get("messages")
                .and_then(Value::as_array)
                .and_then(|msgs| msgs.last())
                .cloned()
                .unwrap_or(Value::Null);
            let last_text = last.get("content").and_then(Value::as_str).unwrap_or("");
            if last_text.contains("background-result")
                || last
                    .get("content")
                    .map(Value::to_string)
                    .unwrap_or_default()
                    .contains("background-result")
            {
                return stop_response("Parent saw notice");
            }
            if rendered.contains("You are a subagent spawned by another session.") {
                if rendered.contains("second child task") {
                    return stop_response("second child answer");
                }
                return stop_response("first child answer");
            }
            if last.get("role").and_then(Value::as_str) == Some("tool") {
                return stop_response("Parent done");
            }
            if last_text.contains("follow up child") {
                let child_id = child_cell.lock().unwrap().clone();
                return tool_call_response(
                    "call_subagent_followup",
                    "subagent",
                    json!({"agent": "reviewer", "description": "Follow up", "prompt": "second child task", "sessionID": child_id}),
                );
            }
            tool_call_response(
                "call_subagent",
                "subagent",
                json!({"agent": "reviewer", "description": "Child work", "prompt": "first child task"}),
            )
        }
    });
    let server = start_server(&mock.base_url, json!({"agents": {"reviewer": {"mode": "subagent"}}}), |_| {});
    let parent_id = create_session(&server);
    post_prompt(&server, &parent_id, "start child");
    wait_until("first child id", || {
        let msgs = messages(&server, &parent_id);
        if let Some(id) = assistant_messages(&msgs)
            .first()
            .and_then(|m| m["content"].as_array())
            .and_then(|parts| parts.iter().find(|part| part["type"] == "tool"))
            .and_then(|tool| tool.pointer("/state/metadata/sessionID"))
            .and_then(Value::as_str)
        {
            *child_cell.lock().unwrap() = id.to_string();
            return true;
        }
        false
    });
    let child_id = child_cell.lock().unwrap().clone();
    wait_until("first notice delivered and handled", || {
        let msgs = messages(&server, &parent_id);
        msgs.iter()
            .any(|m| m["type"] == "synthetic" && m.to_string().contains("first child answer"))
            && assistant_messages(&msgs)
                .iter()
                .any(|m| m.to_string().contains("Parent saw notice"))
    });
    let (status, body) = http_request("POST", server.port, &format!("/api/experimental/session/{parent_id}/wait"), None);
    assert_eq!(status, 204, "wait parent idle body: {body}");
    let (status, body) = post_prompt(&server, &parent_id, "follow up child");
    assert_eq!(status, 200, "follow up prompt body: {body}");
    wait_until("second child answer delivered", || {
        let msgs = messages(&server, &parent_id);
        msgs.iter().filter(|m| m["type"] == "synthetic").count() >= 2 && msgs.iter().any(|m| m.to_string().contains("second child answer"))
    });
    let parent_msgs = messages(&server, &parent_id);
    let notices: Vec<&Value> = parent_msgs
        .iter()
        .filter(|m| m["type"] == "synthetic" && m["metadata"]["source"] == "subagent")
        .collect();
    assert_eq!(notices.len(), 2, "two background results expected: {notices:#?}");
    assert_eq!(notices[1]["metadata"]["childID"], child_id, "reused child id");
    assert!(notices[1].to_string().contains("second child answer"));
}

#[test]
fn todowrite_hidden_when_flag_off() {
    let mock = start_mock_provider(vec![stop_response("No tools")]);
    let server = start_server(&mock.base_url, json!({}), |_| {});
    let session_id = create_session(&server);
    let (status, _) = post_prompt(&server, &session_id, "hi");
    assert_eq!(status, 200);
    wait_until("response done", || {
        let msgs = messages(&server, &session_id);
        assistant_messages(&msgs).iter().any(|m| m["finish"] == "stop")
    });
    let first = mock.request_body(0);
    let names: Vec<&str> = first["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["function"]["name"].as_str())
        .collect();
    assert!(!names.contains(&"todowrite"), "todowrite hidden by default: {names:?}");
    assert!(
        names.contains(&"question") && names.contains(&"skill"),
        "native tools offered: {names:?}"
    );
}

#[test]
fn patch_tool_applies_multi_file_edit_with_metadata() {
    let mock = start_mock_provider(vec![
        tool_call_response(
            "call_patch",
            "patch",
            json!({"patchText": "*** Begin Patch\n*** Add File: nested/created.txt\n+created\n*** Update File: existing.txt\n@@\n-before\n+after\n*** Delete File: obsolete.txt\n*** End Patch"}),
        ),
        stop_response("Patched"),
    ]);
    let server = start_server(
        &mock.base_url,
        json!({
            "experimental": {"full_codemode": false},
            "providers": {"mock": {"models": {"gpt-5": {"name": "Mock 1"}}}}
        }),
        |dir| {
            std::fs::write(dir.join("existing.txt"), "before\n").unwrap();
            std::fs::write(dir.join("obsolete.txt"), "remove\n").unwrap();
        },
    );
    let session_id = {
        let body = json!({"model": {"id": "gpt-5", "providerID": "mock"}}).to_string();
        let (status, response) = http_request("POST", server.port, "/api/session", Some(&body));
        assert_eq!(status, 200, "POST /api/session body: {response}");
        let value: Value = serde_json::from_str(&response).expect("session response JSON");
        value["data"]["id"].as_str().expect("session id").to_string()
    };
    let (status, _) = post_prompt(&server, &session_id, "apply patch");
    assert_eq!(status, 200);
    wait_until("patch completed", || {
        let msgs = messages(&server, &session_id);
        assistant_messages(&msgs).iter().any(|m| m["finish"] == "stop")
    });
    let msgs = messages(&server, &session_id);
    let tool = assistant_messages(&msgs)[0]["content"]
        .as_array()
        .unwrap()
        .iter()
        .find(|part| part["type"] == "tool")
        .expect("patch tool part");
    assert_eq!(tool["state"]["status"], "completed");
    assert_eq!(
        tool["state"]["content"][0]["text"],
        "Success. Updated the following files:\nA nested/created.txt\nM existing.txt\nD obsolete.txt"
    );
    let files = tool["state"]["metadata"]["files"].as_array().expect("metadata files");
    assert_eq!(files.len(), 3);
    assert_eq!(files[0]["file"], "nested/created.txt");
    assert_eq!(files[0]["status"], "added");
    assert_eq!(files[0]["additions"], 1);
    assert!(files[0]["patch"].as_str().unwrap().contains("+created"));
    assert_eq!(files[1]["file"], "existing.txt");
    assert_eq!(files[1]["status"], "modified");
    assert_eq!(files[1]["additions"], 1);
    assert_eq!(files[1]["deletions"], 1);
    assert!(files[1]["patch"].as_str().unwrap().contains("-before\n+after"));
    assert_eq!(files[2]["file"], "obsolete.txt");
    assert_eq!(files[2]["status"], "deleted");
    assert_eq!(files[2]["deletions"], 1);
    assert_eq!(
        std::fs::read_to_string(server.directory.join("nested/created.txt")).unwrap(),
        "created\n"
    );
    assert_eq!(std::fs::read_to_string(server.directory.join("existing.txt")).unwrap(), "after\n");
    assert!(!server.directory.join("obsolete.txt").exists());
    let first = mock.request_body(0);
    let names: Vec<&str> = first["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["function"]["name"].as_str())
        .collect();
    assert!(names.contains(&"patch"), "patch offered to provider: {names:?}");
    let second = mock.request_body(1);
    let tool_message = second["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "tool")
        .expect("patch result replayed");
    assert!(
        tool_message["content"]
            .as_str()
            .unwrap()
            .contains("Success. Updated the following files")
    );
}

#[test]
fn patch_tool_freeform_lark_custom_stream_executes_and_replays_custom_call() {
    let chunks = ["*** Begin Patch\n*** Add File: freeform.txt\n+hello\n", "*** End Patch"];
    let mock = start_mock_provider(vec![
        custom_tool_call_response("call_freeform_patch", "patch", &chunks),
        stop_response("Patched"),
    ]);
    let server = start_server(
        &mock.base_url,
        json!({
            "experimental": {"full_codemode": false},
            "providers": {
                "mock": {
                    "models": {
                        "gpt-5": {
                            "capabilities": {"tools": true, "freeform": ["lark"]}
                        }
                    }
                }
            }
        }),
        |_| {},
    );
    let session_id = {
        let body = json!({"model": {"id": "gpt-5", "providerID": "mock"}}).to_string();
        let (status, response) = http_request("POST", server.port, "/api/session", Some(&body));
        assert_eq!(status, 200, "POST /api/session body: {response}");
        let value: Value = serde_json::from_str(&response).expect("session response JSON");
        value["data"]["id"].as_str().expect("session id").to_string()
    };
    let (status, _) = post_prompt(&server, &session_id, "apply custom patch");
    assert_eq!(status, 200);
    wait_until("freeform patch completed", || {
        let msgs = messages(&server, &session_id);
        assistant_messages(&msgs).iter().any(|m| m["finish"] == "stop")
    });
    assert_eq!(std::fs::read_to_string(server.directory.join("freeform.txt")).unwrap(), "hello\n");

    let first = mock.request_body(0);
    let patch_tool = first["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["custom"]["name"] == "patch")
        .expect("patch offered as custom tool");
    assert_eq!(patch_tool["type"], json!("custom"));
    assert_eq!(patch_tool["custom"]["format"]["type"], json!("grammar"));
    assert_eq!(patch_tool["custom"]["format"]["grammar"]["syntax"], json!("lark"));
    assert!(
        patch_tool["custom"]["format"]["grammar"]["definition"]
            .as_str()
            .unwrap()
            .contains("*** Begin Patch")
    );

    let second = mock.request_body(1);
    let assistant = second["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "assistant" && message.get("tool_calls").is_some())
        .expect("assistant tool call replayed");
    assert_eq!(
        assistant["tool_calls"][0],
        json!({
            "id": "call_freeform_patch",
            "type": "custom",
            "custom": {"name": "patch", "input": chunks.concat()}
        })
    );
    let tool_message = second["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "tool")
        .expect("patch tool result replayed");
    assert!(
        tool_message["content"]
            .as_str()
            .unwrap()
            .contains("Success. Updated the following files:\nA freeform.txt")
    );
}
