//! R108: upstream TypeScript `job` + `kv` + `blob_v2` video recovery records.
//!
//! Seeds the same durable records as upstream `packages/server/test/video-restart.test.ts`
//! (a running `job` row with a `video` recovery record, a `kv` `video:<id>`
//! record, and either a `blob_v2` row + hash file or a running `remote` id)
//! and verifies the Rust server recovers output files, notices, GET/blob
//! answers, deletes acknowledged job rows, and resumes provider polling.

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const HOST: &str = "127.0.0.1";
const FIXTURE: &[u8] = &[
    0, 0, 0, 0x14, b'f', b't', b'y', b'p', b'm', b'p', b'4', b'2', 0, 0, 0, 0, 9, 8, 7, 6,
];

fn unique_suffix() -> String {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("{}-{nanos}", std::process::id())
}

fn free_port() -> u16 {
    let listener = TcpListener::bind((HOST, 0)).expect("bind ephemeral port");
    listener.local_addr().expect("ephemeral addr").port()
}

fn request(port: u16, method: &str, path: &str, body: Option<&str>) -> (u16, Vec<u8>) {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).expect("connect server");
    stream.set_read_timeout(Some(Duration::from_secs(5))).expect("set read timeout");
    let payload = body.unwrap_or("");
    let mut head = format!("{method} {path} HTTP/1.1\r\nHost: {HOST}:{port}\r\nAccept: application/json\r\nConnection: close\r\n");
    if body.is_some() {
        head.push_str("Content-Type: application/json\r\n");
        head.push_str(&format!("Content-Length: {}\r\n", payload.len()));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).expect("write request head");
    if body.is_some() {
        stream.write_all(payload.as_bytes()).expect("write request body");
    }
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read response");
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").expect("response header separator");
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .expect("response status");
    (status, raw[split + 4..].to_vec())
}

fn request_json(port: u16, method: &str, path: &str, body: Option<&str>) -> (u16, Value) {
    let (status, bytes) = request(port, method, path, body);
    let value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|err| panic!("{method} {path} non-JSON response ({err}): {}", String::from_utf8_lossy(&bytes)));
    (status, value)
}

struct Root {
    root: PathBuf,
    project: PathBuf,
    data_home: PathBuf,
    cache_home: PathBuf,
    db_path: PathBuf,
}

impl Root {
    fn new(prefix: &str) -> Self {
        let root = std::env::temp_dir().join(format!("opencode-rust-{prefix}-{}", unique_suffix()));
        let project = root.join("project");
        let data_home = root.join("data");
        let cache_home = root.join("cache");
        for dir in [&root, &project, &data_home, &cache_home] {
            std::fs::create_dir_all(dir).expect("create temp dir");
        }
        let db_path = root.join("opencode.db");
        Self {
            root,
            project,
            data_home,
            cache_home,
            db_path,
        }
    }

    fn spawn(&self, port: u16, extra_envs: &[(&str, &str)]) -> Child {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_opencode-rust"));
        cmd.env("OPENCODE_RUST_PORT", port.to_string())
            .env("OPENCODE_RUST_HOST", HOST)
            .env("OPENCODE_RUST_DB", &self.db_path)
            .env("OPENCODE_RUST_DIRECTORY", &self.project)
            .env("XDG_DATA_HOME", &self.data_home)
            .env("XDG_CACHE_HOME", &self.cache_home)
            .env_remove("OPENCODE_RUST_PASSWORD")
            .env_remove("OPENAI_API_KEY")
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("OPENROUTER_API_KEY")
            .env_remove("OPENROUTER_BASE_URL")
            .env_remove("XAI_API_KEY")
            .env_remove("GOOGLE_API_KEY")
            .env_remove("GEMINI_API_KEY")
            .env_remove("OPENCODE_API_KEY")
            .env_remove("OPENCODE_GO_API_KEY");
        for (key, value) in extra_envs {
            cmd.env(key, value);
        }
        cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        let mut child = cmd.spawn().expect("spawn opencode-rust");
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(Some(status)) = child.try_wait() {
                panic!("opencode-rust exited early: {status}");
            }
            if let Ok((status, _)) = try_request(port, "GET", "/api/info", None)
                && status == 200
            {
                return child;
            }
            assert!(Instant::now() < deadline, "server did not answer /api/info");
            std::thread::sleep(Duration::from_millis(40));
        }
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn try_request(port: u16, method: &str, path: &str, body: Option<&str>) -> std::io::Result<(u16, Vec<u8>)> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(400))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let payload = body.unwrap_or("");
    let mut head = format!("{method} {path} HTTP/1.1\r\nHost: {HOST}:{port}\r\nAccept: application/json\r\nConnection: close\r\n");
    if body.is_some() {
        head.push_str("Content-Type: application/json\r\n");
        head.push_str(&format!("Content-Length: {}\r\n", payload.len()));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    if body.is_some() {
        stream.write_all(payload.as_bytes())?;
    }
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    let Some(split) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Err(std::io::Error::new(ErrorKind::InvalidData, "no header separator"));
    };
    let head = String::from_utf8_lossy(&raw[..split]);
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| std::io::Error::new(ErrorKind::InvalidData, "bad status"))?;
    Ok((status, raw[split + 4..].to_vec()))
}

