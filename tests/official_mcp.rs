//! Std-only black-box port of upstream MCP / CodeMode / RPC / service-status
//! tests (see `docs/official-mcp-notes.md` for the full mapping).
//!
//! Upstream sources in `/tmp/opencode/upstream/packages/server/test/`:
//! `mcp-route.test.ts`, `client-mcp.test.ts`, `codemode-api.test.ts`,
//! `rpc-handler-errors.test.ts`, `service-status.test.ts`.
//!
//! Only assertions the current Rust stubs can already meet are active:
//! bare `/api/info` shape, the empty located `/api/mcp` and
//! `/api/plugin` list shapes, the located `/api/mcp/resource` empty
//! catalog, any-length experimental-MCP DELETE routing, the
//! MCP-App not-offered-tool 403, empty-registry
//! `rpc.unavailable` for an unknown RPC id, and the plugin-RPC
//! handler-errors trio against a fixture server carrying a
//! Promise-flavour broken plugin (`BROKEN_PLUGIN_JS` below).
//! Everything needing a real MCP
//! registry, a JS CodeMode runtime, auth beyond
//! the password gate, or a service-status
//! state machine is `#[ignore]`d with a
//! pointer to the upstream test and to the notes doc; ignored
//! tests carry real bodies that fail at their documented
//! first assertion, in-process ones panic when run explicitly
//! (`--ignored`) so they cannot pass vacuously. (Round14: client-MCP
//! WebSocket transport landed in src r13 — attaches/reload-1012/1011
//! are active real WS tests. Round15: ticket name@location binding +
//! persistent-shutdown close landed in src r14 — single-use,
//! invalid-name, and shutdown-while-attached flipped active.)
//!
//! No external crates: spawns `CARGO_BIN_EXE_opencode-rust` and speaks
//! HTTP/1.1 over raw `TcpStream`s, like `tests/conformance.rs`.

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PORT: u16 = 14217;
const HOST: &str = "127.0.0.1";

/// Deny-all provider policy fixture for the integration-policy tests below.
/// Rust `config::load(directory)` reads `<directory>/opencode.json`
/// (src/config.rs:61-88) and `provider.use` is a normalized policy action
/// (src/config.rs:1606-1618,2148), so this file is the config input the
/// routes owner is expected to enforce.
const PROVIDER_USE_DENY_ALL_CONFIG: &str = r#"{"policies":[{"action":"provider.use","resource":"*","effect":"deny"}]}"#;

/// Promise-flavour transcription of the upstream Effect fixture
/// (rpc-handler-errors.test.ts:12-26,41-50; §8.2 of
/// docs/r47-rpc-slice.md): the `handler` method throws
/// Error("private handler detail") and the `schema` method's
/// Standard-Schema validate throws Error("private schema detail")
/// during input parse. Served from a directory-form configured
/// plugin (`./broken-plugin`, upstream drops configured files).
/// Divergences: Promise flavour only (Effect plugins refused at
/// load), and a Standard-Schema validate throw maps to the defect
/// 500 here — upstream maps that subcase to a typed
/// `rpc.invalid_input` (core/src/rpc.ts:204-211; §6.4 divergence).
const BROKEN_PLUGIN_JS: &str = r#"export default {
  id: "broken-rpc",
  setup: async (ctx) => {
    await ctx.rpc.register(
      {
        id: "broken",
        methods: {
          handler: { input: { type: "string" }, output: { type: "string" } },
          schema: {
            input: {
              "~standard": {
                version: 1,
                vendor: "broken-test",
                validate: () => {
                  throw new Error("private schema detail");
                },
              },
            },
            output: { type: "string" },
          },
        },
        events: {},
      },
      {
        handler: async () => {
          throw new Error("private handler detail");
        },
        schema: async (input) => input,
      },
    );
  },
};
"#;

