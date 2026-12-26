//! Black-box wire port of upstream `pty-socket.test.ts` +
//! `pty-socket.property.test.ts` (R27-2, docs/r26-remaining.md top-5 #3).
//!
//! Upstream drives the generic `runPtySocket`
//! (`packages/server/src/handlers/pty-socket.ts`) directly with a fake
//! Effect `Socket` + `Queue`. That runner is shared by two routes:
//!
//! * classic `pty.connect` (`handlers/pty.ts`): raw text replay chunks
//!   + a `0x00`-byte JSON cursor meta frame out, raw input in. Already
//!   mirrored black-box in `tests/official_pty.rs` (ordered input /
//!   close-through / blocked-drain legs against `ws_handler`); NOT
//!   re-ported here (this round pins `ws_handler_attached`).
//! * persistent `persistentPty.connect`
//!   (`handlers/persistent-pty.ts`): `attached` JSON, binary replay,
//!   `replay_complete` JSON, binary live output; input-protocol-1
//!   5-byte-header frames in. This file ports the wire-observable legs
//!   of both upstream files against that route (local hub handler
//!   `pty_ws::ws_handler_attached`, plus one daemon-root test against
//!   the `ws_handler_daemon` subscribe bridge).
//!
//! ## Leg mapping (upstream assertion -> here)
//!
//! WIRE (ported, active tests below):
//! - pty-socket #1 input in order + detach on client close (1000):
//!   `client_close_and_abrupt_drop_detach_terminal_survives` (framed
//!   order, server close, no frames after, terminal not re-run,
//!   abrupt TCP drop also detaches exactly the subscriber).
//! - pty-socket #2 queued output through the close frame, nothing
//!   after: `exit_output_through_exited_then_close` (binary output
//!   before `exited` JSON before close opcode; silence after).
//! - pty-socket #3 socket failure while drain blocked detaches:
//!   abrupt-drop half ported in the client-close test; the blocked-
//!   drain flood precondition is EXCLUDED here (heavy/flaky; the
//!   ordinary-handler flood leg lives in official_pty.rs).
//! - pty-socket #4 interrupt detaches: no Fiber surface on the wire;
//!   mapped to the externally triggered shutdown
//!   `location_reload_closes_1012_terminal_survives`.
//! - property invariants (ordered outbound, nothing after close,
//!   detach-once, clean-close success): replay/live ordering and
//!   post-close silence in `property_replay_equals_produced_...` +
//!   exit/close tests; detach-once via controller generation steps
//!   in `observer_promotion_...` and the property's monotonic
//!   generations.
//! - persistent wire shapes from `handlers/persistent-pty.ts` +
//!   `core/persistent-pty/daemon.ts` (the protocol `runPtySocket`
//!   callers speak): attached/replay_complete fields, binary replay
//!   and live output, cursor clamping/past-tail, truncated flag,
//!   framed type 0/1 + invalid-frame dropping, readiness ordering,
//!   `resized` records, `controller_changed`, close codes
//!   4404/1012: the remaining tests.
//!
//! IN-PROCESS (excluded, no wire analogue — documented, not faked):
//! - Fake-socket mechanics: `takeBetween` pull batching, the
//!   `writeAll`-must-die assertion, reader/writer latency schedules,
//!   `onOpen` Effect latency interleaving. Frame coalescing/splitting
//!   is TCP+tungstenite internal; only payload concatenation + order
//!   are wire-observable, and that is what the property asserts.
//! - Effect `Exit`/`Cause` taxonomy (clean close = Success, socket
//!   read/write failure = die with `SocketReadError`/`SocketWriteError`
//!   defect, interrupt honored). A wire client sees a close frame (or
//!   EOF/RST), never an Exit value; mapped to close-code / detach
//!   effects above.
//! - `failNextWrite` injection and blocked-drain timing races.
//! - Queue offer/take ordering inside one process (single queue
//!   drain): wire equivalent is per-socket frame order, asserted.
//!
//! ## Divergences found
//!
//! Fixed in R28-1 (raw-socket wire-verified, local hub + daemon
//! bridge): (1) early input — input arriving before the attach
//! handshake completes is now dropped, matching upstream
//! `onMessage` (`handlers/persistent-pty.ts:285`): the local
//! handler drains frames buffered before the `attached` send, the
//! daemon bridge no longer queues `pending_inputs`. (2) Exit
//! close — after the `exited` frame both handlers now send close
//! code 1000 with an empty reason (upstream `CloseEvent(1000)`),
//! not an empty-payload close frame. (4) Client-close echo — a
//! clean client close is now echoed: tungstenite queues its close
//! reply when the peer frame is read, and the handlers flush it
//! (a 1000 close with no reason echoes payload `03e8`); previously
//! the wire showed a bare TCP EOF.
//!
//! Remaining (documented, not fixed this round):
//!
//! 1. `resized.checkpoint` payload (R29-1; R42 VT): upstream sends
//!    base64 serialized VT (ghostty) state. Rust now sends a
//!    segment-equivalent VT repaint from an alacritty_terminal
//!    emulator (visible screen, colors, cursor, alt-screen) — NOT
//!    byte-identical ghostty output. Wire shape matches upstream
//!    assertions (string; snapshot checkpoint decodes to non-empty
//!    bytes when the screen has content — the only shape
//!    `persistent-pty.test.ts` asserts, no exact VT bytes anywhere).
//!    The leg below decodes and pins the VT repaint prefix/content.
//! 2. Post-spawn resize (R30-4; R42 fallback relay): on
//!    master-backed terminals (unix `portable-pty` spawn, preferred
//!    for sized creates) a later resize is a real `TIOCSWINSZ`
//!    through the retained master — the running child observes it
//!    (`stty size` legs in `tests/official_pty.rs` + the
//!    `resize_is_observed_by_child_stty_size` wire leg below) — AND
//!    the recorded size changes, so the `resized` broadcasts and
//!    `info.size` asserted below hold either way. On the
//!    `script`+fd-scrubbing-wrapper fallback (no master held) a
//!    later resize is now also applied for real on Linux via the
//!    slave-`stty` relay in `pty_ws::script_fallback_resize`
//!    (discover the `/dev/pts/N` slave from a descendant's std fd,
//!    external `stty` does the `TIOCSWINSZ`); off Linux it stays
//!    record-only. The fallback-specific pins live in the
//!    `pty_ws.rs` unit tests (`script_fallback_...` observes the new
//!    size, `stdio_fallback_...` pins record-only) because this wire
//!    suite cannot force the fallback: the server prefers the master
//!    spawn in-process and no env/PATH knob disables it. On the
//!    stdio fallback (no tty at all) resize stays record-only: only
//!    the recorded size visible in Info/`attached.info` changes.
//! 3. (Fixed r27) Phantom controller after sole-controller detach:
//!    `attach_promote_latest_locked` now clears `state.controller`
//!    when no subscribers remain, matching upstream
//!    `promote_latest` (`process-daemon/service.rs:1533,2086`).
//!    Pinned by `sole_controller_detach_allows_new_controller_without_takeover`.
//!
//! Port 14225 is reserved for this binary (14211..=14224 taken by the
//! other official_* binaries).

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PORT: u16 = 14225;
const HOST: &str = "127.0.0.1";
const COLLECTION: &str = "/api/experimental/persistent-pty";
const SESSION: &str = "ses_pty_socket";
const TIMEOUT: Duration = Duration::from_secs(5);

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
            let _ = std::fs::remove_file(format!("{}{suffix}", self.db_path.display()));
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

fn spawn_server(pty_root: Option<&std::path::Path>) -> Server {
    let serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let suffix = unique_suffix();
    let directory = std::env::temp_dir().join(format!("opencode-rust-pty-socket-{suffix}"));
    std::fs::create_dir_all(&directory).expect("create temp directory");
    let db_path = std::env::temp_dir().join(format!("opencode-rust-pty-socket-{suffix}.db"));
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_opencode-rust"));
    cmd.env("OPENCODE_RUST_PORT", PORT.to_string())
        .env("OPENCODE_RUST_HOST", HOST)
        .env("OPENCODE_RUST_DB", &db_path)
        .env("OPENCODE_RUST_DIRECTORY", &directory)
        // Deterministic mode: local tests must never inherit a stray
        // daemon root from the runner environment (and vice versa).
        .env_remove("OPENCODE_RUST_PTY_HANDOFF_DIRECTORY")
        .env_remove("OPENCODE_RUST_PTY_HANDOFF_INSTANCE_ID")
        .env_remove("OPENCODE_RUST_PTY_HANDOFF_TICKET")
        .env_remove("OPENCODE_RUST_PTY_HANDOFF_EXPIRES_AT");
    match pty_root {
        Some(root) => {
            cmd.env("OPENCODE_RUST_PTY_ROOT", root);
        }
        None => {
            cmd.env_remove("OPENCODE_RUST_PTY_ROOT");
        }
    }
    let child = cmd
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
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => panic!("opencode-rust exited early with {status}"),
                Ok(None) => {}
                Err(err) => panic!("poll opencode-rust child: {err}"),
            }
            if let Ok((status, _)) = try_http("GET", self.port, "/api/info", None, None) {
                if status == 200 {
                    return;
                }
            }
            assert!(Instant::now() < deadline, "server did not become ready");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

// --- HTTP helpers (minimal, std-only) ---

fn try_http(method: &str, port: u16, path: &str, body: Option<&str>, header: Option<&str>) -> std::io::Result<(u16, String)> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let payload = body.unwrap_or("");
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {HOST}:{port}\r\nAccept: application/json\r\nConnection: close\r\n");
    if body.is_some() {
        req.push_str("Content-Type: application/json\r\n");
        req.push_str(&format!("Content-Length: {}\r\n", payload.len()));
    }
    if let Some(h) = header {
        req.push_str(h);
        req.push_str("\r\n");
    }
    req.push_str("\r\n");
    req.push_str(payload);
    stream.write_all(req.as_bytes())?;
    let mut raw: Vec<u8> = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        if http_complete(&raw) {
            break;
        }
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
            Err(err) if matches!(err.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) && !raw.is_empty() => break,
            Err(err) => return Err(err),
        }
    }
    parse_http(&raw)
}

fn http(method: &str, port: u16, path: &str, body: Option<&str>) -> (u16, String) {
    try_http(method, port, path, body, None).unwrap_or_else(|e| panic!("{method} {path} failed: {e}"))
}

fn http_post_header(port: u16, path: &str, body: &str, header: &str) -> (u16, String) {
    try_http("POST", port, path, Some(body), Some(header)).unwrap_or_else(|e| panic!("POST {path} failed: {e}"))
}

fn find_header_end(raw: &[u8]) -> Option<(usize, usize)> {
    raw.windows(4).position(|w| w == b"\r\n\r\n").map(|p| (p, 4))
}

fn header_value(headers: &str, name: &str) -> Option<String> {
    headers.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim().eq_ignore_ascii_case(name).then(|| value.trim().to_string())
    })
}

fn http_complete(raw: &[u8]) -> bool {
    let Some((end, sep)) = find_header_end(raw) else { return false };
    let headers = String::from_utf8_lossy(&raw[..end]);
    if headers.to_ascii_lowercase().contains("transfer-encoding: chunked") {
        let body = &raw[end + sep..];
        return body.ends_with(b"0\r\n\r\n") || decode_chunked(body).is_some();
    }
    match header_value(&headers, "content-length").and_then(|v| v.parse::<usize>().ok()) {
        Some(len) => raw.len() - (end + sep) >= len,
        None => {
            // Responses without a length (e.g. 204) are complete at the
            // header terminator only when the peer closed; the read
            // loop's timeout breaks that case.
            false
        }
    }
}