fn kill(mut child: Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn create_session(port: u16) -> String {
    let (status, body) = request_json(port, "POST", "/api/session", Some("{}"));
    assert_eq!(status, 200, "session create: {body}");
    body.pointer("/data/id").and_then(Value::as_str).expect("session id").to_owned()
}

fn wait_until(deadline_secs: u64, mut check: impl FnMut() -> bool, label: &str) {
    let deadline = Instant::now() + Duration::from_secs(deadline_secs);
    loop {
        if check() {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {label}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn inbox_items(port: u16, session_id: &str) -> Vec<Value> {
    let (status, body) = request_json(port, "GET", &format!("/api/session/{session_id}/inbox"), None);
    assert_eq!(status, 200, "inbox: {body}");
    body.get("data").and_then(Value::as_array).cloned().unwrap_or_default()
}

fn find_notice<'a>(items: &'a [Value], job_id: &str) -> Option<&'a Value> {
    items
        .iter()
        .find(|item| item.pointer("/payload/metadata/jobID").and_then(Value::as_str) == Some(job_id))
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn seed_video_job(
    conn: &Connection,
    notification_id: &str,
    video_id: &str,
    session_id: &str,
    path: &str,
    status: &str,
    output: Option<&str>,
    error: Option<&str>,
) {
    let recovery = json!({
        "kind": "video",
        "sessionID": session_id,
        "path": path,
        "videoID": video_id,
    })
    .to_string();
    let now = now_ms();
    conn.execute(
        "INSERT INTO job(notification_id, id, session_id, child_session_id, kind, title, status, output, error, recovery, time_created, time_updated) \
         VALUES(?1, ?2, ?3, NULL, 'generate_video', ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
        params![notification_id, video_id, session_id, path, status, output, error, recovery, now],
    )
    .expect("insert upstream job row");
}

fn seed_video_kv(conn: &Connection, video_id: &str, value: &Value) {
    let now = now_ms();
    conn.execute(
        "INSERT INTO kv(key, value, time_created, time_updated) VALUES(?1, ?2, ?3, ?3) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, time_updated = excluded.time_updated",
        params![format!("video:{video_id}"), value.to_string(), now],
    )
    .expect("insert upstream kv row");
}

fn job_row_exists(conn: &Connection, notification_id: &str) -> bool {
    conn.query_row("SELECT 1 FROM job WHERE notification_id = ?1", [notification_id], |row| {
        row.get::<_, i64>(0)
    })
    .is_ok()
}

struct MockProvider {
    base_url: String,
    requests: Arc<Mutex<Vec<String>>>,
}

impl MockProvider {
    fn start() -> Self {
        let listener = TcpListener::bind((HOST, 0)).expect("bind mock provider");
        listener.set_nonblocking(true).expect("nonblocking mock provider");
        let port = listener.local_addr().expect("mock provider addr").port();
        let base_url = format!("http://{HOST}:{port}");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&requests);
        let base_for_thread = base_url.clone();
        std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(25);
            while Instant::now() < deadline {
                let (mut stream, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(_) => return,
                };
                let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(read) => buf.extend_from_slice(&chunk[..read]),
                    }
                }
                let head = String::from_utf8_lossy(&buf).into_owned();
                let first = head.lines().next().unwrap_or("").to_owned();
                captured.lock().unwrap_or_else(|err| err.into_inner()).push(first.clone());
                let (status_line, content_type, body) = if first.starts_with("GET /videos/remote-ts-1") {
                    (
                        "HTTP/1.1 200 OK",
                        "application/json",
                        format!("{{\"id\":\"remote-ts-1\",\"status\":\"completed\",\"unsigned_urls\":[\"{base_for_thread}/content/ts\"]}}")
                            .into_bytes(),
                    )
                } else if first.starts_with("GET /content/ts") {
                    ("HTTP/1.1 200 OK", "video/mp4", FIXTURE.to_vec())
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
        Self { base_url, requests }
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap_or_else(|err| err.into_inner()).clone()
    }
}

fn blob_dir(root: &Root) -> PathBuf {
    root.data_home.join("opencode").join("blobs")
}

fn seed_blob_file(root: &Root, hash: &str, bytes: &[u8]) {
    let dir = blob_dir(root);
    std::fs::create_dir_all(&dir).expect("create upstream blobs dir");
    std::fs::write(dir.join(hash), bytes).expect("write upstream blob hash file");
}

fn assert_no_duplicate_notices(port: u16, session_id: &str) {
    let items = inbox_items(port, session_id);
    let count = items
        .iter()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("synthetic"))
        .count();
    assert_eq!(count, 3, "duplicate or missing synthetic notices: {items:?}");
    for expected in ["000000000001", "000000000002", "000000000003"] {
        let id = format!("video_{expected}{}", "A".repeat(14));
        assert!(find_notice(&items, &id).is_some(), "lost notice for {id}: {items:?}");
    }
}

fn spawn_or_restart(root: &Root, extra_envs: &[(&str, &str)]) -> (Child, u16) {
    let port = free_port();
    let child = root.spawn(port, extra_envs);
    (child, port)
}

#[test]
fn ts_seeded_video_records_recover_output_notice_blob_and_rows() {
    let root = Root::new("upstream-video-completed");
    let output_dir = root.root.join("output");
    std::fs::create_dir_all(&output_dir).expect("create output dir");
    let output_file = output_dir.join("restored.mp4");
    let output_file_str = output_file.display().to_string();

    // First boot creates the session and the SQLite schema.
    let (first, first_port) = spawn_or_restart(&root, &[]);
    let session_id = create_session(first_port);
    kill(first);

    let hash = format!("{:x}", Sha256::digest(FIXTURE));
    let blob_id = format!("blob_{}{}", "0".repeat(12), "A".repeat(14));
    let video_id = format!("video_{}{}", "000000000001", "A".repeat(14));
    let notification_id = format!("msg_{}{}", "000000000001", "M".repeat(14));
    let now = now_ms();
    seed_blob_file(&root, &hash, FIXTURE);
    let conn = Connection::open(&root.db_path).expect("open seeded db");
    conn.execute(
        "INSERT INTO blob_v2(id, session_id, hash, mime, bytes, name, width, height, duration_ms, metadata, time_created, time_updated) \
         VALUES(?1, ?2, ?3, 'video/mp4', ?4, 'restored.mp4', 640, 360, 1000, NULL, ?5, ?5)",
        params![&blob_id, &session_id, &hash, FIXTURE.len() as i64, now],
    )
    .expect("insert blob_v2 row");
    let kv = json!({
        "status": "completed",
        "blobs": [blob_id],
        "finished": now,
        "model": {"providerID": "test", "id": "video"},
        "location": {"directory": root.project.display().to_string()},
        "created": now,
        "sessionID": session_id,
        "name": "restored.mp4",
    });
    seed_video_kv(&conn, &video_id, &kv);
    seed_video_job(
        &conn,
        &notification_id,
        &video_id,
        &session_id,
        &output_file_str,
        "running",
        None,
        None,
    );
    // A terminal persisted row delivers its saved output/error verbatim without
    // copying files again.
    let done_video_id = format!("video_{}{}", "000000000002", "A".repeat(14));
    let done_msg = format!("msg_{}{}", "000000000002", "M".repeat(14));
    let done_output = format!("Video request finished. Saved video: {}.", output_dir.join("already.mp4").display());
    seed_video_job(
        &conn,
        &done_msg,
        &done_video_id,
        &session_id,
        &output_dir.join("already.mp4").display().to_string(),
        "completed",
        Some(&done_output),
        None,
    );
    let err_video_id = format!("video_{}{}", "000000000003", "A".repeat(14));
    let err_msg = format!("msg_{}{}", "000000000003", "M".repeat(14));
    let err_text = "Video request failed for /tmp/x.mp4: provider exploded";
    seed_video_job(
        &conn,
        &err_msg,
        &err_video_id,
        &session_id,
        "/tmp/x.mp4",
        "error",
        None,
        Some(err_text),
    );
    let live_conn = Connection::open(&root.db_path).expect("reopen seeded db for assertions");
    drop(conn);

    let (second, second_port) = spawn_or_restart(&root, &[]);
    wait_until(
        12,
        || {
            let output_ok = std::fs::read(&output_file).ok().as_deref() == Some(FIXTURE);
            let items = inbox_items(second_port, &session_id);
            output_ok
                && find_notice(&items, &video_id).is_some()
                && find_notice(&items, &done_video_id).is_some()
                && find_notice(&items, &err_video_id).is_some()
        },
        "recovered video output and notices",
    );
    assert_eq!(std::fs::read(&output_file).expect("saved recovered bytes"), FIXTURE);
    assert!(
        !output_dir.join("already.mp4").exists(),
        "terminal restored row must not copy files again"
    );

    let items = inbox_items(second_port, &session_id);
    let notice = find_notice(&items, &video_id).expect("completed kv notice");
    let expected_text = format!(
        "<background-result kind=\"video\" id=\"{video_id}\" state=\"completed\">\nVideo request finished. Saved video: {output_file_str}.\n</background-result>"
    );
    assert_eq!(notice["type"], "synthetic");
    assert_eq!(notice["payload"]["text"], expected_text);
    assert_eq!(notice["payload"]["description"], "Video generation");
    assert_eq!(
        notice["payload"]["metadata"],
        json!({"source": "generate_video", "jobID": video_id, "state": "completed", "path": output_file_str})
    );
    assert_eq!(notice.get("id").and_then(Value::as_str), Some(notification_id.as_str()));

    let done_notice = find_notice(&items, &done_video_id).expect("terminal completed notice");
    assert_eq!(
        done_notice["payload"]["text"],
        format!("<background-result kind=\"video\" id=\"{done_video_id}\" state=\"completed\">\n{done_output}\n</background-result>")
    );
    assert_eq!(done_notice["payload"]["metadata"]["state"], "completed");
    assert_eq!(done_notice["payload"]["metadata"]["jobID"], done_video_id);

    let err_notice = find_notice(&items, &err_video_id).expect("terminal error notice");
    assert_eq!(err_notice["payload"]["metadata"]["state"], "error");
    assert_eq!(err_notice["payload"]["metadata"]["path"], "/tmp/x.mp4");
    let expected_err =
        format!("<background-result kind=\"video\" id=\"{err_video_id}\" state=\"error\">\n{err_text}\n</background-result>");
    assert_eq!(err_notice["payload"]["text"], expected_err);

    // GET video reads the recovered kv record and blob_v2 wire shape.
    let (status, video) = request_json(second_port, "GET", &format!("/api/experimental/generate/video/{video_id}"), None);
    assert_eq!(status, 200, "video GET: {video}");
    assert_eq!(video["data"]["status"], "completed");
    assert_eq!(video["data"]["blobs"][0]["id"], blob_id);
    assert_eq!(video["data"]["blobs"][0]["type"], "video");
    assert_eq!(video["data"]["blobs"][0]["mime"], "video/mp4");
    assert_eq!(video["data"]["blobs"][0]["bytes"], FIXTURE.len());
    assert_eq!(video["data"]["blobs"][0]["name"], "restored.mp4");
    assert_eq!(video["data"]["blobs"][0]["size"], json!({"width": 640, "height": 360}));
    assert_eq!(video["data"]["blobs"][0]["durationMs"], 1000);

    // Rust blob routes fall back to blob_v2 + hash file for TS-created blobs.
    let (status, blob) = request_json(second_port, "GET", &format!("/api/experimental/blob/{blob_id}"), None);
    assert_eq!(status, 200, "blob GET: {blob}");
    assert_eq!(blob["data"]["id"], blob_id);
    assert_eq!(blob["data"]["type"], "video");
    assert_eq!(blob["data"]["bytes"], FIXTURE.len());
    let (status, bytes) = request(second_port, "GET", &format!("/api/experimental/blob/{blob_id}/content"), None);
    assert_eq!(status, 200, "blob content status");
    assert_eq!(bytes, FIXTURE);

    // Acknowledged job rows are deleted; the completed kv record remains.
    wait_until(
        3,
        || !job_row_exists(&live_conn, &notification_id) && !job_row_exists(&live_conn, &done_msg) && !job_row_exists(&live_conn, &err_msg),
        "acknowledged upstream job rows deleted",
    );
    let kv_value: String = live_conn
        .query_row("SELECT value FROM kv WHERE key = ?1", [format!("video:{video_id}")], |row| {
            row.get(0)
        })
        .expect("kv record remains");
    assert_eq!(serde_json::from_str::<Value>(&kv_value).expect("kv json")["status"], "completed");
    kill(second);

    // Restarting again neither repeats notices nor rewrites the output.
    let (third, third_port) = spawn_or_restart(&root, &[]);
    assert_no_duplicate_notices(third_port, &session_id);
    assert_eq!(std::fs::read(&output_file).expect("output after second restart"), FIXTURE);
    kill(third);
}

#[test]
fn ts_seeded_running_kv_resumes_polling_updates_kv_and_delivers_notice() {
    let root = Root::new("upstream-video-running");
    let output_dir = root.root.join("output");
    std::fs::create_dir_all(&output_dir).expect("create output dir");
    let output_file = output_dir.join("resumed.mp4");
    let output_file_str = output_file.display().to_string();
    let mock = MockProvider::start();

    let (first, first_port) = spawn_or_restart(&root, &[]);
    let session_id = create_session(first_port);
    kill(first);

    let video_id = format!("video_{}{}", "000000000011", "B".repeat(14));
    let notification_id = format!("msg_{}{}", "000000000011", "N".repeat(14));
    let now = now_ms();
    let conn = Connection::open(&root.db_path).expect("open seeded db");
    let kv = json!({
        "status": "running",
        "remote": "remote-ts-1",
        "model": {"providerID": "openrouter", "id": "test/video"},
        "location": {"directory": root.project.display().to_string()},
        "created": now,
        "sessionID": session_id,
        "name": "resumed.mp4",
    });
    seed_video_kv(&conn, &video_id, &kv);
    seed_video_job(
        &conn,
        &notification_id,
        &video_id,
        &session_id,
        &output_file_str,
        "running",
        None,
        None,
    );
    let live_conn = Connection::open(&root.db_path).expect("reopen seeded db for assertions");
    drop(conn);

    let envs = [("OPENROUTER_BASE_URL", mock.base_url.as_str()), ("OPENROUTER_API_KEY", "test-key")];
    let (second, second_port) = spawn_or_restart(&root, &envs);
    wait_until(
        15,
        || {
            let output_ok = std::fs::read(&output_file).ok().as_deref() == Some(FIXTURE);
            let items = inbox_items(second_port, &session_id);
            output_ok && find_notice(&items, &video_id).is_some()
        },
        "resumed running kv video completion",
    );

    assert_eq!(std::fs::read(&output_file).expect("resumed output bytes"), FIXTURE);
    let requests = mock.requests();
    assert_eq!(requests.len(), 2, "provider requests after resume: {requests:?}");
    assert!(
        requests[0].starts_with("GET /videos/remote-ts-1 "),
        "resumed status read uses kv remote: {}",
        requests[0]
    );
    assert!(requests[1].starts_with("GET /content/ts "), "downloads result: {}", requests[1]);
    assert!(
        !requests.iter().any(|line| line.starts_with("POST ")),
        "restart must not resubmit video job: {requests:?}"
    );

    let items = inbox_items(second_port, &session_id);
    let notice = find_notice(&items, &video_id).expect("resumed completion notice");
    let expected_text = format!(
        "<background-result kind=\"video\" id=\"{video_id}\" state=\"completed\">\nVideo request finished. Saved video: {output_file_str}.\n</background-result>"
    );
    assert_eq!(notice["payload"]["text"], expected_text);
    assert_eq!(notice["payload"]["description"], "Video generation");
    assert_eq!(
        notice["payload"]["metadata"],
        json!({"source": "generate_video", "jobID": video_id, "state": "completed", "path": output_file_str})
    );

    wait_until(
        3,
        || !job_row_exists(&live_conn, &notification_id),
        "resumed job row deleted after notice",
    );
    let kv_text: String = live_conn
        .query_row("SELECT value FROM kv WHERE key = ?1", [format!("video:{video_id}")], |row| {
            row.get(0)
        })
        .expect("completed kv row");
    let kv_after: Value = serde_json::from_str(&kv_text).expect("kv after json");
    assert_eq!(kv_after["status"], "completed");
    assert!(kv_after["finished"].as_i64().is_some(), "completion records finished: {kv_after}");
    let completed_blob_id = kv_after["blobs"]
        .as_array()
        .and_then(|blobs| blobs.first())
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("completed kv must name the saved blob: {kv_after}"))
        .to_owned();
    assert!(completed_blob_id.starts_with("blob_"), "blob id: {completed_blob_id}");

    // Completion mirrors the blob into upstream blob_v2 + hash file and GET works.
    let blob_v2_count: i64 = live_conn
        .query_row("SELECT COUNT(*) FROM blob_v2 WHERE id = ?1", [&completed_blob_id], |row| row.get(0))
        .expect("blob_v2 count");
    assert_eq!(blob_v2_count, 1, "Rust video output mirrored into blob_v2");
    let blob_hash: String = live_conn
        .query_row("SELECT hash FROM blob_v2 WHERE id = ?1", [&completed_blob_id], |row| row.get(0))
        .expect("blob_v2 hash");
    assert_eq!(
        std::fs::read(blob_dir(&root).join(&blob_hash)).ok().as_deref(),
        Some(FIXTURE),
        "mirrored hash file bytes"
    );
    let (status, video) = request_json(second_port, "GET", &format!("/api/experimental/generate/video/{video_id}"), None);
    assert_eq!(status, 200, "video GET after resume: {video}");
    assert_eq!(video["data"]["status"], "completed");
    assert_eq!(video["data"]["blobs"][0]["id"], completed_blob_id);
    assert_eq!(video["data"]["blobs"][0]["type"], "video");
    let (status, bytes) = request(
        second_port,
        "GET",
        &format!("/api/experimental/blob/{completed_blob_id}/content"),
        None,
    );
    assert_eq!(status, 200, "blob content after resume");
    assert_eq!(bytes, FIXTURE);
    kill(second);
}
struct MockSubmitProvider {
    base_url: String,
    requests: Arc<Mutex<Vec<String>>>,
}

