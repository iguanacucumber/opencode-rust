//! Black-box tests for the background automation scheduler.
//!
//! Mirrors upstream `packages/server/test/automation.test.ts`
//! ("runs due automations in standalone ServerProcess.start without
//! lifecycle"): a due `at` automation must execute from the server's
//! background loop, not only when an API request lazily ticks.
//!
//! No external crates: spawn `CARGO_BIN_EXE_opencode-rust` and speak HTTP/1.1
//! over raw `TcpStream`s. Shell actions use `/bin/bash` + `/bin/echo`
//! semantics only; no provider or `bun` dependency.

use std::io::{Read, Write};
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

fn spawn_child(port: u16, db_path: &Path, directory: &Path) -> Child {
    Command::new(env!("CARGO_BIN_EXE_opencode-rust"))
        .env("OPENCODE_RUST_PORT", port.to_string())
        .env("OPENCODE_RUST_HOST", HOST)
        .env("OPENCODE_RUST_DB", db_path)
        .env("OPENCODE_RUST_DIRECTORY", directory)
        .env("OPENCODE_RUST_PASSWORD", "")
        .env("XDG_DATA_HOME", directory.join(".data"))
        .env_remove("OPENCODE_RUST_PERMISSION_TIMEOUT_MS")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn opencode-rust binary")
}

fn start_server() -> Server {
    let serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let suffix = unique_suffix();
    let directory = std::env::temp_dir().join(format!("opencode-rust-automation-scheduler-{suffix}"));
    std::fs::create_dir_all(&directory).expect("create temp directory for scheduler server");
    let db_path = std::env::temp_dir().join(format!("opencode-rust-automation-scheduler-{suffix}.db"));
    let child = spawn_child(PORT, &db_path, &directory);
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
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => panic!("opencode-rust exited early with {status} before becoming ready"),
                Ok(None) => {}
                Err(err) => panic!("failed to poll opencode-rust child process: {err}"),
            }
            if let Ok((status, _)) = try_http_request(self.port, "GET", "/api/info", None)
                && status == 200
            {
                return;
            }
            assert!(Instant::now() < deadline, "opencode-rust did not answer GET /api/info within 30s");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn write_config(&self, text: &str) {
        std::fs::write(self.directory.join("opencode.json"), text).expect("write opencode.json");
    }

    fn kill_child(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn restart(&mut self) {
        self.kill_child();
        self.child = spawn_child(self.port, &self.db_path, &self.directory);
        self.wait_until_ready();
    }
}

fn try_http_request(port: u16, method: &str, path: &str, body: Option<&str>) -> std::io::Result<(u16, String)> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let payload = body.unwrap_or("");
    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: {HOST}:{port}\r\nAccept: application/json\r\nConnection: close\r\n");
    if body.is_some() {
        request.push_str("Content-Type: application/json\r\n");
        request.push_str("Content-Length: ");
        request.push_str(&payload.len().to_string());
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    request.push_str(payload);
    stream.write_all(request.as_bytes())?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    parse_response(&raw)
}

fn http_request(port: u16, method: &str, path: &str, body: Option<&str>) -> (u16, String) {
    try_http_request(port, method, path, body).unwrap_or_else(|err| panic!("{method} {path} failed: {err}"))
}

fn parse_response(raw: &[u8]) -> std::io::Result<(u16, String)> {
    let invalid = || std::io::Error::new(std::io::ErrorKind::InvalidData, "malformed HTTP response");
    let header_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|pos| (pos, 4))
        .or_else(|| raw.windows(2).position(|w| w == b"\n\n").map(|pos| (pos, 2)))
        .ok_or_else(invalid)?;
    let headers = String::from_utf8_lossy(&raw[..header_end.0]);
    let status: u16 = headers
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|token| token.parse().ok())
        .ok_or_else(invalid)?;
    let body = &raw[header_end.0 + header_end.1..];
    let len = headers
        .lines()
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(body.len());
    Ok((status, String::from_utf8_lossy(&body[..body.len().min(len)]).into_owned()))
}

