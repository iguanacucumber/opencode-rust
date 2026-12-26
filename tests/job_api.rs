//! Black-box HTTP tests for `/api/experimental/job` and the background-work
//! wiring (shell, subagent, video, session.background). Std-only harness
//! matching the other official test files, with serde_json for assertions.

use serde_json::{Value, json};
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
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

fn start_server() -> Server {
    start_server_with_env(&[])
}

fn start_server_with_env(env_overrides: &[(&str, &str)]) -> Server {
    let serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let suffix = unique_suffix();
    let directory = std::env::temp_dir().join(format!("opencode-rust-job-api-{suffix}"));
    std::fs::create_dir_all(&directory).expect("create temp directory");
    let db_path = std::env::temp_dir().join(format!("opencode-rust-job-api-{suffix}.db"));
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_opencode-rust"));
    cmd.env("OPENCODE_RUST_PORT", PORT.to_string())
        .env("OPENCODE_RUST_HOST", HOST)
        .env("OPENCODE_RUST_DB", &db_path)
        .env("OPENCODE_RUST_DIRECTORY", &directory)
        .env("XDG_DATA_HOME", directory.join(".data"))
        .env_remove("OPENCODE_RUST_PASSWORD")
        .env_remove("OPENCODE_SERVER_PASSWORD")
        .env_remove("OPENCODE_PASSWORD")
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("OPENROUTER_API_KEY")
        .env_remove("OPENROUTER_BASE_URL")
        .env_remove("XAI_API_KEY")
        .env_remove("GOOGLE_API_KEY")
        .env_remove("GEMINI_API_KEY")
        .env_remove("OPENCODE_API_KEY")
        .env_remove("OPENCODE_GO_API_KEY");
    for (key, value) in env_overrides {
        cmd.env(key, value);
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    let child = cmd.spawn().expect("spawn opencode-rust binary");
    let mut server = Server {
        child,
        port: PORT,
        directory,
        db_path,
        _serial: serial,
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match server.child.try_wait() {
            Ok(Some(status)) => panic!("opencode-rust exited early with {status}"),
            Ok(None) => {}
            Err(err) => panic!("failed to poll opencode-rust child: {err}"),
        }
        if let Ok(resp) = try_request(server.port, "GET", "/api/info", None) {
            if resp.status == 200 {
                return server;
            }
        }
        if Instant::now() >= deadline {
            panic!("opencode-rust did not answer GET /api/info within 5s");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[derive(Debug)]
struct Response {
    status: u16,
    body: String,
}

impl Response {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|err| panic!("body is not JSON ({err}): {}", self.body))
    }
}

fn http_request(port: u16, method: &str, path: &str, body: Option<&str>) -> Response {
    try_request(port, method, path, body).unwrap_or_else(|err| panic!("{method} {path} failed: {err}"))
}

fn post_json(port: u16, path: &str, body: &str) -> Response {
    http_request(port, "POST", path, Some(body))
}

fn get(port: u16, path: &str) -> Response {
    http_request(port, "GET", path, None)
}

fn try_request(port: u16, method: &str, path: &str, body: Option<&str>) -> std::io::Result<Response> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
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
        if key.trim().eq_ignore_ascii_case(name) {
            Some(value.trim().to_string())
        } else {
            None
        }
    })
}

fn is_chunked(headers: &str) -> bool {
    header_value(headers, "transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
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

fn parse_response(raw: &[u8]) -> std::io::Result<Response> {
    let invalid = || std::io::Error::new(ErrorKind::InvalidData, "malformed HTTP response");
    let (header_end, sep_len) = find_header_end(raw).ok_or_else(invalid)?;
    let headers_text = String::from_utf8_lossy(&raw[..header_end]).into_owned();
    let status_line = headers_text.lines().next().ok_or_else(invalid)?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|t| t.parse().ok())
        .ok_or_else(invalid)?;
    let body = &raw[header_end + sep_len..];
    let decoded = if is_chunked(&headers_text) {
        decode_chunked(body).unwrap_or_else(|| body.to_vec())
    } else if let Some(len) = content_length(&headers_text) {
        body[..body.len().min(len)].to_vec()
    } else {
        body.to_vec()
    };
    Ok(Response {
        status,
        body: String::from_utf8_lossy(&decoded).into_owned(),
    })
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
        }
    }
}