impl MockSubmitProvider {
    fn start() -> Self {
        let listener = TcpListener::bind((HOST, 0)).expect("bind mock submit provider");
        listener.set_nonblocking(true).expect("nonblocking mock submit provider");
        let port = listener.local_addr().expect("mock submit addr").port();
        let base_url = format!("http://{HOST}:{port}");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&requests);
        let base_for_thread = base_url.clone();
        std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(25);
            while Instant::now() < deadline {
                let (mut stream, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(_) => return,
                };
                let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(read) => buf.extend_from_slice(&chunk[..read]),
                    }
                }
                let head = String::from_utf8_lossy(&buf).into_owned();
                let first = head.lines().next().unwrap_or("").to_owned();
                captured.lock().unwrap_or_else(|err| err.into_inner()).push(first.clone());
                let (status_line, content_type, body) = if first.starts_with("POST /videos ") {
                    (
                        "HTTP/1.1 200 OK",
                        "application/json",
                        format!("{{\"id\":\"remote-new-1\",\"polling_url\":\"{base_for_thread}/poll-new\",\"status\":\"pending\"}}")
                            .into_bytes(),
                    )
                } else if first.starts_with("GET /poll-new ") {
                    (
                        "HTTP/1.1 200 OK",
                        "application/json",
                        format!(
                            "{{\"id\":\"remote-new-1\",\"status\":\"completed\",\"unsigned_urls\":[\"{base_for_thread}/content-new\"]}}"
                        )
                        .into_bytes(),
                    )
                } else if first.starts_with("GET /content-new ") {
                    ("HTTP/1.1 200 OK", "video/mp4", FIXTURE.to_vec())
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
        Self { base_url, requests }
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap_or_else(|err| err.into_inner()).clone()
    }
}

