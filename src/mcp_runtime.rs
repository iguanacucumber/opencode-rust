//! Local stdio MCP client/runtime.
//!
//! Configured `type: "local"` MCP servers from the merged raw config
//! (`config::base_config_for`) are spawned once per `(directory, name)`,
//! negotiated with a line-delimited JSON-RPC handshake (`initialize` ->
//! response -> `notifications/initialized` -> paginated `tools/list`),
//! and kept alive with a reader thread routing responses to pending
//! callers, a writer thread serializing frames, and a bounded stderr
//! drain. Tool calls are multiplexed by unique JSON-RPC ids with
//! startup/catalog/execution timeouts from config. A dead child is
//! respawned safely on the next `ensure`/call (single-flight per key);
//! explicit lifecycle hooks (`connect_server`, `disconnect_server`,
//! `remove_server`, `shutdown_all`, `shutdown_for_directory`) kill and
//! reap children cleanly.
//!
//! Public API:
//! - [`ensure_mcp_for_location`] starts configured local servers
//!   asynchronously (process spawn + handshake thread; never blocks on
//!   the handshake).
//! - [`await_local_mcp_startup`] waits up to a bounded grace for
//!   servers still in their startup window.
//! - [`local_mcp_tools`] snapshots cached `tools/list` definitions per
//!   server, refreshing lazily after `notifications/tools/list_changed`.
//! - [`call_tool`] (async, offloads to `spawn_blocking`) and
//!   [`call_tool_blocking`] / [`call_tool_blocking_cancellable`] call a
//!   tool and return its raw `tools/call` JSON-RPC result.
//! - [`server_statuses`] returns upstream-shaped `{name, status}` rows.
//! - [`connect_server`], [`disconnect_server`], [`remove_server`],
//!   [`add_server`], [`shutdown_all`], [`shutdown_for_directory`].
//!
//! All mutex guards are short-lived: no guard is held across blocking
//! process I/O or channel waits. Callers on async runtimes must use
//! `tokio::task::spawn_blocking` (or the async [`call_tool`] wrapper).