fn decode_chunked(body: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    loop {
        let line_end = body[pos..].iter().position(|&b| b == b'\n')? + pos;
        let size_str = String::from_utf8_lossy(&body[pos..line_end]);
        let size = usize::from_str_radix(size_str.trim().split(';').next()?.trim(), 16).ok()?;
        pos = line_end + 1;
        if size == 0 {
            return Some(out);
        }
        if body.len() < pos + size {
            return None;
        }
        out.extend_from_slice(&body[pos..pos + size]);
        pos += size;
        if body.get(pos) == Some(&b'\r') {
            pos += 1;
        }
        if body.get(pos) == Some(&b'\n') {
            pos += 1;
        }
    }
}

fn parse_http(raw: &[u8]) -> std::io::Result<(u16, String)> {
    let invalid = || std::io::Error::new(std::io::ErrorKind::InvalidData, "malformed HTTP response");
    let (end, sep) = find_header_end(raw).ok_or_else(invalid)?;
    let headers = String::from_utf8_lossy(&raw[..end]).into_owned();
    let status: u16 = headers
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|t| t.parse().ok())
        .ok_or_else(invalid)?;
    let body = &raw[end + sep..];
    let decoded: Vec<u8> = if headers.to_ascii_lowercase().contains("transfer-encoding: chunked") {
        decode_chunked(body).unwrap_or_else(|| body.to_vec())
    } else if let Some(len) = header_value(&headers, "content-length").and_then(|v| v.parse::<usize>().ok()) {
        body[..body.len().min(len)].to_vec()
    } else {
        body.to_vec()
    };
    Ok((status, String::from_utf8_lossy(&decoded).into_owned()))
}

// --- JSON field extraction (string-level; frames are server-shaped) ---

fn field_u64(text: &str, field: &str) -> u64 {
    let needle = format!("\"{field}\":");
    let pos = text.find(&needle).unwrap_or_else(|| panic!("field {field} in: {text}")) + needle.len();
    let rest = text[pos..].trim_start();
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().unwrap_or_else(|_| panic!("numeric field {field} in: {text}"))
}

fn field_bool(text: &str, field: &str) -> bool {
    let needle = format!("\"{field}\":");
    let pos = text.find(&needle).unwrap_or_else(|| panic!("field {field} in: {text}")) + needle.len();
    let rest = text[pos..].trim_start();
    if rest.starts_with("true") {
        true
    } else if rest.starts_with("false") {
        false
    } else {
        panic!("bool field {field} in: {text}")
    }
}

fn field_str(text: &str, field: &str) -> String {
    // Tolerates pretty spacing (`"field": "value"`, service.json) as
    // well as compact frames (`"field":"value"`).
    let needle = format!("\"{field}\":");
    let pos = text.find(&needle).unwrap_or_else(|| panic!("field {field} in: {text}")) + needle.len();
    let rest = text[pos..].trim_start();
    let rest = rest.strip_prefix('"').unwrap_or_else(|| panic!("string field {field} in: {text}"));
    let end = rest.find('"').unwrap_or_else(|| panic!("unterminated field {field} in: {text}"));
    rest[..end].to_string()
}

/// `"<field>":<number>` after the first `"<anchor>":{` (nested object).
fn nested_u64(text: &str, anchor: &str, field: &str) -> u64 {
    let a = format!("\"{anchor}\":{{");
    let start = text.find(&a).unwrap_or_else(|| panic!("anchor {anchor} in: {text}")) + a.len();
    field_u64(&text[start..], field)
}

fn extract_id(body: &str) -> String {
    field_str(body, "id")
}

fn output_tail(body: &str) -> u64 {
    nested_u64(body, "output", "tail")
}

// --- Persistent terminal helpers ---

fn create_terminal(port: u16, dir: &str, script: &str, title: &str) -> String {
    let path = format!("/api/experimental/session/{SESSION}/terminal");
    // Upstream-style child setup (R29-4): persistent children are now
    // real PTYs (script+wrapper chain), whose kernel echo would
    // duplicate every typed line next to `cat`'s own output. Upstream
    // test children prefix `stty -echo;` for exactly this reason
    // (`persistent-pty.test.ts:57,161,370`); the spawn itself never
    // touches termios. ONLCR still applies, so produced lines end
    // `\r\n` on the wire — expectations below pin that form.
    let body = format!(
        "{{\"command\":\"/bin/sh\",\"args\":[\"-c\",\"stty -echo; {script}\"],\"cwd\":\"{dir}\",\"sessionID\":\"{SESSION}\",\"title\":\"{title}\",\"env\":{{}},\"size\":{{\"cols\":80,\"rows\":24}}}}"
    );
    let (status, resp) = http("POST", port, &path, Some(&body));
    assert_eq!(status, 200, "POST {path} body: {resp}");
    let id = extract_id(&resp);
    assert!(id.starts_with("pty_persistent_"), "persistent id: {id}");
    id
}

fn mint_ticket(port: u16, id: &str) -> String {
    let path = format!("{COLLECTION}/{id}/connect-token");
    let (status, body) = http_post_header(port, &path, "{}", "x-opencode-ticket: 1");
    assert_eq!(status, 200, "POST {path} body: {body}");
    field_str(&body, "ticket")
}

fn wait_tail(port: u16, id: &str, at_least: u64) -> u64 {
    let path = format!("{COLLECTION}/{id}/snapshot");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (status, body) = http("GET", port, &path, None);
        assert_eq!(status, 200, "GET {path} body: {body}");
        let tail = output_tail(&body);
        if tail >= at_least {
            return tail;
        }
        assert!(Instant::now() < deadline, "tail never reached {at_least}: {body}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn wait_snapshot_contains(port: u16, id: &str, needle: &str) {
    let path = format!("{COLLECTION}/{id}/snapshot");
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let (status, body) = http("GET", port, &path, None);
        assert_eq!(status, 200, "GET {path} body: {body}");
        if body.contains(needle) {
            return;
        }
        assert!(Instant::now() < deadline, "snapshot never contained {needle:?}: {body}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn delete_terminal(port: u16, id: &str) {
    let path = format!("{COLLECTION}/{id}");
    let (status, body) = http("DELETE", port, &path, None);
    assert!(status == 204 || status == 404, "DELETE {path} -> {status} body: {body}");
}

// --- Minimal std-only WebSocket client preserving frame opcodes/order ---

const WS_KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";
const WS_MASK: [u8; 4] = [0x37, 0xfa, 0x21, 0x3d];
const OP_TEXT: u8 = 1;
const OP_BINARY: u8 = 2;
const OP_CLOSE: u8 = 8;

struct Ws {
    stream: TcpStream,
    /// Every frame received, in wire order: (opcode, payload).
    frames: Vec<(u8, Vec<u8>)>,
    /// True once the TCP peer has EOF/RST-closed (distinguishes a
    /// bare server EOF from a read timeout).
    closed: bool,
}

impl Ws {
    fn connect(port: u16, path: &str) -> Ws {
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let mut stream = TcpStream::connect_timeout(&addr, TIMEOUT).unwrap_or_else(|e| panic!("ws connect {path}: {e}"));
        stream.set_read_timeout(Some(TIMEOUT)).expect("read timeout");
        stream.set_write_timeout(Some(TIMEOUT)).expect("write timeout");
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {HOST}:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {WS_KEY}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        stream
            .write_all(req.as_bytes())
            .unwrap_or_else(|e| panic!("ws handshake write {path}: {e}"));
        // Read headers byte-by-byte: never past \r\n\r\n so the first
        // server frame stays buffered in the socket for recv().
        let mut raw: Vec<u8> = Vec::new();
        let mut byte = [0u8; 1];
        while !raw.ends_with(b"\r\n\r\n") {
            match stream.read(&mut byte) {
                Ok(0) => panic!("ws handshake {path}: EOF, got: {}", String::from_utf8_lossy(&raw)),
                Ok(_) => raw.push(byte[0]),
                Err(e) => panic!("ws handshake {path}: {e}; got: {}", String::from_utf8_lossy(&raw)),
            }
            assert!(raw.len() <= 64 * 1024, "ws handshake {path} headers too large");
        }
        let headers = String::from_utf8_lossy(&raw).into_owned();
        let status_line = headers.lines().next().unwrap_or("").to_string();
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|t| t.parse().ok())
            .unwrap_or_else(|| panic!("ws handshake {path}: bad status line {status_line:?} headers: {headers}"));
        assert_eq!(
            status, 101,
            "ws handshake {path}: expected 101, got {status_line:?} headers: {headers}"
        );
        Ws {
            stream,
            frames: Vec::new(),
            closed: false,
        }
    }

    fn send_frame(&mut self, first_byte: u8, payload: &[u8]) {
        let mut frame = Vec::with_capacity(payload.len() + 14);
        frame.push(first_byte);
        if payload.len() < 126 {
            frame.push(0x80 | payload.len() as u8);
        } else if payload.len() <= u16::MAX as usize {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        }
        frame.extend_from_slice(&WS_MASK);
        frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ WS_MASK[i % 4]));
        self.stream.write_all(&frame).unwrap_or_else(|e| panic!("ws send failed: {e}"));
        self.stream.flush().expect("ws flush");
    }

    fn send_text(&mut self, text: &str) {
        self.send_frame(0x81, text.as_bytes());
    }

    fn send_binary(&mut self, bytes: &[u8]) {
        self.send_frame(0x82, bytes);
    }

    fn send_close(&mut self, code: u16) {
        self.send_frame(0x88, &code.to_be_bytes());
    }

    /// One frame within `timeout`, recorded in `frames`. `None` on
    /// EOF/timeout/truncated frame.
    fn recv(&mut self, timeout: Duration) -> Option<(u8, Vec<u8>)> {
        self.stream.set_read_timeout(Some(timeout)).ok()?;
        let mut head = [0u8; 2];
        match self.stream.read_exact(&mut head) {
            Ok(()) => {}
            Err(err) if matches!(err.kind(), std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionReset) => {
                self.closed = true;
                return None;
            }
            Err(_) => return None,
        }
        let opcode = head[0] & 0x0f;
        let masked = head[1] & 0x80 != 0;
        let len = match head[1] & 0x7f {
            126 => {
                let mut ext = [0u8; 2];
                self.stream.read_exact(&mut ext).ok()?;
                u16::from_be_bytes(ext) as u64
            }
            127 => {
                let mut ext = [0u8; 8];
                self.stream.read_exact(&mut ext).ok()?;
                u64::from_be_bytes(ext)
            }
            low => low as u64,
        };
        if len > 16 * 1024 * 1024 {
            return None;
        }
        let mut mask = [0u8; 4];
        if masked {
            self.stream.read_exact(&mut mask).ok()?;
        }
        let mut payload = vec![0u8; len as usize];
        self.stream.read_exact(&mut payload).ok()?;
        if masked {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= mask[i % 4];
            }
        }
        self.frames.push((opcode, payload.clone()));
        Some((opcode, payload))
    }

    fn mark(&self) -> usize {
        self.frames.len()
    }

    fn text_at(&self, idx: usize) -> String {
        String::from_utf8_lossy(&self.frames[idx].1).into_owned()
    }

    /// First index >= `from` of a text frame containing `"type":"<ty>"`.
    fn find_text(&self, from: usize, ty: &str) -> Option<usize> {
        let needle = format!("\"type\":\"{ty}\"");
        (from..self.frames.len()).find(|&i| self.frames[i].0 == OP_TEXT && self.text_at(i).contains(&needle))
    }

    /// Read until a text frame of type `ty` arrives at/after `from`
    /// (searching already-received frames first). Returns its payload.
    fn wait_text(&mut self, from: usize, ty: &str, timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(i) = self.find_text(from, ty) {
                return self.text_at(i);
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for text frame {ty:?}; frames: {}",
                self.describe(from)
            );
            let remaining = deadline - Instant::now();
            match self.recv(remaining) {
                Some(_) => {}
                None => panic!("timed out waiting for text frame {ty:?}; frames: {}", self.describe(from)),
            }
        }
    }

    /// Concatenation of binary payloads at/after `from` (received so far).
    fn binary_since(&self, from: usize) -> Vec<u8> {
        let mut out = Vec::new();
        for (op, payload) in &self.frames[from..] {
            if *op == OP_BINARY {
                out.extend_from_slice(payload);
            }
        }
        out
    }

    /// Read until the binary concatenation since `from` contains `needle`.
    fn wait_binary_contains(&mut self, from: usize, needle: &[u8], timeout: Duration) -> Vec<u8> {
        let deadline = Instant::now() + timeout;
        loop {
            let got = self.binary_since(from);
            if got.windows(needle.len()).any(|w| w == needle) {
                return got;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for binary {:?}; got: {:?}",
                String::from_utf8_lossy(needle),
                String::from_utf8_lossy(&got)
            );
            match self.recv(deadline - Instant::now()) {
                Some(_) => {}
                None => panic!(
                    "timed out waiting for binary {:?}; got: {:?}",
                    String::from_utf8_lossy(needle),
                    String::from_utf8_lossy(&got)
                ),
            }
        }
    }

    /// Read until the binary concatenation since `from` reaches
    /// `expected.len()` bytes; caller asserts exact equality.
    fn wait_binary_len(&mut self, from: usize, len: usize, timeout: Duration) -> Vec<u8> {
        let deadline = Instant::now() + timeout;
        loop {
            let got = self.binary_since(from);
            if got.len() >= len {
                return got;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {len} binary bytes; got {}: {:?}",
                got.len(),
                String::from_utf8_lossy(&got)
            );
            match self.recv(deadline - Instant::now()) {
                Some(_) => {}
                None => panic!("timed out waiting for {len} binary bytes; got: {:?}", String::from_utf8_lossy(&got)),
            }
        }
    }

    /// Wait for a close frame at/after `from`; returns (code, reason, payload).
    fn wait_close(&mut self, from: usize, timeout: Duration) -> (Option<u16>, String, Vec<u8>) {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(i) = (from..self.frames.len()).find(|&i| self.frames[i].0 == OP_CLOSE) {
                return parse_close(&self.frames[i].1);
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for close frame; frames: {}",
                self.describe(from)
            );
            match self.recv(deadline - Instant::now()) {
                Some(_) => {}
                None => panic!("timed out waiting for close frame; frames: {}", self.describe(from)),
            }
        }
    }

    fn describe(&self, from: usize) -> String {
        self.frames[from..]
            .iter()
            .map(|(op, payload)| format!("op{op}:{:?}", String::from_utf8_lossy(payload)))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Wait for a server close frame OR a bare TCP EOF. Since R28-1
    /// a clean client close is echoed (the handler flushes
    /// tungstenite's queued close reply), so the frame arm is the
    /// expected result there; EOF-without-frame remains for abrupt
    /// drops. `None` means EOF-without-frame.
    fn wait_close_or_eof(&mut self, from: usize, timeout: Duration) -> Option<(Option<u16>, String, Vec<u8>)> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(i) = (from..self.frames.len()).find(|&i| self.frames[i].0 == OP_CLOSE) {
                return Some(parse_close(&self.frames[i].1));
            }
            if self.closed {
                return None;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for close/EOF; frames: {}",
                self.describe(from)
            );
            match self.recv(deadline - Instant::now()) {
                Some(_) => {}
                None if self.closed => return None,
                None => panic!("timed out waiting for close/EOF; frames: {}", self.describe(from)),
            }
        }
    }

    /// Client-initiated clean close: send 1000, expect the server to
    /// echo the close and end the socket, then drop.
    fn close_clean(&mut self) {
        let from = self.mark();
        self.send_close(1000);
        let _ = self.wait_close_or_eof(from, TIMEOUT);
    }
}