fn create_session(port: u16, body: &str) -> (String, Value) {
    let resp = post_json(port, "/api/session", body);
    assert_eq!(resp.status, 200, "POST /api/session body: {}", resp.body);
    let value = resp.json();
    let id = value["data"]["id"].as_str().expect("created session id").to_owned();
    (id, value)
}

fn jobs(port: u16, query: &str) -> Vec<Value> {
    let path = if query.is_empty() {
        "/api/experimental/job".to_string()
    } else {
        format!("/api/experimental/job?{query}")
    };
    let resp = get(port, &path);
    assert_eq!(resp.status, 200, "GET {path}: {}", resp.body);
    let value = resp.json();
    assert!(value.get("location").is_none(), "job list is bare data: {value}");
    value["data"].as_array().cloned().expect("data array")
}

fn job_ids(items: &[Value]) -> Vec<String> {
    items.iter().filter_map(|item| item["id"].as_str().map(str::to_owned)).collect()
}

/// Round 48: per-request job snapshot seam (`job.test.ts`): shim reports
/// injected TS backgroundJobs verbatim; Rust validates, session-checks,
/// filters (direct/descendants/kind/status), and consumes the snapshot
/// once. Cleared jobs vanish because the next snapshot omits them.
#[test]
fn job_override_seam_snapshot_filters_and_consumes_once() {
    let server = start_server_with_env(&[("OPENCODE_RUST_TEST_SEAMS", "1")]);
    let (root, _) = create_session(server.port, "{}");
    let (child, _) = create_session(server.port, &format!(r#"{{"parentID":"{root}"}}"#));

    let snapshot = json!({
        "mode": "snapshot",
        "jobs": [
            {"kind":"shell","id":"sh_root","sessionID":root,"status":"running","title":"bun test","time":{"started":10},"shellID":"sh_root","command":"bun test"},
            {"kind":"subagent","id":child,"sessionID":root,"status":"running","time":{"started":11},"childSessionID":child,"agent":"explore","description":"audit"},
            {"kind":"shell","id":"sh_child","sessionID":child,"status":"completed","time":{"started":12,"completed":20},"shellID":"sh_child","command":"pytest"},
        ],
    });
    let seam = post_json(server.port, "/__rust_shim/job_override", &snapshot.to_string());
    assert_eq!(seam.status, 204, "job seam body: {}", seam.body);
    assert_eq!(
        job_ids(&jobs(server.port, &format!("sessionID={root}"))),
        vec!["sh_root".to_string(), child.clone()]
    );

    // Consumed once: without a fresh snapshot the native store answers
    // (only the native subagent job from the child session create).
    assert_eq!(job_ids(&jobs(server.port, &format!("sessionID={root}"))), vec![child.clone()]);

    let seam = post_json(server.port, "/__rust_shim/job_override", &snapshot.to_string());
    assert_eq!(seam.status, 204, "job seam repost body: {}", seam.body);
    assert_eq!(
        job_ids(&jobs(server.port, &format!("sessionID={root}&descendants=true"))),
        vec!["sh_root".to_string(), child.clone(), "sh_child".to_string()]
    );
    let seam = post_json(server.port, "/__rust_shim/job_override", &snapshot.to_string());
    assert_eq!(seam.status, 204, "job seam repost2 body: {}", seam.body);
    assert_eq!(
        job_ids(&jobs(server.port, &format!("sessionID={root}&kind=shell"))),
        vec!["sh_root".to_string()]
    );
    let seam = post_json(server.port, "/__rust_shim/job_override", &snapshot.to_string());
    assert_eq!(seam.status, 204, "job seam repost3 body: {}", seam.body);
    assert_eq!(
        job_ids(&jobs(server.port, &format!("sessionID={root}&descendants=true&status=completed"))),
        vec!["sh_child".to_string()]
    );

    // Unknown session still 404s in Rust.
    let missing = get(server.port, "/api/experimental/job?sessionID=ses_missing");
    assert_eq!(missing.status, 404, "unknown session body: {}", missing.body);
    assert!(
        missing.body.contains("SessionNotFoundError"),
        "unknown session tag: {}",
        missing.body
    );

    // Failure snapshot maps to Rust 500 Failed to list jobs.
    let seam = post_json(server.port, "/__rust_shim/job_override", r#"{"mode":"failure"}"#);
    assert_eq!(seam.status, 204, "job failure seam body: {}", seam.body);
    let failed = get(server.port, "/api/experimental/job");
    assert_eq!(failed.status, 500, "job failure body: {}", failed.body);
    assert!(failed.body.contains("Failed to list jobs"), "job failure message: {}", failed.body);
}

fn create_shell(port: u16, session_id: &str, command: &str) -> String {
    let body = json!({
        "command": command,
        "metadata": {"sessionID": session_id}
    });
    let resp = post_json(port, "/api/shell", &body.to_string());
    assert_eq!(resp.status, 200, "POST /api/shell body: {}", resp.body);
    resp.json()["data"]["id"].as_str().expect("shell id").to_owned()
}

fn wait_for_job_id(port: u16, query: &str, id: &str, timeout: Duration) -> Value {
    let deadline = Instant::now() + timeout;
    loop {
        let items = jobs(port, query);
        if let Some(found) = items.iter().find(|item| item["id"] == id).cloned() {
            return found;
        }
        if Instant::now() >= deadline {
            panic!("job {id} did not appear in query {query}; last items: {items:?}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn job_list_validation_unknown_session_and_subagent_job() {
    let server = start_server();
    let port = server.port;

    let empty = get(port, "/api/experimental/job");
    assert_eq!(empty.status, 200, "empty job list body: {}", empty.body);
    assert_eq!(empty.json(), json!({"data": []}));
    assert!(!empty.body.contains("location"), "job list must not be located: {}", empty.body);

    let missing = "ses_00000000000000000000000001";
    let resp = get(port, &format!("/api/experimental/job?sessionID={missing}"));
    assert_eq!(resp.status, 404, "unknown session body: {}", resp.body);
    let body = resp.json();
    assert_eq!(body["_tag"], "SessionNotFoundError");
    assert_eq!(body["sessionID"], missing);
    assert_eq!(body["message"], format!("Session not found: {missing}"));

    for (query, field) in [
        ("kind=bogus", "kind"),
        ("status=bogus", "status"),
        ("descendants=maybe", "descendants"),
    ] {
        let resp = get(port, &format!("/api/experimental/job?{query}"));
        assert_eq!(resp.status, 400, "{query} body: {}", resp.body);
        let body = resp.json();
        assert_eq!(body["_tag"], "InvalidRequestError", "{query}: {body}");
        assert_eq!(body["kind"], "Query", "{query}: {body}");
        assert_eq!(body["field"], field, "{query}: {body}");
        assert!(body["message"].as_str().is_some_and(|m| !m.is_empty()), "{query}: {body}");
    }

    // Schema decode errors precede the session lookup.
    let resp = get(port, &format!("/api/experimental/job?kind=bogus&sessionID={missing}"));
    assert_eq!(resp.status, 400, "invalid kind + unknown session body: {}", resp.body);

    let (root, _) = create_session(port, "{}");
    let child_body = json!({"parentID": root, "title": "audit routes", "agent": "explore"}).to_string();
    let (child, _) = create_session(port, &child_body);

    // Direct session listing returns the subagent job owned by root.
    let direct = jobs(port, &format!("sessionID={root}"));
    assert_eq!(direct.len(), 1, "direct root jobs: {direct:?}");
    let job = &direct[0];
    assert_eq!(job["kind"], "subagent");
    assert_eq!(job["id"], child);
    assert_eq!(job["sessionID"], root);
    assert_eq!(job["status"], "running");
    assert_eq!(job["title"], "audit routes");
    assert_eq!(job["childSessionID"], child);
    assert_eq!(job["agent"], "explore");
    assert_eq!(job["description"], "audit routes");
    assert!(job["time"]["started"].is_number(), "{job}");
    assert!(job["time"].get("completed").is_none(), "{job}");

    let filtered = jobs(port, &format!("sessionID={root}&kind=subagent&status=running"));
    assert_eq!(job_ids(&filtered), vec![child.clone()]);
    assert!(jobs(port, &format!("sessionID={root}&kind=shell")).is_empty());
    assert!(jobs(port, &format!("sessionID={root}&status=completed")).is_empty());

    // Cancel interrupts/marks the running job and records completion time.
    let cancel = post_json(port, &format!("/api/experimental/job/{child}/cancel"), "{}");
    assert_eq!(cancel.status, 204, "cancel body: {}", cancel.body);
    let cancelled = jobs(port, &format!("sessionID={root}&status=cancelled"));
    assert_eq!(job_ids(&cancelled), vec![child.clone()]);
    assert!(cancelled[0]["time"]["completed"].is_number(), "{:?}", cancelled[0]);
    // Cancel a finished job and an unknown job: both are 204 no-ops.
    assert_eq!(post_json(port, &format!("/api/experimental/job/{child}/cancel"), "{}").status, 204);
    assert_eq!(post_json(port, "/api/experimental/job/job_missing/cancel", "{}").status, 204);
    let still = jobs(port, &format!("sessionID={root}&status=cancelled"));
    assert_eq!(still[0]["status"], "cancelled");
}

#[test]
fn shell_job_filters_descendants_completion_and_cancel() {
    let server = start_server();
    let port = server.port;
    let (root, _) = create_session(port, "{}");
    let (child, _) = create_session(port, &json!({"parentID": root, "title": "child"}).to_string());
    let (grand, _) = create_session(port, &json!({"parentID": child, "title": "grandchild"}).to_string());
    let (other, _) = create_session(port, "{}");

    let root_shell = create_shell(port, &root, "sleep 30");
    let child_shell = create_shell(port, &child, "sleep 30");
    let other_shell = create_shell(port, &other, "sleep 30");
    let quick_shell = create_shell(port, &root, "echo hi");

    let root_shells = jobs(port, &format!("sessionID={root}&kind=shell"));
    let ids = job_ids(&root_shells);
    assert!(ids.contains(&root_shell), "root shell missing: {ids:?}");
    assert!(ids.contains(&quick_shell), "quick shell missing: {ids:?}");
    assert!(!ids.contains(&child_shell), "child shell must not be direct: {ids:?}");
    assert!(!ids.contains(&other_shell), "other shell must not be direct: {ids:?}");
    for job in &root_shells {
        assert_eq!(job["kind"], "shell");
        assert_eq!(job["sessionID"], root);
        assert_eq!(job["shellID"], job["id"]);
        assert_eq!(job["status"], "running");
        assert!(job["command"].is_string(), "{job}");
        assert!(job["time"]["started"].is_number(), "{job}");
    }

    let descendants = jobs(port, &format!("sessionID={root}&descendants=true"));
    let desc_ids = job_ids(&descendants);
    assert!(desc_ids.contains(&root_shell), "{desc_ids:?}");
    assert!(desc_ids.contains(&child_shell), "{desc_ids:?}");
    assert!(desc_ids.contains(&quick_shell), "{desc_ids:?}");
    assert!(desc_ids.contains(&child), "child subagent job should descend: {desc_ids:?}");
    assert!(desc_ids.contains(&grand), "grandchild subagent job should descend: {desc_ids:?}");
    assert!(!desc_ids.contains(&other_shell), "unrelated session excluded: {desc_ids:?}");

    let descendants_false = jobs(port, &format!("sessionID={root}&descendants=false&kind=shell"));
    assert!(!job_ids(&descendants_false).contains(&child_shell));

    // Quick command settles as completed and stays listed with completed time.
    let completed = wait_for_job_id(
        port,
        &format!("sessionID={root}&kind=shell&status=completed"),
        &quick_shell,
        Duration::from_secs(3),
    );
    assert_eq!(completed["status"], "completed");
    assert!(completed["time"]["completed"].is_number(), "{completed}");
    // Cancelling a finished job does nothing.
    assert_eq!(
        post_json(port, &format!("/api/experimental/job/{quick_shell}/cancel"), "{}").status,
        204
    );
    assert_eq!(
        wait_for_job_id(
            port,
            &format!("sessionID={root}&kind=shell&status=completed"),
            &quick_shell,
            Duration::from_secs(1),
        )["status"],
        "completed"
    );

    // Cancel running shell jobs; status transitions to cancelled.
    for id in [&root_shell, &child_shell, &other_shell] {
        assert_eq!(post_json(port, &format!("/api/experimental/job/{id}/cancel"), "{}").status, 204);
    }
    let cancelled_root = wait_for_job_id(
        port,
        &format!("sessionID={root}&kind=shell&status=cancelled"),
        &root_shell,
        Duration::from_secs(2),
    );
    assert_eq!(cancelled_root["status"], "cancelled");
    assert!(cancelled_root["time"]["completed"].is_number());
    let cancelled_child = wait_for_job_id(
        port,
        &format!("sessionID={child}&kind=shell&status=cancelled"),
        &child_shell,
        Duration::from_secs(2),
    );
    assert_eq!(cancelled_child["status"], "cancelled");
    assert!(jobs(port, &format!("sessionID={other}&kind=shell")).len() == 1);
}

#[test]
fn session_background_moves_foreground_shell_and_cancel_interrupts() {
    let server = start_server();
    let port = server.port;
    let (session, _) = create_session(port, "{}");
    let (idle, _) = create_session(port, "{}");

    // Idle background is a no-op 204.
    let resp = post_json(port, &format!("/api/session/{idle}/background"), "{}");
    assert_eq!(resp.status, 204, "idle background body: {}", resp.body);

    let sid = session.clone();
    let handle = std::thread::spawn(move || {
        http_request(
            port,
            "POST",
            &format!("/api/session/{sid}/shell"),
            Some(r#"{"command":"sleep 30"}"#),
        )
    });

    let deadline = Instant::now() + Duration::from_secs(3);
    let job_id = loop {
        let bg = post_json(port, &format!("/api/session/{session}/background"), "{}");
        assert_eq!(bg.status, 204, "background body: {}", bg.body);
        let items = jobs(port, &format!("sessionID={session}&kind=shell"));
        if let Some(item) = items.first() {
            break item["id"].as_str().expect("backgrounded shell job id").to_owned();
        }
        assert!(Instant::now() < deadline, "foreground shell never became visible");
        std::thread::sleep(Duration::from_millis(50));
    };
    let job = wait_for_job_id(
        port,
        &format!("sessionID={session}&kind=shell&status=running"),
        &job_id,
        Duration::from_secs(1),
    );
    assert_eq!(job["command"], "sleep 30");
    assert_eq!(job["status"], "running");

    assert_eq!(post_json(port, &format!("/api/experimental/job/{job_id}/cancel"), "{}").status, 204);
    let cancelled = wait_for_job_id(
        port,
        &format!("sessionID={session}&kind=shell&status=cancelled"),
        &job_id,
        Duration::from_secs(2),
    );
    assert_eq!(cancelled["status"], "cancelled");
    assert!(cancelled["time"]["completed"].is_number());
    let response = handle.join().expect("session shell thread");
    assert_eq!(response.status, 204, "cancelled session shell response: {}", response.body);
}

#[derive(Clone, Copy)]
enum FakeVideoMode {
    Completed,
    Running,
}

struct FakeVideo {
    base_url: String,
}

fn spawn_fake_video(mode: FakeVideoMode) -> FakeVideo {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake video server");
    listener.set_nonblocking(true).expect("nonblocking fake video server");
    let port = listener.local_addr().expect("fake video addr").port();
    let base_url = format!("http://127.0.0.1:{port}");
    let base_for_thread = base_url.clone();
    std::thread::spawn(move || {
        loop {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                if let Some((header_end, sep_len)) = find_header_end(&raw) {
                    let head = String::from_utf8_lossy(&raw[..header_end]).into_owned();
                    let len = content_length(&head).unwrap_or(0);
                    if raw.len() >= header_end + sep_len + len {
                        break;
                    }
                }
                match stream.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => raw.extend_from_slice(&buf[..n]),
                    Err(_) => break,
                }
            }
            let first = String::from_utf8_lossy(&raw).lines().next().unwrap_or("").to_owned();
            let (status_line, content_type, body): (&str, &str, Vec<u8>) = if first.starts_with("POST /videos") {
                (
                    "HTTP/1.1 200 OK",
                    "application/json",
                    format!("{{\"id\":\"or_job_1\",\"polling_url\":\"{base_for_thread}/poll\",\"status\":\"pending\"}}").into_bytes(),
                )
            } else if first.starts_with("GET /poll") {
                match mode {
                    FakeVideoMode::Completed => (
                        "HTTP/1.1 200 OK",
                        "application/json",
                        format!("{{\"id\":\"or_job_1\",\"status\":\"completed\",\"unsigned_urls\":[\"{base_for_thread}/content\"]}}")
                            .into_bytes(),
                    ),
                    FakeVideoMode::Running => (
                        "HTTP/1.1 200 OK",
                        "application/json",
                        b"{\"id\":\"or_job_1\",\"status\":\"processing\"}".to_vec(),
                    ),
                }
            } else if first.starts_with("GET /content") {
                ("HTTP/1.1 200 OK", "video/mp4", b"fake-video-bytes".to_vec())
            } else {
                ("HTTP/1.1 404 Not Found", "text/plain", b"not found".to_vec())
            };
            let response = format!(
                "{status_line}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.write_all(&body);
            let _ = stream.flush();
        }
    });
    FakeVideo { base_url }
}

#[test]
fn video_generation_registers_and_completes_job() {
    let fake = spawn_fake_video(FakeVideoMode::Completed);
    let server = start_server_with_env(&[("OPENROUTER_API_KEY", "test-key"), ("OPENROUTER_BASE_URL", fake.base_url.as_str())]);
    let port = server.port;
    let (session, _) = create_session(port, "{}");
    let start_body = json!({
        "model": {"providerID": "openrouter", "id": "test/video"},
        "prompt": "a cat",
        "sessionID": session,
        "path": "clip.mp4"
    })
    .to_string();
    let started = post_json(port, "/api/experimental/generate/video", &start_body);
    assert_eq!(started.status, 200, "video start body: {}", started.body);
    let video_id = started.json()["data"]["id"].as_str().expect("video id").to_owned();

    let running = wait_for_job_id(
        port,
        &format!("sessionID={session}&kind=video&status=running"),
        &video_id,
        Duration::from_secs(1),
    );
    assert_eq!(running["kind"], "video");
    assert_eq!(running["sessionID"], session);
    assert_eq!(running["path"], "clip.mp4");
    assert_eq!(running["title"], "clip.mp4");
    assert!(running["time"]["started"].is_number());
    assert!(running["time"].get("completed").is_none());

    let completed = wait_for_job_id(
        port,
        &format!("sessionID={session}&kind=video&status=completed"),
        &video_id,
        Duration::from_secs(6),
    );
    assert_eq!(completed["status"], "completed");
    assert_eq!(completed["path"], "clip.mp4");
    assert!(completed["time"]["completed"].is_number());
    assert!(jobs(port, &format!("sessionID={session}&kind=video&status=running")).is_empty());

    let video = get(port, &format!("/api/experimental/generate/video/{video_id}"));
    assert_eq!(video.status, 200, "video get body: {}", video.body);
    assert_eq!(video.json()["data"]["status"], "completed");
}

#[test]
fn video_job_cancel_stops_running_generation() {
    let fake = spawn_fake_video(FakeVideoMode::Running);
    let server = start_server_with_env(&[("OPENROUTER_API_KEY", "test-key"), ("OPENROUTER_BASE_URL", fake.base_url.as_str())]);
    let port = server.port;
    let start_body = json!({
        "model": {"providerID": "openrouter", "id": "test/video"},
        "prompt": "a cat",
        "path": "cancel.mp4"
    })
    .to_string();
    let started = post_json(port, "/api/experimental/generate/video", &start_body);
    assert_eq!(started.status, 200, "video start body: {}", started.body);
    let video_id = started.json()["data"]["id"].as_str().expect("video id").to_owned();

    let running = wait_for_job_id(port, "kind=video&status=running", &video_id, Duration::from_secs(1));
    assert_eq!(running["sessionID"], "ses_global");
    assert_eq!(running["path"], "cancel.mp4");

    assert_eq!(
        post_json(port, &format!("/api/experimental/job/{video_id}/cancel"), "{}").status,
        204
    );
    let cancelled = wait_for_job_id(port, "kind=video&status=cancelled", &video_id, Duration::from_secs(1));
    assert_eq!(cancelled["status"], "cancelled");
    assert!(cancelled["time"]["completed"].is_number());
    assert!(jobs(port, "kind=video&status=running").is_empty());
    assert_eq!(
        post_json(port, &format!("/api/experimental/job/{video_id}/cancel"), "{}").status,
        204
    );

    let video = get(port, &format!("/api/experimental/generate/video/{video_id}"));
    assert_eq!(video.status, 200, "video get body: {}", video.body);
    let video = video.json();
    assert_eq!(video["data"]["status"], "error");
    assert_eq!(video["data"]["reason"], "cancelled");
}