use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt::Write as _,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio},
    sync::{
        Arc, Condvar, LazyLock, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

/// Maximum unmatched stdout frame bytes before the server is closed.
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
/// Bounded stderr tail retained for exit diagnostics.
const STDERR_TAIL_BYTES: usize = 1000;
/// Pagination caps for `tools/list`.
const MAX_TOOL_PAGES: usize = 100;
const MAX_TOOLS: usize = 4096;
/// Default phase timeouts (milliseconds), mirroring upstream defaults
/// (execution default kept to the documented 60 s sane default here).
const DEFAULT_STARTUP_MS: u64 = 30_000;
const DEFAULT_CATALOG_MS: u64 = 30_000;
const DEFAULT_EXECUTION_MS: u64 = 60_000;
/// Bounded startup grace callers (the prompt loop) use per step.
pub const DEFAULT_STARTUP_GRACE: Duration = Duration::from_millis(2_000);

const PROTOCOL_VERSION: &str = "2025-11-25";
const CLIENT_NAME: &str = "opencode-rust";
const CLIENT_VERSION: &str = "0.1.0";

type Key = (String, String);

#[derive(Clone, Debug, PartialEq, Eq)]
struct McpTimeouts {
    startup: Duration,
    catalog: Duration,
    execution: Duration,
}

impl Default for McpTimeouts {
    fn default() -> Self {
        Self {
            startup: Duration::from_millis(DEFAULT_STARTUP_MS),
            catalog: Duration::from_millis(DEFAULT_CATALOG_MS),
            execution: Duration::from_millis(DEFAULT_EXECUTION_MS),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LocalServerConfig {
    command: Vec<String>,
    cwd: Option<String>,
    environment: HashMap<String, String>,
    timeouts: McpTimeouts,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RemoteServerConfig {
    url: String,
    headers: BTreeMap<String, String>,
    timeouts: McpTimeouts,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ServerConfig {
    Local(LocalServerConfig),
    Remote(RemoteServerConfig),
}

impl ServerConfig {
    fn timeouts(&self) -> &McpTimeouts {
        match self {
            Self::Local(config) => &config.timeouts,
            Self::Remote(config) => &config.timeouts,
        }
    }

    fn is_remote(&self) -> bool {
        matches!(self, Self::Remote(_))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ParsedServerKind {
    Local(LocalServerConfig),
    Remote(RemoteServerConfig),
    Disabled,
    Invalid(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ParsedServer {
    name: String,
    kind: ParsedServerKind,
}

#[derive(Clone, Debug)]
enum Phase {
    Starting,
    Connected,
    Failed(String),
    Dead(String),
    Disconnected,
}

impl Phase {
    fn is_active(&self) -> bool {
        matches!(self, Self::Starting | Self::Connected)
    }
}

struct Inner {
    phase: Phase,
    tools: Vec<Value>,
    tools_dirty: bool,
    pending: HashMap<u64, mpsc::SyncSender<Result<Value, String>>>,
}

struct RemoteRuntime {
    session_id: Mutex<Option<String>>,
    protocol_version: Mutex<Option<String>>,
}

struct ServerHandle {
    dir: String,
    name: String,
    config: ServerConfig,
    inner: Mutex<Inner>,
    cv: Condvar,
    next_id: AtomicU64,
    child: Mutex<Option<Child>>,
    writer_tx: Mutex<Option<mpsc::SyncSender<String>>>,
    stderr_tail: Arc<Mutex<String>>,
    remote: Option<RemoteRuntime>,
}

/// Upstream stdio transport capacity: a child that stops reading stdin must
/// not make the host queue unbounded frames.
const WRITER_QUEUE_CAPACITY: usize = 64;

static REGISTRY: LazyLock<Mutex<HashMap<Key, Arc<ServerHandle>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
/// Runtime-added server configs (`add_server`), overriding merged config.
static OVERRIDES: LazyLock<Mutex<HashMap<Key, Value>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
/// Runtime-removed configured servers, hidden until `add_server`/re-add.
static TOMBSTONES: LazyLock<Mutex<HashSet<Key>>> = LazyLock::new(|| Mutex::new(HashSet::new()));
/// Servers force-connected despite `disabled: true` in config (POST connect
/// overrides disabled until disconnect/remove/restart, matching upstream).
static FORCE_CONNECT: LazyLock<Mutex<HashSet<Key>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

// ---------------------------------------------------------------------------
// Config parsing
// ---------------------------------------------------------------------------

fn is_direct_legacy_mcp(value: &Value) -> bool {
    matches!(value.get("type").and_then(Value::as_str), Some("local" | "remote"))
}

fn positive_ms(value: &Value) -> Option<u64> {
    value.as_u64().filter(|n| *n > 0)
}

/// Parse one timeout value: legacy integer ms or `{startup, catalog, execution}`.
fn parse_timeout_value(value: &Value, into: &mut McpTimeouts) {
    match value {
        Value::Number(_) => {
            if let Some(ms) = positive_ms(value) {
                let duration = Duration::from_millis(ms);
                into.startup = duration;
                into.catalog = duration;
                into.execution = duration;
            }
        }
        Value::Object(map) => {
            if let Some(ms) = map.get("startup").and_then(positive_ms) {
                into.startup = Duration::from_millis(ms);
            }
            if let Some(ms) = map.get("catalog").and_then(positive_ms) {
                into.catalog = Duration::from_millis(ms);
            }
            if let Some(ms) = map.get("execution").and_then(positive_ms) {
                into.execution = Duration::from_millis(ms);
            }
        }
        _ => {}
    }
}

fn top_level_timeouts(cfg: &Value, mcp: &serde_json::Map<String, Value>) -> McpTimeouts {
    let mut timeouts = McpTimeouts::default();
    if let Some(ms) = cfg.pointer("/experimental/mcp_timeout").and_then(positive_ms) {
        let duration = Duration::from_millis(ms);
        timeouts.catalog = duration;
        timeouts.execution = duration;
    }
    if let Some(value) = mcp.get("timeout").filter(|value| !is_direct_legacy_mcp(value)) {
        parse_timeout_value(value, &mut timeouts);
    }
    timeouts
}

fn parse_local_config(server: &Value, base_timeouts: &McpTimeouts) -> Result<LocalServerConfig, String> {
    let command = server
        .get("command")
        .and_then(Value::as_array)
        .ok_or_else(|| "MCP local server config is missing a command array".to_string())?;
    if command.is_empty() {
        return Err("MCP local server config command must not be empty".to_string());
    }
    let mut parts = Vec::with_capacity(command.len());
    for part in command {
        let text = part
            .as_str()
            .ok_or_else(|| "MCP local server config command entries must be strings".to_string())?;
        parts.push(text.to_string());
    }
    if parts[0].is_empty() {
        return Err("MCP local server config command must not be empty".to_string());
    }
    let cwd = server
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let mut environment = HashMap::new();
    if let Some(value) = server.get("environment") {
        let map = value
            .as_object()
            .ok_or_else(|| "MCP local server config environment must be an object of strings".to_string())?;
        for (key, val) in map {
            let text = val
                .as_str()
                .ok_or_else(|| "MCP local server config environment values must be strings".to_string())?;
            environment.insert(key.clone(), text.to_string());
        }
    }
    let mut timeouts = base_timeouts.clone();
    if let Some(value) = server.get("timeout") {
        parse_timeout_value(value, &mut timeouts);
    }
    Ok(LocalServerConfig {
        command: parts,
        cwd,
        environment,
        timeouts,
    })
}

/// Parse one remote MCP server config: validated http(s) URL, all-string
/// headers map (checked as HTTP header names/values), and phase timeouts.
/// Error messages never include header values so configured secrets do not
/// leak into status rows or logs.
fn parse_remote_config(server: &Value, base_timeouts: &McpTimeouts) -> Result<RemoteServerConfig, String> {
    let raw_url = server
        .get("url")
        .and_then(Value::as_str)
        .ok_or_else(|| "MCP remote server config is missing a url string".to_string())?;
    if raw_url.trim().is_empty() {
        return Err("Invalid MCP server URL: url must not be empty".to_string());
    }
    let url = reqwest::Url::parse(raw_url).map_err(|_| format!("Invalid MCP server URL: {raw_url}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!("Invalid MCP server URL: {raw_url} (scheme must be http or https)"));
    }
    if url.host_str().is_none_or(str::is_empty) {
        return Err(format!("Invalid MCP server URL: {raw_url} (missing host)"));
    }
    let mut headers = BTreeMap::new();
    if let Some(value) = server.get("headers") {
        let map = value
            .as_object()
            .ok_or_else(|| "MCP remote server config headers must be an object of strings".to_string())?;
        for (key, val) in map {
            let text = val
                .as_str()
                .ok_or_else(|| format!("MCP remote server config header '{key}' must be a string"))?;
            reqwest::header::HeaderName::from_bytes(key.as_bytes())
                .map_err(|_| format!("MCP remote server config has invalid header name '{key}'"))?;
            reqwest::header::HeaderValue::from_str(text)
                .map_err(|_| format!("MCP remote server config header '{key}' has an invalid value"))?;
            headers.insert(key.clone(), text.to_string());
        }
    }
    let mut timeouts = base_timeouts.clone();
    if let Some(value) = server.get("timeout") {
        parse_timeout_value(value, &mut timeouts);
    }
    Ok(RemoteServerConfig {
        url: raw_url.to_string(),
        headers,
        timeouts,
    })
}

fn is_disabled(server: &Value) -> bool {
    server.get("disabled").and_then(Value::as_bool) == Some(true) || server.get("enabled").and_then(Value::as_bool) == Some(false)
}

fn parse_server_entry(name: &str, server: &Value, base_timeouts: &McpTimeouts, servers_map: bool) -> Option<ParsedServer> {
    let object = server.as_object()?;
    let ty = object.get("type").and_then(Value::as_str);
    if !servers_map && ty.is_none() {
        return None;
    }
    let kind = if is_disabled(server) {
        ParsedServerKind::Disabled
    } else {
        match ty {
            Some("local") => match parse_local_config(server, base_timeouts) {
                Ok(config) => ParsedServerKind::Local(config),
                Err(error) => ParsedServerKind::Invalid(error),
            },
            Some("remote") => match parse_remote_config(server, base_timeouts) {
                Ok(config) => ParsedServerKind::Remote(config),
                Err(error) => ParsedServerKind::Invalid(error),
            },
            Some(other) => ParsedServerKind::Invalid(format!("unsupported MCP server type: {other}")),
            None => ParsedServerKind::Invalid("MCP server config is missing a type".to_string()),
        }
    };
    Some(ParsedServer {
        name: name.to_string(),
        kind,
    })
}

/// Parse all server-like entries from a raw merged config, sorted by name.
/// `mcp.servers` wins; when absent the legacy direct `mcp` map is used.
fn parse_configured_servers(cfg: &Value) -> Vec<ParsedServer> {
    let Some(mcp) = cfg.get("mcp").and_then(Value::as_object) else {
        return Vec::new();
    };
    let servers_map = mcp.get("servers").and_then(Value::as_object);
    let from_servers = servers_map.is_some();
    let map = servers_map.unwrap_or(mcp);
    let base_timeouts = top_level_timeouts(cfg, mcp);
    let mut out = Vec::new();
    for (name, server) in map {
        if !from_servers && name == "timeout" && !is_direct_legacy_mcp(server) {
            continue;
        }
        if !from_servers && name == "servers" {
            continue;
        }
        if !server.is_object() {
            continue;
        }
        if let Some(parsed) = parse_server_entry(name, server, &base_timeouts, from_servers) {
            out.push(parsed);
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

fn effective_configured_servers(dir: &str) -> Vec<ParsedServer> {
    let cfg = crate::config::base_config_for(dir);
    let mcp = cfg.get("mcp").and_then(Value::as_object);
    let base_timeouts = mcp.map_or_else(McpTimeouts::default, |m| top_level_timeouts(&cfg, m));
    let mut servers: BTreeMap<String, ParsedServer> = parse_configured_servers(&cfg)
        .into_iter()
        .map(|server| (server.name.clone(), server))
        .collect();
    let tombstones: HashSet<String> = {
        let guard = lock(&*TOMBSTONES);
        guard.iter().filter(|(d, _)| d == dir).map(|(_, n)| n.clone()).collect()
    };
    for name in tombstones {
        servers.remove(&name);
    }
    let overrides: Vec<(String, Value)> = {
        let guard = lock(&*OVERRIDES);
        guard
            .iter()
            .filter(|((d, _), _)| d == dir)
            .map(|((_, name), value)| (name.clone(), value.clone()))
            .collect()
    };
    for (name, value) in overrides {
        if value.is_object() {
            if let Some(parsed) = parse_server_entry(&name, &value, &base_timeouts, true) {
                servers.insert(name, parsed);
            } else {
                servers.insert(
                    name.clone(),
                    ParsedServer {
                        name,
                        kind: ParsedServerKind::Invalid("MCP server config must be an object".to_string()),
                    },
                );
            }
        } else {
            servers.insert(
                name.clone(),
                ParsedServer {
                    name,
                    kind: ParsedServerKind::Invalid("MCP server config must be an object".to_string()),
                },
            );
        }
    }
    let forced: HashSet<String> = {
        let guard = lock(&*FORCE_CONNECT);
        guard.iter().filter(|(d, _)| d == dir).map(|(_, n)| n.clone()).collect()
    };
    if !forced.is_empty() {
        for name in forced {
            let Some(server) = servers.get(&name).cloned() else {
                continue;
            };
            if !matches!(server.kind, ParsedServerKind::Disabled) {
                continue;
            }
            let Some(raw) = raw_configured_entry(dir, &name) else {
                continue;
            };
            let mut enabled = raw.clone();
            if let Some(obj) = enabled.as_object_mut() {
                obj.remove("disabled");
                obj.remove("enabled");
            }
            if let Some(forced_server) = parse_server_entry(&name, &enabled, &base_timeouts, true)
                && matches!(forced_server.kind, ParsedServerKind::Local(_) | ParsedServerKind::Remote(_))
            {
                servers.insert(name, forced_server);
            }
        }
    }
    servers.into_values().collect()
}

/// Raw effective config entry for `name` (override first, else merged config),
/// ignoring tombstones. Used for force-connect/failed-status details.
fn raw_configured_entry(dir: &str, name: &str) -> Option<Value> {
    let key = (dir.to_string(), name.to_string());
    if let Some(value) = lock(&*OVERRIDES).get(&key).cloned() {
        return Some(value);
    }
    let cfg = crate::config::base_config_for(dir);
    let mcp = cfg.get("mcp").and_then(Value::as_object)?;
    let map = mcp.get("servers").and_then(Value::as_object).unwrap_or(mcp);
    map.get(name).cloned()
}

fn configured_entries_with_status(name: &str, server: &Value) -> Option<ParsedServer> {
    parse_server_entry(name, server, &McpTimeouts::default(), true)
}

/// Local MCP servers of a merged config as sorted `(name, command)` pairs.
///
/// Primary shape is the `mcp.servers` map; when it is absent (or not an
/// object) the legacy direct `mcp` map is used, skipping non-object
/// entries. Only `type: "local"` servers with a non-empty all-string
/// `command` and `disabled` not `true` qualify; remote and malformed
/// entries are skipped.
#[cfg(test)]
fn local_mcp_servers(cfg: &Value) -> Vec<(String, Vec<String>)> {
    parse_configured_servers(cfg)
        .into_iter()
        .filter_map(|server| match server.kind {
            ParsedServerKind::Local(config) => Some((server.name, config.command)),
            ParsedServerKind::Remote(_) | ParsedServerKind::Disabled | ParsedServerKind::Invalid(_) => None,
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Server handle / JSON-RPC plumbing
// ---------------------------------------------------------------------------

fn resolve_cwd(directory: &str, cwd: Option<&str>) -> PathBuf {
    let Some(cwd) = cwd.filter(|value| !value.is_empty()) else {
        return PathBuf::from(directory);
    };
    let expanded = if cwd == "~" {
        std::env::var_os("HOME").map_or_else(|| PathBuf::from(directory), PathBuf::from)
    } else if let Some(rest) = cwd.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        PathBuf::from(home).join(rest)
    } else {
        PathBuf::from(cwd)
    };
    if expanded.is_absolute() {
        expanded
    } else {
        Path::new(directory).join(expanded)
    }
}

fn file_uri(directory: &str) -> String {
    let mut uri = String::from("file://");
    if !directory.starts_with('/') {
        uri.push('/');
    }
    for ch in directory.chars() {
        match ch {
            ' ' | '"' | '<' | '>' | '\\' | '^' | '`' | '{' | '|' | '}' | '?' | '#' => {
                let _ = write!(uri, "%{:02X}", ch as u32);
            }
            ch if (ch as u32) < 0x20 || (ch as u32) == 0x7f => {
                let _ = write!(uri, "%{:02X}", ch as u32);
            }
            ch => uri.push(ch),
        }
    }
    uri
}

fn format_rpc_error(error: &Value) -> String {
    let code = error.get("code").and_then(Value::as_i64);
    let message = error.get("message").and_then(Value::as_str);
    match (code, message) {
        (Some(code), Some(message)) => format!("MCP error {code}: {message}"),
        (Some(code), None) => format!("MCP error {code}"),
        (None, Some(message)) => format!("MCP error: {message}"),
        (None, None) => "MCP error response".to_string(),
    }
}

fn append_tail(tail: &mut String, chunk: &str) {
    tail.push_str(chunk);
    if tail.len() > STDERR_TAIL_BYTES {
        let mut start = tail.len() - STDERR_TAIL_BYTES;
        while start < tail.len() && !tail.is_char_boundary(start) {
            start += 1;
        }
        tail.drain(..start);
    }
}

/// Bounded line reader: reads through the next `\n` (or EOF), failing
/// once the unmatched line exceeds `max_bytes`.
enum FrameRead {
    Line(Vec<u8>),
    Eof,
    TooLong,
}

fn read_bounded_line(reader: &mut impl BufRead, max_bytes: usize) -> std::io::Result<FrameRead> {
    let mut line = Vec::new();
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return if line.is_empty() {
                Ok(FrameRead::Eof)
            } else {
                Ok(FrameRead::Line(line))
            };
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            if line.len().saturating_add(pos) > max_bytes {
                return Ok(FrameRead::TooLong);
            }
            line.extend_from_slice(&available[..pos]);
            reader.consume(pos + 1);
            return Ok(FrameRead::Line(line));
        }
        let len = available.len();
        if line.len().saturating_add(len) > max_bytes {
            return Ok(FrameRead::TooLong);
        }
        line.extend_from_slice(available);
        reader.consume(len);
    }
}

#[cfg(test)]
fn handshake_lines() -> [String; 2] {
    let initialize = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {"name": CLIENT_NAME, "version": CLIENT_VERSION}
        }
    });
    let initialized = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    [format!("{initialize}\n"), format!("{initialized}\n")]
}

impl ServerHandle {
    fn new(dir: &str, name: &str, config: ServerConfig) -> Arc<Self> {
        let remote = match &config {
            ServerConfig::Local(_) => None,
            ServerConfig::Remote(_) => Some(RemoteRuntime {
                session_id: Mutex::new(None),
                protocol_version: Mutex::new(None),
            }),
        };
        Arc::new(Self {
            dir: dir.to_string(),
            name: name.to_string(),
            config,
            inner: Mutex::new(Inner {
                phase: Phase::Starting,
                tools: Vec::new(),
                tools_dirty: false,
                pending: HashMap::new(),
            }),
            cv: Condvar::new(),
            next_id: AtomicU64::new(1),
            child: Mutex::new(None),
            writer_tx: Mutex::new(None),
            stderr_tail: Arc::new(Mutex::new(String::new())),
            remote,
        })
    }

    fn new_disconnected(dir: &str, name: &str, config: ServerConfig) -> Arc<Self> {
        let handle = Self::new(dir, name, config);
        {
            let mut inner = lock(&handle.inner);
            inner.phase = Phase::Disconnected;
        }
        handle
    }

    fn phase(&self) -> Phase {
        lock(&self.inner).phase.clone()
    }

    fn timeouts(&self) -> &McpTimeouts {
        self.config.timeouts()
    }

    fn is_remote(&self) -> bool {
        self.remote.is_some()
    }

    fn phase_error(&self, phase: &Phase) -> String {
        match phase {
            Phase::Failed(error) | Phase::Dead(error) => error.clone(),
            Phase::Disconnected => format!("MCP server '{}' is disconnected", self.name),
            Phase::Starting | Phase::Connected => "MCP server is not connected".to_string(),
        }
    }

    fn log_prefix(&self) -> String {
        format!("mcp_runtime({}/{}):", self.dir, self.name)
    }

    fn send_frame(&self, value: &Value) -> Result<(), String> {
        let mut text = value.to_string();
        if text.len() + 1 > MAX_FRAME_BYTES {
            return Err(format!("outgoing MCP frame exceeds {MAX_FRAME_BYTES} bytes"));
        }
        text.push('\n');
        let tx = lock(&self.writer_tx).clone();
        match tx {
            Some(tx) => match tx.try_send(text) {
                Ok(()) => Ok(()),
                Err(mpsc::TrySendError::Full(_)) => {
                    let message = format!("MCP server '{}' stopped reading stdin (write queue full)", self.name);
                    let active = self.fail_common(message.clone(), true);
                    if active {
                        tracing::warn!("{} {message}", self.log_prefix());
                    }
                    Err(message)
                }
                Err(mpsc::TrySendError::Disconnected(_)) => Err("MCP server is not connected".to_string()),
            },
            None => Err("MCP server is not connected".to_string()),
        }
    }

    fn notify(&self, method: &str, params: Option<Value>) {
        if self.is_remote() {
            if let Err(error) = self.send_remote_rpc(method, params.as_ref(), None, self.timeouts().catalog, None) {
                tracing::debug!("{} failed to send notification {method}: {error}", self.log_prefix());
            }
            return;
        }
        let mut frame = json!({"jsonrpc": "2.0", "method": method});
        if let Some(params) = params {
            frame["params"] = params;
        }
        if let Err(error) = self.send_frame(&frame) {
            tracing::debug!("{} failed to send notification {method}: {error}", self.log_prefix());
        }
    }

    fn request_with_cancel(&self, method: &str, params: &Value, timeout: Duration, cancel: Option<&AtomicBool>) -> Result<Value, String> {
        if self.is_remote() {
            {
                let inner = lock(&self.inner);
                if !inner.phase.is_active() {
                    return Err(self.phase_error(&inner.phase));
                }
            }
            let id = self.next_id.fetch_add(1, Ordering::SeqCst);
            return self.send_remote_rpc(method, Some(params), Some(id), timeout, cancel);
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = mpsc::sync_channel(1);
        {
            let mut inner = lock(&self.inner);
            if !inner.phase.is_active() {
                return Err(self.phase_error(&inner.phase));
            }
            inner.pending.insert(id, tx);
        }
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params.clone(),
        });
        if let Err(error) = self.send_frame(&frame) {
            lock(&self.inner).pending.remove(&id);
            return Err(error);
        }
        let deadline = Instant::now() + timeout;
        loop {
            if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                lock(&self.inner).pending.remove(&id);
                return Err(format!("MCP request {method} was cancelled"));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                lock(&self.inner).pending.remove(&id);
                return Err(format!(
                    "MCP request {method} to '{}' timed out after {} ms",
                    self.name,
                    timeout.as_millis()
                ));
            }
            let wait = if cancel.is_some() {
                remaining.min(Duration::from_millis(25))
            } else {
                remaining
            };
            match rx.recv_timeout(wait) {
                Ok(result) => return result,
                Err(mpsc::RecvTimeoutError::Timeout) if cancel.is_some() => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    lock(&self.inner).pending.remove(&id);
                    return Err(format!(
                        "MCP request {method} to '{}' timed out after {} ms",
                        self.name,
                        timeout.as_millis()
                    ));
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    lock(&self.inner).pending.remove(&id);
                    return Err(format!("MCP server '{}' closed while waiting for {method}", self.name));
                }
            }
        }
    }

    fn request(&self, method: &str, params: &Value, timeout: Duration) -> Result<Value, String> {
        self.request_with_cancel(method, params, timeout, None)
    }

    fn send_remote_rpc(
        &self,
        method: &str,
        params: Option<&Value>,
        id: Option<u64>,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Value, String> {
        let Some(remote) = self.remote.as_ref() else {
            return Err(format!("MCP server '{}' is not a remote server", self.name));
        };
        {
            let inner = lock(&self.inner);
            if !inner.phase.is_active() {
                return Err(self.phase_error(&inner.phase));
            }
        }
        let config = match &self.config {
            ServerConfig::Remote(config) => config.clone(),
            ServerConfig::Local(_) => return Err(format!("MCP server '{}' is not a remote server", self.name)),
        };
        let session_id = lock(&remote.session_id).clone();
        let protocol_version = lock(&remote.protocol_version).clone();
        let body = match id {
            Some(id) => json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": params.cloned().unwrap_or_else(|| json!({})),
            }),
            None => {
                let mut frame = json!({"jsonrpc": "2.0", "method": method});
                if let Some(params) = params {
                    frame["params"] = params.clone();
                }
                frame
            }
        };
        let (tx, rx) = mpsc::sync_channel(1);
        let server_name = self.name.clone();
        let method_owned = method.to_string();
        let spawned = thread::Builder::new().name(format!("mcp-http-{server_name}")).spawn(move || {
            let outcome = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(runtime) => runtime.block_on(async {
                    let client = match reqwest::Client::builder().redirect(reqwest::redirect::Policy::limited(10)).build() {
                        Ok(client) => client,
                        Err(error) => {
                            return RemoteExchange {
                                result: Err(RemoteFailure {
                                    message: format!(
                                        "failed to initialize HTTP client for MCP server '{server_name}': {}",
                                        sanitize_error_text(&error.to_string())
                                    ),
                                    dead: true,
                                }),
                                session_id: None,
                                clear_session: false,
                                tools_changed: false,
                            };
                        }
                    };
                    match tokio::time::timeout(
                        timeout,
                        remote_http_exchange(
                            &client,
                            &config,
                            &server_name,
                            session_id.as_deref(),
                            protocol_version.as_deref(),
                            &method_owned,
                            &body,
                            id,
                            timeout,
                        ),
                    )
                    .await
                    {
                        Ok(outcome) => outcome,
                        Err(_) => RemoteExchange {
                            result: Err(RemoteFailure {
                                message: format!(
                                    "MCP request {method_owned} to '{server_name}' timed out after {} ms",
                                    timeout.as_millis()
                                ),
                                dead: false,
                            }),
                            session_id: None,
                            clear_session: false,
                            tools_changed: false,
                        },
                    }
                }),
                Err(error) => RemoteExchange {
                    result: Err(RemoteFailure {
                        message: format!(
                            "failed to start HTTP runtime for MCP server '{server_name}': {}",
                            sanitize_error_text(&error.to_string())
                        ),
                        dead: true,
                    }),
                    session_id: None,
                    clear_session: false,
                    tools_changed: false,
                },
            };
            let _ = tx.send(outcome);
        });
        if let Err(error) = spawned {
            return Err(format!("failed to start HTTP thread for MCP server '{}': {error}", self.name));
        }
        let deadline = Instant::now() + timeout + Duration::from_millis(250);
        let outcome = loop {
            if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                return Err(format!("MCP request {method} was cancelled"));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(format!(
                    "MCP request {method} to '{}' timed out after {} ms",
                    self.name,
                    timeout.as_millis()
                ));
            }
            let wait = if cancel.is_some() {
                remaining.min(Duration::from_millis(25))
            } else {
                remaining
            };
            match rx.recv_timeout(wait) {
                Ok(outcome) => break outcome,
                Err(mpsc::RecvTimeoutError::Timeout) if cancel.is_some() => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    return Err(format!(
                        "MCP request {method} to '{}' timed out after {} ms",
                        self.name,
                        timeout.as_millis()
                    ));
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let message = format!("MCP server '{}' closed while waiting for {method}", self.name);
                    let active = self.fail_common(message.clone(), true);
                    if active {
                        tracing::warn!("{} {message}", self.log_prefix());
                    }
                    return Err(message);
                }
            }
        };
        if let Some(remote) = &self.remote {
            let mut session = lock(&remote.session_id);
            if outcome.clear_session {
                *session = None;
            } else if let Some(session_id) = outcome.session_id.clone().filter(|value| !value.is_empty()) {
                *session = Some(session_id);
            }
        }
        if outcome.tools_changed {
            self.mark_tools_dirty();
        }
        match outcome.result {
            Ok(value) => {
                let phase = self.phase();
                if phase.is_active() {
                    Ok(value)
                } else {
                    Err(self.phase_error(&phase))
                }
            }
            Err(failure) => {
                if failure.dead {
                    let active = self.fail_common(failure.message.clone(), true);
                    if active {
                        tracing::warn!("{} {}", self.log_prefix(), failure.message);
                    }
                }
                Err(failure.message)
            }
        }
    }

    fn take_child(&self) -> Option<Child> {
        lock(&self.child).take()
    }

    fn stop_process(&self) {
        {
            let mut writer = lock(&self.writer_tx);
            drop(writer.take());
        }
        if let Some(mut child) = self.take_child() {
            terminate_child_tree(&mut child);
        }
    }

    fn stop_child_with_status(&self) -> Option<ExitStatus> {
        let mut child = self.take_child()?;
        terminate_child_tree(&mut child)
    }

    #[allow(clippy::needless_pass_by_value)]
    fn fail_common(&self, error: String, dead: bool) -> bool {
        let mut inner = lock(&self.inner);
        let active = inner.phase.is_active();
        if active {
            inner.phase = if dead {
                Phase::Dead(error.clone())
            } else {
                Phase::Failed(error.clone())
            };
            inner.tools.clear();
            inner.tools_dirty = false;
        }
        let pending = std::mem::take(&mut inner.pending);
        drop(inner);
        for (_, tx) in pending {
            let _ = tx.send(Err(error.clone()));
        }
        self.cv.notify_all();
        self.stop_process();
        active
    }

    #[allow(clippy::needless_pass_by_value)]
    fn fail_attempt(&self, error: String) {
        let active = self.fail_common(error.clone(), false);
        if active {
            tracing::warn!("{} {error}", self.log_prefix());
        }
    }

    fn closed_with_status(&self, reason: String, status: Option<ExitStatus>) {
        let tail = lock(&self.stderr_tail).trim().to_string();
        let mut message = reason;
        if let Some(status) = status {
            let _ = write!(message, " ({status})");
        }
        if !tail.is_empty() {
            message.push_str(": ");
            message.push_str(&tail);
        }
        let active = self.fail_common(message.clone(), true);
        if active {
            tracing::warn!("{} {message}", self.log_prefix());
        }
    }

    fn transport_closed(&self, reason: String) {
        let status = self.stop_child_with_status();
        self.closed_with_status(reason, status);
    }

    /// Synchronously observe an already-exited child (closing the race where a
    /// caller acts before the reader thread sees EOF).
    fn detect_exit(&self) -> bool {
        let exited = {
            let mut guard = lock(&self.child);
            match guard.as_mut() {
                Some(child) => match child.try_wait() {
                    Ok(Some(status)) => {
                        guard.take();
                        Some(Some(status))
                    }
                    Ok(None) => None,
                    Err(_) => {
                        guard.take();
                        Some(None)
                    }
                },
                None => None,
            }
        };
        match exited {
            Some(status) => {
                self.closed_with_status(format!("MCP server '{}' exited", self.name), status);
                true
            }
            None => false,
        }
    }

    fn mark_tools_dirty(&self) {
        let mut inner = lock(&self.inner);
        if inner.phase.is_active() {
            inner.tools_dirty = true;
        }
    }

    fn fail_startup(&self, error: String) {
        if self.is_remote() {
            let active = self.fail_common(error.clone(), true);
            if active {
                tracing::warn!("{} {error}", self.log_prefix());
            }
        } else {
            self.fail_attempt(error);
        }
    }

    fn startup_handshake(self: Arc<Self>) {
        let capabilities = if self.is_remote() { json!({"roots": {}}) } else { json!({}) };
        let init_params = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": capabilities,
            "clientInfo": {"name": CLIENT_NAME, "version": CLIENT_VERSION},
        });
        let init = match self.request("initialize", &init_params, self.timeouts().startup) {
            Ok(result) => result,
            Err(error) => {
                self.fail_startup(format!("initialize failed: {error}"));
                return;
            }
        };
        if let Some(remote) = &self.remote {
            if let Err(error) = validate_remote_initialize_result(&init) {
                self.fail_startup(format!("initialize failed: {error}"));
                return;
            }
            if let Some(version) = init.get("protocolVersion").and_then(Value::as_str) {
                *lock(&remote.protocol_version) = Some(version.to_string());
            }
            if let Err(error) = self.send_remote_rpc("notifications/initialized", None, None, self.timeouts().startup, None) {
                self.fail_startup(format!("notifications/initialized failed: {error}"));
                return;
            }
        } else {
            if !init.is_object() {
                self.fail_attempt("initialize failed: result was not an object".to_string());
                return;
            }
            self.notify("notifications/initialized", None);
        }
        let tools = match self.list_all_tools() {
            Ok(tools) => tools,
            Err(error) => {
                self.fail_startup(format!("tools/list failed: {error}"));
                return;
            }
        };
        let mut inner = lock(&self.inner);
        if matches!(inner.phase, Phase::Starting) {
            let dirty = inner.tools_dirty;
            inner.phase = Phase::Connected;
            inner.tools = tools;
            inner.tools_dirty = dirty;
            drop(inner);
            self.cv.notify_all();
            tracing::debug!("{} connected", self.log_prefix());
        } else {
            drop(inner);
        }
    }

    fn list_all_tools(&self) -> Result<Vec<Value>, String> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen_cursors: HashSet<String> = HashSet::new();
        for page_index in 0..MAX_TOOL_PAGES {
            let params = match &cursor {
                Some(cursor) => json!({"cursor": cursor}),
                None => json!({}),
            };
            let result = self.request("tools/list", &params, self.timeouts().catalog)?;
            let Some(page) = result.get("tools").and_then(Value::as_array) else {
                return Err("tools/list result missing tools array".to_string());
            };
            for tool in page {
                let valid = tool.is_object()
                    && tool.get("name").and_then(Value::as_str).is_some_and(|name| !name.is_empty())
                    && tool.get("inputSchema").is_some_and(Value::is_object);
                if valid {
                    tools.push(tool.clone());
                    if tools.len() > MAX_TOOLS {
                        return Err(format!("tools/list exceeded {MAX_TOOLS} tools"));
                    }
                }
            }
            let next = result
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|cursor| !cursor.is_empty())
                .map(str::to_string);
            match next {
                None => return Ok(tools),
                Some(next) => {
                    if !seen_cursors.insert(next.clone()) {
                        return Err(format!("tools/list repeated cursor on page {}", page_index + 2));
                    }
                    cursor = Some(next);
                }
            }
        }
        Err(format!("tools/list pagination exceeded {MAX_TOOL_PAGES} pages"))
    }

    fn refresh_dirty_tools(&self) {
        let should_refresh = {
            let mut inner = lock(&self.inner);
            if !matches!(inner.phase, Phase::Connected) || !inner.tools_dirty {
                false
            } else {
                inner.tools_dirty = false;
                true
            }
        };
        if !should_refresh {
            return;
        }
        match self.list_all_tools() {
            Ok(tools) => {
                let mut inner = lock(&self.inner);
                if matches!(inner.phase, Phase::Connected) {
                    inner.tools = tools;
                }
                drop(inner);
                self.cv.notify_all();
            }
            Err(error) => {
                let active = self.fail_common(format!("tools/list refresh failed: {error}"), self.is_remote());
                if active {
                    tracing::warn!("{} tools/list refresh failed: {error}", self.log_prefix());
                }
            }
        }
    }

    fn wait_until_ready(&self, deadline: Instant) -> Result<(), String> {
        self.wait_until_ready_cancel(deadline, None)
    }

    fn wait_until_ready_cancel(&self, deadline: Instant, cancel: Option<&AtomicBool>) -> Result<(), String> {
        let mut inner = lock(&self.inner);
        loop {
            if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                return Err(format!("MCP server '{}' startup wait was cancelled", self.name));
            }
            match &inner.phase {
                Phase::Connected => return Ok(()),
                Phase::Failed(error) | Phase::Dead(error) => return Err(error.clone()),
                Phase::Disconnected => return Err(format!("MCP server '{}' is disconnected", self.name)),
                Phase::Starting => {}
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(format!(
                    "MCP server '{}' did not finish starting before the startup deadline",
                    self.name
                ));
            }
            let wait = if cancel.is_some() {
                remaining.min(Duration::from_millis(25))
            } else {
                remaining
            };
            let (guard, _) = self.cv.wait_timeout(inner, wait).unwrap_or_else(std::sync::PoisonError::into_inner);
            inner = guard;
        }
    }

    fn handle_line(self: &Arc<Self>, line: &[u8]) {
        if line.iter().all(u8::is_ascii_whitespace) {
            return;
        }
        let value: Value = match serde_json::from_slice(line) {
            Ok(value) => value,
            Err(error) => {
                tracing::debug!("{} ignored malformed JSON-RPC line: {error}", self.log_prefix());
                return;
            }
        };
        let Some(object) = value.as_object() else {
            return;
        };
        if let Some(method) = object.get("method").and_then(Value::as_str) {
            if let Some(id) = object.get("id") {
                let response = match method {
                    "ping" => json!({"jsonrpc": "2.0", "id": id, "result": {}}),
                    "roots/list" => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {"roots": [{"uri": file_uri(&self.dir)}]},
                    }),
                    _ => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {"code": -32601, "message": format!("Method not found: {method}")},
                    }),
                };
                let _ = self.send_frame(&response);
            } else if method == "notifications/tools/list_changed" {
                self.mark_tools_dirty();
            }
            return;
        }
        let Some(id) = object.get("id").and_then(Value::as_u64) else {
            return;
        };
        let Some(sender) = lock(&self.inner).pending.remove(&id) else {
            return;
        };
        let result = if let Some(error) = object.get("error").filter(|value| !value.is_null()) {
            Err(format_rpc_error(error))
        } else if let Some(result) = object.get("result") {
            Ok(result.clone())
        } else {
            Err("JSON-RPC response missing both result and error".to_string())
        };
        let _ = sender.send(result);
    }
}

