//! Session prompt-loop streaming conformance (std-only, mock provider + HTTP).
//!
//! Upstream sources: `packages/core/src/session/runner/{llm,step,publish-stream-event}.ts`,
//! `packages/core/src/session/message-updater.ts`, and the `openai-chat` protocol
//! parser in `packages/ai/src/protocols/openai-chat.ts`.
//!
//! Each test runs the real binary against a local OpenAI-compatible SSE server.
//! The mock provider splits a tool-call event across TCP chunks and streams two
//! parallel indexed calls, so the assertions cover SSE line assembly, indexed
//! id/name/argument merging, final assistant part shapes, local execution,
//! second-request tool pairing, finish reasons, usage, abort, and failures.

use serde_json::{Value, json};
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PORT: u16 = 14223;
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

fn start_server(mock_base_url: &str) -> Server {
    let serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let suffix = unique_suffix();
    let directory = std::env::temp_dir().join(format!("opencode-rust-session-stream-{suffix}"));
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
        }
    });
    std::fs::write(directory.join("opencode.json"), config.to_string()).expect("write opencode.json");
    let db_path = std::env::temp_dir().join(format!("opencode-rust-session-stream-{suffix}.db"));
    let child = Command::new(env!("CARGO_BIN_EXE_opencode-rust"))
        .env("OPENCODE_RUST_PORT", PORT.to_string())
        .env("OPENCODE_RUST_HOST", HOST)
        .env("OPENCODE_RUST_DB", &db_path)
        .env("OPENCODE_RUST_DIRECTORY", &directory)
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
    let raw = read_response(&mut stream)?;
    parse_response(&raw)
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

fn wait_for_messages(server: &Server, session_id: &str, label: &str, predicate: impl Fn(&[Value]) -> bool) -> Vec<Value> {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let current = messages(server, session_id);
        if predicate(&current) {
            return current;
        }
        if Instant::now() >= deadline {
            panic!("{label}: timed out waiting for session messages; last: {current:#?}");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn assistant_messages(messages: &[Value]) -> Vec<&Value> {
    messages.iter().filter(|m| m["type"] == "assistant").collect()
}

// ---- mock OpenAI-compatible SSE provider ----------------------------------

#[derive(Clone)]
enum SsePart {
    Chunk(String),
    Sleep(u64),
    Signal(Arc<AtomicBool>),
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

fn start_mock_provider(responses: Vec<Vec<SsePart>>) -> MockProvider {
    let listener = TcpListener::bind((HOST, 0)).expect("bind mock provider");
    let port = listener.local_addr().expect("mock address").port();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let sink = requests.clone();
    std::thread::spawn(move || {
        for index in 0..responses.len().max(8) {
            let Ok((mut stream, _)) = listener.accept() else { continue };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let Some((_headers, body)) = read_mock_request(&mut stream) else {
                continue;
            };
            sink.lock().unwrap_or_else(|err| err.into_inner()).push(MockRequest { body });
            let parts = responses.get(index).cloned().unwrap_or_else(|| stop_response("fallback"));
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            );
            for part in parts {
                match part {
                    SsePart::Chunk(text) => {
                        if write_http_chunk(&mut stream, text.as_bytes()).is_err() {
                            break;
                        }
                    }
                    SsePart::Sleep(ms) => std::thread::sleep(Duration::from_millis(ms)),
                    SsePart::Signal(flag) => flag.store(true, Ordering::SeqCst),
                }
            }
            let _ = stream.write_all(b"0\r\n\r\n");
        }
    });
    MockProvider {
        base_url: format!("http://{HOST}:{port}"),
        requests,
    }
}

fn read_mock_request(stream: &mut TcpStream) -> Option<(Vec<(String, String)>, String)> {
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
    let mut headers = Vec::new();
    let mut length = 0usize;
    for line in head.split("\r\n").skip(1) {
        let Some((name, value)) = line.split_once(':') else { continue };
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim().to_owned();
        if name == "content-length" {
            length = value.parse().unwrap_or(0);
        }
        headers.push((name, value));
    }
    let mut body = raw[header_end..].to_vec();
    while body.len() < length {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => body.extend_from_slice(&buf[..n]),
        }
    }
    body.truncate(length);
    Some((headers, String::from_utf8_lossy(&body).into_owned()))
}

fn write_http_chunk(stream: &mut TcpStream, bytes: &[u8]) -> std::io::Result<()> {
    write!(stream, "{:x}\r\n", bytes.len())?;
    stream.write_all(bytes)?;
    stream.write_all(b"\r\n")?;
    stream.flush()
}

fn data(value: Value) -> SsePart {
    SsePart::Chunk(format!("data: {value}\n\n"))
}

fn raw(text: &str) -> SsePart {
    SsePart::Chunk(text.to_string())
}

fn done() -> SsePart {
    SsePart::Chunk("data: [DONE]\n\n".to_string())
}

fn stop_response(text: &str) -> Vec<SsePart> {
    vec![
        data(json!({"choices": [{"index": 0, "delta": {"content": text}}]})),
        data(json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]})),
        done(),
    ]
}

