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

fn start_server() -> Server {
    let serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let suffix = unique_suffix();
    let directory = std::env::temp_dir().join(format!("opencode-rust-automation-scheduler-{suffix}"));
    std::fs::create_dir_all(&directory).expect("create temp directory for scheduler server");
    let db_path = std::env::temp_dir().join(format!("opencode-rust-automation-scheduler-{suffix}.db"));
    let child = Command::new(env!("CARGO_BIN_EXE_opencode-rust"))
        .env("OPENCODE_RUST_PORT", PORT.to_string())
        .env("OPENCODE_RUST_HOST", HOST)
        .env("OPENCODE_RUST_DB", &db_path)
        .env("OPENCODE_RUST_DIRECTORY", &directory)
        .env_remove("OPENCODE_RUST_PASSWORD")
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
    let server = start_server();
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

    // Re-enabling lets the still-due automation catch up and finish.
    server.write_config("{\"automations\":true}");
    assert!(
        wait_for_file(&marker, Duration::from_secs(5)),
        "automation did not run after directory was re-enabled"
    );
    let current = poll_until_done(server.port, &id, Instant::now() + Duration::from_secs(5));
    assert_eq!(current["runCount"], 1, "automation runCount after re-enable: {current}");
    assert_eq!(current["lastOutcome"], "fired", "automation outcome after re-enable: {current}");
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
