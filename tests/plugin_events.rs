//! Std-only black-box tests for plugin RPC events: `registration.events.emit`
//! queues host-side events which the RPC route drains after every dispatch and
//! publishes onto the event bus as upstream V2 `rpc.{id}.{name}` events
//! (`core/src/rpc.ts:90-104,188-200,286`; `core/src/bus.ts:520-541`).
//! Verified over raw SSE `GET /api/event` including `?types=rpc.*` filtering.
//! Spawns `CARGO_BIN_EXE_opencode-rust` on its own port (14227), std-only.

use serde_json::{Value, json};
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PORT: u16 = 14227;
const HOST: &str = "127.0.0.1";

/// Serializes servers in this binary (fixed port).
static SERIAL: Mutex<()> = Mutex::new(());

const EVENTS_PLUGIN_JS: &str = r#"
const def = {
  id: "events_demo",
  methods: {
    echo: { input: { type: "string" }, output: { type: "string" } },
    fail: { input: { type: "string" }, output: { type: "string" } },
    emitValue: { input: { type: "number" }, output: { type: "number" } },
    burst: { input: { type: "number" }, output: { type: "number" } },
  },
  events: {
    ping: {
      schema: {
        type: "object",
        properties: { n: { type: "number" } },
        required: ["n"],
      },
    },
  },
};
export default {
  id: "events-demo-plugin",
  setup: async (ctx) => {
    const reg = await ctx.rpc.register(def, {
      echo: async (value) => {
        await reg.events.emit("ping", { n: 1 });
        return value;
      },
      fail: async () => {
        await reg.events.emit("ping", { n: 2 });
        throw new Error("private handler detail");
      },
      emitValue: async (value) => {
        await reg.events.emit("ping", { n: value });
        return value;
      },
      burst: async (value) => {
        for (let i = 0; i < 3; i++) await reg.events.emit("ping", { n: value + i });
        return value;
      },
    });
  },
};
"#;

const SETUP_EVENT_PLUGIN_JS: &str = r#"
export default {
  id: "events-setup-plugin",
  setup: async (ctx) => {
    const reg = await ctx.rpc.register(
      {
        id: "events_demo",
        methods: { noop: { input: { type: "string" }, output: { type: "string" } } },
        events: {
          boot: {
            schema: {
              type: "object",
              properties: { phase: { type: "string" } },
              required: ["phase"],
            },
          },
        },
      },
      { noop: async (value) => value },
    );
    await reg.events.emit("boot", { phase: "setup" });
  },
};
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

fn start_plugin_server(plugin_dir: &str, plugin_js: &str) -> Server {
    let serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let suffix = unique_suffix();
    let directory = std::env::temp_dir().join(format!("opencode-rust-plugin-events-{suffix}"));
    let plugin_path = directory.join(plugin_dir).join("index.js");
    std::fs::create_dir_all(plugin_path.parent().expect("plugin parent")).expect("create plugin dir");
    std::fs::write(directory.join("opencode.json"), format!("{{\"plugins\":[\"./{plugin_dir}\"]}}")).expect("write fixture opencode.json");
    std::fs::write(&plugin_path, plugin_js).expect("write fixture plugin");
    let db_path = std::env::temp_dir().join(format!("opencode-rust-plugin-events-{suffix}.db"));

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
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => panic!("opencode-rust exited early with {status}"),
                Ok(None) => {}
                Err(err) => panic!("failed to poll opencode-rust child: {err}"),
            }
            if let Ok((200, _)) = try_http_request(self.port, "GET", "/api/info", None) {
                return;
            }
            if Instant::now() >= deadline {
                panic!("opencode-rust did not answer GET /api/info within 5s");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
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
        request.push_str(&format!("Content-Length: {}\r\n", payload.len()));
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

fn find_header_end(raw: &[u8]) -> Option<(usize, usize)> {
    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
        return Some((pos, 4));
    }
    raw.windows(2).position(|w| w == b"\n\n").map(|pos| (pos, 2))
}