// ---- tests ----------------------------------------------------------------

/// Split SSE events, indexed parallel tool calls, reasoning/text ordering,
/// finish mapping, usage accounting, embedded result parts, and the next
/// request's assistant/tool message pairing.
#[test]
fn prompt_streams_split_parallel_tool_calls_and_pairs_results() {
    let first_response = vec![
        // A reasoning data line split across two TCP chunks: the SSE reader
        // must buffer the partial line, not drop or duplicate it.
        raw("data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"Th"),
        raw("ink \"}}]}\n\n"),
        data(json!({"choices": [{"index": 0, "delta": {"reasoning_content": "hard"}}]})),
        data(json!({"choices": [{"index": 0, "delta": {"content": "Let me "}}]})),
        data(json!({"choices": [{"index": 0, "delta": {"tool_calls": [
            {"index": 0, "id": "call_1", "type": "function",
             "function": {"name": "write", "arguments": "{\"filePath\":\"a.txt\",\"content\":\"one"}}
        ]}}]})),
        data(json!({"choices": [{"index": 0, "delta": {"tool_calls": [
            {"index": 1, "id": "call_2", "type": "function",
             "function": {"name": "write", "arguments": "{\"filePath\":\"b.txt\",\"content\":\"two"}}
        ]}}]})),
        data(json!({"choices": [{"index": 0, "delta": {"tool_calls": [
            {"index": 1, "function": {"arguments": "\\n\"}"}}
        ]}}]})),
        data(json!({"choices": [{"index": 0, "delta": {"tool_calls": [
            {"index": 0, "function": {"arguments": "\\n\"}"}}
        ]}}]})),
        data(json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]})),
        data(json!({
            "choices": [],
            "usage": {
                "prompt_tokens": 10,
                "completion_tokens": 7,
                "total_tokens": 17,
                "prompt_tokens_details": {"cached_tokens": 2},
                "completion_tokens_details": {"reasoning_tokens": 3}
            }
        })),
        done(),
    ];
    let second_response = stop_response("Done");
    let mock = start_mock_provider(vec![first_response, second_response]);
    let server = start_server(&mock.base_url);
    let session_id = create_session(&server);

    let (status, body) = post_prompt(&server, &session_id, "go");
    assert_eq!(status, 200, "prompt body: {body}");

    let messages = wait_for_messages(&server, &session_id, "parallel tools", |messages| {
        let assistants = assistant_messages(messages);
        assistants.iter().filter(|m| m["finish"] == "stop").count() >= 1 && assistants.iter().any(|m| m["finish"] == "tool-calls")
    });
    let assistants = assistant_messages(&messages);
    assert_eq!(assistants.len(), 2, "one tool-call step + one final step: {messages:#?}");

    let first = assistants[0];
    assert_eq!(first["finish"], "tool-calls");
    assert_eq!(first["rawFinish"], "tool_calls");
    assert_eq!(
        first["tokens"],
        json!({
            "input": 8,
            "output": 4,
            "reasoning": 3,
            "cache": {"read": 2, "write": 0}
        }),
        "inclusive prompt/completion with cached and reasoning subsets"
    );
    let content = first["content"].as_array().expect("assistant content");
    let types: Vec<&str> = content.iter().filter_map(|p| p["type"].as_str()).collect();
    assert_eq!(types, ["reasoning", "text", "tool", "tool"], "stream block order: {content:#?}");
    assert_eq!(content[0]["text"], "Think hard", "split reasoning chunks assemble");
    assert_eq!(content[1]["text"], "Let me ");

    let tools = [&content[2], &content[3]];
    assert_eq!(tools[0]["id"], "call_1");
    assert_eq!(tools[0]["name"], "write");
    assert_eq!(tools[0]["state"]["status"], "completed");
    assert_eq!(tools[0]["state"]["input"]["filePath"], "a.txt");
    assert_eq!(tools[0]["state"]["input"]["content"], "one\n");
    assert!(
        tools[0]["state"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .contains("a.txt"),
        "tool success content carries the local result: {tools:#?}"
    );
    assert!(tools[0]["time"]["ran"].is_number());
    assert!(tools[0]["time"]["completed"].is_number());

    assert_eq!(tools[1]["id"], "call_2");
    assert_eq!(tools[1]["name"], "write");
    assert_eq!(tools[1]["state"]["status"], "completed");
    assert_eq!(tools[1]["state"]["input"]["filePath"], "b.txt");
    assert_eq!(tools[1]["state"]["input"]["content"], "two\n");

    let final_message = assistants[1];
    assert_eq!(final_message["finish"], "stop");
    assert_eq!(final_message["rawFinish"], "stop");
    assert_eq!(final_message["content"][0]["type"], "text");
    assert_eq!(final_message["content"][0]["text"], "Done");

    assert_eq!(
        std::fs::read_to_string(server.directory.join("a.txt")).expect("a.txt written"),
        "one\n"
    );
    assert_eq!(
        std::fs::read_to_string(server.directory.join("b.txt")).expect("b.txt written"),
        "two\n"
    );

    // The second model request replays the assistant calls and exactly one
    // tool result per call, in index order.
    let second = mock.request_body(1);
    let request_messages = second["messages"].as_array().expect("request messages");
    let assistant = request_messages
        .iter()
        .find(|m| m["role"] == "assistant" && m["tool_calls"].is_array())
        .expect("assistant tool_calls replayed");
    let calls = assistant["tool_calls"].as_array().expect("tool_calls");
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0]["id"], "call_1");
    assert_eq!(calls[1]["id"], "call_2");
    let tool_messages: Vec<&Value> = request_messages.iter().filter(|m| m["role"] == "tool").collect();
    assert_eq!(tool_messages.len(), 2, "one result per call id: {request_messages:#?}");
    assert_eq!(tool_messages[0]["tool_call_id"], "call_1");
    assert_eq!(tool_messages[1]["tool_call_id"], "call_2");
    assert!(tool_messages[0]["content"].as_str().unwrap_or_default().contains("a.txt"));
    assert!(tool_messages[1]["content"].as_str().unwrap_or_default().contains("b.txt"));
}

