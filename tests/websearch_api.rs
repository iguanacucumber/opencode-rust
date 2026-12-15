//! Black-box HTTP tests for the location-scoped web search routes:
//! `GET /api/websearch/provider` (`websearch.providers`) and
//! `POST /api/websearch` (`websearch.query`).
//!
//! Each test drives the real binary and an offline local mock HTTP server; no
//! external credentials or network access are required.

use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const HOST: &str = "127.0.0.1";

fn unique_suffix() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("{}-{nanos}-{counter}", std::process::id())
}

fn free_port() -> u16 {
    TcpListener::bind((HOST, 0))
        .expect("bind ephemeral port")
        .local_addr()
        .unwrap()
        .port()
}

// ---- opencode-rust fixture -------------------------------------------------

struct Server {
    child: Child,
    port: u16,
    directory: PathBuf,
    db_path: PathBuf,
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

fn start_server(config: Value) -> Server {
    let suffix = unique_suffix();
    let directory = std::env::temp_dir().join(format!("opencode-rust-websearch-{suffix}"));
    std::fs::create_dir_all(&directory).expect("create test directory");
    std::fs::write(directory.join("opencode.json"), config.to_string()).expect("write opencode.json");
    let db_path = std::env::temp_dir().join(format!("opencode-rust-websearch-{suffix}.db"));
    let empty_global = directory.join("no-global-config");
    let empty_system = directory.join("no-system-config");
    let port = free_port();
    let mut command = Command::new(env!("CARGO_BIN_EXE_opencode-rust"));
    command
        .env("OPENCODE_RUST_PORT", port.to_string())
        .env("OPENCODE_RUST_HOST", HOST)
        .env("OPENCODE_RUST_DB", &db_path)
        .env("OPENCODE_RUST_DIRECTORY", &directory)
        .env("OPENCODE_RUST_GLOBAL_CONFIG_DIR", &empty_global)
        .env("OPENCODE_RUST_SYSTEM_CONFIG_DIR", &empty_system)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for name in [
        "EXA_API_KEY",
        "FIRECRAWL_API_KEY",
        "PARALLEL_API_KEY",
        "TAVILY_API_KEY",
        "TINYFISH_API_KEY",
        "OPENCODE_RUST_WEBSEARCH_TEST_MISSING_KEY",
        "EXA_ENDPOINT",
        "EXA_BASE_URL",
        "FIRECRAWL_ENDPOINT",
        "FIRECRAWL_BASE_URL",
        "PARALLEL_ENDPOINT",
        "PARALLEL_BASE_URL",
        "TAVILY_ENDPOINT",
        "TAVILY_BASE_URL",
        "TINYFISH_ENDPOINT",
        "TINYFISH_BASE_URL",
        "OPENCODE_RUST_WEBSEARCH_EXA_ENDPOINT",
        "OPENCODE_RUST_WEBSEARCH_EXA_BASE_URL",
        "OPENCODE_RUST_WEBSEARCH_FIRECRAWL_ENDPOINT",
        "OPENCODE_RUST_WEBSEARCH_FIRECRAWL_BASE_URL",
        "OPENCODE_RUST_WEBSEARCH_PARALLEL_ENDPOINT",
        "OPENCODE_RUST_WEBSEARCH_PARALLEL_BASE_URL",
        "OPENCODE_RUST_WEBSEARCH_TAVILY_ENDPOINT",
        "OPENCODE_RUST_WEBSEARCH_TAVILY_BASE_URL",
        "OPENCODE_RUST_WEBSEARCH_TINYFISH_ENDPOINT",
        "OPENCODE_RUST_WEBSEARCH_TINYFISH_BASE_URL",
    ] {
        command.env_remove(name);
    }
    let child = command.spawn().expect("spawn opencode-rust");
    let mut server = Server {
        child,
        port,
        directory,
        db_path,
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

    fn set_config(&self, config: &Value) {
        std::fs::write(self.directory.join("opencode.json"), config.to_string()).expect("rewrite opencode.json");
    }
}

// ---- tiny HTTP client ------------------------------------------------------

fn http_request(method: &str, port: u16, path: &str, body: Option<&str>) -> (u16, String) {
    try_http_request(method, port, path, body).unwrap_or_else(|err| panic!("{method} {path} failed: {err}"))
}

fn json_request(method: &str, port: u16, path: &str, body: Option<&str>) -> (u16, Value, String) {
    let (status, raw) = http_request(method, port, path, body);
    let parsed = serde_json::from_str(&raw).unwrap_or_else(|_| panic!("{method} {path} returned non-JSON: {raw}"));
    (status, parsed, raw)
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

// ---- local mock websearch provider ----------------------------------------

#[derive(Debug, Clone)]
struct MockRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Value,
}

struct MockResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl MockResponse {
    fn json(body: Value) -> Self {
        Self {
            status: 200,
            headers: vec![("Content-Type".to_string(), "application/json".to_string())],
            body: body.to_string(),
        }
    }

    fn text(content_type: &str, body: impl Into<String>) -> Self {
        Self {
            status: 200,
            headers: vec![("Content-Type".to_string(), content_type.to_string())],
            body: body.into(),
        }
    }
}

struct MockServer {
    port: u16,
    requests: Arc<Mutex<Vec<MockRequest>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockServer {
    fn start(handler: impl Fn(&MockRequest) -> MockResponse + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind((HOST, 0)).expect("bind mock server");
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).expect("nonblocking mock listener");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_requests = requests.clone();
        let thread_stop = stop.clone();
        let handler = Arc::new(handler);
        let handle = std::thread::spawn(move || {
            while !thread_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let Some(request) = read_mock_request(&mut stream) else {
                            continue;
                        };
                        let response = handler(&request);
                        thread_requests.lock().unwrap_or_else(|e| e.into_inner()).push(request);
                        let _ = write_mock_response(&mut stream, &response);
                    }
                    Err(err) if err.kind() == ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(10)),
                    Err(_) => break,
                }
            }
        });
        Self {
            port,
            requests,
            stop,
            handle: Some(handle),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{HOST}:{}{}", self.port, path)
    }

    fn requests(&self) -> Vec<MockRequest> {
        self.requests.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect((HOST, self.port));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn read_mock_request(stream: &mut TcpStream) -> Option<MockRequest> {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let header_end = loop {
        match stream.read(&mut buf) {
            Ok(0) => return None,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
            Err(_) => return None,
        }
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let headers_text = String::from_utf8_lossy(&raw[..header_end - 4]).into_owned();
    let mut lines = headers_text.lines();
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((key, value)) = line.split_once(':') {
            headers.insert(key.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let content_length = headers
        .get("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    while raw.len() < header_end + content_length {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
            Err(_) => break,
        }
    }
    let body_bytes = &raw[header_end..raw.len().min(header_end + content_length)];
    let body = serde_json::from_slice::<Value>(body_bytes).unwrap_or(Value::Null);
    Some(MockRequest {
        method,
        path,
        headers,
        body,
    })
}

fn write_mock_response(stream: &mut TcpStream, response: &MockResponse) -> std::io::Result<()> {
    let mut raw = format!(
        "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        response.status,
        if response.status == 200 { "OK" } else { "Error" },
        response.body.len()
    );
    for (key, value) in &response.headers {
        raw.push_str(&format!("{key}: {value}\r\n"));
    }
    raw.push_str("\r\n");
    raw.push_str(&response.body);
    stream.write_all(raw.as_bytes())
}

fn provider_ids(body: &Value) -> Vec<&str> {
    body["data"]
        .as_array()
        .expect("provider data array")
        .iter()
        .map(|item| item["id"].as_str().expect("provider id"))
        .collect()
}

const DDG_FIXTURE: &str = r#"<html><body>
<div class="result results_links web-result">
<h2 class="result__title"><a rel="nofollow" class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Frust-lang.org%2F&amp;rut=1">Rust Programming Language</a></h2>
<a class="result__snippet" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Frust-lang.org%2F&amp;rut=1"><b>Rust</b> is fast &amp; safe</a>
</div>
<div class="result results_links web-result">
<h2 class="result__title"><a class="result__a" href="https://example.com/direct">Direct Result</a></h2>
</div>
</body></html>"#;

// ---- tests -----------------------------------------------------------------

#[test]
fn providers_builtin_inventory_and_location_shape() {
    let server = start_server(json!({}));
    let (status, body, raw) = json_request("GET", server.port, "/api/websearch/provider", None);
    assert_eq!(status, 200, "GET /api/websearch/provider body: {raw}");
    assert_eq!(body["location"]["directory"], json!(server.directory.display().to_string()));
    assert_eq!(
        body["data"],
        json!([
            {"id": "exa", "name": "Exa"},
            {"id": "firecrawl", "name": "Firecrawl"},
            {"id": "parallel", "name": "Parallel"},
            {"id": "tavily", "name": "Tavily"},
            {"id": "tinyfish", "name": "TinyFish"},
        ])
    );
    // Located response has exactly `location` and `data` at the top level.
    assert_eq!(body.as_object().unwrap().len(), 2);

    // Configured providers are added to the inventory; names are sorted.
    server.set_config(&json!({
        "websearch": {
            "providers": {
                "acme": {"name": "Acme Search", "type": "duckduckgo", "endpoint": "http://127.0.0.1:9/html/"}
            }
        }
    }));
    let (status, body, raw) = json_request("GET", server.port, "/api/websearch/provider", None);
    assert_eq!(status, 200, "configured GET /api/websearch/provider body: {raw}");
    assert_eq!(
        provider_ids(&body),
        vec!["acme", "exa", "firecrawl", "parallel", "tavily", "tinyfish"]
    );
    assert_eq!(body["data"][0], json!({"id": "acme", "name": "Acme Search"}));
}

#[test]
fn policy_filters_provider_inventory_and_denied_query_errors() {
    let server = start_server(json!({}));
    server.set_config(&json!({
        "policies": [{"action": "websearch.use", "resource": "tavily", "effect": "deny"}]
    }));
    let (status, body, _) = json_request("GET", server.port, "/api/websearch/provider", None);
    assert_eq!(status, 200);
    assert_eq!(provider_ids(&body), vec!["exa", "firecrawl", "parallel", "tinyfish"]);

    let (status, body, raw) = json_request(
        "POST",
        server.port,
        "/api/websearch",
        Some(r#"{"query":"rust","providerID":"tavily"}"#),
    );
    assert_eq!(status, 400, "denied provider query body: {raw}");
    assert_eq!(
        body,
        json!({
            "_tag": "InvalidRequestError",
            "message": "Web search provider not found: tavily",
            "kind": "websearch_provider_not_found",
            "field": "providerID"
        })
    );

    // `integration.use` also removes the provider (all builtins share their id).
    server.set_config(&json!({
        "policies": [{"action": "integration.use", "resource": "tinyfish", "effect": "deny"}]
    }));
    let (status, body, _) = json_request("GET", server.port, "/api/websearch/provider", None);
    assert_eq!(status, 200);
    assert_eq!(provider_ids(&body), vec!["exa", "firecrawl", "parallel", "tavily"]);

    // Deny-all: empty inventory, ProviderRequired without an explicit provider,
    // ProviderNotFound with one.
    server.set_config(&json!({
        "policies": [{"action": "websearch.use", "resource": "*", "effect": "deny"}]
    }));
    let (status, body, _) = json_request("GET", server.port, "/api/websearch/provider", None);
    assert_eq!(status, 200);
    assert_eq!(body["data"], json!([]));

    let (status, body, raw) = json_request("POST", server.port, "/api/websearch", Some(r#"{"query":"rust"}"#));
    assert_eq!(status, 400, "deny-all query body: {raw}");
    assert_eq!(
        body,
        json!({
            "_tag": "InvalidRequestError",
            "message": "Web search provider is required",
            "kind": "websearch_provider_required",
            "field": "providerID"
        })
    );
    let (status, body, _) = json_request(
        "POST",
        server.port,
        "/api/websearch",
        Some(r#"{"query":"rust","providerID":"exa"}"#),
    );
    assert_eq!(status, 400);
    assert_eq!(body["kind"], json!("websearch_provider_not_found"));
}

#[test]
fn query_validation_and_disabled_error_shapes() {
    let server = start_server(json!({"websearch": false}));
    let (status, body, raw) = json_request("POST", server.port, "/api/websearch", Some(r#"{"query":"rust"}"#));
    assert_eq!(status, 400, "disabled query body: {raw}");
    assert_eq!(
        body,
        json!({
            "_tag": "InvalidRequestError",
            "message": "Web search is disabled",
            "kind": "websearch_disabled"
        })
    );
    // Disabled selection leaves the inventory visible but denies explicit providers too.
    let (status, body, _) = json_request("GET", server.port, "/api/websearch/provider", None);
    assert_eq!(status, 200);
    assert_eq!(provider_ids(&body).len(), 5);
    let (status, body, _) = json_request(
        "POST",
        server.port,
        "/api/websearch",
        Some(r#"{"query":"rust","providerID":"tavily"}"#),
    );
    assert_eq!(status, 400);
    assert_eq!(body["kind"], json!("websearch_disabled"));

    // Validation errors are 400 InvalidRequestError{kind:"Payload"}.
    server.set_config(&json!({}));
    for body in [
        "not json",
        r#"[]"#,
        r#"{}"#,
        r#"{"query":1}"#,
        r#"{"query":"x","providerID":7}"#,
        r#"{"query":"x","extra":true}"#,
    ] {
        let (status, parsed, raw) = json_request("POST", server.port, "/api/websearch", Some(body));
        assert_eq!(status, 400, "invalid payload {body} response: {raw}");
        assert_eq!(parsed["_tag"], json!("InvalidRequestError"), "payload tag for {body}");
        assert_eq!(parsed["kind"], json!("Payload"), "payload kind for {body}");
        assert!(parsed["message"].as_str().is_some_and(|m| !m.is_empty()));
    }

    let (status, body, raw) = json_request(
        "POST",
        server.port,
        "/api/websearch",
        Some(r#"{"query":"rust","providerID":"missing"}"#),
    );
    assert_eq!(status, 400, "unknown provider body: {raw}");
    assert_eq!(
        body,
        json!({
            "_tag": "InvalidRequestError",
            "message": "Web search provider not found: missing",
            "kind": "websearch_provider_not_found",
            "field": "providerID"
        })
    );
}

#[test]
fn mocked_tavily_search_returns_located_results_and_credentials_shape() {
    let mock = MockServer::start(|request| {
        if request.path == "/search" {
            MockResponse::json(json!({
                "query": "rust lang",
                "results": [
                    {
                        "url": "https://rust-lang.org",
                        "title": "Rust Programming Language",
                        "content": "Rust documentation",
                        "score": 0.99
                    }
                ]
            }))
        } else {
            MockResponse::json(json!({
                "results": [
                    {
                        "url": "https://keyless.example",
                        "title": "Keyless Result",
                        "content": "No key needed"
                    }
                ]
            }))
        }
    });
    let server = start_server(json!({
        "websearch": {
            "provider": "tavily",
            "providers": {
                "tavily": {"endpoint": mock.url("/search"), "apiKey": "tavily-secret"}
            }
        }
    }));
    let (status, body, raw) = json_request("POST", server.port, "/api/websearch", Some(r#"{"query":"rust lang"}"#));
    assert_eq!(status, 200, "tavily query body: {raw}");
    assert_eq!(body["location"]["directory"], json!(server.directory.display().to_string()));
    assert_eq!(
        body["data"],
        json!({
            "providerID": "tavily",
            "results": [
                {
                    "url": "https://rust-lang.org",
                    "title": "Rust Programming Language",
                    "content": "Rust documentation",
                    "time": {}
                }
            ]
        })
    );
    let requests = mock.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/search");
    assert_eq!(
        request.headers.get("authorization").map(String::as_str),
        Some("Bearer tavily-secret")
    );
    assert_eq!(request.headers.get("x-client-name").map(String::as_str), Some("opencode2"));
    assert_eq!(
        request.body,
        json!({
            "query": "rust lang",
            "search_depth": "basic",
            "chunks_per_source": 3,
            "max_results": 8
        })
    );

    // Keyless mode omits Authorization and sends X-Tavily-Access-Mode.
    server.set_config(&json!({
        "websearch": {
            "providers": {"tavily": {"endpoint": mock.url("/keyless")}}
        }
    }));
    let (status, body, raw) = json_request(
        "POST",
        server.port,
        "/api/websearch",
        Some(r#"{"query":"keyless","providerID":"tavily"}"#),
    );
    assert_eq!(status, 200, "keyless tavily query body: {raw}");
    assert_eq!(body["data"]["providerID"], json!("tavily"));
    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    let keyless = &requests[1];
    assert_eq!(keyless.headers.get("authorization"), None);
    assert_eq!(keyless.headers.get("x-tavily-access-mode").map(String::as_str), Some("keyless"));
}

#[test]
fn mocked_exa_mcp_search_parses_sse_results() {
    let mock = MockServer::start(|request| {
        let result = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "content": [{
                    "type": "text",
                    "text": "Title: Effect\nURL: https://effect.website\nPublished: 2026-07-25T00:00:00.000Z\nAuthor: N/A\nHighlights:\nEffect documentation"
                }]
            }
        });
        MockResponse::text("text/event-stream", format!("event: message\ndata: {}\n\n", result))
    });
    let server = start_server(json!({
        "websearch": {
            "provider": "exa",
            "providers": {
                "exa": {"endpoint": mock.url("/mcp"), "apiKey": "exa secret"}
            }
        }
    }));
    let (status, body, raw) = json_request(
        "POST",
        server.port,
        "/api/websearch",
        Some(r#"{"query":"effect typescript","providerID":"exa"}"#),
    );
    assert_eq!(status, 200, "exa query body: {raw}");
    assert_eq!(
        body["data"],
        json!({
            "providerID": "exa",
            "results": [{
                "url": "https://effect.website",
                "title": "Effect",
                "content": "Effect documentation",
                "time": {"published": 1_784_937_600_000i64}
            }]
        })
    );
    let requests = mock.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/mcp?exaApiKey=exa+secret");
    assert_eq!(request.body["method"], json!("tools/call"));
    assert_eq!(
        request.body["params"],
        json!({
            "name": "web_search_exa",
            "arguments": {"query": "effect typescript", "numResults": 8}
        })
    );
}

#[test]
fn mocked_duckduckgo_search_and_missing_explicit_credentials() {
    let mock = MockServer::start(|request| {
        if request.method == "GET" && request.path.starts_with("/ddg") {
            MockResponse::text("text/html", DDG_FIXTURE)
        } else {
            MockResponse::json(json!({
                "results": [{"url": "https://should-not-run", "title": "Bad", "content": "Bad"}]
            }))
        }
    });
    let server = start_server(json!({
        "websearch": {
            "provider": "acme",
            "providers": {
                "acme": {
                    "name": "Acme Search",
                    "type": "duckduckgo",
                    "endpoint": mock.url("/ddg")
                },
                "needskey": {
                    "name": "Needs Key",
                    "type": "tavily",
                    "endpoint": mock.url("/needskey/search"),
                    "apiKey": "{env:OPENCODE_RUST_WEBSEARCH_TEST_MISSING_KEY}"
                }
            }
        }
    }));
    let (status, body, raw) = json_request(
        "POST",
        server.port,
        "/api/websearch",
        Some(r#"{"query":"rust lang","providerID":"acme"}"#),
    );
    assert_eq!(status, 200, "duckduckgo query body: {raw}");
    assert_eq!(
        body["data"]["results"],
        json!([
            {
                "url": "https://rust-lang.org/",
                "title": "Rust Programming Language",
                "content": "Rust is fast & safe",
                "time": {}
            },
            {
                "url": "https://example.com/direct",
                "title": "Direct Result",
                "time": {}
            }
        ])
    );
    let requests = mock.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].path, "/ddg?q=rust+lang");

    // Explicitly configured missing env credential: 503 ServiceUnavailableError,
    // no request to the provider endpoint, secret placeholder never echoed.
    let (status, body, raw) = json_request(
        "POST",
        server.port,
        "/api/websearch",
        Some(r#"{"query":"rust","providerID":"needskey"}"#),
    );
    assert_eq!(status, 503, "missing credential query body: {raw}");
    assert_eq!(
        body,
        json!({
            "_tag": "ServiceUnavailableError",
            "message": "Web search request failed: needskey",
            "service": "needskey"
        })
    );
    assert_eq!(mock.requests().len(), 1, "missing credential must not call provider");
    assert!(!raw.contains("OPENCODE_RUST_WEBSEARCH_TEST_MISSING_KEY"));
}