fn parse_response(raw: &[u8]) -> std::io::Result<(u16, String)> {
    let invalid = || std::io::Error::new(ErrorKind::InvalidData, "malformed HTTP response");
    let (header_end, sep_len) = find_header_end(raw).ok_or_else(invalid)?;
    let headers = String::from_utf8_lossy(&raw[..header_end]).into_owned();
    let status: u16 = headers
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|token| token.parse().ok())
        .ok_or_else(invalid)?;
    let body = &raw[header_end + sep_len..];
    let chunked = headers.lines().any(|line| {
        line.split_once(':').is_some_and(|(key, value)| {
            key.trim().eq_ignore_ascii_case("transfer-encoding") && value.to_ascii_lowercase().contains("chunked")
        })
    });
    let decoded = if chunked {
        decode_chunked(body).unwrap_or_else(|| body.to_vec())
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
        } else {
            return None;
        }
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn decode_chunked_prefix(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    loop {
        let Some(rel) = body[pos..].iter().position(|&b| b == b'\n') else {
            break;
        };
        let line = String::from_utf8_lossy(&body[pos..pos + rel]).into_owned();
        let size_str = line.trim().split(';').next().unwrap_or("").trim();
        let Ok(size) = usize::from_str_radix(size_str, 16) else {
            break;
        };
        pos += rel + 1;
        if size == 0 || body.len() < pos + size {
            break;
        }
        out.extend_from_slice(&body[pos..pos + size]);
        pos += size;
        if body[pos..].starts_with(b"\r\n") {
            pos += 2;
        } else if body[pos..].starts_with(b"\n") {
            pos += 1;
        } else {
            break;
        }
    }
    out
}

struct SseConn {
    stream: TcpStream,
    chunk_raw: Vec<u8>,
    decoded: Vec<u8>,
    frame_pos: usize,
    status: u16,
}

impl SseConn {
    fn try_extract_frame(&mut self) -> Option<String> {
        self.decoded = decode_chunked_prefix(&self.chunk_raw);
        let hay = &self.decoded[self.frame_pos..];
        let rel = find_subslice(hay, b"\n\n")?;
        let start = self.frame_pos;
        let end = start + rel;
        let frame = String::from_utf8_lossy(&self.decoded[start..end]).into_owned();
        self.frame_pos = end + 2;
        Some(frame)
    }

    fn try_read_frame(&mut self, timeout: Duration) -> Option<String> {
        let deadline = Instant::now() + timeout;
        let mut buf = [0u8; 8192];
        loop {
            if let Some(frame) = self.try_extract_frame() {
                return Some(frame);
            }
            if Instant::now() >= deadline {
                return None;
            }
            match self.stream.read(&mut buf) {
                Ok(0) => return self.try_extract_frame(),
                Ok(n) => self.chunk_raw.extend_from_slice(&buf[..n]),
                Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(err) => panic!("SSE read failed: {err}"),
            }
        }
    }

    fn read_frame(&mut self, timeout: Duration) -> String {
        self.try_read_frame(timeout).unwrap_or_else(|| {
            panic!(
                "timed out waiting for SSE frame; decoded so far: {}",
                String::from_utf8_lossy(&self.decoded)
            )
        })
    }
}

fn connect_sse(port: u16, path: &str) -> SseConn {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3)).expect("connect SSE");
    stream.set_read_timeout(Some(Duration::from_millis(100))).expect("set read timeout");
    stream.set_write_timeout(Some(Duration::from_secs(5))).expect("set write timeout");
    let request = format!("GET {path} HTTP/1.1\r\nHost: {HOST}:{port}\r\nAccept: text/event-stream\r\n\r\n");
    stream.write_all(request.as_bytes()).expect("send SSE request");

    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    let deadline = Instant::now() + Duration::from_secs(5);
    let (header_end, sep_len) = loop {
        if let Some(found) = find_header_end(&raw) {
            break found;
        }
        if Instant::now() >= deadline {
            panic!("timed out waiting for SSE response headers for {path}");
        }
        match stream.read(&mut buf) {
            Ok(0) => panic!("SSE connection closed before response headers for {path}"),
            Ok(n) => raw.extend_from_slice(&buf[..n]),
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(err) => panic!("SSE header read failed: {err}"),
        }
    };
    let headers_text = String::from_utf8_lossy(&raw[..header_end]).into_owned();
    let status: u16 = headers_text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|token| token.parse().ok())
        .unwrap_or_else(|| panic!("malformed SSE status line from {path}"));
    SseConn {
        stream,
        chunk_raw: raw[header_end + sep_len..].to_vec(),
        decoded: Vec::new(),
        frame_pos: 0,
        status,
    }
}

fn parse_event_frame(frame: &str) -> Value {
    let data = frame
        .lines()
        .find_map(|line| line.strip_prefix("data:"))
        .unwrap_or_else(|| panic!("SSE frame has no data line: {frame:?}"))
        .trim();
    serde_json::from_str(data).unwrap_or_else(|error| panic!("invalid SSE data JSON ({error}): {data:?}"))
}