// ---------------------------------------------------------------------------
// Remote Streamable HTTP transport helpers
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct RemoteFailure {
    message: String,
    dead: bool,
}

struct RemoteExchange {
    result: Result<Value, RemoteFailure>,
    session_id: Option<String>,
    clear_session: bool,
    tools_changed: bool,
}

fn sanitize_error_text(text: &str) -> String {
    let cleaned: String = text.chars().map(|ch| if ch.is_control() { ' ' } else { ch }).collect();
    let trimmed = cleaned.trim();
    if trimmed.len() <= 240 {
        return trimmed.to_string();
    }
    let mut end = 240;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &trimmed[..end])
}

fn validate_remote_initialize_result(result: &Value) -> Result<(), String> {
    let Some(object) = result.as_object() else {
        return Err("result was not an object".to_string());
    };
    let Some(version) = object
        .get("protocolVersion")
        .and_then(Value::as_str)
        .filter(|version| !version.is_empty())
    else {
        return Err("result missing protocolVersion".to_string());
    };
    if !matches!(version, "2024-11-05" | "2025-03-26" | "2025-06-18" | "2025-11-25") {
        return Err(format!("unsupported protocol version '{version}'"));
    }
    if let Some(capabilities) = object.get("capabilities")
        && !capabilities.is_object()
    {
        return Err("capabilities was not an object".to_string());
    }
    Ok(())
}

fn parse_rpc_error_from_body(body: &[u8]) -> Option<Value> {
    let value: Value = serde_json::from_slice(body).ok()?;
    match value {
        Value::Object(object) => object.get("error").filter(|error| !error.is_null()).cloned(),
        Value::Array(items) => items.iter().find_map(|item| {
            item.as_object()
                .and_then(|object| object.get("error"))
                .filter(|error| !error.is_null())
                .cloned()
        }),
        _ => None,
    }
}

fn inspect_rpc_message(value: &Value, expected_id: Option<u64>, tools_changed: &mut bool) -> Option<Result<Value, RemoteFailure>> {
    match value {
        Value::Array(items) => {
            let mut found = None;
            for item in items {
                if let Some(result) = inspect_rpc_message(item, expected_id, tools_changed)
                    && found.is_none()
                {
                    found = Some(result);
                }
            }
            found
        }
        Value::Object(object) => {
            if let Some(method) = object.get("method").and_then(Value::as_str) {
                if object.get("id").is_none_or(Value::is_null) && method == "notifications/tools/list_changed" {
                    *tools_changed = true;
                }
                return None;
            }
            let expected_id = expected_id?;
            let id_matches = match object.get("id") {
                Some(Value::Number(number)) => number.as_u64() == Some(expected_id),
                Some(Value::String(text)) => *text == expected_id.to_string(),
                _ => false,
            };
            if !id_matches {
                return None;
            }
            if let Some(error) = object.get("error").filter(|error| !error.is_null()) {
                return Some(Err(RemoteFailure {
                    message: format_rpc_error(error),
                    dead: false,
                }));
            }
            if let Some(result) = object.get("result") {
                return Some(Ok(result.clone()));
            }
            Some(Err(RemoteFailure {
                message: "JSON-RPC response missing both result and error".to_string(),
                dead: true,
            }))
        }
        _ => None,
    }
}

#[derive(Default)]
struct SseAccumulator {
    data_lines: Vec<String>,
    data_bytes: usize,
    tools_changed: bool,
    response: Option<Result<Value, RemoteFailure>>,
    failure: Option<RemoteFailure>,
}

impl SseAccumulator {
    fn dispatch(&mut self, expected_id: u64) {
        if self.response.is_some() || self.failure.is_some() || self.data_lines.is_empty() {
            self.data_lines.clear();
            self.data_bytes = 0;
            return;
        }
        let data = self.data_lines.join("\n");
        self.data_lines.clear();
        self.data_bytes = 0;
        let trimmed = data.trim();
        if trimmed.is_empty() || trimmed == "[DONE]" {
            return;
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            return;
        };
        if let Some(result) = inspect_rpc_message(&value, Some(expected_id), &mut self.tools_changed) {
            self.response = Some(result);
        }
    }