fn parse_close(payload: &[u8]) -> (Option<u16>, String, Vec<u8>) {
    if payload.len() >= 2 {
        (
            Some(u16::from_be_bytes([payload[0], payload[1]])),
            String::from_utf8_lossy(&payload[2..]).into_owned(),
            payload.to_vec(),
        )
    } else {
        (None, String::new(), payload.to_vec())
    }
}

/// Raw upgrade attempt returning any HTTP status (for pre-upgrade
/// rejections: 400 cursor / 403 ticket), unlike `Ws::connect`.
fn ws_upgrade_attempt(port: u16, path: &str) -> (u16, String) {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, TIMEOUT).unwrap_or_else(|e| panic!("ws attempt {path}: {e}"));
    stream.set_read_timeout(Some(Duration::from_secs(3))).expect("read timeout");
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {HOST}:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {WS_KEY}\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).expect("ws attempt write");
    let mut raw: Vec<u8> = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        if http_complete(&raw) {
            break;
        }
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
            Err(err) if matches!(err.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => break,
            Err(err) => panic!("ws attempt {path}: {err}; got: {}", String::from_utf8_lossy(&raw)),
        }
    }
    parse_http(&raw).unwrap_or_else(|e| panic!("ws attempt {path}: {e}; got: {}", String::from_utf8_lossy(&raw)))
}

/// One input-protocol-1 frame: type byte, BE u16 cols, BE u16 rows, payload.
fn framed(ty: u8, cols: u16, rows: u16, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![ty];
    out.extend_from_slice(&cols.to_be_bytes());
    out.extend_from_slice(&rows.to_be_bytes());
    out.extend_from_slice(payload);
    out
}

struct Handshake {
    attachment_id: String,
    input_protocol: u64,
    role: String,
    generation: u64,
    requested: u64,
    available: u64,
    end: u64,
    truncated: bool,
    info_cols: u64,
    info_rows: u64,
    info_tail: u64,
    info_id: String,
    /// The single binary replay frame payload (empty when none sent).
    replay: Vec<u8>,
    /// History index of the `replay_complete` frame.
    complete_idx: usize,
}

