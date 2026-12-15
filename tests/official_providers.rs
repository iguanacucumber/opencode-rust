//! Std-only black-box tests ported from upstream
//! `packages/server/test/{model,provider,usage,integration-policy}.test.ts`.
//!
//! The binary is spawned (`CARGO_BIN_EXE_opencode-rust`) and spoken to over
//! raw `TcpStream`s — no external crates. Servers are serialized on a fixed
//! port (14213) via a static lock, and each test gets a fresh temp directory
//! used as `OPENCODE_RUST_DIRECTORY`.
//!
//! Mapping / deliberate omissions:
//! - `model.test.ts`: config-defined `custom`/`chat` model must appear in
//!   `/api/model`; `?types=image` excludes it, `types=image&types=chat`
//!   includes it.
//! - `provider.test.ts`: list wrapper, known providers, not-found error, and
//!   the pending SDK-plugin window (r48 test seam hides config providers while
//!   a plugin activation is pending; `provider_pending_window_hides_configured_provider`).
//! - `usage.test.ts`: its three cases inject a `UsageLimits` service
//!   (workspace limits, signed-out `null`, unavailable `503`). No env/config
//!   black-box input reaches such a service here, so only the tolerant
//!   shape (200 + `data`) is asserted; see `usage_limits_shape`.
//! - `integration-policy.test.ts`: ported with the upstream fixture
//!   (`INTEGRATION_POLICY_CONFIG`); connect/credential/wellknown deny legs
//!   live in `routes_misc`, the provider leg via `integration.use`
//!   filtering in `list_providers`.
//! - Round-5 additions (no direct upstream counterpart):
//!   `model_reasoning_models_carry_variants` (tolerant unfiltered-list
//!   variant substring), `model_default_returns_located_go_or_openrouter_model`,
//!   and the `message` field assertion on the provider-not-found error.

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PORT: u16 = 14213;
const HOST: &str = "127.0.0.1";

/// Upstream `model.test.ts` config: a custom provider with one chat model.
const CUSTOM_CONFIG: &str = r#"{
  "providers": {
    "custom": {
      "name": "Configured Custom Provider",
      "package": "aisdk:@ai-sdk/openai-compatible",
      "settings": { "apiKey": "secret" },
      "models": { "chat": {} }
    }
  }
}"#;

/// Upstream `integration-policy.test.ts:21-37` config content, verbatim:
/// authored `custom` provider, remote `wiki` MCP server, and the four
/// policies (`integration.connect` deny `*` / allow `opencode`,
/// `integration.use` deny `*` / allow `opencode#org_…`).
const INTEGRATION_POLICY_CONFIG: &str = r#"{
  "providers": {
    "custom": {
      "name": "Configured Custom Provider",
      "package": "@opencode/ai/providers/openai-compatible",
      "settings": { "apiKey": "secret" },
      "models": { "chat": {} }
    }
  },
  "mcp": { "servers": { "wiki": { "type": "remote", "url": "http://127.0.0.1:9/mcp" } } },
  "policies": [
    { "action": "integration.connect", "resource": "*", "effect": "deny" },
    { "action": "integration.connect", "resource": "opencode", "effect": "allow" },
    { "action": "integration.use", "resource": "*", "effect": "deny" },
    { "action": "integration.use", "resource": "opencode#org_01M3CAP8H43Z49CER6NT0Y3ZF1", "effect": "allow" }
  ]
}"#;

/// Serializes tests in this binary: every test binds the same fixed `PORT`.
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

/// Start a server. When `with_custom_config`, `opencode.json` defining
/// `providers.custom.models.chat` is written into its directory first
/// (upstream writes the same file before serving in `model.test.ts`).
fn start_server(with_custom_config: bool) -> Server {
    start_server_with_config(if with_custom_config { Some(CUSTOM_CONFIG) } else { None })
}

/// Variant spawn helper: write `opencode_json` as `<directory>/opencode.json`
/// before spawning (the file `config::load` reads for policies/providers/mcp).
fn start_server_with_config(opencode_json: Option<&str>) -> Server {
    start_server_with_config_seams(opencode_json, false)
}