fn read_matching_event(conn: &mut SseConn, expected_type: &str, timeout: Duration) -> Value {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let frame = conn
            .try_read_frame(remaining)
            .unwrap_or_else(|| panic!("timed out waiting for SSE event type {expected_type}"));
        let event = parse_event_frame(&frame);
        if event.get("type").and_then(Value::as_str) == Some(expected_type) {
            return event;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for SSE event type {expected_type}; last event: {event}"
        );
    }
}

fn assert_no_event_type(conn: &mut SseConn, excluded_type: &str, wait: Duration) {
    let deadline = Instant::now() + wait;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let Some(frame) = conn.try_read_frame(remaining) else {
            break;
        };
        let event = parse_event_frame(&frame);
        assert_ne!(
            event.get("type").and_then(Value::as_str),
            Some(excluded_type),
            "excluded event type reached SSE subscriber: {event}"
        );
    }
}

fn assert_plugin_envelope(event: &Value, expected_type: &str, expected_data: Value, directory: &str) {
    assert_eq!(event.get("type"), Some(&json!(expected_type)), "event type: {event}");
    let id = event.get("id").and_then(Value::as_str).expect("event id string");
    assert!(id.starts_with("evt_"), "event id must be an Event.ID: {event}");
    assert!(
        event.get("created").is_some_and(Value::is_number),
        "event created must be numeric: {event}"
    );
    assert_eq!(
        event.get("location"),
        Some(&json!({"directory": directory})),
        "V2Event.rpc top-level location: {event}"
    );
    assert_eq!(event.get("data"), Some(&expected_data), "event payload data: {event}");
    assert!(
        event
            .get("data")
            .and_then(Value::as_object)
            .is_some_and(|data| !data.contains_key("sessionID")),
        "rpc event data must not carry sessionID: {event}"
    );
    assert!(event.get("sessionID").is_none(), "rpc event has no top-level sessionID: {event}");
    let mut keys: Vec<&str> = event
        .as_object()
        .expect("event envelope is an object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        ["created", "data", "id", "location", "type"],
        "upstream RPC event envelope keys (no metadata): {event}"
    );
}