/// Mint a fresh ticket and attach; read the attach handshake:
/// `attached` text, optional single binary replay, `replay_complete`.
///
/// Retries on a first-frame 4404 close: an immediate controller
/// re-attach can legitimately race the previous socket's detach
/// (the handler detaches, then flushes its close echo) and be
/// refused `4404 terminal unavailable`. Each retry mints a fresh
/// single-use ticket; refused attempts do not bump the generation.
fn attach(port: u16, id: &str, query: &str) -> (Ws, Handshake) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let ticket = mint_ticket(port, id);
        let sep = if query.is_empty() { "" } else { "&" };
        let path = format!("{COLLECTION}/{id}/connect?ticket={ticket}{sep}{query}");
        let mut ws = Ws::connect(port, &path);
        match ws.recv(TIMEOUT) {
            Some((OP_CLOSE, _)) => {
                assert!(
                    Instant::now() < deadline,
                    "attach kept refusing (4404) for {query} on {id}; frames: {}",
                    ws.describe(0)
                );
                drop(ws);
                std::thread::sleep(Duration::from_millis(50));
            }
            Some(first) => {
                let hs = read_handshake(&mut ws, first);
                return (ws, hs);
            }
            None => {
                assert!(Instant::now() < deadline, "attach EOF for {query} on {id}");
                drop(ws);
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

fn connect_path(port: u16, path: &str) -> Ws {
    Ws::connect(port, path)
}

fn read_handshake(ws: &mut Ws, first: (u8, Vec<u8>)) -> Handshake {
    let (op, payload) = first;
    assert_eq!(
        op,
        OP_TEXT,
        "first attach frame must be the attached text frame; frames: {}",
        ws.describe(0)
    );
    let attached = String::from_utf8_lossy(&payload).into_owned();
    assert!(attached.contains("\"type\":\"attached\""), "attached frame shape: {attached}");
    let hs_partial = (
        field_str(&attached, "attachmentID"),
        field_u64(&attached, "inputProtocol"),
        field_str(&attached, "role"),
        field_u64(&attached, "generation"),
        field_u64(&attached, "requestedOffset"),
        field_u64(&attached, "availableOffset"),
        field_u64(&attached, "endOffset"),
        field_bool(&attached, "truncated"),
        nested_u64(&attached, "size", "cols"),
        nested_u64(&attached, "size", "rows"),
        nested_u64(&attached, "output", "tail"),
        field_str(&attached, "id"),
    );
    // Next frame: binary replay (iff non-empty) then replay_complete.
    let (op2, payload2) = ws
        .recv(TIMEOUT)
        .unwrap_or_else(|| panic!("no frame after attached; frames: {}", ws.describe(0)));
    let (replay, complete_idx) = if op2 == OP_BINARY {
        let (op3, payload3) = ws
            .recv(TIMEOUT)
            .unwrap_or_else(|| panic!("no replay_complete; frames: {}", ws.describe(0)));
        assert_eq!(
            op3,
            OP_TEXT,
            "frame after binary replay must be replay_complete text; frames: {}",
            ws.describe(0)
        );
        let text = String::from_utf8_lossy(&payload3).into_owned();
        assert!(text.contains("\"type\":\"replay_complete\""), "replay_complete shape: {text}");
        assert_eq!(
            field_u64(&text, "endOffset"),
            hs_partial.6,
            "replay_complete endOffset == attached replay endOffset: {text} vs {attached}"
        );
        (payload2, ws.mark() - 1)
    } else {
        assert_eq!(
            op2,
            OP_TEXT,
            "second attach frame must be binary replay or replay_complete; frames: {}",
            ws.describe(0)
        );
        let text = String::from_utf8_lossy(&payload2).into_owned();
        assert!(text.contains("\"type\":\"replay_complete\""), "replay_complete shape: {text}");
        assert_eq!(
            field_u64(&text, "endOffset"),
            hs_partial.6,
            "replay_complete endOffset == attached replay endOffset: {text} vs {attached}"
        );
        (Vec::new(), ws.mark() - 1)
    };
    Handshake {
        attachment_id: hs_partial.0,
        input_protocol: hs_partial.1,
        role: hs_partial.2,
        generation: hs_partial.3,
        requested: hs_partial.4,
        available: hs_partial.5,
        end: hs_partial.6,
        truncated: hs_partial.7,
        info_cols: hs_partial.8,
        info_rows: hs_partial.9,
        info_tail: hs_partial.10,
        info_id: hs_partial.11,
        replay,
        complete_idx,
    }
}

// --- Tests ---

/// Frame shapes (upstream `handlers/persistent-pty.ts:255-276`):
/// attached JSON first, single binary replay frame, replay_complete;
/// cursor slices (0 / mid / at-tail) and `input_protocol` negotiation
/// (1 framed vs 0 raw, raw text input reaches the child).
#[test]
fn attached_frame_shape_and_cursor_slices() {
    let server = spawn_server(None);
    let dir = server.directory.display().to_string();
    let banner = "shape-banner";
    let id = create_terminal(server.port, &dir, &format!("printf {banner}; exec cat"), "shape");
    let total = wait_tail(server.port, &id, banner.len() as u64);
    assert_eq!(
        total,
        banner.len() as u64,
        "pre-attach produced bytes are exactly the banner (cat idle)"
    );

    // cursor=0, framed input negotiated.
    let (mut a, hs) = attach(server.port, &id, "cursor=0&attachment_id=attach-shape&input_protocol=1");
    assert_eq!(hs.attachment_id, "attach-shape");
    assert_eq!(hs.input_protocol, 1, "input_protocol=1 negotiated into attached.inputProtocol");
    assert_eq!(hs.role, "controller");
    assert_eq!(hs.generation, 1, "first controller attach bumps generation 0 -> 1");
    assert_eq!(hs.requested, 0);
    assert_eq!(hs.available, 0);
    assert_eq!(hs.end, banner.len() as u64);
    assert!(!hs.truncated);
    assert_eq!(hs.info_id, id);
    assert_eq!((hs.info_cols, hs.info_rows), (80, 24));
    assert_eq!(hs.info_tail, banner.len() as u64);
    assert_eq!(hs.replay, banner.as_bytes(), "replay binary frame is the retained range [0, tail)");
    assert_eq!(a.frames[0].0, OP_TEXT);
    assert_eq!(a.frames[1].0, OP_BINARY);
    assert_eq!(a.frames[2].0, OP_TEXT);
    assert!(a.text_at(2).contains("\"type\":\"replay_complete\""));

    // Live framed input after replay_complete echoes via cat.
    let mark = a.mark();
    a.send_binary(&framed(1, 80, 24, b"shape-line\n"));
    let echoed = a.wait_binary_contains(mark, b"shape-line\r\n", TIMEOUT);
    assert!(echoed.windows(12).any(|w| w == b"shape-line\r\n"));
    a.close_clean();
    drop(a);

    let produced_len = (banner.len() + b"shape-line\r\n".len()) as u64;

    // Mid cursor: replay is exactly produced[cursor..end]; generation
    // stepped by detach bump + attach bump (local handler semantics).
    // takeover=true kept from before the phantom-controller fix
    // (divergence #3, fixed r27); inert now but harmless.
    std::thread::sleep(Duration::from_millis(300));
    let (mut b, hs) = attach(server.port, &id, "cursor=5&attachment_id=attach-mid&input_protocol=1&takeover=true");
    let mut produced = banner.as_bytes().to_vec();
    produced.extend_from_slice(b"shape-line\r\n");
    assert_eq!(hs.requested, 5);
    assert_eq!(hs.available, 5);
    assert_eq!(hs.end, produced_len);
    assert!(!hs.truncated);
    assert_eq!(hs.replay, produced[5..].to_vec(), "cursor resume replays only [cursor, tail)");
    assert_eq!(hs.generation, 3, "detach bump (+1) then attach bump (+1) from generation 1");
    b.close_clean();
    drop(b);

    // Cursor at tail: no binary replay frame at all.
    let (c, hs) = attach(
        server.port,
        &id,
        &format!("cursor={produced_len}&attachment_id=attach-tail&input_protocol=1&takeover=true"),
    );
    assert_eq!(hs.requested, produced_len);
    assert_eq!(hs.available, produced_len);
    assert_eq!(hs.end, produced_len);
    assert!(
        hs.replay.is_empty(),
        "empty range sends no binary frame (upstream offers replay data only when non-empty)"
    );
    assert_eq!(c.frames.len(), 2, "attached + replay_complete only");
    drop(c);

    // input_protocol absent: attached.inputProtocol == 0, observer
    // attach at tail, raw text input reaches the child (and promotes
    // the observer, per attach_control semantics).
    let (mut d, hs) = attach(
        server.port,
        &id,
        &format!("cursor={produced_len}&attachment_id=attach-raw&role=observer"),
    );
    assert_eq!(hs.input_protocol, 0, "absent input_protocol negotiates 0");
    assert_eq!(hs.role, "observer");
    let mark = d.mark();
    d.send_text("raw-line\n");
    let echoed = d.wait_binary_contains(mark, b"raw-line\r\n", TIMEOUT);
    assert!(
        echoed.windows(10).any(|w| w == b"raw-line\r\n"),
        "raw text input echoed: {echoed:?}"
    );
    d.close_clean();
    drop(d);

    delete_terminal(server.port, &id);
}

/// Close codes + pre-upgrade rejections (upstream
/// `persistent-pty.ts:209-219,250-252`): cursor past tail -> upgrade
/// then close 4404 `terminal unavailable`; missing terminal -> 4404;
/// invalid cursor -> HTTP 400 pre-upgrade; bad ticket -> HTTP 403
/// pre-upgrade; second controller without takeover -> 4404, with
/// `takeover=true` attaches.
#[test]
fn close_codes_4404_and_preupgrade_rejections() {
    let server = spawn_server(None);
    let dir = server.directory.display().to_string();
    let banner = "close-banner";
    let id = create_terminal(server.port, &dir, &format!("printf {banner}; exec cat"), "close");
    let tail = wait_tail(server.port, &id, banner.len() as u64);

    // Cursor past tail: first frame is close 4404, no attached frame.
    let ticket = mint_ticket(server.port, &id);
    let path = format!(
        "{COLLECTION}/{id}/connect?ticket={ticket}&cursor={}&attachment_id=past-tail&input_protocol=1",
        tail + 1
    );
    let mut ws = connect_path(server.port, &path);
    let (code, reason, _) = ws.wait_close(0, TIMEOUT);
    assert_eq!(code, Some(4404), "past-tail cursor closes 4404");
    assert_eq!(reason, "terminal unavailable");
    assert!(
        ws.find_text(0, "attached").is_none(),
        "no attached frame before past-tail close: {}",
        ws.describe(0)
    );
    drop(ws);

    // Missing terminal (no ticket, no auth configured): upgrade then 4404.
    let path = format!("{COLLECTION}/pty_persistent_987654/connect?cursor=0&attachment_id=missing-one");
    let mut ws = connect_path(server.port, &path);
    let (code, reason, _) = ws.wait_close(0, TIMEOUT);
    assert_eq!(code, Some(4404), "missing terminal closes 4404");
    assert_eq!(reason, "terminal unavailable");
    assert!(
        ws.find_text(0, "attached").is_none(),
        "no attached frame for missing terminal: {}",
        ws.describe(0)
    );
    drop(ws);

    // Invalid cursors rejected pre-upgrade with 400 (upstream :219).
    for raw in ["-1", "abc", "1.5"] {
        let path = format!("{COLLECTION}/{id}/connect?cursor={raw}&attachment_id=bad-cursor");
        let (status, body) = ws_upgrade_attempt(server.port, &path);
        assert_eq!(status, 400, "cursor={raw} -> 400 pre-upgrade, body: {body}");
    }

    // Bad ticket -> 403 pre-upgrade (upstream :209-210).
    let path = format!("{COLLECTION}/{id}/connect?ticket=bogus-ticket&cursor=0");
    let (status, body) = ws_upgrade_attempt(server.port, &path);
    assert_eq!(status, 403, "bad ticket -> 403 pre-upgrade, body: {body}");

    // Controller conflict: second controller without takeover -> 4404
    // as the first frame; with takeover=true it attaches.
    let (mut a, hs_a) = attach(server.port, &id, "cursor=0&attachment_id=holder-a&input_protocol=1");
    assert_eq!(hs_a.role, "controller");

    let ticket = mint_ticket(server.port, &id);
    let path = format!("{COLLECTION}/{id}/connect?ticket={ticket}&cursor=0&attachment_id=contender-b&input_protocol=1");
    let mut ws = connect_path(server.port, &path);
    let (code, reason, _) = ws.wait_close(0, TIMEOUT);
    assert_eq!(code, Some(4404), "controller refused without takeover closes 4404");
    assert_eq!(reason, "terminal unavailable");
    assert!(
        ws.find_text(0, "attached").is_none(),
        "refused attach gets no attached frame: {}",
        ws.describe(0)
    );
    drop(ws);

    let (_b, hs_b) = attach(
        server.port,
        &id,
        "cursor=0&attachment_id=contender-b&input_protocol=1&takeover=true",
    );
    assert_eq!(hs_b.role, "controller", "takeover=true grants controller");
    assert_eq!(hs_b.generation, hs_a.generation + 1, "takeover bumps generation by one");

    a.close_clean();
    drop(a);
    delete_terminal(server.port, &id);
}

/// Input-protocol-1 validation + readiness (upstream
/// `persistent-pty.ts:291-298`): short frames, unknown types and zero
/// dimensions are dropped (payload never reaches the child); valid
/// type-1 input echoes. Readiness: input sent immediately after the
/// upgrade — before the attach handshake completes — is dropped,
/// never queued to the child (upstream `onMessage` drops pre-attach
/// input, `persistent-pty.ts:285`); input sent after
/// `replay_complete` echoes.
#[test]
fn framed_input_validation_and_readiness() {
    let server = spawn_server(None);
    let dir = server.directory.display().to_string();
    let banner = "valid-banner";
    let id = create_terminal(server.port, &dir, &format!("printf {banner}; exec cat"), "framed");
    wait_tail(server.port, &id, banner.len() as u64);

    let (mut a, _hs) = attach(server.port, &id, "cursor=0&attachment_id=framed-a&input_protocol=1");
    let mark = a.mark();
    // All of these must be ignored by the handler.
    a.send_binary(&[0x01, 0x00]); // short (< 5 bytes)
    a.send_binary(&framed(9, 80, 24, b"poison-type9\n")); // unknown type
    a.send_binary(&framed(1, 0, 24, b"poison-cols0\n")); // zero cols
    a.send_binary(&framed(1, 80, 0, b"poison-rows0\n")); // zero rows
    a.send_binary(&framed(0, 0, 24, b"")); // control with zero cols
    a.send_binary(&framed(1, 80, 24, b"valid-marker\n"));
    let got = a.wait_binary_contains(mark, b"valid-marker\r\n", TIMEOUT);
    for poison in [
        b"poison-type9\r\n".as_slice(),
        b"poison-cols0\r\n".as_slice(),
        b"poison-rows0\r\n".as_slice(),
    ] {
        assert!(
            !got.windows(poison.len()).any(|w| w == poison),
            "invalid framed payload {:?} must never reach the child; got: {:?}",
            String::from_utf8_lossy(poison),
            String::from_utf8_lossy(&got)
        );
    }
    assert_eq!(
        got,
        b"valid-marker\r\n".to_vec(),
        "only the valid type-1 payload echoes, exactly: {got:?}"
    );
    a.close_clean();
    drop(a);

    // Readiness: send framed input right after the 101, before
    // reading attached/replay/replay_complete. Upstream drops it
    // (pre-attach input never reaches the child); a post-handshake
    // input on the same socket echoes, proving the socket is live.
    // This socket attaches as observer (always admitted, no detach
    // race with socket A); its late framed input promotes it.
    let ticket = mint_ticket(server.port, &id);
    let path = format!("{COLLECTION}/{id}/connect?ticket={ticket}&cursor=0&attachment_id=early-b&role=observer&input_protocol=1");
    let mut b = connect_path(server.port, &path);
    b.send_binary(&framed(1, 80, 24, b"early-input\n"));
    let first = b
        .recv(TIMEOUT)
        .unwrap_or_else(|| panic!("no attached frame; frames: {}", b.describe(0)));
    let hs = read_handshake(&mut b, first);
    assert_eq!(hs.attachment_id, "early-b");
    let mut produced = banner.as_bytes().to_vec();
    produced.extend_from_slice(b"valid-marker\r\n");
    assert_eq!(hs.replay, produced, "replay before replay_complete contains only pre-attach output");
    let complete_idx = hs.complete_idx;
    let mark = b.mark();
    b.send_binary(&framed(1, 80, 24, b"late-input\n"));
    let echoed = b.wait_binary_contains(mark, b"late-input\r\n", TIMEOUT);
    assert!(
        echoed.windows(12).any(|w| w == b"late-input\r\n"),
        "post-handshake input echoes: {echoed:?}"
    );
    assert!(
        !echoed.windows(13).any(|w| w == b"early-input\r\n"),
        "early (pre-attach) input is dropped, never queued to the child: {echoed:?}"
    );
    // No early-input bytes in any binary frame at/before replay_complete
    // or in any frame received since.
    let pre: Vec<u8> = b.frames[..=complete_idx]
        .iter()
        .filter(|(op, _)| *op == OP_BINARY)
        .flat_map(|(_, p)| p.clone())
        .collect();
    assert!(
        !pre.windows(13).any(|w| w == b"early-input\r\n"),
        "early input never precedes replay_complete: {pre:?}"
    );
    assert!(
        !b.binary_since(0).windows(13).any(|w| w == b"early-input\r\n"),
        "early input appears in no binary frame ever: {}",
        b.describe(0)
    );
    b.close_clean();
    drop(b);

    delete_terminal(server.port, &id);
}

/// Resize records (upstream daemon `Control` + handler `resized`
/// broadcast): type-0 control with a new size broadcasts
/// `{type:"resized",cols,rows,generation,checkpoint}` to every
/// attached socket; a same-size control broadcasts nothing; type-1
/// with a new size resizes AND writes its payload; type-0 payload
/// bytes are never written to the child; a fresh attach reports the
/// new size in `info.size`.
#[test]
fn control_and_input_resize_records() {
    let server = spawn_server(None);
    let dir = server.directory.display().to_string();
    let banner = "resize-banner";
    let id = create_terminal(server.port, &dir, &format!("printf {banner}; exec cat"), "resize");
    let tail = wait_tail(server.port, &id, banner.len() as u64);

    let (mut a, hs_a) = attach(server.port, &id, "cursor=0&attachment_id=resize-a&input_protocol=1");
    assert_eq!(hs_a.generation, 1);
    let (mut b, hs_b) = attach(
        server.port,
        &id,
        &format!("cursor={tail}&attachment_id=resize-b&role=observer&input_protocol=1"),
    );
    assert_eq!(hs_b.role, "observer");
    assert_eq!(hs_b.generation, 1, "observer attach does not bump generation");

    // Type-0 control, new size: resized broadcast to BOTH sockets.
    let mark_a = a.mark();
    let mark_b = b.mark();
    a.send_binary(&framed(0, 100, 30, b""));
    for (ws, mark, who) in [(&mut a, mark_a, "sender"), (&mut b, mark_b, "observer")] {
        let text = ws.wait_text(mark, "resized", TIMEOUT);
        assert_eq!(field_u64(&text, "cols"), 100, "{who} resized cols: {text}");
        assert_eq!(field_u64(&text, "rows"), 30, "{who} resized rows: {text}");
        assert_eq!(
            field_u64(&text, "generation"),
            1,
            "resize does not bump controller generation: {text}"
        );
        // Checkpoint (R42 VT): upstream sends base64 VT bytes; Rust
        // sends a segment-equivalent VT repaint (alacritty emulator,
        // not byte-identical ghostty). Upstream asserts only
        // `typeof checkpoint === "string"` here (and, for snapshot,
        // base64-decoded length > 0) — pin that shape plus the VT
        // semantics: decodes to a repaint starting `\x1b[0m\x1b[2J`
        // containing the banner already on screen.
        fn b64_decode(input: &str) -> Option<Vec<u8>> {
            fn val(b: u8) -> Option<u32> {
                match b {
                    b'A'..=b'Z' => Some(u32::from(b - b'A')),
                    b'a'..=b'z' => Some(u32::from(b - b'a') + 26),
                    b'0'..=b'9' => Some(u32::from(b - b'0') + 52),
                    b'+' => Some(62),
                    b'/' => Some(63),
                    _ => None,
                }
            }
            let bytes = input.as_bytes();
            if bytes.len() % 4 != 0 {
                return None;
            }
            let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
            for chunk in bytes.chunks(4) {
                let pad = chunk.iter().filter(|b| **b == b'=').count();
                let mut acc: u32 = 0;
                for (i, &b) in chunk.iter().enumerate() {
                    let v = if b == b'=' {
                        0
                    } else if i < 4 - pad {
                        val(b)?
                    } else {
                        return None;
                    };
                    acc = (acc << 6) | v;
                }
                out.push((acc >> 16) as u8);
                if pad < 2 {
                    out.push((acc >> 8) as u8);
                }
                if pad < 1 {
                    out.push(acc as u8);
                }
            }
            Some(out)
        }
        let checkpoint = field_str(&text, "checkpoint");
        assert!(
            !checkpoint.is_empty()
                && checkpoint.len() % 4 == 0
                && checkpoint
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/' || b == b'='),
            "{who} checkpoint is non-empty base64 string: {text}"
        );
        if who == "sender" {
            let decoded = b64_decode(&checkpoint).expect("checkpoint decodes");
            assert!(
                decoded.starts_with(b"\x1b[0m\x1b[2J") && decoded.windows(banner.len()).any(|w| w == banner.as_bytes()),
                "resized checkpoint decodes to VT repaint containing banner: {decoded:?}"
            );
        }
    }

    // Same-size control: upstream Control gates on change -> silence.
    a.send_binary(&framed(0, 100, 30, b""));
    assert!(
        b.recv(Duration::from_millis(400)).is_none(),
        "same-size control must not broadcast resized to observer; frames: {}",
        b.describe(mark_b)
    );
    assert!(
        a.recv(Duration::from_millis(400)).is_none(),
        "same-size control must not broadcast resized to sender; frames: {}",
        a.describe(mark_a)
    );

    // Type-0 with payload bytes: resized still broadcast, payload NOT
    // written. Then type-1 with yet another size: resized + echo.
    let mark_b = b.mark();
    a.send_binary(&framed(0, 110, 31, b"control-payload\n"));
    let text = b.wait_text(mark_b, "resized", TIMEOUT);
    assert_eq!((field_u64(&text, "cols"), field_u64(&text, "rows")), (110, 31));
    a.send_binary(&framed(1, 110, 31, b"resized-echo\n"));
    let got = b.wait_binary_contains(mark_b, b"resized-echo\r\n", TIMEOUT);
    assert!(
        !got.windows(17).any(|w| w == b"control-payload\r\n"),
        "type-0 payload bytes must never reach the child; got: {:?}",
        String::from_utf8_lossy(&got)
    );

    // Fresh attach reports the recorded size in attached.info.size.
    a.close_clean();
    drop(a);
    b.close_clean();
    drop(b);
    let (c, hs_c) = attach(
        server.port,
        &id,
        &format!(
            "cursor={}&attachment_id=resize-c&role=observer&input_protocol=1",
            tail + b"resized-echo\r\n".len() as u64
        ),
    );
    assert_eq!(
        (hs_c.info_cols, hs_c.info_rows),
        (110, 31),
        "attach info.size reflects control resize"
    );
    drop(c);

    delete_terminal(server.port, &id);
}

/// Child-observed winsize after post-spawn resize (R42; r36 §4 gap
/// 5): the child runs `stty size` per input line. Initial line
/// reports `24 80` (create size 80x24); after a type-0 control resize
/// to 93x31 the next line reports `31 93` and never the old size.
/// Path-agnostic by design: the master path delivers this via the
/// retained-master `TIOCSWINSZ`, the `script` fallback via the
/// slave-`stty` relay (Linux) — this wire suite cannot force the
/// fallback (no env/PATH knob disables the in-process master
/// preference), so the per-path pins are the `pty_ws.rs` unit tests
/// named in the header. This file already assumes a real PTY
/// throughout (`create_terminal`'s `stty -echo` + `\r\n` ONLCR
/// expectations), which a stdio-only host cannot satisfy anyway.
#[test]
fn resize_is_observed_by_child_stty_size() {
    let server = spawn_server(None);
    let dir = server.directory.display().to_string();
    let id = create_terminal(server.port, &dir, "while IFS= read -r l; do stty size; done", "winsize-observed");
    let (mut a, hs) = attach(server.port, &id, "cursor=0&attachment_id=winsize-a&input_protocol=1");
    assert_eq!((hs.info_cols, hs.info_rows), (80, 24), "create size is 80x24");

    // Initial size observed by the child.
    let mark = a.mark();
    a.send_binary(&framed(1, 80, 24, b"x\n"));
    let got = a.wait_binary_contains(mark, b"24 80\r\n", TIMEOUT);
    assert!(got.windows(7).any(|w| w == b"24 80\r\n"), "initial stty size: {got:?}");

    // Type-0 control resize to 93x31: broadcast + recorded size.
    let mark = a.mark();
    a.send_binary(&framed(0, 93, 31, b""));
    let text = a.wait_text(mark, "resized", TIMEOUT);
    assert_eq!(
        (field_u64(&text, "cols"), field_u64(&text, "rows")),
        (93, 31),
        "resized broadcast: {text}"
    );

    // Next line: child observes the new size, never the old one.
    a.send_binary(&framed(1, 93, 31, b"y\n"));
    let got = a.wait_binary_contains(mark, b"31 93\r\n", TIMEOUT);
    assert!(
        got.windows(7).any(|w| w == b"31 93\r\n"),
        "post-resize stty size observed by child: {got:?}"
    );
    assert!(
        !got.windows(7).any(|w| w == b"24 80\r\n"),
        "old size never re-reported after resize: {got:?}"
    );
    a.close_clean();
    drop(a);

    delete_terminal(server.port, &id);
}

/// Controller lifecycle (upstream daemon Attach/Control/Detach):
/// the granted controller receives `controller_changed` after
/// `replay_complete`; an observer's framed input promotes it
/// (broadcast to all, demoted socket still receives output);
/// disconnecting the controller promotes the latest-control survivor.
#[test]
fn observer_promotion_controller_changed_and_detach_promotion() {
    let server = spawn_server(None);
    let dir = server.directory.display().to_string();
    let banner = "promo-banner";
    let id = create_terminal(server.port, &dir, &format!("printf {banner}; exec cat"), "promo");
    let tail = wait_tail(server.port, &id, banner.len() as u64);

    let (mut a, hs_a) = attach(server.port, &id, "cursor=0&attachment_id=promo-a&input_protocol=1");
    assert_eq!(hs_a.generation, 1);
    // Initial grant broadcast arrives after replay_complete.
    let mark = a.mark();
    let text = a.wait_text(mark, "controller_changed", TIMEOUT);
    let idx = a.find_text(mark, "controller_changed").expect("controller_changed recorded");
    assert!(idx > hs_a.complete_idx, "controller_changed after replay_complete");
    assert_eq!(field_str(&text, "attachmentID"), "promo-a");
    assert_eq!(field_u64(&text, "generation"), 1);

    let (mut b, hs_b) = attach(
        server.port,
        &id,
        &format!("cursor={tail}&attachment_id=promo-b&role=observer&input_protocol=1"),
    );
    assert_eq!(hs_b.role, "observer");
    assert_eq!(hs_b.generation, 1);

    // Observer framed input (same size) promotes B; both sockets get
    // controller_changed(promo-b, gen 2); demoted A still gets output.
    let mark_a = a.mark();
    let mark_b = b.mark();
    b.send_binary(&framed(1, 80, 24, b"promo-line\n"));
    let text_b = b.wait_text(mark_b, "controller_changed", TIMEOUT);
    assert_eq!(field_str(&text_b, "attachmentID"), "promo-b");
    assert_eq!(field_u64(&text_b, "generation"), 2);
    let text_a = a.wait_text(mark_a, "controller_changed", TIMEOUT);
    assert_eq!(
        field_str(&text_a, "attachmentID"),
        "promo-b",
        "demoted controller observes the change"
    );
    assert_eq!(field_u64(&text_a, "generation"), 2);
    let echoed_b = b.wait_binary_contains(mark_b, b"promo-line\r\n", TIMEOUT);
    assert!(echoed_b.windows(12).any(|w| w == b"promo-line\r\n"));
    let echoed_a = a.wait_binary_contains(mark_a, b"promo-line\r\n", TIMEOUT);
    assert!(
        echoed_a.windows(12).any(|w| w == b"promo-line\r\n"),
        "demoted socket still receives live output"
    );

    // Controller B disconnects: A (latest-control survivor) promoted.
    let mark_a = a.mark();
    b.close_clean();
    drop(b);
    let text = a.wait_text(mark_a, "controller_changed", TIMEOUT);
    assert_eq!(
        field_str(&text, "attachmentID"),
        "promo-a",
        "detach promotes latest-control survivor"
    );
    assert_eq!(field_u64(&text, "generation"), 3);
    let mark = a.mark();
    a.send_binary(&framed(1, 80, 24, b"after-promote\n"));
    let echoed = a.wait_binary_contains(mark, b"after-promote\r\n", TIMEOUT);
    assert!(echoed.windows(15).any(|w| w == b"after-promote\r\n"));
    a.close_clean();
    drop(a);

    delete_terminal(server.port, &id);
}

/// R58 blocked-drain leg (upstream pty-socket.test.ts:70): while the
/// controller's output drain is blocked on an unread `yes` flood, a
/// client Close still detaches server-side promptly (upstream
/// `raceFirst` interrupts the drain) — proven by a fresh controller
/// attach succeeding (the `attach` helper polls through 4404
/// refusals) while the flooder socket is still unread. Under the
/// former single-task loop the Close was never read while the send
/// blocked, so the fresh attach would refuse until deadline.
#[test]
fn blocked_drain_controller_close_detaches_despite_unread_flood() {
    let server = spawn_server(None);
    let dir = server.directory.display().to_string();
    let id = create_terminal(server.port, &dir, "exec yes r58-flood-marker", "flood");

    let (mut a, hs_a) = attach(server.port, &id, "cursor=0&attachment_id=flood-a&input_protocol=1");
    assert_eq!(hs_a.generation, 1);
    assert_eq!(hs_a.role, "controller");

    // Let the flood fill every buffer; do not read `a` again.
    std::thread::sleep(Duration::from_secs(3));
    a.send_close(1000);

    // Fresh controller attach polls until the flooder's subscriber
    // is gone; success proves the server noticed the Close while
    // its drain was blocked.
    let (mut c, hs_c) = attach(server.port, &id, "cursor=0&attachment_id=flood-c&input_protocol=1");
    assert_eq!(
        hs_c.role, "controller",
        "fresh attach granted controller after blocked-drain detach"
    );
    assert_eq!(hs_c.generation, 3, "detach bump (2) + grant bump (3)");

    c.close_clean();
    drop(c);
    drop(a);
    delete_terminal(server.port, &id);
}

/// Upstream pty-socket #1+#3 (wire halves): framed input delivered in
/// order; a clean client close (1000) ends the socket (server close
/// frame, nothing after) and detaches only that subscriber — the
/// persistent child is NOT re-run (run-counter file stays 1) and a
/// re-attach replays the full produced output. An abrupt TCP drop
/// (no close frame) likewise detaches: a fresh controller attach
/// poll succeeds only once the old subscriber is gone.
#[test]
fn client_close_and_abrupt_drop_detach_terminal_survives() {
    let server = spawn_server(None);
    let dir = server.directory.display().to_string();
    let counter = server.directory.join("count.txt");
    let _ = std::fs::remove_file(&counter);
    let script = "c=$(cat count.txt 2>/dev/null || echo 0); c=$((c+1)); printf %s $c > count.txt; printf hello-from-pty-%s $c; exec cat";
    let id = create_terminal(server.port, &dir, script, "detach");
    let banner = "hello-from-pty-1";
    wait_tail(server.port, &id, banner.len() as u64);

    let (mut a, hs_a) = attach(server.port, &id, "cursor=0&attachment_id=detach-a&input_protocol=1");
    assert_eq!(hs_a.replay, banner.as_bytes());
    let mark = a.mark();
    a.send_binary(&framed(1, 80, 24, b"first-line\n"));
    a.send_binary(&framed(1, 80, 24, b"second-line\n"));
    let got = a.wait_binary_contains(mark, b"second-line\r\n", TIMEOUT);
    let first = got.windows(12).position(|w| w == b"first-line\r\n").expect("first echo in order");
    let second = got.windows(13).position(|w| w == b"second-line\r\n").expect("second echo in order");
    assert!(first < second, "input delivered in order: {got:?}");

    // Clean client close: the server echoes the close (1000, empty
    // reason — tungstenite's queued reply, flushed by the handler)
    // and then sends nothing (detach complete).
    let from = a.mark();
    a.send_close(1000);
    let (code, reason, payload) = a.wait_close(from, TIMEOUT);
    assert_eq!(code, Some(1000), "clean client close is echoed with 1000");
    assert_eq!(reason, "", "echo carries no reason");
    assert_eq!(payload, vec![0x03, 0xe8], "echo payload is exactly code 1000");
    assert!(
        a.recv(Duration::from_millis(300)).is_none(),
        "nothing after the server ends the socket"
    );
    drop(a);
    let count = std::fs::read_to_string(&counter).expect("counter file from run #1");
    assert_eq!(count.trim(), "1", "command ran exactly once");

    // Re-attach: replay is the original run's output, no re-run.
    // takeover=true kept from before the phantom-controller fix
    // (divergence #3, fixed r27); inert now but harmless.
    let (b, hs_b) = attach(server.port, &id, "cursor=0&attachment_id=detach-b&input_protocol=1&takeover=true");
    let mut produced = banner.as_bytes().to_vec();
    produced.extend_from_slice(b"first-line\r\nsecond-line\r\n");
    assert_eq!(hs_b.replay, produced, "re-attach replays produced output (child survived detach)");
    assert!(
        !hs_b.replay.windows(16).any(|w| w == b"hello-from-pty-2"),
        "attach must not re-run the command"
    );
    assert!(hs_b.generation > hs_a.generation, "generation monotonic across detach/attach");

    // Abrupt drop: no close frame, just TCP teardown. Detach is
    // proven by its broadcast effect: an observer attached before
    // the drop is promoted (`controller_changed` naming it) only
    // when the handler processes B's disconnect.
    let (mut o, _hs_o) = attach(
        server.port,
        &id,
        &format!("cursor={}&attachment_id=detach-o&role=observer&input_protocol=1", produced.len()),
    );
    let mark_o = o.mark();
    let _ = b.stream.shutdown(std::net::Shutdown::Both);
    drop(b);
    let text = o.wait_text(mark_o, "controller_changed", TIMEOUT);
    assert_eq!(
        field_str(&text, "attachmentID"),
        "detach-o",
        "abrupt drop detaches B and promotes the observer survivor"
    );
    assert_eq!(
        field_u64(&text, "generation"),
        hs_b.generation + 1,
        "detach bumps generation exactly once"
    );

    // Post-drop attach replays everything.
    let (mut c, hs_c) = attach(server.port, &id, "cursor=0&attachment_id=detach-c&input_protocol=1&takeover=true");
    assert_eq!(hs_c.replay, produced, "post-drop attach replays full produced output");
    assert_eq!(hs_c.end, produced.len() as u64);
    o.close_clean();
    drop(o);
    c.close_clean();
    drop(c);
    let count = std::fs::read_to_string(&counter).expect("counter file still readable");
    assert_eq!(count.trim(), "1", "still exactly one run after abrupt drop + re-attach");

    delete_terminal(server.port, &id);
}

/// Upstream pty-socket #2: queued output is written through the close
/// frame and nothing follows it. Persistent shape: binary output,
/// then `exited` JSON (`exitCode`, `finalOffset`), then the server
/// close — upstream's queued `CloseEvent(1000)`: code 1000, empty
/// reason — then silence.
#[test]
fn exit_output_through_exited_then_close() {
    let server = spawn_server(None);
    let dir = server.directory.display().to_string();
    let produced = "line-oneline-two";
    let id = create_terminal(server.port, &dir, &format!("printf line-one; printf line-two; exit 7"), "exit");
    let tail = wait_tail(server.port, &id, produced.len() as u64);
    assert_eq!(tail, produced.len() as u64);

    let (mut a, hs) = attach(server.port, &id, "cursor=0&attachment_id=exit-a&input_protocol=1");
    assert_eq!(hs.replay, produced.as_bytes());
    assert_eq!(hs.end, produced.len() as u64);

    let mark = a.mark();
    let text = a.wait_text(mark, "exited", TIMEOUT);
    assert_eq!(field_u64(&text, "exitCode"), 7, "exited carries the child exit code: {text}");
    assert_eq!(
        field_u64(&text, "finalOffset"),
        produced.len() as u64,
        "exited finalOffset == produced length: {text}"
    );
    let exited_idx = a.find_text(mark, "exited").expect("exited frame recorded");
    let (code, reason, payload) = a.wait_close(mark, TIMEOUT);
    assert_eq!(code, Some(1000), "post-exited close is upstream CloseEvent(1000)");
    assert_eq!(reason, "", "post-exited close reason is empty: {reason:?}");
    assert_eq!(payload, vec![0x03, 0xe8], "post-exited close payload is exactly code 1000");
    let close_idx = (mark..a.frames.len())
        .find(|&i| a.frames[i].0 == OP_CLOSE)
        .expect("close frame after exited");
    assert!(exited_idx < close_idx, "exited JSON precedes the close frame");
    assert!(
        a.recv(Duration::from_millis(300)).is_none(),
        "nothing is sent after the close frame"
    );
}

/// Upstream pty-socket #4 (interrupt) + `holdLocation` 1012: an
/// externally triggered shutdown (location reload) closes the
/// attached socket with 1012 `location reload`, detaches only the
/// socket, and the terminal survives (re-attach replays).
#[test]
fn location_reload_closes_1012_terminal_survives() {
    let server = spawn_server(None);
    let dir = server.directory.display().to_string();
    let banner = "reload-banner";
    let id = create_terminal(server.port, &dir, &format!("printf {banner}; exec cat"), "reload");
    wait_tail(server.port, &id, banner.len() as u64);

    let (mut a, hs) = attach(server.port, &id, "cursor=0&attachment_id=reload-a&input_protocol=1");
    assert_eq!(hs.replay, banner.as_bytes());
    let from = a.mark();
    let (status, body) = http("POST", server.port, "/api/location/reload", Some("{}"));
    assert_eq!(status, 204, "POST /api/location/reload body: {body}");
    let (code, reason, _) = a.wait_close(from, TIMEOUT);
    assert_eq!(code, Some(1012), "reload closes attached sockets with 1012 (upstream holdLocation)");
    assert_eq!(reason, "location reload");
    assert!(a.recv(Duration::from_millis(300)).is_none(), "nothing after the 1012 close");
    drop(a);

    // Terminal survives the socket close: re-attach replays.
    let (mut b, hs) = attach(server.port, &id, "cursor=0&attachment_id=reload-b&input_protocol=1&takeover=true");
    assert_eq!(hs.replay, banner.as_bytes(), "terminal + ring survive reload close");
    b.close_clean();
    drop(b);

    delete_terminal(server.port, &id);
}

/// Sole-controller detach clears the controller (upstream
/// `process-daemon/service.rs` Detach): after the only controller
/// disconnects, upstream clears it (`controller =
/// promote_latest(..)` -> `None`), so the next controller attach is
/// granted without takeover. Pins the fixed Rust behavior:
/// `attach_promote_latest_locked` clears `state.controller` when no
/// subscribers remain instead of leaving a phantom controller naming
/// the departed attachment (which refused every later non-takeover
/// controller attach 4404).
#[test]
fn sole_controller_detach_allows_new_controller_without_takeover() {
    let server = spawn_server(None);
    let dir = server.directory.display().to_string();
    let banner = "phantom-banner";
    let id = create_terminal(server.port, &dir, &format!("printf {banner}; exec cat"), "phantom");
    wait_tail(server.port, &id, banner.len() as u64);

    let (mut a, hs_a) = attach(server.port, &id, "cursor=0&attachment_id=sole-a&input_protocol=1");
    assert_eq!(hs_a.generation, 1);
    assert_eq!(hs_a.role, "controller");
    a.close_clean();
    drop(a);
    // The handler detaches before its close/EOF reaches us, modulo
    // the tungstenite auto-reply scheduling gap; 500 ms is far past
    // any detach path (10 ms tick), so a refusal below cannot be a
    // not-yet-detached race.
    std::thread::sleep(Duration::from_millis(500));

    // Non-takeover controller attach: granted as controller, no 4404
    // (the first frame is the attached text frame, not a close).
    let ticket = mint_ticket(server.port, &id);
    let path = format!("{COLLECTION}/{id}/connect?ticket={ticket}&cursor=0&attachment_id=sole-b&input_protocol=1");
    let mut ws = connect_path(server.port, &path);
    let first = ws
        .recv(TIMEOUT)
        .unwrap_or_else(|| panic!("no frame on non-takeover re-attach after sole detach; frames: {}", ws.describe(0)));
    assert_eq!(
        first.0,
        OP_TEXT,
        "re-attach after sole-controller detach must not be refused 4404; frames: {}",
        ws.describe(0)
    );
    let hs_b = read_handshake(&mut ws, first);
    assert_eq!(hs_b.attachment_id, "sole-b");
    assert_eq!(hs_b.role, "controller");
    // Generation stepped by the detach bump (1 -> 2) and the new
    // controller attach bump (-> 3).
    assert_eq!(hs_b.generation, 3);
    assert_eq!(hs_b.replay, banner.as_bytes());
    ws.close_clean();
    drop(ws);

    delete_terminal(server.port, &id);
}

/// Seeded LCG (no new crates). Knuth MMIX constants.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0 >> 11
    }
    fn below(&mut self, n: u64) -> u64 {
        debug_assert!(n > 0);
        self.next() % n
    }
}