fn start_server_with_config_seams(opencode_json: Option<&str>, test_seams: bool) -> Server {
    let serial = SERIAL.lock().unwrap_or_else(|err| err.into_inner());
    let suffix = unique_suffix();
    let directory = std::env::temp_dir().join(format!("opencode-rust-providers-{suffix}"));
    std::fs::create_dir_all(&directory).expect("create temp directory for provider test server");
    if let Some(content) = opencode_json {
        std::fs::write(directory.join("opencode.json"), content).expect("write opencode.json");
    }
    let db_path = std::env::temp_dir().join(format!("opencode-rust-providers-{suffix}.db"));

    let mut command = Command::new(env!("CARGO_BIN_EXE_opencode-rust"));
    command
        .env("OPENCODE_RUST_PORT", PORT.to_string())
        .env("OPENCODE_RUST_HOST", HOST)
        .env("OPENCODE_RUST_DB", &db_path)
        .env("OPENCODE_RUST_DIRECTORY", &directory)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if test_seams {
        command.env("OPENCODE_RUST_TEST_SEAMS", "1");
    } else {
        command.env_remove("OPENCODE_RUST_TEST_SEAMS");
    }
    let child = command.spawn().expect("spawn opencode-rust binary");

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
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => panic!("opencode-rust exited early with {status} before becoming ready"),
                Ok(None) => {}
                Err(err) => panic!("failed to poll opencode-rust child process: {err}"),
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

    /// Path with upstream's `location[directory]` query (this binary serves
    /// a single startup directory, which is the same directory).
    fn located_path(&self, route: &str) -> String {
        let sep = if route.contains('?') { '&' } else { '?' };
        format!("{route}{sep}location%5Bdirectory%5D={}", self.directory.display())
    }
}

fn http_request(method: &str, port: u16, path: &str, body: Option<&str>) -> (u16, String) {
    try_http_request(method, port, path, body).unwrap_or_else(|err| panic!("{method} {path} failed: {err}"))
}