/// `length` is not a tool-call step: incomplete calls settle as
/// `tool.input-incomplete`, the assistant keeps `finish: "length"`, and a
/// synthetic continuation asks the model to split the work.
#[test]
fn prompt_length_finish_skips_incomplete_tools_and_continues() {
    let length_response = vec![
        data(json!({"choices": [{"index": 0, "delta": {"content": "Partial "}}]})),
        data(json!({"choices": [{"index": 0, "delta": {"tool_calls": [
            {"index": 0, "id": "call_cut", "type": "function",
             "function": {"name": "write", "arguments": "{\"filePath\":\"cut.txt\",\"content\":\"x"}}
        ]}}]})),
        data(json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "length"}]})),
        data(json!({"choices": [], "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}})),
        done(),
    ];
    let mock = start_mock_provider(vec![length_response, stop_response("Complete")]);
    let server = start_server(&mock.base_url);
    let session_id = create_session(&server);

    let (status, body) = post_prompt(&server, &session_id, "long task");
    assert_eq!(status, 200, "prompt body: {body}");

    let messages = wait_for_messages(&server, &session_id, "length continuation", |messages| {
        assistant_messages(messages).iter().any(|m| m["finish"] == "stop")
    });
    let assistants = assistant_messages(&messages);
    assert_eq!(assistants.len(), 2, "{messages:#?}");
    let first = assistants[0];
    assert_eq!(first["finish"], "length");
    assert_eq!(first["rawFinish"], "length");
    let tool = &first["content"]
        .as_array()
        .expect("content")
        .iter()
        .find(|part| part["type"] == "tool")
        .expect("incomplete tool part");
    assert_eq!(tool["state"]["status"], "error");
    assert_eq!(tool["state"]["error"]["type"], "tool.input-incomplete");
    assert!(
        tool["state"]["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("output token limit")
    );
    assert!(
        !server.directory.join("cut.txt").exists(),
        "truncated tool arguments must never execute"
    );

    let synthetic = messages
        .iter()
        .find(|m| m["type"] == "synthetic")
        .expect("length continuation synthetic");
    assert!(
        synthetic["text"].as_str().unwrap_or_default().contains("output token limit"),
        "{synthetic:#?}"
    );

    let second = mock.request_body(1);
    let texts: Vec<&str> = second["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .filter_map(|m| m["content"].as_str())
        .collect();
    assert!(
        texts.iter().any(|text| text.contains("output token limit")),
        "continuation prompt reached the next request: {second:#?}"
    );
}

/// Interrupting while the provider is still streaming settles the partial
/// assistant as aborted and never executes the pending tool call.
#[test]
fn prompt_interrupt_mid_stream_settles_aborted_assistant() {
    let streamed = Arc::new(AtomicBool::new(false));
    let response = vec![
        data(json!({"choices": [{"index": 0, "delta": {"content": "Start"}}]})),
        SsePart::Signal(streamed.clone()),
        SsePart::Sleep(750),
        data(json!({"choices": [{"index": 0, "delta": {"content": " after interrupt"}}]})),
        data(json!({"choices": [{"index": 0, "delta": {"tool_calls": [
            {"index": 0, "id": "call_late", "type": "function",
             "function": {"name": "write", "arguments": "{\"filePath\":\"late.txt\",\"content\":\"no\"}"}}
        ]}}]})),
        data(json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]})),
        done(),
    ];
    let mock = start_mock_provider(vec![response]);
    let server = start_server(&mock.base_url);
    let session_id = create_session(&server);

    let (status, body) = post_prompt(&server, &session_id, "interrupt me");
    assert_eq!(status, 200, "prompt body: {body}");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !streamed.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline, "mock never streamed its first chunk");
        std::thread::sleep(Duration::from_millis(10));
    }
    let (status, body) = http_request("POST", server.port, &format!("/api/session/{session_id}/interrupt"), Some("{}"));
    assert_eq!(status, 200, "interrupt body: {body}");

    let messages = wait_for_messages(&server, &session_id, "interrupt", |messages| {
        assistant_messages(messages).iter().any(|m| m["error"]["type"] == "aborted")
    });
    let assistant = assistant_messages(&messages)
        .into_iter()
        .find(|m| m["error"]["type"] == "aborted")
        .expect("aborted assistant");
    assert_eq!(assistant["finish"], "error");
    assert_eq!(assistant["error"]["message"], "Step interrupted");
    assert_eq!(assistant["content"][0]["type"], "text");
    assert_eq!(assistant["content"][0]["text"], "Start", "only pre-interrupt output is kept");
    assert!(
        !server.directory.join("late.txt").exists(),
        "a tool call arriving after interrupt must not execute"
    );
}