/// Bounded deterministic property (upstream
/// `pty-socket.property.test.ts`, 300 fast-check runs over random
/// interleavings): here a seeded LCG drives 20 rounds of random
/// attach points/cursors, random line chunking, and random invalid
/// frame injection against one persistent `cat` terminal. The
/// invariant is the wire core of the upstream verify(): replay at
/// any cursor equals the independently accounted produced output
/// (`produced[cursor..]`), live echoes after `replay_complete` equal
/// exactly the valid payloads sent (nothing extra, nothing lost,
/// in order), generations increase monotonically, and each round
/// ends with a clean client close the server answers.
#[test]
fn property_replay_equals_produced_across_random_attach_points() {
    let server = spawn_server(None);
    let dir = server.directory.display().to_string();
    let banner = "prop-init-banner";
    let id = create_terminal(server.port, &dir, &format!("printf {banner}; exec cat"), "prop");
    wait_tail(server.port, &id, banner.len() as u64);

    let mut lcg = Lcg(0x5eed_cafe_f00d_1234);
    let mut produced: Vec<u8> = banner.as_bytes().to_vec();
    let mut prev_generation: u64 = 0;

    for round in 0..20u32 {
        // Random attach cursor: start / at-tail / anywhere / near-tail.
        let len = produced.len() as u64;
        let cursor = match lcg.below(4) {
            0 => 0,
            1 => len,
            2 => lcg.below(len + 1),
            _ => len - lcg.below((len.min(23)) + 1),
        };
        let attachment = format!("prop-{round}");
        // takeover=true every round (kept from before the
        // phantom-controller fix, divergence #3 fixed r27); inert
        // when no incumbent controller holds the terminal.
        let query = format!("cursor={cursor}&attachment_id={attachment}&input_protocol=1&takeover=true");
        let (mut ws, hs) = attach(server.port, &id, &query);
        assert_eq!(hs.attachment_id, attachment, "round {round}");
        assert_eq!(hs.input_protocol, 1, "round {round} cursor {cursor}");
        assert_eq!(hs.role, "controller", "round {round}");
        assert!(
            hs.generation > prev_generation,
            "round {round}: generation monotonic {} > {}",
            hs.generation,
            prev_generation
        );
        prev_generation = hs.generation;
        assert_eq!(hs.requested, cursor, "round {round}");
        assert_eq!(hs.available, cursor, "round {round}: head is 0, never truncated at this volume");
        assert_eq!(hs.end, len, "round {round}: endOffset == produced length at attach");
        assert!(!hs.truncated, "round {round}");
        assert_eq!(hs.info_tail, len, "round {round}: attached info.output.tail");
        assert_eq!(
            hs.replay,
            produced[cursor as usize..].to_vec(),
            "round {round}: replay == produced[{cursor}..]"
        );

        // Produce a random number of random-length lines through this
        // socket; randomly inject one invalid frame before a line.
        let mark = ws.mark();
        let mut expected_batch: Vec<u8> = Vec::new();
        let lines = 1 + lcg.below(3);
        for j in 0..lines {
            if lcg.below(4) == 0 {
                let poison = format!("poison-{round}-{j}\n");
                match (u64::from(round) + j) % 3 {
                    0 => {
                        ws.send_binary(&framed(9, 80, 24, poison.as_bytes()));
                    }
                    1 => {
                        ws.send_binary(&[1, 2]);
                    }
                    _ => {
                        ws.send_binary(&framed(1, 0, 24, poison.as_bytes()));
                    }
                }
            }
            let mut line = format!("r{round}j{j}v{:x}", lcg.next()).into_bytes();
            let target = 6 + lcg.below(40) as usize;
            while line.len() < target {
                line.push(b'x');
            }
            line.push(b'\n');
            ws.send_binary(&framed(1, 80, 24, &line));
            // The child is a real PTY now: `cat`'s output passes
            // ONLCR, so the produced wire form of the sent line ends
            // `\r\n` (echo is off in the child). Replay/live equality
            // is against that produced form.
            let mut wire_line = line[..line.len() - 1].to_vec();
            wire_line.extend_from_slice(b"\r\n");
            expected_batch.extend_from_slice(&wire_line);
            produced.extend_from_slice(&wire_line);
        }

        // Live bytes after replay_complete are exactly the valid
        // payloads, in order (cat echoes each line once; poison and
        // short frames contribute nothing). Wait for the full batch
        // length, then require exact equality.
        let got = ws.wait_binary_len(mark, expected_batch.len(), TIMEOUT);
        assert_eq!(
            got,
            expected_batch,
            "round {round}: live echo == valid payloads sent (produced so far {} bytes)",
            produced.len()
        );

        // Clean close ends the socket (server echoes 1000);
        // nothing follows the end.
        ws.close_clean();
        drop(ws);
    }

    // Final full replay from 0 equals the entire accounted output.
    let (_ws, hs) = attach(server.port, &id, "cursor=0&attachment_id=prop-final&input_protocol=1&takeover=true");
    assert_eq!(
        hs.replay,
        produced,
        "final replay == all produced output ({} bytes)",
        produced.len()
    );
    assert_eq!(hs.end, produced.len() as u64);

    delete_terminal(server.port, &id);
}