#[test]
fn rust_video_route_persists_upstream_kv_and_blob_v2() {
    let root = Root::new("upstream-video-write");
    let mock = MockSubmitProvider::start();
    let envs = [("OPENROUTER_BASE_URL", mock.base_url.as_str()), ("OPENROUTER_API_KEY", "test-key")];
    let (server, port) = spawn_or_restart(&root, &envs);
    let session_id = create_session(port);
    let output_file = root.root.join("output").join("route.mp4");
    std::fs::create_dir_all(output_file.parent().expect("output parent")).expect("output dir");
    let started = request_json(
        port,
        "POST",
        "/api/experimental/generate/video",
        Some(
            &json!({
                "model": {"providerID": "openrouter", "id": "test/video"},
                "prompt": "a cat",
                "sessionID": session_id,
                "path": output_file.display().to_string(),
            })
            .to_string(),
        ),
    );
    assert_eq!(started.0, 200, "video start body: {}", started.1);
    let video_id = started.1["data"]["id"].as_str().expect("video id").to_owned();
    assert!(video_id.starts_with("video_"), "video id: {video_id}");

    // The running route job is visible in the upstream kv table immediately.
    let live_conn = Connection::open(&root.db_path).expect("open db for assertions");
    let running_text: String = live_conn
        .query_row("SELECT value FROM kv WHERE key = ?1", [format!("video:{video_id}")], |row| {
            row.get(0)
        })
        .expect("running kv row");
    let running: Value = serde_json::from_str(&running_text).expect("running kv json");
    assert_eq!(running["status"], "running");
    assert_eq!(running["remote"], "remote-new-1");
    assert_eq!(running["model"], json!({"providerID": "openrouter", "id": "test/video"}));
    assert_eq!(running["location"]["directory"], root.project.display().to_string());
    assert_eq!(running["sessionID"], session_id);
    assert!(running["created"].as_i64().is_some());

    wait_until(
        12,
        || {
            let done = live_conn
                .query_row("SELECT value FROM kv WHERE key = ?1", [format!("video:{video_id}")], |row| {
                    row.get::<_, String>(0)
                })
                .ok()
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .is_some_and(|kv| kv["status"] == "completed");
            done && std::fs::read(&output_file).ok().as_deref() == Some(FIXTURE)
        },
        "rust route job completed and kv updated",
    );
    let completed_text: String = live_conn
        .query_row("SELECT value FROM kv WHERE key = ?1", [format!("video:{video_id}")], |row| {
            row.get(0)
        })
        .expect("completed kv row");
    let completed: Value = serde_json::from_str(&completed_text).expect("completed kv json");
    assert_eq!(completed["status"], "completed");
    assert!(completed["finished"].as_i64().is_some());
    let blob_id = completed["blobs"][0].as_str().expect("completed blob id").to_owned();
    assert!(blob_id.starts_with("blob_"), "blob id: {blob_id}");
    let (hash, bytes, name): (String, i64, Option<String>) = live_conn
        .query_row("SELECT hash, bytes, name FROM blob_v2 WHERE id = ?1", [&blob_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .expect("blob_v2 row");
    assert_eq!(bytes, FIXTURE.len() as i64);
    assert_eq!(name.as_deref(), Some("route.mp4"));
    assert_eq!(
        std::fs::read(blob_dir(&root).join(&hash)).ok().as_deref(),
        Some(FIXTURE),
        "upstream hash file"
    );
    assert_eq!(
        live_conn
            .query_row("SELECT COUNT(*) FROM job", [], |row| row.get::<_, i64>(0))
            .expect("job rows"),
        0
    );
    let requests = mock.requests();
    assert_eq!(requests.len(), 3, "submit + poll + download: {requests:?}");
    assert!(requests[0].starts_with("POST /videos "), "{}", requests[0]);
    assert!(requests[1].starts_with("GET /poll-new "), "{}", requests[1]);
    assert!(requests[2].starts_with("GET /content-new "), "{}", requests[2]);
    let (status, video) = request_json(port, "GET", &format!("/api/experimental/generate/video/{video_id}"), None);
    assert_eq!(status, 200, "video GET: {video}");
    assert_eq!(video["data"]["status"], "completed");
    assert_eq!(video["data"]["blobs"][0]["id"], blob_id);
    assert_eq!(video["data"]["blobs"][0]["type"], "video");
    kill(server);
}