/// Handler `events.emit` publishes `rpc.events_demo.ping` onto `/api/event`:
/// `?types=rpc.events_demo.ping` and an unfiltered stream receive the V2
/// envelope (`{id, created, type, location, data}`, no sessionID); a
/// different `rpc.*` filter excludes it. Events emitted before a handler
/// defect are still drained and published on the 500 outcome.
#[test]
fn rpc_event_emit_publishes_v2_envelope_and_obeys_type_filter() {
    let server = start_plugin_server("events-demo-plugin", EVENTS_PLUGIN_JS);
    let directory = server.directory.display().to_string();

    let mut filtered = connect_sse(server.port, "/api/event?types=rpc.events_demo.ping");
    assert_eq!(filtered.status, 200, "rpc-filtered SSE must subscribe");
    assert_eq!(
        parse_event_frame(&filtered.read_frame(Duration::from_secs(3))).get("type"),
        Some(&json!("server.connected"))
    );
    let mut unfiltered = connect_sse(server.port, "/api/event");
    assert_eq!(unfiltered.status, 200, "unfiltered SSE must subscribe");
    assert_eq!(
        parse_event_frame(&unfiltered.read_frame(Duration::from_secs(3))).get("type"),
        Some(&json!("server.connected"))
    );
    let mut excluded = connect_sse(server.port, "/api/event?types=rpc.events_demo.other");
    assert_eq!(excluded.status, 200, "other rpc.* filter must subscribe");
    assert_eq!(
        parse_event_frame(&excluded.read_frame(Duration::from_secs(3))).get("type"),
        Some(&json!("server.connected"))
    );

    let (status, body) = http_request(server.port, "POST", "/api/rpc/events_demo/echo", Some(r#"{"input":"hi"}"#));
    assert_eq!(status, 200, "POST /api/rpc/events_demo/echo body: {body}");
    let response: Value = serde_json::from_str(&body).expect("rpc response JSON");
    assert_eq!(response, json!({"output": "hi"}));

    let event = read_matching_event(&mut filtered, "rpc.events_demo.ping", Duration::from_secs(5));
    assert_plugin_envelope(&event, "rpc.events_demo.ping", json!({"n": 1}), &directory);
    let event = read_matching_event(&mut unfiltered, "rpc.events_demo.ping", Duration::from_secs(5));
    assert_plugin_envelope(&event, "rpc.events_demo.ping", json!({"n": 1}), &directory);
    assert_no_event_type(&mut excluded, "rpc.events_demo.ping", Duration::from_millis(400));

    let (status, body) = http_request(server.port, "POST", "/api/rpc/events_demo/fail", Some(r#"{"input":"x"}"#));
    assert_eq!(status, 500, "POST /api/rpc/events_demo/fail body: {body}");
    let response: Value = serde_json::from_str(&body).expect("rpc error JSON");
    assert_eq!(response.get("type"), Some(&json!("rpc.internal")), "defect body: {body}");
    let event = read_matching_event(&mut filtered, "rpc.events_demo.ping", Duration::from_secs(5));
    assert_plugin_envelope(&event, "rpc.events_demo.ping", json!({"n": 2}), &directory);
    assert_no_event_type(&mut excluded, "rpc.events_demo.ping", Duration::from_millis(400));
}

/// First RPC call for a location loads the plugin. An event emitted during
/// setup must publish even though that dispatch resolves to `UnknownId`
/// (400 rpc.unavailable); the drain happens after every dispatch outcome.
#[test]
fn plugin_setup_emitted_event_publishes_on_unknown_id_dispatch() {
    let server = start_plugin_server("events-setup-plugin", SETUP_EVENT_PLUGIN_JS);
    let directory = server.directory.display().to_string();

    let mut conn = connect_sse(server.port, "/api/event?types=rpc.events_demo.boot");
    assert_eq!(conn.status, 200, "rpc-filtered SSE must subscribe");
    assert_eq!(
        parse_event_frame(&conn.read_frame(Duration::from_secs(3))).get("type"),
        Some(&json!("server.connected"))
    );

    let (status, body) = http_request(server.port, "POST", "/api/rpc/unknown/method", Some(r#"{"input":"x"}"#));
    assert_eq!(status, 400, "POST /api/rpc/unknown/method body: {body}");
    let response: Value = serde_json::from_str(&body).expect("rpc error JSON");
    assert_eq!(response.get("type"), Some(&json!("rpc.unavailable")), "body: {body}");

    let event = read_matching_event(&mut conn, "rpc.events_demo.boot", Duration::from_secs(5));
    assert_plugin_envelope(&event, "rpc.events_demo.boot", json!({"phase": "setup"}), &directory);
}

/// Multiple events emitted from one dispatch drain in emission order, and
/// concurrent dispatches each publish their own queued event exactly once.
#[test]
fn rpc_events_publish_in_emission_order_and_across_concurrent_dispatches() {
    let server = start_plugin_server("events-demo-plugin", EVENTS_PLUGIN_JS);
    let directory = server.directory.display().to_string();
    let mut conn = connect_sse(server.port, "/api/event?types=rpc.events_demo.ping");
    assert_eq!(conn.status, 200, "rpc-filtered SSE must subscribe");
    assert_eq!(
        parse_event_frame(&conn.read_frame(Duration::from_secs(3))).get("type"),
        Some(&json!("server.connected"))
    );

    let (status, body) = http_request(server.port, "POST", "/api/rpc/events_demo/burst", Some(r#"{"input":100}"#));
    assert_eq!(status, 200, "burst body: {body}");
    assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), json!({"output": 100}));
    for expected in [100, 101, 102] {
        let event = read_matching_event(&mut conn, "rpc.events_demo.ping", Duration::from_secs(5));
        assert_plugin_envelope(&event, "rpc.events_demo.ping", json!({"n": expected}), &directory);
    }

    let requests: Vec<_> = (0..4)
        .map(|index| {
            std::thread::spawn(move || {
                let body = format!("{{\"input\":{}}}", 20 + index);
                http_request(server.port, "POST", "/api/rpc/events_demo/emitValue", Some(&body))
            })
        })
        .collect();
    for (index, handle) in requests.into_iter().enumerate() {
        let (status, body) = handle.join().expect("concurrent rpc thread");
        assert_eq!(status, 200, "emitValue {index} body: {body}");
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), json!({"output": 20 + index}));
    }
    let mut seen = std::collections::BTreeSet::new();
    for _ in 0..4 {
        let event = read_matching_event(&mut conn, "rpc.events_demo.ping", Duration::from_secs(5));
        assert_plugin_envelope(&event, "rpc.events_demo.ping", event["data"].clone(), &directory);
        let n = event["data"]["n"].as_i64().expect("numeric n");
        assert!(seen.insert(n), "duplicate event n={n}: {event}");
    }
    assert_eq!(seen.into_iter().collect::<Vec<_>>(), vec![20, 21, 22, 23]);
}