/// Cursor before the retained head (upstream daemon `read_from`
/// clamp): after >2 MiB of output evicts the ring head, attach at
/// cursor 0 reports `requestedOffset: 0`, `availableOffset == head`,
/// `truncated: true`, and replays exactly the retained suffix.
#[test]
fn cursor_before_head_clamps_and_marks_truncated() {
    let server = spawn_server(None);
    let dir = server.directory.display().to_string();
    const PRODUCED: u64 = 2_100_000;
    const CAPACITY: u64 = 2 * 1024 * 1024;
    let id = create_terminal(
        server.port,
        &dir,
        &format!("head -c {PRODUCED} /dev/zero; printf TRUNCEND; exec cat"),
        "trunc",
    );
    let total = PRODUCED + 8; // "TRUNCEND"

    // Poll GET info output.tail (snapshot would shuttle megabytes).
    let path = format!("{COLLECTION}/{id}");
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let (status, body) = http("GET", server.port, &path, None);
        assert_eq!(status, 200, "GET {path} body: {body}");
        if output_tail(&body) >= total {
            break;
        }
        assert!(Instant::now() < deadline, "tail never reached {total}: {body}");
        std::thread::sleep(Duration::from_millis(100));
    }

    let (_ws, hs) = attach(server.port, &id, "cursor=0&attachment_id=trunc-a&input_protocol=1");
    assert_eq!(hs.requested, 0);
    assert_eq!(hs.end, total);
    assert!(hs.truncated, "cursor 0 < head must mark truncated");
    assert_eq!(
        hs.replay.len() as u64,
        CAPACITY,
        "retained suffix is exactly the 2 MiB ring capacity"
    );
    assert_eq!(hs.available, total - CAPACITY, "availableOffset clamps to the retained head");
    assert!(
        hs.replay[..64].iter().all(|&b| b == 0),
        "retained prefix is the head -c /dev/zero bytes"
    );
    assert_eq!(
        &hs.replay[hs.replay.len() - 8..],
        b"TRUNCEND",
        "retained suffix ends with the post-flood marker"
    );

    delete_terminal(server.port, &id);
}

