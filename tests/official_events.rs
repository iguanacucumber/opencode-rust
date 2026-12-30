//! Std-only black-box port of the upstream event / generate / media /
//! voice server tests (`packages/server/test/`), against the spawned
//! `opencode-rust` binary on ephemeral ports. No external crates.
//!
//! Class A (runnable): behavior the binary already implements — SSE
//! content-type/headers, `data: ...\n\n` framing with the V2 envelope,
//! fan-out to multiple subscribers, voice-models envelope.
//!
//! Class B (`#[ignore]`): upstream behavior with no Rust counterpart yet
//! (real generation, media/blob stores, voice transports, internal
//! EventFeed semantics). Bodies state the upstream expectation; reasons
//! cite the upstream file. They must not be weakened into fake passes.
//!
//! Round 3 active error-shape slices (no `#[ignore]`, expected red until
//! the `routes_misc.rs` handlers land — subagent #1; spec in
//! `docs/r3-generate-notes.md`): generate no-model 503, unknown-model
//! 404, duplicate-questions 400, media/blob/video-not-found 404s and
//! blob/session 404s. These need no provider call or fake service, only
//! pre-provider validation/lookup, unlike the Class C success paths.
//!
//! Round 6 active space slices (no `#[ignore]`, expected red until the
//! SpaceStore/SpaceBus main wiring lands — subagents 5/15; spec shapes in
//! `docs/spec/openapi.json` + `docs/r5-space-notes.md`): space write
//! revision/cursor, sync snapshot page with entry+cursor, the `/api/event`
//! SSE stream space subscribe attaches to (status/content-type only), and
//! reset -> old-cursor snapshot + empty-space snapshot.
//!
//! Round 7 active space subscribe flow (no `#[ignore]`, expected red
//! until main wires subscribe -> per-stream EventBus/SpaceBus registry):
//! SSE seed `data.stream` -> subscribe 204 -> write -> live space frame
//! on the same SSE stream -> unsubscribe 204; unknown stream -> 400
//! `kind:"stream_not_found"`.
//!
//! Round 8 active space sync delta slices (no `#[ignore]`): write
//! a=1,b=2 -> sync cursor c1 -> write a=9 + delete b -> sync(c1) is a
//! delta page (`entries` + `deleted` keys, per `SpacePage::to_value`
//! in `src/space.rs`); garbage cursor `"x.y"` -> 200 snapshot (not an
//! error); unknown space -> 200 empty snapshot at revision 0.
//!
//! Round 9 active media/blob slices (no `#[ignore]`, expected red
//! until subagents 2/3 land DB-backed blob/media + prompt file
//! attachments): blob create -> content round-trip (`"hello-media"`),
//! prompt `files` attachment -> user message content carries a
//! 64-hex media hash, media GET by sha256(`"hello"`) seeded via a
//! blob POST -> 200 `"hello"`.
//!
//! Round 13 live-provider slices; Round 20/21 hermetic flips (no live
//! key, env-only fakes): `generate_text_returns_data_text_envelope`
//! drives the pinned OpenRouter model against an in-test fake SSE
//! chat-completions server via `start_server_with_env` (dummy key +
//! `OPENROUTER_BASE_URL`); the voice monolith split into active
//! `voice_invalid_model_returns_400` (pre-provider allowlist) and
//! `voice_live_session_webrtc_via_fake_go` (fake Go
//! `POST /openai/v1/live/sessions` via `OPENCODE_GO_BASE_URL`), with the
//! grok websocket + fake `"unavailable"` legs left in the single ignored
//! `voice_session_live_entitlement_legs_ignored` (live facts in
//! `docs/r17-voice.md`); Round 22 flipped those legs hermetically
//! (`voice_grok_session_websocket_via_fake_xai` fake xAI
//! `client_secrets` mint via `XAI_BASE_URL` + dummy `XAI_API_KEY`,
//! `voice_unavailable_and_grok_transport_errors` credential-less 503s),
//! leaving only the real-key live xAI mint in
//! `voice_grok_session_live_xai_ignored`; `video_generate_lifecycle_and_blob_range`
//! (flipped Round 20) seeds its blob leg via `blob_create` and runs the
//! job lifecycle against an in-test fake OpenRouter video server.
//!
//! Round 15 active media capability/flag slices (black-box rewrite of the
//! former todo bodies): `media_capability_gated_refs` varies the
//! `X-OpenCode-Capabilities: experimental-media-uri` header on a
//! flag-on server (refs with `bytes`, inline `data` without),
//! `media_project_flag_serves_only_referenced_blobs` varies the
//! served-dir project config `experimental.media_blob` on/off
//! (refs-vs-inline under the capability header, prompt-referenced
//! media served, blob-only unreferenced media 404 in both variants).
//! `event_lag_overflow_fails_only_slow_subscriber` flipped active after
//! three local passes (~27s+ each; host-buffer caveat in its doc).
//! Round 19 retuned its trigger to 8 MB stall + 4300 flood (3/3 passes,
//! 13.0s/15.3s/31.1s vs the 20 MB + 5200 baseline's 38.2s/41.0s/45.0s).

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const HOST: &str = "127.0.0.1";

/// Ephemeral port per spawned server, so tests in this binary run in
/// parallel (the former fixed port + SERIAL lock serialized the whole
/// suite). Each server also gets a private `XDG_CACHE_HOME` under its
/// temp directory: the host model cache must never leak into (or be
/// overwritten by) a test child.
fn free_port() -> u16 {
    TcpListener::bind((HOST, 0))
        .expect("bind ephemeral port")
        .local_addr()
        .expect("ephemeral local addr")
        .port()
}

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
    start_server_with_passthrough(&[])
}

/// Round 13 live-provider variant: `passthrough` env names are copied from
/// the parent test process into the child when present and non-empty; every
/// other provider key stays stripped. Default `start_server` stays hermetic
/// (no-key expectations hold even when the parent env carries secrets), so
/// only explicitly live `#[ignore]`d tests opt a key in.
fn start_server_with_passthrough(passthrough: &[&str]) -> Server {
    start_server_inner(None, passthrough, &[])
}

/// Hermetic provider-mock variant: `overrides` are set verbatim on the
/// child (after the strips/passthrough below), e.g. a dummy
/// `OPENROUTER_API_KEY` plus `OPENROUTER_BASE_URL` pointing at an
/// in-test mock server. Unlike passthrough this never reads the parent
/// env, so the test stays green with no real key present.
fn start_server_with_env(overrides: &[(&str, &str)]) -> Server {
    start_server_inner(None, &[], overrides)
}

/// Round 15 served-dir config variant: writes `opencode_json` as
/// `<directory>/opencode.json` before spawn, so project-config readers
/// (`config::load` / `experimental_media_blob` in `src/config.rs`, which
/// follow the session location's anchored config chain) see it. Mirrors
/// `spawn_with_config` in tests/official_session2.rs.
fn start_server_with_config(opencode_json: Option<&str>) -> Server {
    start_server_inner(opencode_json, &[], &[])
}

/// Round 48 test-seam variant: config + explicit env overrides (e.g.
/// `OPENCODE_RUST_TEST_SEAMS=1`) for env-gated service override seams.
fn start_server_with_config_env(opencode_json: Option<&str>, env_overrides: &[(&str, &str)]) -> Server {
    start_server_inner(opencode_json, &[], env_overrides)
}

fn start_server_inner(opencode_json: Option<&str>, passthrough: &[&str], env_overrides: &[(&str, &str)]) -> Server {
    let suffix = unique_suffix();
    let directory = std::env::temp_dir().join(format!("opencode-rust-official-events-{suffix}"));
    std::fs::create_dir_all(&directory).expect("create temp directory");
    let cache_home = directory.join(".cache");
    std::fs::create_dir_all(&cache_home).expect("create cache directory");
    let data_home = directory.join(".data");
    std::fs::create_dir_all(&data_home).expect("create data directory");
    let port = free_port();
    if let Some(content) = opencode_json {
        std::fs::write(directory.join("opencode.json"), content).expect("write fixture opencode.json");
    }
    let db_path = std::env::temp_dir().join(format!("opencode-rust-official-events-{suffix}.db"));

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_opencode-rust"));
    cmd.env("OPENCODE_RUST_PORT", port.to_string())
        .env("OPENCODE_RUST_HOST", HOST)
        .env("OPENCODE_RUST_DB", &db_path)
        .env("OPENCODE_RUST_DIRECTORY", &directory)
        .env("XDG_CACHE_HOME", &cache_home)
        .env("XDG_DATA_HOME", &data_home)
        // No provider keys: generate/text-no-key expectations need this.
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("OPENROUTER_API_KEY")
        .env_remove("XAI_API_KEY")
        .env_remove("GOOGLE_API_KEY")
        .env_remove("GEMINI_API_KEY")
        .env_remove("OPENCODE_API_KEY")
        // `GoProvider::from_env` falls back to this name; strip it too so
        // the usage/limits no-key expectation holds regardless of the
        // parent test process env (`Command` inherits by default, but
        // `env_remove` guarantees the child never sees either key).
        .env_remove("OPENCODE_GO_API_KEY")
        // Deterministic provider routing: a stray parent
        // OPENROUTER_BASE_URL must not redirect key-stripped calls;
        // hermetic mock tests re-add it via env_overrides below.
        .env_remove("OPENROUTER_BASE_URL")
        // `experimental_media_blob` honors this env override above on-disk
        // config (`src/config.rs`); strip it so served-dir config fixtures
        // decide the flag deterministically (a listed passthrough could
        // still re-add it below).
        .env_remove("OPENCODE_RUST_MEDIA_BLOB");
    // Opt-in live passthrough (Round 13): re-set only named keys the parent
    // process actually has, after the strips above.
    for key in passthrough {
        if let Ok(value) = std::env::var(key) {
            if !value.is_empty() {
                cmd.env(key, value);
            }
        }
    }
    // Explicit hermetic overrides last (win over strips/passthrough).
    for (key, value) in env_overrides {
        cmd.env(key, value);
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    let child = cmd.spawn().expect("spawn opencode-rust binary");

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
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => panic!("opencode-rust exited early with {status}"),
                Ok(None) => {}
                Err(err) => panic!("failed to poll opencode-rust child: {err}"),
            }
            if let Ok(resp) = try_request(self.port, "GET", "/api/info", None, &[]) {
                if resp.status == 200 {
                    return;
                }
            }
            if Instant::now() >= deadline {
                panic!("opencode-rust did not answer GET /api/info within 5s");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

// --- plain HTTP ---

#[derive(Debug)]
struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Response {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find_map(|(k, v)| k.eq_ignore_ascii_case(name).then_some(v.as_str()))
    }
}

fn http_request(port: u16, method: &str, path: &str, body: Option<&str>) -> Response {
    http_request_with_headers(port, method, path, body, &[])
}

fn http_request_with_headers(port: u16, method: &str, path: &str, body: Option<&str>, headers: &[(&str, &str)]) -> Response {
    try_request(port, method, path, body, headers).unwrap_or_else(|err| panic!("{method} {path} failed: {err}"))
}

fn post_json(port: u16, path: &str, body: &str) -> Response {
    http_request(port, "POST", path, Some(body))
}

/// Round 13: live-provider calls (handler-side 30s upstream deadline in
/// `run_text_generation`) need a client read timeout above the default 5s.
fn post_json_timeout(port: u16, path: &str, body: &str, timeout: Duration) -> Response {
    try_request_timeout(port, "POST", path, Some(body), &[], timeout).unwrap_or_else(|err| panic!("POST {path} failed: {err}"))
}

fn try_request(port: u16, method: &str, path: &str, body: Option<&str>, headers: &[(&str, &str)]) -> std::io::Result<Response> {
    try_request_timeout(port, method, path, body, headers, Duration::from_secs(5))
}

fn try_request_timeout(
    port: u16,
    method: &str,
    path: &str,
    body: Option<&str>,
    headers: &[(&str, &str)],
    timeout: Duration,
) -> std::io::Result<Response> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;

    let payload = body.unwrap_or("");
    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: {HOST}:{port}\r\nAccept: application/json\r\nConnection: close\r\n");
    let caller_has_ct = headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-type"));
    if body.is_some() && !caller_has_ct {
        request.push_str("Content-Type: application/json\r\n");
    }
    for (k, v) in headers {
        request.push_str(&format!("{k}: {v}\r\n"));
    }
    if body.is_some() {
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
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) && !raw.is_empty() => {
                break;
            }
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
    let invalid = || std::io::Error::new(ErrorKind::InvalidData, "malformed HTTP response (no header terminator or status)");
    let (header_end, sep_len) = find_header_end(raw).ok_or_else(invalid)?;
    let headers_text = String::from_utf8_lossy(&raw[..header_end]).into_owned();
    let mut lines = headers_text.lines();
    let status_line = lines.next().ok_or_else(invalid)?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|t| t.parse().ok())
        .ok_or_else(invalid)?;
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':').map(|(k, v)| (k.trim().to_string(), v.trim().to_string())))
        .collect();

    let body = &raw[header_end + sep_len..];
    let decoded: Vec<u8> = if is_chunked(&headers_text) {
        decode_chunked(body).unwrap_or_else(|| body.to_vec())
    } else if let Some(len) = content_length(&headers_text) {
        body[..body.len().min(len)].to_vec()
    } else {
        body.to_vec()
    };
    Ok(Response {
        status,
        headers,
        body: String::from_utf8_lossy(&decoded).into_owned(),
    })
}

/// Decodes a complete chunked body; `None` while the terminating chunk is incomplete.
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

// --- SSE client (chunked, frame = up to `\n\n`) ---

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Decodes every complete chunk available so far (prefix-stable: a chunk
/// once complete never changes when more bytes arrive).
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
        if size == 0 {
            break;
        }
        if body.len() < pos + size {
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
    headers: Vec<(String, String)>,
}

impl SseConn {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find_map(|(k, v)| k.eq_ignore_ascii_case(name).then_some(v.as_str()))
    }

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
    let mut lines = headers_text.lines();
    let status_line = lines.next().unwrap_or_default();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|t| t.parse().ok())
        .unwrap_or_else(|| panic!("malformed SSE status line: {status_line:?}"));
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':').map(|(k, v)| (k.trim().to_string(), v.trim().to_string())))
        .collect();
    let chunk_raw = raw[header_end + sep_len..].to_vec();
    SseConn {
        stream,
        chunk_raw,
        decoded: Vec::new(),
        frame_pos: 0,
        status,
        headers,
    }
}

// --- body field helpers (no JSON parser in std) ---

fn assert_contains(body: &str, needle: &str, context: &str) {
    assert!(body.contains(needle), "{context}: expected {needle:?} in body: {body}");
}

/// Value of the string field introduced by `marker` (e.g. `"\"id\":\""`).
fn field_str(body: &str, marker: &str) -> String {
    let start = body
        .find(marker)
        .unwrap_or_else(|| panic!("marker {marker:?} not found in body: {body}"))
        + marker.len();
    let rest = &body[start..];
    let end = rest
        .find('"')
        .unwrap_or_else(|| panic!("unterminated field after {marker:?} in body: {body}"));
    rest[..end].to_string()
}

fn create_session(port: u16) -> String {
    let resp = post_json(port, "/api/session", "{}");
    assert_eq!(resp.status, 200, "POST /api/session body: {}", resp.body);
    field_str(&resp.body, "\"id\":\"")
}

// ================= Class A: runnable =================

/// Upstream `handlers/event.ts` serves `contentType: "text/event-stream"`
/// with `Cache-Control: no-cache`; first frame is `event-feed` framing.
#[test]
fn event_sse_content_type() {
    let server = start_server();
    let conn = connect_sse(server.port, "/api/event");
    assert_eq!(conn.status, 200, "GET /api/event status");
    let ct = conn.header("content-type").unwrap_or("");
    assert!(
        ct.contains("text/event-stream"),
        "content-type must be text/event-stream, got {ct:?}"
    );
    let cc = conn.header("cache-control").unwrap_or("");
    assert!(cc.contains("no-cache"), "cache-control must contain no-cache, got {cc:?}");
}

/// Upstream `event-feed.test.ts`: `frame(payload) == "data: {json}\n\n"`.
/// Black-box: trigger a real `session.created` publish and check the
/// exact framing plus the V2 envelope core (events.rs design contract).
#[test]
fn event_sse_triggered_frame_framing_and_envelope() {
    let server = start_server();
    let mut conn = connect_sse(server.port, "/api/event");
    let session_id = create_session(server.port);

    // skip initial server.connected seed frame(s)
    let mut frame = conn.read_frame(Duration::from_secs(5));
    while !frame.contains("session.created") {
        frame = conn.read_frame(Duration::from_secs(5));
    }
    assert!(frame.starts_with("data: "), "frame must start with `data: `, got: {frame}");
    let json = &frame["data: ".len()..];
    assert_contains(json, "\"id\":\"evt_", "envelope id prefix");
    assert_contains(json, "\"created\":", "envelope created");
    assert_contains(json, "\"type\":\"session.created\"", "envelope type");
    assert_contains(
        json,
        &format!("\"sessionID\":\"{session_id}\""),
        "envelope data.sessionID matches created session",
    );
}

/// Durable V2Event envelope on the live `GET /api/event` stream:
/// per-aggregate seq starts at 1, increments across durable session events,
/// resets for another session, and matches `/log` ordering/`after` filtering.
#[test]
fn event_sse_durable_envelope_per_aggregate_seq_and_version() {
    let server = start_server();
    let port = server.port;
    let mut conn = connect_sse(port, "/api/event");
    let session_id = create_session(port);

    let mut frame = conn.read_frame(Duration::from_secs(5));
    while !(frame.contains("\"type\":\"session.created\"") && frame.contains(&session_id)) {
        frame = conn.read_frame(Duration::from_secs(5));
    }
    assert_contains(
        &frame,
        &format!("\"durable\":{{\"aggregateID\":\"{session_id}\",\"seq\":1,\"version\":1}}"),
        "session.created durable envelope seq 1 version 1",
    );

    // Synthetic admission is inbox-only: one durable event on the same
    // aggregate, session.inbox.enqueued (seq 2). No session.synthetic event
    // is emitted until the synthetic message is actually delivered.
    let resp = post_json(
        port,
        &format!("/api/session/{session_id}/synthetic"),
        "{\"text\":\"durable event\",\"resume\":false}",
    );
    assert_eq!(resp.status, 200, "synthetic body: {}", resp.body);
    let mut saw_enqueued = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !saw_enqueued && Instant::now() < deadline {
        let frame = conn.read_frame(Duration::from_secs(5));
        if frame.contains("\"type\":\"session.inbox.enqueued\"") && frame.contains(&session_id) {
            assert_contains(
                &frame,
                &format!("\"durable\":{{\"aggregateID\":\"{session_id}\",\"seq\":2,\"version\":1}}"),
                "session.inbox.enqueued durable seq 2",
            );
            saw_enqueued = true;
        }
    }
    assert!(saw_enqueued, "durable inbox.enqueued event observed");

    // A second aggregate starts its own sequence at 1.
    let second_id = create_session(port);
    let mut frame = conn.read_frame(Duration::from_secs(5));
    while !(frame.contains("\"type\":\"session.created\"") && frame.contains(&second_id)) {
        frame = conn.read_frame(Duration::from_secs(5));
    }
    assert_contains(
        &frame,
        &format!("\"durable\":{{\"aggregateID\":\"{second_id}\",\"seq\":1,\"version\":1}}"),
        "second session aggregate seq starts at 1",
    );

    // `/log` uses the same per-aggregate sequence; `after` is exclusive.
    let log_resp = http_request(port, "GET", &format!("/api/experimental/session/{session_id}/log"), None);
    assert_eq!(log_resp.status, 200, "log body: {}", log_resp.body);
    let log = log_resp.body;
    for (seq, ty) in [(1, "session.created"), (2, "session.inbox.enqueued")] {
        assert_contains(&log, &format!("event: {ty}\n"), "log event type");
        assert_contains(
            &log,
            &format!("\"durable\":{{\"aggregateID\":\"{session_id}\",\"seq\":{seq},\"version\":1}}"),
            "log durable seq matches live",
        );
    }
    assert_contains(&log, "event: log.synced\n", "log synced marker");
    assert_contains(
        &log,
        &format!("\"aggregateID\":\"{session_id}\",\"seq\":2,\"type\":\"log.synced\"}}"),
        "log.synced seq",
    );

    let filtered_resp = http_request(port, "GET", &format!("/api/experimental/session/{session_id}/log?after=1"), None);
    assert_eq!(filtered_resp.status, 200, "filtered log body: {}", filtered_resp.body);
    let filtered = filtered_resp.body;
    assert!(!filtered.contains("event: session.created\n"), "after=1 excludes seq 1: {filtered}");
    assert_contains(&filtered, "event: session.inbox.enqueued\n", "after=1 keeps seq 2");
}

/// Upstream `event-feed.test.ts`: one publish reaches every subscriber.
/// (Encode-once counting is internal; see ignored counterpart.)
#[test]
fn event_sse_delivers_to_multiple_subscribers() {
    let server = start_server();
    let mut first = connect_sse(server.port, "/api/event");
    let mut second = connect_sse(server.port, "/api/event");
    let session_id = create_session(server.port);

    let mut frame_a = first.read_frame(Duration::from_secs(5));
    while !frame_a.contains("session.created") {
        frame_a = first.read_frame(Duration::from_secs(5));
    }
    let mut frame_b = second.read_frame(Duration::from_secs(5));
    while !frame_b.contains("session.created") {
        frame_b = second.read_frame(Duration::from_secs(5));
    }
    for frame in [&frame_a, &frame_b] {
        assert_contains(frame, "\"type\":\"session.created\"", "both subscribers get session.created");
        assert_eq!(field_str(frame, "\"sessionID\":\""), session_id);
    }
}

/// Upstream `voice.test.ts` envelope: `GET .../voice/models` -> 200 with
/// a `data` wrapper. Exact catalog shape is Class B (stubbed upstream).
#[test]
fn voice_models_envelope_200() {
    let server = start_server();
    let resp = http_request(server.port, "GET", "/api/experimental/voice/models", None);
    assert_eq!(resp.status, 200, "voice models body: {}", resp.body);
    let ct = resp.header("content-type").unwrap_or("");
    assert!(ct.contains("application/json"), "voice models content-type JSON, got {ct:?}");
    assert_contains(&resp.body, "\"data\"", "voice models data wrapper");
}

/// ACTIVE Round 5. Upstream `GET /api/experimental/flag`
/// (`experimental.flag.get`, openapi.json): 200 `{location, data}` where
/// `data` is an object (`additionalProperties: {type: boolean}` — a
/// flag-name -> bool record). No `docs/r5-flag-notes.md` exists, so the
/// spec shape is the contract. Current Rust stub (`routes_misc.rs`
/// `list_flags_out`) returns `data: {}`, which satisfies "data is an
/// object"; assert the object opener, not the empty literal, so future
/// populated flags stay green.
#[test]
fn flag_get_envelope_data_object_200() {
    let server = start_server();
    let resp = http_request(server.port, "GET", "/api/experimental/flag", None);
    assert_eq!(resp.status, 200, "flag body: {}", resp.body);
    let ct = resp.header("content-type").unwrap_or("");
    assert!(ct.contains("application/json"), "flag content-type JSON, got {ct:?}");
    assert_contains(&resp.body, "\"location\":{", "flag location envelope");
    assert_contains(&resp.body, "\"data\":{", "flag data is an object");
    assert!(!resp.body.contains("\"data\":null"), "flag data must not be null: {}", resp.body);
    assert!(!resp.body.contains("\"data\":["), "flag data must not be an array: {}", resp.body);
}

/// ACTIVE Round 5. Upstream `GET /api/experimental/usage/limits` with no
/// signed-in OpenCode Go workspace -> 200 `{location, data: null}`
/// (openapi.json description; `docs/r3-usage-notes.md`). `start_server`
/// strips `OPENCODE_API_KEY` and the `OPENCODE_GO_API_KEY` fallback
/// (`GoProvider::from_env`) from the child env, so this is deterministic
/// regardless of the parent test process env — strict `data:null`, not
/// the tolerant shape-only check in `official_providers.rs`.
#[test]
fn usage_limits_no_key_data_null_200() {
    let server = start_server();
    let resp = http_request(server.port, "GET", "/api/experimental/usage/limits", None);
    assert_eq!(resp.status, 200, "usage limits body: {}", resp.body);
    let ct = resp.header("content-type").unwrap_or("");
    assert!(ct.contains("application/json"), "usage limits content-type JSON, got {ct:?}");
    assert_contains(&resp.body, "\"location\":{", "usage limits location envelope");
    assert_contains(&resp.body, "\"data\":null", "usage limits no-key data is null");
}

// ================= Round 6 ACTIVE space (expected red) =================
//
// Spec shapes (docs/spec/openapi.json, docs/r5-space-notes.md §2): no
// location/data wrapper on this surface — write req
// `{changes:[{space,key,value}]}`, sync req `{spaces:[{space,cursor?}]}`,
// responses bare `{spaces:[{space,revision,cursor}]}` / `{pages:[Space.Page]}`,
// subscribe is POST 204 attaching spaces to an open `/api/event` SSE stream,
// reset is POST 204 replacing only the epoch. Envelope (`{pages}` vs a
// located `{data:{pages}}` wrapper) is deliberately not pinned; payload
// fields are. Expected red until main wiring lands the SpaceStore writes/
// sync (subagent 5) + SpaceBus/SSE attach (subagent 15): today write/sync
// routes are absent (404) and reset/subscribe are no-op stubs.

/// ACTIVE Round 6 (expected red until SpaceStore wiring). Spec write:
/// `{changes:[{space,key,value}]}` -> 200 `{spaces:[{space,revision,cursor}]}`
/// with `revision`/`cursor` = the space head after the write (first set
/// takes revision 1).
#[test]
fn space_write_returns_space_revision_cursor_200() {
    let server = start_server();
    let resp = post_json(
        server.port,
        "/api/experimental/space/write",
        r#"{"changes":[{"space":"s1","key":"a","value":"1"}]}"#,
    );
    assert_eq!(resp.status, 200, "space write body: {}", resp.body);
    assert_contains(&resp.body, "\"space\":\"s1\"", "space write space");
    assert_contains(&resp.body, "\"revision\":1", "space write revision after first set");
    let cursor = field_str(&resp.body, "\"cursor\":\"");
    assert!(!cursor.is_empty(), "space write cursor non-empty");
}