    fn on_line(&mut self, line: &str, expected_id: u64) {
        if self.response.is_some() || self.failure.is_some() {
            return;
        }
        if line.is_empty() {
            self.dispatch(expected_id);
            return;
        }
        if line.starts_with(':') {
            return;
        }
        let (field, value) = match line.split_once(':') {
            Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
            None => (line, ""),
        };
        if field == "data" {
            self.data_bytes = self.data_bytes.saturating_add(value.len() + 1);
            if self.data_bytes > MAX_FRAME_BYTES {
                self.failure = Some(RemoteFailure {
                    message: format!("MCP SSE event exceeded {MAX_FRAME_BYTES} bytes"),
                    dead: true,
                });
                self.data_lines.clear();
                return;
            }
            self.data_lines.push(value.to_string());
        }
    }
}

fn feed_sse_bytes(acc: &mut SseAccumulator, line: &mut Vec<u8>, bytes: &[u8], expected_id: u64, method: &str) {
    for &byte in bytes {
        if byte == b'\n' {
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            let text = String::from_utf8_lossy(line).into_owned();
            line.clear();
            acc.on_line(&text, expected_id);
            if acc.response.is_some() || acc.failure.is_some() {
                return;
            }
        } else {
            line.push(byte);
            if line.len() > MAX_FRAME_BYTES {
                acc.failure = Some(RemoteFailure {
                    message: format!("MCP SSE frame for {method} exceeded {MAX_FRAME_BYTES} bytes"),
                    dead: true,
                });
                return;
            }
        }
    }
}

fn finish_sse_parser(acc: &mut SseAccumulator, line: &mut Vec<u8>, expected_id: u64, method: &str) {
    if !line.is_empty() {
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        let text = String::from_utf8_lossy(line).into_owned();
        line.clear();
        acc.on_line(&text, expected_id);
    }
    if acc.response.is_none() && acc.failure.is_none() {
        acc.dispatch(expected_id);
    }
    if acc.response.is_none() && acc.failure.is_none() {
        acc.failure = Some(RemoteFailure {
            message: format!("MCP event stream for {method} ended before a response"),
            dead: true,
        });
    }
}

/// Bounded synchronous SSE parser used by unit tests (the runtime feeds the
/// same accumulator from async reqwest response chunks).
#[cfg(test)]
fn parse_sse_response(reader: &mut impl Read, expected_id: u64, method: &str) -> SseAccumulator {
    let mut acc = SseAccumulator::default();
    let mut buf = [0u8; 8192];
    let mut line = Vec::new();
    let mut total = 0usize;
    loop {
        match reader.read(&mut buf) {
            Ok(0) => {
                finish_sse_parser(&mut acc, &mut line, expected_id, method);
                break;
            }
            Ok(n) => {
                total = total.saturating_add(n);
                if total > MAX_FRAME_BYTES {
                    acc.failure = Some(RemoteFailure {
                        message: format!("MCP SSE response for {method} exceeded {MAX_FRAME_BYTES} bytes"),
                        dead: true,
                    });
                    break;
                }
                feed_sse_bytes(&mut acc, &mut line, &buf[..n], expected_id, method);
                if acc.response.is_some() || acc.failure.is_some() {
                    break;
                }
            }
            Err(error) => {
                acc.failure = Some(RemoteFailure {
                    message: format!("MCP SSE read for {method} failed: {}", sanitize_error_text(&error.to_string())),
                    dead: true,
                });
                break;
            }
        }
    }
    acc
}

async fn parse_sse_response_async(response: &mut reqwest::Response, expected_id: u64, method: &str) -> SseAccumulator {
    let mut acc = SseAccumulator::default();
    let mut line = Vec::new();
    let mut total = 0usize;
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                total = total.saturating_add(chunk.len());
                if total > MAX_FRAME_BYTES {
                    acc.failure = Some(RemoteFailure {
                        message: format!("MCP SSE response for {method} exceeded {MAX_FRAME_BYTES} bytes"),
                        dead: true,
                    });
                    break;
                }
                feed_sse_bytes(&mut acc, &mut line, &chunk, expected_id, method);
                if acc.response.is_some() || acc.failure.is_some() {
                    return acc;
                }
            }
            Ok(None) => {
                finish_sse_parser(&mut acc, &mut line, expected_id, method);
                break;
            }
            Err(error) => {
                acc.failure = Some(RemoteFailure {
                    message: format!(
                        "MCP SSE read for {method} failed: {}",
                        sanitize_error_text(&error.without_url().to_string())
                    ),
                    dead: true,
                });
                break;
            }
        }
    }
    acc
}

async fn read_bounded_body_async(response: &mut reqwest::Response, max_bytes: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if out.len().saturating_add(chunk.len()) > max_bytes {
                    return Err(format!("MCP response exceeded {max_bytes} bytes"));
                }
                out.extend_from_slice(&chunk);
            }
            Ok(None) => return Ok(out),
            Err(error) => {
                return Err(format!(
                    "MCP response read failed: {}",
                    sanitize_error_text(&error.without_url().to_string())
                ));
            }
        }
    }
}

async fn remote_http_exchange(
    client: &reqwest::Client,
    config: &RemoteServerConfig,
    server_name: &str,
    session_id: Option<&str>,
    protocol_version: Option<&str>,
    method: &str,
    body: &Value,
    expected_id: Option<u64>,
    timeout: Duration,
) -> RemoteExchange {
    let fail = |message: String, dead: bool, clear_session: bool| RemoteExchange {
        result: Err(RemoteFailure { message, dead }),
        session_id: None,
        clear_session,
        tools_changed: false,
    };
    let mut headers = reqwest::header::HeaderMap::new();
    for (name, value) in &config.headers {
        let name = match reqwest::header::HeaderName::from_bytes(name.as_bytes()) {
            Ok(name) => name,
            Err(_) => {
                return fail(
                    format!("MCP server '{server_name}' has an invalid configured header name"),
                    true,
                    false,
                );
            }
        };
        let value = match reqwest::header::HeaderValue::from_str(value) {
            Ok(value) => value,
            Err(_) => {
                return fail(
                    format!("MCP server '{server_name}' has an invalid configured header value"),
                    true,
                    false,
                );
            }
        };
        headers.insert(name, value);
    }
    headers.insert(
        reqwest::header::CONTENT_TYPE,
        reqwest::header::HeaderValue::from_static("application/json"),
    );
    headers.insert(
        reqwest::header::ACCEPT,
        reqwest::header::HeaderValue::from_static("application/json, text/event-stream"),
    );
    if let Some(version) = protocol_version.filter(|version| !version.is_empty()) {
        let Ok(value) = reqwest::header::HeaderValue::from_str(version) else {
            return fail(
                format!("MCP server '{server_name}' negotiated an invalid protocol version header"),
                true,
                false,
            );
        };
        headers.insert(reqwest::header::HeaderName::from_static("mcp-protocol-version"), value);
    }
    if let Some(session_id) = session_id.filter(|session| !session.is_empty()) {
        let Ok(value) = reqwest::header::HeaderValue::from_str(session_id) else {
            return fail(
                format!("MCP server '{server_name}' returned an invalid session id header"),
                true,
                true,
            );
        };
        headers.insert(reqwest::header::HeaderName::from_static("mcp-session-id"), value);
    }
    let response = match client.post(&config.url).headers(headers).timeout(timeout).json(body).send().await {
        Ok(response) => response,
        Err(error) => {
            let timed_out = error.is_timeout();
            let message = if timed_out {
                format!("MCP request {method} to '{server_name}' timed out after {} ms", timeout.as_millis())
            } else if error.is_connect() {
                format!("MCP server '{server_name}' connection failed while sending {method}")
            } else {
                let detail = sanitize_error_text(&error.without_url().to_string());
                format!("MCP request {method} to '{server_name}' failed: {detail}")
            };
            return fail(message, !timed_out, false);
        }
    };
    let mut response = response;
    let session_header = response
        .headers()
        .get("mcp-session-id")
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let mut outcome = RemoteExchange {
        result: Ok(Value::Null),
        session_id: session_header,
        clear_session: false,
        tools_changed: false,
    };
    let status = response.status();
    if !status.is_success() {
        let body_bytes = read_bounded_body_async(&mut response, MAX_FRAME_BYTES).await.unwrap_or_default();
        let had_session = session_id.is_some_and(|session| !session.is_empty());
        if had_session && session_expired_status(status.as_u16(), &body_bytes) {
            outcome.clear_session = true;
            outcome.result = Err(RemoteFailure {
                message: format!("MCP server '{server_name}' session expired (HTTP {})", status.as_u16()),
                dead: true,
            });
            return outcome;
        }
        let rpc_error = parse_rpc_error_from_body(&body_bytes);
        if status.as_u16() == 404
            && had_session
            && let Some(error) = &rpc_error
            && error.get("code").and_then(Value::as_i64) == Some(-32601)
        {
            outcome.result = Err(RemoteFailure {
                message: format_rpc_error(error),
                dead: false,
            });
            return outcome;
        }
        let message = if matches!(status.as_u16(), 401 | 403) {
            format!(
                "MCP server '{server_name}' authentication failed for {method} (HTTP {})",
                status.as_u16()
            )
        } else {
            let mut message = format!("MCP server '{server_name}' returned HTTP {} for {method}", status.as_u16());
            if let Some(error) = rpc_error {
                message.push_str(": ");
                message.push_str(&format_rpc_error(&error));
            }
            message
        };
        outcome.result = Err(RemoteFailure {
            message: sanitize_error_text(&message),
            dead: true,
        });
        return outcome;
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if expected_id.is_none() {
        if content_type == "application/json" || content_type.ends_with("+json") {
            let body_bytes = match read_bounded_body_async(&mut response, MAX_FRAME_BYTES).await {
                Ok(bytes) => bytes,
                Err(error) => {
                    outcome.result = Err(RemoteFailure {
                        message: format!("MCP notification {method} response read failed: {error}"),
                        dead: true,
                    });
                    return outcome;
                }
            };
            if let Some(error) = parse_rpc_error_from_body(&body_bytes) {
                outcome.result = Err(RemoteFailure {
                    message: format_rpc_error(&error),
                    dead: false,
                });
                return outcome;
            }
        }
        return outcome;
    }
    let expected_id = expected_id.unwrap_or_default();
    if content_type == "application/json" || content_type.ends_with("+json") {
        let body_bytes = match read_bounded_body_async(&mut response, MAX_FRAME_BYTES).await {
            Ok(bytes) => bytes,
            Err(error) => {
                outcome.result = Err(RemoteFailure {
                    message: sanitize_error_text(&error),
                    dead: true,
                });
                return outcome;
            }
        };
        let value: Value = match serde_json::from_slice(&body_bytes) {
            Ok(value) => value,
            Err(_) => {
                outcome.result = Err(RemoteFailure {
                    message: format!("MCP server '{server_name}' returned invalid JSON for {method}"),
                    dead: true,
                });
                return outcome;
            }
        };
        if let Some(result) = inspect_rpc_message(&value, Some(expected_id), &mut outcome.tools_changed) {
            outcome.result = result;
        } else {
            outcome.result = Err(RemoteFailure {
                message: format!("MCP server '{server_name}' returned no JSON-RPC response for {method}"),
                dead: true,
            });
        }
        return outcome;
    }
    if content_type == "text/event-stream" {
        let parsed = parse_sse_response_async(&mut response, expected_id, method).await;
        outcome.tools_changed = parsed.tools_changed;
        if let Some(failure) = parsed.failure {
            outcome.result = Err(failure);
        } else if let Some(result) = parsed.response {
            outcome.result = result;
        } else {
            outcome.result = Err(RemoteFailure {
                message: format!("MCP server '{server_name}' returned no JSON-RPC response for {method}"),
                dead: true,
            });
        }
        return outcome;
    }
    outcome.result = Err(RemoteFailure {
        message: format!(
            "MCP server '{server_name}' returned unsupported content-type '{}' for {method}",
            sanitize_error_text(&content_type)
        ),
        dead: true,
    });
    outcome
}

fn session_expired_status(status: u16, body: &[u8]) -> bool {
    match status {
        404 => {
            let method_not_found = parse_rpc_error_from_body(body)
                .and_then(|error| error.get("code").and_then(Value::as_i64))
                .is_some_and(|code| code == -32601);
            !method_not_found
        }
        400 => match parse_rpc_error_from_body(body) {
            None => true,
            Some(error) => {
                let message = error.get("message").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
                message.contains("session") || message.contains("not initialized")
            }
        },
        _ => false,
    }
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        {
            let mut writer = lock(&self.writer_tx);
            drop(writer.take());
        }
        if let Some(mut child) = lock(&self.child).take() {
            terminate_child_tree(&mut child);
        }
    }
}