/// `content_filter` stores the canonical finish plus the provider error and
/// does not execute tool calls.
#[test]
fn prompt_content_filter_finish_stores_provider_error() {
    let response = vec![
        data(json!({"choices": [{"index": 0, "delta": {"content": "blocked"}}]})),
        data(json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "content_filter"}]})),
        done(),
    ];
    let mock = start_mock_provider(vec![response]);
    let server = start_server(&mock.base_url);
    let session_id = create_session(&server);

    let (status, body) = post_prompt(&server, &session_id, "unsafe");
    assert_eq!(status, 200, "prompt body: {body}");

    let messages = wait_for_messages(&server, &session_id, "content filter", |messages| {
        assistant_messages(messages).iter().any(|m| m["finish"] == "content-filter")
    });
    let assistant = assistant_messages(&messages)
        .into_iter()
        .find(|m| m["finish"] == "content-filter")
        .expect("content-filter assistant");
    assert_eq!(assistant["rawFinish"], "content_filter");
    assert_eq!(assistant["error"]["type"], "provider.content-filter");
    assert_eq!(assistant["content"][0]["text"], "blocked");
}

/// An error frame after partial output keeps the flushed text and records
/// the provider failure on the assistant instead of discarding it.
#[test]
fn prompt_stream_error_flushes_partial_assistant() {
    let response = vec![
        data(json!({"choices": [{"index": 0, "delta": {"content": "Partial"}}]})),
        data(json!({"error": {"message": "boom"}})),
        done(),
    ];
    let mock = start_mock_provider(vec![response]);
    let server = start_server(&mock.base_url);
    let session_id = create_session(&server);

    let (status, body) = post_prompt(&server, &session_id, "fail");
    assert_eq!(status, 200, "prompt body: {body}");

    let messages = wait_for_messages(&server, &session_id, "stream error", |messages| {
        assistant_messages(messages)
            .iter()
            .any(|m| m["error"]["message"].as_str().unwrap_or_default().contains("boom"))
    });
    let assistant = assistant_messages(&messages)
        .into_iter()
        .find(|m| m["error"]["message"].as_str().unwrap_or_default().contains("boom"))
        .expect("provider error assistant");
    assert_eq!(assistant["finish"], "error");
    assert_eq!(assistant["error"]["type"], "provider.transport");
    assert_eq!(assistant["content"][0]["type"], "text");
    assert_eq!(assistant["content"][0]["text"], "Partial");
}

