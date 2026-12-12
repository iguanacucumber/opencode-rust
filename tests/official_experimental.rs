//! Std-only port of the A-class experimental shapes already stubbed by
//! the Rust server, against upstream `packages/server/test/`.
//!
//! Classification (A/B/C for all 69 upstream server tests) and the
//! stub-vs-upstream divergences pinned here are documented in
//! `docs/official-classification.md`. Only the four ACTIVE tests below
//! assert behaviour `src/routes_misc.rs` already returns
//! (`accept_list` / `accept_empty`, l.626-703): env-secret list,
//! automation list, heap-dump POST, push settings PUT. Everything that
//! needs WS/SSE transport or TS internals (Effect services, plugins,
//! workerd, Iroh) is `#[ignore]`d with an upstream citation.
//!
//! No external crates: spawn `CARGO_BIN_EXE_opencode-rust` and speak
//! HTTP/1.1 over raw `TcpStream`s, mirroring `tests/conformance.rs`.

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PORT: u16 = 14219;
const HOST: &str = "127.0.0.1";

/// Serializes tests in this binary: every test binds the same fixed
/// `PORT`, so holding this lock for a server's whole lifetime keeps the
/// servers strictly sequential.
static SERIAL: Mutex<()> = Mutex::new(());

struct Server {
    child: Child,
    port: u16,
    directory: PathBuf,
    db_path: PathBuf,
    // Released only after `child` has been killed and reaped by `Drop`.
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
    let serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let suffix = unique_suffix();
    let directory = std::env::temp_dir().join(format!("opencode-rust-official-experimental-{suffix}"));
    std::fs::create_dir_all(&directory).expect("create temp directory for official-experimental server");
    let db_path = std::env::temp_dir().join(format!("opencode-rust-official-experimental-{suffix}.db"));