/// Daemon shutdown on drop so a panicking test never leaks the
/// detached `__pty-daemon` process.
struct DaemonGuard {
    socket_path: PathBuf,
    token: String,
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        use std::os::unix::net::UnixStream;
        if let Ok(mut stream) = UnixStream::connect(&self.socket_path) {
            let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
            let payload = format!("{{\"token\":\"{}\",\"request\":{{\"op\":\"shutdown\"}}}}", self.token);
            let _ = stream.write_all(&(payload.len() as u32).to_be_bytes());
            let _ = stream.write_all(payload.as_bytes());
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut header = [0u8; 4];
            let _ = stream.read_exact(&mut header);
        }
    }
}

fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let after_comm = stat.rsplit(')').next().unwrap_or_default();
    after_comm.split_whitespace().next() != Some("Z")
}

fn wait_pid_dead(pid: u32, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while pid_alive(pid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!pid_alive(pid), "{what} pid {pid} exited");
}

/// Daemon subscribe bridge (`ws_handler_daemon`): with
/// `OPENCODE_RUST_PTY_ROOT` set, the persistent WS attach is served
/// over the daemon protocol-9 `subscribe` stream. The wire shapes
/// are the same attached/replay_complete/binary+(resized) protocol;
/// cursor past tail and missing terminals close 4404 before any
/// attached frame.
#[test]
fn daemon_subscribe_bridge_frame_shapes_and_framed_io() {
    let suffix = unique_suffix();
    let pty_root = std::env::temp_dir().join(format!("opencode-rust-pty-socket-root-{suffix}"));
    let _ = std::fs::remove_dir_all(&pty_root);
    let server = spawn_server(Some(&pty_root));
    let dir = server.directory.display().to_string();

    let banner = "daemon-banner";
    let id = create_terminal(server.port, &dir, &format!("printf {banner}; exec cat"), "daemon-bridge");
    wait_snapshot_contains(server.port, &id, banner);

    // Resolve the detached daemon for cleanup: exactly one
    // <root>/<uuid36>/service.json.
    let entries: Vec<PathBuf> = std::fs::read_dir(&pty_root)
        .expect("pty root exists after create")
        .map(|e| e.expect("root entry").path())
        .collect();
    assert_eq!(entries.len(), 1, "exactly one daemon directory: {entries:?}");
    let service = std::fs::read_to_string(entries[0].join("service.json")).expect("service.json");
    let daemon_pid = field_u64(&service, "pid") as u32;
    assert!(daemon_pid > 0 && pid_alive(daemon_pid), "daemon pid alive: {daemon_pid}");
    let guard = DaemonGuard {
        socket_path: PathBuf::from(field_str(&service, "socket")),
        token: field_str(&service, "token"),
    };

    // Mid-cursor attach over the bridge: same attached shape.
    let cursor = 7u64;
    let (mut ws, hs) = attach(
        server.port,
        &id,
        &format!("cursor={cursor}&attachment_id=daemon-a&input_protocol=1"),
    );
    assert_eq!(hs.attachment_id, "daemon-a");
    assert_eq!(hs.input_protocol, 1);
    assert_eq!(hs.role, "controller");
    assert!(hs.generation >= 1, "daemon generation granted: {}", hs.generation);
    assert_eq!(hs.requested, cursor);
    assert_eq!(hs.available, cursor);
    assert_eq!(hs.end, banner.len() as u64);
    assert!(!hs.truncated);
    assert_eq!(hs.info_id, id);
    assert_eq!(
        hs.replay,
        banner[cursor as usize..].as_bytes(),
        "bridge replay == produced[cursor..]"
    );

    // Type-0 control over the bridge: resized record with checkpoint key.
    let mark = ws.mark();
    ws.send_binary(&framed(0, 91, 33, b""));
    let text = ws.wait_text(mark, "resized", TIMEOUT);
    assert_eq!(
        (field_u64(&text, "cols"), field_u64(&text, "rows")),
        (91, 33),
        "bridge resized: {text}"
    );
    assert!(text.contains("\"checkpoint\":"), "bridge resized carries checkpoint key: {text}");

    // Type-1 framed input over the bridge reaches the daemon child.
    let mark = ws.mark();
    ws.send_binary(&framed(1, 91, 33, b"daemon-echo-line\n"));
    let echoed = ws.wait_binary_contains(mark, b"daemon-echo-line\r\n", TIMEOUT);
    assert!(
        echoed.windows(18).any(|w| w == b"daemon-echo-line\r\n"),
        "bridge framed input echoed: {echoed:?}"
    );
    ws.close_clean();
    drop(ws);

    // Controller re-attach over the bridge after the sole controller
    // disconnected (takeover=true kept, inert since the r27 fix).
    let (mut ws2, hs2) = attach(server.port, &id, "cursor=0&attachment_id=daemon-b&input_protocol=1&takeover=true");
    let mut expected = banner.as_bytes().to_vec();
    expected.extend_from_slice(b"daemon-echo-line\r\n");
    assert_eq!(hs2.replay, expected, "bridge re-attach replays all produced output");
    ws2.close_clean();
    drop(ws2);

    // Early (pre-attach) input over the bridge is dropped (upstream
    // `onMessage` drops it; the bridge must not queue it), while
    // post-handshake input echoes.
    let ticket = mint_ticket(server.port, &id);
    let path = format!("{COLLECTION}/{id}/connect?ticket={ticket}&cursor=0&attachment_id=daemon-early&role=observer&input_protocol=1");
    let mut ws_e = connect_path(server.port, &path);
    ws_e.send_binary(&framed(1, 91, 33, b"daemon-early\n"));
    let first = ws_e
        .recv(TIMEOUT)
        .unwrap_or_else(|| panic!("no attached frame over bridge; frames: {}", ws_e.describe(0)));
    let hs_e = read_handshake(&mut ws_e, first);
    assert_eq!(hs_e.attachment_id, "daemon-early");
    let mark_e = ws_e.mark();
    ws_e.send_binary(&framed(1, 91, 33, b"daemon-late\n"));
    let echoed_e = ws_e.wait_binary_contains(mark_e, b"daemon-late\r\n", TIMEOUT);
    assert!(
        !echoed_e.windows(14).any(|w| w == b"daemon-early\r\n"),
        "bridge drops pre-attach input, never queues it: {echoed_e:?}"
    );
    ws_e.close_clean();
    drop(ws_e);

    // Exit over the bridge: `exited` frame, then close 1000 with an
    // empty reason (upstream `CloseEvent(1000)`), then silence.
    let exit_id = create_terminal(server.port, &dir, "printf daemon-exit; exit 3", "daemon-exit");
    wait_snapshot_contains(server.port, &exit_id, "daemon-exit");
    let (mut ws_x, hs_x) = attach(server.port, &exit_id, "cursor=0&attachment_id=daemon-exit-a&input_protocol=1");
    assert_eq!(hs_x.replay, b"daemon-exit");
    let mark_x = ws_x.mark();
    let text_x = ws_x.wait_text(mark_x, "exited", TIMEOUT);
    assert_eq!(field_u64(&text_x, "exitCode"), 3, "bridge exited carries exit code: {text_x}");
    let (code_x, reason_x, payload_x) = ws_x.wait_close(mark_x, TIMEOUT);
    assert_eq!(code_x, Some(1000), "bridge post-exited close is 1000");
    assert_eq!(reason_x, "", "bridge post-exited close reason is empty");
    assert_eq!(payload_x, vec![0x03, 0xe8], "bridge post-exited close payload is exactly code 1000");
    assert!(ws_x.recv(Duration::from_millis(300)).is_none(), "nothing after bridge close");
    drop(ws_x);
    delete_terminal(server.port, &exit_id);

    // Cursor past tail over the bridge: close 4404, no attached frame.
    let ticket = mint_ticket(server.port, &id);
    let path = format!(
        "{COLLECTION}/{id}/connect?ticket={ticket}&cursor={}&attachment_id=daemon-past&input_protocol=1",
        banner.len() + b"daemon-echo-line\r\n".len() + 50
    );
    let mut ws = connect_path(server.port, &path);
    let (code, reason, _) = ws.wait_close(0, TIMEOUT);
    assert_eq!(code, Some(4404), "bridge past-tail cursor closes 4404");
    assert_eq!(reason, "terminal unavailable");
    assert!(
        ws.find_text(0, "attached").is_none(),
        "no attached frame on bridge refusal: {}",
        ws.describe(0)
    );
    drop(ws);

    // Missing terminal in root mode: 4404 as the first frame.
    let path = format!("{COLLECTION}/pty_persistent_987654/connect?cursor=0&attachment_id=daemon-missing");
    let mut ws = connect_path(server.port, &path);
    let (code, _reason, _) = ws.wait_close(0, TIMEOUT);
    assert_eq!(code, Some(4404), "root-mode missing terminal closes 4404");
    assert!(
        ws.find_text(0, "attached").is_none(),
        "no attached frame for missing terminal: {}",
        ws.describe(0)
    );
    drop(ws);

    delete_terminal(server.port, &id);
    drop(guard);
    wait_pid_dead(daemon_pid, "daemon after guard shutdown");
    let _ = std::fs::remove_dir_all(&pty_root);
}