fn http_get(port: u16, path: &str) -> (u16, String) {
    http_request("GET", port, path, None)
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
    let invalid = || std::io::Error::new(std::io::ErrorKind::InvalidData, "malformed HTTP response");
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

/// Serialized ModelInfo field-presence checks for the configured custom chat
/// model. Key order in JSON objects is not contractual (serde sorts keys), so
/// assert each field separately instead of one adjacent substring.
fn assert_custom_chat(body: &str, context: &str) {
    assert_contains(body, "\"id\":\"chat\"", context);
    assert_contains(body, "\"modelID\":\"chat\"", context);
    assert_contains(body, "\"providerID\":\"custom\"", context);
    assert_contains(body, "\"type\":\"chat\"", context);
}

#[test]
fn model_lists_configured_custom_chat_model() {
    let server = start_server(true);
    let path = server.located_path("/api/model");
    let (status, body) = http_get(server.port, &path);
    assert_eq!(status, 200, "GET {path} body: {body}");
    assert_contains(&body, "\"location\":{\"directory\":", "model list wrapper");
    assert_contains(&body, &server.directory.display().to_string(), "model list location");
    assert_contains(&body, "\"data\":[", "model list data");
    // model.test.ts: data contains {providerID: "custom", id: "chat"}.
    assert_custom_chat(&body, "configured custom chat model listed");
    // Built-in catalog survives the config merge.
    assert_contains(&body, "\"providerID\":\"opencode-go\"", "model list keeps opencode-go");
    assert_contains(&body, "\"providerID\":\"openrouter\"", "model list keeps openrouter");
}

#[test]
fn model_types_filter_excludes_and_includes_custom_chat() {
    let server = start_server(true);

    // model.test.ts: ?types=image excludes the custom chat model.
    let images_path = format!("{}&types=image", server.located_path("/api/model"));
    let (status, body) = http_get(server.port, &images_path);
    assert_eq!(status, 200, "GET {images_path} body: {body}");
    assert_contains(&body, "\"data\":[", "image-filtered model list");
    assert_not_contains(&body, "\"providerID\":\"custom\"", "types=image excludes custom chat");

    // model.test.ts: appending types=chat includes it again.
    let both_path = format!("{images_path}&types=chat");
    let (status, body) = http_get(server.port, &both_path);
    assert_eq!(status, 200, "GET {both_path} body: {body}");
    assert_custom_chat(&body, "types=image&types=chat includes custom chat");

    // types=chat alone also includes it.
    let chat_path = format!("{}&types=chat", server.located_path("/api/model"));
    let (status, body) = http_get(server.port, &chat_path);
    assert_eq!(status, 200, "GET {chat_path} body: {body}");
    assert_custom_chat(&body, "types=chat includes custom chat");
}

#[test]
fn model_reasoning_models_carry_variants() {
    let server = start_server(false);
    // No `types` filter: the unfiltered model list.
    let path = server.located_path("/api/model");
    let (status, body) = http_get(server.port, &path);
    assert_eq!(status, 200, "GET {path} body: {body}");
    assert_contains(&body, "\"data\":[", "model list data");
    // Preferred shape (live catalog): some opencode-go/openrouter reasoning
    // model starts its variants with `low` (the default/deepseek effort
    // sets, serialized as `{id, settings}` per variant).
    let has_low_variant = body.contains("\"variants\":[{\"id\":\"low\"");
    // Tolerant arm: any variant object at all. The live catalog is fetched
    // from models.dev at startup (3s timeout, then the fallback catalog is
    // kept; on success it replaces the fallback), so explicit-variant key
    // order and effort sets can vary with upstream data.
    let has_any_variant = body.contains("\"variants\":[{\"id\":");
    // Fallback arm: the curated fallback catalog's muse models carry the
    // muse effort set, whose first variant id is `minimal`.
    let has_fallback_muse_variant = body.contains("\"id\":\"minimal\"");
    assert!(
        has_low_variant || has_any_variant || has_fallback_muse_variant,
        "GET {path}: expected a reasoning variant (low / any variant / fallback muse minimal)"
    );
}

#[test]
fn model_default_returns_located_go_or_openrouter_model() {
    let server = start_server(false);
    let path = server.located_path("/api/model/default");
    let (status, body) = http_get(server.port, &path);
    assert_eq!(status, 200, "GET {path} body: {body}");
    assert_contains(&body, "\"location\":{\"directory\":", "model default location wrapper");
    assert_contains(&body, &server.directory.display().to_string(), "model default location");
    // `data` must be a model object (not null) from a supported provider:
    // the handler resolves the engine default against the registry, whose
    // models are only opencode-go/openrouter (plus config, absent here).
    assert_contains(&body, "\"data\":{", "model default data is a model object");
    assert_contains(&body, "\"modelID\":\"", "model default modelID present");
    assert!(
        body.contains("\"providerID\":\"opencode-go\"") || body.contains("\"providerID\":\"openrouter\""),
        "GET {path}: expected providerID opencode-go or openrouter in body: {body}"
    );
}

#[test]
fn provider_list_shape_includes_configured_custom() {
    let server = start_server(true);
    let path = server.located_path("/api/provider");
    let (status, body) = http_get(server.port, &path);
    assert_eq!(status, 200, "GET {path} body: {body}");
    // provider.test.ts shape: {location: {directory}, data: [...]}.
    assert_contains(&body, "\"location\":{\"directory\":", "provider list wrapper");
    assert_contains(&body, &server.directory.display().to_string(), "provider list location");
    assert_contains(&body, "\"id\":\"opencode-go\"", "built-in provider opencode-go listed");
    assert_contains(&body, "\"id\":\"openrouter\"", "built-in provider openrouter listed");
    assert_contains(&body, "\"id\":\"custom\"", "configured provider custom listed");
    assert_contains(&body, "Configured Custom Provider", "configured provider name");
}

#[test]
fn provider_get_and_not_found_shape() {
    let server = start_server(true);

    let (status, body) = http_get(server.port, "/api/provider/opencode-go");
    assert_eq!(status, 200, "GET /api/provider/opencode-go body: {body}");
    assert_contains(&body, "\"id\":\"opencode-go\"", "provider get opencode-go");

    let (status, body) = http_get(server.port, "/api/provider/custom");
    assert_eq!(status, 200, "GET /api/provider/custom body: {body}");
    assert_contains(&body, "\"id\":\"custom\"", "provider get custom");
    assert_contains(&body, "Configured Custom Provider", "provider get custom name");

    // provider.test.ts: unknown provider is
    // 404 {_tag: "ProviderNotFoundError", providerID: <id>}.
    let (status, body) = http_get(server.port, "/api/provider/nope-provider");
    assert_eq!(status, 404, "GET /api/provider/nope-provider body: {body}");
    assert_contains(&body, "\"_tag\":\"ProviderNotFoundError\"", "provider not found tag");
    assert_contains(&body, "\"providerID\":\"nope-provider\"", "provider not found providerID");
    // Encoded shape also carries `message` (spec: `_tag`*, `providerID`*,
    // `message`*); assert the field, not the exact wording.
    assert_contains(&body, "\"message\":\"", "provider not found message field");
    assert_not_contains(&body, "\"message\":\"\"", "provider not found message non-empty");
}

#[test]
fn provider_pending_window_hides_configured_provider() {
    let server = start_server_with_config_seams(Some(CUSTOM_CONFIG), true);
    let port = server.port;
    let seam = server.located_path("/__rust_shim/sdk_plugin_pending");
    let (status, body) = http_request("POST", port, &seam, Some(r#"{"pluginID":"slow-plugin","pending":true}"#));
    assert_eq!(status, 204, "pending seam start body: {body}");

    let path = server.located_path("/api/provider");
    let (status, body) = http_get(port, &path);
    assert_eq!(status, 200, "pending provider list body: {body}");
    assert_contains(&body, "\"location\":{\"directory\":", "pending provider location");
    assert_contains(&body, "\"id\":\"opencode-go\"", "pending list keeps built-ins");
    assert_not_contains(&body, "\"id\":\"custom\"", "pending list hides configured provider");

    let (status, body) = http_get(port, "/api/provider/custom");
    assert_eq!(status, 404, "pending configured provider get body: {body}");
    assert_contains(&body, "\"_tag\":\"ProviderNotFoundError\"", "pending get error tag");
    assert_contains(&body, "\"providerID\":\"custom\"", "pending get providerID");

    for route in ["/api/agent", "/api/model", "/api/skill", "/api/integration"] {
        let (status, body) = http_get(port, &server.located_path(route));
        assert_eq!(status, 200, "pending {route} body: {body}");
    }

    let (status, body) = http_request("POST", port, &seam, Some(r#"{"pluginID":"slow-plugin","pending":false}"#));
    assert_eq!(status, 204, "pending seam end body: {body}");
    let (status, body) = http_get(port, "/api/provider/custom");
    assert_eq!(status, 200, "activated configured provider get body: {body}");
    assert_contains(&body, "\"id\":\"custom\"", "activated provider visible");
}

#[test]
fn usage_limits_shape() {
    let server = start_server(false);
    let path = server.located_path("/api/experimental/usage/limits");
    let (status, body) = http_get(server.port, &path);
    assert_eq!(status, 200, "GET {path} body: {body}");
    // usage.test.ts asserts {data: <limits>} / {data: null} via an injected
    // service; black-box here only the wrapper shape is reachable, so accept
    // any `data` value (object or null) and require no error body.
    assert_contains(&body, "\"data\":", "usage limits data wrapper");
    assert_not_contains(&body, "UnavailableError", "usage limits not unavailable by default");
}

/// Upstream `integration-policy.test.ts`, verbatim in intent, with the
/// upstream fixture (`INTEGRATION_POLICY_CONFIG`): `integration.connect`
/// denies connect/credential/wellknown for non-`opencode` integrations
/// (MCP integrations exempt), and `integration.use` deny `*` (allow only
/// `opencode#org_…`, which the signed-out bare `opencode` resource does not
/// match) empties the provider list — free tier, built-ins, and the authored
/// `custom` provider all denied (`:90-91`).
#[test]
fn integration_policy_denies_connect_and_credential() {
    let server = start_server_with_config(Some(INTEGRATION_POLICY_CONFIG));
    let port = server.port;

    let path = server.located_path("/api/integration");
    let (status, body) = http_get(port, &path);
    assert_eq!(status, 200, "GET {path} body: {body}");
    assert_contains(&body, "\"id\":\"opencode\"", "allowed integration opencode listed");
    assert_contains(&body, "\"source\":\"mcp\"", "mcp integration listed outside policy");

    for (route, payload) in [
        ("/api/integration/anthropic/connect/key", r#"{"key":"sk-test"}"#),
        (
            "/api/credential",
            r#"{"integrationID":"anthropic","value":{"type":"key","key":"sk-test"}}"#,
        ),
    ] {
        let (status, body) = http_request("POST", port, route, Some(payload));
        assert_eq!(status, 400, "POST {route} body: {body}");
        assert_contains(&body, "\"_tag\":\"InvalidRequestError\"", "policy deny tag");
        assert_contains(&body, "\"kind\":\"integration_policy\"", "policy deny kind");
    }

    let (status, body) = http_get(port, "/api/credential");
    assert_eq!(status, 200, "GET /api/credential body: {body}");
    assert_contains(&body, "\"data\":[]", "denied credential was not stored");

    let (status, body) = http_request(
        "POST",
        port,
        "/api/experimental/integration/wellknown",
        Some(r#"{"url":"https://ai.acme.com"}"#),
    );
    assert_eq!(status, 400, "POST wellknown body: {body}");
    assert_contains(&body, "\"kind\":\"integration_policy\"", "wellknown policy deny kind");

    let path = server.located_path("/api/provider");
    let (status, body) = http_get(port, &path);
    assert_eq!(status, 200, "GET {path} body: {body}");
    assert_contains(&body, "\"data\":[]", "provider list empty under deny policy");
}