fn create_session(port: u16) -> String {
    let (status, body) = http_request(port, "POST", "/api/session", Some("{}"));
    assert_eq!(status, 200, "session create body: {body}");
    let parsed: serde_json::Value = serde_json::from_str(&body).expect("session create json");
    parsed["data"]["id"].as_str().expect("session id string").to_owned()
}

fn create_shell_automation(port: u16, session_id: &str, name: &str, at: &str, command: &str) -> String {
    let payload = serde_json::json!({
        "sessionID": session_id,
        "name": name,
        "trigger": {"type": "at", "at": at},
        "action": {"type": "shell", "command": command},
    })
    .to_string();
    let (status, body) = http_request(port, "POST", "/api/experimental/automation", Some(&payload));
    assert_eq!(status, 200, "automation create body: {body}");
    let parsed: serde_json::Value = serde_json::from_str(&body).expect("automation create json");
    parsed["data"]["id"].as_str().expect("automation id string").to_owned()
}

fn wait_for_file(path: &std::path::Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if path.exists() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn poll_until_done(port: u16, id: &str, deadline: Instant) -> serde_json::Value {
    loop {
        let (status, body) = http_request(port, "GET", &format!("/api/experimental/automation/{id}"), None);
        assert_eq!(status, 200, "automation get body: {body}");
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("automation get json");
        // A shell action advances its schedule at launch, so wait until the
        // detached command has recorded its outcome too.
        if parsed["data"]["status"].as_str() == Some("done")
            && parsed["data"]["lastOutcome"].is_string()
            && parsed["data"].get("running").is_none()
        {
            return parsed["data"].clone();
        }
        assert!(
            Instant::now() < deadline,
            "automation {id} did not reach done in time, last body: {body}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn scheduler_fires_due_at_automation_without_http_tick() {
    let server = start_server();
    server.write_config("{\"automations\":true}");
    let session_id = create_session(server.port);
    let id = create_shell_automation(
        server.port,
        &session_id,
        "scheduled",
        "in 100 millis",
        "echo scheduler-tick-ok; echo scheduler-tick-ok > scheduler-marker.txt",
    );

    // No HTTP requests while waiting: the file proves the background loop
    // executed the shell action on its own.
    let marker = server.directory.join("scheduler-marker.txt");
    assert!(
        wait_for_file(&marker, Duration::from_secs(5)),
        "background scheduler did not execute due automation within 5s"
    );

    let current = poll_until_done(server.port, &id, Instant::now() + Duration::from_secs(5));
    assert_eq!(current["status"], "done", "automation final status: {current}");
    assert_eq!(current["runCount"], 1, "automation runCount: {current}");
    assert_eq!(current["lastOutcome"], "fired", "automation lastOutcome: {current}");
    let output = current["lastOutput"].as_str().unwrap_or("");
    assert!(
        output.contains("scheduler-tick-ok"),
        "automation lastOutput missing command output: {current}"
    );
    assert!(current.get("nextDueAt").is_none(), "at automation must drop nextDueAt: {current}");
}

#[test]
fn scheduler_skips_automations_in_disabled_directory() {
    let mut server = start_server();
    server.write_config("{\"automations\":true}");
    let session_id = create_session(server.port);
    let id = create_shell_automation(
        server.port,
        &session_id,
        "disabled-dir",
        "in 100 millis",
        "echo should-not-run > disabled-marker.txt",
    );
    server.write_config("{\"automations\":false}");
    let marker = server.directory.join("disabled-marker.txt");
    std::thread::sleep(Duration::from_millis(500));
    assert!(!marker.exists(), "automation ran while directory automations were disabled");

    let (status, body) = http_request(server.port, "GET", &format!("/api/experimental/automation/{id}"), None);
    assert_eq!(status, 403, "disabled automation get body: {body}");

    // Re-enabling does not immediately boot the location again: the due slot
    // is deferred for an hour after the disabled attempt (upstream
    // `DISABLED_RETRY`), then catches up once the retry time has passed.
    server.write_config("{\"automations\":true}");
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        !marker.exists(),
        "automation retried during the hourly disabled-location deferral"
    );
    let conn = rusqlite::Connection::open(&server.db_path).expect("open db to expire disabled retry");
    let text: String = conn
        .query_row("SELECT data_json FROM automations WHERE id = ?1", [&id], |row| row.get(0))
        .expect("automation row exists");
    let mut record: serde_json::Value = serde_json::from_str(&text).expect("automation json");
    assert_eq!(record["lastOutcome"], "disabled", "disabled outcome before retry: {record}");
    record["_retryAt"] = serde_json::json!(0);
    conn.execute(
        "UPDATE automations SET data_json = ?2 WHERE id = ?1",
        rusqlite::params![&id, record.to_string()],
    )
    .expect("expire disabled retry");
    drop(conn);
    server.restart();
    assert!(
        wait_for_file(&marker, Duration::from_secs(5)),
        "automation did not run after the disabled retry elapsed"
    );
    let current = poll_until_done(server.port, &id, Instant::now() + Duration::from_secs(5));
    assert_eq!(current["runCount"], 1, "automation runCount after retry: {current}");
    assert!(
        matches!(current["lastOutcome"].as_str(), Some("fired" | "late")),
        "automation outcome after retry: {current}"
    );
}

/// Regression: the scheduler must not hold its global tick lock across a long
/// shell action. A slow due automation (created first, so selected first) must
/// not delay a second due automation; both run concurrently in independent
/// claimed tasks.
#[test]
fn scheduler_runs_due_actions_concurrently_without_holding_tick_lock() {
    let server = start_server();
    server.write_config("{\"automations\":true}");
    let session_id = create_session(server.port);
    let slow_id = create_shell_automation(
        server.port,
        &session_id,
        "slow",
        "in 100 millis",
        "sleep 2; echo slow > slow-marker.txt",
    );
    let fast_id = create_shell_automation(server.port, &session_id, "fast", "in 100 millis", "echo fast > fast-marker.txt");

    let fast_marker = server.directory.join("fast-marker.txt");
    let slow_marker = server.directory.join("slow-marker.txt");
    assert!(
        wait_for_file(&fast_marker, Duration::from_millis(1200)),
        "fast automation was blocked behind the slow action"
    );
    assert!(
        !slow_marker.exists(),
        "slow action should still be running when the fast action completes"
    );

    let fast = poll_until_done(server.port, &fast_id, Instant::now() + Duration::from_secs(5));
    assert_eq!(fast["runCount"], 1, "fast runCount: {fast}");
    assert_eq!(fast["lastOutcome"], "fired", "fast outcome: {fast}");

    let slow = poll_until_done(server.port, &slow_id, Instant::now() + Duration::from_secs(7));
    assert_eq!(slow["runCount"], 1, "slow runCount: {slow}");
    assert_eq!(slow["lastOutcome"], "fired", "slow outcome: {slow}");
    assert!(
        slow["lastOutput"].as_str().unwrap_or("").contains("Exit code: 0"),
        "slow output: {slow}"
    );
}

fn create_prompt_automation(port: u16, session_id: &str, name: &str, at: &str, prompt: &str) -> String {
    let payload = serde_json::json!({
        "sessionID": session_id,
        "name": name,
        "trigger": {"type": "at", "at": at},
        "action": {"type": "prompt", "prompt": prompt},
    })
    .to_string();
    let (status, body) = http_request(port, "POST", "/api/experimental/automation", Some(&payload));
    assert_eq!(status, 200, "prompt automation create body: {body}");
    let parsed: serde_json::Value = serde_json::from_str(&body).expect("automation create json");
    parsed["data"]["id"].as_str().expect("automation id string").to_owned()
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn seed_synthetic_message_and_inbox(db_path: &Path, session_id: &str, message_id: &str, text: &str) {
    let conn = rusqlite::Connection::open(db_path).expect("open scheduler db for seeding");
    let seq: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(seq), 0) + 1 FROM messages WHERE session_id = ?1",
            [session_id],
            |row| row.get(0),
        )
        .expect("next message seq");
    let now = now_ms();
    let message = serde_json::json!({
        "id": message_id,
        "sessionID": session_id,
        "role": "synthetic",
        "type": "synthetic",
        "text": text,
        "content": [{"type": "text", "text": text}],
        "synthetic": true,
        "description": "Automation \"once\"",
        "metadata": {"source": "automation"},
        "time": {"created": now},
    });
    conn.execute(
        "INSERT OR REPLACE INTO messages(id, session_id, data_json, time_created, seq, time_updated) \
         VALUES(?1, ?2, ?3, ?4, ?5, ?4)",
        rusqlite::params![message_id, session_id, message.to_string(), now, seq],
    )
    .expect("insert synthetic message row");
    let payload = serde_json::json!({
        "text": text,
        "description": "Automation \"once\"",
        "metadata": {"source": "automation"},
    });
    conn.execute(
        "INSERT OR REPLACE INTO inbox_items(id, session_id, kind, payload_json, delivery, time_created, consumed, enqueued_seq) \
         VALUES(?1, ?2, 'synthetic', ?3, 'steer', ?4, 0, ?5)",
        rusqlite::params![message_id, session_id, payload.to_string(), now, seq],
    )
    .expect("insert synthetic inbox row");
    conn.execute("UPDATE sessions SET doorbell = 1 WHERE id = ?1", [session_id])
        .expect("ring doorbell for seeded admission");
}

#[test]
fn scheduler_reconciles_prompt_admitted_before_crash_without_duplicate() {
    let mut server = start_server();
    server.write_config("{\"automations\":true}");
    let session_id = create_session(server.port);
    let name = "once";
    let id = create_prompt_automation(server.port, &session_id, name, "in 1500 millis", "once");
    let message_id = format!("msg_{id}_1");
    server.kill_child();
    // The previous process admitted run 1 and died before advancing the row.
    seed_synthetic_message_and_inbox(&server.db_path, &session_id, &message_id, "once");
    server.restart();

    let deadline = Instant::now() + Duration::from_secs(6);
    let current = loop {
        let (status, body) = http_request(server.port, "GET", &format!("/api/experimental/automation/{id}"), None);
        assert_eq!(status, 200, "automation get body: {body}");
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("automation get json");
        if parsed["data"]["status"].as_str() == Some("done") && parsed["data"]["runCount"] == 1 {
            break parsed["data"].clone();
        }
        if Instant::now() >= deadline {
            panic!("crash-admitted automation did not settle: {body}");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(current["status"], "done", "automation settled done: {current}");
    assert_eq!(current["runCount"], 1, "run counted once: {current}");
    assert_eq!(current["lastOutcome"], "fired", "automation outcome: {current}");

    let (status, body) = http_request(server.port, "GET", &format!("/api/session/{session_id}/message"), None);
    assert_eq!(status, 200, "messages body: {body}");
    let parsed: serde_json::Value = serde_json::from_str(&body).expect("messages json");
    let items = parsed["data"].as_array().cloned().unwrap_or_default();
    let matching = items
        .iter()
        .filter(|item| item.get("id").and_then(|v| v.as_str()) == Some(message_id.as_str()))
        .count();
    assert_eq!(matching, 1, "crash-admitted prompt must not duplicate: {body}");
    let synthetic = items
        .iter()
        .filter(|item| item.get("type").and_then(|v| v.as_str()) == Some("synthetic"))
        .count();
    assert_eq!(synthetic, 1, "exactly one synthetic automation message: {body}");

    let conn = rusqlite::Connection::open(&server.db_path).expect("open scheduler db assertions");
    let message_rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM messages WHERE id = ?1", [&message_id], |row| row.get(0))
        .expect("message row count");
    assert_eq!(message_rows, 1, "persisted synthetic message stays unique");
    let inbox_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM inbox_items WHERE id = ?1 AND session_id = ?2 AND kind = 'synthetic'",
            rusqlite::params![&message_id, &session_id],
            |row| row.get(0),
        )
        .expect("inbox row count");
    assert_eq!(inbox_rows, 1, "persisted inbox item stays unique");
}

#[test]
fn scheduler_rewakes_pending_automation_prompt_on_boot() {
    let mut server = start_server();
    server.write_config("{\"automations\":true}");
    let session_id = create_session(server.port);
    let id = create_prompt_automation(server.port, &session_id, "later", "in 1 hour", "later");
    let message_id = format!("msg_{id}_wake");
    server.kill_child();
    seed_synthetic_message_and_inbox(&server.db_path, &session_id, &message_id, "later");
    let conn = rusqlite::Connection::open(&server.db_path).expect("open db to attach lastMessageID");
    let text: String = conn
        .query_row("SELECT data_json FROM automations WHERE id = ?1", [&id], |row| row.get(0))
        .expect("stored automation row");
    let mut record: serde_json::Value = serde_json::from_str(&text).expect("automation json");
    record["_lastMessageID"] = serde_json::json!(message_id);
    conn.execute(
        "UPDATE automations SET data_json = ?2 WHERE id = ?1",
        rusqlite::params![id, record.to_string()],
    )
    .expect("attach lastMessageID");
    drop(conn);

    server.restart();
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        let (status, body) = http_request(server.port, "GET", &format!("/api/session/{session_id}/inbox"), None);
        assert_eq!(status, 200, "inbox body: {body}");
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("inbox json");
        let pending = parsed["data"].as_array().map(Vec::len).unwrap_or(0);
        if pending == 0 {
            break;
        }
        if Instant::now() >= deadline {
            panic!("pending automation prompt was not rewoken on boot: {body}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let conn = rusqlite::Connection::open(&server.db_path).expect("open db for consumed check");
    let consumed: i64 = conn
        .query_row("SELECT consumed FROM inbox_items WHERE id = ?1", [&message_id], |row| row.get(0))
        .expect("inbox row exists");
    assert_eq!(consumed, 1, "boot rewake claimed the pending prompt");
}

#[test]
fn scheduler_picks_up_external_automation_created_while_leading() {
    let server = start_server();
    server.write_config("{\"automations\":true}");
    let session_id = create_session(server.port);
    let now = now_ms();
    let id = format!("aut_external_{}", unique_suffix().replace('-', ""));
    let record = serde_json::json!({
        "id": id,
        "projectID": "global",
        "sessionID": session_id,
        "directory": server.directory.display().to_string(),
        "name": "external",
        "trigger": {"type": "at", "at": "in 300 millis"},
        "tz": "UTC",
        "action": {"type": "shell", "command": "echo external > external-marker.txt"},
        "status": "active",
        "nextDueAt": now + 300,
        "runCount": 0,
        "time": {"created": now, "updated": now},
    });
    let conn = rusqlite::Connection::open(&server.db_path).expect("open db for external insert");
    conn.execute(
        "INSERT INTO automations(id, data_json, updated) VALUES(?1, ?2, ?3)",
        rusqlite::params![id, record.to_string(), now],
    )
    .expect("insert external automation");
    drop(conn);

    let marker = server.directory.join("external-marker.txt");
    assert!(
        wait_for_file(&marker, Duration::from_secs(6)),
        "leader did not pick up externally inserted automation"
    );
    let current = poll_until_done(server.port, &id, Instant::now() + Duration::from_secs(4));
    assert_eq!(current["status"], "done", "external automation done: {current}");
    assert_eq!(current["runCount"], 1, "external automation runCount: {current}");
    assert_eq!(current["lastOutcome"], "fired", "external automation outcome: {current}");
}

#[test]
fn rust_automation_api_mirrors_upstream_automation_table() {
    let server = start_server();
    server.write_config("{\"automations\":true}");
    let session_id = create_session(server.port);
    let payload = serde_json::json!({
        "sessionID": session_id,
        "name": "sync",
        "trigger": {"type": "every", "every": "1 hour"},
        "action": {"type": "prompt", "prompt": "ping"},
    })
    .to_string();
    let (status, body) = http_request(server.port, "POST", "/api/experimental/automation", Some(&payload));
    assert_eq!(status, 200, "create body: {body}");
    let parsed: serde_json::Value = serde_json::from_str(&body).expect("create json");
    let id = parsed["data"]["id"].as_str().expect("automation id").to_owned();
    let conn = rusqlite::Connection::open(&server.db_path).expect("open db");
    let row: (String, Option<String>, String, String, String, String, String, String, i64, i64) = conn
        .query_row(
            "SELECT project_id, session_id, directory, name, trigger, tz, action, status, run_count, failures \
             FROM automation WHERE id = ?1",
            [&id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                    row.get(9)?,
                ))
            },
        )
        .expect("upstream automation row after create");
    assert_eq!(row.0, "global");
    assert_eq!(row.1.as_deref(), Some(session_id.as_str()));
    assert_eq!(row.2, server.directory.display().to_string());
    assert_eq!(row.3, "sync");
    let trigger: serde_json::Value = serde_json::from_str(&row.4).expect("trigger json");
    assert_eq!(trigger, serde_json::json!({"type": "every", "every": "1 hour"}));
    assert_eq!(row.5, "UTC");
    let action: serde_json::Value = serde_json::from_str(&row.6).expect("action json");
    assert_eq!(action["type"], "prompt");
    assert_eq!(action["prompt"], "ping");
    assert_eq!(row.7, "active");
    assert_eq!(row.8, 0);
    assert_eq!(row.9, 0);
    let next_due: Option<i64> = conn
        .query_row("SELECT next_due_at FROM automation WHERE id = ?1", [&id], |row| row.get(0))
        .expect("next_due_at");
    assert!(next_due.is_some(), "active timer has next_due_at");

    // Pause and resume update the upstream lifecycle column.
    let (status, body) = http_request(
        server.port,
        "POST",
        &format!("/api/experimental/automation/{id}/pause"),
        Some(""),
    );
    assert_eq!(status, 200, "pause body: {body}");
    let paused: String = conn
        .query_row("SELECT status FROM automation WHERE id = ?1", [&id], |row| row.get(0))
        .expect("paused status");
    assert_eq!(paused, "paused");
    let (status, body) = http_request(
        server.port,
        "POST",
        &format!("/api/experimental/automation/{id}/resume"),
        Some(""),
    );
    assert_eq!(status, 200, "resume body: {body}");
    let resumed: String = conn
        .query_row("SELECT status FROM automation WHERE id = ?1", [&id], |row| row.get(0))
        .expect("resumed status");
    assert_eq!(resumed, "active");

    // PATCH mirrors the renamed record and deletes remove both stores.
    let (status, body) = http_request(
        server.port,
        "PATCH",
        &format!("/api/experimental/automation/{id}"),
        Some(r#"{"name":"renamed"}"#),
    );
    assert_eq!(status, 200, "patch body: {body}");
    let renamed: String = conn
        .query_row("SELECT name FROM automation WHERE id = ?1", [&id], |row| row.get(0))
        .expect("renamed name");
    assert_eq!(renamed, "renamed");
    let (status, body) = http_request(
        server.port,
        "DELETE",
        &format!("/api/experimental/automation/{id}"),
        None,
    );
    assert_eq!(status, 204, "delete body: {body}");
    let upstream_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM automation WHERE id = ?1", [&id], |row| row.get(0))
        .expect("upstream count");
    let private_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM automations WHERE id = ?1", [&id], |row| row.get(0))
        .expect("private count");
    assert_eq!(upstream_count, 0, "upstream row deleted");
    assert_eq!(private_count, 0, "Rust row deleted");
}

#[test]
fn upstream_automation_rows_load_list_and_run_in_rust() {
    let server = start_server();
    server.write_config("{\"automations\":true}");
    let session_id = create_session(server.port);
    let now = now_ms();
    let id = format!("aut_ts_{}", unique_suffix().replace('-', ""));
    let conn = rusqlite::Connection::open(&server.db_path).expect("open db for upstream automation seed");
    conn.execute(
        "INSERT INTO automation(id, project_id, session_id, directory, name, trigger, tz, action, status, \
             next_due_at, expires_at, run_count, failures, last_run_at, last_message_id, last_outcome, \
             last_output, timeout, retry_at, state, event_position, time_created, time_updated) \
         VALUES(?1, 'global', ?2, ?3, 'from-ts', ?4, 'UTC', ?5, 'active', ?6, NULL, 0, 0, NULL, NULL, NULL, \
             NULL, NULL, NULL, NULL, NULL, ?7, ?7)",
        rusqlite::params![
            &id,
            &session_id,
            server.directory.display().to_string(),
            serde_json::json!({"type": "at", "at": "in 300 millis"}).to_string(),
            serde_json::json!({"type": "shell", "command": "echo upstream-loaded > loaded-marker.txt"}).to_string(),
            now + 300,
            now,
        ],
    )
    .expect("seed upstream automation row");
    // Older TS shapes: event_position `{agent}` without cursor, and one with extra `id`.
    let watch_id = format!("aut_ts_watch_{}", unique_suffix().replace('-', ""));
    conn.execute(
        "INSERT INTO automation(id, project_id, session_id, directory, name, trigger, tz, action, status, \
             next_due_at, expires_at, run_count, failures, last_run_at, last_message_id, last_outcome, \
             last_output, timeout, retry_at, state, event_position, time_created, time_updated) \
         VALUES(?1, 'global', ?2, ?3, 'watch', ?4, 'UTC', ?5, 'paused', NULL, NULL, 0, 0, NULL, NULL, NULL, \
             NULL, NULL, NULL, NULL, ?6, ?7, ?7)",
        rusqlite::params![
            &watch_id,
            &session_id,
            server.directory.display().to_string(),
            serde_json::json!({"type": "event", "server": "ci", "event": "build.changed"}).to_string(),
            serde_json::json!({"type": "prompt", "prompt": "build changed"}).to_string(),
            serde_json::json!({"agent": "build"}).to_string(),
            now,
        ],
    )
    .expect("seed older upstream watch row");
    drop(conn);

    let marker = server.directory.join("loaded-marker.txt");
    assert!(
        wait_for_file(&marker, Duration::from_secs(6)),
        "Rust did not pick up and run the upstream automation row"
    );
    let current = poll_until_done(server.port, &id, Instant::now() + Duration::from_secs(4));
    assert_eq!(current["status"], "done", "upstream row settled: {current}");
    assert_eq!(current["name"], "from-ts", "upstream row name visible: {current}");
    assert_eq!(current["runCount"], 1, "upstream row run count: {current}");
    assert_eq!(current["lastOutcome"], "fired", "upstream row outcome: {current}");
    let conn = rusqlite::Connection::open(&server.db_path).expect("open db assertions");
    let (status, run_count, outcome): (String, i64, Option<String>) = conn
        .query_row(
            "SELECT status, run_count, last_outcome FROM automation WHERE id = ?1",
            [&id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("updated upstream automation row");
    assert_eq!(status, "done");
    assert_eq!(run_count, 1);
    assert_eq!(outcome.as_deref(), Some("fired"));
    let next_due: Option<i64> = conn
        .query_row("SELECT next_due_at FROM automation WHERE id = ?1", [&id], |row| row.get(0))
        .expect("upstream next_due cleared");
    assert_eq!(next_due, None, "finished timer clears next_due_at");

    let (status, watch_body) = http_request(
        server.port,
        "GET",
        &format!("/api/experimental/automation/{watch_id}"),
        None,
    );
    assert_eq!(status, 200, "older watch row visible: {watch_body}");
    let watch: serde_json::Value = serde_json::from_str(&watch_body).expect("watch json");
    assert_eq!(watch["data"]["status"], "paused");
    assert_eq!(watch["data"]["name"], "watch");
    assert_eq!(watch["data"]["trigger"]["event"], "build.changed");
}