/// Fixture server for the RPC trio: temp location dir carrying
/// `broken-plugin/index.js` plus an `opencode.json` whose only entry
/// is the directory-form plugin `./broken-plugin`. The bare
/// `start_server()` (no fixture) keeps `broken` unknown and
/// `rpc.unavailable` — see `rpc_unknown_id_error_shape`.
fn start_server_with_broken_plugin() -> Server {
    start_server_with_files_pw_v(
        Some(r#"{"plugins":["./broken-plugin"]}"#),
        None,
        None,
        &[("broken-plugin/index.js", BROKEN_PLUGIN_JS)],
    )
}

/// Serializes tests in this binary: every server binds the same fixed
/// `PORT`, so holding this lock for a server's whole lifetime keeps
/// servers sequential.
static SERIAL: Mutex<()> = Mutex::new(());

struct Server {
    child: Child,
    port: u16,
    directory: PathBuf,
    db_path: PathBuf,
    // Released only after `child` is killed and reaped in `Drop`.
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
    start_server_with_config(None)
}

/// Variant spawn helper: the base helper already sets
/// `OPENCODE_RUST_DIRECTORY` to a fresh temp directory, but it creates that
/// directory empty, so a server started through it cannot see a fixture
/// `opencode.json` (policies included). This variant writes `opencode_json`
/// as `<directory>/opencode.json` before spawning, which is exactly the
/// file `config::load(directory)` merges (src/config.rs:73-88).
fn spawn_with_dir(opencode_json: &str) -> Server {
    start_server_with_config(Some(opencode_json))
}

/// Variant spawn helper: sets `OPENCODE_RUST_PASSWORD` (upstream codemode
/// fixture configures `password: "secret"`, codemode-api.test.ts:33), so the
/// main.rs basic-auth gate is active and unauthenticated /api/* is 401.
fn spawn_with_password(password: &str) -> Server {
    // Upstream configures app version "test-version" (codemode-api.test.ts:28);
    // the Rust info handler reads it from OPENCODE_RUST_VERSION (src/main.rs info).
    start_server_with_config_pw_v(None, Some(password), Some("test-version"))
}

fn start_server_with_config(opencode_json: Option<&str>) -> Server {
    start_server_with_config_pw(opencode_json, None)
}

fn start_server_with_config_pw(opencode_json: Option<&str>, password: Option<&str>) -> Server {
    start_server_with_config_pw_v(opencode_json, password, None)
}

fn start_server_with_config_pw_v(opencode_json: Option<&str>, password: Option<&str>, version: Option<&str>) -> Server {
    start_server_with_files_pw_v(opencode_json, password, version, &[])
}

/// Fixture spawn also writing extra files (relative paths under the
/// temp location directory, parent dirs created) before spawn — the
/// pre-spawn form the plugin-RPC fixture needs (§8.1 of
/// docs/r47-rpc-slice.md): files must exist when the server first
/// reads config, not be patched in afterwards.
fn start_server_with_files_pw_v(
    opencode_json: Option<&str>,
    password: Option<&str>,
    version: Option<&str>,
    files: &[(&str, &str)],
) -> Server {
    let serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let suffix = unique_suffix();
    let directory = std::env::temp_dir().join(format!("opencode-rust-official-mcp-{suffix}"));
    std::fs::create_dir_all(&directory).expect("create temp directory for official-mcp server");
    if let Some(content) = opencode_json {
        std::fs::write(directory.join("opencode.json"), content).expect("write fixture opencode.json");
    }
    for (relative, content) in files {
        let path = directory.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create fixture parent directory");
        }
        std::fs::write(&path, content).expect("write fixture file");
    }
    let db_path = std::env::temp_dir().join(format!("opencode-rust-official-mcp-{suffix}.db"));

    let child = Command::new(env!("CARGO_BIN_EXE_opencode-rust"))
        .env("OPENCODE_RUST_PORT", PORT.to_string())
        .env("OPENCODE_RUST_HOST", HOST)
        .env("OPENCODE_RUST_DB", &db_path)
        .env("OPENCODE_RUST_DIRECTORY", &directory)
        // Empty = no password (main.rs filters empty OPENCODE_RUST_PASSWORD),
        // hermetic against a password leaking in from the runner env.
        .env("OPENCODE_RUST_PASSWORD", password.unwrap_or(""))
        // Empty is filtered by the info handler (falls back to CARGO_PKG_VERSION).
        .env("OPENCODE_RUST_VERSION", version.unwrap_or(""))
        // Hermetic flag channel: unset means the Rust default `dev`
        // (src/config.rs flag_channel_from), so default-on flags (e.g.
        // `machines`) are on regardless of the test runner's environment.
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
                Ok(Some(status)) => {
                    panic!("opencode-rust exited early with {status} before becoming ready")
                }
                Ok(None) => {}
                Err(err) => panic!("failed to poll opencode-rust child process: {err}"),
            }
            if let Ok((status, _)) = try_http_get(self.port, "/api/info") {
                // 401 = responding under a password-configured auth gate.
                if status == 200 || status == 401 {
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

fn try_http_get(port: u16, path: &str) -> std::io::Result<(u16, String)> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let request = format!("GET {path} HTTP/1.1\r\nHost: {HOST}:{port}\r\nAccept: application/json\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes())?;
    let raw = read_response(&mut stream)?;
    parse_response(&raw)
}

fn http_get(port: u16, path: &str) -> (u16, String) {
    try_http_get(port, path).unwrap_or_else(|err| panic!("GET {path} failed: {err}"))
}

fn try_http_request(method: &str, port: u16, path: &str, body: Option<&str>) -> std::io::Result<(u16, String)> {
    try_http_request_with_header(method, port, path, body, None)
}

fn try_http_request_with_header(
    method: &str,
    port: u16,
    path: &str,
    body: Option<&str>,
    extra_header: Option<&str>,
) -> std::io::Result<(u16, String)> {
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
    if let Some(header) = extra_header {
        request.push_str(header);
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    request.push_str(payload);
    stream.write_all(request.as_bytes())?;
    let raw = read_response(&mut stream)?;
    parse_response(&raw)
}

fn http_request(method: &str, port: u16, path: &str, body: Option<&str>) -> (u16, String) {
    try_http_request(method, port, path, body).unwrap_or_else(|err| panic!("{method} {path} failed: {err}"))
}

fn http_post(port: u16, path: &str, body: &str) -> (u16, String) {
    http_request("POST", port, path, Some(body))
}

fn http_post_with_header(port: u16, path: &str, body: &str, header: &str) -> (u16, String) {
    try_http_request_with_header("POST", port, path, Some(body), Some(header)).unwrap_or_else(|err| panic!("POST {path} failed: {err}"))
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

fn assert_contains(body: &str, needle: &str, context: &str) {
    assert!(body.contains(needle), "{context}: expected {needle:?} in body: {body}");
}

fn assert_not_contains(body: &str, needle: &str, context: &str) {
    assert!(!body.contains(needle), "{context}: did not expect {needle:?} in body: {body}");
}

fn extract_string_field(body: &str, field: &str) -> String {
    let marker = format!("\"{field}\":\"");
    let start = body
        .find(&marker)
        .unwrap_or_else(|| panic!("expected {field:?} string field in body: {body}"))
        + marker.len();
    let rest = &body[start..];
    let end = rest
        .find('"')
        .unwrap_or_else(|| panic!("unterminated {field:?} field in body: {body}"));
    rest[..end].to_string()
}

fn extract_int_field(body: &str, field: &str) -> i64 {
    let marker = format!("\"{field}\":");
    let start = body
        .find(&marker)
        .unwrap_or_else(|| panic!("expected {field:?} integer field in body: {body}"))
        + marker.len();
    let rest = body[start..].trim_start();
    let end = rest.find(|c: char| c == ',' || c == '}' || c.is_whitespace()).unwrap_or(rest.len());
    rest[..end]
        .parse::<i64>()
        .unwrap_or_else(|err| panic!("expected {field:?} to be an integer in body: {body} ({err})"))
}

// ---- Active: shapes the current stubs already meet ----

/// Upstream `ServerInfo` is a bare object (no `location`/`data` wrapper):
/// `version` (string), `pid`, optional `hostname`, `urls`, `paths.tmp`,
/// optional `capabilities.persistentPty`
/// (protocol/src/groups/server.ts:5-21,45-47). CodeMode reads
/// `info.version` at the top level (codemode-api.test.ts:67-74,88).
/// Rust: src/main.rs `info` handler builds exactly these fields.
#[test]
fn info_shape_upstream_fields() {
    let server = start_server();
    let (status, body) = http_get(server.port, "/api/info");
    assert_eq!(status, 200, "GET /api/info body: {body}");
    let version = extract_string_field(&body, "version");
    assert!(!version.is_empty(), "info.version must be a non-empty string: {body}");
    assert_contains(&body, "\"pid\":", "info_shape_upstream_fields pid");
    assert_contains(&body, "\"hostname\":\"", "info_shape_upstream_fields hostname");
    assert_contains(
        &body,
        &format!("http://127.0.0.1:{PORT}"),
        "info_shape_upstream_fields urls contains bound url",
    );
    assert_contains(
        &body,
        "\"paths\":{\"tmp\":\"/tmp/opencode\"}",
        "info_shape_upstream_fields paths.tmp",
    );
    assert_contains(
        &body,
        "\"capabilities\":{\"persistentPty\":true}",
        "info_shape_upstream_fields capabilities",
    );
    assert!(
        !body.contains("\"data\"") && !body.contains("\"location\""),
        "GET /api/info must be bare ServerInfo, not a located response: {body}"
    );
}

/// Upstream `mcp.list`: `GET /api/mcp` returns
/// `Location.response(Array(Mcp.Server))` =
/// `{location:{directory}, data:[...]}` (protocol/src/groups/mcp.ts:29-32,
/// schema/src/location.ts:34-36). With no servers configured the data
/// array is empty, which is all the current stub can honestly claim.
/// Rust: src/routes_misc.rs `list_mcp` stub (`located(dir, [])`).
#[test]
fn mcp_list_empty_located_shape() {
    let server = start_server();
    let (status, body) = http_get(server.port, "/api/mcp");
    assert_eq!(status, 200, "GET /api/mcp body: {body}");
    assert_contains(&body, "\"data\":[]", "mcp_list_empty_located_shape data");
    assert_contains(&body, "\"location\"", "mcp_list_empty_located_shape location");
    assert_contains(
        &body,
        &server.directory.display().to_string(),
        "mcp_list_empty_located_shape location.directory value",
    );
}

/// Upstream `plugin.list`: `GET /api/plugin` returns
/// `Location.response(Array(Plugin.Info))` (protocol/src/groups/plugin.ts:10-13).
/// The builtin list always carries `opencode.browser` (r37:
/// `{id, source:{type:"builtin"}, features:{server:true},
/// state:{status:"active"}}`, internal.ts:270 + core/plugin.ts
/// slotInfo default — see official_pty browser region). The
/// plugin RPC registry behind rpc-handler-errors.test.ts remains
/// pending; see ignored tests below.
#[test]
fn plugin_list_contains_browser_builtin() {
    let server = start_server();
    let (status, body) = http_get(server.port, "/api/plugin");
    assert_eq!(status, 200, "GET /api/plugin body: {body}");
    assert_contains(&body, "\"id\":\"opencode.browser\"", "plugin_list browser id");
    assert_contains(&body, "\"source\":{\"type\":\"builtin\"}", "plugin_list browser source");
    assert_contains(&body, "\"features\":{\"server\":true}", "plugin_list browser features");
    assert_contains(&body, "\"state\":{\"status\":\"active\"}", "plugin_list browser state");
    assert_contains(&body, "\"location\"", "plugin_list location");
    assert_contains(
        &body,
        &server.directory.display().to_string(),
        "plugin_list_contains_browser_builtin location.directory value",
    );
}

// ---- Active: plugin routes vs spec (docs/spec/openapi.json plugin.*) ----
//
// Spec (`plugin.list|gui|check|update`, protocol/src/groups/plugin.ts):
// * `plugin.list` GET /api/plugin -> 200 located `Plugin.Info[]`
//   (builtin browser first; active local plugins follow).
// * `plugin.gui` GET /api/plugin/gui?id=... -> 200 located `Plugin.GuiBundle`
//   `{code, revision, options}`; missing/empty id -> 400 InvalidRequestError;
//   unknown id or no `./gui-experimental` bundle -> 404 PluginNotFoundError.
// * `plugin.check` POST /api/plugin/check -> 200 located `Plugin.Info[]`;
//   body `{target?}` required; unknown target -> 400 InvalidRequestError
//   `{message, field:"target"}`.
// * `plugin.update` POST /api/plugin/update -> 204 for empty targets;
//   body `{targets:string[]}` required; unknown target(s) -> 400
//   InvalidRequestError `{message, field:"targets"}`.

/// plugin.gui requires query `id` (400 InvalidRequestError) and returns
/// 404 `PluginNotFoundError` when no active plugin exports the bundle.
#[test]
fn plugin_gui_requires_id_and_returns_not_found_for_browser() {
    let server = start_server();
    let (status, body) = http_get(server.port, "/api/plugin/gui");
    assert_eq!(status, 400, "GET /api/plugin/gui without id body: {body}");
    assert_contains(&body, "\"_tag\":\"InvalidRequestError\"", "plugin.gui missing id tag");
    assert_contains(&body, "\"kind\":\"Payload\"", "plugin.gui missing id payload kind");

    let (status, body) = http_get(server.port, "/api/plugin/gui?id=");
    assert_eq!(status, 400, "GET /api/plugin/gui empty id body: {body}");
    assert_contains(&body, "\"_tag\":\"InvalidRequestError\"", "plugin.gui empty id tag");

    let (status, body) = http_get(server.port, "/api/plugin/gui?id=opencode.browser");
    assert_eq!(status, 404, "GET /api/plugin/gui browser id body: {body}");
    assert_contains(&body, "\"_tag\":\"PluginNotFoundError\"", "plugin.gui not found tag");
    assert_contains(&body, "\"pluginID\":\"opencode.browser\"", "plugin.gui not found pluginID");
    assert_contains(
        &body,
        "No active plugin with a ./gui-experimental bundle: opencode.browser",
        "plugin.gui not found message",
    );
}

/// plugin.check returns the located inventory array (not `{}`), rejects an
/// unknown target with the upstream InvalidRequestError shape, and rejects
/// malformed payloads.
#[test]
fn plugin_check_returns_inventory_and_validates_target() {
    let server = start_server();
    let (status, body) = http_post(server.port, "/api/plugin/check", "{}");
    assert_eq!(status, 200, "POST /api/plugin/check body: {body}");
    assert_contains(&body, "\"location\"", "plugin.check located wrapper");
    assert_contains(
        &body,
        &server.directory.display().to_string(),
        "plugin.check location.directory value",
    );
    assert_contains(&body, "\"data\":[{", "plugin.check data is Plugin.Info[]");
    assert_contains(&body, "\"id\":\"opencode.browser\"", "plugin.check includes browser inventory");

    let (status, body) = http_post(server.port, "/api/plugin/check", r#"{"target":"missing-package"}"#);
    assert_eq!(status, 400, "POST /api/plugin/check unknown target body: {body}");
    assert_contains(&body, "\"_tag\":\"InvalidRequestError\"", "plugin.check unknown target tag");
    assert_contains(&body, "\"field\":\"target\"", "plugin.check unknown target field");
    assert_contains(
        &body,
        "Plugin package is not in the current server inventory: missing-package",
        "plugin.check unknown target message",
    );

    let (status, body) = http_post(server.port, "/api/plugin/check", "not json");
    assert_eq!(status, 400, "POST /api/plugin/check malformed body: {body}");
    assert_contains(&body, "\"_tag\":\"InvalidRequestError\"", "plugin.check malformed tag");
}

/// plugin.update succeeds with 204 No Content for an empty targets array,
/// rejects unknown targets with the upstream error shape, and rejects
/// missing/wrong-typed payload fields.
#[test]
fn plugin_update_returns_204_or_validates_targets() {
    let server = start_server();
    let (status, body) = http_post(server.port, "/api/plugin/update", r#"{"targets":[]}"#);
    assert_eq!(status, 204, "POST /api/plugin/update empty targets body: {body}");
    assert!(body.is_empty(), "plugin.update 204 must have no body: {body}");

    let (status, body) = http_post(server.port, "/api/plugin/update", r#"{"targets":["missing-a","missing-b"]}"#);
    assert_eq!(status, 400, "POST /api/plugin/update unknown targets body: {body}");
    assert_contains(&body, "\"_tag\":\"InvalidRequestError\"", "plugin.update unknown targets tag");
    assert_contains(&body, "\"field\":\"targets\"", "plugin.update unknown targets field");
    assert_contains(
        &body,
        "Plugin packages are not in the current server inventory: missing-a, missing-b",
        "plugin.update unknown targets message",
    );

    let (status, body) = http_post(server.port, "/api/plugin/update", "{}");
    assert_eq!(status, 400, "POST /api/plugin/update missing targets body: {body}");
    assert_contains(&body, "\"_tag\":\"InvalidRequestError\"", "plugin.update missing targets tag");

    let (status, body) = http_post(server.port, "/api/plugin/update", r#"{"targets":"nope"}"#);
    assert_eq!(status, 400, "POST /api/plugin/update wrong targets type body: {body}");
    assert_contains(&body, "\"_tag\":\"InvalidRequestError\"", "plugin.update wrong targets tag");
}

const GUI_PLUGIN_JS: &str = r#"export default {
  id: "fixture.gui",
  setup: async (ctx) => {
    await ctx.rpc.register(
      { id: "fixture-rpc", methods: { ping: {} }, events: {} },
      { ping: async (input) => input },
    );
  },
};
"#;

const GUI_PLUGIN_MANIFEST: &str = "id = \"fixture-gui\"\nname = \"Fixture GUI\"\nversion = \"0.1.0\"\ncontract = \"1.19\"\n";

/// Loaded local Promise plugins appear in `GET /api/plugin` (builtin first,
/// local sorted) with upstream `Plugin.Info` shape, and their Psychoscript
/// `plugin.toml` `./gui-experimental` manifest/files are served by
/// `GET /api/plugin/gui`. Loading stays lazy until the location's plugin
/// registry is used via RPC.
#[test]
fn plugin_local_inventory_and_gui_bundle() {
    let server = start_server_with_files_pw_v(
        Some(r#"{"plugins":[{"package":"./gui-plugin","options":{"token":"secret"}}]}"#),
        None,
        None,
        &[
            (
                "gui-plugin/package.json",
                r#"{"name":"@fixture/gui-plugin","exports":{".":"./index.js","./gui-experimental":"./plugin.toml"}}"#,
            ),
            ("gui-plugin/index.js", GUI_PLUGIN_JS),
            ("gui-plugin/plugin.toml", GUI_PLUGIN_MANIFEST),
            ("gui-plugin/ui.js", "export const answer = 42\n"),
        ],
    );

    // Lazy: before the location's RPC registry is used only the builtin lists.
    let (status, body) = http_get(server.port, "/api/plugin");
    assert_eq!(status, 200, "GET /api/plugin before load body: {body}");
    assert_not_contains(&body, "fixture.gui", "plugin.list lazy before RPC load");

    let (status, body) = http_post(server.port, "/api/rpc/fixture-rpc/ping", r#"{"input":"hello"}"#);
    assert_eq!(status, 200, "POST /api/rpc/fixture-rpc/ping body: {body}");
    assert_contains(&body, "\"output\":\"hello\"", "fixture plugin RPC output");

    let (status, body) = http_get(server.port, "/api/plugin");
    assert_eq!(status, 200, "GET /api/plugin after load body: {body}");
    let browser = body
        .find("\"id\":\"opencode.browser\"")
        .unwrap_or_else(|| panic!("builtin browser missing: {body}"));
    let local = body
        .find("\"id\":\"fixture.gui\"")
        .unwrap_or_else(|| panic!("loaded local plugin missing: {body}"));
    assert!(
        local < browser,
        "plugin.list order is pre-builtins, local plugins, then post-builtins: {body}"
    );
    assert_contains(&body, "\"type\":\"local\"", "local plugin source type");
    assert_contains(
        &body,
        &format!("\"path\":\"{}\"", server.directory.join("gui-plugin").display()),
        "local plugin source path",
    );
    assert_contains(&body, "\"server\":true", "local plugin server feature");
    assert_contains(&body, "\"rpc\":true", "local plugin rpc feature");
    assert_contains(&body, "\"gui\":true", "local plugin gui feature");
    assert_contains(&body, "\"status\":\"active\"", "local plugin active state");

    let (status, body) = http_get(server.port, "/api/plugin/gui?id=fixture.gui");
    assert_eq!(status, 200, "GET /api/plugin/gui fixture body: {body}");
    assert_contains(&body, "\"location\"", "plugin.gui located wrapper");
    assert_contains(&body, "\"manifest\":", "plugin.gui manifest path");
    assert_contains(&body, "plugin.toml", "plugin.gui manifest is plugin.toml");
    assert_contains(&body, "\"options\":{\"token\":\"secret\"}", "plugin.gui options");
    assert_not_contains(&body, "\"files\":", "base plugin.gui omits files");
    let revision = extract_string_field(&body, "revision");
    assert_eq!(revision.len(), 64, "plugin.gui revision is sha256 hex: {body}");
    assert!(
        revision.chars().all(|ch| ch.is_ascii_hexdigit()),
        "plugin.gui revision hex: {revision}"
    );

    // include=files returns files and a distinct revision; matching revision omits them.
    let (status, with_files) = http_get(server.port, "/api/plugin/gui?id=fixture.gui&include=files");
    assert_eq!(status, 200, "GET /api/plugin/gui?include=files body: {with_files}");
    assert_contains(&with_files, "\"files\":[", "plugin.gui files array");
    assert_contains(&with_files, "\"path\":\"plugin.toml\"", "plugin.gui includes manifest");
    assert_contains(&with_files, "\"path\":\"ui.js\"", "plugin.gui includes source");
    let files_revision = extract_string_field(&with_files, "revision");
    assert_ne!(files_revision, revision, "files revision differs from base revision");
    let (status, unchanged) = http_get(
        server.port,
        &format!("/api/plugin/gui?id=fixture.gui&include=files&revision={files_revision}"),
    );
    assert_eq!(status, 200, "plugin.gui matching revision body: {unchanged}");
    assert_not_contains(&unchanged, "\"files\":", "matching revision omits files");
    assert_eq!(extract_string_field(&unchanged, "revision"), files_revision, "revision stable");

    // Revision is stable for unchanged inputs and changes when the manifest changes.
    let (status, same_body) = http_get(server.port, "/api/plugin/gui?id=fixture.gui");
    assert_eq!(status, 200, "GET /api/plugin/gui fixture repeat body: {same_body}");
    assert_eq!(extract_string_field(&same_body, "revision"), revision, "revision stable");

    std::fs::write(
        server.directory.join("gui-plugin/plugin.toml"),
        format!("{GUI_PLUGIN_MANIFEST}# edited\n"),
    )
    .expect("edit fixture GUI manifest");
    let (status, edited_body) = http_get(server.port, "/api/plugin/gui?id=fixture.gui");
    assert_eq!(status, 200, "GET /api/plugin/gui fixture edited body: {edited_body}");
    assert_ne!(
        extract_string_field(&edited_body, "revision"),
        revision,
        "revision changes when manifest changes"
    );
}

// ---- Active (expected-red): upstream integration-policy.test.ts HTTP slices ----
//
// Upstream fixture (integration-policy.test.ts:18-37) is config-content
// JSON (`content: JSON.stringify({... policies: [...]})`, :21-37) served
// over HTTP with `location[directory]` on every request (:44-60); the
// denied-connect slice is :77-79 (POST /api/integration/anthropic/connect/key
// with {key:"sk-test"} -> 400, {_tag:"InvalidRequestError",
// kind:"integration_policy"}) and the denied-provider slice is :90-91
// (GET /api/provider -> data []). The Rust-port adaptation pinned by the
// round-2 ignored test (tests/official_providers.rs:391-431) uses the
// deny-all `provider.use` policy below instead of upstream's
// `integration.connect`/`integration.use` pair (:31-36), and the
// openrouter integration (providers/mod.rs:17-20: provider id/integration
// openrouter) instead of anthropic.
//
// Expected-red today: routes_misc.rs registers only
// `GET /api/integration` (accept_list, :5274) — there is no
// `/api/integration/{id}/connect/key` route and no policy check in
// `credential_create` (:399-447) — and main.rs `list_providers`
// (:173-175) returns `registry.infos` unfiltered. Both tests are ACTIVE
// (not ignored) so they go green exactly when the routes owner implements
// the policy check; they fail until then.

/// integration-policy.test.ts:77-79 shape, via the round-2 ignored test
/// (official_providers.rs:401-412): with
/// `policies:[{action:"provider.use",resource:"*",effect:"deny"}]` in the
/// fixture `opencode.json`, POSTing a key for the (denied) openrouter
/// integration must be 400 InvalidRequestError / kind integration_policy,
/// not a stored credential.
#[test]
fn integration_policy_provider_use_deny_blocks_openrouter_connect_key() {
    let server = spawn_with_dir(PROVIDER_USE_DENY_ALL_CONFIG);
    let (status, body) = http_post(server.port, "/api/integration/openrouter/connect/key", r#"{"key":"sk-test"}"#);
    assert_eq!(status, 400, "POST /api/integration/openrouter/connect/key body: {body}");
    assert_contains(&body, "\"_tag\":\"InvalidRequestError\"", "integration_policy deny tag");
    assert_contains(&body, "\"kind\":\"integration_policy\"", "integration_policy deny kind");
}

/// integration-policy.test.ts:90-91: "The signed-out free tier and the
/// authored provider are both denied" — GET /api/provider data is [].
/// Under the deny-all `provider.use` fixture every built-in provider
/// (openrouter, opencode-go; providers/mod.rs:15-39) is denied, so the
/// located provider list must be empty, not merely filtered down to one.
#[test]
fn integration_policy_provider_use_deny_empties_provider_list() {
    let server = spawn_with_dir(PROVIDER_USE_DENY_ALL_CONFIG);
    let (status, body) = http_get(server.port, "/api/provider");
    assert_eq!(status, 200, "GET /api/provider body: {body}");
    assert_contains(&body, "\"data\":[]", "provider list empty under provider.use deny-all");
    assert_not_contains(&body, "\"id\":\"openrouter\"", "openrouter denied from provider list");
    assert_not_contains(&body, "\"id\":\"opencode-go\"", "opencode-go denied from provider list");
}

// ---- Active (expected-red until subagent1 lands in routes_misc): integration registry ----
//
// Spec: docs/spec/openapi.json `integration.get`
// (`GET /api/integration/{integrationID}`) returns 200 located
// `{location:{directory}, data:Integration.Info}` where
// `Integration.Info` requires exactly id/name/methods/connections
// (additionalProperties:false); 404 is
// `IntegrationNotFoundErrorEncoded` `{_tag:"IntegrationNotFoundError",
// integrationID, message}` (all required). `experimental.integration
// .wellknown.add` (`POST /api/experimental/integration/wellknown`)
// requires `{url}` in the request body and maps missing/invalid input
// to 400 `InvalidRequestErrorEncoded` `{_tag:"InvalidRequestError",
// message}`. `integration.connect.key` returns 204 on success;
// `credential.list` (`GET /api/credential`) returns
// `{data:Credential.Entry[]}` with required
// id/integrationID/label/active/value per entry.
//
// Expected-red today: routes_misc.rs registers only
// `GET /api/integration` (accept_list) and
// `POST /api/integration/{integrationID}/connect/key` — there is no
// `GET /api/integration/{integrationID}` handler and no wellknown
// route, so the first three tests below fail until subagent1 lands
// the registry in routes_misc. The connect/key allowed-path test
// exercises the already-registered handler (no policy config =>
// `provider_use_denied` is false) and should be green already; it
// pins that adding registry validation does not break the allowed
// path for a known integration (openrouter, providers/mod.rs:17-20).

/// integration.get for a known integration: 200 located wrapper,
/// `data.id == "openrouter"`, Integration.Info required fields
/// name (non-empty string) / methods / connections present.
#[test]
fn integration_get_openrouter_located_info_shape() {
    let server = start_server();
    let (status, body) = http_get(server.port, "/api/integration/openrouter");
    assert_eq!(status, 200, "GET /api/integration/openrouter body: {body}");
    assert_contains(&body, "\"location\"", "integration.get located wrapper");
    assert_contains(
        &body,
        &server.directory.display().to_string(),
        "integration.get location.directory value",
    );
    // Scope id/name lookups to the data object (JSON key order is alphabetical).
    let data_start = body.find("\"data\":{").expect("integration.get data object present");
    assert_eq!(
        extract_string_field(&body[data_start..], "id"),
        "openrouter",
        "integration.get data.id: {body}"
    );
    let name = extract_string_field(&body[data_start..], "name");
    assert!(!name.is_empty(), "integration.get data.name must be a non-empty string: {body}");
    assert_contains(&body, "\"methods\":[", "integration.get data.methods array");
    assert_contains(&body, "\"connections\":[", "integration.get data.connections array");
}

/// integration.get for an unknown id: 404
/// IntegrationNotFoundErrorEncoded `{_tag, integrationID, message}`.
#[test]
fn integration_get_unknown_is_404_integration_not_found() {
    let server = start_server();
    let (status, body) = http_get(server.port, "/api/integration/nope");
    assert_eq!(status, 404, "GET /api/integration/nope body: {body}");
    assert_contains(&body, "\"_tag\":\"IntegrationNotFoundError\"", "integration.get unknown tag");
    assert_eq!(
        extract_string_field(&body, "integrationID"),
        "nope",
        "integration.get unknown integrationID echoes path id: {body}"
    );
    let message = extract_string_field(&body, "message");
    assert!(!message.is_empty(), "integration.get unknown message must be non-empty: {body}");
}

/// experimental.integration.wellknown.add with `{}` (missing required
/// `url`): 400 InvalidRequestErrorEncoded `{_tag, message}`.
#[test]
fn experimental_integration_wellknown_empty_body_is_400_invalid_request() {
    let server = start_server();
    let (status, body) = http_post(server.port, "/api/experimental/integration/wellknown", "{}");
    assert_eq!(status, 400, "POST /api/experimental/integration/wellknown {{}} body: {body}");
    assert_contains(&body, "\"_tag\":\"InvalidRequestError\"", "wellknown empty tag");
    let message = extract_string_field(&body, "message");
    assert!(!message.is_empty(), "wellknown empty message must be non-empty: {body}");
}

/// integration.connect.key allowed path (no policy config => nothing
/// denied): 204, and the stored credential is visible in
/// `GET /api/credential` as an active entry for openrouter.
#[test]
fn integration_connect_key_allowed_without_policy_stores_active_credential() {
    let server = start_server();
    let (status, body) = http_post(server.port, "/api/integration/openrouter/connect/key", r#"{"key":"sk-test"}"#);
    assert_eq!(status, 204, "POST /api/integration/openrouter/connect/key (allowed) body: {body}");
    let (status, body) = http_get(server.port, "/api/credential");
    assert_eq!(status, 200, "GET /api/credential body: {body}");
    assert_contains(&body, "\"data\":[", "credential.list data array");
    assert_contains(
        &body,
        "\"integrationID\":\"openrouter\"",
        "credential.list contains openrouter integrationID",
    );
    assert_contains(&body, "\"active\":true", "credential.list openrouter credential is active");
}

// ---- Active (expected-red until routes owner/main lands): client-mcp token + pairing ----
//
// Spec verified against docs/spec/openapi.json (paths + components):
//
// * `experimental.mcp.client.token` — POST /api/experimental/client-mcp/token:
//   required query `name`, optional query `location[directory]`, optional
//   header `x-opencode-ticket` ("Must be 1; requests without it are
//   refused"). 200 response is the located wrapper
//   `{location: Location.PublicRef{directory}, data: PtyTicket.ConnectToken}`
//   (`additionalProperties: false`, both required) where ConnectToken
//   requires `ticket` (string) and `expires_in` (integer, exclusiveMinimum 0).
//   Errors: 400 InvalidRequestError, 401 UnauthorizedError,
//   403 ForbiddenError, 404 LocationNotFoundError.
// * `server.pair` — POST /api/pair: no parameters/body. 200 is the BARE
//   `PairingCode` object `{code: string, expires_in: integer}` (both
//   required, `additionalProperties: false`) — no `data`/`location`
//   wrapper (spec-matrix.md:437 lists `server.*` under bare named objects).
//   Errors: 400/401/403.
// * `server.connect` — GET /auth/connect/{code}: 200 is the bare
//   `PairingSession` `{token: string}` for JSON-accepting requests; the
//   operation description (and docs/r5-routes-plan.md:409) gives browsers a
//   session cookie + redirect instead, hence the tolerant <400 assertion
//   below. Spec errors are 400/401/403 only — openapi.json enumerates NO
//   404 for this op, so the unknown-code 404 test pins the round-7 brief's
//   expected status, not a spec-listed one; flag for the routes owner if
//   the implementation follows the spec error set instead.
//
// Expected-red today: none of the three routes is registered in
// main.rs/routes_misc.rs (docs/route-coverage.md:244-245,349-350 marks
// all MISSING — the client-mcp token was not in subagent1's routes_misc
// list; an unwired `src/pairing.rs` store exists concurrently). Unmatched
// paths hit main.rs `fallback_html` (GET: 200 HTML; POST: 405), so the
// 200-shape and 404 assertions all fail until the routes land (verified
// by running the rustc-built binary: token/pair 405, connect GET 200).
// ACTIVE (not #[ignore]d), following the integration-policy section
// above: they go green exactly when the routes owner/main implements them.

/// experimental.mcp.client.token: with `?name=tui` and the spec's
/// `x-opencode-ticket: 1` header, 200 located
/// `{location:{directory}, data:{ticket, expires_in>0}}`.
#[test]
fn client_mcp_token_returns_located_ticket_shape() {
    let server = start_server();
    let path = "/api/experimental/client-mcp/token?name=tui";
    let (status, body) = http_post_with_header(server.port, path, "{}", "x-opencode-ticket: 1");
    assert_eq!(status, 200, "POST {path} body: {body}");
    assert_contains(&body, "\"location\"", "client-mcp.token located wrapper");
    assert_contains(
        &body,
        &server.directory.display().to_string(),
        "client-mcp.token location.directory value (default location)",
    );
    let data_start = body.find("\"data\":{").expect("client-mcp.token data object present");
    let ticket = extract_string_field(&body[data_start..], "ticket");
    assert!(
        !ticket.is_empty(),
        "client-mcp.token data.ticket must be a non-empty string: {body}"
    );
    let expires_in = extract_int_field(&body[data_start..], "expires_in");
    assert!(
        expires_in > 0,
        "client-mcp.token data.expires_in must be > 0 (ConnectToken exclusiveMinimum): {body}"
    );
}

/// Creates one pairing code via POST /api/pair; returns (code, body).
/// Shared by the pair-shape and connect tests below.
fn create_pairing_code(port: u16) -> (String, String) {
    let (status, body) = http_post(port, "/api/pair", "{}");
    assert_eq!(status, 200, "POST /api/pair body: {body}");
    let code = extract_string_field(&body, "code");
    assert!(!code.is_empty(), "pair data.code must be a non-empty string: {body}");
    // PairingCode.expires_in must be present and an integer; the schema
    // sets no positivity bound (unlike ConnectToken), so none is pinned.
    let _expires_in = extract_int_field(&body, "expires_in");
    (code, body)
}

/// server.pair: 200 BARE PairingCode `{code, expires_in}` — no
/// `data`/`location` wrapper (spec schema above).
#[test]
fn pair_create_returns_bare_pairing_code_shape() {
    let server = start_server();
    let (_code, body) = create_pairing_code(server.port);
    assert!(
        !body.contains("\"data\":") && !body.contains("\"location\""),
        "POST /api/pair must be bare PairingCode, not a located response: {body}"
    );
}

/// server.connect with a just-created code on a server without a password:
/// the code is consumed but `ServerAuth.issueSession` yields no token, so the
/// API client gets 401 `UnauthorizedError` (upstream `handlers/server.ts`).
#[test]
fn auth_connect_created_code_requires_server_password() {
    let server = start_server();
    let (code, _pair_body) = create_pairing_code(server.port);
    let path = format!("/auth/connect/{code}");
    let (status, body) = http_get(server.port, &path);
    assert_eq!(status, 401, "GET {path} without server password must be 401: {body}");
    assert_contains(&body, "\"_tag\":\"UnauthorizedError\"", "connect without password tag");
    assert_contains(
        &body,
        "\"message\":\"Pairing link expired or already used\"",
        "connect without password message",
    );
}

/// server.connect with a never-created code: 404 per the round-7 brief.
/// NOTE discrepancy: openapi.json `server.connect` enumerates only
/// 200/400/401/403 (see section header) — if the routes owner implements
/// the spec error set, this expectation needs revisiting to that status.
#[test]
fn auth_connect_unknown_code_is_401() {
    let server = start_server();
    let (status, body) = http_get(server.port, "/auth/connect/nope-unknown-code-round7");
    // Upstream handlers/server.ts: all redeem failures -> 401 UnauthorizedError
    // "Pairing link expired or already used" (request-site.test.ts:63).
    assert_eq!(status, 401, "GET /auth/connect/nope-unknown-code-round7 body: {body}");
}

// ---- Active (expected-red until subagent1 lands machine local subset in routes_misc) ----
//
// Contract: docs/r6-machine-notes.md §0/§3/§4 (implementer contract).
// Gate decision (§4 "Flag gate first", §4.2): `experimental.machines` off
// -> 403 ForbiddenError; on -> list 200. The flag is not opt-in-only and
// not local-only (src/config.rs:345,367-371), and the spawn above removes
// the channel vars, so the channel defaults to `dev` and the flag is ON
// (config.rs flag_channel_from / flag_on_by_default). Hence GET list is
// pinned to 200 (not the 200-or-403 hedge).
//
// Ticket-shape discrepancy vs the round brief: the brief sketches
// `POST /machine/file/ticket {machine,path} -> {ticket,expires_in}`, but
// notes §2.1/§4.6 (per spec/upstream) define it as
// `POST …/file/ticket?path=<machine-path>` -> `{data:{url, expires?}}`,
// where a `ticket` query param appears inside `url` only when a server
// password is set (no password -> bare read URL, no `expires` key).
// This test follows the notes: it sends both the query `path` and a
// `{machine,path}` body (notes handlers read the query and ignore the
// body), then reads via the returned `url` when present, falling back
// to constructing the read URL from a top-level `ticket` field if an
// implementation returns that shape instead. Everything else (statuses,
// Invite/list/read/delete bodies) is pinned strictly per §4.2-4.7.
//
// Expected-red today: routes_misc.rs still registers accept_list/
// accept_empty stubs for GET/POST /api/experimental/machine (located
// `{location,data:[]}` / `{location,data:{}}`, no store, no gate) and
// no file/ticket/read routes at all, so the bare-shape, Invite, ticket
// and read-after-delete assertions fail until subagent1 lands.

fn percent_encode_component(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Machine local-subset lifecycle (notes §7): boot-empty list -> add ->
/// list contains the machine -> ticketed read serves the server's own
/// file -> remove -> read 404s MachineNotFoundError.
#[test]
fn machine_local_subset_lifecycle() {
    let server = start_server();
    let port = server.port;

    // GET /api/experimental/machine: gate on (dev default) -> 200 bare
    // `{data:[]}` at boot, no `location` envelope (§4.2).
    let (status, body) = http_get(port, "/api/experimental/machine");
    assert_eq!(status, 200, "GET /api/experimental/machine (initial) body: {body}");
    assert_contains(&body, "\"data\":[]", "machine.list initial empty data");
    assert_not_contains(&body, "\"location\"", "machine.list must be bare {{data}}, no located envelope");

    // POST /api/experimental/machine {name,reach:[{type:"url",url}]} ->
    // 200 Invite {name, join:"ocjoin_…", expires, reach} (§4.3).
    let (status, body) = http_post(
        port,
        "/api/experimental/machine",
        r#"{"name":"ws1","reach":[{"type":"url","url":"https://x"}]}"#,
    );
    assert_eq!(status, 200, "POST /api/experimental/machine (add ws1) body: {body}");
    assert_eq!(
        extract_string_field(&body, "name"),
        "ws1",
        "machine.add Invite.name echoes payload name: {body}"
    );
    let join = extract_string_field(&body, "join");
    assert!(
        join.starts_with("ocjoin_"),
        "machine.add Invite.join must start with ocjoin_: {body}"
    );
    let expires = extract_int_field(&body, "expires");
    assert!(expires > 0, "machine.add Invite.expires (ms epoch) must be > 0: {body}");
    assert_contains(&body, "\"type\":\"url\"", "machine.add Invite.reach[0].type");
    assert_contains(
        &body,
        "\"url\":\"https://x\"",
        "machine.add Invite.reach[0].url echoes payload reach",
    );

    // GET list now contains ws1 as a Machine.Info id (§4.2).
    let (status, body) = http_get(port, "/api/experimental/machine");
    assert_eq!(status, 200, "GET /api/experimental/machine (after add) body: {body}");
    assert_contains(&body, "\"data\":[", "machine.list after add data array");
    assert_contains(&body, "\"id\":\"ws1\"", "machine.list after add contains ws1 id");

    // Fixture file inside the server directory; registered name ws1 is
    // the local alias environment for it (§4.1 resolve + §4.7 read).
    const FILE_CONTENT: &str = "machine-file-bytes\n";
    let file_path = server.directory.join("machine-file.txt");
    std::fs::write(&file_path, FILE_CONTENT).expect("write machine fixture file in server directory");
    let abs_path = file_path.display().to_string();
    let machine_path = format!("ws1:{abs_path}");

    // POST …/machine/file/ticket?path=<machine-path> -> mint (§4.6).
    // Query carries the notes contract; the JSON body carries the brief
    // sketch — a notes handler ignores the body, so both ride along.
    let ticket_path = format!(
        "/api/experimental/machine/file/ticket?path={}",
        percent_encode_component(&machine_path)
    );
    let ticket_body = format!("{{\"machine\":\"ws1\",\"path\":{abs_path:?}}}");
    let (status, body) = http_post(port, &ticket_path, &ticket_body);
    assert_eq!(status, 200, "POST {ticket_path} body: {body}");
    // Resolve the read target: notes shape returns `url` (with `ticket=`
    // inside it iff a password is set); brief shape returns `ticket`.
    let read_path = if body.contains("\"url\":\"") {
        let url = extract_string_field(&body, "url");
        let start = url
            .find("/api/experimental/machine/file/read")
            .unwrap_or_else(|| panic!("machine.file.ticket url must target file/read: {body}"));
        url[start..].to_string()
    } else if body.contains("\"ticket\":\"") {
        let ticket = extract_string_field(&body, "ticket");
        assert!(!ticket.is_empty(), "machine.file.ticket ticket must be non-empty: {body}");
        format!(
            "/api/experimental/machine/file/read?path={}&ticket={}",
            percent_encode_component(&machine_path),
            percent_encode_component(&ticket)
        )
    } else {
        panic!("machine.file.ticket response must carry url (notes §4.6) or ticket (brief sketch): {body}");
    };

    // GET …/machine/file/read via the minted URL -> exact file bytes (§4.7).
    let (status, body) = http_get(port, &read_path);
    assert_eq!(status, 200, "GET {read_path} body: {body}");
    assert_eq!(body, FILE_CONTENT, "machine.file.read must serve exact file bytes");

    // DELETE /api/experimental/machine/ws1 -> 204 (§4.4).
    let (status, body) = http_request("DELETE", port, "/api/experimental/machine/ws1", None);
    assert_eq!(status, 204, "DELETE /api/experimental/machine/ws1 body: {body}");

    // Read after delete: the name is unregistered again -> 404
    // MachineNotFoundError{machine:"ws1"} (§4.7 kind dispatch; minted
    // tickets are not revoked, existence is re-checked at read time).
    let (status, body) = http_get(port, &read_path);
    assert_eq!(status, 404, "GET {read_path} after machine delete body: {body}");
    assert_contains(&body, "\"_tag\":\"MachineNotFoundError\"", "machine.file.read after delete tag");
    assert_eq!(
        extract_string_field(&body, "machine"),
        "ws1",
        "machine.file.read after delete machine echoes prefix: {body}"
    );
}

// ---- Ignored: upstream mcp-route.test.ts ----

/// mcp-route.test.ts:7-20 — DELETE /api/experimental/mcp/{name>100 chars}
/// must route to the MCP handler and 404 with the name in the body
/// (issue #53401: no length cap before routing). Rust now registers
/// DELETE /api/experimental/mcp/{server} (`mcp_remove`,
/// routes_misc.rs:4208-4216), mapping a missing server to 404
/// McpServerNotFoundError via `mcp_not_found` (:4106-4111) with no
/// name-length cap in the Path extractor.
#[test]
fn mcp_long_name_delete_routes_to_handler_404() {
    let server = start_server();
    let name = format!("t3-code-{}", "a".repeat(150));
    let path = format!("/api/experimental/mcp/{name}");
    let (status, body) = http_request("DELETE", server.port, &path, None);
    assert_eq!(status, 404, "DELETE {path} body: {body}");
    assert_contains(
        &body,
        "\"_tag\":\"McpServerNotFoundError\"",
        "long-name DELETE routes to handler, missing server tag",
    );
    assert_contains(&body, &name, "long-name DELETE 404 body contains the >100-char name");
}

/// mcp-route.test.ts:22-40 — POST /api/experimental/mcp/charts/app/call
/// with {sessionID, name} the server does not offer its app must be
/// 403 `{_tag:"ForbiddenError"}` (upstream handlers/mcp.ts:97-117 maps
/// McpTool.AppRefusedError -> ForbiddenError). Rust registers the
/// route (`mcp_app_call`, routes_misc.rs:4259-4281): with
/// `experimental.mcp_apps` enabled in the fixture config (the
/// `mcp_apps_enabled` gate at :4120-4125 would otherwise 403 for the
/// unrelated apps-disabled reason), an unregistered server falls to
/// the does-not-offer branch at :4270. The refusal message is pinned
/// so the test cannot pass via the disabled-apps gate.
#[test]
fn mcp_app_call_not_offered_tool_is_forbidden_403() {
    let server = spawn_with_dir(r#"{"experimental":{"mcp_apps":true}}"#);
    let (status, body) = http_post(
        server.port,
        "/api/experimental/mcp/charts/app/call",
        r#"{"sessionID":"ses_app","name":"refresh"}"#,
    );
    assert_eq!(status, 403, "POST /api/experimental/mcp/charts/app/call body: {body}");
    assert_contains(&body, "\"_tag\":\"ForbiddenError\"", "app/call not-offered tag");
    assert_contains(
        &body,
        "does not offer tool refresh",
        "app/call refused via does-not-offer path (mcp_apps enabled fixture), not apps-disabled gate",
    );
}

// ---- Minimal std-only WS client for client-MCP (round14) ----
//
// Copied/adapted from the `ws_*` helpers in tests/official_pty.rs:1153-1328
// (this file previously had none). Byte-by-byte handshake reads never
// consume past `\r\n\r\n`; frames are masked with a fixed key; `ws_recv_frame_cm`
// returns raw payload bytes so close codes >255 (1011/1012) survive
// (a lossy String would mangle the 0xf3/0xf4 second byte).

const CM_WS_KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";
const CM_WS_MASK: [u8; 4] = [0x37, 0xfa, 0x21, 0x3d];

/// WS handshake for `path` without asserting 101: returns
/// `(stream, status, status_line)`. Non-101 responses are HTTP errors
/// whose headers end at the same terminator (byte-by-byte read).
fn ws_try_connect_cm(port: u16, path: &str) -> (TcpStream, u16, String) {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream =
        TcpStream::connect_timeout(&addr, Duration::from_secs(5)).unwrap_or_else(|err| panic!("ws connect to {addr} failed: {err}"));
    stream.set_read_timeout(Some(Duration::from_secs(5))).expect("ws set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("ws set write timeout");
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {HOST}:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {CM_WS_KEY}\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .unwrap_or_else(|err| panic!("ws handshake write for {path} failed: {err}"));
    let mut raw: Vec<u8> = Vec::new();
    let mut byte = [0u8; 1];
    while !raw.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte) {
            Ok(0) => panic!(
                "ws handshake for {path}: EOF before end of headers, got: {}",
                String::from_utf8_lossy(&raw)
            ),
            Ok(_) => raw.push(byte[0]),
            Err(err) => panic!(
                "ws handshake for {path} read failed: {err}; headers so far: {}",
                String::from_utf8_lossy(&raw)
            ),
        }
        assert!(raw.len() <= 64 * 1024, "ws handshake for {path}: headers exceed 64KiB");
    }
    let headers_text = String::from_utf8_lossy(&raw).into_owned();
    let status_line = headers_text.lines().next().unwrap_or("").to_string();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|t| t.parse().ok())
        .unwrap_or_else(|| panic!("ws handshake for {path}: malformed status line {status_line:?}; headers: {headers_text}"));
    (stream, status, status_line)
}

/// [`ws_try_connect_cm`] asserting the 101 upgrade.
fn ws_connect_cm(port: u16, path: &str) -> TcpStream {
    let (stream, status, status_line) = ws_try_connect_cm(port, path);
    assert_eq!(status, 101, "ws handshake for {path}: expected 101, got {status_line:?}");
    stream
}

fn ws_send_frame_cm(stream: &mut TcpStream, first_byte: u8, payload: &[u8]) {
    let mut frame = Vec::with_capacity(payload.len() + 14);
    frame.push(first_byte);
    let len = payload.len();
    if len < 126 {
        frame.push(0x80 | len as u8);
    } else if len <= u16::MAX as usize {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        frame.push(0x80 | 127);
        frame.extend_from_slice(&(len as u64).to_be_bytes());
    }
    frame.extend_from_slice(&CM_WS_MASK);
    frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ CM_WS_MASK[i % 4]));
    stream.write_all(&frame).unwrap_or_else(|err| panic!("ws send frame failed: {err}"));
    stream.flush().expect("ws flush frame");
}

fn ws_send_text_cm(stream: &mut TcpStream, text: &str) {
    ws_send_frame_cm(stream, 0x81, text.as_bytes());
}

fn ws_send_close_cm(stream: &mut TcpStream) {
    ws_send_frame_cm(stream, 0x88, &[0x03, 0xe8]);
}

/// One server frame as `(opcode, raw payload)`, or `None` on EOF/timeout.
fn ws_recv_frame_cm(stream: &mut TcpStream, timeout: Duration) -> Option<(u8, Vec<u8>)> {
    stream.set_read_timeout(Some(timeout)).ok()?;
    let mut head = [0u8; 2];
    stream.read_exact(&mut head).ok()?;
    let opcode = head[0] & 0x0f;
    let masked = head[1] & 0x80 != 0;
    let len = match head[1] & 0x7f {
        126 => {
            let mut ext = [0u8; 2];
            stream.read_exact(&mut ext).ok()?;
            u16::from_be_bytes(ext) as u64
        }
        127 => {
            let mut ext = [0u8; 8];
            stream.read_exact(&mut ext).ok()?;
            u64::from_be_bytes(ext)
        }
        low => low as u64,
    };
    if len > 16 * 1024 * 1024 {
        return None;
    }
    let mut mask = [0u8; 4];
    if masked {
        stream.read_exact(&mut mask).ok()?;
    }
    let mut payload = vec![0u8; len as usize];
    stream.read_exact(&mut payload).ok()?;
    if masked {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= mask[i % 4];
        }
    }
    Some((opcode, payload))
}

/// Next text frame as String (asserts opcode 1).
fn ws_recv_text_cm(stream: &mut TcpStream) -> String {
    match ws_recv_frame_cm(stream, Duration::from_secs(5)) {
        Some((1, payload)) => String::from_utf8_lossy(&payload).into_owned(),
        other => panic!("expected ws text frame, got {other:?}"),
    }
}

/// Frames until a close frame; returns its u16 code (panics on timeout/EOF).
fn ws_recv_close_code_cm(stream: &mut TcpStream) -> u16 {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(Instant::now() < deadline, "expected ws close frame within 5s");
        match ws_recv_frame_cm(stream, deadline - Instant::now()) {
            Some((8, payload)) => {
                assert!(payload.len() >= 2, "ws close frame payload too short: {payload:?}");
                return u16::from_be_bytes([payload[0], payload[1]]);
            }
            Some(_) => continue,
            None => panic!("expected ws close frame, socket EOF/timeout first"),
        }
    }
}

/// Mint a client-MCP ticket for `name` (POST token route, preflight header).
fn mint_client_mcp_ticket(port: u16, name: &str) -> String {
    let path = format!("/api/experimental/client-mcp/token?name={}", percent_encode_component(name));
    let (status, body) = http_post_with_header(port, &path, "{}", "x-opencode-ticket: 1");
    assert_eq!(status, 200, "POST {path} mint ticket body: {body}");
    let data_start = body.find("\"data\":{").expect("client-mcp token data object present");
    let ticket = extract_string_field(&body[data_start..], "ticket");
    assert!(!ticket.is_empty(), "client-mcp ticket must be non-empty: {body}");
    ticket
}

/// Numeric/string `id` echoed from a server-initiated frame text.
fn client_mcp_frame_id_cm(text: &str) -> String {
    let start = text.find("\"id\":").expect("client-mcp frame carries an id") + "\"id\":".len();
    let tail = &text[start..];
    let end = tail.find(|c| c == ',' || c == '}').expect("client-mcp frame id terminates");
    tail[..end].trim().to_string()
}

/// Reply to a server-initiated request with a `result` value.
fn client_mcp_reply_result_cm(stream: &mut TcpStream, id: &str, result_json: &str) {
    ws_send_text_cm(stream, &format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{result_json}}}"#));
}

/// Server-initiated fake-host handshake (upstream direction, the
/// mirror of `connectClient` in client-mcp.test.ts:79-92): the
/// *server* sends `initialize` first (id 1, protocolVersion
/// `2025-11-25`, capabilities `{elicitation, roots}`, clientInfo
/// `opencode/unknown` — fields mirrored from upstream core's MCP
/// client), this host replies echoing the offered version, the
/// server sends `notifications/initialized`, then requests
/// `tools/list` (id 2), which this host answers with `tools_json`
/// (a JSON array of tool definitions).
fn client_mcp_fake_host_handshake_cm(stream: &mut TcpStream, tools_json: &str) {
    let init = ws_recv_text_cm(stream);
    assert_contains(&init, "\"method\":\"initialize\"", "server sends initialize first");
    assert_contains(
        &init,
        "\"protocolVersion\":\"2025-11-25\"",
        "server initialize offers upstream legacy protocolVersion",
    );
    assert_contains(&init, "\"roots\":{}", "server initialize declares roots capability");
    assert_contains(&init, "\"elicitation\"", "server initialize declares elicitation capability");
    assert_contains(
        &init,
        "\"name\":\"opencode\",\"version\":\"unknown\"",
        "server initialize clientInfo mirrors upstream default",
    );
    let init_id = client_mcp_frame_id_cm(&init);
    assert_eq!(init_id, "1", "server initialize is the first request: {init}");
    client_mcp_reply_result_cm(
        stream,
        &init_id,
        r#"{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"test-client","version":"1.0.0"}}"#,
    );

    let initialized = ws_recv_text_cm(stream);
    assert_contains(
        &initialized,
        "\"method\":\"notifications/initialized\"",
        "server sends notifications/initialized after the result",
    );
    assert!(
        !initialized.contains("\"id\""),
        "initialized notification carries no id: {initialized}"
    );

    let list = ws_recv_text_cm(stream);
    assert_contains(&list, "\"method\":\"tools/list\"", "server requests tools/list after initialized");
    let list_id = client_mcp_frame_id_cm(&list);
    assert_eq!(list_id, "2", "tools/list follows initialize: {list}");
    client_mcp_reply_result_cm(stream, &list_id, &format!(r#"{{"tools":{tools_json}}}"#));
}

/// Default fake-host tool catalog: upstream's `open_terminal`.
const CM_FAKE_HOST_TOOLS: &str = r#"[{"name":"open_terminal","description":"Open a terminal","inputSchema":{"type":"object"}}]"#;

// ---- client-mcp.test.ts: round14/15 real WS bodies (flipped 6) ----

/// client-mcp.test.ts:122-155 — client MCP over WS: initialize ->
/// tools/list exposes [tui/open_terminal], registry gains
/// `tui_open_terminal`, tools/call forwards _meta sessionID and returns
/// content, socket close detaches tools + registry entry.
///
/// Round25 adaptation: the Rust handler is now server-initiated
/// (upstream direction) — it sends `initialize`, awaits the reply,
/// sends `notifications/initialized`, requests `tools/list`, and
/// caches the host's definitions in its `(directory, name)` attach
/// registry (`pty_ws::client_mcp_ws_handler_named` /
/// `ClientMcpAttach`). This black-box test pins the wire order and
/// fields (see `client_mcp_fake_host_handshake_cm`); the registry
/// contents and the `tools/call` relay (`_meta` forwarding) are
/// asserted in the `pty_ws` unit tests, since no HTTP surface
/// exposes the registry (upstream `mcp.list` likewise excludes
/// attached hosts — they surface via `Mcp.tools()`, which has no
/// Rust prompt-loop equivalent yet).
#[test]
fn client_mcp_attaches_for_socket_lifetime() {
    let server = start_server();
    let ticket = mint_client_mcp_ticket(server.port, "tui");
    let dir = percent_encode_component(&server.directory.display().to_string());
    let path = format!("/api/experimental/client-mcp?name=tui&ticket={ticket}&location%5Bdirectory%5D={dir}");
    let mut stream = ws_connect_cm(server.port, &path);
    client_mcp_fake_host_handshake_cm(&mut stream, CM_FAKE_HOST_TOOLS);
    // Upstream: socket close detaches tools + registry entry. Rust
    // deregisters on exit (asserted in the pty_ws unit test);
    // detachment itself is not HTTP-observable, so only the close
    // itself is exercised here.
    ws_send_close_cm(&mut stream);
    drop(stream);
}

/// client-mcp.test.ts:157-212 — POST /api/location/reload (204) closes
/// the client socket with 1012, the client reconnects, and a fresh
/// location re-attaches it (location retained while attached,
/// isClosed/not-retained for the old lifecycle); events exactly
/// ["attached","close 1012","attached"].
///
/// Round14 adaptation (r13 src: `location_reload` main.rs:223-226 calls
/// `pty_ws::close_all_client_mcp(1012)`, socket registry pty_ws.rs:2386):
/// attaches + initializes, POSTs reload (204), asserts the 1012 close
/// frame, then re-attaches manually with a NEW single-use ticket
/// (upstream's `connectClientMcp` auto-reconnects; this harness has no
/// auto-reconnect client). The in-process lifecycle assertions
/// (`has(ref)`, `isRetained`/`isClosed`, fresh-location identity,
/// :186-205) are not HTTP-observable and are not pinned here.
#[test]
fn client_mcp_reload_closes_1012_and_reattaches() {
    let server = start_server();
    let dir = percent_encode_component(&server.directory.display().to_string());
    let attach = |ticket: &str| -> TcpStream {
        let path = format!("/api/experimental/client-mcp?name=tui&ticket={ticket}&location%5Bdirectory%5D={dir}");
        ws_connect_cm(server.port, &path)
    };

    let ticket = mint_client_mcp_ticket(server.port, "tui");
    let mut stream = attach(&ticket);
    client_mcp_fake_host_handshake_cm(&mut stream, CM_FAKE_HOST_TOOLS);

    let (status, body) = http_post(server.port, "/api/location/reload", "{}");
    assert_eq!(status, 204, "POST /api/location/reload body: {body}");
    let code = ws_recv_close_code_cm(&mut stream);
    assert_eq!(code, 1012, "reload must close client-MCP socket with 1012 (service restart)");
    drop(stream);

    // Reattach on a fresh ticket (the first was consumed at upgrade).
    let ticket = mint_client_mcp_ticket(server.port, "tui");
    let mut stream = attach(&ticket);
    client_mcp_fake_host_handshake_cm(&mut stream, CM_FAKE_HOST_TOOLS);
    ws_send_close_cm(&mut stream);
}

/// client-mcp.test.ts:214-267 — single-use ticket flow: minting
/// POST /api/experimental/client-mcp/token without the preflight
/// header (x-opencode-ticket: 1) is 403 even with credentials;
/// unauthenticated WS never opens; ticket for another name never
/// opens; token for another directory fetched over HTTP is 403;
/// fresh ticket opens and attaches; reused ticket never opens.
/// (Upstream asserts `state.open == false` via WS events; here a
/// non-101 handshake status is the black-box equivalent.)
///
/// Round15 flipped active (src r14): tickets bind to
/// `{name}@{location}` at mint (`client_mcp_token` routes_misc.rs:
/// 12256-12260) and consume verifies the same binding
/// (`client_mcp_attach` :12277-12282). Verified vs current binary
/// 2026-12-12 (`--ignored` run passed pre-flip): mint-without-header
/// 403, unauthenticated WS never 101, mismatched-name ticket never
/// 101, other-directory GET 403, fresh ticket attaches, reused
/// ticket never 101. Upstream's "tools contain server web"
/// assertion (:251-255) is pinned in the `pty_ws` unit tests (the
/// registry has no HTTP surface), not here.
#[test]
fn client_mcp_single_use_ticket_flow() {
    let server = start_server();
    let (status, body) = http_post(server.port, "/api/experimental/client-mcp/token?name=web", "{}");
    assert_eq!(
        status, 403,
        "POST /api/experimental/client-mcp/token without x-opencode-ticket header must be 403 body: {body}"
    );

    // Unauthenticated WS never opens (Rust: 403 handshake, no upgrade).
    let (_s, status, line) = ws_try_connect_cm(server.port, "/api/experimental/client-mcp?name=web");
    assert_ne!(status, 101, "unauthenticated client-MCP WS must never open, got {line}");

    // Ticket minted for `web` presented as `other` must never open
    // (name@location binding, routes_misc.rs:12256-12282).
    let ticket = mint_client_mcp_ticket(server.port, "web");
    let (mismatched, status, line) = ws_try_connect_cm(server.port, &format!("/api/experimental/client-mcp?name=other&ticket={ticket}"));
    assert_ne!(status, 101, "ticket minted for web must not open as other, got {line}");
    drop(mismatched);

    // Ticket presented for another directory over HTTP -> 403.
    let ticket = mint_client_mcp_ticket(server.port, "web");
    let other_dir = format!("{}/other", server.directory.display());
    let path = format!(
        "/api/experimental/client-mcp?name=web&ticket={ticket}&location[directory]={}",
        percent_encode_component(&other_dir)
    );
    let (status, body) = http_get(server.port, &path);
    assert_eq!(status, 403, "GET {path} other-directory ticket body: {body}");

    // Fresh ticket opens and attaches (server-initiated handshake;
    // the upstream tools-registry assertion is pinned in the pty_ws
    // unit tests — no HTTP surface exposes the registry).
    let fresh = mint_client_mcp_ticket(server.port, "web");
    let mut stream = ws_connect_cm(server.port, &format!("/api/experimental/client-mcp?name=web&ticket={fresh}"));
    client_mcp_fake_host_handshake_cm(&mut stream, CM_FAKE_HOST_TOOLS);

    // Reused ticket never opens.
    let (reused, status, line) = ws_try_connect_cm(server.port, &format!("/api/experimental/client-mcp?name=web&ticket={fresh}"));
    assert_ne!(status, 101, "reused single-use ticket must never open, got {line}");
    drop(reused);

    ws_send_close_cm(&mut stream);
}

/// client-mcp.test.ts:269-284 — invalid client name: HTTP GET with
/// name="bad name!" is 400; WS with name="bad.name" closes before
/// open. Name pattern is ^[a-zA-Z0-9_-]+$ (protocol groups/mcp.ts:17-22).
/// Rust's attach handler (`client_mcp_attach`, routes_misc.rs:
/// 12271-12276) validates `name` against the pattern before the
/// ticket check + WS upgrade, returning 400 `payload_error`
/// (:1386-1388) for both plain HTTP and WS handshakes. Round15
/// flipped active: HTTP bad-name GET -> 400, and WS bad.name with a
/// minted ticket -> 400 handshake (never 101, the black-box
/// equivalent of upstream's close-before-open). Verified vs current
/// binary 2026-12-12 (`--ignored` run passed pre-flip).
#[test]
fn client_mcp_rejects_invalid_name() {
    let server = start_server();
    let path = format!("/api/experimental/client-mcp?name={}", percent_encode_component("bad name!"));
    let (status, body) = http_get(server.port, &path);
    assert_eq!(status, 400, "GET {path} invalid client name must be 400 body: {body}");
    // WS leg: ticket minted for bad.name, attach must still refuse
    // pre-upgrade (400, never 101) — name validation precedes ticket
    // consume + upgrade in client_mcp_attach (routes_misc.rs:12271-12276).
    let ticket = mint_client_mcp_ticket(server.port, "bad.name");
    let bad_ws = "/api/experimental/client-mcp?name=bad.name".to_string();
    let (ws, status, line) = ws_try_connect_cm(server.port, &format!("{bad_ws}&ticket={ticket}"));
    assert_eq!(status, 400, "WS bad.name must be 400 pre-open, got {line}");
    drop(ws);
}

/// client-mcp.test.ts:286-314 — client replies to initialize with
/// JSON-RPC error {code:-32603,message:"not today"}; server closes
/// the socket with code 1011 (handlers/mcp.ts:181-189 attach-failed
/// close, deliberately not a normal close).
///
/// Round25: the Rust handler is server-initiated like upstream —
/// it sends `initialize` first and this host replies with the
/// upstream :298-300 JSON-RPC error payload (`-32603 "not today"`,
/// correlated to the server's request id); the handshake failure
/// closes the socket 1011 (`pty_ws` attach-failed close).
#[test]
fn client_mcp_initialize_rejected_closes_1011() {
    let server = start_server();
    let ticket = mint_client_mcp_ticket(server.port, "tui");
    let path = format!("/api/experimental/client-mcp?name=tui&ticket={ticket}");
    let mut stream = ws_connect_cm(server.port, &path);
    let init = ws_recv_text_cm(&mut stream);
    assert_contains(&init, "\"method\":\"initialize\"", "server sends initialize first");
    let init_id = client_mcp_frame_id_cm(&init);
    ws_send_text_cm(
        &mut stream,
        &format!(r#"{{"jsonrpc":"2.0","id":{init_id},"error":{{"code":-32603,"message":"not today"}}}}"#),
    );
    let code = ws_recv_close_code_cm(&mut stream);
    assert_eq!(
        code, 1011,
        "initialize rejection must close client-MCP socket with 1011 (attach failed)"
    );
}

/// client-mcp.test.ts:316-348 — server/scope shutdown completes (Some
/// within 5s timeout) while a client is attached, then the client
/// socket closes. Needs scoped WS attachment that is torn down by
/// server shutdown (handlers/mcp.ts:174-204 forkScoped/runPtySocket).
///
/// Round15 flipped active (src r14): `persistent_shutdown`
/// (routes_misc.rs:6182-6183) now calls
/// `close_all_client_mcp(CLIENT_MCP_CLOSE_SERVICE_RESTART=1012)`
/// (pty_ws.rs:2462) before persisting PTY metas, so POST
/// /api/experimental/persistent-pty/shutdown answers 204 and the
/// attached socket receives a close frame. Verified vs current
/// binary 2026-12-12 (`--ignored` run passed pre-flip). Adaptation:
/// the trigger is Rust's persistent-pty shutdown endpoint (its
/// closest graceful-shutdown path), not upstream's in-process scope
/// teardown; upstream's `Scope.close` within-5s `Some` assertion
/// (:343-344) has no HTTP equivalent, so the 5s bound here applies
/// to receipt of the close frame.
#[test]
fn client_mcp_server_shutdown_while_attached() {
    let server = start_server();
    let ticket = mint_client_mcp_ticket(server.port, "tui");
    let path = format!("/api/experimental/client-mcp?name=tui&ticket={ticket}");
    let mut stream = ws_connect_cm(server.port, &path);
    client_mcp_fake_host_handshake_cm(&mut stream, CM_FAKE_HOST_TOOLS);

    let (status, body) = http_post(server.port, "/api/experimental/persistent-pty/shutdown", "{}");
    assert_eq!(status, 204, "POST /api/experimental/persistent-pty/shutdown body: {body}");

    // Upstream: scope close completes within 5s, then socket closes.
    // Rust: persistent_shutdown closes all client-MCP sockets (1012)
    // before answering 204 (routes_misc.rs:6182-6183).
    let frame = ws_recv_frame_cm(&mut stream, Duration::from_secs(5));
    assert!(
        matches!(frame, Some((8, _))),
        "shutdown while attached must close the client socket with a close frame within 5s, got {frame:?}"
    );
    ws_send_close_cm(&mut stream);
}

/// [`ws_try_connect_cm`] variant carrying one extra request header line
/// (e.g. `Authorization: Basic …`); `None` = header-less handshake.
fn ws_try_connect_cm_with_header(port: u16, path: &str, extra_header: Option<&str>) -> (TcpStream, u16, String) {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream =
        TcpStream::connect_timeout(&addr, Duration::from_secs(5)).unwrap_or_else(|err| panic!("ws connect to {addr} failed: {err}"));
    stream.set_read_timeout(Some(Duration::from_secs(5))).expect("ws set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("ws set write timeout");
    let mut request = format!(
        "GET {path} HTTP/1.1\r\nHost: {HOST}:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {CM_WS_KEY}\r\nSec-WebSocket-Version: 13\r\n"
    );
    if let Some(header) = extra_header {
        request.push_str(header);
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    stream
        .write_all(request.as_bytes())
        .unwrap_or_else(|err| panic!("ws handshake write for {path} failed: {err}"));
    let mut raw: Vec<u8> = Vec::new();
    let mut byte = [0u8; 1];
    while !raw.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte) {
            Ok(0) => panic!(
                "ws handshake for {path}: EOF before end of headers, got: {}",
                String::from_utf8_lossy(&raw)
            ),
            Ok(_) => raw.push(byte[0]),
            Err(err) => panic!(
                "ws handshake for {path} read failed: {err}; headers so far: {}",
                String::from_utf8_lossy(&raw)
            ),
        }
        assert!(raw.len() <= 64 * 1024, "ws handshake for {path}: headers exceed 64KiB");
    }
    let headers_text = String::from_utf8_lossy(&raw).into_owned();
    let status_line = headers_text.lines().next().unwrap_or("").to_string();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|t| t.parse().ok())
        .unwrap_or_else(|| panic!("ws handshake for {path}: malformed status line {status_line:?}; headers: {headers_text}"));
    (stream, status, status_line)
}

/// Round23-16 (docs/r23-client-mcp.md §3.1/§6.3.2): Basic-credential
/// attach parity. Upstream `handlers/mcp.ts:145-156` (`mcp.client`) —
/// a presented ticket must consume else 403; with NO ticket, an
/// authorized credential attaches (`authorizedRequest`:
/// authorization.ts:81-85, credential source :56-62: `auth_token`
/// query wins over the Basic header), else 401 when auth is required.
/// Upstream tests 1/2/5/6 attach exactly this way (Basic
/// `opencode:secret`, no ticket; client-mcp.test.ts:26,127,178,293).
/// Rust adaption pins the transport slice that exists (101 +
/// server-initiated initialize/tools/list handshake, see
/// `client_mcp_attaches_for_socket_lifetime`): valid Basic and valid
/// `auth_token` reach 101 + initialize; no-auth and wrong-password
/// are refused 401 (main.rs middleware); an invalid ticket presented
/// WITH valid Basic stays 403 (ticket precedence — credentials do
/// not rescue a bad/reused ticket); a fresh ticket still attaches
/// with no credential at all (unchanged single-use path).
#[test]
fn client_mcp_basic_attach_without_ticket() {
    let server = spawn_with_password("secret");
    // btoa("opencode:secret") / btoa("opencode:wrong").
    let auth = "Authorization: Basic b3BlbmNvZGU6c2VjcmV0";
    let wrong_auth = "Authorization: Basic b3BlbmNvZGU6d3Jvbmc=";

    // Valid Basic, no ticket -> 101 + server-initiated handshake.
    let (mut stream, status, line) = ws_try_connect_cm_with_header(server.port, "/api/experimental/client-mcp?name=tui", Some(auth));
    assert_eq!(status, 101, "Basic-only client-MCP WS must open, got {line}");
    client_mcp_fake_host_handshake_cm(&mut stream, CM_FAKE_HOST_TOOLS);
    ws_send_close_cm(&mut stream);
    drop(stream);

    // `auth_token` query credential (b64 of `opencode:secret`), no
    // Authorization header -> 101 + initialize (middleware credential
    // source parity in the handler).
    let path = "/api/experimental/client-mcp?name=tui&auth_token=b3BlbmNvZGU6c2VjcmV0";
    let (mut stream, status, line) = ws_try_connect_cm_with_header(server.port, path, None);
    assert_eq!(status, 101, "auth_token client-MCP WS must open, got {line}");
    client_mcp_fake_host_handshake_cm(&mut stream, CM_FAKE_HOST_TOOLS);
    ws_send_close_cm(&mut stream);
    drop(stream);

    // No credentials, no ticket -> refused (401 from the auth gate).
    let (stream, status, line) = ws_try_connect_cm_with_header(server.port, "/api/experimental/client-mcp?name=tui", None);
    assert_eq!(status, 401, "unauthenticated client-MCP WS must be 401, got {line}");
    drop(stream);

    // Wrong password -> refused 401, never 101.
    let (stream, status, line) = ws_try_connect_cm_with_header(server.port, "/api/experimental/client-mcp?name=tui", Some(wrong_auth));
    assert_eq!(status, 401, "wrong-password client-MCP WS must be 401, got {line}");
    drop(stream);

    // Invalid ticket presented WITH valid Basic -> 403: ticket
    // precedence upstream (handlers/mcp.ts:146-154) — Basic does not
    // rescue a bad/reused ticket, so single-use stays single-use.
    let (stream, status, line) =
        ws_try_connect_cm_with_header(server.port, "/api/experimental/client-mcp?name=tui&ticket=ticket_bogus", Some(auth));
    assert_eq!(status, 403, "invalid ticket + valid Basic must be 403, got {line}");
    drop(stream);

    // Fresh ticket still attaches header-less under a password
    // server (unchanged ticket path; mint carries Basic + the
    // preflight-forcing ticket header, upstream :227).
    let mint_headers = "x-opencode-ticket: 1\r\nAuthorization: Basic b3BlbmNvZGU6c2VjcmV0";
    let (status, body) = try_http_request_with_header(
        "POST",
        server.port,
        "/api/experimental/client-mcp/token?name=web",
        Some("{}"),
        Some(mint_headers),
    )
    .expect("mint client-MCP ticket failed");
    assert_eq!(status, 200, "POST token with Basic + ticket header body: {body}");
    let data_start = body.find("\"data\":{").expect("client-mcp token data object present");
    let ticket = extract_string_field(&body[data_start..], "ticket");
    assert!(!ticket.is_empty(), "client-mcp ticket must be non-empty: {body}");
    let path = format!("/api/experimental/client-mcp?name=web&ticket={ticket}");
    let (mut stream, status, line) = ws_try_connect_cm_with_header(server.port, &path, None);
    assert_eq!(status, 101, "fresh-ticket client-MCP WS must open, got {line}");
    client_mcp_fake_host_handshake_cm(&mut stream, CM_FAKE_HOST_TOOLS);
    ws_send_close_cm(&mut stream);
}

/// Round25 server-initiated direction, raw fake host over a ticket
/// attach: the server's `initialize` is the FIRST frame, it carries
/// the upstream-mirrored fields, and only after this host replies
/// does the server send `notifications/initialized` + `tools/list`.
/// Registry contents are not HTTP-observable (no prompt-loop caller
/// exists yet), so they are asserted in the `pty_ws` unit tests;
/// here the observable proof the negotiated session + tool cache
/// are live is that a host `notifications/tools/list_changed`
/// elicits a fresh server `tools/list` request, which this host
/// answers, after which the server waits silently (no further
/// frames until the host closes).
#[test]
fn client_mcp_server_initiated_initialize_then_tools_list() {
    let server = start_server();
    let ticket = mint_client_mcp_ticket(server.port, "tui");
    let dir = percent_encode_component(&server.directory.display().to_string());
    let path = format!("/api/experimental/client-mcp?name=tui&ticket={ticket}&location%5Bdirectory%5D={dir}");
    let mut stream = ws_connect_cm(server.port, &path);

    // First frame on the wire is the server's initialize request.
    let init = ws_recv_text_cm(&mut stream);
    assert_contains(&init, "\"method\":\"initialize\"", "first server frame is initialize");
    assert_contains(
        &init,
        "\"protocolVersion\":\"2025-11-25\"",
        "initialize protocolVersion (upstream LATEST)",
    );
    assert_contains(&init, "\"roots\":{}", "initialize capabilities.roots");
    assert_contains(
        &init,
        "\"elicitation\":{\"form\":{},\"url\":{}}",
        "initialize capabilities.elicitation",
    );
    assert_contains(
        &init,
        "\"clientInfo\":{\"name\":\"opencode\",\"version\":\"unknown\"}",
        "initialize clientInfo (upstream core default)",
    );
    let init_id = client_mcp_frame_id_cm(&init);
    assert_eq!(init_id, "1", "initialize is server request id 1: {init}");
    client_mcp_reply_result_cm(
        &mut stream,
        &init_id,
        r#"{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"test-client","version":"1.0.0"}}"#,
    );

    // Then notifications/initialized, then a tools/list request.
    let initialized = ws_recv_text_cm(&mut stream);
    assert_contains(
        &initialized,
        "\"method\":\"notifications/initialized\"",
        "initialized follows the reply",
    );
    let list = ws_recv_text_cm(&mut stream);
    assert_contains(&list, "\"method\":\"tools/list\"", "tools/list follows initialized");
    let list_id = client_mcp_frame_id_cm(&list);
    assert_eq!(list_id, "2", "tools/list is server request id 2: {list}");
    client_mcp_reply_result_cm(&mut stream, &list_id, &format!(r#"{{"tools":{CM_FAKE_HOST_TOOLS}}}"#));

    // A host list_changed notification makes the server re-list:
    // the session and its tool cache are live. (Cache contents are
    // asserted in pty_ws unit tests; no HTTP surface exposes them.)
    ws_send_text_cm(&mut stream, r#"{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}"#);
    let relist = ws_recv_text_cm(&mut stream);
    assert_contains(
        &relist,
        "\"method\":\"tools/list\"",
        "list_changed triggers a fresh tools/list request",
    );
    let relist_id = client_mcp_frame_id_cm(&relist);
    assert_eq!(relist_id, "3", "re-list is the next server request id: {relist}");
    client_mcp_reply_result_cm(
        &mut stream,
        &relist_id,
        r#"{"tools":[{"name":"open_terminal","description":"Open a terminal v2","inputSchema":{"type":"object"}}]}"#,
    );

    // After the refreshed listing the server waits for host input:
    // no further frames arrive unprompted.
    let extra = ws_recv_frame_cm(&mut stream, Duration::from_millis(300));
    assert!(
        extra.is_none(),
        "server must not send unprompted frames after tools/list, got {extra:?}"
    );

    ws_send_close_cm(&mut stream);
    drop(stream);
}

// ---- Active (HTTP transport): upstream codemode-api.test.ts ----

/// codemode-api.test.ts:21-90 — upstream runs Code Mode JS in-process:
/// `fetch("opencode:///api/...")` is rewritten by `CodeModeApi.path`
/// (core/src/codemode/api.ts:38: `/api/session/current` -> calling
/// session), dispatched to the server's own router with the server
/// credential injected after handover (server/src/routes.ts:176,187),
/// with the session directory sent as `x-opencode-directory`
/// (core/src/codemode/fetch.ts:124-127). Rust has no JS CodeMode
/// runtime, so the JS snippet itself does not execute here; this
/// black-box port transports the same inner requests over
/// POST /api/codemode/fetch (routes_misc `codemode_fetch`: current
/// rewrite + credential/directory injection, dispatched to the
/// existing main.rs handlers), after the same direct HTTP steps
/// upstream performs outside the tool (unauth /api/info -> 401 :37,
/// authed POST /api/session :39-52). Probe vs existing binary
/// (pre-self-router): authed GET /api/info version, GET /api/location
/// directory, POST /api/session parent (location+permissions kept),
/// GET /api/session/{parent} (the rewritten current) and POST child
/// {title,parentID} all 200; literal GET /api/session/current -> 404
/// SessionNotFoundError (only the codemode rewrite resolves it).
/// Version "test-version" mirrors upstream app version :28 via
/// OPENCODE_RUST_VERSION (spawn_with_password; main.rs info handler).
#[test]
fn codemode_opencode_scheme_self_router_with_credential() {
    let server = spawn_with_password("secret");
    // Direct steps outside the tool (codemode-api.test.ts:37-52).
    let (status, body) = http_get(server.port, "/api/info");
    assert_eq!(status, 401, "unauthenticated GET /api/info must be 401 body: {body}");

    let auth = "Authorization: Basic b3BlbmNvZGU6c2VjcmV0"; // btoa("opencode:secret"), upstream :43
    let directory = server.directory.display().to_string();
    let (status, body) =
        try_http_request_with_header("GET", server.port, "/api/info", None, Some(auth)).expect("authed GET /api/info failed");
    assert_eq!(status, 200, "authed GET /api/info body: {body}");
    assert_eq!(
        extract_string_field(&body, "version"),
        "test-version",
        "direct /api/info version: {body}"
    );

    let parent_payload = r#"{"location":{"directory":"__DIR__"},"permissions":[{"action":"*","resource":"*","effect":"allow"}]}"#
        .replace("__DIR__", &directory);
    let (status, body) = try_http_request_with_header("POST", server.port, "/api/session", Some(&parent_payload), Some(auth))
        .expect("POST /api/session parent failed");
    assert_eq!(status, 200, "POST /api/session parent body: {body}");
    let parent_id = extract_string_field(&body, "id");

    // Inside-tool steps (codemode-api.test.ts:67-74) via the self-router.
    let codemode_fetch = |payload: String| -> (u16, String) {
        try_http_request_with_header("POST", server.port, "/api/codemode/fetch", Some(&payload), Some(auth))
            .expect("POST /api/codemode/fetch failed")
    };

    let (status, body) = codemode_fetch(format!(r#"{{"url":"opencode:///api/info","sessionID":"{parent_id}"}}"#));
    assert_eq!(status, 200, "codemode GET /api/info envelope: {body}");
    assert_eq!(
        extract_int_field(&body, "status"),
        200,
        "codemode GET /api/info inner status: {body}"
    );
    let version = extract_string_field(&body, "version");
    assert_eq!(version, "test-version", "codemode /api/info version: {body}");

    let (status, body) = codemode_fetch(format!(r#"{{"url":"opencode:///api/location","sessionID":"{parent_id}"}}"#));
    assert_eq!(status, 200, "codemode GET /api/location envelope: {body}");
    let location_dir = extract_string_field(&body, "directory");
    assert_eq!(location_dir, directory, "codemode /api/location directory: {body}");

    for (method, path) in [
        ("GET", "/api/credential"),
        ("POST", "/api/pair"),
        ("POST", "/api/experimental/generate"),
        ("GET", "/api/CREDENTIAL"),
        ("GET", "/api/session/ACTIVE"),
        ("GET", "/api/vcs/STATUS"),
    ] {
        let payload = format!(r#"{{"url":"opencode://{path}","method":"{method}","sessionID":"{parent_id}"}}"#);
        let (status, body) = codemode_fetch(payload);
        assert!(
            (status >= 400 || extract_int_field(&body, "status") >= 400),
            "codemode blocked {method} {path}: outer {status} {body}"
        );
    }

    let child_payload =
        r#"{"url":"opencode:///api/session","method":"POST","sessionID":"__PARENT__","body":{"title":"child","parentID":"__PARENT__"}}"#
            .replace("__PARENT__", &parent_id);
    let (status, body) = codemode_fetch(child_payload);
    assert_eq!(status, 200, "codemode POST /api/session child envelope: {body}");
    let child_title = extract_string_field(&body, "title");
    let child_parent_id = extract_string_field(&body, "parentID");

    // Upstream tuple (codemode-api.test.ts:88).
    assert_eq!(
        [
            version.as_str(),
            location_dir.as_str(),
            child_title.as_str(),
            child_parent_id.as_str()
        ],
        ["test-version", directory.as_str(), "child", parent_id.as_str()],
        "codemode tuple"
    );
}

// ---- Active (HTTP transport): unknown rpcID, empty registry ----

/// Derived from upstream dispatch (core/src/rpc.ts:110-114): unknown
/// rpcID -> RpcError 400 rpc.unavailable "RPC is unavailable: {rpcID}"
/// (handlers/rpc.ts:14-21). This bare server registers no plugins, so
/// every non-browser id is unknown and the missing-entry check fires
/// before the method check (`rpc_call`, routes_misc.rs). The known
/// (built-in browser) id's unknown-method leg is
/// `rpc_known_id_unknown_method_error_shape` below; the plugin-id
/// `broken/nope` leg is `rpc_unknown_id_or_method_error_shape`
/// (fixture server).
#[test]
fn rpc_unknown_id_error_shape() {
    let server = start_server();
    let (status, body) = http_post(server.port, "/api/rpc/nope/method", r#"{"input":"hello"}"#);
    assert_eq!(status, 400, "POST /api/rpc/nope/method body: {body}");
    assert_contains(&body, "\"_tag\":\"RpcError\"", "rpc unknown id tag");
    assert_contains(&body, "\"type\":\"rpc.unavailable\"", "rpc unknown id type");
    assert_contains(
        &body,
        "\"message\":\"RPC is unavailable: nope\"",
        "rpc unknown id message (dynamic rpcID)",
    );
    // Generic-rule guard: the message follows any unknown id, not just "nope".
    let (status, body) = http_post(server.port, "/api/rpc/anything/whatever", r#"{"input":"hello"}"#);
    assert_eq!(status, 400, "POST /api/rpc/anything/whatever body: {body}");
    assert_contains(&body, "\"type\":\"rpc.unavailable\"", "rpc unknown id type (generic)");
    assert_contains(
        &body,
        "\"message\":\"RPC is unavailable: anything\"",
        "rpc unknown id message (generic rpcID)",
    );
}

/// Known-id leg of the same dispatch (core/src/rpc.ts:111-114): the
/// method is checked only after the id hits, so an unknown method on
/// the one built-in registered id today (`experimental.browser`,
/// `RPC_DEFINITIONS` in routes_misc.rs) is RpcError 400
/// rpc.method_not_found "Unknown RPC method: {rpcID}.{method}"
/// (handlers/rpc.ts:14-21) — NOT rpc.unavailable. Lookup also
/// precedes the body parse (docs/r47-rpc-slice.md §2 step 4), so a
/// malformed body cannot mask it. The plugin-id `broken/nope` leg is
/// `rpc_unknown_id_or_method_error_shape` below (fixture server).
#[test]
fn rpc_known_id_unknown_method_error_shape() {
    let server = start_server();
    let (status, body) = http_post(server.port, "/api/rpc/experimental.browser/nope", r#"{"input":"hello"}"#);
    assert_eq!(status, 400, "POST /api/rpc/experimental.browser/nope body: {body}");
    assert_contains(&body, "\"_tag\":\"RpcError\"", "rpc unknown method tag");
    assert_contains(&body, "\"type\":\"rpc.method_not_found\"", "rpc unknown method type");
    assert_contains(
        &body,
        "\"message\":\"Unknown RPC method: experimental.browser.nope\"",
        "rpc unknown method message",
    );
    assert_not_contains(&body, "\"type\":\"rpc.unavailable\"", "rpc unknown method is not unavailable");
    // Generic-rule guard: any unknown method on the known id, dynamic message.
    let (status, body) = http_post(server.port, "/api/rpc/experimental.browser/bogus.method", r#"{"input":"hello"}"#);
    assert_eq!(status, 400, "POST /api/rpc/experimental.browser/bogus.method body: {body}");
    assert_contains(&body, "\"type\":\"rpc.method_not_found\"", "rpc unknown method type (generic)");
    assert_contains(
        &body,
        "\"message\":\"Unknown RPC method: experimental.browser.bogus.method\"",
        "rpc unknown method message (generic)",
    );
    // Lookup precedes body parse: malformed JSON still reports the method.
    let (status, body) = http_post(server.port, "/api/rpc/experimental.browser/nope", "not json");
    assert_eq!(status, 400, "POST /api/rpc/experimental.browser/nope malformed body: {body}");
    assert_contains(
        &body,
        "\"type\":\"rpc.method_not_found\"",
        "rpc unknown method type (malformed body)",
    );
}

// ---- Active: upstream rpc-handler-errors.test.ts (fixture plugin) ----

/// rpc-handler-errors.test.ts:28-76 (method="handler") — against the
/// fixture server (`start_server_with_broken_plugin`, a Promise
/// transcription of the upstream in-process registration at
/// rpc-handler-errors.test.ts:12-26,41-50): the plugin handler throws
/// Error("private handler detail"), and the host must return HTTP 500
/// exactly {_tag:"RpcInternalError", type:"rpc.internal",
/// message:"RPC call failed"} without leaking the defect text
/// (core/src/rpc.ts catchDefect; handlers/rpc.ts:14-28). On a bare
/// server `broken` is unregistered and correctly 400
/// rpc.unavailable (the active leg above).
#[test]
fn rpc_handler_defect_is_500_without_leaking_detail() {
    let server = start_server_with_broken_plugin();
    let (status, body) = http_post(server.port, "/api/rpc/broken/handler", r#"{"input":"hello"}"#);
    assert_eq!(status, 500, "POST /api/rpc/broken/handler defect body: {body}");
    assert_contains(&body, "\"_tag\":\"RpcInternalError\"", "rpc defect tag");
    assert_contains(&body, "\"type\":\"rpc.internal\"", "rpc defect type");
    assert_contains(&body, "\"message\":\"RPC call failed\"", "rpc defect message");
    assert_not_contains(&body, "private handler detail", "rpc defect must not leak detail");
}

/// rpc-handler-errors.test.ts:28-76 (method="schema") — same 500 body
/// when the input-schema filter itself throws
/// Error("private schema detail") during parse, before the handler
/// runs: the throw escapes parsing as a defect, so the generic
/// internal error (not rpc.invalid_input) is returned and nothing
/// leaks. The fixture transcription puts the throwing filter in a
/// Standard-Schema `validate`, whose throw the slice maps to defect
/// (§6.4 divergence: upstream maps the Standard-Schema subcase to a
/// typed rpc.invalid_input, core/src/rpc.ts:204-211; the wire outcome
/// asserted here is the Effect-filter defect shape at :16-23).
#[test]
fn rpc_schema_defect_is_500_without_leaking_detail() {
    let server = start_server_with_broken_plugin();
    let (status, body) = http_post(server.port, "/api/rpc/broken/schema", r#"{"input":"hello"}"#);
    assert_eq!(status, 500, "POST /api/rpc/broken/schema defect body: {body}");
    assert_contains(&body, "\"_tag\":\"RpcInternalError\"", "rpc schema-defect tag");
    assert_contains(&body, "\"type\":\"rpc.internal\"", "rpc schema-defect type");
    assert_contains(&body, "\"message\":\"RPC call failed\"", "rpc schema-defect message");
    assert_not_contains(&body, "private schema detail", "rpc schema defect must not leak detail");
}

/// No case in the five assigned files calls an unknown RPC id/method.
/// Derived from upstream dispatch: unknown rpcID -> failure
/// rpc.unavailable "RPC is unavailable: {rpcID}" (core/src/rpc.ts:111-112);
/// known rpcID, unknown method -> rpc.method_not_found
/// "Unknown RPC method: {rpcID}.{name}" (core/src/rpc.ts:113-114).
/// handlers/rpc.ts:14-21 maps both to RpcError (HTTP 400,
/// protocol/src/errors.ts:21-29), unlike the 500 RpcInternalError
/// defect shape above. Against the fixture server the plugin
/// registers `broken` with handler/schema methods
/// (rpc-handler-errors.test.ts:12-26,41-50 — `nope` is not among
/// them), so leg 1 stays rpc.unavailable (also extracted as the
/// active bare-server `rpc_unknown_id_error_shape` above) and leg 2
/// is the genuine id-hit/method-miss rpc.method_not_found.
#[test]
fn rpc_unknown_id_or_method_error_shape() {
    let server = start_server_with_broken_plugin();
    let (status, body) = http_post(server.port, "/api/rpc/nope/method", r#"{"input":"hello"}"#);
    assert_eq!(status, 400, "POST /api/rpc/nope/method body: {body}");
    assert_contains(&body, "\"_tag\":\"RpcError\"", "rpc unknown id tag");
    assert_contains(&body, "\"type\":\"rpc.unavailable\"", "rpc unknown id type");
    assert_contains(
        &body,
        "\"message\":\"RPC is unavailable: nope\"",
        "rpc unknown id message (dynamic rpcID)",
    );
    let (status, body) = http_post(server.port, "/api/rpc/broken/nope", r#"{"input":"hello"}"#);
    assert_eq!(status, 400, "POST /api/rpc/broken/nope body: {body}");
    assert_contains(&body, "\"_tag\":\"RpcError\"", "rpc unknown method tag");
    assert_contains(&body, "\"type\":\"rpc.method_not_found\"", "rpc unknown method type");
    assert_contains(
        &body,
        "\"message\":\"Unknown RPC method: broken.nope\"",
        "rpc unknown method message",
    );
}

// ---- Active: service-status wired surface (upstream service-status.test.ts) ----
//
// Wired semantics (src/main.rs): the state starts as
// `SharedServiceStatus::new()` (Starting, main.rs:1966); the listener
// binds, then `service_status.ready()` flips starting->ready *before*
// `axum::serve` (main.rs:2035-2038), and the `/api/info` handler maps
// the snapshot through `info_status_for` (main.rs:115-133: 200 only in
// Ready, body carries `version`/`pid`). So a fresh server observed
// over a socket is already ready-at-bind: the only state HTTP can
// observe here is Ready/200. HTTP cannot drive Starting, Failed, or
// Stopping — no endpoint flips `fail`/`begin_stopping`, and the
// 503/500 info branches are unreachable through this harness.
//
// The transition semantics themselves (starting only-from-start
// ready/fail, sticky fail, beginStopping idempotent) are covered by
// the 16 unit tests in `src/service_status.rs` (`mod tests`):
//   starting->ready only from starting:
//     moves_from_starting_to_ready, ready_fires_only_from_starting,
//     begin_is_ready_alias
//   sticky fail (fail only from starting; first error sticks):
//     keeps_a_startup_failure_until_shutdown,
//     fail_fires_only_from_starting_and_ready_stays_ready,
//     first_failure_error_sticks, shared_handle_records_first_error
//   beginStopping idempotent / stopping sticky:
//     keeps_stopping_after_shutdown_begins,
//     begin_stopping_from_every_state_except_stopped,
//     begin_stopping_clears_recorded_error
//   remaining lifecycle/wiring:
//     complete_fires_only_from_stopping, stopped_is_terminal,
//     defaults_and_initial_state, state_wire_tags_match_upstream,
//     info_gate_and_status_for_every_state,
//     shared_handle_clones_share_one_status
// The three tests below replace the former ignored panic placeholders
// `service_status_starting_to_ready`, `service_status_failure_is_sticky`,
// and `service_status_stopping_is_sticky`; each asserts only the
// observable ready-at-bind surface, not a transition driven over HTTP.

/// Formerly ignored `service_status_starting_to_ready`
/// (service-status.test.ts:6-13): the starting->ready transition
/// itself is unit-covered (see block above); over HTTP the observable
/// end state on a fresh server is ready — `/api/info` 200 with
/// non-empty `version` and a positive `pid`.
#[test]
fn service_status_fresh_server_info_is_ready() {
    let server = start_server();
    let (status, body) = http_get(server.port, "/api/info");
    assert_eq!(status, 200, "fresh server GET /api/info must be ready-at-bind body: {body}");
    let version = extract_string_field(&body, "version");
    assert!(!version.is_empty(), "ready /api/info version must be non-empty: {body}");
    let pid = extract_int_field(&body, "pid");
    assert!(pid > 0, "ready /api/info pid must be positive: {body}");
}

/// Formerly ignored `service_status_failure_is_sticky`
/// (service-status.test.ts:15-23): sticky fail is unit-covered (see
/// block above) and cannot be driven over HTTP, so this asserts only
/// the black-box complement — a fresh server is not failed (no 500)
/// and repeat `/api/info` reads stay stable 200 with the same
/// `version`/`pid`.
#[test]
fn service_status_fresh_server_info_is_not_failed() {
    let server = start_server();
    let (first_status, first_body) = http_get(server.port, "/api/info");
    assert_eq!(
        first_status, 200,
        "fresh server GET /api/info must not be failed (500) body: {first_body}"
    );
    let version = extract_string_field(&first_body, "version");
    assert!(!version.is_empty(), "ready /api/info version must be non-empty: {first_body}");
    let pid = extract_int_field(&first_body, "pid");
    assert!(pid > 0, "ready /api/info pid must be positive: {first_body}");

    let (second_status, second_body) = http_get(server.port, "/api/info");
    assert_eq!(second_status, 200, "repeat GET /api/info must stay ready body: {second_body}");
    assert_eq!(
        extract_string_field(&second_body, "version"),
        version,
        "repeat /api/info version must be stable: {second_body}"
    );
    assert_eq!(
        extract_int_field(&second_body, "pid"),
        pid,
        "repeat /api/info pid must be stable: {second_body}"
    );
}

/// Formerly ignored `service_status_stopping_is_sticky`
/// (service-status.test.ts:25-34): idempotent beginStopping is
/// unit-covered (see block above) and cannot be driven over HTTP, so
/// this asserts only the black-box complement — a fresh server is
/// not stopping (no 503) and repeat `/api/info` reads stay 200.
#[test]
fn service_status_fresh_server_info_is_not_stopping() {
    let server = start_server();
    let (status, body) = http_get(server.port, "/api/info");
    assert_eq!(status, 200, "fresh server GET /api/info must not be stopping (503) body: {body}");
    let version = extract_string_field(&body, "version");
    assert!(!version.is_empty(), "ready /api/info version must be non-empty: {body}");
    let pid = extract_int_field(&body, "pid");
    assert!(pid > 0, "ready /api/info pid must be positive: {body}");

    let (second_status, second_body) = http_get(server.port, "/api/info");
    assert_eq!(
        second_status, 200,
        "repeat GET /api/info must stay ready (not stopping) body: {second_body}"
    );
}

// ---- Active (flipped round11): adjacent stub-shape in routes_misc.rs ----

/// Upstream mcp.resource.catalog: GET /api/mcp/resource returns
/// Location.response(Mcp.ResourceCatalog) =
/// {location, data:{resources:[], templates:[]}} when nothing is
/// connected (protocol/src/groups/mcp.ts:109-112,
/// schema/src/mcp.ts:148-152). Rust handler `mcp_resource_catalog`
/// (routes_misc.rs:6747-6749, route :9164) now returns exactly that
/// located shape instead of the former accept_list data:[].
#[test]
fn mcp_resource_catalog_shape() {
    let server = start_server();
    let (status, body) = http_get(server.port, "/api/mcp/resource");
    assert_eq!(status, 200, "GET /api/mcp/resource body: {body}");
    assert_contains(&body, "\"location\"", "mcp.resource.catalog located wrapper");
    assert_contains(
        &body,
        &server.directory.display().to_string(),
        "mcp.resource.catalog location.directory value",
    );
    assert_contains(&body, "\"resources\":[]", "mcp.resource.catalog data.resources empty");
    assert_contains(&body, "\"templates\":[]", "mcp.resource.catalog data.templates empty");
    assert_not_contains(&body, "\"data\":[]", "mcp.resource.catalog data must be catalog object, not []");
}

// ---- Round26-4: attached client-MCP tools in the prompt loop ----
//
// Upstream precedence/naming (core `mcp/index.ts:1388-1462`,
// `tool/mcp.ts:28-30`, `tool/runtime.ts:377-382`): `Mcp.tools()` lets an
// attached client's tools shadow a configured server's tool of the same
// (`server`, `name`) pair, and the model-facing name is
// `normalizedName(server) + "_" + normalizedName(tool)` where
// normalization maps every char outside `[a-zA-Z0-9_-]` to `_` (so attach
// `tui` advertising `open_terminal` surfaces as `tui_open_terminal`).
// Rust session.rs (`attached_mcp_mapped_name`) mirrors that transform;
// the attach name here is `echohost`, a configured local MCP server in
// the fixture config (the shadow case — pty_ws exposes no list-names
// fn, so candidate attach names derive from configured servers), and
// the host advertises `echo_tool`, so the mock provider must be offered
// exactly `echohost_echo_tool` and its call must relay to the WS host
// as raw `echo_tool` with `_meta["ai.opencode/sessionID"]` stamped.
//
// Mock-provider harness adapted from tests/official_session_stream.rs
// (`start_mock_provider`/`create_session`/`post_prompt`/`messages`):
// OpenAI-compatible SSE over a local TcpListener, config-provider
// fixture (`providers.mock` in opencode.json), prompt via
// POST /api/session/{id}/prompt (spawns the loop; poll messages).

use serde_json::{Value, json};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

struct CmPromptMock {
    base_url: String,
    requests: Arc<Mutex<Vec<String>>>,
}

impl CmPromptMock {
    fn bodies(&self) -> Vec<String> {
        self.requests.lock().unwrap_or_else(|err| err.into_inner()).clone()
    }
}

fn cm_pm_data(value: Value) -> String {
    format!("data: {value}\n\n")
}

fn cm_pm_stop_chunks(text: &str) -> Vec<String> {
    vec![
        cm_pm_data(json!({"choices": [{"index": 0, "delta": {"content": text}}]})),
        cm_pm_data(json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]})),
        "data: [DONE]\n\n".to_string(),
    ]
}

fn cm_pm_read_body(stream: &mut TcpStream) -> Option<String> {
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
    let mut length = 0usize;
    for line in head.split("\r\n").skip(1) {
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap_or(0);
            }
        }
    }
    let mut body = raw[header_end..].to_vec();
    while body.len() < length {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => body.extend_from_slice(&buf[..n]),
        }
    }
    body.truncate(length);
    Some(String::from_utf8_lossy(&body).into_owned())
}

fn cm_pm_write_chunk(stream: &mut TcpStream, bytes: &[u8]) -> std::io::Result<()> {
    write!(stream, "{:x}\r\n", bytes.len())?;
    stream.write_all(bytes)?;
    stream.write_all(b"\r\n")?;
    stream.flush()
}

fn cm_pm_start(responses: Vec<Vec<String>>) -> CmPromptMock {
    let listener = TcpListener::bind((HOST, 0)).expect("bind prompt-loop mock provider");
    let port = listener.local_addr().expect("mock provider address").port();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let sink = requests.clone();
    std::thread::spawn(move || {
        for index in 0..responses.len().max(8) {
            let Ok((mut stream, _)) = listener.accept() else { continue };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let Some(body) = cm_pm_read_body(&mut stream) else { continue };
            sink.lock().unwrap_or_else(|err| err.into_inner()).push(body);
            let parts = responses.get(index).cloned().unwrap_or_else(|| cm_pm_stop_chunks("fallback"));
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            );
            for part in &parts {
                if cm_pm_write_chunk(&mut stream, part.as_bytes()).is_err() {
                    break;
                }
            }
            let _ = stream.write_all(b"0\r\n\r\n");
            let _ = stream.flush();
        }
    });
    CmPromptMock {
        base_url: format!("http://{HOST}:{port}"),
        requests,
    }
}

/// Owned `(name, status, input.text, content[0].text)` of the first
/// completed tool part in a messages response, if any.
fn cm_pm_completed_tool(messages: &Value) -> Option<(String, String, String, String)> {
    for message in messages["data"].as_array()? {
        let Some(content) = message["content"].as_array() else { continue };
        for part in content {
            if part["type"] == "tool" && part["state"]["status"] == "completed" {
                return Some((
                    part["name"].as_str().unwrap_or("").to_string(),
                    part["state"].to_string(),
                    part["state"]["input"]["text"].as_str().unwrap_or("").to_string(),
                    part["state"]["content"][0]["text"].as_str().unwrap_or("").to_string(),
                ));
            }
        }
    }
    None
}

fn cm_pm_has_stop_assistant(messages: &Value) -> bool {
    messages["data"]
        .as_array()
        .is_some_and(|arr| arr.iter().any(|m| m["type"] == "assistant" && m["finish"] == "stop"))
}

fn spawn_with_fetch_bridge(bridge_url: &str, bridge_token: &str) -> Server {
    let serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let suffix = unique_suffix();
    let directory = std::env::temp_dir().join(format!("opencode-rust-official-mcp-{suffix}"));
    std::fs::create_dir_all(&directory).expect("create temp directory for official-mcp server");
    let db_path = std::env::temp_dir().join(format!("opencode-rust-official-mcp-{suffix}.db"));
    let child = Command::new(env!("CARGO_BIN_EXE_opencode-rust"))
        .env("OPENCODE_RUST_PORT", PORT.to_string())
        .env("OPENCODE_RUST_HOST", HOST)
        .env("OPENCODE_RUST_DB", &db_path)
        .env("OPENCODE_RUST_DIRECTORY", &directory)
        .env("OPENCODE_RUST_PASSWORD", "")
        .env("OPENCODE_RUST_FETCH_BRIDGE_URL", bridge_url)
        .env("OPENCODE_RUST_FETCH_BRIDGE_TOKEN", bridge_token)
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

fn spawn_with_test_seams() -> Server {
    let serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let suffix = unique_suffix();
    let directory = std::env::temp_dir().join(format!("opencode-rust-official-mcp-{suffix}"));
    std::fs::create_dir_all(&directory).expect("create temp directory for official-mcp server");
    let db_path = std::env::temp_dir().join(format!("opencode-rust-official-mcp-{suffix}.db"));
    let child = Command::new(env!("CARGO_BIN_EXE_opencode-rust"))
        .env("OPENCODE_RUST_PORT", PORT.to_string())
        .env("OPENCODE_RUST_HOST", HOST)
        .env("OPENCODE_RUST_DB", &db_path)
        .env("OPENCODE_RUST_DIRECTORY", &directory)
        .env("OPENCODE_RUST_PASSWORD", "")
        .env("OPENCODE_RUST_TEST_SEAMS", "1")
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

/// Round 48: Rust-owned client-MCP seam reads (`client-mcp.test.ts`):
/// attached fake-host tools surface through `client_mcp_tools` (raw entry
/// preserved + owning server), and `client_mcp_call` relays to the host
/// with `_meta` sessionID stamping and returns its result verbatim.
#[test]
fn client_mcp_seam_tools_and_call_relay_to_attached_host() {
    let server = spawn_with_test_seams();
    let ticket = mint_client_mcp_ticket(server.port, "tui");
    let dir_enc = percent_encode_component(&server.directory.display().to_string());
    let path = format!("/api/experimental/client-mcp?name=tui&ticket={ticket}&location%5Bdirectory%5D={dir_enc}");
    let mut stream = ws_connect_cm(server.port, &path);
    client_mcp_fake_host_handshake_cm(
        &mut stream,
        r#"[{"name":"open_terminal","description":"Open a terminal","inputSchema":{"type":"object"}}]"#,
    );

    let mut host_stream = stream.try_clone().expect("clone client-mcp stream for host thread");
    let relay_calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let host_stop = Arc::new(AtomicBool::new(false));
    let thread_calls = relay_calls.clone();
    let thread_stop = host_stop.clone();
    let host_thread = std::thread::spawn(move || {
        while !thread_stop.load(Ordering::SeqCst) {
            let Some((opcode, payload)) = ws_recv_frame_cm(&mut host_stream, Duration::from_millis(500)) else {
                continue;
            };
            if opcode != 1 {
                continue;
            }
            let text = String::from_utf8_lossy(&payload).into_owned();
            if text.contains("\"tools/call\"") {
                thread_calls.lock().unwrap_or_else(|err| err.into_inner()).push(text.clone());
                let id = client_mcp_frame_id_cm(&text);
                client_mcp_reply_result_cm(&mut host_stream, &id, r#"{"content":[{"type":"text","text":"opened"}]}"#);
            }
        }
    });

    let dir_str = server.directory.display().to_string();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut found = false;
    while Instant::now() < deadline {
        let (status, body) = http_post(
            server.port,
            "/__rust_shim/client_mcp_tools",
            &json!({"directory": dir_str}).to_string(),
        );
        assert_eq!(status, 200, "client_mcp_tools seam body: {body}");
        let value: Value = serde_json::from_str(&body).expect("tools seam JSON");
        if let Some(tools) = value["tools"].as_array() {
            if tools
                .iter()
                .any(|tool| tool["server"] == "tui" && tool["name"] == "open_terminal" && tool["inputSchema"]["type"] == "object")
            {
                found = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(found, "attached tui/open_terminal surfaces via tools seam");

    let (status, body) = http_post(
        server.port,
        "/__rust_shim/client_mcp_call",
        &json!({"directory": dir_str, "server": "tui", "name": "open_terminal", "args": {}, "sessionID": "ses_client_mcp"}).to_string(),
    );
    assert_eq!(status, 200, "client_mcp_call seam body: {body}");
    let value: Value = serde_json::from_str(&body).expect("call seam JSON");
    assert_eq!(value["result"]["content"][0]["text"], "opened", "call seam result: {body}");

    let calls = relay_calls.lock().unwrap_or_else(|err| err.into_inner());
    assert_eq!(calls.len(), 1, "host saw exactly one tools/call: {calls:?}");
    assert!(
        calls[0].contains("ses_client_mcp"),
        "host call carries _meta sessionID: {}",
        calls[0]
    );
    drop(calls);

    host_stop.store(true, Ordering::SeqCst);
    ws_send_close_cm(&mut stream);
    let _ = host_thread.join();
}

/// Round 52: outbound fetch delegation through the env-gated fetch
/// bridge (`fetch-option.test.ts`): credential creation probes the
/// console config endpoint via the bridge with the Bearer key; the stub
/// bridge records the exact delegated request.
#[test]
fn fetch_bridge_credential_probes_console_config() {
    use std::io::{Read, Write};
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind bridge stub");
    let bridge_port = listener.local_addr().expect("bridge addr").port();
    let recorded = Arc::new(Mutex::new(Vec::<String>::new()));
    let recorded_thread = recorded.clone();
    let stub = std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut content_length = 0usize;
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&buf[..pos]).into_owned();
                            content_length = head
                                .lines()
                                .find_map(|line| {
                                    let (name, value) = line.split_once(':')?;
                                    name.eq_ignore_ascii_case("content-length")
                                        .then(|| value.trim().parse::<usize>().ok())
                                        .flatten()
                                })
                                .unwrap_or(0);
                            if buf.len() >= pos + 4 + content_length {
                                break;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                continue;
            };
            let body = String::from_utf8_lossy(&buf[pos + 4..]).into_owned();
            recorded_thread.lock().unwrap_or_else(|err| err.into_inner()).push(body);
            let reply = r#"{"status":200,"statusText":"OK","headers":[["content-type","application/json"]],"bodyBase64":"e30="}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                reply.len(),
                reply
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });

    let bridge_url = format!("http://127.0.0.1:{bridge_port}/__embedder_fetch");
    let server = spawn_with_fetch_bridge(&bridge_url, "test-token");
    let (status, body) = http_post(
        server.port,
        "/api/credential",
        r#"{"integrationID":"opencode","value":{"type":"key","key":"secret","metadata":{"server":"https://console.invalid"}}}"#,
    );
    assert_eq!(status, 200, "credential create body: {body}");

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let calls = recorded.lock().unwrap_or_else(|err| err.into_inner()).clone();
        if calls.iter().any(|call| {
            call.contains("\"method\":\"GET\"")
                && call.contains("https://console.invalid/api/v2/config")
                && call.contains("\"authorization\"")
                && call.contains("Bearer secret")
        }) {
            break;
        }
        assert!(Instant::now() < deadline, "bridge never recorded console config probe: {calls:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(stub);
}

/// Round26-4: a fake WS host attached as `echohost` (a configured local
/// MCP server in the fixture config — the shadow case) advertising
/// `echo_tool` surfaces in the prompt loop as `echohost_echo_tool`;
/// the mock provider calls the mapped name, the call relays over WS as
/// raw `echo_tool` with `_meta` sessionID, and the host's text result
/// lands in session history (and replays to the provider's next step).
#[test]
fn client_mcp_attached_tool_surfaces_in_prompt_loop_and_relays_call() {
    let tool_call_response = vec![
        cm_pm_data(json!({"choices": [{"index": 0, "delta": {"tool_calls": [
            {"index": 0, "id": "call_cm_1", "type": "function",
             "function": {"name": "echohost_echo_tool", "arguments": "{\"text\":\"hello\"}"}}
        ]}}]})),
        cm_pm_data(json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]})),
        "data: [DONE]\n\n".to_string(),
    ];
    let mock = cm_pm_start(vec![tool_call_response, cm_pm_stop_chunks("Done")]);
    let config = json!({
        "providers": {
            "mock": {
                "name": "Mock SSE Provider",
                "package": "aisdk:@ai-sdk/openai-compatible",
                "settings": {"baseURL": mock.base_url, "apiKey": "test-key", "fetchModels": false},
                "models": {"mock-1": {"name": "Mock 1"}}
            }
        },
        "mcp": {"servers": {"echohost": {"type": "local", "command": ["/bin/cat"]}}}
    })
    .to_string();
    let server = spawn_with_dir(&config);

    // Attach the fake host and complete the server-initiated handshake.
    let ticket = mint_client_mcp_ticket(server.port, "echohost");
    let dir = percent_encode_component(&server.directory.display().to_string());
    let path = format!("/api/experimental/client-mcp?name=echohost&ticket={ticket}&location%5Bdirectory%5D={dir}");
    let mut stream = ws_connect_cm(server.port, &path);
    client_mcp_fake_host_handshake_cm(
        &mut stream,
        r#"[{"name":"echo_tool","description":"Echo text","inputSchema":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}}]"#,
    );

    // Host responder thread: the prompt loop runs without this test
    // thread (prompt POST spawns server-side), so a thread owning the
    // cloned socket records `tools/call` frames and replies with text.
    let mut host_stream = stream.try_clone().expect("clone client-mcp stream for host thread");
    let relay_calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let host_stop = Arc::new(AtomicBool::new(false));
    let thread_calls = relay_calls.clone();
    let thread_stop = host_stop.clone();
    let host_thread = std::thread::spawn(move || {
        while !thread_stop.load(Ordering::SeqCst) {
            let Some((opcode, payload)) = ws_recv_frame_cm(&mut host_stream, Duration::from_millis(500)) else {
                continue;
            };
            if opcode != 1 {
                continue;
            }
            let text = String::from_utf8_lossy(&payload).into_owned();
            if text.contains("\"tools/call\"") {
                thread_calls.lock().unwrap_or_else(|err| err.into_inner()).push(text.clone());
                let id = client_mcp_frame_id_cm(&text);
                client_mcp_reply_result_cm(
                    &mut host_stream,
                    &id,
                    r#"{"content":[{"type":"text","text":"echoed hello"}],"isError":false}"#,
                );
            }
        }
    });

    // Registration happens in-memory right after the tools/list reply;
    // there is no HTTP surface to poll for it, so settle briefly (the
    // session-create POST below adds further slack) before prompting.
    std::thread::sleep(Duration::from_millis(300));

    let (status, body) = http_post(server.port, "/api/session", r#"{"model":{"id":"mock-1","providerID":"mock"}}"#);
    assert_eq!(status, 200, "POST /api/session body: {body}");
    let session_value: Value = serde_json::from_str(&body).expect("session response JSON");
    let session_id = session_value["data"]["id"].as_str().expect("session id").to_string();

    let (status, body) = http_post(
        server.port,
        &format!("/api/session/{session_id}/prompt"),
        r#"{"text":"echo hello"}"#,
    );
    assert_eq!(status, 200, "POST prompt body: {body}");

    // Poll history until the completed attached tool part and the final
    // stop assistant are both stored.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut messages: Value;
    loop {
        let (status, body) = http_get(server.port, &format!("/api/session/{session_id}/message?order=asc&limit=200"));
        assert_eq!(status, 200, "GET messages body: {body}");
        messages = serde_json::from_str(&body).expect("messages response JSON");
        if cm_pm_completed_tool(&messages).is_some() && cm_pm_has_stop_assistant(&messages) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for attached tool completion; last: {messages:#?}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    host_stop.store(true, Ordering::SeqCst);
    ws_send_close_cm(&mut stream);
    drop(stream);
    let _ = host_thread.join();

    // History: mapped name, host input, host text result.
    let (name, _state, input_text, content_text) = cm_pm_completed_tool(&messages).expect("completed attached tool part");
    assert_eq!(
        name, "echohost_echo_tool",
        "tool part carries the upstream mapped name: {messages:#?}"
    );
    assert_eq!(input_text, "hello", "tool part input echoes the model arguments");
    assert_eq!(content_text, "echoed hello", "tool part content carries the relayed host result");

    // Provider saw the mapped tool exactly once in step 1 (attached
    // shadows, no configured dupe) and the tool result replayed in
    // step 2 under the same call id.
    let bodies = mock.bodies();
    assert!(
        bodies.len() >= 2,
        "mock provider must receive both prompt steps, got {} requests",
        bodies.len()
    );
    assert_eq!(
        bodies[0].matches("echohost_echo_tool").count(),
        1,
        "mapped attached tool offered once in step 1: {}",
        bodies[0]
    );
    assert_contains(&bodies[1], "echoed hello", "step 2 replays the attached tool result");
    assert_contains(&bodies[1], "call_cm_1", "step 2 tool result paired by call id");

    // Relay: the WS host received tools/call for the RAW tool name with
    // the calling session stamped in _meta and the model arguments.
    let calls = relay_calls.lock().unwrap_or_else(|err| err.into_inner()).clone();
    assert_eq!(calls.len(), 1, "exactly one relayed tools/call expected, got {calls:?}");
    let frame = &calls[0];
    assert_contains(frame, "\"method\":\"tools/call\"", "relay frame method");
    assert_contains(frame, "\"name\":\"echo_tool\"", "relay frame carries the raw (unmapped) tool name");
    assert_contains(
        frame,
        &format!("\"ai.opencode/sessionID\":\"{session_id}\""),
        "relay frame stamps _meta sessionID",
    );
    assert_contains(frame, "\"text\":\"hello\"", "relay frame carries model arguments");
}

/// Round26-7: sibling of
/// `client_mcp_attached_tool_surfaces_in_prompt_loop_and_relays_call`
/// where `echohost` is NOT in the fixture config (no `mcp` key at
/// all — the attach-only case, upstream precedence with no configured
/// entry). The mapped tool must still surface in the prompt loop via
/// `client_mcp_attaches` enumeration and relay identically.
#[test]
fn client_mcp_attach_only_tool_surfaces_in_prompt_loop_and_relays_call() {
    let tool_call_response = vec![
        cm_pm_data(json!({"choices": [{"index": 0, "delta": {"tool_calls": [
            {"index": 0, "id": "call_cm_1", "type": "function",
             "function": {"name": "echohost_echo_tool", "arguments": "{\"text\":\"hello\"}"}}
        ]}}]})),
        cm_pm_data(json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]})),
        "data: [DONE]\n\n".to_string(),
    ];
    let mock = cm_pm_start(vec![tool_call_response, cm_pm_stop_chunks("Done")]);
    // No `mcp` entry: `echohost` exists only as a live WS attach.
    let config = json!({
        "providers": {
            "mock": {
                "name": "Mock SSE Provider",
                "package": "aisdk:@ai-sdk/openai-compatible",
                "settings": {"baseURL": mock.base_url, "apiKey": "test-key", "fetchModels": false},
                "models": {"mock-1": {"name": "Mock 1"}}
            }
        }
    })
    .to_string();
    let server = spawn_with_dir(&config);

    // Attach the fake host and complete the server-initiated handshake.
    let ticket = mint_client_mcp_ticket(server.port, "echohost");
    let dir = percent_encode_component(&server.directory.display().to_string());
    let path = format!("/api/experimental/client-mcp?name=echohost&ticket={ticket}&location%5Bdirectory%5D={dir}");
    let mut stream = ws_connect_cm(server.port, &path);
    client_mcp_fake_host_handshake_cm(
        &mut stream,
        r#"[{"name":"echo_tool","description":"Echo text","inputSchema":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}}]"#,
    );

    // Host responder thread: records `tools/call` frames and replies.
    let mut host_stream = stream.try_clone().expect("clone client-mcp stream for host thread");
    let relay_calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let host_stop = Arc::new(AtomicBool::new(false));
    let thread_calls = relay_calls.clone();
    let thread_stop = host_stop.clone();
    let host_thread = std::thread::spawn(move || {
        while !thread_stop.load(Ordering::SeqCst) {
            let Some((opcode, payload)) = ws_recv_frame_cm(&mut host_stream, Duration::from_millis(500)) else {
                continue;
            };
            if opcode != 1 {
                continue;
            }
            let text = String::from_utf8_lossy(&payload).into_owned();
            if text.contains("\"tools/call\"") {
                thread_calls.lock().unwrap_or_else(|err| err.into_inner()).push(text.clone());
                let id = client_mcp_frame_id_cm(&text);
                client_mcp_reply_result_cm(
                    &mut host_stream,
                    &id,
                    r#"{"content":[{"type":"text","text":"echoed hello"}],"isError":false}"#,
                );
            }
        }
    });

    // Registration happens in-memory right after the tools/list reply;
    // settle briefly before prompting (as in the r26-4 sibling).
    std::thread::sleep(Duration::from_millis(300));

    let (status, body) = http_post(server.port, "/api/session", r#"{"model":{"id":"mock-1","providerID":"mock"}}"#);
    assert_eq!(status, 200, "POST /api/session body: {body}");
    let session_value: Value = serde_json::from_str(&body).expect("session response JSON");
    let session_id = session_value["data"]["id"].as_str().expect("session id").to_string();

    let (status, body) = http_post(
        server.port,
        &format!("/api/session/{session_id}/prompt"),
        r#"{"text":"echo hello"}"#,
    );
    assert_eq!(status, 200, "POST prompt body: {body}");

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut messages: Value;
    loop {
        let (status, body) = http_get(server.port, &format!("/api/session/{session_id}/message?order=asc&limit=200"));
        assert_eq!(status, 200, "GET messages body: {body}");
        messages = serde_json::from_str(&body).expect("messages response JSON");
        if cm_pm_completed_tool(&messages).is_some() && cm_pm_has_stop_assistant(&messages) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for attach-only tool completion; last: {messages:#?}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    host_stop.store(true, Ordering::SeqCst);
    ws_send_close_cm(&mut stream);
    drop(stream);
    let _ = host_thread.join();

    let (name, _state, input_text, content_text) = cm_pm_completed_tool(&messages).expect("completed attached tool part");
    assert_eq!(
        name, "echohost_echo_tool",
        "attach-only tool carries the upstream mapped name: {messages:#?}"
    );
    assert_eq!(input_text, "hello", "tool part input echoes the model arguments");
    assert_eq!(content_text, "echoed hello", "tool part content carries the relayed host result");

    let bodies = mock.bodies();
    assert!(
        bodies.len() >= 2,
        "mock provider must receive both prompt steps, got {} requests",
        bodies.len()
    );
    assert_eq!(
        bodies[0].matches("echohost_echo_tool").count(),
        1,
        "mapped attach-only tool offered once in step 1: {}",
        bodies[0]
    );
    assert_contains(&bodies[1], "echoed hello", "step 2 replays the attached tool result");
    assert_contains(&bodies[1], "call_cm_1", "step 2 tool result paired by call id");

    let calls = relay_calls.lock().unwrap_or_else(|err| err.into_inner()).clone();
    assert_eq!(calls.len(), 1, "exactly one relayed tools/call expected, got {calls:?}");
    let frame = &calls[0];
    assert_contains(frame, "\"method\":\"tools/call\"", "relay frame method");
    assert_contains(frame, "\"name\":\"echo_tool\"", "relay frame carries the raw (unmapped) tool name");
    assert_contains(
        frame,
        &format!("\"ai.opencode/sessionID\":\"{session_id}\""),
        "relay frame stamps _meta sessionID",
    );
    assert_contains(frame, "\"text\":\"hello\"", "relay frame carries model arguments");
}

// ---- Round33-6: pairing browser-redeem wire legs (docs/r32-process.md §7.3 partial) ----
//
// Black-box port of the r20 curl probe (not in suite) against a
// password-configured spawned binary. `src/pairing.rs` unit tests pin
// the 302 shape, `serializeCookie` attribute order and failure
// messages in-process; this test pins the same legs on the wire:
// pair-create under Basic, browser redeem (302 + exact Set-Cookie),
// cookie auth incl. Origin/tamper rejection, single-use reuse, API
// redeem (token then works as the Basic password), and the unknown
// code browser/API split.

/// Std-only standard-alphabet base64 (padded), for minting a Basic
/// header carrying a redeemed API token (no literal to hardcode).
fn pairing_b64_encode(input: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let mut n = 0u32;
        for (i, b) in chunk.iter().enumerate() {
            n |= (*b as u32) << (16 - 8 * i);
        }
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 { TABLE[(n & 63) as usize] as char } else { '=' });
    }
    out
}

fn pairing_basic_auth_header(password: &str) -> String {
    format!(
        "Authorization: Basic {}",
        pairing_b64_encode(format!("opencode:{password}").as_bytes())
    )
}

/// Header-aware raw request returning `(status, headers, body)`.
/// `try_http_request_with_header` hardcodes `Accept: application/json`
/// and discards response headers, so it cannot drive the browser
/// (`Accept: text/html`) leg or assert `Location`/`Set-Cookie`/
/// `Content-Type`; this variant takes the Accept value explicitly
/// (single header, as a browser sends) plus extra header lines.
fn try_pairing_http_request(
    method: &str,
    port: u16,
    path: &str,
    body: Option<&str>,
    accept: &str,
    extra_headers: &[&str],
) -> std::io::Result<(u16, String, String)> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let payload = body.unwrap_or("");
    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: {HOST}:{port}\r\nAccept: {accept}\r\nConnection: close\r\n");
    if body.is_some() {
        request.push_str("Content-Type: application/json\r\n");
        request.push_str(&format!("Content-Length: {}\r\n", payload.len()));
    }
    for header in extra_headers {
        request.push_str(header);
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    request.push_str(payload);
    stream.write_all(request.as_bytes())?;
    let raw = read_response(&mut stream)?;
    let invalid = || {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "malformed HTTP response (no header terminator or status)",
        )
    };
    let (header_end, sep_len) = find_header_end(&raw).ok_or_else(invalid)?;
    let headers = String::from_utf8_lossy(&raw[..header_end]).into_owned();
    let status: u16 = headers
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|token| token.parse().ok())
        .ok_or_else(invalid)?;
    let resp_body = &raw[header_end + sep_len..];
    let decoded: Vec<u8> = if is_chunked(&headers) {
        decode_chunked(resp_body).unwrap_or_else(|| resp_body.to_vec())
    } else if let Some(len) = content_length(&headers) {
        resp_body[..resp_body.len().min(len)].to_vec()
    } else {
        resp_body.to_vec()
    };
    Ok((status, headers, String::from_utf8_lossy(&decoded).into_owned()))
}

fn pairing_http_request(
    method: &str,
    port: u16,
    path: &str,
    body: Option<&str>,
    accept: &str,
    extra_headers: &[&str],
) -> (u16, String, String) {
    try_pairing_http_request(method, port, path, body, accept, extra_headers).unwrap_or_else(|err| panic!("{method} {path} failed: {err}"))
}

/// Round33-6 browser-redeem wire flow (r20 curl probe, now in suite):
/// legs 1-5 in the section header above, against a server spawned
/// with password `secret` (`spawn_with_password`).
#[test]
fn pairing_browser_redeem_wire_flow() {
    let server = spawn_with_password("secret");
    let port = server.port;
    // Encoder sanity: must reproduce the known vector used across this
    // file (btoa("opencode:secret")) before it mints token credentials.
    let basic_secret = pairing_basic_auth_header("secret");
    assert_eq!(basic_secret, "Authorization: Basic b3BlbmNvZGU6c2VjcmV0");

    let create_code = |context: &str| -> String {
        let (status, _headers, body) =
            pairing_http_request("POST", port, "/api/pair", Some("{}"), "application/json", &[basic_secret.as_str()]);
        assert_eq!(status, 200, "POST /api/pair ({context}) body: {body}");
        let code = extract_string_field(&body, "code");
        assert!(!code.is_empty(), "POST /api/pair ({context}) code must be non-empty: {body}");
        assert_eq!(
            extract_int_field(&body, "expires_in"),
            300,
            "POST /api/pair ({context}) expires_in: {body}"
        );
        code
    };

    // Leg 1: POST /api/pair (Basic) -> code + expires_in 300.
    let code = create_code("browser");

    // Leg 2: browser navigation -> 302 to the web app fragment, no code
    // consumption, cache-control no-store, no Set-Cookie.
    let connect_path = format!("/auth/connect/{code}");
    let expected_location = format!("/#pair={code}");
    for attempt in ["first", "second"] {
        let (status, headers, body) = pairing_http_request("GET", port, &connect_path, None, "text/html", &[]);
        assert_eq!(
            status, 302,
            "browser GET {connect_path} ({attempt}) must be 302, headers: {headers} body: {body}"
        );
        assert_eq!(
            header_value(&headers, "location").as_deref(),
            Some(expected_location.as_str()),
            "browser redirect Location ({attempt}); headers: {headers}"
        );
        assert_eq!(
            header_value(&headers, "cache-control").as_deref(),
            Some("no-store"),
            "browser redirect cache-control ({attempt}); headers: {headers}"
        );
        assert_eq!(
            header_value(&headers, "set-cookie"),
            None,
            "browser redirect must not set cookies ({attempt}); headers: {headers}"
        );
        assert_eq!(body, "", "browser redirect empty body ({attempt}); headers: {headers}");
    }

    // Leg 3: the web app redeems the same code explicitly with JSON accept
    // -> 200 bare {token}; Basic token auth works; legacy cookies never do.
    let (status, _headers, body) = pairing_http_request("GET", port, &connect_path, None, "application/json", &[]);
    assert_eq!(status, 200, "JSON redeem GET {connect_path} body: {body}");
    let browser_token = extract_string_field(&body, "token");
    assert!(!browser_token.is_empty(), "JSON redeem token non-empty: {body}");
    assert_eq!(
        body,
        format!(r#"{{"token":"{browser_token}"}}"#),
        "JSON redeem body is bare PairingSession"
    );
    let basic_token = pairing_basic_auth_header(&browser_token);
    let (status, _headers, body) = pairing_http_request("GET", port, "/api/info", None, "application/json", &[basic_token.as_str()]);
    assert_eq!(status, 200, "GET /api/info with Basic session token body: {body}");

    let cookie_header = format!("Cookie: opencode_session_{port}={browser_token}");
    let (status, _headers, body) = pairing_http_request("GET", port, "/api/info", None, "application/json", &[cookie_header.as_str()]);
    assert_eq!(status, 401, "legacy session cookie must be rejected: {body}");
    assert_eq!(
        extract_string_field(&body, "_tag"),
        "UnauthorizedError",
        "legacy cookie UnauthorizedError: {body}"
    );

    // Leg 4: JSON reuse of a consumed code -> 401 UnauthorizedError.
    let (status, headers, body) = pairing_http_request("GET", port, &connect_path, None, "application/json", &[]);
    assert_eq!(status, 401, "reused code JSON GET {connect_path} body: {body}");
    let content_type = header_value(&headers, "content-type").unwrap_or_default();
    assert!(
        content_type.starts_with("application/json"),
        "reused code API content-type must be application/json, got {content_type:?}; headers: {headers}"
    );
    assert_eq!(
        extract_string_field(&body, "_tag"),
        "UnauthorizedError",
        "reused code API _tag: {body}"
    );
    assert_eq!(
        extract_string_field(&body, "message"),
        "Pairing link expired or already used",
        "reused code API message: {body}"
    );

    // API clients redeem a fresh code -> 200 JSON {token}, and the token
    // works as the Basic password. Cover both non-browser Accept shapes.
    for accept in ["application/json", "*/*"] {
        let api_code = create_code(accept);
        let api_path = format!("/auth/connect/{api_code}");
        let (status, _headers, body) = pairing_http_request("GET", port, &api_path, None, accept, &[]);
        assert_eq!(status, 200, "API GET {api_path} (Accept: {accept}) body: {body}");
        let api_token = extract_string_field(&body, "token");
        assert!(
            !api_token.is_empty(),
            "API redeem token must be non-empty (Accept: {accept}): {body}"
        );
        assert_eq!(
            body,
            format!(r#"{{"token":"{api_token}"}}"#),
            "API redeem body is bare PairingSession (Accept: {accept})"
        );
        let api_auth = pairing_basic_auth_header(&api_token);
        let (status, _headers, body) = pairing_http_request("GET", port, "/api/info", None, "application/json", &[api_auth.as_str()]);
        assert_eq!(
            status, 200,
            "GET /api/info with API token as Basic password (Accept: {accept}) body: {body}"
        );
    }

    // Leg 5: unknown code — browser navigations still redirect (without
    // consuming); API clients get UnauthorizedError.
    let unknown_path = "/auth/connect/nope-unknown-code-round33";
    let (status, headers, body) = pairing_http_request("GET", port, unknown_path, None, "text/html", &[]);
    assert_eq!(status, 302, "unknown code browser GET {unknown_path} body: {body}");
    assert_eq!(
        header_value(&headers, "location").as_deref(),
        Some("/#pair=nope-unknown-code-round33"),
        "unknown code browser redirect Location: {headers}"
    );
    assert_eq!(header_value(&headers, "set-cookie"), None, "unknown browser no cookie");

    let (status, headers, body) = pairing_http_request("GET", port, unknown_path, None, "application/json", &[]);
    assert_eq!(status, 401, "unknown code GET {unknown_path} (API) body: {body}");
    let content_type = header_value(&headers, "content-type").unwrap_or_default();
    assert!(
        content_type.starts_with("application/json"),
        "unknown code API content-type must be application/json, got {content_type:?}; headers: {headers}"
    );
    assert_eq!(
        extract_string_field(&body, "_tag"),
        "UnauthorizedError",
        "unknown code API _tag: {body}"
    );
    assert_eq!(
        extract_string_field(&body, "message"),
        "Pairing link expired or already used",
        "unknown code API message: {body}"
    );
}