/// Reap a child process and, on Unix, its process group so descendants that
/// inherited stdout/stderr do not keep the reader threads or process alive.
fn terminate_child_tree(child: &mut Child) -> Option<ExitStatus> {
    if let Ok(Some(status)) = child.try_wait() {
        return Some(status);
    }
    #[cfg(unix)]
    {
        // launch_handle puts each server in its own process group (pgid = pid).
        let pgid = child.id();
        let _ = Command::new("kill")
            .args(["-KILL", &format!("-{pgid}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    child.wait().ok()
}

fn launch_handle(handle: &Arc<ServerHandle>) -> Result<(), String> {
    let ServerConfig::Local(config) = handle.config.clone() else {
        let init_handle = Arc::clone(handle);
        let init_name = handle.name.clone();
        return match thread::Builder::new()
            .name(format!("mcp-remote-init-{init_name}"))
            .spawn(move || init_handle.startup_handshake())
        {
            Ok(_) => Ok(()),
            Err(error) => {
                let message = format!("failed to start handshake thread for MCP server '{}': {error}", handle.name);
                handle.fail_startup(message.clone());
                Err(message)
            }
        };
    };
    let cwd = resolve_cwd(&handle.dir, config.cwd.as_deref());
    let mut command = Command::new(&config.command[0]);
    command
        .args(&config.command[1..])
        .current_dir(&cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
    }
    if !config.environment.is_empty() {
        command.envs(&config.environment);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            let message = format!("failed to spawn MCP server '{}' ({}): {error}", handle.name, config.command[0]);
            handle.fail_attempt(message.clone());
            return Err(message);
        }
    };
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (Some(stdin), Some(stdout), Some(stderr)) = (stdin, stdout, stderr) else {
        let _ = child.kill();
        let _ = child.wait();
        let message = format!("failed to capture stdio for MCP server '{}'", handle.name);
        handle.fail_attempt(message.clone());
        return Err(message);
    };
    *lock(&handle.child) = Some(child);
    let (writer_tx, writer_rx) = mpsc::sync_channel::<String>(WRITER_QUEUE_CAPACITY);
    *lock(&handle.writer_tx) = Some(writer_tx);

    let weak_writer = Arc::downgrade(handle);
    let writer_name = handle.name.clone();
    let writer_thread = thread::Builder::new()
        .name(format!("mcp-writer-{writer_name}"))
        .spawn(move || writer_loop(stdin, writer_rx, weak_writer));
    if let Err(error) = writer_thread {
        let message = format!("failed to start writer thread for MCP server '{}': {error}", handle.name);
        handle.fail_attempt(message.clone());
        return Err(message);
    }

    let weak_reader = Arc::downgrade(handle);
    let reader_name = handle.name.clone();
    let reader_thread = thread::Builder::new()
        .name(format!("mcp-reader-{reader_name}"))
        .spawn(move || reader_loop(stdout, weak_reader));
    if let Err(error) = reader_thread {
        let message = format!("failed to start reader thread for MCP server '{}': {error}", handle.name);
        handle.fail_attempt(message.clone());
        return Err(message);
    }

    let tail = handle.stderr_tail.clone();
    let stderr_name = handle.name.clone();
    let stderr_thread = thread::Builder::new()
        .name(format!("mcp-stderr-{stderr_name}"))
        .spawn(move || stderr_loop(stderr, tail, stderr_name));
    if let Err(error) = stderr_thread {
        tracing::debug!("{} failed to start stderr thread: {error}", handle.log_prefix());
    }

    let init_handle = Arc::clone(handle);
    let init_name = handle.name.clone();
    match thread::Builder::new()
        .name(format!("mcp-init-{init_name}"))
        .spawn(move || init_handle.startup_handshake())
    {
        Ok(_) => Ok(()),
        Err(error) => {
            let message = format!("failed to start handshake thread for MCP server '{}': {error}", handle.name);
            handle.fail_attempt(message.clone());
            Err(message)
        }
    }
}

#[allow(clippy::needless_pass_by_value)]
fn writer_loop(mut stdin: ChildStdin, rx: mpsc::Receiver<String>, handle: Weak<ServerHandle>) {
    while let Ok(frame) = rx.recv() {
        if let Err(error) = stdin.write_all(frame.as_bytes()).and_then(|()| stdin.flush()) {
            if let Some(handle) = handle.upgrade() {
                handle.transport_closed(format!("write to MCP server '{}' failed: {error}", handle.name));
            }
            return;
        }
    }
}

#[allow(clippy::needless_pass_by_value)]
fn reader_loop(stdout: ChildStdout, handle: Weak<ServerHandle>) {
    let mut reader = BufReader::new(stdout);
    loop {
        match read_bounded_line(&mut reader, MAX_FRAME_BYTES) {
            Ok(FrameRead::Eof) => {
                if let Some(handle) = handle.upgrade() {
                    handle.transport_closed(format!("MCP server '{}' closed stdout", handle.name));
                }
                return;
            }
            Ok(FrameRead::Line(line)) => {
                let Some(handle) = handle.upgrade() else {
                    return;
                };
                handle.handle_line(&line);
            }
            Ok(FrameRead::TooLong) => {
                if let Some(handle) = handle.upgrade() {
                    handle.fail_common(
                        format!(
                            "MCP server '{}' wrote more than {MAX_FRAME_BYTES} bytes without a message boundary",
                            handle.name
                        ),
                        true,
                    );
                }
                return;
            }
            Err(error) => {
                if let Some(handle) = handle.upgrade() {
                    handle.transport_closed(format!("read from MCP server '{}' failed: {error}", handle.name));
                }
                return;
            }
        }
    }
}

#[allow(clippy::needless_pass_by_value)]
fn stderr_loop(mut stderr: ChildStderr, tail: Arc<Mutex<String>>, server: String) {
    let mut buf = [0u8; 1024];
    loop {
        match stderr.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                let chunk = String::from_utf8_lossy(&buf[..n]);
                append_tail(&mut lock(&tail), &chunk);
                if !chunk.trim().is_empty() {
                    tracing::debug!("mcp_runtime stderr ({server}): {}", chunk.trim_end());
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Registry lifecycle
// ---------------------------------------------------------------------------

#[allow(clippy::needless_pass_by_value)]
fn launch_new(handle: Arc<ServerHandle>) -> Result<(), String> {
    launch_handle(&handle)
}

#[allow(clippy::needless_pass_by_value)]
fn stop_handle(handle: Arc<ServerHandle>) {
    {
        let mut inner = lock(&handle.inner);
        let pending = std::mem::take(&mut inner.pending);
        inner.phase = Phase::Disconnected;
        inner.tools.clear();
        inner.tools_dirty = false;
        drop(inner);
        for (_, tx) in pending {
            let _ = tx.send(Err(format!("MCP server '{}' stopped", handle.name)));
        }
        handle.cv.notify_all();
    }
    handle.stop_process();
}

fn ensure_entry(dir: &str, name: &str, config: ServerConfig) -> Result<(), String> {
    let key = (dir.to_string(), name.to_string());
    let mut old: Option<Arc<ServerHandle>> = None;
    let mut created: Option<Arc<ServerHandle>> = None;
    {
        let mut registry = lock(&*REGISTRY);
        let mut needs_new = true;
        if let Some(existing) = registry.get(&key).cloned() {
            let same_config = existing.config == config;
            let phase = existing.phase();
            let restartable = match &config {
                ServerConfig::Local(_) => matches!(phase, Phase::Dead(_)),
                ServerConfig::Remote(_) => matches!(phase, Phase::Dead(_) | Phase::Failed(_)),
            };
            if same_config && !restartable {
                needs_new = false;
            } else {
                old = Some(existing);
            }
        }
        if needs_new {
            let handle = ServerHandle::new(dir, name, config);
            registry.insert(key, Arc::clone(&handle));
            created = Some(handle);
        }
    }
    if let Some(old) = old {
        stop_handle(old);
    }
    if let Some(handle) = created {
        launch_new(handle)?;
    }
    Ok(())
}

/// Start every configured local or remote MCP server for `dir` that is not
/// already running. Reads the merged config via
/// [`crate::config::base_config_for`] (absolute directories only, as
/// server locations are). Failures warn only. Blocking work is limited to
/// process spawn + thread setup; the JSON-RPC handshake proceeds in the
/// background.
pub fn ensure_mcp_for_location(dir: &str) {
    if dir.is_empty() {
        return;
    }
    let servers = effective_configured_servers(dir);
    let enabled: BTreeMap<String, ServerConfig> = servers
        .iter()
        .filter_map(|server| match &server.kind {
            ParsedServerKind::Local(config) => Some((server.name.clone(), ServerConfig::Local(config.clone()))),
            ParsedServerKind::Remote(config) => Some((server.name.clone(), ServerConfig::Remote(config.clone()))),
            ParsedServerKind::Disabled | ParsedServerKind::Invalid(_) => None,
        })
        .collect();
    let stale: Vec<Arc<ServerHandle>> = {
        let mut registry = lock(&*REGISTRY);
        let keys: Vec<Key> = registry
            .iter()
            .filter(|((d, name), handle)| d == dir && enabled.get(name).is_none_or(|config| handle.config != *config))
            .map(|(key, _)| key.clone())
            .collect();
        keys.into_iter().filter_map(|key| registry.remove(&key)).collect()
    };
    for handle in stale {
        stop_handle(handle);
    }
    for (name, config) in enabled {
        let existing = {
            let registry = lock(&*REGISTRY);
            registry.get(&(dir.to_string(), name.clone())).cloned()
        };
        if let Some(existing) = existing {
            existing.detect_exit();
        }
        if let Err(error) = ensure_entry(dir, &name, config) {
            tracing::warn!("mcp_runtime: {error}");
        }
    }
}

/// Wait up to `grace` (bounded total) for local or remote servers of `dir`
/// that are still starting to settle. Servers past the grace remain
/// `pending` and their tools appear once listed.
pub fn await_local_mcp_startup(dir: &str, grace: Duration) {
    let handles: Vec<Arc<ServerHandle>> = {
        let registry = lock(&*REGISTRY);
        registry
            .iter()
            .filter(|((d, _), _)| d == dir)
            .map(|(_, handle)| Arc::clone(handle))
            .collect()
    };
    if handles.is_empty() {
        return;
    }
    let deadline = Instant::now() + grace;
    loop {
        let still_starting = handles.iter().any(|handle| matches!(handle.phase(), Phase::Starting));
        if !still_starting {
            return;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return;
        }
        thread::sleep(remaining.min(Duration::from_millis(10)));
    }
}

/// Cached tools per connected configured local or remote server for `dir`,
/// sorted by server name. A pending `notifications/tools/list_changed` is
/// refreshed lazily here before the snapshot is taken. Servers that are
/// disconnected, starting, or failed contribute nothing (no partial/unsafe
/// catalog).
pub fn local_mcp_tools(dir: &str) -> Vec<(String, Vec<Value>)> {
    let mut handles: Vec<Arc<ServerHandle>> = {
        let registry = lock(&*REGISTRY);
        registry
            .iter()
            .filter(|((d, _), _)| d == dir)
            .map(|(_, handle)| Arc::clone(handle))
            .collect()
    };
    handles.sort_by(|a, b| a.name.cmp(&b.name));
    let mut out = Vec::new();
    for handle in handles {
        handle.refresh_dirty_tools();
        let tools = {
            let inner = lock(&handle.inner);
            if matches!(inner.phase, Phase::Connected) {
                inner.tools.clone()
            } else {
                Vec::new()
            }
        };
        if !tools.is_empty() {
            out.push((handle.name.clone(), tools));
        }
    }
    out
}

fn handle_for_call(dir: &str, name: &str) -> Result<Arc<ServerHandle>, String> {
    let key = (dir.to_string(), name.to_string());
    let parsed = effective_configured_servers(dir)
        .into_iter()
        .find(|server| server.name == name)
        .ok_or_else(|| format!("MCP server '{name}' was not found"))?;
    let config = match parsed.kind {
        ParsedServerKind::Local(config) => ServerConfig::Local(config),
        ParsedServerKind::Remote(config) => ServerConfig::Remote(config),
        ParsedServerKind::Disabled => return Err(format!("MCP server '{name}' is disabled")),
        ParsedServerKind::Invalid(error) => return Err(error),
    };
    let existing = {
        let registry = lock(&*REGISTRY);
        registry.get(&key).cloned()
    };
    if let Some(existing) = existing {
        existing.detect_exit();
    }
    let mut old: Option<Arc<ServerHandle>> = None;
    let mut created: Option<Arc<ServerHandle>> = None;
    let handle = {
        let mut registry = lock(&*REGISTRY);
        let current = registry.get(&key).cloned();
        if let Some(existing) = current {
            let phase = existing.phase();
            match phase {
                Phase::Connected | Phase::Starting if existing.config == config => existing,
                Phase::Connected | Phase::Starting | Phase::Dead(_) => {
                    let handle = ServerHandle::new(dir, name, config.clone());
                    registry.insert(key, Arc::clone(&handle));
                    old = Some(existing);
                    created = Some(Arc::clone(&handle));
                    handle
                }
                Phase::Failed(_) if existing.config.is_remote() => {
                    let handle = ServerHandle::new(dir, name, config.clone());
                    registry.insert(key, Arc::clone(&handle));
                    old = Some(existing);
                    created = Some(Arc::clone(&handle));
                    handle
                }
                Phase::Disconnected => return Err(format!("MCP server '{name}' is disconnected")),
                Phase::Failed(error) => return Err(error),
            }
        } else {
            let handle = ServerHandle::new(dir, name, config);
            registry.insert(key, Arc::clone(&handle));
            created = Some(Arc::clone(&handle));
            handle
        }
    };
    if let Some(old) = old {
        stop_handle(old);
    }
    if let Some(handle) = created {
        launch_new(handle)?;
    }
    Ok(handle)
}

fn call_tool_inner(
    directory: &str,
    server: &str,
    tool: &str,
    arguments: &Value,
    session_id: Option<&str>,
    cancel: Option<&AtomicBool>,
) -> Result<Value, String> {
    if directory.is_empty() || server.is_empty() {
        return Err("MCP tool call requires a directory and server".to_string());
    }
    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        return Err(format!("MCP request tools/call to '{server}' was cancelled"));
    }
    let handle = handle_for_call(directory, server)?;
    let wait_deadline = Instant::now() + handle.timeouts().startup + handle.timeouts().catalog + Duration::from_millis(100);
    handle.wait_until_ready_cancel(wait_deadline, cancel)?;
    let mut params = json!({
        "name": tool,
        "arguments": if arguments.is_object() { arguments.clone() } else { json!({}) },
    });
    if let Some(session_id) = session_id {
        params["_meta"] = json!({"ai.opencode/sessionID": session_id});
    }
    handle.request_with_cancel("tools/call", &params, handle.timeouts().execution, cancel)
}

/// Blocking tool call: must not be invoked directly on an async runtime
/// worker thread; use [`call_tool`] or `tokio::task::spawn_blocking`.
#[allow(dead_code)]
pub fn call_tool_blocking(directory: &str, server: &str, tool: &str, arguments: &Value, session_id: Option<&str>) -> Result<Value, String> {
    call_tool_inner(directory, server, tool, arguments, session_id, None)
}

/// Blocking tool call with a cooperative cancellation flag checked every
/// ~25 ms while waiting for the response; on cancellation the pending
/// entry is removed and the caller returns promptly.
pub fn call_tool_blocking_cancellable(
    directory: &str,
    server: &str,
    tool: &str,
    arguments: &Value,
    session_id: Option<&str>,
    cancel: Option<&AtomicBool>,
) -> Result<Value, String> {
    call_tool_inner(directory, server, tool, arguments, session_id, cancel)
}

/// Async-friendly tool call: offloads the blocking stdio wait to
/// `tokio::task::spawn_blocking` so async workers never stall.
#[allow(dead_code)]
pub async fn call_tool(directory: &str, server: &str, tool: &str, arguments: Value, session_id: Option<String>) -> Result<Value, String> {
    let directory = directory.to_string();
    let server = server.to_string();
    let tool = tool.to_string();
    tokio::task::spawn_blocking(move || call_tool_blocking(&directory, &server, &tool, &arguments, session_id.as_deref()))
        .await
        .map_err(|error| format!("MCP tool call task failed: {error}"))?
}

/// Upstream-shaped status rows for every configured server of `dir`,
/// sorted by name: `{name, status: {status: ...}}` where status is
/// `disabled`, `connected`, `pending`, or `failed` with `error`.
#[allow(dead_code)]
pub fn server_statuses(dir: &str) -> Vec<Value> {
    let servers = effective_configured_servers(dir);
    let runtime_handles: HashMap<String, Arc<ServerHandle>> = {
        let registry = lock(&*REGISTRY);
        servers
            .iter()
            .filter_map(|server| {
                registry
                    .get(&(dir.to_string(), server.name.clone()))
                    .map(|handle| (server.name.clone(), Arc::clone(handle)))
            })
            .collect()
    };
    for handle in runtime_handles.values() {
        handle.detect_exit();
    }
    let mut out = Vec::with_capacity(servers.len());
    for server in servers {
        let phase = runtime_handles.get(&server.name).map(|handle| handle.phase());
        let status = match server.kind {
            ParsedServerKind::Disabled => json!({"status": "disabled"}),
            ParsedServerKind::Invalid(error) => json!({"status": "failed", "error": error}),
            ParsedServerKind::Remote(_) | ParsedServerKind::Local(_) => match phase {
                None | Some(Phase::Starting) => json!({"status": "pending"}),
                Some(Phase::Connected) => json!({"status": "connected"}),
                Some(Phase::Failed(error) | Phase::Dead(error)) => json!({"status": "failed", "error": error}),
                Some(Phase::Disconnected) => json!({"status": "disabled"}),
            },
        };
        out.push(json!({"name": server.name, "status": status}));
    }
    out
}

/// True when `name` exists in the runtime's effective configured server set
/// (merged config + runtime overrides, excluding removed tombstones).
#[allow(dead_code)]
pub fn server_configured(dir: &str, name: &str) -> bool {
    effective_configured_servers(dir).iter().any(|server| server.name == name)
}

/// Initiate connecting (or reconnecting/restarting) one configured local
/// server. Spawns the process and starts the handshake in the background;
/// poll [`server_statuses`] or use [`wait_server_settled`] to observe
/// completion. Returns `Err` for unknown/disabled/invalid/non-local
/// servers or immediate spawn/thread setup failures.
#[allow(dead_code)]
pub fn connect_server(dir: &str, name: &str) -> Result<(), String> {
    let parsed = effective_configured_servers(dir)
        .into_iter()
        .find(|server| server.name == name)
        .ok_or_else(|| format!("MCP server '{name}' was not found"))?;
    let key = (dir.to_string(), name.to_string());
    let (config, forced) = match parsed.kind {
        ParsedServerKind::Local(config) => (ServerConfig::Local(config), false),
        ParsedServerKind::Remote(config) => (ServerConfig::Remote(config), false),
        ParsedServerKind::Disabled => {
            let Some(raw) = raw_configured_entry(dir, name) else {
                return Err(format!("MCP server '{name}' is disabled"));
            };
            let mut enabled = raw.clone();
            if let Some(obj) = enabled.as_object_mut() {
                obj.remove("disabled");
                obj.remove("enabled");
            }
            match parse_server_entry(name, &enabled, &McpTimeouts::default(), true).map(|server| server.kind) {
                Some(ParsedServerKind::Local(local)) => (ServerConfig::Local(local), true),
                Some(ParsedServerKind::Remote(remote)) => (ServerConfig::Remote(remote), true),
                Some(ParsedServerKind::Invalid(error)) => return Err(error),
                _ => return Err(format!("MCP server '{name}' is disabled")),
            }
        }
        ParsedServerKind::Invalid(error) => return Err(error),
    };
    if forced {
        lock(&*FORCE_CONNECT).insert(key.clone());
    }
    let (old, created) = {
        let mut registry = lock(&*REGISTRY);
        if let Some(existing) = registry.get(&key) {
            if existing.config == config && matches!(existing.phase(), Phase::Starting) {
                return Ok(());
            }
        }
        let handle = ServerHandle::new(dir, name, config);
        let old = registry.insert(key, Arc::clone(&handle));
        (old, handle)
    };
    if let Some(old) = old {
        stop_handle(old);
    }
    if let Err(error) = launch_new(created) {
        tracing::debug!("mcp_runtime({dir}/{name}): connect attempt failed immediately: {error}");
    }
    Ok(())
}

/// Wait for a server to leave `Starting` (connected/failed) or fail on
/// timeout/disconnect. Useful for routes that want connect semantics.
#[allow(dead_code)]
pub fn wait_server_settled(dir: &str, name: &str, timeout: Duration) -> Result<(), String> {
    let handle = {
        let registry = lock(&*REGISTRY);
        registry
            .get(&(dir.to_string(), name.to_string()))
            .cloned()
            .ok_or_else(|| format!("MCP server '{name}' was not found"))?
    };
    handle.wait_until_ready(Instant::now() + timeout)
}

/// Disconnect one configured/known server: stop and reap the child and
/// mark it `disabled` (status) until `connect_server` is called. Returns
/// `Err` if no such server exists.
#[allow(dead_code)]
pub fn disconnect_server(dir: &str, name: &str) -> Result<(), String> {
    let key = (dir.to_string(), name.to_string());
    lock(&*FORCE_CONNECT).remove(&key);
    let configured = effective_configured_servers(dir).into_iter().find(|server| server.name == name);
    let existing = lock(&*REGISTRY).get(&key).cloned();
    if configured.is_none() && existing.is_none() {
        return Err(format!("MCP server '{name}' was not found"));
    }
    if let Some(existing) = existing {
        let phase = existing.phase();
        if matches!(phase, Phase::Disconnected) {
            return Ok(());
        }
        stop_handle(existing);
        return Ok(());
    }
    let Some(parsed) = configured else {
        return Err(format!("MCP server '{name}' was not found"));
    };
    let config = match parsed.kind {
        ParsedServerKind::Local(config) => ServerConfig::Local(config),
        ParsedServerKind::Remote(config) => ServerConfig::Remote(config),
        ParsedServerKind::Disabled | ParsedServerKind::Invalid(_) => return Ok(()),
    };
    let handle = ServerHandle::new_disconnected(dir, name, config);
    lock(&*REGISTRY).insert(key, handle);
    Ok(())
}

/// Remove a configured/runtime-added server for this process: kill and
/// reap any child, drop runtime overrides, and hide a configured entry via
/// tombstone (until re-added or process restart). Returns `Err` when the
/// server does not exist.
#[allow(dead_code)]
pub fn remove_server(dir: &str, name: &str) -> Result<(), String> {
    let key = (dir.to_string(), name.to_string());
    let configured = effective_configured_servers(dir).into_iter().any(|server| server.name == name);
    lock(&*FORCE_CONNECT).remove(&key);
    let existing = lock(&*REGISTRY).remove(&key);
    let override_present = lock(&*OVERRIDES).remove(&key).is_some();
    if !configured && existing.is_none() && !override_present {
        return Err(format!("MCP server '{name}' was not found"));
    }
    lock(&*TOMBSTONES).insert(key);
    if let Some(handle) = existing {
        stop_handle(handle);
    }
    Ok(())
}

/// Add/replace a runtime-only server config (raw upstream server shape)
/// for `dir` and start it immediately when it is an enabled local server.
/// Clears any remove tombstone for the name.
#[allow(dead_code)]
pub fn add_server(dir: &str, name: &str, config: &Value) -> Result<(), String> {
    if !config.is_object() {
        return Err("MCP server config must be an object".to_string());
    }
    let parsed = configured_entries_with_status(name, config).ok_or_else(|| "invalid MCP server config".to_string())?;
    // Validate the underlying shape too when disabled so malformed configs
    // are rejected before mutating overrides/tombstones/handles.
    if matches!(&parsed.kind, ParsedServerKind::Disabled) {
        let mut enabled = config.clone();
        if let Some(obj) = enabled.as_object_mut() {
            obj.remove("disabled");
            obj.remove("enabled");
        }
        if let Some(inner) = parse_server_entry(name, &enabled, &McpTimeouts::default(), true)
            && let ParsedServerKind::Invalid(error) = inner.kind
        {
            return Err(error);
        }
    }
    if let ParsedServerKind::Invalid(error) = &parsed.kind {
        return Err(error.clone());
    }
    let key = (dir.to_string(), name.to_string());
    lock(&*OVERRIDES).insert(key.clone(), config.clone());
    lock(&*TOMBSTONES).remove(&key);
    lock(&*FORCE_CONNECT).remove(&key);
    match parsed.kind {
        ParsedServerKind::Local(local) => {
            let runtime_config = ServerConfig::Local(local);
            let old = {
                let mut registry = lock(&*REGISTRY);
                let old = registry.get(&key).cloned();
                let handle = ServerHandle::new(dir, name, runtime_config);
                registry.insert(key, Arc::clone(&handle));
                (old, handle)
            };
            if let Some(old) = old.0 {
                stop_handle(old);
            }
            if let Err(error) = launch_new(old.1) {
                tracing::debug!("mcp_runtime({dir}/{name}): add launch failed: {error}");
            }
            Ok(())
        }
        ParsedServerKind::Remote(remote) => {
            let runtime_config = ServerConfig::Remote(remote);
            let old = {
                let mut registry = lock(&*REGISTRY);
                let old = registry.get(&key).cloned();
                let handle = ServerHandle::new(dir, name, runtime_config);
                registry.insert(key, Arc::clone(&handle));
                (old, handle)
            };
            if let Some(old) = old.0 {
                stop_handle(old);
            }
            if let Err(error) = launch_new(old.1) {
                tracing::debug!("mcp_runtime({dir}/{name}): add launch failed: {error}");
            }
            Ok(())
        }
        ParsedServerKind::Disabled | ParsedServerKind::Invalid(_) => {
            let old = lock(&*REGISTRY).remove(&key);
            if let Some(old) = old {
                stop_handle(old);
            }
            Ok(())
        }
    }
}

/// Stop and reap all live MCP servers for `dir`, leaving config untouched.
#[allow(dead_code)]
pub fn shutdown_for_directory(dir: &str) {
    let handles: Vec<Arc<ServerHandle>> = {
        let mut registry = lock(&*REGISTRY);
        let keys: Vec<Key> = registry.keys().filter(|(d, _)| d == dir).cloned().collect();
        keys.into_iter().filter_map(|key| registry.remove(&key)).collect()
    };
    lock(&*FORCE_CONNECT).retain(|(d, _)| d != dir);
    for handle in handles {
        stop_handle(handle);
    }
}

/// Stop and reap every live MCP server in this process and clear runtime
/// overrides/tombstones. Intended for server shutdown hooks and tests.
#[allow(dead_code)]
pub fn shutdown_all() {
    let handles: Vec<Arc<ServerHandle>> = {
        let mut registry = lock(&*REGISTRY);
        registry.drain().map(|(_, handle)| handle).collect()
    };
    for handle in handles {
        stop_handle(handle);
    }
    lock(&*OVERRIDES).clear();
    lock(&*TOMBSTONES).clear();
    lock(&*FORCE_CONNECT).clear();
}

/// Test/diagnostic seam: pid of the tracked child for `(dir, name)`.
#[cfg(test)]
fn live_pid(dir: &str, name: &str) -> Option<u32> {
    let registry = lock(&*REGISTRY);
    let handle = registry.get(&(dir.to_string(), name.to_string()))?;
    let child = lock(&handle.child);
    child.as_ref().map(Child::id)
}

/// Test/diagnostic seam: wait until the tracked process exits/phase settles.
#[cfg(test)]
fn child_pid_and_kill(dir: &str, name: &str) {
    let registry = lock(&*REGISTRY);
    if let Some(handle) = registry.get(&(dir.to_string(), name.to_string())) {
        let mut child = lock(&handle.child);
        if let Some(child) = child.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn parses_servers_map_local_only() {
        let cfg = json!({"mcp": {"servers": {
            "alpha": {"type": "local", "command": ["/bin/cat", "-u"]},
            "remote": {"type": "remote", "url": "https://example.invalid"},
            "off": {"type": "local", "command": ["/bin/cat"], "disabled": true},
            "empty": {"type": "local", "command": []},
            "mixed": {"type": "local", "command": ["/bin/cat", 3]},
            "str": "nope"
        }}});
        assert_eq!(
            local_mcp_servers(&cfg),
            vec![("alpha".to_string(), vec!["/bin/cat".to_string(), "-u".to_string()])]
        );
    }

    #[test]
    fn parses_legacy_mcp_map_excluding_non_objects() {
        let cfg = json!({"mcp": {
            "alpha": {"type": "local", "command": ["/bin/cat"]},
            "remote": {"type": "remote", "url": "https://example.invalid"},
            "off": {"type": "local", "command": ["/bin/cat"], "disabled": true},
            "str": "nope",
            "num": 42
        }});
        assert_eq!(local_mcp_servers(&cfg), vec![("alpha".to_string(), vec!["/bin/cat".to_string()])]);
    }

    #[test]
    fn servers_map_takes_precedence_over_legacy_map() {
        let cfg = json!({"mcp": {
            "servers": {"new": {"type": "local", "command": ["/bin/cat"]}},
            "legacy": {"type": "local", "command": ["/bin/cat"]}
        }});
        assert_eq!(local_mcp_servers(&cfg), vec![("new".to_string(), vec!["/bin/cat".to_string()])]);

        let empty = json!({"mcp": {
            "servers": {},
            "legacy": {"type": "local", "command": ["/bin/cat"]}
        }});
        assert_eq!(local_mcp_servers(&empty), Vec::new());
        assert_eq!(local_mcp_servers(&json!({})), Vec::new());
        assert_eq!(local_mcp_servers(&json!({"mcp": "nope"})), Vec::new());
    }

    #[test]
    fn parses_env_cwd_disabled_and_timeouts() {
        let cfg = json!({
            "experimental": {"mcp_timeout": 1500},
            "mcp": {
                "timeout": {"catalog": 2400},
                "servers": {
                    "a": {
                        "type": "local",
                        "command": ["/bin/echo", "hi"],
                        "cwd": "subdir",
                        "environment": {"FOO": "bar", "BAZ": "1"},
                        "timeout": 1200
                    },
                    "b": {
                        "type": "local",
                        "command": ["/bin/echo"],
                        "timeout": {"startup": 400, "execution": 5000}
                    },
                    "c": {"type": "local", "command": ["/bin/echo"], "disabled": true},
                    "d": {"type": "local", "command": ["/bin/echo"], "environment": {"BAD": 1}},
                    "r": {"type": "remote", "url": "https://example.invalid"}
                }
            }
        });
        let parsed = parse_configured_servers(&cfg);
        let names: Vec<&str> = parsed.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["a", "b", "c", "d", "r"]);
        let a = match &parsed[0].kind {
            ParsedServerKind::Local(config) => config,
            other => panic!("a should be local: {other:?}"),
        };
        assert_eq!(a.command, vec!["/bin/echo".to_string(), "hi".to_string()]);
        assert_eq!(a.cwd.as_deref(), Some("subdir"));
        assert_eq!(a.environment.get("FOO").map(String::as_str), Some("bar"));
        assert_eq!(a.timeouts.startup, Duration::from_millis(1200));
        assert_eq!(a.timeouts.catalog, Duration::from_millis(1200));
        assert_eq!(a.timeouts.execution, Duration::from_millis(1200));

        let b = match &parsed[1].kind {
            ParsedServerKind::Local(config) => config,
            other => panic!("b should be local: {other:?}"),
        };
        assert_eq!(b.timeouts.startup, Duration::from_millis(400));
        assert_eq!(b.timeouts.catalog, Duration::from_millis(2400));
        assert_eq!(b.timeouts.execution, Duration::from_millis(5000));

        assert_eq!(parsed[2].kind, ParsedServerKind::Disabled);
        assert!(matches!(parsed[3].kind, ParsedServerKind::Invalid(_)));
        match &parsed[4].kind {
            ParsedServerKind::Remote(config) => {
                assert_eq!(config.url, "https://example.invalid");
                assert!(config.headers.is_empty());
                assert_eq!(config.timeouts.startup, Duration::from_millis(DEFAULT_STARTUP_MS));
                assert_eq!(config.timeouts.catalog, Duration::from_millis(2400));
                assert_eq!(config.timeouts.execution, Duration::from_millis(1500));
            }
            other => panic!("r should be remote: {other:?}"),
        }
    }

    #[test]
    fn parses_remote_config_url_headers_and_timeouts() {
        let cfg = json!({
            "experimental": {"mcp_timeout": 900},
            "mcp": {
                "servers": {
                    "api": {
                        "type": "remote",
                        "url": "https://mcp.example.invalid/rpc?x=1",
                        "headers": {"Authorization": "Bearer secret-token", "X-Trace": "abc"},
                        "timeout": {"startup": 123, "catalog": 456, "execution": 789}
                    },
                    "legacy": {"type": "remote", "url": "http://127.0.0.1:9999/mcp", "timeout": 321},
                    "off": {"type": "remote", "url": "https://example.invalid", "disabled": true},
                    "bad_scheme": {"type": "remote", "url": "ftp://example.invalid/mcp"},
                    "bad_url": {"type": "remote", "url": "not a url"},
                    "missing_url": {"type": "remote"},
                    "bad_headers": {"type": "remote", "url": "https://example.invalid", "headers": {"X": 1}},
                    "bad_header_value": {"type": "remote", "url": "https://example.invalid", "headers": {"X-Bad": "a\nb"}},
                    "headers_not_object": {"type": "remote", "url": "https://example.invalid", "headers": []}
                }
            }
        });
        let parsed = parse_configured_servers(&cfg);
        let by_name = |name: &str| parsed.iter().find(|server| server.name == name).cloned().expect("server");
        let api = match by_name("api").kind {
            ParsedServerKind::Remote(config) => config,
            other => panic!("api should be remote: {other:?}"),
        };
        assert_eq!(api.url, "https://mcp.example.invalid/rpc?x=1");
        assert_eq!(api.headers.get("Authorization").map(String::as_str), Some("Bearer secret-token"));
        assert_eq!(api.headers.get("X-Trace").map(String::as_str), Some("abc"));
        assert_eq!(api.timeouts.startup, Duration::from_millis(123));
        assert_eq!(api.timeouts.catalog, Duration::from_millis(456));
        assert_eq!(api.timeouts.execution, Duration::from_millis(789));
        let legacy = match by_name("legacy").kind {
            ParsedServerKind::Remote(config) => config,
            other => panic!("legacy should be remote: {other:?}"),
        };
        assert_eq!(legacy.timeouts.startup, Duration::from_millis(321));
        assert_eq!(legacy.timeouts.catalog, Duration::from_millis(321));
        assert_eq!(legacy.timeouts.execution, Duration::from_millis(321));
        assert_eq!(by_name("off").kind, ParsedServerKind::Disabled);
        for name in [
            "bad_scheme",
            "bad_url",
            "missing_url",
            "bad_headers",
            "bad_header_value",
            "headers_not_object",
        ] {
            match by_name(name).kind {
                ParsedServerKind::Invalid(error) => {
                    assert!(!error.is_empty(), "{name} should have an error");
                    assert!(!error.contains("secret-token"), "errors must not leak header values");
                }
                other => panic!("{name} should be invalid: {other:?}"),
            }
        }
    }

    #[test]
    fn sse_parser_waits_for_response_and_marks_list_changed() {
        let stream = concat!(
            ": heartbeat\n\n",
            "event: message\n",
            "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/tools/list_changed\"}\n\n",
            "event: message\n",
            "data: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"tools\":[]}}\n\n"
        );
        let mut reader = std::io::Cursor::new(stream.as_bytes());
        let parsed = parse_sse_response(&mut reader, 7, "tools/list");
        assert!(parsed.failure.is_none(), "failure={:?}", parsed.failure.map(|f| f.message));
        assert!(parsed.tools_changed);
        let result = parsed.response.expect("response").expect("result");
        assert_eq!(result["tools"], json!([]));
    }

    #[test]
    fn sse_parser_handles_multiline_data_and_errors() {
        let stream = concat!(
            ": ping\n",
            "data: {\"jsonrpc\":\"2.0\",\n",
            "data: \"id\":9,\"error\":{\"code\":-32000,\"message\":\"nope\"}}\n\n"
        );
        let mut reader = std::io::Cursor::new(stream.as_bytes());
        let parsed = parse_sse_response(&mut reader, 9, "tools/call");
        assert!(parsed.failure.is_none());
        let failure = parsed.response.expect("response").expect_err("rpc error");
        assert!(!failure.dead);
        assert!(failure.message.contains("nope"), "message={}", failure.message);
    }

    #[test]
    fn sse_parser_reports_truncated_stream() {
        let stream = "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n\n";
        let mut reader = std::io::Cursor::new(stream.as_bytes());
        let parsed = parse_sse_response(&mut reader, 1, "tools/call");
        assert!(parsed.response.is_none());
        let failure = parsed.failure.expect("failure");
        assert!(failure.dead);
        assert!(failure.message.contains("ended before a response"));
    }

    #[test]
    fn session_expired_status_matches_upstream_rules() {
        assert!(session_expired_status(404, b"Unknown session"));
        assert!(session_expired_status(404, b""));
        assert!(!session_expired_status(
            404,
            br#"{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"Method not found"}}"#
        ));
        assert!(session_expired_status(400, b"Bad Request: No valid session ID provided"));
        assert!(session_expired_status(400, b"Bad Request: Server not initialized"));
        assert!(session_expired_status(400, b"sess expired"));
        assert!(session_expired_status(
            400,
            br#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"Bad Request: No valid session ID provided"}}"#
        ));
        assert!(!session_expired_status(
            400,
            br#"{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"Invalid params"}}"#
        ));
        assert!(!session_expired_status(401, b"Unauthorized"));
        assert!(!session_expired_status(200, b"ok"));
    }

    #[test]
    fn timeout_defaults_and_legacy_object_merge() {
        let mut timeouts = McpTimeouts::default();
        parse_timeout_value(&json!(250), &mut timeouts);
        assert_eq!(timeouts.startup, Duration::from_millis(250));
        assert_eq!(timeouts.catalog, Duration::from_millis(250));
        assert_eq!(timeouts.execution, Duration::from_millis(250));
        parse_timeout_value(&json!({"catalog": 900}), &mut timeouts);
        assert_eq!(timeouts.startup, Duration::from_millis(250));
        assert_eq!(timeouts.catalog, Duration::from_millis(900));
        assert_eq!(timeouts.execution, Duration::from_millis(250));
        let cfg = json!({"mcp": {"timeout": {"startup": 111, "execution": 222}, "servers": {}}});
        let mcp = cfg["mcp"].as_object().unwrap();
        let top = top_level_timeouts(&cfg, mcp);
        assert_eq!(top.startup, Duration::from_millis(111));
        assert_eq!(top.catalog, Duration::from_millis(DEFAULT_CATALOG_MS));
        assert_eq!(top.execution, Duration::from_millis(222));
    }

    #[test]
    fn handshake_is_initialize_then_initialized() {
        let lines = handshake_lines();
        let init: Value = serde_json::from_str(lines[0].trim()).expect("initialize parses");
        assert_eq!(init["jsonrpc"], "2.0");
        assert_eq!(init["id"], 1);
        assert_eq!(init["method"], "initialize");
        assert_eq!(init["params"]["protocolVersion"], PROTOCOL_VERSION);
        assert_eq!(init["params"]["capabilities"], json!({}));
        assert_eq!(init["params"]["clientInfo"]["name"], CLIENT_NAME);
        assert_eq!(init["params"]["clientInfo"]["version"], CLIENT_VERSION);
        let initialized: Value = serde_json::from_str(lines[1].trim()).expect("initialized parses");
        assert_eq!(initialized["method"], "notifications/initialized");
        assert!(initialized.get("id").is_none());
    }

    #[test]
    fn bounded_line_reader_enforces_cap_and_handles_crlf() {
        let mut reader = BufReader::new(&b"a\r\nbb\n"[..]);
        match read_bounded_line(&mut reader, 4).unwrap() {
            FrameRead::Line(line) => assert_eq!(line, b"a\r"),
            other => panic!("expected first line, got {}", matches!(other, FrameRead::Eof)),
        }
        match read_bounded_line(&mut reader, 4).unwrap() {
            FrameRead::Line(line) => assert_eq!(line, b"bb"),
            _ => panic!("expected second line"),
        }
        assert!(matches!(read_bounded_line(&mut reader, 4).unwrap(), FrameRead::Eof));

        let mut too_long = BufReader::new(&b"123456789\n"[..]);
        assert!(matches!(read_bounded_line(&mut too_long, 8).unwrap(), FrameRead::TooLong));
        assert_eq!(MAX_FRAME_BYTES, 16 * 1024 * 1024);
    }

    fn unique_temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("opencode-rust-mcp-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn start_lines(count: &Path) -> Vec<String> {
        std::fs::read_to_string(count)
            .map(|text| text.lines().filter(|line| !line.trim().is_empty()).map(str::to_owned).collect())
            .unwrap_or_default()
    }

    fn wait_for_starts(count: &Path, expected: usize) -> Vec<String> {
        for _ in 0..300 {
            let lines = start_lines(count);
            if lines.len() >= expected {
                return lines;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        start_lines(count)
    }

    fn write_config(root: &Path, cfg: &Value) {
        std::fs::write(root.join("opencode.json"), cfg.to_string()).expect("write config");
    }

    fn cleanup(dir: &str, name: &str, root: &Path) {
        let _ = remove_server(dir, name);
        shutdown_for_directory(dir);
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn spawns_once_per_location_and_respawns_after_exit() {
        let root = unique_temp_dir("dedupe");
        let dir_str = root.display().to_string();
        let script = root.join("counter.sh");
        let count = root.join("starts.txt");
        std::fs::write(&script, "echo $$ >> \"$1\"\ncat >/dev/null\n").expect("write script");
        let cfg = json!({"mcp": {"servers": {"counter": {
            "type": "local",
            "command": ["/bin/sh", script.display().to_string(), count.display().to_string()]
        }}}});
        write_config(&root, &cfg);

        ensure_mcp_for_location(&dir_str);
        let lines = wait_for_starts(&count, 1);
        assert_eq!(lines.len(), 1, "first ensure should spawn exactly once");
        let pid = live_pid(&dir_str, "counter").expect("child tracked");
        assert_eq!(lines[0], pid.to_string());

        ensure_mcp_for_location(&dir_str);
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(start_lines(&count).len(), 1, "second ensure must not respawn");
        assert_eq!(live_pid(&dir_str, "counter"), Some(pid));

        child_pid_and_kill(&dir_str, "counter");
        ensure_mcp_for_location(&dir_str);
        let lines = wait_for_starts(&count, 2);
        assert_eq!(lines.len(), 2, "dead child should respawn once");
        let pid2 = live_pid(&dir_str, "counter").expect("respawned child tracked");
        assert_ne!(pid2, pid);
        assert_eq!(lines[1], pid2.to_string());

        cleanup(&dir_str, "counter", &root);
    }

    #[test]
    fn concurrent_ensure_is_single_flight() {
        let root = unique_temp_dir("single-flight");
        let dir_str = root.display().to_string();
        let script = root.join("counter.sh");
        let count = root.join("starts.txt");
        std::fs::write(&script, "echo $$ >> \"$1\"\ncat >/dev/null\n").expect("write script");
        let cfg = json!({"mcp": {"servers": {"counter": {
            "type": "local",
            "command": ["/bin/sh", script.display().to_string(), count.display().to_string()]
        }}}});
        write_config(&root, &cfg);
        let handles: Vec<_> = (0..6)
            .map(|_| {
                let d = dir_str.clone();
                std::thread::spawn(move || ensure_mcp_for_location(&d))
            })
            .collect();
        for handle in handles {
            handle.join().expect("ensure thread");
        }
        let lines = wait_for_starts(&count, 1);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(lines.len(), 1, "concurrent ensure must spawn once");
        assert_eq!(start_lines(&count).len(), 1);
        cleanup(&dir_str, "counter", &root);
    }

    /// Fake stdio MCP server used by the unit tests below. Modes via env:
    /// `FAKE_MCP_INIT_ERROR`, `FAKE_MCP_LIST_ERROR`, `FAKE_MCP_PAGINATE`,
    /// `FAKE_MCP_INIT_SLEEP_MS`. Logs initialize/call events as JSON lines.
    const FAKE_MCP_PY: &str = r#"import json, os, sys, time
log_path = sys.argv[1] if len(sys.argv) > 1 else ""
def log(event):
    if not log_path:
        return
    with open(log_path, "a") as f:
        f.write(json.dumps(event) + "\n")
def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
tools = [
    {"name": "echo", "description": "Echo text", "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}},
    {"name": "fail_tool", "description": "Always fails", "inputSchema": {"type": "object"}},
    {"name": "json_error_tool", "description": "JSON-RPC error", "inputSchema": {"type": "object"}},
    {"name": "trigger_change", "description": "Adds a tool", "inputSchema": {"type": "object"}},
    {"name": "slow_tool", "description": "Sleeps", "inputSchema": {"type": "object"}},
    {"name": "", "inputSchema": {"type": "object"}},
    {"name": "no_schema"}
]
paginate = os.environ.get("FAKE_MCP_PAGINATE") == "1"
list_error = os.environ.get("FAKE_MCP_LIST_ERROR") == "1"
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    mid = msg.get("id")
    if method == "initialize":
        log({"event": "initialize", "cwd": os.getcwd(), "mark": os.environ.get("FAKE_MCP_MARK", ""), "pid": os.getpid()})
        sleep_ms = int(os.environ.get("FAKE_MCP_INIT_SLEEP_MS", "0") or "0")
        if sleep_ms > 0:
            time.sleep(sleep_ms / 1000.0)
        if os.environ.get("FAKE_MCP_INIT_ERROR") == "1":
            send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32000, "message": "init exploded"}})
        else:
            send({"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": "2025-11-25", "capabilities": {"tools": {"listChanged": True}}, "serverInfo": {"name": "fake", "version": "1"}}})
    elif method == "notifications/initialized":
        pass
    elif method == "tools/list":
        cursor = (msg.get("params") or {}).get("cursor")
        if list_error:
            send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32001, "message": "list exploded"}})
            continue
        if paginate:
            if cursor is None:
                send({"jsonrpc": "2.0", "id": mid, "result": {"tools": tools[:2], "nextCursor": "p2"}})
            elif cursor == "p2":
                send({"jsonrpc": "2.0", "id": mid, "result": {"tools": tools[2:4], "nextCursor": "p3"}})
            else:
                send({"jsonrpc": "2.0", "id": mid, "result": {"tools": tools[4:]}})
        else:
            send({"jsonrpc": "2.0", "id": mid, "result": {"tools": tools}})
    elif method == "tools/call":
        params = msg.get("params") or {}
        name = params.get("name")
        args = params.get("arguments") or {}
        log({"event": "call", "name": name, "args": args, "meta": params.get("_meta")})
        if name == "echo":
            send({"jsonrpc": "2.0", "id": mid, "result": {"content": [{"type": "text", "text": "echo:" + str(args.get("text", ""))}], "isError": False}})
        elif name == "fail_tool":
            send({"jsonrpc": "2.0", "id": mid, "result": {"content": [{"type": "text", "text": "boom"}], "isError": True}})
        elif name == "json_error_tool":
            send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32002, "message": "call exploded"}})
        elif name == "trigger_change":
            if not any(t.get("name") == "fresh_tool" for t in tools):
                tools.append({"name": "fresh_tool", "description": "Fresh", "inputSchema": {"type": "object"}})
            send({"jsonrpc": "2.0", "id": mid, "result": {"content": [{"type": "text", "text": "changed"}]}})
            send({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"})
        elif name == "slow_tool":
            time.sleep(5)
            send({"jsonrpc": "2.0", "id": mid, "result": {"content": [{"type": "text", "text": "slow"}]}})
        else:
            send({"jsonrpc": "2.0", "id": mid, "result": {"content": [{"type": "text", "text": "unknown"}], "isError": True}})
"#;

    fn setup_fake(root: &Path, _name: &str, extra_env: Value) -> Value {
        let script = root.join("fake_mcp.py");
        std::fs::write(&script, FAKE_MCP_PY).expect("write fake mcp script");
        let log = root.join("events.jsonl");
        let env = if extra_env.is_object() { extra_env } else { json!({}) };
        json!({"type": "local", "command": ["python3", script.display().to_string(), log.display().to_string()], "environment": env})
    }

    fn read_events(log: &Path) -> Vec<Value> {
        std::fs::read_to_string(log)
            .map(|text| text.lines().filter_map(|line| serde_json::from_str::<Value>(line).ok()).collect())
            .unwrap_or_default()
    }

    fn wait_connected(dir: &str, name: &str) -> Value {
        for _ in 0..300 {
            let statuses = server_statuses(dir);
            if let Some(row) = statuses.iter().find(|row| row["name"] == name) {
                if row["status"]["status"] == "connected" {
                    return row.clone();
                }
                assert!(row["status"]["status"] != "failed", "server failed instead of connecting: {row}");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("server {name} did not connect: {:?}", server_statuses(dir));
    }

    #[test]
    fn handshake_paginated_list_call_error_and_env_cwd() {
        let root = unique_temp_dir("handshake");
        let sub = root.join("work");
        std::fs::create_dir_all(&sub).unwrap();
        let dir_str = root.display().to_string();
        let mut server = setup_fake(&root, "fake", json!({"FAKE_MCP_MARK": "marker", "FAKE_MCP_PAGINATE": "1"}));
        server["cwd"] = json!("work");
        server["timeout"] = json!({"startup": 3000, "catalog": 3000, "execution": 3000});
        write_config(&root, &json!({"mcp": {"servers": {"fake": server}}}));

        ensure_mcp_for_location(&dir_str);
        await_local_mcp_startup(&dir_str, DEFAULT_STARTUP_GRACE);
        wait_connected(&dir_str, "fake");

        let tools = local_mcp_tools(&dir_str);
        assert_eq!(tools.len(), 1);
        let names: Vec<String> = tools[0]
            .1
            .iter()
            .filter_map(|tool| tool["name"].as_str().map(str::to_string))
            .collect();
        assert_eq!(names, vec!["echo", "fail_tool", "json_error_tool", "trigger_change", "slow_tool"]);
        assert!(!names.contains(&"no_schema".to_string()));

        let echo = call_tool_blocking(&dir_str, "fake", "echo", &json!({"text": "hi"}), Some("ses_1")).unwrap();
        assert_eq!(echo["content"][0]["text"], "echo:hi");
        assert_eq!(echo["isError"], false);

        let failed = call_tool_blocking(&dir_str, "fake", "fail_tool", &json!({}), None).unwrap();
        assert_eq!(failed["isError"], true);

        let rpc_err = call_tool_blocking(&dir_str, "fake", "json_error_tool", &json!({}), None).unwrap_err();
        assert!(rpc_err.contains("call exploded"), "err={rpc_err}");

        let events = read_events(&root.join("events.jsonl"));
        let init = events.iter().find(|event| event["event"] == "initialize").expect("init logged");
        assert_eq!(init["mark"], "marker");
        let expected_cwd = std::fs::canonicalize(&sub).unwrap_or(sub);
        let logged_cwd = PathBuf::from(init["cwd"].as_str().unwrap());
        assert_eq!(
            std::fs::canonicalize(&logged_cwd).unwrap_or(logged_cwd),
            expected_cwd,
            "cwd applied relative to location dir"
        );
        let call = events
            .iter()
            .find(|event| event["event"] == "call" && event["name"] == "echo")
            .unwrap();
        assert_eq!(call["meta"]["ai.opencode/sessionID"], "ses_1");

        cleanup(&dir_str, "fake", &root);
    }

    #[test]
    fn initialize_failure_marks_failed_and_exposes_no_tools() {
        let root = unique_temp_dir("init-fail");
        let dir_str = root.display().to_string();
        let server = setup_fake(&root, "bad", json!({"FAKE_MCP_INIT_ERROR": "1"}));
        write_config(&root, &json!({"mcp": {"servers": {"bad": server}}}));
        ensure_mcp_for_location(&dir_str);
        let mut status = Value::Null;
        for _ in 0..300 {
            status = server_statuses(&dir_str)
                .into_iter()
                .find(|row| row["name"] == "bad")
                .unwrap_or(Value::Null);
            if status["status"]["status"] == "failed" {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(status["status"]["status"], "failed", "status={status}");
        assert!(
            status["status"]["error"].as_str().unwrap_or("").contains("init exploded"),
            "status={status}"
        );
        assert_eq!(local_mcp_tools(&dir_str), Vec::new());
        assert!(call_tool_blocking(&dir_str, "bad", "echo", &json!({}), None).is_err());
        cleanup(&dir_str, "bad", &root);
    }

    #[test]
    fn list_failure_exposes_no_partial_tools() {
        let root = unique_temp_dir("list-fail");
        let dir_str = root.display().to_string();
        let server = setup_fake(&root, "bad", json!({"FAKE_MCP_LIST_ERROR": "1"}));
        write_config(&root, &json!({"mcp": {"servers": {"bad": server}}}));
        ensure_mcp_for_location(&dir_str);
        let mut status = Value::Null;
        for _ in 0..300 {
            status = server_statuses(&dir_str)
                .into_iter()
                .find(|row| row["name"] == "bad")
                .unwrap_or(Value::Null);
            if status["status"]["status"] == "failed" {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(status["status"]["status"], "failed", "status={status}");
        assert!(status["status"]["error"].as_str().unwrap_or("").contains("list exploded"));
        assert_eq!(local_mcp_tools(&dir_str), Vec::new());
        cleanup(&dir_str, "bad", &root);
    }

    #[test]
    fn startup_timeout_marks_failed() {
        let root = unique_temp_dir("timeout");
        let dir_str = root.display().to_string();
        let mut server = setup_fake(&root, "slow", json!({"FAKE_MCP_INIT_SLEEP_MS": "2000"}));
        server["timeout"] = json!({"startup": 80, "catalog": 200, "execution": 200});
        write_config(&root, &json!({"mcp": {"servers": {"slow": server}}}));
        let started = Instant::now();
        ensure_mcp_for_location(&dir_str);
        let status = wait_failed(&dir_str, "slow");
        assert!(
            status["status"]["error"].as_str().unwrap_or("").contains("timed out"),
            "status={status}"
        );
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(local_mcp_tools(&dir_str), Vec::new());
        cleanup(&dir_str, "slow", &root);
    }

    fn wait_failed(dir: &str, name: &str) -> Value {
        for _ in 0..300 {
            if let Some(row) = server_statuses(dir).into_iter().find(|row| row["name"] == name) {
                if row["status"]["status"] == "failed" {
                    return row;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("server {name} did not fail: {:?}", server_statuses(dir));
    }

    #[test]
    fn list_changed_refreshes_lazily() {
        let root = unique_temp_dir("list-changed");
        let dir_str = root.display().to_string();
        let server = setup_fake(&root, "dyn", json!({}));
        write_config(&root, &json!({"mcp": {"servers": {"dyn": server}}}));
        ensure_mcp_for_location(&dir_str);
        await_local_mcp_startup(&dir_str, DEFAULT_STARTUP_GRACE);
        wait_connected(&dir_str, "dyn");
        assert!(!local_mcp_tools(&dir_str)[0].1.iter().any(|tool| tool["name"] == "fresh_tool"));
        call_tool_blocking(&dir_str, "dyn", "trigger_change", &json!({}), None).unwrap();
        let mut seen = false;
        for _ in 0..300 {
            if local_mcp_tools(&dir_str)
                .first()
                .is_some_and(|(_, tools)| tools.iter().any(|tool| tool["name"] == "fresh_tool"))
            {
                seen = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(seen, "tools/list_changed should refresh cached tools on next lookup");
        cleanup(&dir_str, "dyn", &root);
    }

    #[test]
    fn killed_child_reconnects_on_next_call() {
        let root = unique_temp_dir("reconnect");
        let dir_str = root.display().to_string();
        let server = setup_fake(&root, "re", json!({}));
        write_config(&root, &json!({"mcp": {"servers": {"re": server}}}));
        ensure_mcp_for_location(&dir_str);
        await_local_mcp_startup(&dir_str, DEFAULT_STARTUP_GRACE);
        wait_connected(&dir_str, "re");
        let pid1 = live_pid(&dir_str, "re").expect("pid 1");
        let first = call_tool_blocking(&dir_str, "re", "echo", &json!({"text": "one"}), None).unwrap();
        assert_eq!(first["content"][0]["text"], "echo:one");

        child_pid_and_kill(&dir_str, "re");
        let second = call_tool_blocking(&dir_str, "re", "echo", &json!({"text": "two"}), None).unwrap();
        assert_eq!(second["content"][0]["text"], "echo:two");
        await_local_mcp_startup(&dir_str, DEFAULT_STARTUP_GRACE);
        let pid2 = live_pid(&dir_str, "re").expect("pid 2");
        assert_ne!(pid1, pid2);
        let events = read_events(&root.join("events.jsonl"));
        let inits = events.iter().filter(|event| event["event"] == "initialize").count();
        assert_eq!(inits, 2, "second call should have respawned and re-initialized");
        cleanup(&dir_str, "re", &root);
    }

    #[test]
    fn disconnect_connect_remove_lifecycle() {
        let root = unique_temp_dir("lifecycle");
        let dir_str = root.display().to_string();
        let server = setup_fake(&root, "life", json!({}));
        write_config(&root, &json!({"mcp": {"servers": {"life": server}}}));
        ensure_mcp_for_location(&dir_str);
        await_local_mcp_startup(&dir_str, DEFAULT_STARTUP_GRACE);
        wait_connected(&dir_str, "life");

        disconnect_server(&dir_str, "life").unwrap();
        let row = server_statuses(&dir_str).into_iter().find(|r| r["name"] == "life").unwrap();
        assert_eq!(row["status"]["status"], "disabled");
        assert_eq!(local_mcp_tools(&dir_str), Vec::new());
        ensure_mcp_for_location(&dir_str);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(
            server_statuses(&dir_str)[0]["status"]["status"],
            "disabled",
            "ensure must not auto-reconnect an explicit disconnect"
        );

        connect_server(&dir_str, "life").unwrap();
        wait_server_settled(&dir_str, "life", Duration::from_secs(3)).unwrap();
        wait_connected(&dir_str, "life");
        assert_eq!(local_mcp_tools(&dir_str).len(), 1);

        remove_server(&dir_str, "life").unwrap();
        assert_eq!(server_statuses(&dir_str).len(), 0);
        assert!(remove_server(&dir_str, "life").is_err());
        assert!(connect_server(&dir_str, "life").is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn call_cancellation_returns_promptly() {
        let root = unique_temp_dir("cancel");
        let dir_str = root.display().to_string();
        let mut server = setup_fake(&root, "slow", json!({}));
        server["timeout"] = json!({"startup": 3000, "catalog": 3000, "execution": 10_000});
        write_config(&root, &json!({"mcp": {"servers": {"slow": server}}}));
        ensure_mcp_for_location(&dir_str);
        await_local_mcp_startup(&dir_str, DEFAULT_STARTUP_GRACE);
        wait_connected(&dir_str, "slow");
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_for_thread = cancel.clone();
        let cancel_thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            cancel_for_thread.store(true, Ordering::SeqCst);
        });
        let started = Instant::now();
        let result = call_tool_blocking_cancellable(&dir_str, "slow", "slow_tool", &json!({}), None, Some(&cancel));
        cancel_thread.join().unwrap();
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("cancelled"));
        assert!(started.elapsed() < Duration::from_secs(2), "cancel should be prompt");
        cleanup(&dir_str, "slow", &root);
    }

    #[test]
    fn add_server_tracks_runtime_config_and_remove_hides_it() {
        let root = unique_temp_dir("overrides");
        let dir_str = root.display().to_string();
        let server = setup_fake(&root, "added", json!({}));
        write_config(&root, &json!({}));
        add_server(&dir_str, "added", &server).unwrap();
        wait_server_settled(&dir_str, "added", Duration::from_secs(3)).unwrap();
        wait_connected(&dir_str, "added");
        assert!(server_configured(&dir_str, "added"));
        remove_server(&dir_str, "added").unwrap();
        assert!(!server_configured(&dir_str, "added"));
        assert_eq!(server_statuses(&dir_str).len(), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn status_for_disabled_and_invalid_config() {
        let root = unique_temp_dir("status-config");
        let dir_str = root.display().to_string();
        write_config(
            &root,
            &json!({"mcp": {"servers": {
                "off": {"type": "local", "command": ["/bin/echo"], "disabled": true},
                "bad": {"type": "local", "command": []},
                "rem": {"type": "remote", "url": "https://example.invalid"}
            }}}),
        );
        let statuses = server_statuses(&dir_str);
        let by_name = |name: &str| statuses.iter().find(|row| row["name"] == name).cloned().unwrap_or(Value::Null);
        assert_eq!(by_name("off")["status"]["status"], "disabled");
        assert_eq!(by_name("bad")["status"]["status"], "failed");
        assert!(by_name("bad")["status"]["error"].is_string());
        assert_eq!(by_name("rem")["status"]["status"], "pending");
        let _ = std::fs::remove_dir_all(&root);
    }
}