    let child = Command::new(env!("CARGO_BIN_EXE_opencode-rust"))
        .env("OPENCODE_RUST_PORT", PORT.to_string())
        .env("OPENCODE_RUST_HOST", HOST)
        .env("OPENCODE_RUST_DB", &db_path)
        .env("OPENCODE_RUST_DIRECTORY", &directory)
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
                Ok(Some(status)) => {
                    panic!("opencode-rust exited early with {status} before becoming ready")
                }
                Ok(None) => {}
                Err(err) => panic!("failed to poll opencode-rust child process: {err}"),
            }
            if let Ok((status, _)) = try_http_request("GET", self.port, "/api/info", None) {
                if status == 200 {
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

fn http_request(method: &str, port: u16, path: &str, body: Option<&str>) -> (u16, String) {
    try_http_request(method, port, path, body).unwrap_or_else(|err| panic!("{method} {path} failed: {err}"))
}

fn try_http_request(method: &str, port: u16, path: &str, body: Option<&str>) -> std::io::Result<(u16, String)> {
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
    header_value(headers, "transfer-encoding").is_some_and(|value| value.to_ascii_lowercase().contains("chunked"))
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

fn parse_response(raw: &[u8]) -> std::io::Result<(u16, String)> {
    let invalid = || {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "malformed HTTP response (no header terminator or status)",
        )
    };
    let (header_end, sep_len) = find_header_end(raw).ok_or_else(invalid)?;
    let headers = String::from_utf8_lossy(&raw[..header_end]).into_owned();
    let status: u16 = headers
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|token| token.parse().ok())
        .ok_or_else(invalid)?;

    let body = &raw[header_end + sep_len..];
    let decoded: Vec<u8> = if is_chunked(&headers) {
        decode_chunked(body).unwrap_or_else(|| body.to_vec())
    } else if let Some(len) = content_length(&headers) {
        body[..body.len().min(len)].to_vec()
    } else {
        body.to_vec()
    };
    Ok((status, String::from_utf8_lossy(&decoded).into_owned()))
}

/// Decodes a chunked body; `None` while the terminating chunk is incomplete.
fn decode_chunked(body: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    loop {
        if pos > body.len() {
            return None;
        }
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

fn assert_contains(body: &str, needle: &str, context: &str) {
    assert!(body.contains(needle), "{context}: expected {needle:?} in body: {body}");
}

fn assert_located_empty_list(status: u16, body: &str, server: &Server, context: &str) {
    assert_eq!(status, 200, "{context} body: {body}");
    assert_contains(body, "\"location\"", context);
    assert_contains(body, &server.directory.display().to_string(), context);
    assert_contains(body, "\"data\":[]", context);
}

/// Upstream: `env-secret.test.ts:44-92` — gated list behind
/// `experimental.env_secrets`, write-only CRUD, `EnvSecret.Summary`
/// (`{name, scope}`) values never echoing the secret.
/// Rust stub (`src/routes_misc.rs:699`, `accept_list`): ungated
/// `GET /api/experimental/secret` → `{location, data:[]}`; the extra
/// `location` envelope diverges from the spec `{data:[…]}` shape.
#[test]
fn env_secret_list_empty_stub_shape() {
    let server = start_server();
    let (status, body) = http_request("GET", server.port, "/api/experimental/secret?projectID=test-project", None);
    assert_located_empty_list(status, &body, &server, "env_secret_list_empty_stub_shape");
    assert!(
        !body.contains("sk_"),
        "env_secret_list_empty_stub_shape: no secret material may leak: {body}"
    );
}

/// Upstream: `automation.test.ts:84-98,172-189` — list by session /
/// directory / all, create/pause/resume/delete lifecycle.
/// Rust stub (`src/routes_misc.rs:693`, `accept_list`): ungated
/// `GET /api/experimental/automation` → `{location, data:[]}` on a
/// fresh server; upstream shape is `{data:[Automation.Info]}` with no
/// `location`, and 403 when `automations` is off.
#[test]
fn automation_list_empty_stub_shape() {
    let server = start_server();
    let (status, body) = http_request("GET", server.port, "/api/experimental/automation", None);
    assert_located_empty_list(status, &body, &server, "automation_list_empty_stub_shape");
}

/// Upstream: `heap-dump.test.ts:41-60` — POST `/api/debug/heap-dump`
/// is 401 without auth, 400 `InvalidRequestError` for a relative
/// `?directory=`, else 200 `{path, pid, memory}` and writes a private
/// snapshot file under the log dir.
/// Rust stub (`src/routes_misc.rs:703`, `accept_empty`): POST → 200
/// `{location, data:{}}`, no auth check, no snapshot written. This
/// test pins the stub divergence; replace it when the route is ported.
#[test]
fn heap_dump_post_stub_shape() {
    let server = start_server();
    let (status, body) = http_request("POST", server.port, "/api/debug/heap-dump", Some(""));
    assert_eq!(status, 200, "heap_dump_post_stub_shape body: {body}");
    assert_contains(&body, "\"location\"", "heap_dump_post_stub_shape");
    assert_contains(&body, "\"data\":{}", "heap_dump_post_stub_shape");
    assert!(
        !body.contains("\"path\":"),
        "heap_dump_post_stub_shape: stub must not claim a snapshot path yet: {body}"
    );
    assert!(
        !body.contains("\"memory\""),
        "heap_dump_post_stub_shape: stub must not claim heap memory yet: {body}"
    );
}

/// Upstream: `push-routes.test.ts:122-130` — PUT
/// `/api/experimental/push/settings` echoes `{data:{paused,until}}`
/// and the settings persist into `GET /api/experimental/push`.
/// Rust stub (`src/routes_misc.rs:700`, `accept_empty`): PUT → 200
/// `{location, data:{}}`, body ignored, nothing persisted. Device and
/// session-bell routes are not routed at all (see ignored test below).
#[test]
fn push_settings_put_stub_shape() {
    let server = start_server();
    let (status, body) = http_request(
        "PUT",
        server.port,
        "/api/experimental/push/settings",
        Some("{\"paused\":true,\"until\":9999999999999}"),
    );
    assert_eq!(status, 200, "push_settings_put_stub_shape body: {body}");
    assert_contains(&body, "\"location\"", "push_settings_put_stub_shape");
    assert_contains(&body, &server.directory.display().to_string(), "push_settings_put_stub_shape");
    assert_contains(&body, "\"data\":{}", "push_settings_put_stub_shape");
}

// ---------------------------------------------------------------------
// Ignored ports: B (WS/SSE transport) and C (TS internals) upstream
// files from docs/official-classification.md. Bodies are placeholders;
// each citation is the upstream behaviour that must be ported first.
// ---------------------------------------------------------------------

/// C: plugin-backed artifacts — `artifact.test.ts:29-111` writes a
/// custom plugin (`ctx.experimental.artifact.transform`), waits
/// `pluginsLoaded`, expects local + plugin S3 providers.
#[test]
#[ignore = "C: artifact plugin provider via serveRoutes/pluginsLoaded (artifact.test.ts:29-111)"]
fn artifact_plugin_backed_ignored() {
    panic!("port pending: custom artifact plugin transform (artifact.test.ts:29-111)");
}

/// A-class file, unported remainder: CRUD + scheduler —
/// `automation.test.ts:58-98` (create/pause/resume/delete),
/// `:210-308` (due runs, two servers sharing one database).
#[test]
#[ignore = "automation CRUD/scheduler beyond empty list stub (automation.test.ts:58-98,210-308)"]
fn automation_create_run_ignored() {
    panic!("port pending: automation lifecycle and due-run scheduler (automation.test.ts:58-98,210-308)");
}

/// C (+WS/SSE): `browser-tunnel.test.ts:1-21,72-200` — waits for the
/// `opencode.browser` plugin, RPC `Browser.Definition`, ticket-gated
/// WS upgrade, `StreamWire` tunnel frames, SSE attach events.
#[test]
#[ignore = "C+B: browser plugin RPC, ticket WS upgrade, StreamWire frames (browser-tunnel.test.ts:72-200)"]
fn browser_tunnel_ignored() {
    panic!("port pending: browser tunnel plugin RPC and WS upgrade (browser-tunnel.test.ts:72-200)");
}

/// A-class file, unported remainder: gating + write-only CRUD —
/// `env-secret.test.ts:44-106` (403 `ForbiddenError` while disabled,
/// PATCH `experimental.config`, set/list/remove, values never echoed).
#[test]
#[ignore = "env_secrets gate and write-only CRUD beyond empty list (env-secret.test.ts:44-106)"]
fn env_secret_gating_crud_ignored() {
    panic!("port pending: env_secrets gate and CRUD (env-secret.test.ts:44-106)");
}

/// A-class file, unported remainder: real snapshots —
/// `heap-dump.test.ts:41-122` (401/400 cases, `{path,pid,memory}`
/// payloads, snapshot files under the log dir, concurrent dumps).
#[test]
#[ignore = "real heap snapshot files, auth and 400 handling (heap-dump.test.ts:41-122)"]
fn heap_dump_snapshot_ignored() {
    panic!("port pending: heap snapshot files and auth (heap-dump.test.ts:41-122)");
}

/// C: injected Job service — `job.test.ts:29-60` captures
/// `Job.Service` via a `Layer.effect` override; lists by session,
/// kind, descendants until completion notice clears them.
#[test]
#[ignore = "C: fake Job.Service Layer override required to populate jobs (job.test.ts:29-60)"]
fn job_list_ignored() {
    panic!("port pending: Job service integration (job.test.ts:29-60)");
}

/// C: native Iroh binding — `machine-iroh.test.ts:10-25` imports
/// `loadBinding`, `Iroh`, `Machines/Identity/Join/Link` core services
/// and a fake machine worker over loopback Iroh endpoints.
#[test]
#[ignore = "C: native Iroh binding and core machine services (machine-iroh.test.ts:10-25)"]
fn machine_iroh_ignored() {
    panic!("port pending: Iroh machine link (machine-iroh.test.ts:10-25)");
}

/// C (+WS): `machine-link.test.ts:41-56` drives
/// `../src/handlers/machine` (`carrier/upgrade/keepalive`) directly,
/// `Link.connect` over WS, `TestClock` waits, fake worker process.
#[test]
#[ignore = "C+B: machine link handler, WS dial, TestClock (machine-link.test.ts:41-56)"]
fn machine_link_ignored() {
    panic!("port pending: machine-link WS endpoint (machine-link.test.ts:41-56)");
}

/// C (+WS): `machine-routes.test.ts:34-53` — `Iroh.Testing`
/// `provideService({offline, load: loadBinding})` injection and a
/// `ws:` dial of `MACHINE_LINK_PATH` against the real server.
#[test]
#[ignore = "C+B: Iroh.Testing injection and ws link dial (machine-routes.test.ts:34-53)"]
fn machine_routes_ignored() {
    panic!("port pending: machine routes over Iroh/WS (machine-routes.test.ts:34-53)");
}

/// C: replaced workspace driver — `machine-workspace-routes.test.ts:18-51`
/// (`Environment.makeMemoryDriver` + `WorkspaceDriver.node.replace`
/// registry with a broken provider) behind machine file read/list.
#[test]
#[ignore = "C: WorkspaceDriver.node.replace memory/broken drivers (machine-workspace-routes.test.ts:18-51)"]
fn machine_workspace_routes_ignored() {
    panic!("port pending: workspace driver registry (machine-workspace-routes.test.ts:18-51)");
}

/// C: direct schema unit tests — `options.test.ts:1-42`
/// (`Schema.decodeUnknownOption(ServerOptions)`, no HTTP).
#[test]
#[ignore = "C: direct ServerOptions schema decode unit tests (options.test.ts:1-42)"]
fn options_schema_ignored() {
    panic!("port pending: ServerOptions schema validation (options.test.ts:1-42)");
}

/// A-class file, unported remainder: device/session push CRUD —
/// `push-routes.test.ts:57-154` (register/list/remove device, session
/// bells, persisted settings). Only the settings PUT stub exists.
#[test]
#[ignore = "push device/session CRUD routes not routed in Rust (push-routes.test.ts:57-154)"]
fn push_device_crud_ignored() {
    panic!("port pending: push device/session routes (push-routes.test.ts:57-154)");
}

/// C: Effect tracer internals — `request-tracing.test.ts:6-50`
/// (`withoutParentSpan` direct import, custom `Tracer.make` /
/// `NativeSpan` parentage assertions).
#[test]
#[ignore = "C: Effect Tracer/NativeSpan internals (request-tracing.test.ts:8-50)"]
fn request_tracing_ignored() {
    panic!("port pending: request tracing spans (request-tracing.test.ts:8-50)");
}

/// B: SSE transport + space store — `space.test.ts:21-47` opens
/// `/api/event` and reads framed SSE chunks; sync/subscribe/write
/// follow a space across restart (`:47+`). Rust has no space routes.
#[test]
#[ignore = "B: /api/event SSE stream plus space sync/subscribe across restart (space.test.ts:21-47)"]
fn space_sse_ignored() {
    panic!("port pending: SSE event stream with space sync (space.test.ts:21-47)");
}

/// C: direct store layer graph — `space-store.test.ts:18-48`
/// (`LayerNode.compile(Database/Bus/SpaceStore)`, `recordedSql`,
/// `Deferred` revision gates, `EventFeed.make` streams).
#[test]
#[ignore = "C: SpaceStore/Bus/Database LayerNode graph and recorded SQL (space-store.test.ts:18-48)"]
fn space_store_ignored() {
    panic!("port pending: SpaceStore layer graph (space-store.test.ts:18-48)");
}

/// C: workerd profile — `workerd.test.ts:36-49`
/// (`ServerWorkerd.create` over Durable Object storage fixture,
/// replacement graph over core machine/pty/vcs/workspace services).
#[test]
#[ignore = "C: ServerWorkerd Durable Object profile (workerd.test.ts:36-49)"]
fn workerd_profile_ignored() {
    panic!("port pending: workerd profile (workerd.test.ts:36-49)");
}

/// C (+WS): `workerd-machine-link.test.ts:36-42` —
/// `WorkerdMachineLink` over an in-memory `WebSocketPair`, fake
/// worker dialling `Link.connect`, real Machines/Identity layers.
#[test]
#[ignore = "C+B: WorkerdMachineLink WebSocketPair (workerd-machine-link.test.ts:36-42)"]
fn workerd_machine_link_ignored() {
    panic!("port pending: workerd machine link (workerd-machine-link.test.ts:36-42)");
}