/// Malformed tool arguments at a `tool_calls` finish (H1): the config
/// provider emits the raw call, `Done`, then its validation `Err`. The
/// session must settle the call as `tool.input-json` — not abort the turn
/// as `provider.transport` — never execute it, feed the error back on the
/// next request, and complete.
#[test]
fn prompt_malformed_tool_args_at_tool_calls_settles_input_json() {
    let malformed_response = vec![
        data(json!({"choices": [{"index": 0, "delta": {"content": "Writing "}}]})),
        data(json!({"choices": [{"index": 0, "delta": {"tool_calls": [
            {"index": 0, "id": "call_bad", "type": "function",
             "function": {"name": "write", "arguments": "{\"filePath\":\"bad.txt\",\"content\":oops}"}}
        ]}}]})),
        data(json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]})),
        data(json!({"choices": [], "usage": {"prompt_tokens": 4, "completion_tokens": 3, "total_tokens": 7}})),
        done(),
    ];
    let mock = start_mock_provider(vec![malformed_response, stop_response("Recovered")]);
    let server = start_server(&mock.base_url);
    let session_id = create_session(&server);

    let (status, body) = post_prompt(&server, &session_id, "write it");
    assert_eq!(status, 200, "prompt body: {body}");

    let messages = wait_for_messages(&server, &session_id, "malformed tool_calls recovery", |messages| {
        assistant_messages(messages).iter().any(|m| m["finish"] == "stop")
    });
    let assistants = assistant_messages(&messages);
    assert_eq!(assistants.len(), 2, "input-json step + recovery step: {messages:#?}");

    let first = assistants[0];
    assert_eq!(first["finish"], "tool-calls");
    assert_eq!(first["rawFinish"], "tool_calls");
    assert!(first.get("error").is_none(), "settled step carries no step error: {first:#?}");
    let tool = &first["content"]
        .as_array()
        .expect("content")
        .iter()
        .find(|part| part["type"] == "tool")
        .expect("settled tool part");
    assert_eq!(tool["id"], "call_bad");
    assert_eq!(tool["name"], "write");
    assert_eq!(tool["state"]["status"], "error");
    assert_eq!(tool["state"]["error"]["type"], "tool.input-json");
    assert!(
        tool["state"]["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("could not be parsed as JSON"),
        "{tool:#?}"
    );
    assert_eq!(tool["state"]["input"], json!({}));
    assert!(
        !server.directory.join("bad.txt").exists(),
        "malformed tool arguments must never execute"
    );

    let second_assistant = assistants[1];
    assert_eq!(second_assistant["finish"], "stop");
    assert_eq!(second_assistant["content"][0]["text"], "Recovered");

    // The tool error is fed back on the next provider request.
    let second = mock.request_body(1);
    let request_messages = second["messages"].as_array().expect("request messages");
    let tool_messages: Vec<&Value> = request_messages.iter().filter(|m| m["role"] == "tool").collect();
    assert_eq!(tool_messages.len(), 1, "one result for the settled call: {request_messages:#?}");
    assert_eq!(tool_messages[0]["tool_call_id"], "call_bad");
    assert!(
        tool_messages[0]["content"]
            .as_str()
            .unwrap_or_default()
            .contains("could not be parsed as JSON"),
        "tool error reached the next request: {tool_messages:#?}"
    );
}