/// R59 blocked-drain leg over the daemon bridge
/// (pty-socket.test.ts:70): while the bridge output drain is
/// blocked on an unread `yes` flood, a client Close still detaches
/// daemon-side promptly (upstream `raceFirst` interrupts the
/// drain) — proven by a fresh controller attach succeeding while
/// the flooder socket stays unread (the `attach` helper polls
/// through refusals). Under the former single-task loop the Close
/// was never read while the send blocked.
#[test]
fn daemon_blocked_drain_controller_close_detaches_despite_unread_flood() {
    let suffix = unique_suffix();
    let pty_root = std::env::temp_dir().join(format!("opencode-rust-pty-socket-root-{suffix}"));
    let _ = std::fs::remove_dir_all(&pty_root);
    let server = spawn_server(Some(&pty_root));
    let dir = server.directory.display().to_string();

    let id = create_terminal(server.port, &dir, "exec yes r59-flood-marker", "daemon-flood");

    // Resolve the detached daemon for cleanup (mirrors the bridge
    // frame-shapes test): exactly one service.json under the root.
    let entries: Vec<PathBuf> = std::fs::read_dir(&pty_root)
        .expect("pty root exists after create")
        .map(|e| e.expect("root entry").path())
        .collect();
    assert_eq!(entries.len(), 1, "exactly one daemon directory: {entries:?}");
    let service = std::fs::read_to_string(entries[0].join("service.json")).expect("service.json");
    let daemon_pid = field_u64(&service, "pid") as u32;
    assert!(daemon_pid > 0 && pid_alive(daemon_pid), "daemon pid alive: {daemon_pid}");
    let guard = DaemonGuard {
        socket_path: PathBuf::from(field_str(&service, "socket")),
        token: field_str(&service, "token"),
    };

    let (mut a, hs_a) = attach(server.port, &id, "cursor=0&attachment_id=daemon-flood-a&input_protocol=1");
    assert_eq!(hs_a.role, "controller");

    // Let the flood fill every buffer; do not read `a` again.
    std::thread::sleep(Duration::from_secs(3));
    a.send_close(1000);

    // Fresh controller attach polls until the flooder's daemon-side
    // subscriber is gone; success proves the server noticed the
    // Close while its bridge drain was blocked.
    let (mut c, hs_c) = attach(server.port, &id, "cursor=0&attachment_id=daemon-flood-c&input_protocol=1");
    assert_eq!(
        hs_c.role, "controller",
        "fresh bridge attach granted controller after blocked-drain detach"
    );

    c.close_clean();
    drop(c);
    drop(a);
    delete_terminal(server.port, &id);
    drop(guard);
    wait_pid_dead(daemon_pid, "daemon after guard shutdown");
    let _ = std::fs::remove_dir_all(&pty_root);
}