/// ACTIVE Round 6 (expected red until SpaceStore wiring). Spec sync:
/// `{spaces:[{space}]}` (no cursor) -> `{pages:[...]}` holding a snapshot
/// page carrying the written entry `a=1` and its cursor.
#[test]
fn space_sync_returns_snapshot_page_with_entry_and_cursor() {
    let server = start_server();
    let write = post_json(
        server.port,
        "/api/experimental/space/write",
        r#"{"changes":[{"space":"s1","key":"a","value":"1"}]}"#,
    );
    assert_eq!(write.status, 200, "space write setup body: {}", write.body);

    let resp = post_json(server.port, "/api/experimental/space/sync", r#"{"spaces":[{"space":"s1"}]}"#);
    assert_eq!(resp.status, 200, "space sync body: {}", resp.body);
    assert_contains(&resp.body, "\"pages\":[", "space sync pages array");
    assert_contains(&resp.body, "\"type\":\"snapshot\"", "space sync snapshot page (no cursor)");
    assert_contains(&resp.body, "\"space\":\"s1\"", "space sync page space");
    assert_contains(&resp.body, "\"revision\":1", "space sync page revision");
    assert_contains(&resp.body, "\"key\":\"a\"", "space sync entry key");
    assert_contains(&resp.body, "\"value\":\"1\"", "space sync entry value");
    let cursor = field_str(&resp.body, "\"cursor\":\"");
    assert!(!cursor.is_empty(), "space sync page cursor non-empty");
}

/// ACTIVE Round 6 (expected red until SpaceStore wiring; write/sync setup
/// gate this). Per spec, `experimental.space.subscribe` is itself POST 204
/// attaching spaces to an open `GET /api/event` stream — the SSE surface
/// is that stream. Per the Round 6 brief this slice pins only that
/// stream: status 200 + `text/event-stream` via the raw `connect_sse`
/// helper, with frame assertions intentionally skipped.
#[test]
fn space_subscribe_sse_stream_200_text_event_stream() {
    let server = start_server();
    let write = post_json(
        server.port,
        "/api/experimental/space/write",
        r#"{"changes":[{"space":"s1","key":"a","value":"1"}]}"#,
    );
    assert_eq!(write.status, 200, "space write setup body: {}", write.body);
    let sync = post_json(server.port, "/api/experimental/space/sync", r#"{"spaces":[{"space":"s1"}]}"#);
    assert_eq!(sync.status, 200, "space sync setup body: {}", sync.body);
    let cursor = field_str(&sync.body, "\"cursor\":\"");
    assert!(!cursor.is_empty(), "space sync setup cursor non-empty");

    let conn = connect_sse(server.port, "/api/event");
    assert_eq!(conn.status, 200, "space subscribe SSE stream status");
    let ct = conn.header("content-type").unwrap_or("");
    assert!(
        ct.contains("text/event-stream"),
        "space subscribe SSE content-type text/event-stream, got {ct:?}"
    );
}

/// ACTIVE Round 6 (expected red until SpaceStore wiring; reset stub alone
/// already returns 204 today). Spec reset: POST no body -> 204, replaces
/// only the epoch (data/revisions survive). Afterwards sync with the old
/// (wrong-epoch) cursor returns a snapshot page under a new epoch — sync
/// never returns a `resync` page; `experimental.space.resync` is the
/// subscribe catch-up SSE event for the same unusable-cursor case. A
/// never-written space syncs as an empty snapshot (`entries:[]`, rev 0).
#[test]
fn space_reset_then_sync_old_cursor_snapshot_and_empty_space_snapshot() {
    let server = start_server();
    let write = post_json(
        server.port,
        "/api/experimental/space/write",
        r#"{"changes":[{"space":"s1","key":"a","value":"1"}]}"#,
    );
    assert_eq!(write.status, 200, "space write setup body: {}", write.body);

    let before = post_json(server.port, "/api/experimental/space/sync", r#"{"spaces":[{"space":"s1"}]}"#);
    assert_eq!(before.status, 200, "space sync before reset body: {}", before.body);
    let old_epoch = field_str(&before.body, "\"epoch\":\"");
    let old_cursor = field_str(&before.body, "\"cursor\":\"");
    assert!(!old_epoch.is_empty(), "pre-reset snapshot epoch non-empty");
    assert!(!old_cursor.is_empty(), "pre-reset snapshot cursor non-empty");

    let reset = http_request(server.port, "POST", "/api/experimental/space/reset", None);
    assert_eq!(reset.status, 204, "space reset body: {}", reset.body);

    let after_body = format!(r#"{{"spaces":[{{"space":"s1","cursor":"{old_cursor}"}}]}}"#);
    let after = post_json(server.port, "/api/experimental/space/sync", &after_body);
    assert_eq!(after.status, 200, "space sync after reset body: {}", after.body);
    assert_contains(&after.body, "\"type\":\"snapshot\"", "post-reset old-cursor sync is a snapshot");
    let new_epoch = field_str(&after.body, "\"epoch\":\"");
    assert_ne!(new_epoch, old_epoch, "reset replaces the epoch");
    assert_contains(
        &after.body,
        "\"key\":\"a\"",
        "post-reset snapshot keeps written key (data survives reset)",
    );
    assert_contains(&after.body, "\"value\":\"1\"", "post-reset snapshot keeps written value");
    let new_cursor = field_str(&after.body, "\"cursor\":\"");
    assert!(!new_cursor.is_empty(), "post-reset snapshot cursor non-empty");
    assert_ne!(new_cursor, old_cursor, "post-reset cursor differs from pre-reset cursor");

    let empty = post_json(server.port, "/api/experimental/space/sync", r#"{"spaces":[{"space":"s-empty"}]}"#);
    assert_eq!(empty.status, 200, "space empty sync body: {}", empty.body);
    assert_contains(&empty.body, "\"type\":\"snapshot\"", "empty space sync is a snapshot");
    assert_contains(&empty.body, "\"entries\":[]", "empty space snapshot has no entries");
    assert_contains(&empty.body, "\"revision\":0", "empty space snapshot revision 0");
    let empty_cursor = field_str(&empty.body, "\"cursor\":\"");
    assert!(!empty_cursor.is_empty(), "empty space snapshot cursor non-empty");
}

/// ACTIVE Round 7 (expected red until main wires subscribe -> the
/// per-stream EventBus/SpaceBus registry). Full flow: open
/// `GET /api/event`, capture `data.stream` from the `server.connected`
/// seed frame, `POST /api/experimental/space/subscribe`
/// `{stream, spaces:[{space:"s1",cursor:""}]}` -> 204, write a change
/// to `s1`, then read SSE frames until a space frame for `s1` carrying
/// the written key arrives (3s deadline, tolerant match: type contains
/// `"space"`), then unsubscribe -> 204.
///
/// Sequential single-threaded by design: the write happens via a plain
/// POST *between* frame reads, before any post-subscribe frame read —
/// the broadcast/per-stream queue buffers the live frame server-side
/// (and the socket buffers it client-side), so no concurrent reader is
/// needed. The written-key requirement keeps a preceding `resync`
/// frame (empty cursor is unusable -> catch-up resync for `s1`,
/// enqueued at subscribe time, no key) from satisfying the wait.
#[test]
fn space_subscribe_streams_live_write_to_subscribed_sse_stream() {
    let server = start_server();
    let mut conn = connect_sse(server.port, "/api/event");
    assert_eq!(conn.status, 200, "space subscribe SSE stream status");

    // Seed frame(s): capture `data.stream` from `server.connected`.
    let seed_deadline = Instant::now() + Duration::from_secs(3);
    let stream_id = loop {
        let remaining = seed_deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "timed out waiting for server.connected seed frame");
        let frame = conn
            .try_read_frame(remaining)
            .unwrap_or_else(|| panic!("timed out waiting for server.connected seed frame"));
        if frame.contains("\"server.connected\"") {
            break field_str(&frame, "\"stream\":\"");
        }
    };
    assert!(!stream_id.is_empty(), "seed data.stream non-empty");

    let sub_body = format!(r#"{{"stream":"{stream_id}","spaces":[{{"space":"s1","cursor":""}}]}}"#);
    let sub = post_json(server.port, "/api/experimental/space/subscribe", &sub_body);
    assert_eq!(sub.status, 204, "space subscribe body: {}", sub.body);

    // Write BEFORE reading any post-subscribe frames (buffers hold it).
    let write = post_json(
        server.port,
        "/api/experimental/space/write",
        r#"{"changes":[{"space":"s1","key":"a","value":"1"}]}"#,
    );
    assert_eq!(write.status, 200, "space write body: {}", write.body);

    // Read until an updated-ish space frame for s1 (3s total deadline).
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut seen = String::new();
    let live = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            panic!("timed out (3s) waiting for space updated frame for s1; frames seen: {seen}");
        }
        match conn.try_read_frame(remaining) {
            Some(frame) => {
                seen.push_str(&frame);
                seen.push('\n');
                // Tolerant type match (`contains "space"`); key check
                // skips a cursor-"" resync frame for s1, which has no key.
                if frame.contains("space") && frame.contains("\"space\":\"s1\"") && frame.contains("\"key\":\"a\"") {
                    break frame;
                }
            }
            None => {}
        }
    };
    assert_contains(&live, "space", "live frame type mentions space");
    assert_contains(&live, "\"value\":\"1\"", "live frame carries written value");

    // Unsubscribe with the spec shape (`spaces: Space.Name[]`).
    let unsub_body = format!(r#"{{"stream":"{stream_id}","spaces":["s1"]}}"#);
    let unsub = post_json(server.port, "/api/experimental/space/unsubscribe", &unsub_body);
    assert_eq!(unsub.status, 204, "space unsubscribe body: {}", unsub.body);
}

/// ACTIVE Round 7 (expected red until main wires subscribe -> the
/// per-stream registry; the unknown-stream refusal itself may already
/// land with the store). Spec (r5 §2.2): subscribe naming a stream id
/// that was never opened -> 400
/// `{_tag:"InvalidRequestError", kind:"stream_not_found", field:"stream"}`.
#[test]
fn space_subscribe_unknown_stream_400_stream_not_found() {
    let server = start_server();
    let resp = post_json(
        server.port,
        "/api/experimental/space/subscribe",
        r#"{"stream":"unknown-stream-id","spaces":[{"space":"s1","cursor":""}]}"#,
    );
    assert_eq!(resp.status, 400, "space subscribe unknown stream body: {}", resp.body);
    assert_contains(&resp.body, "\"_tag\":\"InvalidRequestError\"", "unknown stream error tag");
    assert_contains(&resp.body, "\"kind\":\"stream_not_found\"", "unknown stream kind");
    assert_contains(&resp.body, "\"field\":\"stream\"", "unknown stream field");
}

// ================= Round 8 ACTIVE space sync delta =================
//
// Wire shape pinned from `SpacePage::to_value` (`src/space.rs`):
// snapshot `{type:"snapshot",space,epoch,revision,entries:[{key,value}],cursor,next?}`
// (no `deleted` key), delta `{type:"delta",space,epoch,revision,
// entries:[{key,value}],cursor,deleted:[key...],next?}`. The HTTP
// sync route wraps pages as `{pages:[<page>]}` (`sync_spaces`).

/// ACTIVE Round 8. Write a=1,b=2 -> snapshot sync (no cursor) yields
/// cursor c1 at revision 2; then write a=9 and delete b (wire delete
/// is `value:null`, see `routes_misc.rs` `space_write`) -> sync with
/// c1 yields a delta page carrying the updated entry a=9 in
/// `entries` and the tombstoned key in `deleted` (`"deleted":["b"]`),
/// at revision 4 (each set/delete of a live key takes a revision).
#[test]
fn space_sync_delta_after_update_and_delete_contains_entry_and_deleted_key() {
    let server = start_server();
    let write = post_json(
        server.port,
        "/api/experimental/space/write",
        r#"{"changes":[{"space":"s1","key":"a","value":"1"},{"space":"s1","key":"b","value":"2"}]}"#,
    );
    assert_eq!(write.status, 200, "space write a=1,b=2 body: {}", write.body);

    let snap = post_json(server.port, "/api/experimental/space/sync", r#"{"spaces":[{"space":"s1"}]}"#);
    assert_eq!(snap.status, 200, "space snapshot sync body: {}", snap.body);
    assert_contains(&snap.body, "\"type\":\"snapshot\"", "initial sync is a snapshot");
    assert_contains(&snap.body, "\"revision\":2", "initial snapshot revision after a=1,b=2");
    assert_contains(&snap.body, "\"key\":\"a\"", "initial snapshot entry a");
    assert_contains(&snap.body, "\"value\":\"1\"", "initial snapshot entry a value");
    assert_contains(&snap.body, "\"key\":\"b\"", "initial snapshot entry b");
    assert_contains(&snap.body, "\"value\":\"2\"", "initial snapshot entry b value");
    let c1 = field_str(&snap.body, "\"cursor\":\"");
    assert!(!c1.is_empty(), "initial snapshot cursor c1 non-empty");

    let write2 = post_json(
        server.port,
        "/api/experimental/space/write",
        r#"{"changes":[{"space":"s1","key":"a","value":"9"},{"space":"s1","key":"b","value":null}]}"#,
    );
    assert_eq!(write2.status, 200, "space write a=9,delete b body: {}", write2.body);
    assert_contains(&write2.body, "\"revision\":4", "write a=9,delete b lands at revision 4");

    let delta_body = format!(r#"{{"spaces":[{{"space":"s1","cursor":"{c1}"}}]}}"#);
    let delta = post_json(server.port, "/api/experimental/space/sync", &delta_body);
    assert_eq!(delta.status, 200, "space delta sync body: {}", delta.body);
    assert_contains(&delta.body, "\"pages\":[", "delta sync pages array");
    assert_contains(&delta.body, "\"type\":\"delta\"", "sync with c1 after writes is a delta page");
    assert_contains(&delta.body, "\"space\":\"s1\"", "delta page space");
    assert_contains(&delta.body, "\"revision\":4", "delta page revision");
    // Spec delta shape: live sets under `entries`, tombstones under
    // `deleted` as bare key strings (not entries with null values).
    assert_contains(
        &delta.body,
        "\"entries\":[{\"key\":\"a\",\"value\":\"9\"}]",
        "delta entries carry a=9 only",
    );
    assert_contains(&delta.body, "\"deleted\":[\"b\"]", "delta deleted carries key b");
    assert!(
        !delta.body.contains("\"value\":\"2\""),
        "delta must not replay stale b=2: {}",
        delta.body
    );
    let c2 = field_str(&delta.body, "\"cursor\":\"");
    assert!(!c2.is_empty(), "delta page cursor non-empty");
    assert_ne!(c2, c1, "delta cursor advances past c1");
}

/// ACTIVE Round 8. Sync with a garbage cursor (`"x.y"`: not an emitted
/// `{epoch}.{rev}` cursor) must not error — per `build_page` in
/// `src/space.rs` an unparseable cursor falls back to a snapshot.
/// Tolerant by design: pin status 200 + snapshot type + the written
/// entry, not epoch/cursor spelling.
#[test]
fn space_sync_garbage_cursor_returns_snapshot_200_not_error() {
    let server = start_server();
    let write = post_json(
        server.port,
        "/api/experimental/space/write",
        r#"{"changes":[{"space":"s1","key":"a","value":"1"}]}"#,
    );
    assert_eq!(write.status, 200, "space write setup body: {}", write.body);

    let resp = post_json(
        server.port,
        "/api/experimental/space/sync",
        r#"{"spaces":[{"space":"s1","cursor":"x.y"}]}"#,
    );
    assert_eq!(
        resp.status, 200,
        "garbage-cursor sync must be 200, not an error; body: {}",
        resp.body
    );
    assert_contains(
        &resp.body,
        "\"type\":\"snapshot\"",
        "garbage-cursor sync falls back to a snapshot page",
    );
    assert_contains(&resp.body, "\"space\":\"s1\"", "garbage-cursor snapshot space");
    assert_contains(&resp.body, "\"revision\":1", "garbage-cursor snapshot revision");
    assert_contains(&resp.body, "\"key\":\"a\"", "garbage-cursor snapshot entry key");
    assert_contains(&resp.body, "\"value\":\"1\"", "garbage-cursor snapshot entry value");
    let cursor = field_str(&resp.body, "\"cursor\":\"");
    assert!(!cursor.is_empty(), "garbage-cursor snapshot cursor non-empty");
    assert_ne!(cursor, "x.y", "garbage-cursor snapshot issues a fresh cursor");
}

/// ACTIVE Round 8. Syncing a space that was never written is not an
/// error: 200 with an empty snapshot page (`entries:[]`) at
/// revision 0 and a non-empty cursor. (`build_page` treats a missing
/// space state as an empty state with head 0.)
#[test]
fn space_sync_unknown_space_returns_empty_snapshot_revision_0() {
    let server = start_server();
    let resp = post_json(
        server.port,
        "/api/experimental/space/sync",
        r#"{"spaces":[{"space":"never-written"}]}"#,
    );
    assert_eq!(resp.status, 200, "unknown-space sync body: {}", resp.body);
    assert_contains(&resp.body, "\"pages\":[", "unknown-space sync pages array");
    assert_contains(&resp.body, "\"type\":\"snapshot\"", "unknown space syncs as a snapshot");
    assert_contains(&resp.body, "\"space\":\"never-written\"", "unknown-space snapshot space");
    assert_contains(&resp.body, "\"revision\":0", "unknown-space snapshot revision 0");
    assert_contains(&resp.body, "\"entries\":[]", "unknown-space snapshot has no entries");
    let cursor = field_str(&resp.body, "\"cursor\":\"");
    assert!(!cursor.is_empty(), "unknown-space snapshot cursor non-empty");
}

// ================= Round 9 ACTIVE media/blob (expected red) ==========
//
// Current handlers (read before writing): `blob_create`
// (`src/routes_misc.rs`) checks `sessionID` when present, stores the
// raw body in-memory, and returns `{"data": info}` (no location
// wrapper) with `id` = `blob_...`; its mime sniffing ignores the
// request content-type, so content-type is not pinned below.
// `media_get` is an unconditional 404 today (blob store not keyed by
// content hash), and `session_prompt` (`src/main.rs`) enqueues only
// `{"text": ...}` — prompt `files` are ignored. Tests 2/3 are
// therefore expected red until subagents 2/3 land the DB-backed
// blob/media store and prompt file attachments; test 1 pins the
// blob round-trip shape the DB-backed rewrite must preserve.

/// sha256(`"hello"`) — media hash for the seeded `"hello"` bytes.
const HELLO_SHA256: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

/// Blob-only seed that is never prompt-referenced (Round 15): media GET
/// by its hash must 404 as unreferenced. sha256 of the raw bytes
/// (probe-verified: becomes servable only once a prompt references it).
const UNREF_MEDIA: &str = "unref-content-xyz";
const UNREF_SHA256: &str = "7633f7267143cc1e926f63848ecccbbac10f4c69f06ec5c0ad2c873cbfcf6bed";

/// First run of exactly 64 hex digits (bounded by non-hex or edges).
fn find_hex64(body: &str) -> Option<String> {
    let bytes = body.as_bytes();
    if bytes.len() < 64 {
        return None;
    }
    for start in 0..=bytes.len() - 64 {
        if start > 0 && bytes[start - 1].is_ascii_hexdigit() {
            continue;
        }
        if start + 64 < bytes.len() && bytes[start + 64].is_ascii_hexdigit() {
            continue;
        }
        if bytes[start..start + 64].iter().all(|b| b.is_ascii_hexdigit()) {
            return Some(body[start..start + 64].to_string());
        }
    }
    None
}

/// Poll `GET /api/session/{id}/message` until the (stringified) body
/// contains a 64-hex substring or `timeout` elapses.
fn poll_messages_hex64(port: u16, session_id: &str, timeout: Duration) -> Option<String> {
    let deadline = Instant::now() + timeout;
    loop {
        let resp = http_request(port, "GET", &format!("/api/session/{session_id}/message"), None);
        if resp.status == 200 {
            if let Some(hash) = find_hex64(&resp.body) {
                return Some(hash);
            }
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn post_blob_raw(port: u16, session_id: &str, raw: &str, content_type: &str) -> Response {
    http_request_with_headers(
        port,
        "POST",
        &format!("/api/experimental/blob?sessionID={session_id}"),
        Some(raw),
        &[("Content-Type", content_type)],
    )
}

/// `GET /api/session/{id}/message` with caller headers (Round 15 media
/// capability reads). The list handler applies
/// `wants_media_refs(headers) && experimental_media_blob(dir)` as
/// `keep_refs` (`src/main.rs` session message list), so the
/// `X-OpenCode-Capabilities` header is the only per-request variable.
fn get_messages_with_headers(port: u16, session_id: &str, headers: &[(&str, &str)]) -> Response {
    http_request_with_headers(port, "GET", &format!("/api/session/{session_id}/message"), None, headers)
}

/// Poll the message list (with `headers`) until the body contains
/// `needle` or `timeout` elapses; returns the last response either way
/// (assertions on the returned body decide pass/fail). Prompt storage
/// is async (`run_prompt` spawn), so single-shot reads can race it.
fn poll_messages_until(port: u16, session_id: &str, headers: &[(&str, &str)], needle: &str, timeout: Duration) -> Response {
    let deadline = Instant::now() + timeout;
    loop {
        let resp = get_messages_with_headers(port, session_id, headers);
        if resp.body.contains(needle) || Instant::now() >= deadline {
            return resp;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Media GET for a hash that must read as missing (absent or stored
/// but unreferenced): 404 `FileNotFoundError` with path/message naming
/// the hash (same shape as `media_missing_blob_404_file_not_found`).
fn assert_media_not_found(port: u16, hash: &str) {
    let path = format!("/api/experimental/media/{hash}");
    let resp = http_request(port, "GET", &path, None);
    assert_eq!(resp.status, 404, "media not-found {hash} body: {}", resp.body);
    assert_contains(&resp.body, "\"_tag\":\"FileNotFoundError\"", "media not-found tag");
    assert_contains(&resp.body, &format!("\"path\":\"{path}\""), "media not-found path");
    assert_contains(
        &resp.body,
        &format!("\"message\":\"Media blob not found: {hash}\""),
        "media not-found message",
    );
}

/// Prompt with one inline `text/plain` file whose base64 data is
/// `"hello"` (`aGVsbG8=`).
fn post_prompt_hello_file(port: u16, session_id: &str) -> Response {
    post_json(
        port,
        &format!("/api/session/{session_id}/prompt"),
        r#"{"text":"look","files":[{"mime":"text/plain","data":"aGVsbG8="}]}"#,
    )
}

/// ACTIVE Round 9. Blob round-trip: POST raw `"hello-media"` with
/// `sessionID` of a created session -> 200 `{data:{id:"blob_..."}}`,
/// then GET `blob/{id}/content` -> 200 with the exact bytes.
#[test]
fn blob_create_hello_media_then_content_roundtrip_200() {
    let server = start_server();
    let session_id = create_session(server.port);

    let created = post_blob_raw(server.port, &session_id, "hello-media", "text/plain");
    assert_eq!(created.status, 200, "blob create body: {}", created.body);
    assert_contains(&created.body, "\"data\":{", "blob create data wrapper");
    let blob_id = field_str(&created.body, "\"id\":\"");
    assert!(blob_id.starts_with("blob_"), "blob id prefix blob_, got {blob_id}");
    assert_contains(
        &created.body,
        &format!("\"sessionID\":\"{session_id}\""),
        "blob create echoes sessionID",
    );

    let content = http_request(server.port, "GET", &format!("/api/experimental/blob/{blob_id}/content"), None);
    assert_eq!(content.status, 200, "blob content body: {}", content.body);
    assert_eq!(content.body, "hello-media", "blob content bytes round-trip");
}

/// ACTIVE Round 9 (expected red until prompt `files` attachments land
/// in `session_prompt`). Prompt `{text:"look", files:[{mime,data}]}`
/// with base64 `"hello"` -> 200; following via the messages list, the
/// user content (stringified) contains a 64-hex media hash. Tolerant
/// by design: any 64-hex substring qualifies, not a pinned hash.
/// Served with `experimental.media_blob:true` explicitly (upstream
/// `media.test.ts:70` fixture sets the flag on the same way): prompt
/// externalization is flag-gated, so an unset config-gated server
/// keeps the file inline and stores no referenced blob.
#[test]
fn prompt_files_attachment_stores_referenced_media_blob() {
    let server = start_server_with_config(Some(r#"{"experimental":{"media_blob":true}}"#));
    let session_id = create_session(server.port);

    let prompt = post_prompt_hello_file(server.port, &session_id);
    assert_eq!(prompt.status, 200, "prompt with files body: {}", prompt.body);

    // Prompt externalizes the attachment (sha256("hello")) and records a
    // ref, so the referenced-only media route serves it. Plain message
    // reads hydrate refs back to inline data (upstream media semantics),
    // so assert via the media route rather than a hash in the list wire.
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let mut last = http_request(server.port, "GET", &format!("/api/experimental/media/{HELLO_SHA256}"), None);
    while last.status != 200 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(200));
        last = http_request(server.port, "GET", &format!("/api/experimental/media/{HELLO_SHA256}"), None);
    }
    assert_eq!(last.status, 200, "media get for prompt attachment body: {}", last.body);
    assert_eq!(last.body, "hello", "media bytes for prompt attachment");
}

/// ACTIVE Round 9 (expected red until media reads the DB-backed blob
/// store). Seed `"hello"` via blob POST (content hash
/// sha256(`"hello"`)), prompt the same bytes as a file attachment as
/// an additional reference for referenced-only serving, then
/// GET `/api/experimental/media/{sha256}` -> 200 with body `"hello"`.
/// Flag explicitly on: the prompt reference that makes the seeded
/// blob referenced-only-servable only materializes when prompt
/// externalization is enabled for the session location.
#[test]
fn media_get_seeded_hello_blob_by_sha256_hash_200_hello() {
    let server = start_server_with_config(Some(r#"{"experimental":{"media_blob":true}}"#));
    let session_id = create_session(server.port);

    let created = post_blob_raw(server.port, &session_id, "hello", "text/plain");
    assert_eq!(created.status, 200, "blob seed body: {}", created.body);
    assert_contains(&created.body, "\"data\":{", "blob seed data wrapper");
    let blob_id = field_str(&created.body, "\"id\":\"");
    assert!(blob_id.starts_with("blob_"), "blob seed id prefix blob_, got {blob_id}");

    // Best-effort prompt reference (its status/hash are pinned by
    // `prompt_files_attachment_user_message_contains_media_hash_64hex`
    // above); the poll only waits for the reference to materialize —
    // the media GET below is the assertion.
    let _prompt = post_prompt_hello_file(server.port, &session_id);
    let _ = poll_messages_hex64(server.port, &session_id, Duration::from_secs(2));

    let resp = http_request(server.port, "GET", &format!("/api/experimental/media/{HELLO_SHA256}"), None);
    assert_eq!(resp.status, 200, "media get by sha256(hello) body: {}", resp.body);
    assert_eq!(resp.body, "hello", "media get bytes are the seeded hello");
}

// ================= Class B: pending (ignored) =================

/// Upstream `handlers/event.ts:18-24`: first frame is `server.connected`
/// with `data.stream`. Rust stream seeds nothing yet (main.rs wiring;
/// events.rs `connected_envelope` helper exists and is unit-tested).
#[test]
fn event_initial_server_connected_frame() {
    let server = start_server();
    let mut conn = connect_sse(server.port, "/api/event");
    let frame = conn.read_frame(Duration::from_secs(3));
    assert_contains(&frame, "\"type\":\"server.connected\"", "initial frame type");
    assert!(
        !field_str(&frame, "\"stream\":\"").is_empty(),
        "initial frame data.stream non-empty"
    );
}

/// Round 53: encode-once observability (`event-feed.test.ts:47-69`).
/// Rust `fanout_filtered` lazily encodes once per publish and shares the
/// `Arc<str>` frame; the env-gated `event_feed` seam exposes the count.
/// Two subscribers must receive byte-identical frames from one encode.
#[test]
fn event_encode_once_per_publish() {
    let server = start_server_with_env(&[("OPENCODE_RUST_TEST_SEAMS", "1")]);
    let mut first = connect_sse(server.port, "/api/event");
    let mut second = connect_sse(server.port, "/api/event");
    let _ = first.read_frame(Duration::from_secs(3));
    let _ = second.read_frame(Duration::from_secs(3));
    let reset = post_json(server.port, "/__rust_shim/event_feed", r#"{"op":"reset_stats"}"#);
    assert_eq!(reset.status, 200, "reset_stats body: {}", reset.body);

    let created = post_json(server.port, "/api/session", "{}");
    assert_eq!(created.status, 200, "create body: {}", created.body);
    let frame_a = first.read_frame(Duration::from_secs(3));
    let frame_b = second.read_frame(Duration::from_secs(3));
    assert_contains(&frame_a, "session.created", "first subscriber session.created");
    assert_eq!(frame_a, frame_b, "byte-identical shared frame from one encode");

    let count_resp = post_json(server.port, "/__rust_shim/event_feed", r#"{"op":"encode_count"}"#);
    assert_eq!(count_resp.status, 200, "encode_count body: {}", count_resp.body);
    let count_start = count_resp.body.find("\"count\":").expect("count field") + "\"count\":".len();
    let count: u64 = count_resp.body[count_start..]
        .trim_start()
        .trim_end_matches(['}', ' ', '\n'])
        .parse()
        .expect("count numeric");
    assert_eq!(count, 1, "exactly one lazy encode for two subscribers: {}", count_resp.body);
}

/// Upstream `event-feed.test.ts` filtered subscribers + `handlers/event.ts`
/// `ctx.query.types`: only requested types (plus initial frame) are sent
/// *on the main bus publish path* (`event-feed.ts:76`: `if (types &&
/// !types.has(event.type)) continue`). The `server.connected` seed is that
/// exempt initial frame, so consume it first; the main bus branch then
/// filters `session.created` for `?types=credential.switched`.
/// Per-stream *extension* frames are different by design: upstream
/// `EventFeed.Extension.send` reaches its stream "whatever its `types`"
/// (`event-feed.ts:31-33`, send at `:112-121` checks only that the
/// subscriber is still registered, never the filter), which is how
/// `experimental.space.*` catch-up frames reach a filtered stream that
/// subscribed to a space. In Rust that is the space-store `store_rx`
/// branch of `main.rs` `event_stream`, intentionally left unfiltered
/// (see `events::event_matches_filter` docs) — so this asserts the
/// bypass: the filtered stream receives `experimental.space.updated`
/// despite the filter, while still not receiving `session.created`.
#[test]
fn event_types_filter() {
    let server = start_server();
    let mut conn = connect_sse(server.port, "/api/event?types=credential.switched");
    let seed = conn.read_frame(Duration::from_secs(3));
    assert_contains(&seed, "\"type\":\"server.connected\"", "initial frame exempt from types filter");
    let stream_id = field_str(&seed, "\"stream\":\"");
    assert!(!stream_id.is_empty(), "seed data.stream non-empty");

    let _ = create_session(server.port);
    assert!(
        conn.try_read_frame(Duration::from_millis(600)).is_none(),
        "filtered subscriber must not receive session.created"
    );

    // Space branch: subscribe this filtered stream to s1, then write.
    let sub_body = format!(r#"{{"stream":"{stream_id}","spaces":[{{"space":"s1","cursor":""}}]}}"#);
    let sub = post_json(server.port, "/api/experimental/space/subscribe", &sub_body);
    assert_eq!(sub.status, 204, "space subscribe body: {}", sub.body);
    let write = post_json(
        server.port,
        "/api/experimental/space/write",
        r#"{"changes":[{"space":"s1","key":"a","value":"1"}]}"#,
    );
    assert_eq!(write.status, 200, "space write body: {}", write.body);

    // Extension (space catch-up) frames bypass the types filter upstream
    // (`event-feed.ts` Extension.send): expect resync then updated for s1
    // with the written key, and no session.created anywhere in the wait.
    let mut seen = String::new();
    let mut saw_space_updated = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && !saw_space_updated {
        match conn.try_read_frame(Duration::from_millis(200)) {
            Some(frame) => {
                if frame.contains("\"type\":\"experimental.space.updated\"")
                    && frame.contains("\"space\":\"s1\"")
                    && frame.contains("\"key\":\"a\"")
                {
                    saw_space_updated = true;
                }
                seen.push_str(&frame);
                seen.push('\n');
            }
            None => {}
        }
    }
    assert!(
        saw_space_updated,
        "types-filtered stream must still receive space extension frames (upstream Extension.send bypasses types); frames seen: {seen}"
    );
    assert!(
        !seen.contains("\"type\":\"session.created\""),
        "filtered subscriber must not receive session.created; frames seen: {seen}"
    );
    assert_contains(&seen, "\"value\":\"1\"", "space updated frame carries written value");
}

/// Upstream `event-feed.test.ts` "fails only the subscriber that
/// exceeds its lag capacity" (`SubscriberCapacity = 4096` in
/// `event-feed.ts`; Rust `events::SUBSCRIBER_CAPACITY` mirrors it and
/// `main.rs` `event_stream` maps a broadcast `Lagged` recv to `None`,
/// ending only that stream). Black-box trigger problem: a no-read
/// subscriber's server task drains its broadcast receiver into
/// kernel/hyper socket buffers, so plain `session.created` publishes
/// (few ms each, ~200-450 B/frame) reach the ring-overflow point only
/// after >20k publishes and then only if OS buffer autotuning cooperates
/// — not deterministic at reasonable cost. Stall the slow stream
/// first instead: space extension frames carry the written value
/// verbatim, so 8 writes of 1 MB (just under the 1 MiB space-write
/// cap) offer ~8 MB to a socket nobody reads; the SSE task blocks on
/// the socket write (send buffer + peer window + hyper channel fill,
/// observed ~4 MB on this host) and stops polling its broadcast
/// receiver. Then publishing 4300 `credential.switched` events
/// (>4096 capacity, while a reading fast subscriber on a thread keeps
/// up) must lag the slow receiver: when drained, its stream ends
/// (chunked terminator or EOF) without the post-overflow sentinel,
/// while the fast subscriber receives every event plus the sentinel.
///
/// ACTIVE Round 15 (flipped from `#[ignore]` after three local passes
/// against the built binary: 28.6s originally, then 44.3s + 43.3s on
/// 2026-12-12 under `nice` — the flood alone costs ~25s+ of sequential
/// posts, so allow >60s). Caveat stands: the trigger is not
/// portable-deterministic — plain `session.created` publishes are
/// drained into socket buffers (5,001 delivered intact in probing, no
/// lag), so the stall relies on OS send-buffer autotuning caps being
/// below the ~8 MB offered (4 MiB `tcp_wmem` max on the probe host)
/// plus a settle sleep for the SSE task to block. On a host with
/// larger `tcp_wmem` caps this may need the stall raised; a
/// buffer-independent trigger would be preferable upstream parity.
/// Round 19 cost cut: 20 MB + 5200 posts -> 8 MB + 4300 posts and a
/// 2s -> 1s settle; 3/3 passes at 31.1s/15.3s/13.0s vs the baseline's
/// 38.2s/41.0s/45.0s (same HEAD binary; 4300 still leaves a 204-event
/// margin past the 4096 ring because the stalled task consumes none).
#[test]
fn event_lag_overflow_fails_only_slow_subscriber() {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    fn count_occurrences(haystack: &[u8], needle: &[u8]) -> usize {
        if needle.is_empty() || haystack.len() < needle.len() {
            return 0;
        }
        haystack.windows(needle.len()).filter(|w| *w == needle).count()
    }

    let server = start_server();

    // Slow subscriber: seed, subscribe to s1, then never read again
    // until the drain at the end.
    let mut slow = connect_sse(server.port, "/api/event");
    let seed = slow.read_frame(Duration::from_secs(3));
    let slow_stream_id = field_str(&seed, "\"stream\":\"");
    let sub_body = format!(r#"{{"stream":"{slow_stream_id}","spaces":[{{"space":"s1","cursor":""}}]}}"#);
    let sub = post_json(server.port, "/api/experimental/space/subscribe", &sub_body);
    assert_eq!(sub.status, 204, "lag space subscribe body: {}", sub.body);

    // Stall: 8 MB of space extension frames into the unread socket.
    // The probe host caps `tcp_wmem` at 4 MiB, so 8 MB still exceeds
    // socket + hyper buffering (Round 19 cost cut; the previous 20 MB
    // was 5x the observed fill).
    let big_value = "x".repeat(1_000_000);
    for i in 0..8 {
        let body = format!(r#"{{"changes":[{{"space":"s1","key":"k{i}","value":"{big_value}"}}]}}"#);
        let resp = post_json(server.port, "/api/experimental/space/write", &body);
        assert_eq!(resp.status, 200, "lag stall space write {i} body: {}", resp.body);
    }
    // Let the SSE task copy into kernel/hyper buffers and block on write.
    std::thread::sleep(Duration::from_secs(1));

    // Fast subscriber: raw reader thread keeps its socket drained.
    let mut fast = connect_sse(server.port, "/api/event");
    let fast_seed = fast.read_frame(Duration::from_secs(3));
    assert_contains(&fast_seed, "\"type\":\"server.connected\"", "fast seed frame");
    let SseConn { stream: fast_stream, .. } = fast;
    let fast_bytes: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let sentinel_id: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let fast_stop = Arc::new(AtomicBool::new(false));
    let reader = {
        let fast_bytes = Arc::clone(&fast_bytes);
        let sentinel_id = Arc::clone(&sentinel_id);
        let fast_stop = Arc::clone(&fast_stop);
        std::thread::spawn(move || {
            let mut stream = fast_stream;
            let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
            let mut tail: Vec<u8> = Vec::new();
            let mut buf = [0u8; 65536];
            loop {
                if fast_stop.load(Ordering::Relaxed) {
                    break;
                }
                match stream.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let chunk = &buf[..n];
                        let mut combined = tail.clone();
                        combined.extend_from_slice(chunk);
                        fast_bytes.lock().unwrap().extend_from_slice(chunk);
                        let hit = sentinel_id
                            .lock()
                            .unwrap()
                            .as_ref()
                            .is_some_and(|id| count_occurrences(&combined, id.as_bytes()) > 0);
                        tail = combined[combined.len().saturating_sub(128)..].to_vec();
                        if hit {
                            break;
                        }
                    }
                    Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                    Err(_) => break,
                }
            }
        })
    };

    // Overflow the 4096 ring while slow is stalled on its socket write.
    // 4300 leaves a 204-event margin past `SUBSCRIBER_CAPACITY`; the
    // slow task consumed nothing after blocking on the stall frame.
    const FLOOD: usize = 4300;
    for i in 0..FLOOD {
        let resp = post_json(
            server.port,
            "/api/credential",
            r#"{"integrationID":"openai","value":"sk-test","activate":true}"#,
        );
        assert_eq!(resp.status, 200, "lag flood credential {i} body: {}", resp.body);
    }

    // Fast subscriber kept up with the whole flood.
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let got = count_occurrences(&fast_bytes.lock().unwrap(), b"credential.switched");
        if got >= FLOOD {
            break;
        }
        assert!(Instant::now() < deadline, "fast subscriber only got {got} of {FLOOD} flood events");
        std::thread::sleep(Duration::from_millis(100));
    }

    // Sentinel after the overflow: fast sees it, slow must not.
    let sentinel_resp = post_json(
        server.port,
        "/api/credential",
        r#"{"integrationID":"sentinel-lag","value":"sk-s","activate":true}"#,
    );
    assert_eq!(sentinel_resp.status, 200, "lag sentinel credential body: {}", sentinel_resp.body);
    let sentinel = field_str(&sentinel_resp.body, "\"id\":\"");
    *sentinel_id.lock().unwrap() = Some(sentinel.clone());
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if count_occurrences(&fast_bytes.lock().unwrap(), sentinel.as_bytes()) > 0 {
            break;
        }
        assert!(Instant::now() < deadline, "fast subscriber never got sentinel {sentinel}");
        std::thread::sleep(Duration::from_millis(100));
    }

    // Drain slow raw (its SseConn buffers hold only the seed): the
    // stream must end (chunked terminator seen, or TCP EOF) and the
    // sentinel must be absent from everything delivered.
    let _ = slow.stream.set_read_timeout(Some(Duration::from_millis(200)));
    let mut drained: Vec<u8> = Vec::new();
    let mut ended = false;
    let deadline = Instant::now() + Duration::from_secs(20);
    let terminator: &[u8] = b"\r\n0\r\n\r\n";
    let mut buf = [0u8; 65536];
    while Instant::now() < deadline && !ended {
        match slow.stream.read(&mut buf) {
            Ok(0) => ended = true,
            Ok(n) => {
                let start = drained.len().saturating_sub(terminator.len());
                drained.extend_from_slice(&buf[..n]);
                if drained[start..].windows(terminator.len()).any(|w| w == terminator) {
                    ended = true;
                }
            }
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(_) => ended = true,
        }
    }
    fast_stop.store(true, Ordering::Relaxed);
    let _ = reader.join();

    assert!(
        ended,
        "slow subscriber stream must end after lag overflow (terminator/EOF); drained {} bytes",
        drained.len()
    );
    assert!(
        count_occurrences(&drained, b"experimental.space.updated") > 0,
        "slow subscriber received the stall space frames before overflowing"
    );
    assert_eq!(
        count_occurrences(&drained, sentinel.as_bytes()),
        0,
        "slow (lagged) subscriber must not receive the post-overflow sentinel {sentinel}"
    );
}

/// Upstream `event-feed.test.ts` global credential events reach public
/// subscribers. Rust credential routes publish `credential.switched` on
/// the bus: `credential_create` with `activate:true` and
/// `credential_activate` (`routes_misc.rs`) both publish the envelope.
/// Spec `credential.switched` data requires `integrationID` +
/// `credentialID` (openapi.json). Loop past the `server.connected` seed
/// until the switched frame (or 3s deadline).
#[test]
fn event_global_credential_event_delivered() {
    let server = start_server();
    let mut conn = connect_sse(server.port, "/api/event");
    let resp = post_json(
        server.port,
        "/api/credential",
        r#"{"integrationID":"openai","value":"sk-test","activate":true}"#,
    );
    assert_eq!(resp.status, 200, "credential create body: {}", resp.body);
    let credential_id = field_str(&resp.body, "\"id\":\"");
    assert!(!credential_id.is_empty(), "credential create id non-empty");

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut seen = String::new();
    let frame = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out (3s) waiting for credential.switched; frames seen: {seen}"
        );
        match conn.try_read_frame(remaining) {
            Some(frame) => {
                seen.push_str(&frame);
                seen.push('\n');
                if frame.contains("credential.switched") {
                    break frame;
                }
            }
            None => {}
        }
    };
    assert_contains(
        &frame,
        "\"type\":\"credential.switched\"",
        "public subscriber gets credential.switched",
    );
    assert_contains(&frame, "\"integrationID\":\"openai\"", "credential.switched integrationID");
    assert_contains(
        &frame,
        &format!("\"credentialID\":\"{credential_id}\""),
        "credential.switched credentialID",
    );
}

/// Wire analogue ACTIVE. Upstream `event-feed.test.ts:162-174`:
/// `capacity: 1` injected via `EventFeed.make` options, ephemeral
/// `test.internal` events (`Bus.ephemeral`, `:11,20-25`) published
/// through stub source (`makeSource`, `:27-39`); `event-feed.ts:73`
/// drops non-`isOpenCodeEvent` before queue offer (`:66-90`), so two
/// internal publishes never fill the cap-1 queue and the following
/// public event is delivered intact. No Rust route publishes
/// ephemeral/internal events (the bus carries only public V2
/// envelopes), so the wire-available pre-offer exclusion is the
/// `?types=` subscriber filter — upstream's adjacent drop in the same
/// publish loop (`event-feed.ts:76` `continue` before offer; filter
/// set stored at subscribe, `:103`). Rust mirror: `main.rs`
/// `event_stream` discards non-matching bus `Value`s after broadcast
/// recv (`event_matches_filter`, no socket write), so the
/// per-connection task keeps polling the 4096 ring
/// (`events::SUBSCRIBER_CAPACITY`) while the client does not read.
/// Scaled trigger (probe-verified vs the existing binary, two passes
/// of 5200 sequential posts, ~50s each): a
/// `?types=credential.switched` subscriber that never reads during a
/// 5200-`session.created` flood (>4096) must still receive the next
/// `credential.switched` sentinel — twice, proving the stream stayed
/// open — with no `session.created` leaked. Caveat: sequential HTTP
/// posts bound the publish rate far below the discard loop (4096-ring
/// cushion), so determinism is rate-based, as in
/// `event_lag_overflow_fails_only_slow_subscriber`; this pins the
/// observable drop-before-capacity outcome for the filter exclusion,
/// not a pre-ring drop for concurrent bursts.
#[test]
fn event_internal_events_do_not_consume_capacity() {
    let server = start_server();
    let mut conn = connect_sse(server.port, "/api/event?types=credential.switched");
    let seed = conn.read_frame(Duration::from_secs(3));
    assert_contains(&seed, "\"type\":\"server.connected\"", "initial frame exempt from types filter");

    // Flood 5200 filtered-out publishes (> 4096 ring capacity) while
    // this subscriber never reads: dropped-before-delivery events must
    // not lag/disconnect it. No concurrent reader needed — the server
    // task discards filtered events without touching the socket.
    const FLOOD: usize = 5200;
    for _ in 0..FLOOD {
        let _ = create_session(server.port);
    }

    // Two sentinels: the first proves the post-flood matching event is
    // delivered, the second proves the stream stayed open.
    let mut seen = String::new();
    for integration_id in ["sentinel-capacity", "sentinel-capacity-2"] {
        let resp = post_json(
            server.port,
            "/api/credential",
            &format!(r#"{{"integrationID":"{integration_id}","value":"sk-s","activate":true}}"#),
        );
        assert_eq!(resp.status, 200, "capacity sentinel credential body: {}", resp.body);
        let credential_id = field_str(&resp.body, "\"id\":\"");
        assert!(!credential_id.is_empty(), "capacity sentinel credential id non-empty");

        let deadline = Instant::now() + Duration::from_secs(5);
        let frame = loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out (5s) waiting for {integration_id} sentinel; frames seen: {seen}"
            );
            match conn.try_read_frame(remaining) {
                Some(frame) => {
                    let hit = frame.contains("\"type\":\"credential.switched\"")
                        && frame.contains(&format!("\"credentialID\":\"{credential_id}\""));
                    seen.push_str(&frame);
                    seen.push('\n');
                    if hit {
                        break frame;
                    }
                }
                None => {}
            }
        };
        assert_contains(
            &frame,
            &format!("\"integrationID\":\"{integration_id}\""),
            "capacity sentinel integrationID",
        );
    }
    assert!(
        !seen.contains("\"type\":\"session.created\""),
        "filtered subscriber must not receive flooded session.created events; frames seen: {seen}"
    );
}

/// Round 53: encoding failure disconnects current subscribers and later
/// subscribers recover (`event-feed.test.ts:176-200`). The env-gated
/// `event_feed` seam arms a one-shot failure: the next matching publish
/// fails all current filtered subscribers (streams EOF) and is dropped;
/// a fresh subscriber then receives the next event normally.
#[test]
fn event_encoding_failure_disconnects_then_recovers() {
    let server = start_server_with_env(&[("OPENCODE_RUST_TEST_SEAMS", "1")]);
    let mut first = connect_sse(server.port, "/api/event");
    let mut second = connect_sse(server.port, "/api/event");
    let _ = first.read_frame(Duration::from_secs(3));
    let _ = second.read_frame(Duration::from_secs(3));

    let armed = post_json(server.port, "/__rust_shim/event_feed", r#"{"op":"arm_encoding_failure"}"#);
    assert_eq!(armed.status, 200, "arm body: {}", armed.body);
    let created = post_json(server.port, "/api/session", "{}");
    assert_eq!(created.status, 200, "trigger create body: {}", created.body);

    for (name, conn) in [("first", &mut first), ("second", &mut second)] {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            match conn.try_read_frame(Duration::from_millis(200)) {
                None => break,
                Some(frame) => {
                    assert!(
                        !frame.contains("session.created"),
                        "{name} subscriber must not receive the failed event: {frame}"
                    )
                }
            }
            assert!(Instant::now() < deadline, "{name} stream did not end after encoding failure");
        }
    }

    let mut recovered = connect_sse(server.port, "/api/event");
    let _ = recovered.read_frame(Duration::from_secs(3));
    let created2 = post_json(server.port, "/api/session", "{}");
    assert_eq!(created2.status, 200, "recovery create body: {}", created2.body);
    let frame = recovered.read_frame(Duration::from_secs(3));
    assert_contains(&frame, "session.created", "recovered subscriber receives next event");
}

/// Upstream `event-feed.test.ts` live test: each stream gets its own ID
/// (`data.stream` on the initial frame). Extension-failure isolation has
/// no black-box trigger and is covered by the todo tests above. ACTIVE:
/// `main.rs` `event_stream` seeds `server.connected` per connection with a
/// fresh `events::stream_id()` (verified against the binary).
#[test]
fn event_stream_ids_are_unique_per_connection() {
    let server = start_server();
    let mut first = connect_sse(server.port, "/api/event");
    let mut second = connect_sse(server.port, "/api/event");
    let frame_a = first.read_frame(Duration::from_secs(3));
    let frame_b = second.read_frame(Duration::from_secs(3));
    assert_contains(&frame_a, "\"type\":\"server.connected\"", "first stream initial frame type");
    assert_contains(&frame_b, "\"type\":\"server.connected\"", "second stream initial frame type");
    let stream_a = field_str(&frame_a, "\"stream\":\"");
    let stream_b = field_str(&frame_b, "\"stream\":\"");
    assert!(!stream_a.is_empty() && !stream_b.is_empty(), "stream IDs non-empty");
    assert_ne!(stream_a, stream_b, "each stream gets its own ID");
}

/// Round 48: Rust-owned `generate` / `schema-error` response shapes through
/// env-gated service override seams. Mirrors the shim setup for upstream
/// `generate.test.ts` (config model override) and `schema-error.test.ts`
/// (Generate response-encoding failure -> 500 UnknownError with `ref`,
/// request decode failure -> 400 InvalidRequestError kind Payload).
#[test]
fn generate_override_seams_encoding_failure_and_config_model() {
    let server = start_server_with_config_env(Some(r#"{"model":"base/default"}"#), &[("OPENCODE_RUST_TEST_SEAMS", "1")]);

    let seam = post_json(server.port, "/__rust_shim/generate_override", r#"{"mode":"encoding_failure"}"#);
    assert_eq!(seam.status, 204, "generate override seam body: {}", seam.body);
    let encoding = post_json(server.port, "/api/experimental/generate", r#"{"prompt":"hello"}"#);
    assert_eq!(encoding.status, 500, "encoding-failure status body: {}", encoding.body);
    assert_contains(&encoding.body, "\"_tag\":\"UnknownError\"", "encoding failure tag");
    assert_contains(
        &encoding.body,
        "Server failed to encode its response. Check server logs for details.",
        "encoding failure message",
    );
    assert_contains(&encoding.body, "\"ref\":\"err_", "encoding failure ref");
    let decoding = post_json(server.port, "/api/experimental/generate", r#"{"prompt":1}"#);
    assert_eq!(decoding.status, 400, "decoding status body: {}", decoding.body);
    assert_contains(&decoding.body, "\"_tag\":\"InvalidRequestError\"", "decoding error tag");
    assert_contains(&decoding.body, "\"kind\":\"Payload\"", "decoding error kind");

    let seam = post_json(server.port, "/__rust_shim/generate_override", r#"{"mode":"config_model"}"#);
    assert_eq!(seam.status, 204, "config-model seam body: {}", seam.body);
    for path in ["/api/experimental/generate/text", "/api/experimental/generate"] {
        let ok = post_json(server.port, path, r#"{"prompt":"hello"}"#);
        assert_eq!(ok.status, 200, "{path} body: {}", ok.body);
        assert_contains(&ok.body, "\"data\":{\"text\":", "{path} data.text envelope");
        assert_contains(&ok.body, r#"\"providerID\":\"base\""#, "{path} base providerID");
        assert_contains(&ok.body, r#"\"model\":\"default\""#, "{path} base model");
    }
}

/// Round 48: Rust-owned usage-limits wire shapes through the env-gated
/// `UsageLimits` override seam (`usage.test.ts` cases: limits object,
/// signed-out null, unavailable 503 ServiceUnavailableError).
#[test]
fn usage_override_seams_limits_null_and_unavailable() {
    let server = start_server_with_env(&[("OPENCODE_RUST_TEST_SEAMS", "1")]);
    let path = "/api/experimental/usage/limits";

    let seam = post_json(
        server.port,
        "/__rust_shim/usage_override",
        r#"{"mode":"limits","data":{"workspace":{"id":"wrk_anomaly","usageURL":"https://opencode.ai/console/wrk_anomaly/activity/overview"},"budgets":[]}}"#,
    );
    assert_eq!(seam.status, 204, "usage limits seam body: {}", seam.body);
    let limits = http_request(server.port, "GET", path, None);
    assert_eq!(limits.status, 200, "usage limits status body: {}", limits.body);
    assert_contains(&limits.body, "\"workspace\":{\"id\":\"wrk_anomaly\"", "usage limits workspace");
    assert_contains(&limits.body, "\"location\":{", "usage limits location envelope");

    let seam = post_json(server.port, "/__rust_shim/usage_override", r#"{"mode":"null"}"#);
    assert_eq!(seam.status, 204, "usage null seam body: {}", seam.body);
    let signed_out = http_request(server.port, "GET", path, None);
    assert_eq!(signed_out.status, 200, "usage null status body: {}", signed_out.body);
    assert_contains(&signed_out.body, "\"data\":null", "usage signed-out null");

    let seam = post_json(
        server.port,
        "/__rust_shim/usage_override",
        r#"{"mode":"unavailable","message":"OpenCode Console budgets are unavailable"}"#,
    );
    assert_eq!(seam.status, 204, "usage unavailable seam body: {}", seam.body);
    let unavailable = http_request(server.port, "GET", path, None);
    assert_eq!(unavailable.status, 503, "usage unavailable status body: {}", unavailable.body);
    assert_contains(&unavailable.body, "\"_tag\":\"ServiceUnavailableError\"", "usage unavailable tag");
    assert_contains(
        &unavailable.body,
        "\"message\":\"OpenCode Console budgets are unavailable\"",
        "usage unavailable message",
    );
    assert_contains(&unavailable.body, "\"service\":\"opencode\"", "usage unavailable service");
}

/// Round 48: Rust-owned fake-provider video lifecycle through the env-gated
/// `video_override` seam (`video-generate.test.ts`): create -> running,
/// first status read -> completed with blob, Range/ETag/304 content serving,
/// blob delete -> content + job both 404, unknown job 404. Restart reads are
/// covered by the upstream run + `video_job_record_roundtrip` storage test.
#[test]
fn video_override_seam_fake_provider_lifecycle() {
    let server = start_server_with_env(&[("OPENCODE_RUST_TEST_SEAMS", "1")]);
    let seam = post_json(
        server.port,
        "/__rust_shim/video_override",
        r#"{"mode":"fake_provider","bytesBase64":"MDEyMzQ1Njc4OWFiY2RlZmdoaWo=","mime":"video/mp4"}"#,
    );
    assert_eq!(seam.status, 204, "video override seam body: {}", seam.body);

    let started = post_json(
        server.port,
        "/api/experimental/generate/video",
        r#"{"model":{"providerID":"test","id":"video"},"prompt":"a cat"}"#,
    );
    assert_eq!(started.status, 200, "video start body: {}", started.body);
    let job_id = field_str(&started.body, "\"id\":\"");
    assert!(job_id.starts_with("video_"), "job id prefix: {job_id}");
    assert_contains(&started.body, "\"status\":\"running\"", "job starts running");

    let job_path = format!("/api/experimental/generate/video/{job_id}");
    let completed = http_request(server.port, "GET", &job_path, None);
    assert_eq!(completed.status, 200, "video completed body: {}", completed.body);
    assert_contains(&completed.body, "\"status\":\"completed\"", "job completed on first read");
    assert_contains(&completed.body, "\"mime\":\"video/mp4\"", "completed blob mime");
    let blob_id = field_str(&completed.body, "\"id\":\"blob_");
    let blob_id = format!("blob_{blob_id}");

    let content_path = format!("/api/experimental/blob/{blob_id}/content");
    let full = http_request(server.port, "GET", &content_path, None);
    assert_eq!(full.status, 200, "blob content body: {}", full.body);
    assert_eq!(full.body, "0123456789abcdefghij", "generated blob bytes round-trip");
    assert_eq!(full.header("etag").unwrap_or(""), format!("\"{blob_id}\""), "blob etag");

    let slice = http_request_with_headers(server.port, "GET", &content_path, None, &[("Range", "bytes=2-5")]);
    assert_eq!(slice.status, 206, "range slice status");
    assert_contains(slice.header("content-range").unwrap_or(""), "bytes 2-5/20", "range content-range");
    assert_eq!(slice.body, "2345", "range slice bytes");

    let cached = http_request_with_headers(
        server.port,
        "GET",
        &content_path,
        None,
        &[("If-None-Match", &format!("\"{blob_id}\""))],
    );
    assert_eq!(cached.status, 304, "if-none-match status");
    assert_eq!(cached.body, "", "if-none-match empty body");

    let deleted = http_request(server.port, "DELETE", &format!("/api/experimental/blob/{blob_id}"), None);
    assert_eq!(deleted.status, 204, "blob delete body: {}", deleted.body);

    let gone_content = http_request(server.port, "GET", &content_path, None);
    assert_eq!(gone_content.status, 404, "deleted blob content body: {}", gone_content.body);
    let gone_job = http_request(server.port, "GET", &job_path, None);
    assert_eq!(gone_job.status, 404, "deleted blob job body: {}", gone_job.body);

    let unknown = format!("video_{}{}", "0".repeat(12), "A".repeat(14));
    let missing = http_request(server.port, "GET", &format!("/api/experimental/generate/video/{unknown}"), None);
    assert_eq!(missing.status, 404, "unknown video job body: {}", missing.body);
}

/// Round 48: Rust-owned fake Voice service through the env-gated
/// `voice_override` seam (`voice.test.ts`): bare `{data}` models/session
/// shapes (no location sibling), webrtc/websocket probe hits, unavailable
/// error mapping, and `none` restoring the native located catalog.
#[test]
fn voice_override_seam_fake_service_bare_data() {
    let server = start_server_with_env(&[("OPENCODE_RUST_TEST_SEAMS", "1")]);
    let payload = r#"{"mode":"fake_service","models":{"models":[{"model":"fake-live","name":"Fake Live","engine":"openai-live","provider":"openai","transports":["webrtc"],"available":true}],"default":"fake-live"},"sessions":[{"model":"fake-live","transport":{"type":"webrtc","sdp":"v=0"},"outcome":{"ok":true,"transport":{"type":"webrtc","sdp":"answer:fake-live:v=0"}}},{"model":"fake-ws","transport":{"type":"websocket"},"outcome":{"ok":false,"tag":"Voice.UnavailableError","message":"OpenAI API key is required","service":"openai"}}]}"#;
    let seam = post_json(server.port, "/__rust_shim/voice_override", payload);
    assert_eq!(seam.status, 204, "voice override seam body: {}", seam.body);

    let models = http_request(server.port, "GET", "/api/experimental/voice/models", None);
    assert_eq!(models.status, 200, "voice models body: {}", models.body);
    assert_contains(&models.body, "\"model\":\"fake-live\"", "override catalog model");
    assert_contains(&models.body, "\"default\":\"fake-live\"", "override catalog default");
    assert!(
        !models.body.contains("\"location\""),
        "override models bare data, no location: {}",
        models.body
    );

    let session = post_json(
        server.port,
        "/api/experimental/voice/session",
        r#"{"model":"fake-live","transport":{"type":"webrtc","sdp":"v=0"}}"#,
    );
    assert_eq!(session.status, 200, "voice session body: {}", session.body);
    assert_contains(&session.body, "\"sdp\":\"answer:fake-live:v=0\"", "override session sdp");
    assert!(
        !session.body.contains("\"location\""),
        "override session bare data: {}",
        session.body
    );

    let unavailable = post_json(
        server.port,
        "/api/experimental/voice/session",
        r#"{"model":"fake-ws","transport":{"type":"websocket"}}"#,
    );
    assert_eq!(unavailable.status, 503, "voice unavailable body: {}", unavailable.body);
    assert_contains(&unavailable.body, "\"_tag\":\"ServiceUnavailableError\"", "unavailable tag");
    assert_contains(&unavailable.body, "\"service\":\"openai\"", "unavailable service");

    let seam = post_json(server.port, "/__rust_shim/voice_override", r#"{"mode":"none"}"#);
    assert_eq!(seam.status, 204, "voice clear seam body: {}", seam.body);
    let native = http_request(server.port, "GET", "/api/experimental/voice/models", None);
    assert_eq!(native.status, 200, "native voice models body: {}", native.body);
    assert_contains(&native.body, "\"model\":\"gpt-live-1.1\"", "native catalog restored");
    assert_contains(&native.body, "\"location\":{", "native located envelope restored");
}

/// Round 48: Rust-owned fake-execution turn recording through the
/// env-gated `session_diff_execution` seam (`session-diff.test.ts`):
/// canonical user+assistant rows inserted by Rust, turn-diff range
/// validation (`from` user -> 200 [], assistant -> 400 field:"from",
/// unknown -> 404), seam unknown-session 404 / malformed 400.
#[test]
fn session_diff_execution_seam_records_turn() {
    let server = start_server_with_env(&[("OPENCODE_RUST_TEST_SEAMS", "1")]);
    let session_id = create_session(server.port);
    let user_id = "msg_user_seam_1";
    let assistant_id = "msg_assistant_seam_1";

    let seam = post_json(
        server.port,
        "/__rust_shim/session_diff_execution",
        &format!(
            r#"{{"sessionID":"{session_id}","user":{{"id":"{user_id}","text":"prompt"}},"step":{{"assistantMessageID":"{assistant_id}","agent":"build","model":{{"id":"model","providerID":"provider"}},"started":0}}}}"#
        ),
    );
    assert_eq!(seam.status, 204, "session-diff seam body: {}", seam.body);

    let diff = http_request(
        server.port,
        "GET",
        &format!("/api/session/{session_id}/diff?from={user_id}&context=3"),
        None,
    );
    assert_eq!(diff.status, 200, "diff from user body: {}", diff.body);
    assert_contains(&diff.body, "\"data\":[]", "diff from user empty");

    let bad_from = http_request(
        server.port,
        "GET",
        &format!("/api/session/{session_id}/diff?from={assistant_id}"),
        None,
    );
    assert_eq!(bad_from.status, 400, "diff from assistant body: {}", bad_from.body);
    assert_contains(&bad_from.body, "\"_tag\":\"InvalidRequestError\"", "diff assistant tag");
    assert_contains(&bad_from.body, "\"field\":\"from\"", "diff assistant field");

    let missing_from = http_request(
        server.port,
        "GET",
        &format!("/api/session/{session_id}/diff?from=msg_missing_1"),
        None,
    );
    assert_eq!(missing_from.status, 404, "diff missing from body: {}", missing_from.body);
    assert_contains(&missing_from.body, "MessageNotFoundError", "diff missing tag");

    let missing_session = http_request(server.port, "GET", "/api/session/ses_missing_1/diff", None);
    assert_eq!(missing_session.status, 404, "diff missing session body: {}", missing_session.body);

    let unknown_seam = post_json(
        server.port,
        "/__rust_shim/session_diff_execution",
        &format!(r#"{{"sessionID":"ses_missing_1","user":{{"id":"{user_id}","text":"x"}},"step":null}}"#),
    );
    assert_eq!(unknown_seam.status, 404, "seam unknown session body: {}", unknown_seam.body);
    assert_contains(&unknown_seam.body, "SessionNotFoundError", "seam unknown session tag");

    let malformed = post_json(
        server.port,
        "/__rust_shim/session_diff_execution",
        r#"{"sessionID":"","user":{"id":""}}"#,
    );
    assert_eq!(malformed.status, 400, "seam malformed body: {}", malformed.body);
    assert_contains(&malformed.body, "InvalidRequestError", "seam malformed tag");
}

/// Round 48: Rust-owned RPC error mapping through the env-gated
/// `rpc_override` seam (`rpc-handler-errors.test.ts`): defect outcomes ->
/// exact 500 `RpcInternalError/rpc.internal` with no detail leak,
/// consume-once (next call falls to native `rpc.unavailable`), ok and
/// invalid-input outcome mappings, malformed seam -> 400.
#[test]
fn rpc_override_seam_defect_maps_to_internal_without_leak() {
    let server = start_server_with_env(&[("OPENCODE_RUST_TEST_SEAMS", "1")]);
    let dir = server.directory.display().to_string();
    let path = format!("/api/rpc/broken/handler?location[directory]={dir}");

    let seam = post_json(
        server.port,
        "/__rust_shim/rpc_override",
        r#"{"mode":"outcome","rpcID":"broken","method":"handler","outcome":{"kind":"defect","detail":"private handler detail"}}"#,
    );
    assert_eq!(seam.status, 204, "rpc defect seam body: {}", seam.body);
    let defect = post_json(server.port, &path, r#"{"input":"hello"}"#);
    assert_eq!(defect.status, 500, "rpc defect status body: {}", defect.body);
    assert_contains(&defect.body, "\"_tag\":\"RpcInternalError\"", "defect tag");
    assert_contains(&defect.body, "\"type\":\"rpc.internal\"", "defect type");
    assert_contains(&defect.body, "\"message\":\"RPC call failed\"", "defect message");
    assert!(!defect.body.contains("private"), "defect detail must not leak: {}", defect.body);

    // Consumed once: native dispatch now answers rpc.unavailable.
    let next = post_json(server.port, &path, r#"{"input":"hello"}"#);
    assert_eq!(next.status, 400, "rpc consumed status body: {}", next.body);
    assert_contains(&next.body, "rpc.unavailable", "unavailable type after consume");

    let seam = post_json(
        server.port,
        "/__rust_shim/rpc_override",
        r#"{"mode":"outcome","rpcID":"broken","method":"handler","outcome":{"kind":"ok","output":"done"}}"#,
    );
    assert_eq!(seam.status, 204, "rpc ok seam body: {}", seam.body);
    let ok = post_json(server.port, &path, r#"{"input":"hello"}"#);
    assert_eq!(ok.status, 200, "rpc ok status body: {}", ok.body);
    assert_contains(&ok.body, "\"output\":\"done\"", "ok output envelope");

    let seam = post_json(
        server.port,
        "/__rust_shim/rpc_override",
        r#"{"mode":"outcome","rpcID":"broken","method":"handler","outcome":{"kind":"invalid_input","message":"bad input"}}"#,
    );
    assert_eq!(seam.status, 204, "rpc invalid seam body: {}", seam.body);
    let invalid = post_json(server.port, &path, r#"{"input":1}"#);
    assert_eq!(invalid.status, 400, "rpc invalid status body: {}", invalid.body);
    assert_contains(&invalid.body, "rpc.invalid_input", "invalid input type");

    let malformed = post_json(server.port, "/__rust_shim/rpc_override", r#"{"mode":"outcome","rpcID":"broken"}"#);
    assert_eq!(malformed.status, 400, "rpc malformed seam body: {}", malformed.body);
}

/// Round 49: Rust-owned stored-state projection through the env-gated
/// `stored_state` seam (`flag-channel.test.ts`): dev-channel media_blob
/// admission stores the blob + upstream FileRef shape ({uri,mime,name,
/// source} — no stored `bytes`), readable via the seam.
#[test]
fn stored_state_seam_reports_blob_and_stored_files() {
    let server = start_server_with_env(&[("OPENCODE_RUST_TEST_SEAMS", "1")]);
    let session_id = create_session(server.port);
    let png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
    let png_hash = "431ced6916a2a21a156e38701afe55bbd7f88969fbbfc56d7fe099d47f265460";
    let prompt = post_json(
        server.port,
        &format!("/api/session/{session_id}/prompt"),
        &format!(
            r#"{{"text":"store image","files":[{{"data":"{png_b64}","mime":"image/png","name":"shot.png","source":{{"type":"inline"}}}}]}}"#
        ),
    );
    assert_eq!(prompt.status, 200, "prompt body: {}", prompt.body);

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut seam_body = String::new();
    loop {
        let seam = post_json(
            server.port,
            "/__rust_shim/stored_state",
            &format!(r#"{{"sessionIDs":["{session_id}"]}}"#),
        );
        assert_eq!(seam.status, 200, "stored_state seam body: {}", seam.body);
        seam_body = seam.body;
        if seam_body.contains(png_hash) && seam_body.contains("shot.png") {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "stored_state never reported blob+files: {seam_body}"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert_contains(&seam_body, &format!(r#""hash":"{png_hash}""#), "stored blob hash");
    assert_contains(&seam_body, &format!(r#""uri":"media:{png_hash}""#), "stored file media ref");
    assert_contains(&seam_body, "\"mime\":\"image/png\"", "stored file mime");
    assert_contains(&seam_body, "\"name\":\"shot.png\"", "stored file name");
    assert_contains(&seam_body, "\"source\":{\"type\":\"inline\"}", "stored file source");
    // Exact stored FileRef shape (upstream): no `bytes` key in `files[]`.
    assert_contains(
        &seam_body,
        &format!(r#""files":[{{"mime":"image/png","name":"shot.png","source":{{"type":"inline"}},"uri":"media:{png_hash}"}}]"#),
        "stored files exact shape without bytes",
    );
}

/// Round 49: Rust-owned session-instance seam state
/// (`session-instances.test.ts`): explicit session id honored on create,
/// seam-inserted permission exact-shape list + foreign 404 + reply 204,
/// execution turn visible in messages, command item visible in inbox.
#[test]
fn session_instance_override_seam_permission_execution_command() {
    let server = start_server_with_env(&[("OPENCODE_RUST_TEST_SEAMS", "1")]);

    let created = post_json(
        server.port,
        "/api/session",
        r#"{"id":"ses_instance_first","title":"instance_first"}"#,
    );
    assert_eq!(created.status, 200, "create with id body: {}", created.body);
    assert_contains(&created.body, "\"id\":\"ses_instance_first\"", "explicit session id honored");
    let other = post_json(server.port, "/api/session", r#"{"id":"ses_instance_second"}"#);
    assert_eq!(other.status, 200, "create second body: {}", other.body);

    let seam = post_json(
        server.port,
        "/__rust_shim/session_instance_override",
        r#"{"mode":"permission","permission":{"id":"per_instance_1","sessionID":"ses_instance_first","action":"instance-test","resources":["instance_first"],"message":"instance_first"}}"#,
    );
    assert_eq!(seam.status, 204, "permission seam body: {}", seam.body);
    let list = http_request(server.port, "GET", "/api/session/ses_instance_first/permission", None);
    assert_eq!(list.status, 200, "permission list body: {}", list.body);
    assert_contains(
        &list.body,
        r#"{"data":[{"action":"instance-test","id":"per_instance_1","message":"instance_first","resources":["instance_first"],"sessionID":"ses_instance_first"}]}"#,
        "permission exact-shape list",
    );
    let foreign = http_request(
        server.port,
        "GET",
        "/api/session/ses_instance_second/permission/per_instance_1",
        None,
    );
    assert_eq!(foreign.status, 404, "foreign permission body: {}", foreign.body);
    let reply = post_json(
        server.port,
        "/api/session/ses_instance_first/permission/per_instance_1/reply",
        r#"{"decision":"once"}"#,
    );
    assert_eq!(reply.status, 204, "permission reply body: {}", reply.body);
    let drained = http_request(server.port, "GET", "/api/session/ses_instance_first/permission", None);
    assert_contains(&drained.body, "\"data\":[]", "permission drained after reply");

    let seam = post_json(
        server.port,
        "/__rust_shim/session_instance_override",
        r#"{"mode":"execution","sessionID":"ses_instance_first","user":{"id":"msg_inst_user_1","text":"run"},"assistant":{"id":"msg_inst_asst_1","text":"done","tool":{"name":"instance_first","output":"ses_instance_first"}},"agent":"build","model":{"providerID":"test","id":"instance-model"}}"#,
    );
    assert_eq!(seam.status, 204, "execution seam body: {}", seam.body);
    let messages = http_request(server.port, "GET", "/api/session/ses_instance_first/message", None);
    assert_eq!(messages.status, 200, "messages body: {}", messages.body);
    assert_contains(&messages.body, "instance_first", "execution tool recorded");
    assert_contains(&messages.body, "\"type\":\"assistant\"", "execution assistant type");

    let seam = post_json(
        server.port,
        "/__rust_shim/session_instance_override",
        r#"{"mode":"command","sessionID":"ses_instance_first","text":"command instance_first [instance_first]"}"#,
    );
    assert_eq!(seam.status, 204, "command seam body: {}", seam.body);
    let inbox = http_request(server.port, "GET", "/api/session/ses_instance_first/inbox", None);
    assert_eq!(inbox.status, 200, "inbox body: {}", inbox.body);
    assert_contains(&inbox.body, "\"type\":\"user\"", "command inbox type");
    assert_contains(&inbox.body, "command instance_first [instance_first]", "command inbox text");

    let unknown = post_json(
        server.port,
        "/__rust_shim/session_instance_override",
        r#"{"mode":"permission","permission":{"id":"per_x","sessionID":"ses_missing_1","action":"a","resources":[]}}"#,
    );
    assert_eq!(unknown.status, 404, "unknown session seam body: {}", unknown.body);
    let malformed = post_json(
        server.port,
        "/__rust_shim/session_instance_override",
        r#"{"mode":"permission","permission":{"id":"per_x"}}"#,
    );
    assert_eq!(malformed.status, 400, "malformed seam body: {}", malformed.body);
}

/// Round 50: Rust-owned `Status.make()` state machines through the
/// env-gated `service_status` seam (`service-status.test.ts` cases):
/// starting->ready, fail stickiness from starting only, begin_stopping
/// idempotent; unknown id 404, bad initial/missing id 400.
#[test]
fn service_status_seam_state_machine_cases() {
    let server = start_server_with_env(&[("OPENCODE_RUST_TEST_SEAMS", "1")]);
    let call = |body: &str| post_json(server.port, "/__rust_shim/service_status", body);

    let made = call(r#"{"id":"ss_case_1","op":"make"}"#);
    assert_eq!(made.status, 200, "make body: {}", made.body);
    assert_contains(&made.body, "\"type\":\"starting\"", "initial starting");
    let ready = call(r#"{"id":"ss_case_1","op":"ready"}"#);
    assert_contains(&ready.body, "\"type\":\"ready\"", "starting->ready");
    let fail_after_ready = call(r#"{"id":"ss_case_1","op":"fail"}"#);
    assert_contains(&fail_after_ready.body, "\"type\":\"ready\"", "fail is noop after ready");

    let made = call(r#"{"id":"ss_case_2","op":"make","initial":"starting"}"#);
    assert_contains(&made.body, "\"type\":\"starting\"", "case2 starting");
    let failed = call(r#"{"id":"ss_case_2","op":"fail"}"#);
    assert_contains(&failed.body, "\"type\":\"failed\"", "starting->failed");
    let ready_noop = call(r#"{"id":"ss_case_2","op":"ready"}"#);
    assert_contains(&ready_noop.body, "\"type\":\"failed\"", "ready noop after fail");
    let fail_noop = call(r#"{"id":"ss_case_2","op":"fail"}"#);
    assert_contains(&fail_noop.body, "\"type\":\"failed\"", "fail noop after fail");

    let made = call(r#"{"id":"ss_case_3","op":"make"}"#);
    assert_contains(&made.body, "\"type\":\"starting\"", "case3 starting");
    let stopping = call(r#"{"id":"ss_case_3","op":"begin_stopping"}"#);
    assert_contains(&stopping.body, "\"type\":\"stopping\"", "begin_stopping");
    let stopping_again = call(r#"{"id":"ss_case_3","op":"begin_stopping"}"#);
    assert_contains(&stopping_again.body, "\"type\":\"stopping\"", "begin_stopping idempotent");
    let current = call(r#"{"id":"ss_case_3","op":"current"}"#);
    assert_contains(&current.body, "\"type\":\"stopping\"", "current stopping");

    let unknown = call(r#"{"id":"ss_missing","op":"current"}"#);
    assert_eq!(unknown.status, 404, "unknown id body: {}", unknown.body);
    let bad_initial = call(r#"{"id":"ss_case_4","op":"make","initial":"stopped"}"#);
    assert_eq!(bad_initial.status, 400, "bad initial body: {}", bad_initial.body);
    let missing_id = call(r#"{"op":"make"}"#);
    assert_eq!(missing_id.status, 400, "missing id body: {}", missing_id.body);
    let bad_op = call(r#"{"id":"ss_case_1","op":"explode"}"#);
    assert_eq!(bad_op.status, 400, "bad op body: {}", bad_op.body);
}

/// Round 50: Rust-owned handler error shapes through the env-gated
/// `handler_policy` seam (`handler-policy.test.ts`): missing-session body
/// exact; message-decode ref minted by Rust, identical in the outer field
/// and the UnknownError body, message exact.
#[test]
fn handler_policy_seam_error_shapes() {
    let server = start_server_with_env(&[("OPENCODE_RUST_TEST_SEAMS", "1")]);

    let missing = post_json(
        server.port,
        "/__rust_shim/handler_policy",
        r#"{"mode":"missing_session","sessionID":"ses_missing_1"}"#,
    );
    assert_eq!(missing.status, 200, "missing session seam body: {}", missing.body);
    assert_contains(&missing.body, "\"_tag\":\"SessionNotFoundError\"", "missing session tag");
    assert_contains(&missing.body, "\"sessionID\":\"ses_missing_1\"", "missing session id");
    assert_contains(&missing.body, "Session not found: ses_missing_1", "missing session message");

    let decode = post_json(
        server.port,
        "/__rust_shim/handler_policy",
        r#"{"mode":"message_decode","sessionID":"ses_1","messageID":"msg_1"}"#,
    );
    assert_eq!(decode.status, 200, "message decode seam body: {}", decode.body);
    assert_contains(&decode.body, "\"_tag\":\"UnknownError\"", "decode tag");
    assert_contains(
        &decode.body,
        "Unexpected server error. Check server logs for details.",
        "decode message",
    );
    let reference = field_str(&decode.body, "\"ref\":\"");
    assert!(reference.starts_with("err_"), "decode ref prefix: {reference}");
    let hex = &reference["err_".len()..];
    assert_eq!(hex.len(), 8, "decode ref hex length: {reference}");
    assert!(
        hex.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
        "decode ref lowercase hex: {reference}"
    );
    assert_eq!(
        decode.body.matches(&format!("\"ref\":\"{reference}\"")).count(),
        2,
        "outer ref and body ref identical: {}",
        decode.body
    );

    let malformed = post_json(
        server.port,
        "/__rust_shim/handler_policy",
        r#"{"mode":"message_decode","sessionID":"ses_1"}"#,
    );
    assert_eq!(malformed.status, 400, "malformed seam body: {}", malformed.body);
}

/// Round 51: Rust-owned W3C traceparent continuation decisions through
/// the env-gated `request_tracing` seam (`request-tracing.test.ts`):
/// valid header continues (ids echoed), absent/invalid/zero fresh,
/// malformed mode 400.
#[test]
fn request_tracing_seam_verify_cases() {
    let server = start_server_with_env(&[("OPENCODE_RUST_TEST_SEAMS", "1")]);
    let call = |body: &str| post_json(server.port, "/__rust_shim/request_tracing", body);

    let continued = call(
        r#"{"mode":"verify","traceparent":"00-11111111111111111111111111111111-2222222222222222-01","spanTraceId":"11111111111111111111111111111111","spanParentSpanId":"2222222222222222"}"#,
    );
    assert_eq!(continued.status, 200, "continued body: {}", continued.body);
    assert_contains(&continued.body, "\"continued\":true", "valid header continues");
    assert_contains(
        &continued.body,
        "\"expectedTraceId\":\"11111111111111111111111111111111\"",
        "expected trace id",
    );
    assert_contains(
        &continued.body,
        "\"expectedParentSpanId\":\"2222222222222222\"",
        "expected parent span id",
    );

    let fresh = call(r#"{"mode":"verify","traceparent":null,"spanTraceId":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","spanParentSpanId":null}"#);
    assert_contains(&fresh.body, "\"continued\":false", "absent header is fresh");
    assert_contains(&fresh.body, "\"expectedTraceId\":null", "fresh expected nulls");

    let zero = call(
        r#"{"mode":"verify","traceparent":"00-00000000000000000000000000000000-2222222222222222-01","spanTraceId":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","spanParentSpanId":null}"#,
    );
    assert_contains(&zero.body, "\"continued\":false", "all-zero trace id is fresh");

    let garbage = call(
        r#"{"mode":"verify","traceparent":"not-a-traceparent","spanTraceId":"cccccccccccccccccccccccccccccccc","spanParentSpanId":null}"#,
    );
    assert_contains(&garbage.body, "\"continued\":false", "garbage header is fresh");

    let bad_mode = call(r#"{"mode":"nope","spanTraceId":"x"}"#);
    assert_eq!(bad_mode.status, 400, "bad mode body: {}", bad_mode.body);
}

/// ACTIVE Round 13. Real-server `session.log` wire slice (upstream
/// `handlers/session.ts:671-678`): unknown session -> 404
/// `SessionNotFoundError` JSON pre-stream; created session -> 200
/// `text/event-stream` stored frames (`event: session.created` from
/// the `Db` events table via `Engine::session_log` in
/// `routes_misc.rs::session_log`) terminated by `event: log.synced`.
/// The mid-stream `Stream.die` failure frame is fake-app-only (see
/// ignored test below).
#[test]
fn session_log_streams_stored_session_created_then_log_synced() {
    let server = start_server();

    let missing = http_request(server.port, "GET", "/api/experimental/session/ses_test/log", None);
    assert_eq!(missing.status, 404, "session log unknown session body: {}", missing.body);
    assert_contains(&missing.body, "\"_tag\":\"SessionNotFoundError\"", "unknown session log error tag");
    assert_contains(&missing.body, "\"sessionID\":\"ses_test\"", "unknown session log sessionID");

    let session_id = create_session(server.port);
    let resp = http_request(server.port, "GET", &format!("/api/experimental/session/{session_id}/log"), None);
    assert_eq!(resp.status, 200, "session log body: {}", resp.body);
    let ct = resp.header("content-type").unwrap_or("");
    assert!(
        ct.contains("text/event-stream"),
        "session log content-type text/event-stream, got {ct:?}"
    );
    assert_contains(&resp.body, "event: session.created\n", "stored session.created frame");
    assert_contains(&resp.body, &format!("\"sessionID\":\"{session_id}\""), "stored frame sessionID");
    assert_contains(&resp.body, "event: log.synced\n", "log.synced terminator frame");
    assert_contains(&resp.body, "\"type\":\"log.synced\"", "log.synced data type");
    assert_contains(&resp.body, &format!("\"aggregateID\":\"{session_id}\""), "log.synced aggregateID");
    let created_pos = resp.body.find("event: session.created").expect("session.created frame present");
    let synced_pos = resp.body.find("event: log.synced").expect("log.synced frame present");
    assert!(created_pos < synced_pos, "session.created precedes log.synced: {}", resp.body);
    assert!(
        !resp.body.contains("effect/http-api/stream/failure"),
        "success log has no failure frame: {}",
        resp.body
    );
}

/// Round 53: reserved SSE failure event on the real `session.log` route
/// (`sse-failure.test.ts:42-49` wire leg). Upstream builds a fake app
/// whose handler dies mid-stream; the Rust equivalent is the env-gated
/// `session_log_failure` seam arming a one-shot failure: the next log
/// read for that session emits stored frames then
/// `event: effect/http-api/stream/failure` with the exact captured
/// Cause-JSON payload, instead of `log.synced`. Divergence documented:
/// the armed session must exist (upstream fake skips the real route's
/// pre-stream 404), and payload bytes were captured from the upstream
/// fake app (see docs/r53-event-feed-seams.md).
#[test]
fn session_log_failure_uses_reserved_failure_event() {
    let server = start_server_with_env(&[("OPENCODE_RUST_TEST_SEAMS", "1")]);
    let created = post_json(server.port, "/api/session", "{}");
    assert_eq!(created.status, 200, "create body: {}", created.body);
    let session_id = field_str(&created.body, "\"id\":\"");

    let armed = post_json(
        server.port,
        "/__rust_shim/session_log_failure",
        &format!(r#"{{"sessionID":"{session_id}","message":"log reader failed"}}"#),
    );
    assert_eq!(armed.status, 200, "arm body: {}", armed.body);

    let log = http_request(server.port, "GET", &format!("/api/experimental/session/{session_id}/log"), None);
    assert_eq!(log.status, 200, "armed log status body: {}", log.body);
    let ct = log.header("content-type").unwrap_or("");
    assert!(ct.contains("text/event-stream"), "log content-type text/event-stream, got {ct:?}");
    let joined = &log.body;
    assert_contains(joined, "event: effect/http-api/stream/failure", "reserved SSE failure event");
    assert_contains(
        joined,
        r#"data: [{"_tag":"Die","defect":{"name":"Error","message":"log reader failed"}}]"#,
        "failure payload exact Cause shape",
    );
    assert!(
        !joined.contains("event: log.synced"),
        "armed log must not terminate with log.synced: {joined}"
    );

    // One-shot: the next read is the success body again.
    let plain = http_request(server.port, "GET", &format!("/api/experimental/session/{session_id}/log"), None);
    assert_eq!(plain.status, 200, "disarmed log status body: {}", plain.body);
    assert_contains(&plain.body, "event: log.synced", "disarmed log terminates with log.synced");
}

/// Upstream `sse-failure.test.ts:51-71`: a client reading the session log
/// stream receives the already-emitted events first, then the server's
/// mid-stream failure as the reserved `effect/http-api/stream/failure`
/// SSE event carrying the `Die` Cause with the original defect message, and
/// the stream terminates without a `log.synced` frame. The Rust harness has
/// no generated Effect client, so this asserts the same client-visible wire
/// contract by parsing SSE frames from the real server's one-shot failure
/// seam; the subsequent clean read still ends in `log.synced`.
#[test]
fn session_log_failure_propagates_to_client() {
    let server = start_server_with_env(&[("OPENCODE_RUST_TEST_SEAMS", "1")]);
    let created = post_json(server.port, "/api/session", "{}");
    assert_eq!(created.status, 200, "create body: {}", created.body);
    let session_id = field_str(&created.body, "\"id\":\"");

    let armed = post_json(
        server.port,
        "/__rust_shim/session_log_failure",
        &format!(r#"{{"sessionID":"{session_id}","message":"log reader failed"}}"#),
    );
    assert_eq!(armed.status, 200, "arm body: {}", armed.body);

    let log = http_request(server.port, "GET", &format!("/api/experimental/session/{session_id}/log"), None);
    assert_eq!(log.status, 200, "armed log status body: {}", log.body);
    assert!(
        log.header("content-type").unwrap_or("").contains("text/event-stream"),
        "armed log content-type"
    );

    let mut saw_event = false;
    let mut failure_payload: Option<serde_json::Value> = None;
    for frame in log.body.split("\n\n").filter(|frame| !frame.trim().is_empty()) {
        let event = frame
            .lines()
            .find_map(|line| line.strip_prefix("event:").map(str::trim))
            .unwrap_or("");
        if event == "log.synced" {
            panic!("armed log must not emit log.synced: {}", log.body);
        }
        if event != "effect/http-api/stream/failure" {
            saw_event = true;
            continue;
        }
        let data = frame
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(str::trim)
            .collect::<Vec<_>>()
            .join("\n");
        let payload: serde_json::Value = serde_json::from_str(&data).expect("failure event data JSON");
        failure_payload = Some(payload);
    }
    assert!(saw_event, "client receives earlier streamed events before failure: {}", log.body);
    let payload = failure_payload.unwrap_or_else(|| panic!("reserved failure event missing: {}", log.body));
    let cause = payload
        .as_array()
        .and_then(|items| items.first())
        .unwrap_or_else(|| panic!("failure cause shape: {payload}"));
    assert_eq!(cause["_tag"], "Die", "client observes Die cause: {payload}");
    assert_eq!(
        cause["defect"]["message"], "log reader failed",
        "client observes the server's defect message: {payload}"
    );

    let plain = http_request(server.port, "GET", &format!("/api/experimental/session/{session_id}/log"), None);
    assert_eq!(plain.status, 200, "clean log status body: {}", plain.body);
    assert_contains(&plain.body, "event: log.synced", "clean log delivers log.synced");
    assert!(
        !plain.body.contains("effect/http-api/stream/failure"),
        "clean log has no failure frame: {}",
        plain.body
    );
}

/// One-shot in-test fake HTTP server (Round 21, for the flipped
/// generate-text and voice-webrtc tests below): binds its port at
/// construction (so the URL can go into the server env) but only
/// starts accepting when `start` is called *after* the server spawn —
/// spawning the accept thread before `start_server_with_env` would
/// burn its deadline while the server spawn queues behind other parallel tests. Once started it accepts up
/// to `served` requests (60s deadline so a wedged run cannot hang the
/// suite), captures each raw request, and answers requests whose
/// first line starts with `expected` with 200 `content_type` + `body`;
/// anything else gets a 404. Mirrors the `FakeVideoServer` pattern.
struct FakeHttpServer {
    base_url: String,
    requests: std::sync::Arc<Mutex<Vec<String>>>,
    listener: Option<TcpListener>,
    expected: String,
    content_type: String,
    body: Vec<u8>,
    served: usize,
}

impl FakeHttpServer {
    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap_or_else(|err| err.into_inner()).clone()
    }

    fn start(&mut self) {
        let listener = self.listener.take().expect("fake http server already started");
        let captured = std::sync::Arc::clone(&self.requests);
        let expected = self.expected.clone();
        let content_type = self.content_type.clone();
        let body = self.body.clone();
        let served = self.served;
        std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(60);
            let mut done = 0;
            while done < served && Instant::now() < deadline {
                let (mut stream, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(_) => return,
                };
                let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                let mut request = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    if let Some((header_end, sep_len)) = find_header_end(&request) {
                        let head = String::from_utf8_lossy(&request[..header_end]).into_owned();
                        let len: usize = header_value(&head, "content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
                        if request.len() >= header_end + sep_len + len {
                            break;
                        }
                    }
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(read) => request.extend_from_slice(&chunk[..read]),
                    }
                }
                let text = String::from_utf8_lossy(&request).into_owned();
                let first = text.lines().next().unwrap_or("").to_owned();
                captured.lock().unwrap_or_else(|err| err.into_inner()).push(text);
                let (status_line, ctype, payload) = if first.starts_with(expected.as_str()) {
                    ("HTTP/1.1 200 OK", content_type.as_str(), body.as_slice())
                } else {
                    ("HTTP/1.1 404 Not Found", "text/plain", b"not found".as_slice())
                };
                let response = format!(
                    "{status_line}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.write_all(payload);
                let _ = stream.flush();
                done += 1;
            }
        });
    }
}

fn spawn_fake_http_server(expected: &str, content_type: &str, body: Vec<u8>, served: usize) -> FakeHttpServer {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake http server");
    listener.set_nonblocking(true).expect("nonblocking fake http server");
    let port = listener.local_addr().expect("fake http server addr").port();
    FakeHttpServer {
        base_url: format!("http://127.0.0.1:{port}"),
        requests: std::sync::Arc::new(Mutex::new(Vec::new())),
        listener: Some(listener),
        expected: expected.to_owned(),
        content_type: content_type.to_owned(),
        body,
        served,
    }
}

/// ACTIVE Round 21 (flipped hermetic from the Round-13 live
/// `#[ignore]`; recipe in `docs/r21-live-map.md` §1). Upstream
/// `generate.test.ts` text shape: 200 `{data:{text}}` from a provider
/// call (`generate_text_handler` -> `run_text_generation` ->
/// `providers::generate_text`). Explicit model ref pins the OpenRouter
/// free model `meta/muse-ember-1.1:free` (fallback catalog,
/// `providerID:"openrouter"`, chat-completions dispatch), so the child
/// is spawned env-only via `start_server_with_env` with a dummy
/// `OPENROUTER_API_KEY` and `OPENROUTER_BASE_URL` pointing at the
/// in-test fake SSE server above — no parent-env read, no live key.
/// The fake serves `POST /chat/completions` SSE delta chunks ending in
/// a `finish_reason:"stop"` chunk and `[DONE]` (shape from the
/// `openrouter.rs` unit tests). This proves the real
/// `OpenRouterProvider` SSE parse + handler `{data:{text}}` envelope,
/// not live OpenRouter billing/model reality (manual smoke only).
/// Client read timeout 35s covers the handler's 30s provider deadline.
/// Assertions are the original live-test assertions, verbatim.
#[test]
fn generate_text_returns_data_text_envelope() {
    let sse = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"Hello \"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"world\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    let mut mock = spawn_fake_http_server("POST /chat/completions", "text/event-stream", sse.as_bytes().to_vec(), 1);
    let server = start_server_with_env(&[("OPENROUTER_BASE_URL", mock.base_url.as_str()), ("OPENROUTER_API_KEY", "test-key")]);
    mock.start();
    let resp = post_json_timeout(
        server.port,
        "/api/experimental/generate/text",
        r#"{"model":{"providerID":"openrouter","id":"meta/muse-ember-1.1:free"},"prompt":"Say hello in one short sentence."}"#,
        Duration::from_secs(35),
    );
    assert_eq!(resp.status, 200, "generate/text body: {}", resp.body);
    assert_contains(&resp.body, "\"data\":{\"text\":\"", "generate/text data.text envelope");
    let text = field_str(&resp.body, "\"text\":\"");
    assert!(!text.trim().is_empty(), "generated text non-empty: {}", resp.body);
}

/// ACTIVE Round 3 (expected red until routes_misc lands; see
/// docs/r3-generate-notes.md G1). Upstream real path
/// (`packages/core/src/generate.ts` runText + `handlers/generate.ts`
/// mapping): no model and no provider key ->
/// `Generate.UnavailableError` -> 503 `ServiceUnavailableError` `_tag`.
/// Harness strips provider keys and uses an empty temp config dir.
#[test]
fn generate_text_no_model_no_key_503_service_unavailable() {
    let server = start_server();
    let resp = post_json(server.port, "/api/experimental/generate/text", r#"{"prompt":"hello"}"#);
    assert_eq!(resp.status, 503, "generate/text no-key body: {}", resp.body);
    assert_contains(&resp.body, "\"_tag\":\"ServiceUnavailableError\"", "no-key error tag");
}

/// ACTIVE Round 3 (expected red until routes_misc lands; notes G2).
/// Upstream `generate.test.ts` L102-109: unknown image/decision models
/// -> 404 `{_tag: "ModelNotFoundError"}` (protocol errors.ts
/// httpApiStatus 404; fields/message from core `missing()`).
#[test]
fn generate_unknown_image_and_decisions_models_404() {
    let server = start_server();
    let cases: [(&str, &str); 2] = [
        (
            "/api/experimental/generate/image",
            r#"{"model":{"providerID":"nowhere","id":"nothing"},"prompt":"a red square"}"#,
        ),
        (
            "/api/experimental/generate/decisions",
            r#"{"model":{"providerID":"nowhere","id":"nothing"},"input":[{"type":"text","text":"I was charged twice."}],"questions":[{"type":"predicate","name":"refund","instructions":"Is this a refund request?"}]}"#,
        ),
    ];
    for (path, body) in cases {
        let resp = post_json(server.port, path, body);
        assert_eq!(resp.status, 404, "{path} body: {}", resp.body);
        assert_contains(&resp.body, "\"_tag\":\"ModelNotFoundError\"", "unknown model tag");
        assert_contains(&resp.body, "\"providerID\":\"nowhere\"", "unknown model providerID");
        assert_contains(&resp.body, "\"modelID\":\"nothing\"", "unknown model modelID");
        assert_contains(
            &resp.body,
            "\"message\":\"Model not found: nowhere/nothing\"",
            "unknown model message",
        );
    }
}

/// ACTIVE Round 3 (derived slice; notes G2). Same catalog-miss path as
/// the upstream image/decisions case, via core `missing()` for text
/// (generate.ts L149) and video (L266): text, its legacy alias, and
/// video.create with an explicit unknown model -> 404 ModelNotFoundError.
#[test]
fn generate_unknown_text_and_video_models_404() {
    let server = start_server();
    let cases: [(&str, &str); 3] = [
        (
            "/api/experimental/generate/text",
            r#"{"model":{"providerID":"nowhere","id":"nothing"},"prompt":"hello"}"#,
        ),
        (
            "/api/experimental/generate",
            r#"{"model":{"providerID":"nowhere","id":"nothing"},"prompt":"hello"}"#,
        ),
        (
            "/api/experimental/generate/video",
            r#"{"model":{"providerID":"nowhere","id":"nothing"},"prompt":"a cat"}"#,
        ),
    ];
    for (path, body) in cases {
        let resp = post_json(server.port, path, body);
        assert_eq!(resp.status, 404, "{path} body: {}", resp.body);
        assert_contains(&resp.body, "\"_tag\":\"ModelNotFoundError\"", "unknown model tag");
        assert_contains(&resp.body, "\"providerID\":\"nowhere\"", "unknown model providerID");
        assert_contains(&resp.body, "\"modelID\":\"nothing\"", "unknown model modelID");
        assert_contains(
            &resp.body,
            "\"message\":\"Model not found: nowhere/nothing\"",
            "unknown model message",
        );
    }
}

/// ACTIVE Round 5 (dedicated legacy-alias slice). The legacy
/// `POST /api/experimental/generate` already appears as a case in
/// `generate_unknown_text_and_video_models_404` above; this pins it
/// standalone (distinct model ids) because the alias is registered
/// separately (`routes_misc.rs` -> `generate_text_handler`, same as
/// `/generate/text`) and must not silently lose its 404 path if that
/// loop case is ever trimmed. Explicit unknown model ->
/// 404 `ModelNotFoundError` before any provider call.
#[test]
fn generate_legacy_alias_unknown_model_404() {
    let server = start_server();
    let resp = post_json(
        server.port,
        "/api/experimental/generate",
        r#"{"model":{"providerID":"legacy-nowhere","id":"legacy-nothing"},"prompt":"hello"}"#,
    );
    assert_eq!(resp.status, 404, "legacy generate body: {}", resp.body);
    assert_contains(&resp.body, "\"_tag\":\"ModelNotFoundError\"", "legacy generate unknown model tag");
    assert_contains(&resp.body, "\"providerID\":\"legacy-nowhere\"", "legacy generate providerID");
    assert_contains(&resp.body, "\"modelID\":\"legacy-nothing\"", "legacy generate modelID");
    assert_contains(
        &resp.body,
        "\"message\":\"Model not found: legacy-nowhere/legacy-nothing\"",
        "legacy generate unknown model message",
    );
}

/// ACTIVE Round 3 (expected red until routes_misc lands; notes G4).
/// Upstream `generate.test.ts` L110-112 + `handlers/generate.ts`
/// L46-51: duplicate decision question names -> 400
/// `InvalidRequestError{field:"questions"}` before model resolution
/// (this request's model is also unknown, and 400 must win).
#[test]
fn generate_decisions_duplicate_question_names_400() {
    let server = start_server();
    let resp = post_json(
        server.port,
        "/api/experimental/generate/decisions",
        r#"{"model":{"providerID":"nowhere","id":"nothing"},"input":[],"questions":[{"type":"predicate","name":"refund","instructions":"Is this a refund request?"},{"type":"predicate","name":"refund","instructions":"Is this a refund request?"}]}"#,
    );
    assert_eq!(resp.status, 400, "duplicate questions body: {}", resp.body);
    assert_contains(&resp.body, "\"_tag\":\"InvalidRequestError\"", "duplicate questions tag");
    assert_contains(&resp.body, "\"field\":\"questions\"", "duplicate questions field");
    assert_contains(
        &resp.body,
        "\"message\":\"Decision question names must be unique\"",
        "duplicate questions message",
    );
}

/// ACTIVE Round 3 (expected red until routes_misc lands; notes V1/V2).
/// Upstream `video-generate.test.ts` L57,L121: well-formed unknown video
/// id -> 404 (tag/fields derived from protocol `VideoNotFoundError`
/// handler mapping). Malformed id -> 400 by the `VideoID` pattern
/// (spec 400 response; upstream test asserts no tag for it).
#[test]
fn video_unknown_job_404_video_not_found() {
    let server = start_server();
    let unknown = format!("video_{}{}", "0".repeat(12), "A".repeat(14));
    let resp = http_request(server.port, "GET", &format!("/api/experimental/generate/video/{unknown}"), None);
    assert_eq!(resp.status, 404, "unknown video job body: {}", resp.body);
    assert_contains(&resp.body, "\"_tag\":\"VideoNotFoundError\"", "unknown video tag");
    assert_contains(&resp.body, &format!("\"videoID\":\"{unknown}\""), "unknown video videoID");
    assert_contains(
        &resp.body,
        &format!("\"message\":\"Video not found: {unknown}\""),
        "unknown video message",
    );

    let malformed = http_request(server.port, "GET", "/api/experimental/generate/video/not-a-video", None);
    assert_eq!(malformed.status, 400, "malformed video id body: {}", malformed.body);
}

/// In-test OpenRouter video mock (concept mirrors `FakeVideoServer` in
/// `src/routes_misc.rs` tests, Completed case): `POST /videos` ->
/// `{id, polling_url}`, `GET /poll` -> completed +
/// `unsigned_urls[0]`, `GET /content` -> the 20-byte fixture bytes.
/// Serves exactly the 3 requests of one completed job, or stops at a
/// 20s deadline so a wedged run cannot hang the suite.
struct FakeVideoServer {
    base_url: String,
    requests: std::sync::Arc<Mutex<Vec<String>>>,
}

impl FakeVideoServer {
    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap_or_else(|err| err.into_inner()).clone()
    }
}

fn spawn_fake_video_server() -> FakeVideoServer {
    const FIXTURE: &[u8] = b"0123456789abcdefghij";
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake video server");
    listener.set_nonblocking(true).expect("nonblocking fake video server");
    let port = listener.local_addr().expect("fake video server addr").port();
    let base_url = format!("http://127.0.0.1:{port}");
    let requests = std::sync::Arc::new(Mutex::new(Vec::new()));
    let captured = std::sync::Arc::clone(&requests);
    let base_for_thread = base_url.clone();
    std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut served = 0;
        while served < 3 && Instant::now() < deadline {
            let (mut stream, _) = match listener.accept() {
                Ok(pair) => pair,
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                Err(_) => return,
            };
            let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
            let mut request = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                if let Some((header_end, sep_len)) = find_header_end(&request) {
                    let head = String::from_utf8_lossy(&request[..header_end]).into_owned();
                    let len: usize = header_value(&head, "content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
                    if request.len() >= header_end + sep_len + len {
                        break;
                    }
                }
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => request.extend_from_slice(&chunk[..read]),
                }
            }
            let text = String::from_utf8_lossy(&request).into_owned();
            let first = text.lines().next().unwrap_or("").to_owned();
            captured.lock().unwrap_or_else(|err| err.into_inner()).push(text);
            let (status_line, content_type, body) = if first.starts_with("POST /videos") {
                (
                    "HTTP/1.1 200 OK",
                    "application/json",
                    format!("{{\"id\":\"or_job_1\",\"polling_url\":\"{base_for_thread}/poll\",\"status\":\"pending\"}}").into_bytes(),
                )
            } else if first.starts_with("GET /poll") {
                (
                    "HTTP/1.1 200 OK",
                    "application/json",
                    format!("{{\"id\":\"or_job_1\",\"status\":\"completed\",\"unsigned_urls\":[\"{base_for_thread}/content\"]}}")
                        .into_bytes(),
                )
            } else if first.starts_with("GET /content") {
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
            served += 1;
        }
    });
    FakeVideoServer { base_url, requests }
}

/// Upstream `video-generate.test.ts` (condensed): background job
/// lifecycle, blob Range/ETag serving, unknown video 404.
///
/// Round 13 rewrite: the blob Range/ETag/content-type leg is seeded
/// hermetically via `blob_create` (20-byte `clip.mp4` fixture, same bytes
/// as `blob_upload_label_and_metadata_edit`) — `blob_content`
/// Range/ETag serving is real.
/// Round 20 hermetic lifecycle rewrite (flipped from `#[ignore]`; the
/// Round-13 "job never completes" blocker is gone since the R19 video
/// lifecycle landed in `src/routes_misc.rs` — `start_video_job` submits
/// to OpenRouter `/videos` and spawns the poller, which downloads
/// `unsigned_urls[0]` and stores the blob). The upstream fake
/// `test/video` provider is mirrored by an in-test mock OpenRouter
/// server (`spawn_fake_video_server` above: `POST /videos` ->
/// `{id, polling_url}`, `GET /poll` -> completed + `unsigned_urls`,
/// `GET /content` -> the same 20-byte fixture). Wiring is env-only, no
/// `src/` change: server spawned with a dummy `OPENROUTER_API_KEY`
/// (the credential gate in `generate_video_create` reads it via
/// `OpenRouterProvider::from_env`, `openrouter_provider_for`) and
/// `OPENROUTER_BASE_URL`=<mock base> (honored over the model's
/// configured base URL); `resolve_video_model` auto-accepts any
/// `openrouter` slug, so `openrouter/test/video` resolves without a
/// catalogued video model. Poll deadline below is sized for the
/// server's 2s `VIDEO_POLL_INTERVAL`.
#[test]
fn video_generate_lifecycle_and_blob_range() {
    let mock = spawn_fake_video_server();
    let server = start_server_with_env(&[("OPENROUTER_BASE_URL", mock.base_url.as_str()), ("OPENROUTER_API_KEY", "test-key")]);
    let session_id = create_session(server.port);

    // Blob leg, seeded via blob_create: 20-byte mp4-claimed fixture ->
    // GET content 200 video/mp4 + ETag, Range bytes=2-5 -> 206 slice.
    let created = http_request_with_headers(
        server.port,
        "POST",
        &format!("/api/experimental/blob?name=clip.mp4&sessionID={session_id}"),
        Some("0123456789abcdefghij"),
        &[("Content-Type", "application/octet-stream")],
    );
    assert_eq!(created.status, 200, "blob seed create body: {}", created.body);
    assert_contains(&created.body, "\"type\":\"video\"", "blob seed type video");
    assert_contains(&created.body, "\"mime\":\"video/mp4\"", "blob seed mime video/mp4");
    let seeded_blob_id = field_str(&created.body, "\"id\":\"");
    assert!(
        seeded_blob_id.starts_with("blob_"),
        "seeded blob id prefix blob_, got {seeded_blob_id}"
    );

    let seeded_path = format!("/api/experimental/blob/{seeded_blob_id}/content");
    let seeded_full = http_request(server.port, "GET", &seeded_path, None);
    assert_eq!(seeded_full.status, 200, "seeded blob content body: {}", seeded_full.body);
    assert_eq!(seeded_full.body, "0123456789abcdefghij", "seeded blob bytes round-trip");
    let seeded_ct = seeded_full.header("content-type").unwrap_or("");
    assert!(
        seeded_ct.contains("video/mp4"),
        "seeded blob content-type video/mp4, got {seeded_ct:?}"
    );
    assert_eq!(
        seeded_full.header("etag").unwrap_or(""),
        format!("\"{seeded_blob_id}\""),
        "seeded blob etag"
    );

    let seeded_slice = http_request_with_headers(server.port, "GET", &seeded_path, None, &[("Range", "bytes=2-5")]);
    assert_eq!(seeded_slice.status, 206, "seeded range slice status");
    assert_contains(
        seeded_slice.header("content-range").unwrap_or(""),
        "bytes 2-5/20",
        "seeded range content-range",
    );
    assert_eq!(seeded_slice.body, "2345", "seeded range slice bytes");

    // Lifecycle leg against the mock provider (upstream fake
    // `test/video` shape, served by the mock OpenRouter endpoints).
    let started = post_json(
        server.port,
        "/api/experimental/generate/video",
        r#"{"model":{"providerID":"openrouter","id":"test/video"},"prompt":"a cat"}"#,
    );
    assert_eq!(started.status, 200, "video start body: {}", started.body);
    let job_id = field_str(&started.body, "\"id\":\"");
    assert!(job_id.starts_with("video_"), "job id prefix video_, got {job_id}");
    assert_contains(&started.body, "\"status\":\"running\"", "job starts running");

    // Server poll interval is 2s; 100 x 200ms = 20s deadline.
    let job_path = format!("/api/experimental/generate/video/{job_id}");
    let mut completed_body = String::new();
    for _ in 0..100 {
        let resp = http_request(server.port, "GET", &job_path, None);
        completed_body = resp.body;
        if completed_body.contains("\"status\":\"error\"") || completed_body.contains("\"status\":\"failed\"") {
            panic!("video job failed instead of completing: {completed_body}");
        }
        if completed_body.contains("\"status\":\"completed\"") {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    assert_contains(&completed_body, "\"status\":\"completed\"", "job completes");

    let blob_start = completed_body
        .find("\"blob_")
        .unwrap_or_else(|| panic!("blob id not in completed body: {completed_body}"));
    let blob_rest = &completed_body[blob_start + 1..];
    let blob_id = &blob_rest[..blob_rest.find('"').expect("blob id terminated")];

    let content_path = format!("/api/experimental/blob/{blob_id}/content");
    let full = http_request(server.port, "GET", &content_path, None);
    assert_eq!(full.status, 200, "blob content body: {}", full.body);
    assert_eq!(full.body, "0123456789abcdefghij", "generated blob bytes round-trip");
    let ct = full.header("content-type").unwrap_or("");
    assert!(ct.contains("video/mp4"), "blob content-type video/mp4, got {ct:?}");
    assert_eq!(full.header("etag").unwrap_or(""), format!("\"{blob_id}\""), "blob etag");

    let slice = http_request_with_headers(server.port, "GET", &content_path, None, &[("Range", "bytes=2-5")]);
    assert_eq!(slice.status, 206, "range slice status");
    assert_contains(slice.header("content-range").unwrap_or(""), "bytes 2-5/20", "range content-range");
    assert_eq!(slice.body, "2345", "range slice bytes");

    // The mock saw exactly one submit -> poll -> download sequence,
    // with the dummy credential and the resolved model/prompt.
    let requests = mock.requests();
    assert_eq!(requests.len(), 3, "mock request count: {requests:?}");
    assert!(requests[0].starts_with("POST /videos"), "{}", requests[0]);
    assert!(
        requests[0].to_ascii_lowercase().contains("authorization: bearer test-key"),
        "{}",
        requests[0]
    );
    assert_contains(&requests[0], "\"model\":\"test/video\"", "mock submit model");
    assert_contains(&requests[0], "\"prompt\":\"a cat\"", "mock submit prompt");
    assert!(requests[1].starts_with("GET /poll"), "{}", requests[1]);
    assert!(requests[2].starts_with("GET /content"), "{}", requests[2]);

    let unknown = format!("/api/experimental/generate/video/video_{}{}", "0".repeat(12), "A".repeat(14));
    let missing = http_request(server.port, "GET", &unknown, None);
    assert_eq!(missing.status, 404, "unknown video job body: {}", missing.body);
}

/// ACTIVE Round 3 (expected red until routes_misc lands; notes B3).
/// Upstream `video-restart.test.ts`: a running video job persisted before a
/// restart resumes polling on the next boot, saves its output into the
/// requested file, and delivers the synthetic background-result notice to
/// the owning session inbox without resubmitting the provider job.
fn spawn_restart_video_server(
    db_path: &std::path::Path,
    directory: &std::path::Path,
    cache_home: &std::path::Path,
    port: u16,
    envs: &[(&str, &str)],
) -> Child {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_opencode-rust"));
    cmd.env("OPENCODE_RUST_PORT", port.to_string())
        .env("OPENCODE_RUST_HOST", HOST)
        .env("OPENCODE_RUST_DB", db_path)
        .env("OPENCODE_RUST_DIRECTORY", directory)
        .env("XDG_CACHE_HOME", cache_home)
        .env("XDG_DATA_HOME", db_path.parent().unwrap_or(directory).join("data"))
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("OPENROUTER_API_KEY")
        .env_remove("XAI_API_KEY")
        .env_remove("GOOGLE_API_KEY")
        .env_remove("GEMINI_API_KEY")
        .env_remove("OPENCODE_API_KEY")
        .env_remove("OPENCODE_GO_API_KEY")
        .env_remove("OPENROUTER_BASE_URL")
        .env_remove("OPENCODE_RUST_MEDIA_BLOB");
    for (key, value) in envs {
        cmd.env(key, value);
    }
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn restart video server");
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            panic!("restart video server exited early: {status}");
        }
        if let Ok(resp) = try_request(port, "GET", "/api/info", None, &[]) {
            if resp.status == 200 {
                return child;
            }
        }
        assert!(Instant::now() < deadline, "restart video server did not become ready");
        std::thread::sleep(Duration::from_millis(40));
    }
}

#[test]
fn video_restart_resumes_job_saves_output_and_notifies_session() {
    const FIXTURE: &[u8] = b"0123456789abcdefghij";
    let mock = spawn_fake_video_server();
    let suffix = unique_suffix();
    let root = std::env::temp_dir().join(format!("opencode-rust-video-restart-{suffix}"));
    let project = root.join("project");
    let output_dir = root.join("output");
    let cache_home = root.join("cache");
    std::fs::create_dir_all(&project).expect("project dir");
    std::fs::create_dir_all(&output_dir).expect("output dir");
    std::fs::create_dir_all(&cache_home).expect("cache dir");
    let db_path = root.join("opencode.db");
    let output_file = output_dir.join("restored.mp4");
    let envs = [("OPENROUTER_BASE_URL", mock.base_url.as_str()), ("OPENROUTER_API_KEY", "test-key")];

    let first_port = free_port();
    let mut first = spawn_restart_video_server(&db_path, &project, &cache_home, first_port, &envs);
    let session_id = create_session(first_port);
    let started = post_json(
        first_port,
        "/api/experimental/generate/video",
        &format!(
            "{{\"model\":{{\"providerID\":\"openrouter\",\"id\":\"test/video\"}},\"prompt\":\"a cat\",\"sessionID\":\"{session_id}\",\"path\":\"{}\"}}",
            output_file.display()
        ),
    );
    assert_eq!(started.status, 200, "video create before restart body: {}", started.body);
    let job_id = field_str(&started.body, "\"id\":\"");
    assert!(job_id.starts_with("video_"), "video id prefix: {job_id}");
    // Kill before the 2s poll interval fires: only POST /videos happened.
    let _ = first.kill();
    let _ = first.wait();
    assert_eq!(mock.requests().len(), 1, "first server only submitted the job");

    let second_port = free_port();
    let mut second = spawn_restart_video_server(&db_path, &project, &cache_home, second_port, &envs);
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let file_ready = std::fs::read(&output_file).ok().as_deref() == Some(FIXTURE);
        let inbox_ready = try_request(second_port, "GET", &format!("/api/session/{session_id}/inbox"), None, &[])
            .is_ok_and(|resp| resp.status == 200 && resp.body.contains(&job_id));
        if file_ready && inbox_ready {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "restarted server did not save output and notify session (requests: {:?})",
            mock.requests()
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    assert_eq!(std::fs::read(&output_file).expect("saved video bytes"), FIXTURE);
    let inbox_resp = http_request(second_port, "GET", &format!("/api/session/{session_id}/inbox"), None);
    assert_eq!(inbox_resp.status, 200, "inbox after restart body: {}", inbox_resp.body);
    let inbox: serde_json::Value = serde_json::from_str(&inbox_resp.body).expect("inbox json");
    let notice = inbox["data"]
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .find(|item| item.pointer("/payload/metadata/jobID") == Some(&serde_json::json!(job_id)))
        })
        .unwrap_or_else(|| panic!("video restart notice missing: {}", inbox_resp.body));
    assert_eq!(notice["type"], "synthetic", "notice type: {notice}");
    assert_eq!(notice["payload"]["description"], "Video generation", "notice description: {notice}");
    let expected_text = format!(
        "<background-result kind=\"video\" id=\"{job_id}\" state=\"completed\">\nVideo request finished. Saved video: {}.\n</background-result>",
        output_file.display()
    );
    assert_eq!(notice["payload"]["text"], expected_text, "notice text: {notice}");
    assert_eq!(
        notice["payload"]["metadata"],
        serde_json::json!({
            "source": "generate_video",
            "jobID": job_id,
            "state": "completed",
            "path": output_file.display().to_string(),
        }),
        "notice metadata: {notice}"
    );
    let video = http_request(second_port, "GET", &format!("/api/experimental/generate/video/{job_id}"), None);
    assert_eq!(video.status, 200, "restarted video get body: {}", video.body);
    assert_contains(&video.body, "\"status\":\"completed\"", "restarted video completed");
    let requests = mock.requests();
    assert_eq!(requests.len(), 3, "provider calls across restart: {requests:?}");
    assert!(requests[0].starts_with("POST /videos"), "first call submits once: {}", requests[0]);
    assert!(requests[1].starts_with("GET /poll"), "resumed call polls: {}", requests[1]);
    assert!(requests[2].starts_with("GET /content"), "resumed call downloads: {}", requests[2]);

    let _ = second.kill();
    let _ = second.wait();
    let _ = std::fs::remove_dir_all(&root);
}

/// Upstream `video-generate.test.ts` L142-143: POST blob with an
/// unknown `sessionID` -> 404 before storing (tag/fields derived from
/// protocol `SessionNotFoundError` via handlers/session-error.ts).
#[test]
fn blob_create_unknown_session_404_session_not_found() {
    let server = start_server();
    let session_id = format!("ses_{}", "0".repeat(26));
    let resp = http_request_with_headers(
        server.port,
        "POST",
        &format!("/api/experimental/blob?sessionID={session_id}"),
        Some("0123456789abcdefghij"),
        &[("Content-Type", "application/octet-stream")],
    );
    assert_eq!(resp.status, 404, "blob for unknown session body: {}", resp.body);
    assert_contains(&resp.body, "\"_tag\":\"SessionNotFoundError\"", "blob unknown-session tag");
    assert_contains(
        &resp.body,
        &format!("\"sessionID\":\"{session_id}\""),
        "blob unknown-session sessionID",
    );
    assert_contains(
        &resp.body,
        &format!("\"message\":\"Session not found: {session_id}\""),
        "blob unknown-session message",
    );
}

/// Upstream `video-generate.test.ts` blob upload/label/edit (condensed;
/// body stands in for the 20-byte MP4 ftyp fixture). ACTIVE: `routes_misc.rs`
/// `blob_create` (name/sessionID labels) and `blob_patch` (metadata edit +
/// >102400-byte 400) are landed (verified against the binary).
#[test]
fn blob_upload_label_and_metadata_edit() {
    let server = start_server();
    let session_id = create_session(server.port);

    let unknown_session = http_request_with_headers(
        server.port,
        "POST",
        &format!("/api/experimental/blob?sessionID=ses_{}", "0".repeat(26)),
        Some("0123456789abcdefghij"),
        &[("Content-Type", "application/octet-stream")],
    );
    assert_eq!(unknown_session.status, 404, "blob for unknown session: {}", unknown_session.body);

    let created = http_request_with_headers(
        server.port,
        "POST",
        &format!("/api/experimental/blob?name=clip.mp4&sessionID={session_id}"),
        Some("0123456789abcdefghij"),
        &[("Content-Type", "application/octet-stream")],
    );
    assert_eq!(created.status, 200, "blob create body: {}", created.body);
    assert_contains(&created.body, "\"name\":\"clip.mp4\"", "blob name label");
    assert_contains(&created.body, &format!("\"sessionID\":\"{session_id}\""), "blob session label");
    let blob_id = field_str(&created.body, "\"id\":\"");

    let patch_path = format!("/api/experimental/blob/{blob_id}");
    let updated = http_request_with_headers(server.port, "PATCH", &patch_path, Some(r#"{"metadata":{"starred":true}}"#), &[]);
    assert_eq!(updated.status, 200, "blob patch body: {}", updated.body);
    assert_contains(&updated.body, "\"starred\":true", "blob metadata edit");

    let big = format!("{{\"metadata\":{{\"note\":\"{}\"}}}}", "x".repeat(100 * 1024));
    let too_big = http_request_with_headers(server.port, "PATCH", &patch_path, Some(&big), &[]);
    assert_eq!(too_big.status, 400, "oversize metadata body: {}", too_big.body);
}

/// ACTIVE Round 3 (expected red until routes_misc lands; notes M1).
/// Upstream `media.test.ts` L190-192: valid-but-absent hash -> 404
/// `{_tag: "FileNotFoundError"}` (`handlers/media.ts` L16-18 derives
/// `path`/`message`).
#[test]
fn media_missing_blob_404_file_not_found() {
    let server = start_server();
    let hash = "0".repeat(64);
    let path = format!("/api/experimental/media/{hash}");
    let resp = http_request(server.port, "GET", &path, None);
    assert_eq!(resp.status, 404, "media missing body: {}", resp.body);
    assert_contains(&resp.body, "\"_tag\":\"FileNotFoundError\"", "media missing tag");
    assert_contains(&resp.body, &format!("\"path\":\"{path}\""), "media missing path");
    assert_contains(
        &resp.body,
        &format!("\"message\":\"Media blob not found: {hash}\""),
        "media missing message",
    );
}

/// ACTIVE Round 3 (expected red until routes_misc lands; notes M2).
/// Upstream `media.test.ts` L186-189: malformed hashes -> 400
/// (status only upstream; `^[0-9a-f]{64}$` pattern).
#[test]
fn media_invalid_hash_400() {
    let server = start_server();
    for invalid in ["deadbeef".to_string(), "A".repeat(64), "g".repeat(64)] {
        let resp = http_request(server.port, "GET", &format!("/api/experimental/media/{invalid}"), None);
        assert_eq!(resp.status, 400, "invalid hash {invalid} body: {}", resp.body);
    }
}

/// Upstream `media.test.ts` stored-media serving (headers + 304). The
/// upstream hash is sha256 of its PNG fixture, seeded out-of-band there;
/// black-box here the same contract is pinned on sha256(`"hello"`) seeded
/// via `blob_create` (`image/png` claim) plus a prompt file attachment with
/// `mime:"image/png"` — prompt externalization stores the blob and records
/// the reference `media_get` requires (referenced-only serving: a
/// blob-only seed reads 404). Prompt mime wins over the blob claim, so both
/// seed steps use `image/png`. Flag explicitly on so the prompt
/// externalization recording the reference actually runs.
#[test]
fn media_stored_blob_headers_and_304() {
    let server = start_server_with_config(Some(r#"{"experimental":{"media_blob":true}}"#));
    let session_id = create_session(server.port);

    let created = post_blob_raw(server.port, &session_id, "hello", "image/png");
    assert_eq!(created.status, 200, "media seed blob create body: {}", created.body);
    assert_contains(&created.body, "\"data\":{", "media seed blob data wrapper");
    let blob_id = field_str(&created.body, "\"id\":\"");
    assert!(blob_id.starts_with("blob_"), "media seed blob id prefix blob_, got {blob_id}");

    let prompt = post_json(
        server.port,
        &format!("/api/session/{session_id}/prompt"),
        r#"{"text":"look","files":[{"mime":"image/png","data":"aGVsbG8="}]}"#,
    );
    assert_eq!(prompt.status, 200, "media seed prompt externalize body: {}", prompt.body);

    let hash = HELLO_SHA256;
    let path = format!("/api/experimental/media/{hash}");
    let resp = http_request(server.port, "GET", &path, None);
    assert_eq!(resp.status, 200, "media get body: {}", resp.body);
    assert_eq!(resp.body, "hello", "media get bytes are the seeded hello");
    assert_eq!(resp.header("content-type").unwrap_or(""), "image/png");
    assert_contains(
        resp.header("cache-control").unwrap_or(""),
        "private, max-age=31536000, immutable",
        "media cache-control",
    );
    assert_eq!(resp.header("etag").unwrap_or(""), format!("\"{hash}\""));
    assert_eq!(resp.header("x-content-type-options").unwrap_or(""), "nosniff");
    assert_eq!(resp.header("content-disposition").unwrap_or(""), "attachment");

    let cached = http_request_with_headers(server.port, "GET", &path, None, &[("If-None-Match", &format!("W/\"{hash}\""))]);
    assert_eq!(cached.status, 304, "media if-none-match status");
}

/// ACTIVE Round 15 (upstream `media.test.ts` capability-gated refs;
/// black-box rewrite, no SQL). Seed via `blob_create` (`"hello"` plus a
/// never-referenced blob), reference `"hello"` only by prompt
/// externalization (inline `data` in, stored `media:<hash>` ref +
/// `add_ref` out — `session::externalize_attachments`), then read the
/// message list on a flag-on server (`experimental.media_blob:true` in
/// the served-dir project config):
/// - header `X-OpenCode-Capabilities: experimental-media-uri` ->
///   `keep_refs` (`routes_misc::wants_media_refs`): the user file stays
///   a ref — `"uri":"media:<sha256(hello)>"` + `"bytes":5`, no inline
///   `data:"aGVsbG8="`;
/// - no header, or a header without that token -> hydrated inline:
///   `"data":"aGVsbG8="`, no `media:` uri.
/// Media route in the same server: prompt-referenced hello serves 200,
/// the blob-only unreferenced hash 404s (referenced-only serving).
#[test]
fn media_capability_gated_refs() {
    let server = start_server_with_config(Some(r#"{"experimental":{"media_blob":true}}"#));
    let session_id = create_session(server.port);

    // Blob-only seeds (stored, unreferenced): both hashes 404 pre-prompt.
    let created = post_blob_raw(server.port, &session_id, "hello", "text/plain");
    assert_eq!(created.status, 200, "capability blob hello seed body: {}", created.body);
    let unref = post_blob_raw(server.port, &session_id, UNREF_MEDIA, "text/plain");
    assert_eq!(unref.status, 200, "capability blob unref seed body: {}", unref.body);
    assert_media_not_found(server.port, UNREF_SHA256);

    // Prompt externalization is the only reference hello gets.
    let prompt = post_prompt_hello_file(server.port, &session_id);
    assert_eq!(prompt.status, 200, "capability prompt externalize body: {}", prompt.body);
    assert_contains(
        &prompt.body,
        &format!("\"uri\":\"media:{HELLO_SHA256}\""),
        "prompt payload externalizes inline file to media ref",
    );

    // Capability header on: refs (uri + bytes), no inline hello data.
    let cap: &[(&str, &str)] = &[("X-OpenCode-Capabilities", "experimental-media-uri")];
    let refs = poll_messages_until(
        server.port,
        &session_id,
        cap,
        &format!("\"uri\":\"media:{HELLO_SHA256}\""),
        Duration::from_secs(3),
    );
    assert_eq!(refs.status, 200, "capability refs messages body: {}", refs.body);
    assert_contains(
        &refs.body,
        &format!("\"uri\":\"media:{HELLO_SHA256}\""),
        "capability header keeps media: ref",
    );
    assert_contains(&refs.body, "\"bytes\":5", "capability ref carries byte length");
    assert!(
        !refs.body.contains("\"data\":\"aGVsbG8=\""),
        "capability refs must not inline hello data: {}",
        refs.body
    );

    // Capability header off (absent, then wrong token): inline data.
    for headers in [&[][..], &[("X-OpenCode-Capabilities", "something-else")][..]] {
        let inline = poll_messages_until(server.port, &session_id, headers, "\"data\":\"aGVsbG8=\"", Duration::from_secs(3));
        assert_eq!(inline.status, 200, "no-capability messages body: {}", inline.body);
        assert_contains(&inline.body, "\"data\":\"aGVsbG8=\"", "no capability hydrates inline data");
        assert!(
            !inline.body.contains(&format!("\"uri\":\"media:{HELLO_SHA256}\"")),
            "no capability must not expose media: ref: {}",
            inline.body
        );
    }

    // Referenced-only serving on the same server.
    let media = http_request(server.port, "GET", &format!("/api/experimental/media/{HELLO_SHA256}"), None);
    assert_eq!(media.status, 200, "capability referenced media body: {}", media.body);
    assert_eq!(media.body, "hello", "capability referenced media bytes");
    assert_media_not_found(server.port, UNREF_SHA256);
}

/// ACTIVE Round 15 (upstream `media.test.ts` project-flag case;
/// black-box rewrite, no SQL). The flag lives in the session location's
/// project config (`experimental.media_blob` in the served dir's
/// `opencode.json`, read per request by `config::experimental_media_blob`
/// in `src/config.rs`); the harness strips the env override, so the
/// project config alone decides. Each variant seeds identically via
/// `blob_create` + prompt externalization, then reads messages WITH
/// the capability header:
/// - flag on: files stay `media:` refs (uri + bytes, no inline data);
///   a prompt trying to steal the unreferenced blob via
///   `files:[{uri:"media:<unref>"}]` is rejected 400
///   `InvalidRequestError` ("media reference is not available",
///   `session_prompt` guard) and the blob stays 404;
/// - flag off (explicit `false`): prompt externalization is gated
///   off (upstream `blob.ts:329` returns input unchanged), so the
///   prompt payload itself and the stored message keep hello inline
///   (`data`, despite the capability header), the prompt records no
///   reference, and the blob-only hello seed stays unserved (404).
/// Media serving itself is referenced-only regardless of the flag
/// (`media_get` in `routes_misc.rs` never consults it): flag on, the
/// prompt-referenced hello serves 200; blob-only unreferenced media
/// 404s in both variants.
#[test]
fn media_project_flag_serves_only_referenced_blobs() {
    let cap: &[(&str, &str)] = &[("X-OpenCode-Capabilities", "experimental-media-uri")];
    for (config, flag_on) in [
        (r#"{"experimental":{"media_blob":true}}"#, true),
        (r#"{"experimental":{"media_blob":false}}"#, false),
    ] {
        let server = start_server_with_config(Some(config));
        let session_id = create_session(server.port);

        let created = post_blob_raw(server.port, &session_id, "hello", "text/plain");
        assert_eq!(created.status, 200, "project-flag hello seed (on={flag_on}) body: {}", created.body);
        let unref = post_blob_raw(server.port, &session_id, UNREF_MEDIA, "text/plain");
        assert_eq!(unref.status, 200, "project-flag unref seed (on={flag_on}) body: {}", unref.body);
        // Stored but unreferenced: 404 before any prompt reference.
        assert_media_not_found(server.port, UNREF_SHA256);
        assert_media_not_found(server.port, HELLO_SHA256);

        let prompt = post_prompt_hello_file(server.port, &session_id);
        assert_eq!(
            prompt.status, 200,
            "project-flag prompt externalize (on={flag_on}) body: {}",
            prompt.body
        );
        if !flag_on {
            // Gated off at ingestion: the queued prompt payload keeps
            // the inline file as given, no `media:` ref minted.
            assert_contains(&prompt.body, "\"data\":\"aGVsbG8=\"", "flag off prompt payload keeps inline data");
            assert!(
                !prompt.body.contains(&format!("\"uri\":\"media:{HELLO_SHA256}\"")),
                "flag off prompt payload must not externalize to media: ref: {}",
                prompt.body
            );
        }

        // Capability header in both variants; the project flag decides.
        let needle = if flag_on {
            format!("\"uri\":\"media:{HELLO_SHA256}\"")
        } else {
            "\"data\":\"aGVsbG8=\"".to_string()
        };
        let messages = poll_messages_until(server.port, &session_id, cap, &needle, Duration::from_secs(3));
        assert_eq!(messages.status, 200, "project-flag messages (on={flag_on}) body: {}", messages.body);
        if flag_on {
            assert_contains(
                &messages.body,
                &format!("\"uri\":\"media:{HELLO_SHA256}\""),
                "flag on + capability keeps media: ref",
            );
            assert_contains(&messages.body, "\"bytes\":5", "flag on ref carries byte length");
            assert!(
                !messages.body.contains("\"data\":\"aGVsbG8=\""),
                "flag on refs must not inline hello data: {}",
                messages.body
            );
        } else {
            assert_contains(
                &messages.body,
                "\"data\":\"aGVsbG8=\"",
                "flag off keeps inline data despite capability",
            );
            assert!(
                !messages.body.contains(&format!("\"uri\":\"media:{HELLO_SHA256}\"")),
                "flag off must not expose media: ref: {}",
                messages.body
            );
        }

        // Referenced-only serving: flag on, the prompt reference
        // makes hello servable; flag off, the prompt externalized
        // nothing, so the blob-only hello seed is still unreferenced.
        if flag_on {
            let media = http_request(server.port, "GET", &format!("/api/experimental/media/{HELLO_SHA256}"), None);
            assert_eq!(
                media.status, 200,
                "project-flag referenced media (on={flag_on}) body: {}",
                media.body
            );
            assert_eq!(media.body, "hello", "project-flag referenced media bytes");
        } else {
            assert_media_not_found(server.port, HELLO_SHA256);
        }
        assert_media_not_found(server.port, UNREF_SHA256);

        if flag_on {
            // Steal guard: referencing the still-unreferenced blob by
            // `media:` uri at prompt time is rejected while the flag is
            // on, and the blob remains unserved afterwards.
            let steal_body = format!(r#"{{"text":"steal","files":[{{"uri":"media:{UNREF_SHA256}","mime":"text/plain"}}]}}"#);
            let steal = post_json(server.port, &format!("/api/session/{session_id}/prompt"), &steal_body);
            assert_eq!(steal.status, 400, "flag on steal prompt body: {}", steal.body);
            assert_contains(&steal.body, "\"_tag\":\"InvalidRequestError\"", "steal prompt error tag");
            assert_contains(&steal.body, "media reference is not available", "steal prompt message");
            assert_media_not_found(server.port, UNREF_SHA256);
        }
    }
}

/// Round 27 flag gate (upstream `blob.ts:329` + `flag-channel.test.ts`
/// latest-channel shape): with `experimental.media_blob:false`
/// explicitly in the project config, a prompt carrying an inline
/// image file does NOT externalize — no referenced blob is minted
/// (media route 404s the content hash) and both the queued prompt
/// payload and the stored user message keep the inline `data`.
/// The flag-true twin is pinned by
/// `prompt_files_attachment_stores_referenced_media_blob` /
/// `media_capability_gated_refs` (explicit `true` config, mirroring
/// upstream `media.test.ts` fixtures).
#[test]
fn media_flag_off_prompt_keeps_inline_and_mints_no_blob() {
    let server = start_server_with_config(Some(r#"{"experimental":{"media_blob":false}}"#));
    let session_id = create_session(server.port);

    let prompt = post_json(
        server.port,
        &format!("/api/session/{session_id}/prompt"),
        r#"{"text":"look","files":[{"mime":"image/png","data":"aGVsbG8=","name":"shot.png"}]}"#,
    );
    assert_eq!(prompt.status, 200, "flag-off prompt body: {}", prompt.body);
    assert_contains(
        &prompt.body,
        "\"data\":\"aGVsbG8=\"",
        "flag-off prompt payload keeps inline image data",
    );
    assert!(
        !prompt.body.contains(&format!("\"uri\":\"media:{HELLO_SHA256}\"")),
        "flag-off prompt payload must not mint a media: ref: {}",
        prompt.body
    );

    // Capability header alone cannot resurrect a ref: stored message
    // files stay inline under it while the project flag is false.
    let cap: &[(&str, &str)] = &[("X-OpenCode-Capabilities", "experimental-media-uri")];
    let messages = poll_messages_until(server.port, &session_id, cap, "\"data\":\"aGVsbG8=\"", Duration::from_secs(3));
    assert_eq!(messages.status, 200, "flag-off messages body: {}", messages.body);
    assert!(
        !messages.body.contains(&format!("\"uri\":\"media:{HELLO_SHA256}\"")),
        "flag-off stored message must not expose a media: ref: {}",
        messages.body
    );

    // No blob row / ref minted by the prompt: the content hash is
    // not servable (missing and unreferenced read identically).
    assert_media_not_found(server.port, HELLO_SHA256);
}

/// ACTIVE Round 3 (expected red until routes_misc lands; notes B1).
/// Upstream `video-generate.test.ts`/`handlers/blob.ts`: missing blob
/// (metadata and content) -> 404 `{_tag: "BlobNotFoundError"}`
/// (tag/fields/message derived from protocol + blob-store).
#[test]
fn blob_missing_get_and_content_404_blob_not_found() {
    let server = start_server();
    let id = format!("blob_{}", "0".repeat(26));
    for path in [
        format!("/api/experimental/blob/{id}"),
        format!("/api/experimental/blob/{id}/content"),
    ] {
        let resp = http_request(server.port, "GET", &path, None);
        assert_eq!(resp.status, 404, "{path} body: {}", resp.body);
        assert_contains(&resp.body, "\"_tag\":\"BlobNotFoundError\"", "blob missing tag");
        assert_contains(&resp.body, &format!("\"blobID\":\"{id}\""), "blob missing blobID");
        assert_contains(&resp.body, &format!("\"message\":\"Blob not found: {id}\""), "blob missing message");
    }
}

/// ACTIVE Round 3 (expected red until routes_misc lands; notes B2).
/// Upstream `video-generate.test.ts` L123: traversal-shaped blob ID ->
/// 400 (status only), never reaching disk.
#[test]
fn blob_malformed_id_400() {
    let server = start_server();
    let resp = http_request(server.port, "GET", "/api/experimental/blob/blob_..%2F..%2Fsecret", None);
    assert_eq!(resp.status, 400, "malformed blob id body: {}", resp.body);
}

/// One voice-catalog entry's JSON segment (entries serialize in list
/// order), for per-model availability/provider assertions.
fn voice_entry_segment<'a>(body: &'a str, model: &str) -> &'a str {
    let model_at = body
        .find(&format!("\"model\":\"{model}\""))
        .unwrap_or_else(|| panic!("voice entry {model} in: {body}"));
    // Keys serialize sorted, so `available` precedes `model` in the entry.
    let start = body[..model_at].rfind('{').unwrap_or(model_at);
    let rest = &body[model_at + 1..];
    let end = rest.find("\"model\":").map(|pos| model_at + 1 + pos).unwrap_or(body.len());
    &body[start..end]
}

fn voice_entry_available(body: &str, model: &str) -> bool {
    voice_entry_segment(body, model).contains("\"available\":true")
}

fn voice_entry_provider(body: &str, model: &str) -> String {
    field_str(voice_entry_segment(body, model), "\"provider\":\"")
}

/// ACTIVE Round 16 shapes + R90/R93 credential-derived dynamic catalog
/// (upstream core `voice.ts` `models()`): entries are the models.dev
/// snapshot voices for each engine API (sorted newest first when
/// unconnected), always listed; `available`/`default` derive from
/// provider connections. Spawned key-stripped via `start_server`: no
/// provider connection exists, so every keyless voice is unavailable and
/// `default` is omitted. The bundled models.dev snapshot has 9 keyless entries
/// (openai-live `gpt-live-1.1`; openai-realtime 2.1/2.1-mini/1.5; xai;
/// four Gemini live models).
#[test]
fn voice_models_exact_catalog_shape() {
    let server = start_server();
    let resp = http_request(server.port, "GET", "/api/experimental/voice/models", None);
    assert_eq!(resp.status, 200, "voice models body: {}", resp.body);
    let expected = [
        ("gpt-live-1.2", "GPT-Live 1.2", "openai-live", "openai", "webrtc"),
        ("gpt-live-1.1", "GPT-Live 1.1", "openai-live", "openai", "webrtc"),
        ("gpt-realtime-2.1", "GPT-Realtime-2.1", "openai-realtime", "openai", "webrtc"),
        (
            "gpt-realtime-2.1-mini",
            "GPT-Realtime-2.1 Mini",
            "openai-realtime",
            "openai",
            "webrtc",
        ),
        ("gpt-realtime-1.5", "GPT-Realtime-1.5", "openai-realtime", "openai", "webrtc"),
        ("grok-voice-3.0", "Grok Voice 3.0", "xai-realtime", "xai", "websocket"),
        ("gemini-live-1", "Gemini Live 1", "gemini-live", "google", "websocket"),
        ("gemini-4-live", "Gemini 4 Live", "gemini-live", "google", "websocket"),
        (
            "gemini-3.8-live-extended-thinking",
            "Gemini 3.8 Live Extended Thinking",
            "gemini-live",
            "google",
            "websocket",
        ),
        ("gemini-3.8-live", "Gemini 3.8 Live", "gemini-live", "google", "websocket"),
        (
            "gemini-3.1-flash-live-preview",
            "Gemini 3.1 Flash Live Preview",
            "gemini-live",
            "google",
            "websocket",
        ),
        (
            "gemini-2.5-flash-native-audio-preview-12-2025",
            "Gemini 2.5 Flash Native Audio Preview 12-2025",
            "gemini-live",
            "google",
            "websocket",
        ),
    ];
    for (model, name, engine, provider, transport) in expected {
        assert_contains(&resp.body, &format!("\"model\":\"{model}\""), "voice catalog model");
        assert_contains(&resp.body, &format!("\"name\":\"{name}\""), "voice catalog name");
        assert_contains(&resp.body, &format!("\"engine\":\"{engine}\""), "voice catalog engine");
        assert_contains(&resp.body, &format!("\"provider\":\"{provider}\""), "voice catalog provider");
        assert_contains(&resp.body, &format!("\"transports\":[\"{transport}\""), "voice catalog transports");
        assert!(
            !voice_entry_available(&resp.body, model),
            "keyless {model} must be unavailable: {}",
            resp.body
        );
    }
    assert_eq!(
        resp.body.matches("\"model\":\"").count(),
        expected.len(),
        "keyless voice catalog entry count: {}",
        resp.body
    );
    // OpenAI's gpt-live-1 is deprecated in the snapshot; only the hosted
    // opencode provider lists it. Keyless openai-live points at openai.
    assert!(
        !resp.body.contains("\"model\":\"gpt-live-1\""),
        "keyless catalog must not include the deprecated openai gpt-live-1: {}",
        resp.body
    );
    assert!(
        !resp.body.contains("\"default\":"),
        "keyless catalog must omit default: {}",
        resp.body
    );
}

/// R90/R93 (upstream `voice.ts` `source()`/`offered()`): availability and
/// default follow provider connections — env keys per provider, the
/// hosted OpenCode fallback for `openai-live` (entry provider becomes
/// `opencode`, listing opencode's two GPT-Live voices newest first), and a
/// stored `xai` key credential. Connected engines list only enabled
/// realtime models matching catalog voices, newest first.
#[test]
fn voice_models_availability_from_credentials() {
    // OpenAI env key: gpt-live-1.1 + all three OpenAI realtime voices
    // available, provider openai; default is the newest live voice.
    let server = start_server_with_env(&[("OPENAI_API_KEY", "test-openai-key")]);
    let resp = http_request(server.port, "GET", "/api/experimental/voice/models", None);
    assert_eq!(resp.status, 200, "openai-env models body: {}", resp.body);
    assert!(
        voice_entry_available(&resp.body, "gpt-live-1.2"),
        "openai env: gpt-live-1.2 available: {}",
        resp.body
    );
    assert!(
        voice_entry_available(&resp.body, "gpt-live-1.1"),
        "openai env: gpt-live-1.1 available: {}",
        resp.body
    );
    assert!(
        !resp.body.contains("\"model\":\"gpt-live-1\""),
        "openai env: deprecated openai gpt-live-1 absent: {}",
        resp.body
    );
    for model in ["gpt-realtime-2.1", "gpt-realtime-2.1-mini", "gpt-realtime-1.5"] {
        assert!(
            voice_entry_available(&resp.body, model),
            "openai env: {model} available: {}",
            resp.body
        );
        assert_eq!(voice_entry_provider(&resp.body, model), "openai", "openai env provider {model}");
    }
    assert!(
        !voice_entry_available(&resp.body, "grok-voice-3.0"),
        "openai env: grok unavailable: {}",
        resp.body
    );
    assert!(
        !voice_entry_available(&resp.body, "gemini-4-live"),
        "openai env: gemini unavailable: {}",
        resp.body
    );
    assert_eq!(voice_entry_provider(&resp.body, "gpt-live-1.1"), "openai");
    assert_contains(&resp.body, "\"default\":\"gpt-live-1.2\"", "openai env default");

    // xAI env key: only grok available, and it becomes the default.
    let server = start_server_with_env(&[("XAI_API_KEY", "test-xai-key")]);
    let resp = http_request(server.port, "GET", "/api/experimental/voice/models", None);
    assert_eq!(resp.status, 200, "xai-env models body: {}", resp.body);
    assert!(
        !voice_entry_available(&resp.body, "gpt-live-1.1"),
        "xai env: gpt-live-1.1 unavailable: {}",
        resp.body
    );
    assert!(
        voice_entry_available(&resp.body, "grok-voice-3.0"),
        "xai env: grok available: {}",
        resp.body
    );
    assert_contains(&resp.body, "\"default\":\"grok-voice-3.0\"", "xai env default");

    // Google env key (GEMINI_API_KEY spelling): all four Gemini live
    // voices available, newest (gemini-4-live) first and default.
    let server = start_server_with_env(&[("GEMINI_API_KEY", "test-google-key")]);
    let resp = http_request(server.port, "GET", "/api/experimental/voice/models", None);
    assert_eq!(resp.status, 200, "google-env models body: {}", resp.body);
    for model in [
        "gemini-live-1",
        "gemini-4-live",
        "gemini-3.8-live",
        "gemini-3.8-live-extended-thinking",
        "gemini-3.1-flash-live-preview",
    ] {
        assert!(
            voice_entry_available(&resp.body, model),
            "google env: {model} available: {}",
            resp.body
        );
    }
    assert!(
        !voice_entry_available(&resp.body, "gpt-live-1.1"),
        "google env: gpt-live-1.1 unavailable: {}",
        resp.body
    );
    assert_contains(&resp.body, "\"default\":\"gemini-live-1\"", "google env default");

    // Hosted OpenCode connection only: openai-live falls back to
    // provider opencode and lists both hosted GPT-Live voices newest
    // first, highlighted default gpt-live-1.1; OpenAI realtime stays
    // unavailable because its provider is still openai.
    let server = start_server_with_env(&[("OPENCODE_API_KEY", "test-opencode-key")]);
    let resp = http_request(server.port, "GET", "/api/experimental/voice/models", None);
    assert_eq!(resp.status, 200, "hosted-env models body: {}", resp.body);
    assert!(
        voice_entry_available(&resp.body, "gpt-live-1.1"),
        "hosted env: gpt-live-1.1 available: {}",
        resp.body
    );
    assert!(
        voice_entry_available(&resp.body, "gpt-live-1"),
        "hosted env: gpt-live-1 available: {}",
        resp.body
    );
    assert_eq!(voice_entry_provider(&resp.body, "gpt-live-1"), "opencode");
    assert_eq!(voice_entry_provider(&resp.body, "gpt-live-1.1"), "opencode");
    assert!(
        resp.body.find("\"model\":\"gpt-live-1.1\"").unwrap_or(usize::MAX) < resp.body.find("\"model\":\"gpt-live-1\"").unwrap_or(0),
        "hosted env: newest GPT-Live listed first: {}",
        resp.body
    );
    assert!(
        !voice_entry_available(&resp.body, "gpt-realtime-2.1"),
        "hosted env: gpt-realtime-2.1 unavailable: {}",
        resp.body
    );
    assert_contains(&resp.body, "\"default\":\"gpt-live-1.1\"", "hosted env default");

    // Stored xai key credential (no env key): grok available, default grok.
    let server = start_server();
    let seeded = post_json(
        server.port,
        "/api/credential",
        r#"{"integrationID":"xai","value":{"type":"key","key":"stored-xai-key"}}"#,
    );
    assert_eq!(seeded.status, 200, "seed xai credential body: {}", seeded.body);
    let resp = http_request(server.port, "GET", "/api/experimental/voice/models", None);
    assert_eq!(resp.status, 200, "stored-xai models body: {}", resp.body);
    assert!(
        voice_entry_available(&resp.body, "grok-voice-3.0"),
        "stored xai: grok available: {}",
        resp.body
    );
    assert_contains(&resp.body, "\"default\":\"grok-voice-3.0\"", "stored xai default");
    assert!(!resp.body.contains("stored-xai-key"), "stored key leaked in catalog: {}", resp.body);
}

/// R93 config override: when a provider is connected, config realtime
/// models overlay the snapshot voices (enabled:false removes a voice; a
/// configured name replaces the snapshot name). Hosted OpenCode fallback
/// uses the opencode provider list.
#[test]
fn voice_models_connected_config_overrides_snapshot_voices() {
    let server = start_server_with_config_env(
        Some(
            r#"{"providers":{"opencode":{"models":{"gpt-live-1":{"type":"realtime","enabled":false},"gpt-live-1.1":{"type":"realtime","name":"Hosted GPT-Live 1.1"}}}}}"#,
        ),
        &[("OPENCODE_API_KEY", "test-opencode-key")],
    );
    let resp = http_request(server.port, "GET", "/api/experimental/voice/models", None);
    assert_eq!(resp.status, 200, "config voice models body: {}", resp.body);
    assert!(
        !resp.body.contains("\"model\":\"gpt-live-1\""),
        "disabled hosted gpt-live-1 omitted while connected: {}",
        resp.body
    );
    // gpt-live-1 is a prefix of gpt-live-1.1; the exact quoted needle
    // above only matches the disabled id.
    assert!(
        voice_entry_available(&resp.body, "gpt-live-1.1"),
        "hosted gpt-live-1.1 still available: {}",
        resp.body
    );
    assert_contains(&resp.body, "\"name\":\"Hosted GPT-Live 1.1\"", "configured name override");
    assert_contains(&resp.body, "\"default\":\"gpt-live-1.1\"", "config default gpt-live-1.1");
}

/// ACTIVE Round 21 (extracted leg (c) from the former ignored
/// `voice_session_transports_and_errors` monolith; recipe in
/// `docs/r21-live-map.md` §2). Upstream `voice.test.ts` error mapping
/// (`handlers/voice.ts`: InvalidRequest 400): an unknown voice model is
/// rejected 400. Verified in `voice_session_handler`
/// (`src/routes_misc.rs`): the allowlist rejects any model other than
/// `gpt-live-1`/`grok-voice-3.0` with 400 `"unknown voice model"`
/// before any provider call, so the key-stripped `start_server`
/// suffices — no provider catalog or credential is consulted.
#[test]
fn voice_invalid_model_returns_400() {
    let server = start_server();
    let invalid = post_json(
        server.port,
        "/api/experimental/voice/session",
        r#"{"model":"invalid","transport":{"type":"websocket"}}"#,
    );
    assert_eq!(invalid.status, 400, "voice invalid model body: {}", invalid.body);
}

/// ACTIVE Round 21 (extracted leg (a) from the former ignored
/// `voice_session_transports_and_errors` monolith; recipe in
/// `docs/r21-live-map.md` §2). Upstream `voice.test.ts` webrtc shape:
/// `gpt-live-1` + webrtc offer -> 200 with the SDP answer. The handler
/// (`voice_session_handler`, `src/routes_misc.rs`) reaches
/// `GoProvider::voice_session_for`, whose base URL comes from the
/// `OPENCODE_GO_BASE_URL` env seam (`go.rs` `voice_live_sessions_url`:
/// a `.../openai/v1` base passes through to
/// `POST /openai/v1/live/sessions`). The in-test fake Go server above
/// answers that POST with the go.rs unit-test reply shape
/// (`{session, transport}`) carrying `sdp:"answer:gpt-live-1:v=0"`;
/// the handler returns `v.transport` located, so the original
/// assertions pass verbatim. Caveat: this proves handler
/// passthrough/mapping only, not entitlement — the live 403/catalog
/// facts in `docs/r17-voice.md` remain live-only and are not asserted
/// here. Server spawned env-only via `start_server_with_env` with a
/// dummy `OPENCODE_GO_API_KEY`; no parent-env read.
#[test]
fn voice_live_session_webrtc_via_fake_go() {
    let reply = r#"{"session":{"id":"sess_1"},"transport":{"type":"webrtc","sdp":"answer:gpt-live-1:v=0"}}"#;
    let mut mock = spawn_fake_http_server("POST /openai/v1/live/sessions", "application/json", reply.as_bytes().to_vec(), 1);
    let go_base = format!("{}/openai/v1", mock.base_url);
    let server = start_server_with_env(&[("OPENCODE_GO_BASE_URL", go_base.as_str()), ("OPENCODE_GO_API_KEY", "test-key")]);
    mock.start();
    let rtc = post_json(
        server.port,
        "/api/experimental/voice/session",
        r#"{"model":"gpt-live-1","session":{"voice":"marin"},"transport":{"type":"webrtc","sdp":"v=0","dcid":4}}"#,
    );
    assert_eq!(rtc.status, 200, "voice webrtc body: {}", rtc.body);
    assert_contains(&rtc.body, "\"sdp\":\"answer:gpt-live-1:v=0\"", "webrtc answer");
    assert_contains(&rtc.body, "\"type\":\"webrtc\"", "webrtc transport type");
    // Mock-side: the handler forwarded the offer to the fake Go
    // sessions endpoint with the dummy bearer key.
    let captured = mock.requests();
    assert_eq!(captured.len(), 1, "fake Go requests: {captured:?}");
    assert!(captured[0].starts_with("POST /openai/v1/live/sessions"), "request: {}", captured[0]);
    assert_contains(&captured[0], "Bearer test-key", "fake Go bearer");
    assert_contains(&captured[0], "\"model\":\"gpt-live-1\"", "fake Go session model");
    assert_contains(&captured[0], "\"sdp\":\"v=0\"", "fake Go offered sdp");
}

/// ACTIVE Round 22 (flipped leg (b) from the former ignored
/// `voice_session_live_entitlement_legs_ignored` remainder; recipe in
/// `docs/r21-live-map.md` §2). Upstream `voice.test.ts` websocket
/// shape: `grok-voice-3.0` + websocket -> 200 with the wss URL + token.
/// Real upstream path (`packages/core/src/voice.ts:145-151` ->
/// `packages/ai/src/experimental/realtime.ts:91-101,194-211`): the
/// xai-realtime engine POSTs `{base}/realtime/client_secrets` with the
/// `XAI_API_KEY` env credential as Bearer and body
/// `{expires_after:{seconds:60}}`, then returns
/// `{type:"websocket", url:"{ws-base}/realtime?model=<model>",
/// token:value, expiresAt:expires_at}` — the server mints the
/// ephemeral token over HTTP and never dials the websocket (the
/// client does). The handler (`voice_session_handler`,
/// `src/routes_misc.rs`) mirrors that mint behind the `XAI_BASE_URL`
/// env seam (default `https://api.x.ai/v1`); the in-test fake above
/// answers `POST /realtime/client_secrets` with the upstream
/// fake-service reply values (`ek_test` / `1760000000`,
/// `voice.test.ts:62-67`), so the URL is derived from the fake base
/// (`http://` -> `ws://`, `realtime.ts:206`) and asserted in that
/// derived form. Server spawned env-only via `start_server_with_env`
/// with a dummy `XAI_API_KEY`; no parent-env read, no live xAI call.
/// Caveat: this proves the mint request/response mapping, not xAI
/// entitlement — a real key being accepted by `api.x.ai` and the
/// client's WS handshake stay live-only (narrowed ignored test below).
#[test]
fn voice_grok_session_websocket_via_fake_xai() {
    let reply = r#"{"value":"ek_test","expires_at":1760000000}"#;
    let mut mock = spawn_fake_http_server("POST /realtime/client_secrets", "application/json", reply.as_bytes().to_vec(), 1);
    let server = start_server_with_env(&[("XAI_BASE_URL", mock.base_url.as_str()), ("XAI_API_KEY", "test-xai-key")]);
    mock.start();
    let ws = post_json(
        server.port,
        "/api/experimental/voice/session",
        r#"{"model":"grok-voice-3.0","transport":{"type":"websocket"}}"#,
    );
    assert_eq!(ws.status, 200, "voice websocket body: {}", ws.body);
    let fake_host = mock.base_url.strip_prefix("http://").expect("fake base url scheme");
    let expected_url = format!("\"url\":\"ws://{fake_host}/realtime?model=grok-voice-3.0\"");
    assert_contains(&ws.body, &expected_url, "websocket url");
    assert_contains(&ws.body, "\"type\":\"websocket\"", "websocket transport type");
    assert_contains(&ws.body, "\"token\":\"ek_test\"", "websocket token");
    assert_contains(&ws.body, "\"expiresAt\":1760000000", "websocket expiresAt");
    // Mock-side: the handler minted via the upstream client_secrets
    // shape with the dummy bearer key.
    let captured = mock.requests();
    assert_eq!(captured.len(), 1, "fake xAI requests: {captured:?}");
    assert!(captured[0].starts_with("POST /realtime/client_secrets"), "request: {}", captured[0]);
    assert_contains(&captured[0], "Bearer test-xai-key", "fake xAI bearer");
    assert_contains(&captured[0], "\"expires_after\":{\"seconds\":60}", "fake xAI mint body");
}

/// Round 23 stored-credential fallback: same fake-xAI mint as
/// `voice_grok_session_websocket_via_fake_xai`, but with NO
/// `XAI_API_KEY` in the server env (stripped by `start_server_inner`,
/// not overridden). The key comes from a credential seeded via
/// `POST /api/credential` for integration `xai` with a `key`-type
/// value — upstream resolves exactly this connection
/// (`packages/core/src/voice.ts:67-73,133-143,179-182`). The stored
/// key must reach the fake only as the Bearer header, never in the
/// voice response body.
#[test]
fn voice_grok_session_websocket_via_stored_xai_credential() {
    let reply = r#"{"value":"ek_test","expires_at":1760000000}"#;
    let mut mock = spawn_fake_http_server("POST /realtime/client_secrets", "application/json", reply.as_bytes().to_vec(), 1);
    let server = start_server_with_env(&[("XAI_BASE_URL", mock.base_url.as_str())]);
    mock.start();
    let seeded = post_json(
        server.port,
        "/api/credential",
        r#"{"integrationID":"xai","value":{"type":"key","key":"stored-xai-key"}}"#,
    );
    assert_eq!(seeded.status, 200, "seed xai credential body: {}", seeded.body);
    let ws = post_json(
        server.port,
        "/api/experimental/voice/session",
        r#"{"model":"grok-voice-3.0","transport":{"type":"websocket"}}"#,
    );
    assert_eq!(ws.status, 200, "voice websocket body: {}", ws.body);
    assert_contains(&ws.body, "\"type\":\"websocket\"", "websocket transport type");
    assert_contains(&ws.body, "\"token\":\"ek_test\"", "websocket token");
    assert!(!ws.body.contains("stored-xai-key"), "stored key leaked in body: {}", ws.body);
    let captured = mock.requests();
    assert_eq!(captured.len(), 1, "fake xAI requests: {captured:?}");
    assert!(captured[0].starts_with("POST /realtime/client_secrets"), "request: {}", captured[0]);
    assert_contains(&captured[0], "Bearer stored-xai-key", "fake xAI bearer");
}

/// ACTIVE Round 22 (flipped leg (d) from the former ignored
/// `voice_session_live_entitlement_legs_ignored` remainder). Upstream
/// `voice.test.ts` error mapping (`handlers/voice.ts:37-42`:
/// `Voice.UnavailableError` -> 503 `ServiceUnavailableError`): the
/// fake service's literal `"unavailable"` model (fake-service stub
/// input, `voice.test.ts:57-58`) returns the canned
/// `{message:"OpenAI API key is required", service:"openai"}` 503.
/// Real core logic reaches the same tag for a catalogued model
/// without its provider credential (`packages/core/src/voice.ts:139-143`):
/// keyless `grok-voice-3.0` -> 503 with the upstream xai missing-key
/// message (`voice.ts:198`) and `service:"xai"`. Also pinned here:
/// grok + webrtc -> 400 (xai-realtime is websocket-only;
/// `realtime.ts:40,48-49`). The key-stripped `start_server` suffices —
/// both 503s are pre-mint credential checks, no provider call.
#[test]
fn voice_unavailable_and_grok_transport_errors() {
    let server = start_server();

    let unavailable = post_json(
        server.port,
        "/api/experimental/voice/session",
        r#"{"model":"unavailable","transport":{"type":"websocket"}}"#,
    );
    assert_eq!(unavailable.status, 503, "voice unavailable body: {}", unavailable.body);
    assert_contains(&unavailable.body, "\"_tag\":\"ServiceUnavailableError\"", "unavailable error tag");
    assert_contains(&unavailable.body, "\"service\":\"openai\"", "unavailable service");
    assert_contains(
        &unavailable.body,
        "\"message\":\"OpenAI API key is required\"",
        "unavailable message",
    );

    let grok_no_key = post_json(
        server.port,
        "/api/experimental/voice/session",
        r#"{"model":"grok-voice-3.0","transport":{"type":"websocket"}}"#,
    );
    assert_eq!(grok_no_key.status, 503, "voice grok no-key body: {}", grok_no_key.body);
    assert_contains(&grok_no_key.body, "\"_tag\":\"ServiceUnavailableError\"", "grok no-key error tag");
    assert_contains(&grok_no_key.body, "\"service\":\"xai\"", "grok no-key service");
    assert_contains(&grok_no_key.body, "XAI_API_KEY", "grok no-key message");

    let grok_rtc = post_json(
        server.port,
        "/api/experimental/voice/session",
        r#"{"model":"grok-voice-3.0","transport":{"type":"webrtc","sdp":"v=0"}}"#,
    );
    assert_eq!(grok_rtc.status, 400, "voice grok webrtc body: {}", grok_rtc.body);
    assert_contains(&grok_rtc.body, "\"_tag\":\"InvalidRequestError\"", "grok webrtc error tag");
}

/// Hermetic fake-mint coverage for grok voice transport lives in
/// `voice_grok_session_websocket_via_fake_xai` and
/// `voice_grok_session_websocket_via_stored_xai_credential`; the canonical
/// xAI websocket URL shape is pinned by
/// `routes_misc::artifact::xai_voice_tests::xai_canonical_realtime_websocket_url_shape`.
// ================= Round 20 SSE parity (handlers/event.ts + event-feed.ts) =================

/// Round 20 helper: `connect_sse` with a `Last-Event-ID` request header
/// (the header a browser EventSource resends on reconnect). Pure
/// addition mirroring `connect_sse`'s handshake; existing helper and
/// assertions untouched.
fn connect_sse_with_last_event_id(port: u16, path: &str, last_event_id: &str) -> SseConn {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3)).expect("connect SSE");
    stream.set_read_timeout(Some(Duration::from_millis(100))).expect("set read timeout");
    stream.set_write_timeout(Some(Duration::from_secs(5))).expect("set write timeout");
    let request =
        format!("GET {path} HTTP/1.1\r\nHost: {HOST}:{port}\r\nAccept: text/event-stream\r\nLast-Event-ID: {last_event_id}\r\n\r\n");
    stream.write_all(request.as_bytes()).expect("send SSE request");

    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    let deadline = Instant::now() + Duration::from_secs(5);
    let (header_end, sep_len) = loop {
        if let Some(found) = find_header_end(&raw) {
            break found;
        }
        assert!(Instant::now() < deadline, "timed out waiting for SSE headers for {path}");
        match stream.read(&mut buf) {
            Ok(0) => panic!("SSE connection closed before headers for {path}"),
            Ok(n) => raw.extend_from_slice(&buf[..n]),
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(err) => panic!("SSE header read failed: {err}"),
        }
    };
    let headers_text = String::from_utf8_lossy(&raw[..header_end]).into_owned();
    let mut lines = headers_text.lines();
    let status_line = lines.next().unwrap_or_default();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|t| t.parse().ok())
        .unwrap_or_else(|| panic!("malformed SSE status line: {status_line:?}"));
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':').map(|(k, v)| (k.trim().to_string(), v.trim().to_string())))
        .collect();
    SseConn {
        stream,
        chunk_raw: raw[header_end + sep_len..].to_vec(),
        decoded: Vec::new(),
        frame_pos: 0,
        status,
        headers,
    }
}

/// Round 20. Upstream `handlers/event.ts`: response headers are exactly
/// `Cache-Control: no-cache, no-transform`, `X-Accel-Buffering: no`,
/// `X-Content-Type-Options: nosniff` over `text/event-stream`, and the
/// heartbeat is a `: heartbeat` SSE comment every 15s
/// (`Stream.tick("15 seconds")`), merged into the stream. Probing the
/// old binary showed axum defaults instead: `no-cache` only, no
/// accel/nosniff headers, and an empty `:` comment at 15s.
#[test]
fn event_sse_headers_and_heartbeat_match_upstream() {
    let server = start_server();
    let mut conn = connect_sse(server.port, "/api/event");
    assert_eq!(conn.status, 200, "GET /api/event status");
    let cc = conn.header("cache-control").unwrap_or("");
    assert!(
        cc.contains("no-cache") && cc.contains("no-transform"),
        "cache-control must be `no-cache, no-transform`, got {cc:?}"
    );
    assert_eq!(conn.header("x-accel-buffering"), Some("no"), "x-accel-buffering header");
    assert_eq!(
        conn.header("x-content-type-options"),
        Some("nosniff"),
        "x-content-type-options header"
    );

    let seed = conn.read_frame(Duration::from_secs(3));
    assert_contains(&seed, "\"type\":\"server.connected\"", "seed frame before heartbeat");

    // Idle stream: the next frame must be the 15s `: heartbeat` comment.
    let started = Instant::now();
    let frame = conn
        .try_read_frame(Duration::from_secs(20))
        .expect("heartbeat comment frame within 20s");
    let elapsed = started.elapsed();
    assert_eq!(frame.trim(), ": heartbeat", "keepalive frame text (upstream `: heartbeat\\n\\n`)");
    assert!(
        elapsed >= Duration::from_secs(13) && elapsed <= Duration::from_secs(20),
        "heartbeat cadence ~15s, got {elapsed:?}"
    );
}

/// Round 20. Upstream `Event.ID.create()` is `evt_` + `ascending()`
/// (`packages/schema/src/identifier.ts`): 12 lowercase hex chars encoding
/// `timestamp_ms * 0x1000 + per-ms counter`, then 14 chars from
/// `[0-9A-Za-z]` — 30 chars total, strictly lexicographically increasing
/// in creation order. Frames carry no SSE `id:`/`event:` line (upstream
/// `EventFeed.frame` emits only `data: {json}\n\n`). The old binary
/// emitted 52-char all-hex ids (nanotime + counter).
#[test]
fn event_ids_match_upstream_ascending_format_and_order() {
    fn check_id(id: &str) {
        assert_eq!(id.len(), 30, "evt_ + 26 chars: {id}");
        assert!(id.starts_with("evt_"), "evt_ prefix: {id}");
        let hex = &id[4..16];
        assert!(
            hex.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "first 12 suffix chars are lowercase hex: {id}"
        );
        let suffix = &id[16..];
        assert_eq!(suffix.len(), 14, "14-char random suffix: {id}");
        assert!(suffix.chars().all(|c| c.is_ascii_alphanumeric()), "suffix is [0-9A-Za-z]: {id}");
    }

    let server = start_server();
    let mut conn = connect_sse(server.port, "/api/event");
    let seed = conn.read_frame(Duration::from_secs(3));
    assert!(seed.starts_with("data: "), "frame is a bare data: line, got: {seed}");
    assert!(
        !seed.contains("\nid:") && !seed.contains("\nevent:"),
        "no SSE id:/event: lines: {seed}"
    );
    // Envelope id via the `evt_` marker: `data` payloads may carry
    // their own nested `"id"` (e.g. session info) earlier in the frame.
    let mut ids = vec![format!("evt_{}", field_str(&seed, "\"id\":\"evt_"))];
    check_id(&ids[0]);

    for _ in 0..2 {
        let _ = create_session(server.port);
        let mut frame = conn.read_frame(Duration::from_secs(5));
        while !frame.contains("\"type\":\"session.created\"") {
            frame = conn.read_frame(Duration::from_secs(5));
        }
        let id = format!("evt_{}", field_str(&frame, "\"id\":\"evt_"));
        check_id(&id);
        ids.push(id);
    }
    assert!(
        ids.windows(2).all(|w| w[0] < w[1]),
        "event ids strictly increase in creation order: {ids:?}"
    );
}

/// Round 20. Upstream query schema (`protocol/src/groups/event.ts`):
/// `types` is `ArrayEnsure<Union<105 ServerDefinitions literals, rpc.*>>`;
/// values outside that set fail decode with 400 before subscribe
/// (including `server.connected`, which is sent but never requestable,
/// and the extension-only `experimental.space.*` types). The old binary
/// accepted every value as a (never-matching) filter.
#[test]
fn event_types_outside_schema_400_and_rpc_accepted() {
    let server = start_server();
    for path in [
        "/api/event?types=bogus.type",
        "/api/event?types=server.connected",
        "/api/event?types=experimental.space.updated",
        "/api/event?types=session.created&types=bogus.type",
        "/api/event?types=Session.Created",
    ] {
        let resp = http_request(server.port, "GET", path, None);
        assert_eq!(resp.status, 400, "{path} must be 400, body: {}", resp.body);
        assert_contains(&resp.body, "\"_tag\":\"InvalidRequestError\"", "400 error tag for {path}");
    }
    let bogus = http_request(server.port, "GET", "/api/event?types=bogus.type", None);
    assert_contains(&bogus.body, "bogus.type", "400 message names the invalid value");

    // `rpc.*` pattern values and repeated valid literals subscribe fine.
    let mut rpc = connect_sse(server.port, "/api/event?types=rpc.custom");
    assert_eq!(rpc.status, 200, "rpc.* types accepted");
    let seed = rpc.read_frame(Duration::from_secs(3));
    assert_contains(&seed, "\"type\":\"server.connected\"", "rpc-filtered stream still gets seed");
    let mut multi = connect_sse(server.port, "/api/event?types=session.created&types=credential.switched");
    assert_eq!(multi.status, 200, "repeated valid types accepted");
    let seed = multi.read_frame(Duration::from_secs(3));
    assert_contains(&seed, "\"type\":\"server.connected\"", "multi-filtered stream still gets seed");
}

/// Round 20. Upstream `EventFeed.publish` drops non-public events
/// (`!isOpenCodeEvent(event)`, `event-feed.ts:73`) before delivery:
/// only `server.connected`, ServerDefinitions types, and `rpc.*` reach
/// subscribers. Local-only bus types (`session.updated` from PATCH,
/// `session.compaction`) have no upstream V2 definition and must not
/// leak onto the wire — while public events on the same stream still
/// arrive (the stream itself stays open).
#[test]
fn event_non_public_bus_types_not_delivered() {
    let server = start_server();
    let mut conn = connect_sse(server.port, "/api/event");
    let _seed = conn.read_frame(Duration::from_secs(3));
    let session_id = create_session(server.port);
    let mut frame = conn.read_frame(Duration::from_secs(5));
    while !frame.contains("\"type\":\"session.created\"") {
        frame = conn.read_frame(Duration::from_secs(5));
    }

    // PATCH publishes the local-only `session.updated` bus event.
    let patch = http_request(
        server.port,
        "PATCH",
        &format!("/api/session/{session_id}"),
        Some("{\"title\":\"Round20\"}"),
    );
    assert_eq!(patch.status, 204, "PATCH session body: {}", patch.body);
    let deadline = Instant::now() + Duration::from_millis(700);
    let mut seen = String::new();
    while Instant::now() < deadline {
        if let Some(f) = conn.try_read_frame(Duration::from_millis(100)) {
            seen.push_str(&f);
            seen.push('\n');
        }
    }
    assert!(
        !seen.contains("\"type\":\"session.updated\""),
        "non-public session.updated must not reach SSE subscribers; frames: {seen}"
    );

    // Stream still alive: a public sentinel arrives.
    let resp = post_json(
        server.port,
        "/api/credential",
        r#"{"integrationID":"round20-gate","value":"sk-s","activate":true}"#,
    );
    assert_eq!(resp.status, 200, "gate sentinel credential body: {}", resp.body);
    // Credential creation publishes credential.updated then
    // credential.switched; skip the public updated frame.
    let deadline = Instant::now() + Duration::from_secs(5);
    let frame = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "timed out waiting for credential.switched");
        let frame = conn.read_frame(remaining);
        if frame.contains("\"type\":\"credential.switched\"") {
            break frame;
        }
    };
    assert!(
        frame.contains("\"type\":\"credential.switched\""),
        "public credential.switched still delivered after gated event: {frame}"
    );
}

/// Round 20. The upstream contract is volatile ("events during
/// disconnection are missed", protocol `event.subscribe` description):
/// there is no `Last-Event-ID` resume — frames carry no SSE `id:` field
/// for a client to resume from, the handler ignores the header, and a
/// reconnect starts fresh with a new `server.connected` seed + stream
/// id. Events published while disconnected are not replayed.
#[test]
fn event_reconnect_with_last_event_id_gets_no_replay() {
    let server = start_server();
    let mut first = connect_sse(server.port, "/api/event");
    let seed1 = first.read_frame(Duration::from_secs(3));
    let last_id = field_str(&seed1, "\"id\":\"");
    let stream1 = field_str(&seed1, "\"stream\":\"");
    drop(first);

    // Published while disconnected: missed by contract, never replayed.
    let missed_session = create_session(server.port);

    let mut second = connect_sse_with_last_event_id(server.port, "/api/event", &last_id);
    assert_eq!(second.status, 200, "reconnect status");
    let seed2 = second.read_frame(Duration::from_secs(3));
    assert_contains(&seed2, "\"type\":\"server.connected\"", "reconnect starts with a fresh seed");
    let stream2 = field_str(&seed2, "\"stream\":\"");
    assert_ne!(stream2, stream1, "reconnect gets a fresh stream id");
    assert_ne!(field_str(&seed2, "\"id\":\""), last_id, "reconnect seed has a fresh event id");

    assert!(
        second.try_read_frame(Duration::from_millis(600)).is_none(),
        "no replay of events missed during disconnection (incl. session {missed_session})"
    );

    // Live events flow normally on the reconnected stream.
    let live_session = create_session(server.port);
    let mut frame = second.read_frame(Duration::from_secs(5));
    while !frame.contains("\"type\":\"session.created\"") {
        frame = second.read_frame(Duration::from_secs(5));
    }
    assert_contains(&frame, &format!("\"sessionID\":\"{live_session}\""), "live event after reconnect");
}

/// Round 20. Upstream's query schema has only `types`: events are
/// streamed "across all server locations", and there is no
/// directory/session filtering parameter. Unknown params (including a
/// bogus `directory`/`sessionID`) are ignored rather than filtering
/// the stream.
#[test]
fn event_ignores_directory_and_session_query_params() {
    let server = start_server();
    let mut conn = connect_sse(server.port, "/api/event?directory=/nonexistent-probe-dir&sessionID=ses_bogus");
    assert_eq!(conn.status, 200, "unknown query params do not reject");
    let seed = conn.read_frame(Duration::from_secs(3));
    assert_contains(&seed, "\"type\":\"server.connected\"", "seed with ignored params");

    let session_id = create_session(server.port);
    let mut frame = conn.read_frame(Duration::from_secs(5));
    while !frame.contains("\"type\":\"session.created\"") {
        frame = conn.read_frame(Duration::from_secs(5));
    }
    assert_contains(
        &frame,
        &format!("\"sessionID\":\"{session_id}\""),
        "event in another directory/session still delivered (params ignored)",
    );
}

/// v2.6 voice discovery in the request's workspace location: a realtime
/// model configured only in the header-selected workspace's
/// `.opencode/opencode.json` appears when the hosted provider is connected,
/// and the response location echoes that workspace directory.
#[test]
fn voice_models_discover_realtime_models_in_request_location() {
    let server = start_server_with_env(&[("OPENCODE_API_KEY", "test-opencode-key")]);
    let workspace = std::env::temp_dir().join(format!("opencode-rust-voice-location-{}", unique_suffix()));
    std::fs::create_dir_all(workspace.join(".opencode")).expect("create workspace config dir");
    std::fs::write(
        workspace.join(".opencode/opencode.json"),
        r#"{"providers":{"opencode":{"models":{"jeff-live":{"name":"Jeff Live","type":"realtime","family":"gpt-live","realtime":{"protocol":"openai-live","transports":["webrtc"]},"settings":{"baseURL":"https://opencode.ai/inference/openai/v1"},"capabilities":{"tools":true,"input":["text","audio"],"output":["text","audio"]}}}}}}"#,
    )
    .expect("write workspace config");
    let workspace_str = workspace.display().to_string();
    let resp = http_request_with_headers(
        server.port,
        "GET",
        "/api/experimental/voice/models",
        None,
        &[("x-opencode-directory", &workspace_str)],
    );
    let _ = std::fs::remove_dir_all(&workspace);
    assert_eq!(resp.status, 200, "voice location models body: {}", resp.body);
    assert_contains(&resp.body, "\"model\":\"opencode/jeff-live\"", "workspace realtime model offered");
    assert_contains(&resp.body, "\"default\":\"opencode/jeff-live\"", "workspace realtime model default");
    assert_contains(&resp.body, "\"name\":\"Jeff Live\"", "workspace realtime model name");
    assert_contains(
        &resp.body,
        &format!("\"location\":{{\"directory\":\"{workspace_str}\"}}"),
        "voice models location echoes request workspace",
    );
}

/// v2.6 `generate.test.ts`: unknown transcription/speech models map to 404
/// ModelNotFoundError after request schema validation, and malformed
/// requests fail 400 InvalidRequestError before model resolution.
#[test]
fn generate_speech_and_transcription_validation_and_unknown_models() {
    let server = start_server();
    let cases = [
        (
            "/api/experimental/generate/transcription",
            r#"{"model":{"providerID":"nowhere","id":"nothing"},"audio":{"data":"UklGRg==","mime":"audio/wav"},"language":"en"}"#,
        ),
        (
            "/api/experimental/generate/speech",
            r#"{"model":{"providerID":"nowhere","id":"nothing"},"text":"Hello"}"#,
        ),
    ];
    for (path, body) in cases {
        let resp = post_json(server.port, path, body);
        assert_eq!(resp.status, 404, "{path} unknown model body: {}", resp.body);
        assert_contains(&resp.body, "\"_tag\":\"ModelNotFoundError\"", "unknown media model tag");
        assert_contains(&resp.body, "\"providerID\":\"nowhere\"", "unknown media model providerID");
        assert_contains(&resp.body, "\"modelID\":\"nothing\"", "unknown media model modelID");
        assert_contains(
            &resp.body,
            "\"message\":\"Model not found: nowhere/nothing\"",
            "unknown media model message",
        );
    }

    let invalid_speech = post_json(
        server.port,
        "/api/experimental/generate/speech",
        r#"{"model":{"providerID":"nowhere","id":"nothing"},"text":""}"#,
    );
    assert_eq!(invalid_speech.status, 400, "empty speech text body: {}", invalid_speech.body);
    assert_contains(&invalid_speech.body, "\"_tag\":\"InvalidRequestError\"", "empty speech text tag");
    assert_contains(&invalid_speech.body, "\"field\":\"text\"", "empty speech text field");

    let bad_speed = post_json(
        server.port,
        "/api/experimental/generate/speech",
        r#"{"model":{"providerID":"nowhere","id":"nothing"},"text":"Hi","speed":0}"#,
    );
    assert_eq!(bad_speed.status, 400, "bad speech speed body: {}", bad_speed.body);
    assert_contains(&bad_speed.body, "\"field\":\"speed\"", "bad speech speed field");

    let invalid_transcription = post_json(
        server.port,
        "/api/experimental/generate/transcription",
        r#"{"model":{"providerID":"nowhere","id":"nothing"},"audio":{"data":"not base64!","mime":"audio/wav"}}"#,
    );
    assert_eq!(
        invalid_transcription.status, 400,
        "invalid audio base64 body: {}",
        invalid_transcription.body
    );
    assert_contains(
        &invalid_transcription.body,
        "\"_tag\":\"InvalidRequestError\"",
        "invalid audio base64 tag",
    );
    assert_contains(
        &invalid_transcription.body,
        "\"field\":\"audio.data\"",
        "invalid audio base64 field",
    );

    for (path, body, capability) in [
        (
            "/api/experimental/generate/speech",
            r#"{"model":{"providerID":"opencode-go","id":"muse-ember-1.1-free"},"text":"Hi"}"#,
            "speech",
        ),
        (
            "/api/experimental/generate/transcription",
            r#"{"model":{"providerID":"opencode-go","id":"muse-ember-1.1-free"},"audio":{"data":"UklGRg==","mime":"audio/wav"}}"#,
            "transcription",
        ),
    ] {
        let wrong = post_json(server.port, path, body);
        assert_eq!(wrong.status, 422, "{path} wrong model type body: {}", wrong.body);
        assert_contains(&wrong.body, "\"_tag\":\"UnsupportedModelError\"", "wrong media model tag");
        assert_contains(&wrong.body, &format!("\"capability\":\"{capability}\""), "wrong media capability");
    }
}

/// v2.6 `generate.test.ts` / core `generate.test.ts`: transcription request
/// schema, multipart provider payload (model, file, language, prompt,
/// verbose timestamps), response normalization, and timestamp gating.
#[test]
fn generate_transcription_provider_payload_and_result() {
    let body = serde_json::json!({
        "text": "audio/wav whisper-test",
        "language": "EN",
        "duration": 1.5,
        "segments": [{"text": " Hi ", "start": 0.25, "end": 0.75}],
        "words": [{"word": "Hi", "start": 0.1, "end": 0.4}],
        "usage": {"input_tokens": 3, "output_tokens": 4}
    })
    .to_string();
    let mut mock = spawn_fake_http_server("POST /v1/audio/transcriptions", "application/json", body.into_bytes(), 2);
    let config = format!(
        r#"{{"providers":{{"mockmedia":{{"package":"@opencode/ai/providers/openai-compatible","settings":{{"baseURL":"{}/v1","apiKey":"mock-key","fetchModels":false}},"models":{{"whisper-test":{{"type":"transcription"}},"tts-test":{{"type":"speech"}}}}}}}}}}"#,
        mock.base_url
    );
    let server = start_server_with_config_env(Some(&config), &[]);
    mock.start();

    let plain = post_json(
        server.port,
        "/api/experimental/generate/transcription",
        r#"{"model":{"providerID":"mockmedia","id":"whisper-test"},"audio":{"data":"UklGRg==","mime":"audio/wav"}}"#,
    );
    assert_eq!(plain.status, 200, "plain transcription body: {}", plain.body);
    assert_contains(&plain.body, "\"data\":{", "transcription data envelope");
    assert_contains(&plain.body, "\"text\":\"audio/wav whisper-test\"", "transcription text");
    assert_contains(&plain.body, "\"language\":\"en\"", "transcription language lowercased");
    assert_contains(&plain.body, "\"duration\":1.5", "transcription duration");
    assert!(
        !plain.body.contains("\"segments\""),
        "plain response omits segments: {}",
        plain.body
    );
    assert!(!plain.body.contains("\"words\""), "plain response omits words: {}", plain.body);

    let timed = post_json(
        server.port,
        "/api/experimental/generate/transcription",
        r#"{"model":{"providerID":"mockmedia","id":"whisper-test"},"audio":{"data":"UklGRg==","mime":"audio/wav"},"language":"en","prompt":"OpenCode","timestamps":"word"}"#,
    );
    assert_eq!(timed.status, 200, "timed transcription body: {}", timed.body);
    assert_contains(&timed.body, "\"segments\":[{", "timed transcription segments");
    assert_contains(&timed.body, "\"text\":\"Hi\"", "segment text trimmed");
    assert_contains(&timed.body, "\"startSeconds\":0.25", "segment startSeconds");
    assert_contains(&timed.body, "\"endSeconds\":0.75", "segment endSeconds");
    assert_contains(&timed.body, "\"words\":[{", "timed transcription words");
    assert_contains(&timed.body, "\"startSeconds\":0.1", "word startSeconds");
    assert_contains(&timed.body, "\"tokens\":{\"input\":3,\"output\":4}", "transcription usage tokens");

    let requests = mock.requests();
    let first = &requests[0];
    assert!(first.starts_with("POST /v1/audio/transcriptions"), "request: {first}");
    assert_contains(first, "authorization: Bearer mock-key", "provider auth header");
    assert_contains(first, "content-type: multipart/form-data; boundary=", "multipart content type");
    assert_contains(first, "name=\"file\"; filename=\"audio.wav\"", "audio file part name");
    assert_contains(first, "Content-Type: audio/wav", "audio file part mime");
    assert_contains(first, "\r\n\r\nRIFF\r\n", "audio bytes decoded from base64");
    assert_contains(first, "name=\"model\"\r\n\r\nwhisper-test\r\n", "model form field");
    assert!(
        !first.contains("response_format"),
        "plain request has no timestamp response_format: {first}"
    );

    let second = &requests[1];
    assert_contains(second, "name=\"language\"\r\n\r\nen\r\n", "language form field");
    assert_contains(second, "name=\"prompt\"\r\n\r\nOpenCode\r\n", "prompt form field");
    assert_contains(
        second,
        "name=\"response_format\"\r\n\r\nverbose_json\r\n",
        "verbose response format",
    );
    assert_contains(
        second,
        "name=\"timestamp_granularities[]\"\r\n\r\nword\r\n",
        "timestamp granularity field",
    );
}

/// v2.6 `generate.test.ts`: speech request schema and provider JSON payload,
/// raw audio response with format media type and `cache-control: no-store`.
#[test]
fn generate_speech_provider_payload_and_audio_response() {
    let mut mock = spawn_fake_http_server("POST /v1/audio/speech", "audio/wav", b"RIFFfake".to_vec(), 1);
    let config = format!(
        r#"{{"providers":{{"mockmedia":{{"package":"@opencode/ai/providers/openai-compatible","settings":{{"baseURL":"{}/v1","apiKey":"mock-key","fetchModels":false}},"models":{{"tts-test":{{"type":"speech"}}}}}}}}}}"#,
        mock.base_url
    );
    let server = start_server_with_config_env(Some(&config), &[]);
    mock.start();

    let resp = post_json(
        server.port,
        "/api/experimental/generate/speech",
        r#"{"model":{"providerID":"mockmedia","id":"tts-test"},"text":"Hola [laughs]","voice":"A3b5TePKEPlJ2JbL6n1c","format":"wav","speed":1.1,"language":"es","instructions":"cheerful"}"#,
    );
    assert_eq!(resp.status, 200, "speech response body: {}", resp.body);
    assert_eq!(resp.header("content-type"), Some("audio/wav"), "speech media type");
    assert_eq!(resp.header("cache-control"), Some("no-store"), "speech cache control");
    assert_eq!(resp.body, "RIFFfake", "speech raw audio bytes");

    let requests = mock.requests();
    let request = &requests[0];
    assert!(request.starts_with("POST /v1/audio/speech"), "request: {request}");
    assert_contains(request, "authorization: Bearer mock-key", "speech provider auth");
    assert_contains(request, "content-type: application/json", "speech JSON content type");
    let body_start = request.find("\r\n\r\n").expect("request body separator") + 4;
    let body: serde_json::Value = serde_json::from_str(&request[body_start..]).expect("speech request JSON");
    assert_eq!(body["model"], serde_json::json!("tts-test"));
    assert_eq!(body["input"], serde_json::json!("Hola [laughs]"));
    assert_eq!(body["voice"], serde_json::json!("A3b5TePKEPlJ2JbL6n1c"));
    assert_eq!(body["response_format"], serde_json::json!("wav"));
    assert_eq!(body["speed"], serde_json::json!(1.1));
    assert_eq!(body["language"], serde_json::json!("es"));
    assert_eq!(body["instructions"], serde_json::json!("cheerful"));
}

// ================= v2.6 session asset index =================

const ASSET_PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
const ASSET_GIF_B64: &str = "R0lGODlhAQABAIAAAP///wAAACH5BAEAAAAALAAAAAABAAEAAAICRAEAOw==";
const ASSET_PNG_SHA: &str = "sha256:431ced6916a2a21a156e38701afe55bbd7f88969fbbfc56d7fe099d47f265460";
const ASSET_GIF_SHA: &str = "sha256:b1442e85b03bdcaf66dc58c7abb98745dd2687d86350be9a298a1d9382ac849b";

fn import_asset_session(port: u16, session_id: &str, directory: &std::path::Path, messages: serde_json::Value) -> serde_json::Value {
    let template = post_json(port, "/api/session", "{}");
    assert_eq!(template.status, 200, "create import template body: {}", template.body);
    let template_json: serde_json::Value = serde_json::from_str(&template.body).expect("template session JSON");
    let mut info = template_json["data"].clone();
    info["id"] = serde_json::json!(session_id);
    if let Some(obj) = info.as_object_mut() {
        obj.remove("revert");
    }
    let directory_str = directory.display().to_string();
    let payload = serde_json::json!({
        "info": info,
        "location": {"directory": directory_str},
        "messages": messages,
    });
    let imported = post_json(port, "/api/experimental/session/import", &payload.to_string());
    assert_eq!(imported.status, 200, "import session body: {}", imported.body);
    imported_json_data(&imported.body)
}

fn imported_json_data(body: &str) -> serde_json::Value {
    serde_json::from_str::<serde_json::Value>(body).unwrap_or_else(|_| panic!("invalid JSON body: {body}"))["data"].clone()
}

fn asset_list(port: u16, session_id: &str, query: &str) -> (u16, serde_json::Value) {
    let path = if query.is_empty() {
        format!("/api/experimental/session/{session_id}/asset")
    } else {
        format!("/api/experimental/session/{session_id}/asset?{query}")
    };
    let response = http_request(port, "GET", &path, None);
    let parsed = serde_json::from_str::<serde_json::Value>(&response.body)
        .unwrap_or_else(|_| panic!("asset route returned non-JSON status {} body: {}", response.status, response.body));
    (response.status, parsed)
}

fn asset_ids(value: &serde_json::Value) -> Vec<String> {
    value["data"]
        .as_array()
        .unwrap_or_else(|| panic!("asset data array missing: {value}"))
        .iter()
        .map(|asset| asset["id"].as_str().unwrap_or("").to_string())
        .collect()
}

fn asset_by_id<'a>(value: &'a serde_json::Value, id: &str) -> &'a serde_json::Value {
    value["data"]
        .as_array()
        .and_then(|rows| rows.iter().find(|asset| asset["id"] == id))
        .unwrap_or_else(|| panic!("asset {id} missing: {value}"))
}

fn file_url(path: &std::path::Path) -> String {
    format!("file://{}", path.display())
}

/// v2.6 `session-asset.test.ts` ("indexes a session's media and lists it by
/// type, source, message and page, before a staged revert"): upstream-derived
/// attachment/tool/document/generated/reply extraction, keys, blob ids,
/// filters, distinct counts, keyset cursors, and staged-revert visibility.
#[test]
fn session_asset_index_filters_cursors_and_staged_revert() {
    let server = start_server_with_config(Some(r#"{"experimental":{"session_asset":true,"media_blob":true}}"#));
    let project = server.directory.clone();
    std::fs::create_dir_all(project.join("out")).expect("mkdir out");
    std::fs::create_dir_all(project.join("generated")).expect("mkdir generated");
    std::fs::write(project.join("clip.mp4"), "video").expect("write clip");
    std::fs::write(project.join("out/still.png"), "image").expect("write still");
    std::fs::write(project.join("out/render.png"), "image").expect("write render");
    std::fs::write(project.join("out/extra.wav"), "audio").expect("write extra");
    let generated = project.join("generated/cat.png");
    std::fs::write(&generated, "image").expect("write generated");
    let still = project.join("out/still.png");
    let gone = project.join("gone.gif");

    let session_id = format!("ses_asset_{}", unique_suffix().replace('-', "_"));
    let messages = serde_json::json!([
        {
            "id": "msg_a",
            "type": "user",
            "text": "Look",
            "files": [
                {"data": ASSET_PNG_B64, "mime": "image/png", "source": {"type": "inline"}, "name": "shot.png"},
                {"data": ASSET_PNG_B64, "mime": "image/png", "source": {"type": "inline"}, "name": "copy.png"},
                {"data": ASSET_GIF_B64, "mime": "video/mp4", "source": {"type": "inline"}, "name": "demo.mp4"},
                {"data": ASSET_GIF_B64, "mime": "text/plain", "source": {"type": "inline"}, "name": "notes.txt"},
                {"data": ASSET_GIF_B64, "mime": "image/gif", "source": {"type": "uri", "uri": file_url(&still)}}
            ],
            "time": {"created": 100},
        },
        {
            "id": "msg_b",
            "type": "assistant",
            "agent": "build",
            "model": {"providerID": "test", "id": "test"},
            "content": [
                {
                    "type": "tool",
                    "id": "call_read",
                    "name": "read",
                    "executed": true,
                    "state": {
                        "status": "completed",
                        "input": {},
                        "content": [
                            {"type": "text", "text": "Read it"},
                            {"type": "file", "uri": format!("data:image/gif;base64,{ASSET_GIF_B64}"), "mime": "image/gif"}
                        ]
                    },
                    "time": {"created": 110, "ran": 111, "completed": 112}
                },
                {
                    "type": "tool",
                    "id": "call_write",
                    "name": "write",
                    "executed": true,
                    "state": {
                        "status": "completed",
                        "input": {"path": "out/render.png", "content": ""},
                        "content": [{"type": "text", "text": "Wrote it"}]
                    },
                    "time": {"created": 113, "ran": 114, "completed": 115}
                },
                {
                    "type": "text",
                    "text": format!(
                        "Rendered `clip.mp4` and `/out/still.png` (also `project/out/still.png`), not missing.mp4 or @shot.png."
                    )
                },
                {
                    "type": "text",
                    "text": format!("Again: clip.mp4, in `{}/`", project.join("out").display())
                },
                {"type": "text", "text": "Then `extra.wav`"}
            ],
            "finish": "stop",
            "time": {"created": 110, "completed": 120},
        },
        {
            "id": "msg_c",
            "type": "synthetic",
            "text": format!("Image request finished. Saved image: {} (test/image).", generated.display()),
            "metadata": {"source": "generate_image", "state": "completed"},
            "time": {"created": 100},
        },
        {
            "id": "msg_d",
            "type": "assistant",
            "agent": "build",
            "model": {"providerID": "test", "id": "test"},
            "content": [{"type": "text", "text": "Rendering `clip.mp4`"}],
            "time": {"created": 130},
        },
        {
            "id": "msg_e",
            "type": "user",
            "text": "Later",
            "files": [{
                "data": ASSET_GIF_B64,
                "mime": "image/gif",
                "source": {"type": "uri", "uri": file_url(&gone)}
            }],
            "time": {"created": 100},
        }
    ]);
    import_asset_session(server.port, &session_id, &project, messages);

    let (status, all) = asset_list(server.port, &session_id, "");
    assert_eq!(status, 200, "GET assets body: {all}");
    let ids = asset_ids(&all);
    assert_eq!(
        ids,
        vec![
            "msg_a:file:0",
            "msg_a:file:2",
            "msg_a:file:4",
            "msg_b:tool:call_read:1",
            "msg_b:written:call_write",
            "msg_b:text:0:0",
            "msg_b:text:0:1",
            "msg_b:text:2:0",
            "msg_c:generated:0",
            "msg_e:file:0",
        ],
        "asset ids/order"
    );
    assert!(all["cursor"].get("next").is_none(), "single page has no cursor: {all}");
    assert_eq!(asset_by_id(&all, "msg_a:file:0")["key"], serde_json::json!(ASSET_PNG_SHA));
    assert_eq!(asset_by_id(&all, "msg_a:file:2")["key"], serde_json::json!(ASSET_GIF_SHA));
    let file_asset = asset_by_id(&all, "msg_a:file:4");
    assert_eq!(file_asset["path"], serde_json::json!(still.display().to_string()));
    assert_eq!(file_asset["environmentID"], serde_json::json!("local"));
    assert_eq!(file_asset["bytes"], serde_json::json!(43));
    assert!(
        file_asset["blobID"].as_str().is_some_and(|id| id.starts_with("blob_")),
        "file asset keeps blobID: {file_asset}"
    );
    let reply_video = asset_by_id(&all, "msg_b:text:0:0");
    assert_eq!(reply_video["sessionID"], serde_json::json!(session_id));
    assert_eq!(reply_video["messageID"], serde_json::json!("msg_b"));
    assert_eq!(reply_video["mime"], serde_json::json!("video/mp4"));
    assert_eq!(reply_video["name"], serde_json::json!("clip.mp4"));
    assert_eq!(reply_video["bytes"], serde_json::json!(5));
    assert_eq!(reply_video["time"]["created"], serde_json::json!(110));
    assert_eq!(
        asset_by_id(&all, "msg_c:generated:0")["key"],
        serde_json::json!(format!("file:local:{}", generated.display()))
    );
    assert_eq!(asset_by_id(&all, "msg_e:file:0")["key"], serde_json::json!(ASSET_GIF_SHA));

    let (_, again) = asset_list(server.port, &session_id, "");
    assert_eq!(again, all, "indexing again changes nothing");

    let (_, distinct) = asset_list(server.port, &session_id, "distinct=true");
    assert_eq!(
        asset_ids(&distinct),
        vec![
            "msg_a:file:0",
            "msg_a:file:2",
            "msg_a:file:4",
            "msg_b:written:call_write",
            "msg_b:text:0:0",
            "msg_b:text:2:0",
            "msg_c:generated:0",
        ],
        "distinct first appearances"
    );
    let (_, videos) = asset_list(server.port, &session_id, "type=video");
    assert_eq!(asset_ids(&videos), vec!["msg_a:file:2", "msg_b:text:0:0"]);
    let (_, replies) = asset_list(server.port, &session_id, "source=reply&messageID=msg_b");
    assert_eq!(asset_ids(&replies), vec!["msg_b:text:0:0", "msg_b:text:0:1", "msg_b:text:2:0"]);
    let (_, first) = asset_list(server.port, &session_id, "limit=3");
    assert_eq!(asset_ids(&first), ids[..3].to_vec());
    let next = first["cursor"]["next"].as_str().expect("first page next cursor").to_string();
    let (_, second) = asset_list(server.port, &session_id, &format!("limit=3&cursor={next}"));
    assert_eq!(asset_ids(&second), ids[3..6].to_vec());
    assert_eq!(
        [&first, &second].into_iter().flat_map(asset_ids).collect::<Vec<_>>(),
        ids[..6].to_vec(),
        "pages concatenate in order"
    );
    assert!(second["cursor"].get("next").is_some(), "second page has next: {second}");
    let (_, newest) = asset_list(server.port, &session_id, "order=desc&limit=5");
    let newest_next = newest["cursor"]["next"].as_str().expect("desc next cursor").to_string();
    let (_, older) = asset_list(server.port, &session_id, &format!("order=desc&limit=5&cursor={newest_next}"));
    let mut paged = asset_ids(&newest);
    paged.extend(asset_ids(&older));
    let mut reversed = ids.clone();
    reversed.reverse();
    assert_eq!(paged, reversed, "descending pages cover all reversed");
    assert!(older["cursor"].get("next").is_none(), "last desc page has no next: {older}");
    let (_, visual) = asset_list(server.port, &session_id, "type=image&type=video&distinct=true&counts=true");
    assert!(
        asset_ids(&visual).iter().all(|id| !id.contains("extra.wav")),
        "visual filter excludes audio"
    );
    assert_eq!(
        visual["counts"],
        serde_json::json!({"image": 4, "video": 2, "audio": 1, "document": 0}),
        "counts leave type filter out"
    );

    let stage = post_json(
        server.port,
        &format!("/api/session/{session_id}/revert/stage"),
        r#"{"messageID":"msg_c","files":false}"#,
    );
    assert_eq!(stage.status, 200, "stage revert body: {}", stage.body);
    let (_, reverted) = asset_list(server.port, &session_id, "");
    let reverted_messages: Vec<String> = reverted["data"]
        .as_array()
        .expect("reverted data")
        .iter()
        .map(|asset| asset["messageID"].as_str().unwrap_or("").to_string())
        .collect();
    assert_eq!(
        reverted_messages,
        vec!["msg_a", "msg_a", "msg_a", "msg_b", "msg_b", "msg_b", "msg_b", "msg_b"],
        "staged revert hides boundary and later messages silently"
    );
    let clear = http_request(server.port, "DELETE", &format!("/api/session/{session_id}/revert"), None);
    assert_eq!(clear.status, 204, "clear revert body: {}", clear.body);
    let (_, cleared) = asset_list(server.port, &session_id, "");
    assert_eq!(asset_ids(&cleared), ids, "clearing revert restores visible assets");
}

/// v2.6 `session-asset.test.ts` ("keeps a listed session's assets current with
/// events"): live asset events on revert commit + move, and resolved path move.
#[test]
fn session_asset_events_on_revert_commit_and_move() {
    let server = start_server_with_config(Some(r#"{"experimental":{"session_asset":true,"media_blob":false}}"#));
    let root = server.directory.clone();
    let project = root.join("project");
    let elsewhere = root.join("elsewhere");
    std::fs::create_dir_all(&project).expect("mkdir project");
    std::fs::create_dir_all(&elsewhere).expect("mkdir elsewhere");
    std::fs::write(elsewhere.join("clip.mp4"), "video").expect("write moved clip");
    let session_id = format!("ses_live_{}", unique_suffix().replace('-', "_"));
    let messages = serde_json::json!([
        {
            "id": "msg_a",
            "type": "user",
            "text": "Look",
            "files": [{"data": ASSET_PNG_B64, "mime": "image/png", "source": {"type": "inline"}}],
            "time": {"created": 100},
        },
        {
            "id": "msg_b",
            "type": "assistant",
            "agent": "build",
            "model": {"providerID": "test", "id": "test"},
            "content": [{"type": "text", "text": "Rendered `clip.mp4`"}],
            "finish": "stop",
            "time": {"created": 110, "completed": 120},
        },
        {
            "id": "msg_c",
            "type": "user",
            "text": "One more",
            "files": [{"data": ASSET_GIF_B64, "mime": "image/gif", "source": {"type": "inline"}}],
            "time": {"created": 130},
        }
    ]);
    import_asset_session(server.port, &session_id, &project, messages);
    let (status, before) = asset_list(server.port, &session_id, "");
    assert_eq!(status, 200, "before list: {before}");
    assert_eq!(asset_ids(&before), vec!["msg_a:file:0", "msg_c:file:0"]);

    let mut stream = connect_sse(server.port, "/api/event?types=session.asset.added&types=session.asset.removed");
    assert_eq!(stream.status, 200, "asset event stream status");
    let seed = stream.read_frame(Duration::from_secs(3));
    assert_contains(&seed, "\"type\":\"server.connected\"", "asset stream seed");

    let staged = post_json(
        server.port,
        &format!("/api/session/{session_id}/revert/stage"),
        r#"{"messageID":"msg_c","files":false}"#,
    );
    assert_eq!(staged.status, 200, "stage revert body: {}", staged.body);
    let committed = http_request(server.port, "POST", &format!("/api/session/{session_id}/revert/commit"), None);
    assert_eq!(committed.status, 204, "commit revert status: {}", committed.body);
    let frame = stream.read_frame(Duration::from_secs(5));
    assert_contains(&frame, "\"type\":\"session.asset.removed\"", "removed event type");
    assert_contains(&frame, "\"assetID\":\"msg_c:file:0\"", "removed asset id");
    let (_, after) = asset_list(server.port, &session_id, "");
    assert_eq!(asset_ids(&after), vec!["msg_a:file:0"]);

    let moved = post_json(
        server.port,
        &format!("/api/session/{session_id}/move"),
        &serde_json::json!({"directory": elsewhere.display().to_string()}).to_string(),
    );
    assert_eq!(moved.status, 204, "move session status: {}", moved.body);
    let frame = stream.read_frame(Duration::from_secs(5));
    assert_contains(&frame, "\"type\":\"session.asset.added\"", "added event type");
    assert_contains(&frame, "\"id\":\"msg_b:text:0:0\"", "added asset id");
    let (_, moved_list) = asset_list(server.port, &session_id, "");
    assert_eq!(asset_ids(&moved_list), vec!["msg_a:file:0", "msg_b:text:0:0"]);
    assert_eq!(
        asset_by_id(&moved_list, "msg_b:text:0:0")["path"],
        serde_json::json!(elsewhere.join("clip.mp4").display().to_string()),
        "moved reply resolves against new directory"
    );
}

/// v2.6 `session-asset.test.ts` ("answers 503 while the session_asset flag is
/// off") plus query schema validation and 404 shape on the enabled route.
#[test]
fn session_asset_flag_off_503_and_query_validation() {
    let off = start_server_with_config(Some(r#"{"experimental":{"session_asset":false}}"#));
    let (status, body) = asset_list(off.port, "ses_00000000000000000000000000", "");
    assert_eq!(status, 503, "flag off status: {body}");
    assert_eq!(body["_tag"], serde_json::json!("ServiceUnavailableError"));
    assert_eq!(
        body["message"],
        serde_json::json!("Session assets are off. Turn on the session_asset flag.")
    );
    assert_eq!(body["service"], serde_json::json!("session_asset"));

    let on = start_server_with_config(Some(r#"{"experimental":{"session_asset":true}}"#));
    let (status, body) = asset_list(on.port, "ses_00000000000000000000000000", "");
    assert_eq!(status, 404, "missing session body: {body}");
    assert_eq!(body["_tag"], serde_json::json!("SessionNotFoundError"));
    for query in [
        "type=bogus",
        "order=sideways",
        "counts=yes",
        "distinct=1",
        "source=other",
        "messageID=not-a-message",
        "limit=0",
        "limit=abc",
        "cursor=not-a-cursor",
        "cursor=1.2.3",
        "source=user&source=tool",
    ] {
        let (status, body) = asset_list(on.port, "ses_00000000000000000000000000", query);
        assert_eq!(status, 400, "invalid query {query} status: {body}");
        assert_eq!(
            body["_tag"],
            serde_json::json!("InvalidRequestError"),
            "invalid query {query}: {body}"
        );
    }
}

/// v2.6 `session-asset.test.ts` ("indexes path attachments, file:// URLs and
/// legacy notices, skips code blocks, and survives a missing directory") and
/// the documents/source-family coverage.
#[test]
fn session_asset_edges_attachments_mentions_and_documents() {
    let server = start_server_with_config(Some(r#"{"experimental":{"session_asset":true,"media_blob":false}}"#));
    let root = server.directory.clone();
    let project = root.join("docs_project");
    std::fs::create_dir_all(project.join("out")).expect("mkdir docs out");
    std::fs::create_dir_all(project.join("src")).expect("mkdir docs src");
    let clip = root.join("clip.mov");
    let shot = root.join("shot-one.png");
    let legacy = root.join("old.png");
    let fenced = project.join("fenced.png");
    let take = root.join("take.mov");
    for (path, content) in [
        (&clip, "video"),
        (&shot, "image"),
        (&legacy, "image"),
        (&fenced, "image"),
        (&take, "video"),
        (&project.join("spec.odt"), "bytes"),
        (&project.join("plan.docx"), "bytes"),
        (&project.join("paper.pdf"), "bytes"),
        (&project.join("out/summary.docx"), "bytes"),
        (&project.join("slides.pptx"), "bytes"),
        (&project.join("letter.rtf"), "bytes"),
        (&project.join("draft.rtf"), "bytes"),
        (&project.join("logo.svg"), "bytes"),
        (&project.join("notes.md"), "bytes"),
        (&project.join("todo.txt"), "bytes"),
        (&project.join("src/app.ts"), "bytes"),
        (&project.join("fake.png"), "bytes"),
    ] {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("mkdir file parent");
        }
        std::fs::write(path, content).expect("write fixture file");
    }
    let edge_session = format!("ses_edge_{}", unique_suffix().replace('-', "_"));
    let long_name = format!("{}.png", "a".repeat(300));
    let edges = serde_json::json!([
        {
            "id": "msg_a",
            "type": "user",
            "text": "Cut this",
            "metadata": {
                "displayText": "Cut this",
                "comments": [],
                "attachments": [
                    {"name": "clip.mov", "mime": "video/quicktime", "path": clip.display().to_string()},
                    {"name": "broken"}
                ]
            },
            "time": {"created": 100},
        },
        {
            "id": "msg_b",
            "type": "synthetic",
            "text": format!("Image request finished. Saved image: {} (test/image).", legacy.display()),
            "metadata": {"source": "experimental_image_generate", "state": "completed"},
            "time": {"created": 100},
        },
        {
            "id": "msg_c",
            "type": "assistant",
            "agent": "build",
            "model": {"providerID": "test", "id": "test"},
            "content": [
                {
                    "type": "tool", "id": "call_r1", "name": "read", "executed": true,
                    "state": {"status": "completed", "input": {"path": shot.display().to_string()},
                        "content": [{"type": "file", "uri": format!("data:image/png;base64,{ASSET_PNG_B64}"), "mime": "image/png"}]},
                    "time": {"created": 110, "ran": 111, "completed": 112}
                },
                {
                    "type": "tool", "id": "call_r2", "name": "read", "executed": true,
                    "state": {"status": "completed", "input": {"path": shot.display().to_string()},
                        "content": [{"type": "file", "uri": format!("data:image/png;base64,{ASSET_PNG_B64}"), "mime": "image/png"}]},
                    "time": {"created": 110, "ran": 111, "completed": 112}
                },
                {
                    "type": "tool", "id": "call_failed", "name": "read", "executed": true,
                    "state": {"status": "error", "input": {"path": fenced.display().to_string()},
                        "error": {"type": "unknown", "message": "nope"},
                        "content": [{"type": "file", "uri": format!("data:image/gif;base64,{ASSET_GIF_B64}"), "mime": "image/gif"}]},
                    "time": {"created": 110, "ran": 111, "completed": 112}
                },
                {
                    "type": "text",
                    "text": format!(
                        "Here it is: {}\nNot {}.\n```sh\nopen {}\n```",
                        file_url(&shot),
                        long_name,
                        fenced.display()
                    )
                }
            ],
            "finish": "stop",
            "time": {"created": 110, "completed": 120},
        },
        {
            "id": "msg_f",
            "type": "user",
            "text": "And this",
            "metadata": {
                "attachments": ["broken", {"name": "take.mov", "mime": "video/quicktime", "path": take.display().to_string()}]
            },
            "time": {"created": 100},
        }
    ]);
    import_asset_session(server.port, &edge_session, &root, edges);
    let (status, edge_list) = asset_list(server.port, &edge_session, "distinct=true&counts=true");
    assert_eq!(status, 200, "edge asset list: {edge_list}");
    let summary: Vec<(String, String, String, Option<String>)> = edge_list["data"]
        .as_array()
        .expect("edge data")
        .iter()
        .map(|asset| {
            (
                asset["id"].as_str().unwrap_or("").to_string(),
                asset["source"].as_str().unwrap_or("").to_string(),
                asset["type"].as_str().unwrap_or("").to_string(),
                asset["path"].as_str().map(str::to_string),
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            (
                "msg_a:attachment:0".into(),
                "user".into(),
                "video".into(),
                Some(clip.display().to_string())
            ),
            (
                "msg_b:generated:0".into(),
                "generated".into(),
                "image".into(),
                Some(legacy.display().to_string())
            ),
            (
                "msg_c:tool:call_r1:0".into(),
                "tool".into(),
                "image".into(),
                Some(shot.display().to_string())
            ),
            (
                "msg_f:attachment:1".into(),
                "user".into(),
                "video".into(),
                Some(take.display().to_string())
            ),
        ],
        "edge assets: {edge_list}"
    );
    assert_eq!(
        asset_by_id(&edge_list, "msg_c:tool:call_r1:0")["key"],
        serde_json::json!(format!("file:local:{}", shot.display()))
    );
    assert_eq!(
        asset_by_id(&edge_list, "msg_c:tool:call_r1:0")["environmentID"],
        serde_json::json!("local")
    );

    // Documents: user attachments/read reads/write writes/reply mentions and
    // plain RTF reads, while text files stay out.
    let doc_session = format!("ses_docs_{}", unique_suffix().replace('-', "_"));
    let at = |rel: &str| project.join(rel);
    let json_path = |rel: &str| at(rel).display().to_string();
    let pdf_b64 = "JVBERi0xLjc=";
    let pdf_sha = "sha256:6eac2d5e4c4f0e8c4e1d54a2a070fd3d7c46c4570e70dcd3e02c2c3d9f7d0a71";
    // compute actual key from bytes separately below; only check mime/source/id here.
    let _ = pdf_sha;
    let tool = |id: &str, name: &str, input: serde_json::Value, content: serde_json::Value| {
        serde_json::json!({
            "type": "tool", "id": id, "name": name, "executed": true,
            "state": {"status": "completed", "input": input, "content": content},
            "time": {"created": 110, "ran": 111, "completed": 112}
        })
    };
    let docx = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
    let docs_messages = serde_json::json!([
        {
            "id": "msg_da",
            "type": "user",
            "text": "Read these",
            "files": [
                {"data": pdf_b64, "mime": "application/pdf", "source": {"type": "inline"}, "name": "brief.pdf"},
                {"data": pdf_b64, "mime": "text/markdown", "source": {"type": "inline"}, "name": "notes.md"},
                {"data": pdf_b64, "mime": "application/vnd.oasis.opendocument.text",
                    "source": {"type": "uri", "uri": file_url(&at("spec.odt"))}},
                {"data": ASSET_PNG_B64, "mime": "image/png", "source": {"type": "inline"}, "name": "shot.png"},
                {"data": ASSET_PNG_B64, "mime": "text/plain", "source": {"type": "inline"}, "name": "inline.svg"}
            ],
            "metadata": {
                "attachments": [
                    {"name": "plan.docx", "mime": docx, "path": json_path("plan.docx")},
                    {"name": "draft.rtf", "mime": "text/plain", "path": json_path("draft.rtf")},
                    {"name": "logo.svg", "mime": "text/plain", "path": json_path("logo.svg")},
                    {"name": "notes.md", "mime": "text/plain", "path": json_path("notes.md")},
                    {"name": "todo.txt", "mime": "text/plain", "path": json_path("todo.txt")},
                    {"name": "app.ts", "mime": "text/plain", "path": json_path("src/app.ts")},
                    {"name": "fake.png", "mime": "text/plain", "path": json_path("fake.png")}
                ]
            },
            "time": {"created": 100},
        },
        {
            "id": "msg_db",
            "type": "assistant",
            "agent": "build",
            "model": {"providerID": "test", "id": "test"},
            "content": [
                tool("call_pdf", "read", serde_json::json!({"path": at("paper.pdf").display().to_string()}), serde_json::json!([
                    {"type": "text", "text": "PDF read successfully"},
                    {"type": "file", "uri": format!("data:application/pdf;base64,{pdf_b64}"), "mime": "application/pdf", "name": at("paper.pdf").display().to_string()}
                ])),
                tool("call_md", "read", serde_json::json!({"path": at("notes.md").display().to_string()}), serde_json::json!([{"type": "text", "text": "# Notes"}])),
                tool("call_grep", "grep", serde_json::json!({"path": at("letter.rtf").display().to_string()}), serde_json::json!([{"type": "text", "text": "Hi"}])),
                tool("call_doc", "write", serde_json::json!({"path": "out/summary.docx", "content": ""}), serde_json::json!([{"type": "text", "text": "Wrote"}])),
                tool("call_ts", "write", serde_json::json!({"path": "src/app.ts", "content": ""}), serde_json::json!([{"type": "text", "text": "Wrote"}])),
                {"type": "text", "text": "See `slides.pptx`, `notes.md`, todo.txt and `src/app.ts`."}
            ],
            "finish": "stop",
            "time": {"created": 110, "completed": 120},
        },
        {
            "id": "msg_dc",
            "type": "assistant",
            "agent": "build",
            "model": {"providerID": "test", "id": "test"},
            "content": [
                tool("call_rtf", "read", serde_json::json!({"path": at("letter.rtf").display().to_string()}), serde_json::json!([{"type": "text", "text": "{\\rtf1 Hi}"}]))
            ],
            "finish": "stop",
            "time": {"created": 110, "completed": 120},
        }
    ]);
    import_asset_session(server.port, &doc_session, &project, docs_messages);
    let (status, all_docs) = asset_list(server.port, &doc_session, "");
    assert_eq!(status, 200, "documents list: {all_docs}");
    let doc_rows: Vec<(String, String, String, String)> = all_docs["data"]
        .as_array()
        .expect("docs data")
        .iter()
        .map(|asset| {
            (
                asset["id"].as_str().unwrap_or("").to_string(),
                asset["source"].as_str().unwrap_or("").to_string(),
                asset["type"].as_str().unwrap_or("").to_string(),
                asset["mime"].as_str().unwrap_or("").to_string(),
            )
        })
        .collect();
    assert_eq!(
        doc_rows,
        vec![
            ("msg_da:file:0".into(), "user".into(), "document".into(), "application/pdf".into()),
            (
                "msg_da:file:2".into(),
                "user".into(),
                "document".into(),
                "application/vnd.oasis.opendocument.text".into()
            ),
            ("msg_da:file:3".into(), "user".into(), "image".into(), "image/png".into()),
            ("msg_da:attachment:0".into(), "user".into(), "document".into(), docx.into()),
            (
                "msg_da:attachment:1".into(),
                "user".into(),
                "document".into(),
                "application/rtf".into()
            ),
            ("msg_da:attachment:2".into(), "user".into(), "image".into(), "image/svg+xml".into()),
            (
                "msg_db:tool:call_pdf:1".into(),
                "tool".into(),
                "document".into(),
                "application/pdf".into()
            ),
            ("msg_db:written:call_doc".into(), "written".into(), "document".into(), docx.into()),
            (
                "msg_db:text:0:0".into(),
                "reply".into(),
                "document".into(),
                "application/vnd.openxmlformats-officedocument.presentationml.presentation".into()
            ),
            (
                "msg_dc:read:call_rtf".into(),
                "tool".into(),
                "document".into(),
                "application/rtf".into()
            ),
        ],
        "documents rows: {all_docs}"
    );
    assert_eq!(
        asset_by_id(&all_docs, "msg_db:tool:call_pdf:1")["name"],
        serde_json::json!("paper.pdf")
    );
    let rtf = asset_by_id(&all_docs, "msg_dc:read:call_rtf");
    assert_eq!(rtf["callID"], serde_json::json!("call_rtf"));
    assert_eq!(rtf["name"], serde_json::json!("letter.rtf"));
    assert_eq!(rtf["path"], serde_json::json!(at("letter.rtf").display().to_string()));
    let (_, docs_filtered) = asset_list(server.port, &doc_session, "type=document&counts=true");
    assert_eq!(
        asset_ids(&docs_filtered),
        doc_rows
            .iter()
            .filter(|row| row.2 == "document")
            .map(|row| row.0.clone())
            .collect::<Vec<_>>()
    );
    assert_eq!(
        docs_filtered["counts"],
        serde_json::json!({"image": 2, "video": 0, "audio": 0, "document": 8}),
        "documents counts"
    );

    // A session whose directory is gone still lists inline bytes.
    let orphan = format!("ses_orphan_{}", unique_suffix().replace('-', "_"));
    let missing_dir = root.join("gone");
    import_asset_session(
        server.port,
        &orphan,
        &missing_dir,
        serde_json::json!([
            {
                "id": "msg_d",
                "type": "user",
                "text": "Old",
                "files": [{"data": ASSET_PNG_B64, "mime": "image/png", "source": {"type": "inline"}}],
                "time": {"created": 100},
            },
            {
                "id": "msg_e",
                "type": "assistant",
                "agent": "build",
                "model": {"providerID": "test", "id": "test"},
                "content": [{"type": "text", "text": "See `clip.mov`"}],
                "finish": "stop",
                "time": {"created": 110, "completed": 120},
            }
        ]),
    );
    let (status, orphaned) = asset_list(server.port, &orphan, "");
    assert_eq!(status, 200, "orphaned session list: {orphaned}");
    assert_eq!(asset_ids(&orphaned), vec!["msg_d:file:0"]);
    assert_eq!(asset_by_id(&orphaned, "msg_d:file:0")["key"], serde_json::json!(ASSET_PNG_SHA));
}