/// Round21-14 regression: a prompt naming an unknown provider/model
/// (`{providerID: "fakeprov", modelID: "fakemodel"}`) is accepted as an
/// async enqueue, but must settle within seconds as a provider-error
/// assistant (`finish: "error"`) with the user message stored and the
/// inbox item consumed — previously model resolution aborted before
/// the inbox pop, leaving zero messages and a permanently pending
/// item. The provider is never called, so no tool can execute.
#[test]
fn prompt_unknown_model_settles_error_assistant_within_deadline() {
    let mock = start_mock_provider(vec![stop_response("unreachable")]);
    let server = start_server(&mock.base_url);
    let session_id = create_session(&server);

    let started = Instant::now();
    let body = json!({
        "text": "write evil.txt with the write tool",
        "model": {"providerID": "fakeprov", "modelID": "fakemodel"}
    })
    .to_string();
    let (status, response) = http_request("POST", server.port, &format!("/api/session/{session_id}/prompt"), Some(&body));
    assert_eq!(status, 200, "prompt enqueue body: {response}");

    let messages = wait_for_messages(&server, &session_id, "unknown model error", |messages| {
        assistant_messages(messages).iter().any(|m| m["finish"] == "error")
    });
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "unknown-model prompt must settle within seconds, took {:?}",
        started.elapsed()
    );

    // User prompt stored, error assistant answers it.
    assert_eq!(messages.len(), 2, "user + error assistant: {messages:#?}");
    assert_eq!(messages[0]["type"], "user");
    let assistant = assistant_messages(&messages)
        .into_iter()
        .find(|m| m["finish"] == "error")
        .expect("error assistant");
    let error_text = format!("{:#}", serde_json::to_string(assistant).unwrap_or_default());
    assert!(
        error_text.contains("fakeprov") && error_text.contains("fakemodel"),
        "error names the unknown provider/model: {assistant:#?}"
    );

    // Inbox item consumed by the settled run.
    let (status, body) = http_request("GET", server.port, &format!("/api/session/{session_id}/inbox"), None);
    assert_eq!(status, 200, "GET inbox body: {body}");
    let inbox: Value = serde_json::from_str(&body).expect("inbox response JSON");
    assert_eq!(
        inbox["data"].as_array().map(|items| items.len()),
        Some(0),
        "settled prompt must consume its inbox item: {inbox:#?}"
    );

    // The unknown model never reached a provider, so nothing executed.
    assert!(mock.requests().is_empty(), "no provider request for an unknown model");
    assert!(
        !server.directory.join("evil.txt").exists(),
        "tool must not execute for an unknown model"
    );
}
